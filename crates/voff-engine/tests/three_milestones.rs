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
mod common;
use common::*;
use std::sync::Arc;
use voff_core::*;
use voff_engine::Engine;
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

async fn start(worktrees: bool) -> Run {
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
        team.clone(),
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
