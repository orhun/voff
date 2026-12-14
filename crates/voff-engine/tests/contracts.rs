//! Phase 3 B1: versioned contracts.
//!
//! A plan publishes contract files under contracts/; each version is an
//! event with its digest, and known kinds are parse-checked. Items name the
//! contracts they build against. Contract files belong to the Planner: a
//! worker's patch to one is refused with feedback that points to an
//! interface change proposal.
mod common;
use common::*;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use voff_core::*;
use voff_storage::Repository;

pub const API_CONTRACT: &str = r#"{"openapi":"3.1.0","info":{"title":"values","version":"1"},"paths":{"/value":{"get":{"responses":{"200":{"description":"{\"value\": 1}"}}}}}}"#;

/// The phase one plan, with contracts and items that refer to api.json.
pub fn contract_plan(contracts: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"api/value.txt and ui/value.txt both contain value=1.",
        "contracts": contracts,
        "proposals":[
            {"target_agent":"Api","objective":"api","owned_paths":["api"],"acceptance_criteria":["api value written"],"contract_refs":["api.json"]},
            {"target_agent":"Ui","objective":"ui","owned_paths":["ui"],"acceptance_criteria":["ui value written"],"contract_refs":["api.json"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"integrate","acceptance_criteria":["values match"]}
    })
}

fn api_contract() -> serde_json::Value {
    serde_json::json!([{"name":"api.json","kind":"openapi","content":API_CONTRACT}])
}

/// The versions recorded: name, kind, version, digest, content.
fn versions(events: &[CanonicalEvent]) -> Vec<(String, ContractKind, u32, String, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::ContractVersioned {
                name,
                kind,
                version,
                digest,
                content,
                ..
            } => Some((
                name.clone(),
                *kind,
                *version,
                digest.clone(),
                content.clone(),
            )),
            _ => None,
        })
        .collect()
}

fn sha(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

/// A plan publishes its contract as version 1, with its digest, in the
/// workspace; the items that refer to it carry the reference and are told
/// about it, and the run completes on the heartbeat alone.
#[tokio::test]
async fn a_plan_publishes_a_versioned_contract() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let f = {
        let seen = seen.clone();
        fixture(Options::default(), move |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                Some(call("task.delegate", contract_plan(api_contract())))
            }
            (Kind::Work, "Api") => {
                seen.lock().unwrap().push(c.transcript.to_owned());
                None
            }
            _ => None,
        })
        .await
    };
    let root = f.start("Build the app").await;
    f.settle().await;

    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let events = f.events().await;
    assert_eq!(
        versions(&events),
        [(
            "api.json".to_owned(),
            ContractKind::Openapi,
            1,
            sha(API_CONTRACT),
            API_CONTRACT.to_owned()
        )]
    );
    // The version is the Planner's.
    let owner = events
        .iter()
        .find(|e| matches!(e.kind, CanonicalEventKind::ContractVersioned { .. }))
        .and_then(|e| e.task_id);
    assert_eq!(owner, Some(root.id));
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("contracts/api.json")).unwrap(),
        API_CONTRACT
    );
    let api = f.child(root.id, "api").await;
    assert_eq!(api.contract_refs, ["api.json"]);
    assert!(f.child(root.id, "integrate").await.contract_refs.is_empty());
    let first = seen.lock().unwrap()[0].clone();
    assert!(first.contains("contracts/api.json (openapi v1)"), "{first}");
}

/// A contract that does not parse as its kind rejects the plan, with the
/// reason as feedback; nothing is published until a valid plan comes.
#[tokio::test]
async fn a_contract_that_does_not_parse_rejects_the_plan() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(call(
            "task.delegate",
            if c.nth == 0 {
                contract_plan(serde_json::json!([
                    {"name":"api.json","kind":"openapi","content":API_CONTRACT},
                    {"name":"schema.sql","kind":"sql","content":"CREATE TABLE value (id INTEGER;"}
                ]))
            } else {
                contract_plan(api_contract())
            },
        )),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let published = versions(&f.events().await)
        .into_iter()
        .map(|(name, _, version, ..)| (name, version))
        .collect::<Vec<_>>();
    assert_eq!(published, [("api.json".to_owned(), 1)]);
    assert!(!f.dir.path().join("contracts/schema.sql").exists());
    let requests = f.team.log.lock().await.clone();
    let lead_calls = requests
        .iter()
        .filter(|(task, _, kind)| *task == root.id && *kind == Kind::Work)
        .count();
    assert!(lead_calls >= 2);
    let warnings = f
        .events()
        .await
        .into_iter()
        .filter(|e| e.task_id == Some(root.id))
        .filter_map(|e| match e.kind {
            CanonicalEventKind::ProviderWarning(text) => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        warnings.contains("contract schema.sql: not a valid sql contract"),
        "{warnings}"
    );
}

