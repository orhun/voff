//! Phase 3 B5: worktrees are the default in a git repository.
//!
//! An engine whose workspace is a git repository runs every item in its
//! own worktree without being asked; the shared working tree is the
//! fallback elsewhere. In worktree mode a patch voids only the
//! verification of work in the same tree: a sibling's patch does not.
mod common;
use common::*;
use std::path::Path;
use std::sync::Arc;
use voff_core::*;
use voff_storage::{InMemoryRepository, Repository};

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

/// A fixture whose workspace is (or is not) a git repository before the
/// engine starts, configured with no worktree option.
async fn fixture_in(
    repository: bool,
    script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    if repository {
        std::fs::write(dir.path().join("README.md"), "project\n").unwrap();
        git(dir.path(), &["init", "--quiet"]);
        git(dir.path(), &["add", "--all"]);
        git(dir.path(), &["commit", "--quiet", "-m", "start"]);
    }
    let repo = Arc::new(InMemoryRepository::default());
    let options = Options::default();
    let agents = agents(&options);
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let team = Arc::new(Team::new(repo.clone(), script));
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        team.clone(),
        session,
        &agents,
        dir.path(),
        &options,
    );
    Fixture {
        engine,
        repo,
        team,
        session,
        lead: agents[0].id,
        agents,
        dir,
    }
}

/// Each root hands one item to one worker: "Build the api" to Api,
/// "Build the ui" to Ui. Such an item has no integration sibling, so it
/// must verify its own work. Api verifies; only then Ui patches; Api waits
/// until Ui's patch is in, and completes on its earlier verification.
fn two_runs(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => {
            let (agent, objective) = if c.task.objective == "Build the api" {
                ("Api", "api")
            } else {
                ("Ui", "ui")
            };
            Some(call(
                "task.delegate",
                serde_json::json!({"target_agent":agent,"objective":objective,"acceptance_criteria":[format!("{objective} value written")]}),
            ))
        }
        // Ui patches only after Api verified.
        (Kind::Work, "Ui") if own_artifacts(c, "task_checkpoint").is_empty() => {
            let api_verified = c.tasks.iter().any(|t| {
                objective(t) == "api"
                    && c.artifacts
                        .iter()
                        .any(|a| a.producer == t.id && a.kind == "test_report")
            });
            (!api_verified).then(|| {
                send(serde_json::json!({"kind": "status_report", "body": "Waiting to start."}))
            })
        }
        (Kind::Work, "Api") => Some(match c.nth {
            0 => patch("api/value.txt", "value=1"),
            1 => test_call(c),
            _ if verification_voided(c) => test_call(c),
            _ => {
                let ui_patched = c.tasks.iter().any(|t| {
                    objective(t) == "ui"
                        && c.artifacts
                            .iter()
                            .any(|a| a.producer == t.id && a.kind == "task_checkpoint")
                });
                if ui_patched {
                    complete(c, &[own_artifacts(c, "test_report").last().unwrap().id])
                } else {
                    send(
                        serde_json::json!({"kind": "status_report", "body": "Waiting to complete."}),
                    )
                }
            }
        }),
        _ => None,
    }
}

/// Completion refusals that a later patch voided the verification.
async fn voided_refusals(f: &Fixture, task: TaskId) -> usize {
    f.events()
        .await
        .iter()
        .filter(|e| e.task_id == Some(task))
        .filter(|e| {
            matches!(&e.kind, CanonicalEventKind::ProviderWarning(text)
                if text.contains("requires successful verification"))
        })
        .count()
}

async fn run_both(f: &Fixture) -> (TaskId, TaskId) {
    let api_root = f.start("Build the api").await;
    let ui_root = f.start("Build the ui").await;
    f.settle().await;
    (api_root.id, ui_root.id)
}

/// In a git repository the engine uses worktrees unasked, and Ui's patch,
/// in Ui's own worktree, leaves Api's verification standing.
#[tokio::test]
async fn in_a_git_repository_a_siblings_patch_does_not_void_verification() {
    let f = fixture_in(true, two_runs).await;
    let (api_root, ui_root) = run_both(&f).await;
    let dump = f.dump().await;
    let api = f.child(api_root, "api").await;
    let ui = f.child(ui_root, "ui").await;
    assert!(
        f.dir
            .path()
            .join(".voff/worktrees")
            .join(format!("integration-{api_root}"))
            .exists(),
        "worktrees were not used\n{dump}"
    );
    // Ui's work stayed in its tree; the user's tree does not have it.
    assert!(!f.dir.path().join("ui").exists());
    assert_eq!(f.status(api.id).await, TaskStatus::Completed, "{dump}");
    assert_eq!(f.status(ui.id).await, TaskStatus::Completed, "{dump}");
    assert_eq!(voided_refusals(&f, api.id).await, 0, "{dump}");
    // Api verified once, before Ui's patch.
    let api_checks = f
        .events()
        .await
        .iter()
        .filter(|e| {
            e.task_id == Some(api.id)
                && matches!(
                    e.kind,
                    CanonicalEventKind::ProcessFinished {
                        verification: true,
                        ..
                    }
                )
        })
        .count();
    assert_eq!(api_checks, 1, "{dump}");
}

/// Outside a git repository the shared tree is the fallback: Ui's patch
/// lands where Api's work is, so Api must verify again.
#[tokio::test]
async fn in_the_shared_tree_a_siblings_patch_voids_verification() {
    let f = fixture_in(false, two_runs).await;
    let (api_root, ui_root) = run_both(&f).await;
    let dump = f.dump().await;
    let api = f.child(api_root, "api").await;
    assert!(!f.dir.path().join(".voff/worktrees").exists());
    assert!(f.dir.path().join("ui").exists());
    assert_eq!(voided_refusals(&f, api.id).await, 1, "{dump}");
    assert_eq!(f.status(api.id).await, TaskStatus::Completed, "{dump}");
    assert_eq!(
        f.status(f.child(ui_root, "ui").await.id).await,
        TaskStatus::Completed
    );
}
