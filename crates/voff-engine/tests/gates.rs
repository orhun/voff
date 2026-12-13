//! Milestone gates and the Planner turn (Phase 2, B4).
//!
//! When every item of a milestone is done, its gate checks run on the
//! integrated work. A passing gate gives the Planner (the Lead) a turn of
//! its own, started by the supervisor, with the milestone's results; it
//! plans the next milestone or completes the root. A failing gate becomes a
//! repair item in the milestone, within the repair budget.
mod common;
use common::capture::{Capture, text};
use common::*;
use std::sync::Arc;
use voff_core::*;
use voff_engine::Engine;
use voff_storage::{InMemoryRepository, Repository};

fn schema_plan() -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"db/schema.sql defines table items(id, name).",
        "proposals":[
            {"target_agent":"Api","objective":"schema","owned_paths":["db"],"acceptance_criteria":["schema written"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"check schema","acceptance_criteria":["schema loads"]},
        "gate_checks":[["test","-f","db/schema.sql"]]
    })
}

fn api_plan() -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"api/items.txt reads table items from db/schema.sql.",
        "proposals":[
            {"target_agent":"Api","objective":"endpoint","owned_paths":["api"],"acceptance_criteria":["endpoint written"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"check api","acceptance_criteria":["api serves items"]},
        "gate_checks":[["test","-f","api/items.txt"]]
    })
}

/// A worker that writes `file`, verifies and completes.
fn writes(c: &Call<'_>, file: &str) -> Response {
    let checkpoints = own_artifacts(c, "task_checkpoint");
    let reports = own_artifacts(c, "test_report");
    match (checkpoints.is_empty(), reports.last()) {
        (true, _) => patch(file, "items(id, name)"),
        (false, None) => test_call(c),
        (false, Some(report)) => complete(c, &[report.id]),
    }
}

/// The integration item verifies the integrated work and completes.
fn verifies(c: &Call<'_>) -> Response {
    match own_artifacts(c, "test_report").last() {
        None => test_call(c),
        Some(report) => complete(c, &[report.id]),
    }
}

fn integrating(c: &Call<'_>) -> bool {
    c.agent == "Integrator"
}

fn repairing(c: &Call<'_>) -> bool {
    objective(c.task).starts_with("Repair the gate")
}

struct Run {
    engine: Arc<Engine<InMemoryRepository>>,
    repo: Arc<InMemoryRepository>,
    capture: Arc<Capture>,
    session: SessionId,
    root: TaskId,
    dir: tempfile::TempDir,
}

/// The project allows the `test` command the gates use.
fn allowing_test(options: Options) -> Options {
    Options {
        allowed_commands: vec![vec!["test".into(), "*".into()]],
        ..options
    }
}

async fn start(
    options: Options,
    script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static,
) -> Run {
    let options = allowing_test(options);
    let dir = tempfile::tempdir().unwrap();
    let agents = agents(&options);
    let repo = Arc::new(InMemoryRepository::default());
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let capture = Arc::new(Capture::new(Arc::new(Team::new(repo.clone(), script))));
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        capture.clone(),
        session,
        &agents,
        dir.path(),
        &options,
    );
    let root = engine
        .create_task(
            agents[0].id,
            "Build the items service",
            vec!["The service serves items".into()],
        )
        .await
        .unwrap();
    engine.mark_ready(root.id).await.unwrap();
    Run {
        engine,
        repo,
        capture,
        session,
        root: root.id,
        dir,
    }
}

impl Run {
    /// Only supervisor passes: nobody starts a turn by hand.
    /// Bounded, so a loop fails the test instead of hanging it.
    async fn settle(&self) {
        let passes = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            for _ in 0..80 {
                if !self.engine.heartbeat_tick(3).await.unwrap() {
                    return true;
                }
            }
            false
        })
        .await;
        if passes != Ok(true) {
            panic!("supervisor never settled\n{}", self.dump().await);
        }
    }

    async fn dump(&self) -> String {
        dump(self.repo.as_ref(), self.session).await
    }

    async fn status(&self) -> TaskStatus {
        self.repo.task(self.root).await.unwrap().unwrap().status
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

    async fn lead_work(&self) -> Vec<String> {
        self.capture
            .work_requests()
            .await
            .iter()
            .filter(|r| r.task_id == self.root)
            .map(text)
            .collect()
    }
}

