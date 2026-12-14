//! Phase 2 acceptance: a project too big for one plan, built milestone by
//! milestone with only the supervisor's heartbeat driving it.
//!
//! 1. Database schema, gate `test -f db/schema.sql`.
//! 2. API on the schema, gate `grep -q items api/items.txt`.
//! 3. UI and an end-to-end check, gate `grep -q items ui/index.html`.
//!    The UI is first written without the items list, so this gate fails
//!    on purpose and a repair item fixes it.
//!
//! The Lead plans each milestone in its own turn, after the previous gate
//! passed, and accepts the root at the end citing the delegated reports.
//!
//! Phase 3 measures the project's input (B6): every model request is
//! attributed to the milestone being planned or built when it is made, or
//! to the root's acceptance, and counted in characters and estimated
//! tokens. `VOFF_BENCH_PHASE3_OUT` writes it to bench/phase3-result.json,
//! the point of comparison for later phases.
mod common;
use common::*;
use std::sync::Arc;
use voff_core::*;
use voff_engine::Engine;
use voff_provider::{
    CanonicalRequest, ModelDescriptor, ModelProvider, ProviderCompletion, ProviderDescriptor,
    ProviderError, ProviderEventSink,
};
use voff_storage::{InMemoryRepository, Repository};

fn plan(
    contract: &str,
    owner: &str,
    objective: &str,
    path: &str,
    gate: &[&str],
) -> serde_json::Value {
    serde_json::json!({
        "shared_contract": contract,
        "proposals":[
            {"target_agent":owner,"objective":objective,"owned_paths":[path],"acceptance_criteria":[format!("{objective} written")]}
        ],
        "integration":{"target_agent":"Integrator","objective":format!("check {objective}"),"acceptance_criteria":[format!("{objective} works with the rest")]},
        "gate_checks":[gate]
    })
}

/// Writes `file` with `content`, checks, completes.
fn writes(c: &Call<'_>, file: &str, content: &str) -> Response {
    let checkpoints = own_artifacts(c, "task_checkpoint");
    match (
        checkpoints.is_empty(),
        own_artifacts(c, "test_report").last(),
    ) {
        (true, _) => patch(file, content),
        (false, None) => test_call(c),
        (false, Some(_)) if verification_voided(c) => test_call(c),
        (false, Some(report)) => complete(c, &[report.id]),
    }
}

fn script(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(match c.nth {
            0 => call(
                "task.delegate",
                plan(
                    "db/schema.sql defines table items(id, name).",
                    "Api",
                    "schema",
                    "db",
                    &["test", "-f", "db/schema.sql"],
                ),
            ),
            1 => call(
                "task.delegate",
                plan(
                    "api/items.txt lists the items of table items.",
                    "Api",
                    "api",
                    "api",
                    &["grep", "-q", "items", "api/items.txt"],
                ),
            ),
            2 => call(
                "task.delegate",
                plan(
                    "ui/index.html shows the items list from api/items.txt.",
                    "Ui",
                    "ui",
                    "ui",
                    &["grep", "-q", "items", "ui/index.html"],
                ),
            ),
            _ => complete(c, &delegated_reports(c)),
        }),
        (Kind::Work, "Integrator") => Some(match own_artifacts(c, "test_report").last() {
            Some(report) if !verification_voided(c) => complete(c, &[report.id]),
            _ => test_call(c),
        }),
        (Kind::Work, _) if objective(c.task).starts_with("Repair the gate") => {
            Some(writes(c, "ui/index.html", "<ul id=\"items\"></ul>"))
        }
        (Kind::Work, _) => Some(match objective(c.task) {
            "schema" => writes(c, "db/schema.sql", "create table items(id, name);"),
            "api" => writes(c, "api/items.txt", "items: id, name"),
            // Deliberately without the items list.
            _ => writes(c, "ui/index.html", "<h1>Shop</h1>"),
        }),
        _ => None,
    }
}

