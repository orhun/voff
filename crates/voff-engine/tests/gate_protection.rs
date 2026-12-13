//! Protecting what a milestone is checked against (Phase 2).
//!
//! A plan's checks and gate checks are commands the project allows: one off
//! the allow-list rejects the plan. Once a milestone has started, an
//! amendment that drops or changes one of its gate checks waits for a
//! person; one that only adds checks is automatic.
mod common;
use common::*;
use voff_core::*;
use voff_storage::Repository;

fn options() -> Options {
    Options {
        allowed_commands: vec![vec!["test".into(), "*".into()]],
        ..Options::default()
    }
}

fn plan(gate: &[&str], item_check: Option<&[&str]>) -> serde_json::Value {
    let mut item = serde_json::json!({"target_agent":"Api","objective":"schema","owned_paths":["db"],"acceptance_criteria":["schema written"]});
    if let Some(check) = item_check {
        item["checks"] = serde_json::json!([check]);
    }
    serde_json::json!({
        "shared_contract":"db/schema.sql defines table items(id, name).",
        "proposals":[item],
        "integration":{"target_agent":"Integrator","objective":"check schema","acceptance_criteria":["schema loads"]},
        "gate_checks":[gate]
    })
}

const GATE: &[&str] = &["test", "-d", "db"];

fn warnings(events: &[CanonicalEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::ProviderWarning(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_check_off_the_allow_list_rejects_the_plan() {
    let f = fixture(options(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(match c.nth {
            0 => call(
                "task.delegate",
                plan(&["curl", "-fsS", "https://example.com"], None),
            ),
            1 => call("task.delegate", plan(GATE, Some(&["rm", "-rf", "db"]))),
            2 => call("task.delegate", plan(GATE, Some(&["test", "-d", "db"]))),
            _ => lead(c),
        }),
        _ => None,
    })
    .await;
    let root = f.start("Build the items service").await;
    f.drive(root.id).await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );

    let warnings = warnings(&f.events().await);
    for refused in ["curl -fsS https://example.com", "rm -rf db"] {
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("rejected this task.delegate plan")
                    && w.contains(&format!(
                        "check `{refused}` is not on the project's allow-list"
                    ))),
            "no rejection for {refused}: {warnings:#?}"
        );
    }
    // Only the allowed plan was dispatched, as the only milestone.
    let milestones = f.repo.milestones(root.id).await.unwrap();
    assert_eq!(milestones.len(), 1);
    assert_eq!(
        milestones[0].gate_checks,
        [CheckCommand {
            program: "test".into(),
            args: vec!["-d".into(), "db".into()],
        }]
    );
    let schema = f.child(root.id, "schema").await;
    assert_eq!(schema.checks[0].program, "test");
}

/// The Lead plans, then (in a turn the test gives it while the milestone
/// runs) sends `amendment`.
fn plan_then_amend(
    amendment: serde_json::Value,
) -> impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static {
    move |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", plan(GATE, None))),
        (Kind::Work, "Lead") if c.nth == 1 => Some(call("plan.amend", amendment.clone())),
        _ => None,
    }
}

/// Dispatch the plan, then give the Lead a turn inside the started
/// milestone. (The engine gives a planner turns at milestone boundaries;
/// an amendment of a running milestone needs one inside it.)
async fn amend_while_active(f: &Fixture, root: TaskId) {
    f.engine.run_task(root).await.unwrap();
    f.engine.coordinate_pending().await.unwrap();
    // Scheduling starts the milestone; no item runs yet.
    f.engine.refresh_ready(3).await.unwrap();
    let milestone = f.repo.milestones(root).await.unwrap().remove(0);
    assert_eq!(
        milestone.status,
        MilestoneStatus::Active,
        "{}",
        f.dump().await
    );
    f.repo
        .update_task_status(root, TaskStatus::Ready)
        .await
        .unwrap();
    f.engine.run_task(root).await.unwrap();
    f.engine.coordinate_pending().await.unwrap();
}

#[tokio::test]
async fn removing_a_gate_check_of_an_active_milestone_waits_for_a_person() {
    let f = fixture(
        options(),
        plan_then_amend(serde_json::json!({"operations":[{"op":"gates","checks":[]}]})),
    )
    .await;
    let root = f.start("Build the items service").await;
    amend_while_active(&f, root.id).await;
    // Nothing automatic reaches it, however often the supervisor runs.
    f.settle().await;
    f.settle().await;

    let milestone = f.repo.milestones(root.id).await.unwrap().remove(0);
    assert_eq!(milestone.gate_checks.len(), 1, "the gate is unchanged");
    let approvals = f.repo.approvals(f.session).await.unwrap();
    let amend = approvals
        .iter()
        .find(|a| a.action == "plan.amend")
        .expect("the amendment waits for a decision");
    assert_eq!(amend.decision, ApprovalDecision::Pending);
    let events = f.events().await;
    let waiting = events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::AwaitingHumanDecision { reason } if e.task_id == Some(root.id) => {
                Some(reason.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert!(
        waiting[0].contains("removes or changes a gate check of a started milestone"),
        "{}",
        waiting[0]
    );
    // No reviewer was asked: a person's decision is never replaced.
    assert_eq!(
        f.team
            .calls("Lead", &Kind::ActionReview("plan.amend".into()))
            .await,
        0
    );

    // The person approves; the gate changes as they decided.
    f.engine
        .decide_approval(amend.id, ApprovalDecision::ApprovedOnce)
        .await
        .unwrap();
    let milestone = f.repo.milestones(root.id).await.unwrap().remove(0);
    assert!(milestone.gate_checks.is_empty(), "{}", f.dump().await);
}

#[tokio::test]
async fn changing_a_gate_check_of_an_active_milestone_waits_for_a_person() {
    let f = fixture(
        options(),
        plan_then_amend(serde_json::json!({"operations":[
            {"op":"gates","checks":[["test","-e","db"]]}
        ]})),
    )
    .await;
    let root = f.start("Build the items service").await;
    amend_while_active(&f, root.id).await;
    f.settle().await;
    let milestone = f.repo.milestones(root.id).await.unwrap().remove(0);
    assert_eq!(milestone.gate_checks[0].args, ["-d", "db"]);
    assert!(f.events().await.iter().any(|e| matches!(
        &e.kind,
        CanonicalEventKind::AwaitingHumanDecision { reason }
            if reason.contains("gate check of a started milestone")
    )));
}

#[tokio::test]
async fn adding_a_gate_check_is_automatic() {
    let f = fixture(
        options(),
        plan_then_amend(serde_json::json!({"operations":[
            {"op":"gates","checks":[["test","-d","db"],["test","-d","."]]}
        ]})),
    )
    .await;
    let root = f.start("Build the items service").await;
    amend_while_active(&f, root.id).await;
    let milestone = f.repo.milestones(root.id).await.unwrap().remove(0);
    assert_eq!(milestone.gate_checks.len(), 2, "{}", f.dump().await);
    assert!(
        !f.events()
            .await
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::AwaitingHumanDecision { .. }))
    );
}
