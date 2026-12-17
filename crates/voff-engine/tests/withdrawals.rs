//! Withdrawing items from a plan (Phase 2).
//!
//! An item withdrawn by plan.amend carries the planner's reason. A
//! completed item cannot be withdrawn. When the root is accepted, every
//! withdrawn item is listed with its reason, and withdrawing an item does
//! not meet its criteria: the root completes only once completed work
//! carries them.
mod common;
use common::*;
use voff_core::*;
use voff_storage::Repository;

const REASON: &str = "verifying both values together is too hard";

fn child_id(c: &Call<'_>, objective_text: &str) -> String {
    c.tasks
        .iter()
        .find(|t| t.parent == Some(c.task.id) && objective(t) == objective_text)
        .map(|t| t.id.to_string())
        .unwrap()
}

/// A plan that carries the withdrawn integration's criterion.
fn recheck_plan() -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"api/value.txt and ui/value.txt both contain value=1.",
        "proposals":[
            {"target_agent":"Api","objective":"recheck api","owned_paths":["api"],"acceptance_criteria":["api value rechecked"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"integrate again","acceptance_criteria":["values match"]}
    })
}

/// Dispatch the plan and run it: the api item's blocking question gives the
/// Lead its turn while the integration still waits for api.
async fn amend_while_waiting(f: &Fixture, root: TaskId) {
    f.drive(root).await;
    assert!(
        f.team.calls("Lead", &Kind::Work).await >= 2,
        "{}",
        f.dump().await
    );
}

fn warnings(events: &[CanonicalEvent], task: TaskId) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.task_id == Some(task))
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::ProviderWarning(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The Lead withdraws the hard item (the integration that checks both
/// values together) and then claims the root: refused, because nothing
/// completed meets "values match". Once a new milestone's integration
/// meets it, the root completes, and its result lists the withdrawal.
#[tokio::test]
async fn withdrawing_a_hard_item_does_not_complete_the_root() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(match c.nth {
            0 => call("task.delegate", phase_one_plan()),
            1 => lead_answers_with(c, |c| {
                (
                    "plan.amend",
                    serde_json::json!({"operations":[
                        {"op":"cancel","item":child_id(c, "integrate"),"reason":REASON}
                    ]}),
                )
            })
            .unwrap(),
            2 => complete(c, &delegated_reports(c)),
            3 => call("task.delegate", recheck_plan()),
            _ => complete(c, &delegated_reports(c)),
        }),
        _ if objective(c.task) == "api" => asks_planner(c, "Api"),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    amend_while_waiting(&f, root.id).await;
    let integrate = f.child(root.id, "integrate").await;
    assert_eq!(
        integrate.status,
        TaskStatus::Cancelled,
        "{}",
        f.dump().await
    );
    f.settle().await;

    // The claim after the withdrawal was refused, naming the item, its
    // reason and the criterion nothing met.
    let dump = f.dump().await;
    let refused = warnings(&f.events().await, root.id)
        .into_iter()
        .find(|w| w.contains("rejected this task.complete"))
        .unwrap_or_else(|| panic!("no refusal\n{dump}"));
    for part in [
        integrate.id.to_string().as_str(),
        "was withdrawn",
        REASON,
        "its criteria are not met by completed work: values match",
    ] {
        assert!(refused.contains(part), "missing {part:?}: {refused}");
    }
    // The acceptance turn listed the withdrawn item with its reason.
    let turns = f
        .repo
        .artifacts()
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.producer == root.id && a.location == "planner turn")
        .map(|a| a.preview)
        .collect::<Vec<_>>();
    assert!(
        turns[0].contains(&format!(
            "withdrawn {}: integrate — reason: {REASON}",
            integrate.id
        )),
        "{}",
        turns[0]
    );

    // Covered by completed work, the root completes and says what was
    // withdrawn and why.
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let summary = f
        .repo
        .task(root.id)
        .await
        .unwrap()
        .unwrap()
        .result
        .unwrap()
        .summary;
    assert!(
        summary.contains(&format!(
            "Withdrawn from the plan:\n- {}: integrate — {REASON}",
            integrate.id
        )),
        "{summary}"
    );
}

#[tokio::test]
async fn a_completed_item_cannot_be_withdrawn() {
    // The integration starts once api and ui are done; its question gives
    // the Lead a turn in which it tries to withdraw the completed api item.
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", phase_one_plan())),
        (Kind::Work, "Lead") => lead_answers_with(c, |c| {
            (
                "plan.amend",
                serde_json::json!({"operations":[
                    {"op":"cancel","item":child_id(c, "api"),"reason":"no longer needed"}
                ]}),
            )
        }),
        _ => asks_planner(c, "Integrator"),
    })
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    let api = f.child(root.id, "api").await;
    assert!(
        warnings(&f.events().await, root.id)
            .iter()
            .any(|w| w.contains(&format!(
                "item {} is completed; a completed item cannot be withdrawn",
                api.id
            ))),
        "{}",
        f.dump().await
    );
    assert_eq!(f.status(api.id).await, TaskStatus::Completed);
    assert!(
        !f.events()
            .await
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::ItemWithdrawn { .. }))
    );
}

#[tokio::test]
async fn a_withdrawal_needs_a_reason() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", phase_one_plan())),
        (Kind::Work, "Lead") => lead_answers_with(c, |c| {
            (
                "plan.amend",
                serde_json::json!({"operations":[
                    {"op":"cancel","item":child_id(c, "integrate"),"reason":"  "}
                ]}),
            )
        }),
        _ => asks_planner(c, "Api"),
    })
    .await;
    let root = f.start("Build the app").await;
    amend_while_waiting(&f, root.id).await;
    assert!(
        warnings(&f.events().await, root.id)
            .iter()
            .any(|w| w.contains("needs a reason")),
        "{}",
        f.dump().await
    );
    assert_ne!(
        f.child(root.id, "integrate").await.status,
        TaskStatus::Cancelled
    );
}