/// A worker's patch to a contract file is refused before anyone reviews
/// it: the worker is told to propose the change instead, and the file
/// keeps the Planner's version.
#[tokio::test]
async fn a_worker_cannot_patch_a_contract_file() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let f = {
        let seen = seen.clone();
        fixture(Options::default(), move |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                Some(call("task.delegate", contract_plan(api_contract())))
            }
            (Kind::Work, "Api") => {
                seen.lock().unwrap().push(c.transcript.to_owned());
                (c.nth == 0)
                    .then(|| patch("contracts/api.json", "{\"openapi\":\"3.1.0\",\"paths\":{}}"))
            }
            _ => None,
        })
        .await
    };
    let root = f.start("Build the app").await;
    f.settle().await;

    let second = seen.lock().unwrap()[1].clone();
    assert!(
        second.contains("contracts/ files belong to the Planner")
            && second.contains("interface_change_proposal"),
        "{second}"
    );
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("contracts/api.json")).unwrap(),
        API_CONTRACT
    );
    let approvals = f.repo.approvals(f.session).await.unwrap();
    assert!(
        !approvals
            .iter()
            .any(|a| a.action == "file.patch" && a.reason.contains("contracts/api.json")),
        "{approvals:?}"
    );
    // The refusal is feedback, not a failure: the item went on.
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    assert_eq!(f.team.calls("Lead", &Kind::RecoveryReview).await, 0);
}

/// A file already under contracts/ that an item refers to is published as
/// version 1 of a contract, its kind taken from its name.
#[tokio::test]
async fn an_existing_contract_file_is_published_when_an_item_refers_to_it() {
    const SCHEMA: &str = "CREATE TABLE value (id INTEGER PRIMARY KEY, amount INTEGER NOT NULL);\n";
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => {
            let mut plan = phase_one_plan();
            plan["proposals"][0]["contract_refs"] = serde_json::json!(["db/schema.sql"]);
            Some(call("task.delegate", plan))
        }
        _ => None,
    })
    .await;
    std::fs::create_dir_all(f.dir.path().join("contracts/db")).unwrap();
    std::fs::write(f.dir.path().join("contracts/db/schema.sql"), SCHEMA).unwrap();
    let root = f.start("Build the app").await;
    f.settle().await;

    assert_eq!(
        versions(&f.events().await),
        [(
            "db/schema.sql".to_owned(),
            ContractKind::Sql,
            1,
            sha(SCHEMA),
            SCHEMA.to_owned()
        )]
    );
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
}

fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
}

/// In worktree mode the contract is committed to the run's integration
/// branch, so every item's worktree has it.
#[tokio::test]
async fn items_in_worktrees_see_the_published_contract() {
    let root_dir = Arc::new(OnceLock::<PathBuf>::new());
    let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let f = {
        let root_dir = root_dir.clone();
        let seen = seen.clone();
        fixture(
            Options {
                worktrees: true,
                ..Options::default()
            },
            move |c| match (&c.kind, c.agent) {
                (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                    Some(call("task.delegate", contract_plan(api_contract())))
                }
                (Kind::Work, "Api" | "Ui") if c.nth == 0 => {
                    let tree = root_dir
                        .get()
                        .unwrap()
                        .join(".voff/worktrees")
                        .join(c.task.id.to_string());
                    seen.lock().unwrap().push((
                        c.agent.to_owned(),
                        std::fs::read_to_string(tree.join("contracts/api.json")).ok(),
                    ));
                    None
                }
                _ => None,
            },
        )
        .await
    };
    std::fs::write(f.dir.path().join("README.md"), "project\n").unwrap();
    git(f.dir.path(), &["init", "--quiet"]);
    git(f.dir.path(), &["add", "--all"]);
    git(f.dir.path(), &["commit", "--quiet", "-m", "start"]);
    root_dir.set(f.dir.path().to_path_buf()).unwrap();
    let root = f.start("Build the app").await;
    f.settle().await;

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{}", f.dump().await);
    for (agent, contract) in seen {
        assert_eq!(contract.as_deref(), Some(API_CONTRACT), "{agent}");
    }
    // The user's own tree is untouched until delivery.
    assert!(!f.dir.path().join("contracts/api.json").exists());
    assert_ne!(f.status(root.id).await, TaskStatus::Failed);
}