/// EXP-5 as the audit ran it: the first plan is dispatched and its
/// milestone finishes; only then, in a separate Lead turn the supervisor
/// starts, does the second plan come, with the first milestone's results
/// in view.
#[tokio::test]
async fn exp5_the_planner_plans_the_next_milestone_after_the_gate() {
    let run = start(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(match c.nth {
            0 => call("task.delegate", schema_plan()),
            1 => call("task.delegate", api_plan()),
            _ => lead(c),
        }),
        (Kind::Work, _) if integrating(c) => Some(verifies(c)),
        (Kind::Work, _) if objective(c.task) == "schema" => Some(writes(c, "db/schema.sql")),
        (Kind::Work, _) if objective(c.task) == "endpoint" => Some(writes(c, "api/items.txt")),
        _ => None,
    })
    .await;
    run.settle().await;
    assert_eq!(
        run.status().await,
        TaskStatus::Completed,
        "{}",
        run.dump().await
    );

    let milestones = run.repo.milestones(run.root).await.unwrap();
    assert_eq!(
        milestones
            .iter()
            .map(|m| (m.order, m.status))
            .collect::<Vec<_>>(),
        [(1, MilestoneStatus::Passed), (2, MilestoneStatus::Passed)]
    );
    assert_eq!(
        run.gates().await,
        [
            ("test -f db/schema.sql".to_owned(), true),
            ("test -f api/items.txt".to_owned(), true)
        ]
    );
    // Three separate Lead turns: the first plan, the second plan after
    // milestone 1, and the decision to finish after milestone 2.
    let turns = run.lead_work().await;
    assert_eq!(turns.len(), 3, "{}", run.dump().await);
    assert!(!turns[0].contains("Milestone 1"));
    for cited in [
        "Milestone 1 \"",
        "Passed",
        "gate `test -f db/schema.sql` passed",
        "schema",
        "schema done",
    ] {
        assert!(turns[1].contains(cited), "missing {cited:?}:\n{}", turns[1]);
    }
    assert!(turns[2].contains("gate `test -f api/items.txt` passed"));
    let events = run.repo.events(run.session).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, CanonicalEventKind::PlannerTurnRequested { .. }))
            .count(),
        2
    );
}

/// A gate that fails on the integrated work becomes a repair item in the
/// milestone; once it is repaired the gate runs again and passes.
#[tokio::test]
async fn a_failing_gate_becomes_a_repair_item_that_fixes_it() {
    let run = start(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(match c.nth {
            0 => call("task.delegate", schema_plan()),
            _ => lead(c),
        }),
        (Kind::Work, _) if integrating(c) => Some(verifies(c)),
        // The schema item writes the wrong file; the repair writes it.
        (Kind::Work, _) if repairing(c) => Some(writes(c, "db/schema.sql")),
        (Kind::Work, _) => Some(writes(c, "db/draft.sql")),
        _ => None,
    })
    .await;
    run.settle().await;
    assert_eq!(
        run.status().await,
        TaskStatus::Completed,
        "{}",
        run.dump().await
    );
    assert_eq!(
        run.gates().await,
        [
            ("test -f db/schema.sql".to_owned(), false),
            ("test -f db/schema.sql".to_owned(), true)
        ]
    );
    let milestone = run.repo.milestones(run.root).await.unwrap().remove(0);
    let tasks = run.repo.tasks().await.unwrap();
    let repairs = tasks
        .iter()
        .filter(|t| t.milestone == Some(milestone.id) && objective(t).starts_with("Repair"))
        .collect::<Vec<_>>();
    assert_eq!(repairs.len(), 1);
    assert_eq!(repairs[0].status, TaskStatus::Completed);
    assert_eq!(
        repairs[0]
            .checks
            .iter()
            .map(|c| c.program.as_str())
            .collect::<Vec<_>>(),
        ["test"]
    );
    assert!(run.dir.path().join("db/schema.sql").exists());
    assert_eq!(milestone.status, MilestoneStatus::Passed);
}

/// A gate that keeps failing stops at the repair budget: the milestone
/// fails, the root is escalated, and nothing completes.
#[tokio::test]
async fn a_gate_that_keeps_failing_escalates_at_the_repair_budget() {
    let run = start(
        Options {
            max_repairs: Some(2),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") => Some(match c.nth {
                0 => call("task.delegate", schema_plan()),
                _ => lead(c),
            }),
            (Kind::Work, _) if integrating(c) => Some(verifies(c)),
            (Kind::Work, _) => Some(writes(c, "db/draft.sql")),
            _ => None,
        },
    )
    .await;
    run.settle().await;
    assert_ne!(run.status().await, TaskStatus::Completed);
    let milestone = run.repo.milestones(run.root).await.unwrap().remove(0);
    assert_eq!(
        milestone.status,
        MilestoneStatus::Failed,
        "{}",
        run.dump().await
    );
    // The first failure and one after each of the two repairs.
    assert_eq!(
        run.gates()
            .await
            .iter()
            .filter(|(_, passed)| !passed)
            .count(),
        3
    );
    let tasks = run.repo.tasks().await.unwrap();
    assert_eq!(
        tasks
            .iter()
            .filter(|t| objective(t).starts_with("Repair"))
            .count(),
        2
    );
    let events = run.repo.events(run.session).await.unwrap();
    assert!(events.iter().any(|e| e.task_id == Some(run.root)
        && matches!(&e.kind, CanonicalEventKind::Escalated { reason } if reason.contains("after 2 repairs"))));
    // A person is told, once.
    assert_eq!(
        events
            .iter()
            .filter(|e| e.task_id == Some(run.root)
                && matches!(e.kind, CanonicalEventKind::AwaitingHumanDecision { .. }))
            .count(),
        1,
        "{}",
        run.dump().await
    );
    // A failed gate never hands the Lead a planner turn.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::PlannerTurnRequested { .. }))
    );
}