struct Run {
    engine: Arc<Engine<InMemoryRepository>>,
    repo: Arc<InMemoryRepository>,
    team: Arc<Team>,
    session: SessionId,
    root: TaskId,
    dir: tempfile::TempDir,
}

/// One model request: where it belongs and its input size.
struct Metered {
    phase: String,
    role: &'static str,
    input_chars: usize,
}

/// Forwards every request to the scripted team after attributing it: an
/// item's request to its milestone, a review to the reviewed task's, and a
/// root turn to the milestone running then, to the next one to plan when
/// none runs, or to acceptance once all three passed.
struct Meter {
    team: Arc<Team>,
    repo: Arc<InMemoryRepository>,
    requests: tokio::sync::Mutex<Vec<Metered>>,
}

impl Meter {
    async fn phase(&self, task: TaskId) -> String {
        let tasks = self.repo.tasks().await.unwrap();
        let Some(task) = tasks.iter().find(|t| t.id == task) else {
            return "unknown".into();
        };
        let mut root = task.clone();
        while let Some(parent) = root.parent.and_then(|p| tasks.iter().find(|t| t.id == p)) {
            root = parent.clone();
        }
        let milestones = self.repo.milestones(root.id).await.unwrap();
        if let Some(order) = task
            .milestone
            .and_then(|id| milestones.iter().find(|m| m.id == id))
            .map(|m| m.order)
        {
            return format!("milestone {order}");
        }
        match milestones
            .iter()
            .filter(|m| m.status != MilestoneStatus::Passed)
            .map(|m| m.order)
            .min()
        {
            Some(order) => format!("milestone {order}"),
            None if milestones.len() < 3 => format!("milestone {}", milestones.len() + 1),
            None => "acceptance".into(),
        }
    }
}

#[async_trait::async_trait]
impl ModelProvider for Meter {
    fn descriptor(&self) -> ProviderDescriptor {
        self.team.descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        self.team.models().await
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        let role = if request.tools.iter().any(|t| t.name == "workflow.decide") {
            "review"
        } else if self
            .repo
            .task(request.task_id)
            .await
            .unwrap()
            .is_some_and(|t| t.parent.is_none())
        {
            "lead"
        } else {
            "worker"
        };
        let input_chars = request
            .messages
            .iter()
            .map(|m| m.content.chars().count())
            .sum::<usize>()
            + request
                .tools
                .iter()
                .map(|t| t.name.len() + t.description.chars().count() + t.input_schema.len())
                .sum::<usize>();
        let phase = self.phase(request.task_id).await;
        self.requests.lock().await.push(Metered {
            phase,
            role,
            input_chars,
        });
        self.team.start(request, sink, cancel).await
    }
}

async fn start(worktrees: bool) -> Run {
    start_with(worktrees, |team, _| team).await
}

async fn start_with(
    worktrees: bool,
    provider: impl FnOnce(Arc<Team>, Arc<InMemoryRepository>) -> Arc<dyn ModelProvider>,
) -> Run {
    let options = Options {
        worktrees,
        max_children: Some(4),
        allowed_commands: vec![
            vec!["test".into(), "*".into()],
            vec!["grep".into(), "*".into()],
        ],
        ..Options::default()
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("README.md"), "shop\n").unwrap();
    if worktrees {
        for args in [
            &["init", "-q"][..],
            &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "start",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(dir.path())
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
    let agents = agents(&options);
    let repo = Arc::new(InMemoryRepository::default());
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let team = Arc::new(Team::new(repo.clone(), script));
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        provider(team.clone(), repo.clone()),
        session,
        &agents,
        dir.path(),
        &options,
    );
    let root = engine
        .create_task(
            agents[0].id,
            "Build the shop: schema, API, UI",
            vec!["The UI lists the items the API serves".into()],
        )
        .await
        .unwrap();
    engine.mark_ready(root.id).await.unwrap();
    Run {
        engine,
        repo,
        team,
        session,
        root: root.id,
        dir,
    }
}

impl Run {
    /// Heartbeat passes only: no turn is started by hand.
    async fn settle(&self) {
        let settled = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            for _ in 0..120 {
                if !self.engine.heartbeat_tick(3).await.unwrap() {
                    return true;
                }
            }
            false
        })
        .await;
        if settled != Ok(true) {
            panic!(
                "supervisor never settled\n{}",
                dump(self.repo.as_ref(), self.session).await
            );
        }
    }

    async fn gates(&self) -> Vec<(String, bool)> {
        self.repo
            .events(self.session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                CanonicalEventKind::GateFinished {
                    command, passed, ..
                } => Some((command, passed)),
                _ => None,
            })
            .collect()
    }

    async fn check_milestones(&self) {
        let milestones = self.repo.milestones(self.root).await.unwrap();
        assert_eq!(
            milestones
                .iter()
                .map(|m| (m.order, m.status))
                .collect::<Vec<_>>(),
            [
                (1, MilestoneStatus::Passed),
                (2, MilestoneStatus::Passed),
                (3, MilestoneStatus::Passed)
            ],
            "{}",
            dump(self.repo.as_ref(), self.session).await
        );
        // Every gate ran; the third failed once and passed after its
        // repair.
        assert_eq!(
            self.gates().await,
            [
                ("test -f db/schema.sql".to_owned(), true),
                ("grep -q items api/items.txt".to_owned(), true),
                ("grep -q items ui/index.html".to_owned(), false),
                ("grep -q items ui/index.html".to_owned(), true),
            ]
        );
        let tasks = self.repo.tasks().await.unwrap();
        let repairs = tasks
            .iter()
            .filter(|t| objective(t).starts_with("Repair the gate of milestone 3"))
            .collect::<Vec<_>>();
        assert_eq!(repairs.len(), 1);
        assert_eq!(repairs[0].status, TaskStatus::Completed);
        assert_eq!(repairs[0].milestone, Some(milestones[2].id));
        // Each milestone was planned in its own Lead turn, after the gate
        // before it passed; then one turn accepted the root.
        assert_eq!(self.team.task_calls(self.root, &Kind::Work).await, 4);
    }
}

#[tokio::test]
async fn a_three_milestone_project_is_built_by_the_heartbeat_alone() {
    let run = start(false).await;
    run.settle().await;
    assert_eq!(
        run.repo.task(run.root).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(run.repo.as_ref(), run.session).await
    );
    run.check_milestones().await;
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("ui/index.html")).unwrap(),
        "<ul id=\"items\"></ul>"
    );
}

/// The same project with every item in its own worktree: the gates run in
/// the integration worktree on the merged work. Only the last step, the
/// delivery to the user's own branch, waits for a person, as it always
/// does.
#[tokio::test]
async fn the_three_milestone_project_runs_in_worktrees_up_to_delivery() {
    let run = start(true).await;
    run.settle().await;
    run.check_milestones().await;
    let approvals = run.repo.approvals(run.session).await.unwrap();
    let delivery = approvals
        .iter()
        .find(|a| a.action == "workspace.deliver")
        .unwrap_or_else(|| panic!("no delivery"));
    assert_eq!(delivery.decision, ApprovalDecision::Pending);
    // Nothing reached the user's tree before the person decides.
    assert!(!run.dir.path().join("ui/index.html").exists());
    run.engine
        .decide_approval(delivery.id, ApprovalDecision::ApprovedOnce)
        .await
        .unwrap();
    assert_eq!(
        run.repo.task(run.root).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(run.repo.as_ref(), run.session).await
    );
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("ui/index.html")).unwrap(),
        "<ul id=\"items\"></ul>"
    );
    assert!(run.dir.path().join("db/schema.sql").exists());
    assert!(run.dir.path().join("api/items.txt").exists());
}

/// Calls, characters and estimated tokens of each milestone and of the
/// root's acceptance, by role.
fn per_phase(requests: &[Metered]) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut phases = std::collections::BTreeMap::<String, serde_json::Value>::new();
    for phase in ["milestone 1", "milestone 2", "milestone 3", "acceptance"] {
        let of_phase = requests
            .iter()
            .filter(|r| r.phase == phase)
            .collect::<Vec<_>>();
        let chars = of_phase.iter().map(|r| r.input_chars).sum::<usize>();
        let mut by_role = std::collections::BTreeMap::<&str, u64>::new();
        for request in &of_phase {
            *by_role.entry(request.role).or_default() += estimated_tokens(request.input_chars);
        }
        phases.insert(
            phase.into(),
            serde_json::json!({
                "model_calls": of_phase.len(),
                "input_chars": chars,
                "input_tokens_estimated": of_phase.iter().map(|r| estimated_tokens(r.input_chars)).sum::<u64>(),
                "input_tokens_estimated_by_role": by_role,
            }),
        );
    }
    phases
}

/// B6: the three-milestone project's input in characters and estimated
/// tokens, in total and per milestone (and the root's acceptance), by role.
#[tokio::test]
async fn the_three_milestone_project_input_is_measured_per_milestone() {
    let meter = std::sync::OnceLock::<Arc<Meter>>::new();
    let run = start_with(false, |team, repo| {
        let created = Arc::new(Meter {
            team,
            repo,
            requests: tokio::sync::Mutex::new(Vec::new()),
        });
        let _ = meter.set(created.clone());
        created
    })
    .await;
    run.settle().await;
    run.check_milestones().await;
    let requests = meter.get().unwrap().requests.lock().await;

    let phases = per_phase(&requests);
    let unattributed = requests
        .iter()
        .filter(|r| !phases.contains_key(&r.phase))
        .count();
    assert_eq!(unattributed, 0, "requests with no milestone");
    let total_tokens = requests
        .iter()
        .map(|r| estimated_tokens(r.input_chars))
        .sum::<u64>();
    let report = serde_json::json!({
        "scenario": "three milestones: schema, API, UI with a failed gate repaired",
        "token_estimate": format!("input characters / {CHARS_PER_TOKEN_ESTIMATE}, rounded up per request"),
        "model_calls": requests.len(),
        "input_chars": requests.iter().map(|r| r.input_chars).sum::<usize>(),
        "input_tokens_estimated": total_tokens,
        "per_milestone": phases,
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    if let Ok(path) = std::env::var("VOFF_BENCH_PHASE3_OUT") {
        write_bench_section(&path, "three_milestones", report);
    }
    // Every milestone and the acceptance did work of their own.
    for phase in ["milestone 1", "milestone 2", "milestone 3", "acceptance"] {
        assert!(
            requests.iter().any(|r| r.phase == phase),
            "nothing attributed to {phase}"
        );
    }
    // The failed gate's repair makes the third milestone the costliest.
    let tokens = |phase: &str| {
        requests
            .iter()
            .filter(|r| r.phase == phase)
            .map(|r| estimated_tokens(r.input_chars))
            .sum::<u64>()
    };
    assert!(tokens("milestone 3") > tokens("milestone 2"));
}

/// Why the three-milestone project may spend more than Phase 3.
const LIMIT_REASON: &str = "Phase 4 B3 adds category and action to message.send, so a blocking question is classified by the policy rule of the action it refers to instead of its words. The increase is in the static tool schema, which providers can cache as a prefix; the limit was raised to 1.5% over Phase 3 by the user's decision.";

/// The limit over Phase 3, in tenths of a percent: 1.5%.
const LIMIT_OVER_PHASE3_PERMILLE: usize = 15;

/// Phase 4 (A, B3): the same project spends no more model calls than
/// Phase 3 measured in bench/phase3-result.json, and at most 1.5% more
/// input characters and estimated tokens (see [`LIMIT_REASON`]). The run's
/// token ledger is reported beside it, with its reconciliation against the
/// provider's usage. `VOFF_BENCH_PHASE4_OUT` writes it to
/// bench/phase4-result.json.
#[tokio::test]
async fn the_three_milestone_project_spends_at_most_1_5_percent_over_phase3() {
    let bench = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench");
    let phase3: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(bench.join("phase3-result.json")).unwrap())
            .unwrap();
    let phase3 = &phase3["three_milestones"];
    let phase3_chars = phase3["input_chars"].as_u64().unwrap() as usize;
    let phase3_calls = phase3["model_calls"].as_u64().unwrap() as usize;
    let phase3_tokens = phase3["input_tokens_estimated"].as_u64().unwrap();
    let chars_limit = phase3_chars * (1000 + LIMIT_OVER_PHASE3_PERMILLE) / 1000;
    let tokens_limit = phase3_tokens * (1000 + LIMIT_OVER_PHASE3_PERMILLE as u64) / 1000;

    let meter = std::sync::OnceLock::<Arc<Meter>>::new();
    let run = start_with(false, |team, repo| {
        let created = Arc::new(Meter {
            team,
            repo,
            requests: tokio::sync::Mutex::new(Vec::new()),
        });
        let _ = meter.set(created.clone());
        created
    })
    .await;
    run.settle().await;
    run.check_milestones().await;
    let requests = meter.get().unwrap().requests.lock().await;
    let chars = requests.iter().map(|r| r.input_chars).sum::<usize>();
    let tokens = requests
        .iter()
        .map(|r| estimated_tokens(r.input_chars))
        .sum::<u64>();
    let ledger = run.engine.token_summary(run.root).await.unwrap();
    let reconciliation = run.engine.token_reconciliation().await.unwrap();
    let count = |c: &TokenCount| serde_json::json!({"input": c.input, "cached_input": c.cached_input, "output": c.output});
    let report = serde_json::json!({
        "scenario": "three milestones: schema, API, UI with a failed gate repaired",
        "token_estimate": format!("input characters / {CHARS_PER_TOKEN_ESTIMATE}, rounded up per request"),
        "model_calls": {"phase3": phase3_calls, "phase4": requests.len()},
        "input_chars": {"phase3": phase3_chars, "phase4": chars, "limit": chars_limit},
        "input_tokens_estimated": {"phase3": phase3_tokens, "phase4": tokens, "limit": tokens_limit},
        "limit": {"over_phase3_percent": 1.5, "reason": LIMIT_REASON},
        "per_milestone": per_phase(&requests),
        "ledger": {
            "provider": "scripted, synthetic usage: input = characters / 4",
            "calls": ledger.calls,
            "total": count(&ledger.total),
            "by_milestone": ledger.milestones.iter().map(|(order, c)| serde_json::json!({
                "milestone": order, "tokens": count(c)
            })).collect::<Vec<_>>(),
            "by_category": ledger.categories.iter().map(|(category, c)| serde_json::json!({
                "category": category.label(), "tokens": count(c)
            })).collect::<Vec<_>>(),
            "difference_from_reported_usage_percent": reconciliation.difference_percent(),
        },
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    if let Ok(path) = std::env::var("VOFF_BENCH_PHASE4_OUT") {
        write_bench_section(&path, "three_milestones", report);
    }
    assert_eq!(
        ledger.calls,
        requests.len(),
        "a call missing from the ledger"
    );
    assert!(reconciliation.difference_percent() < 1.0);
    assert!(requests.len() <= phase3_calls, "{} calls", requests.len());
    assert!(
        chars <= chars_limit,
        "{chars} input characters against the limit {chars_limit} (Phase 3: {phase3_chars})"
    );
    assert!(
        tokens <= tokens_limit,
        "{tokens} tokens against the limit {tokens_limit} (Phase 3: {phase3_tokens})"
    );
}
