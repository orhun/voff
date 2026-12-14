//! Phase 3 B4: acceptance criteria are tracked by id.
//!
//! The root's criteria have stable ids (c0 is the first). A plan item
//! names the ids it delivers (`covers`); an integration item that names
//! none delivers the ones no other item of its plan names. Withdrawing an
//! item leaves its ids unmet until completed work delivers them, whatever
//! that work's criteria are worded like.
mod common;
use common::*;
use voff_core::*;

const REASON: &str = "verifying both values together is too hard";

fn child_id(c: &Call<'_>, objective_text: &str) -> String {
    c.tasks
        .iter()
        .find(|t| t.parent == Some(c.task.id) && objective(t) == objective_text)
        .map(|t| t.id.to_string())
        .unwrap()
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

/// The Lead withdraws the integration, which delivered c0. Its claim is
/// refused, naming the unmet id. The next milestone's integration words
/// its criterion differently, but it delivers c0, so the root completes.
#[tokio::test]
async fn a_reworded_criterion_counts_by_id() {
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
            3 => call(
                "task.delegate",
                serde_json::json!({
                    "shared_contract":"api/value.txt and ui/value.txt both contain value=1.",
                    "proposals":[
                        {"target_agent":"Api","objective":"recheck api","owned_paths":["api"],"acceptance_criteria":["api value rechecked"]}
                    ],
                    "integration":{"target_agent":"Integrator","objective":"compare the values","acceptance_criteria":["both files hold the same number"]}
                }),
            ),
            _ => complete(c, &delegated_reports(c)),
        }),
        _ if objective(c.task) == "api" => asks_planner(c, "Api"),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    let integrate = f.child(root.id, "integrate").await;
    assert_eq!(integrate.status, TaskStatus::Cancelled, "{dump}");
    let refused = warnings(&f.events().await, root.id)
        .into_iter()
        .find(|w| w.contains("rejected this task.complete"))
        .unwrap_or_else(|| panic!("no refusal\n{dump}"));
    assert!(
        refused.contains("values match (root criteria c0 \"The app works\")"),
        "{refused}"
    );
    // The withdrawal recorded the id it delivered.
    let recorded = f.events().await.into_iter().find_map(|e| match e.kind {
        CanonicalEventKind::ItemWithdrawn { criteria, .. } if e.task_id == Some(integrate.id) => {
            Some(criteria)
        }
        _ => None,
    });
    assert_eq!(recorded, Some(vec!["c0".to_owned()]));
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
}

/// `covers` names only the planner's own criteria.
#[tokio::test]
async fn covers_must_name_the_planners_criteria() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => {
            let mut plan = phase_one_plan();
            if c.nth == 0 {
                plan["proposals"][0]["covers"] = serde_json::json!(["c3"]);
            } else {
                plan["proposals"][0]["covers"] = serde_json::json!(["c0"]);
            }
            Some(call("task.delegate", plan))
        }
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    let refused = warnings(&f.events().await, root.id).join("\n");
    assert!(
        refused.contains("covers names \"c3\", but the criteria are c0 through c0"),
        "{refused}"
    );
    assert_eq!(f.child(root.id, "api").await.covers, ["c0"]);
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
}

/// A single delegation is one handoff, not a plan item: checks, contracts
/// and covered criteria are refused there instead of being ignored.
#[tokio::test]
async fn a_single_delegation_carries_no_plan_item_fields() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() && c.nth == 0 => Some(call(
            "task.delegate",
            serde_json::json!({"target_agent":"Api","objective":"api","acceptance_criteria":["api value written"],"covers":["c0"]}),
        )),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    let refused = warnings(&f.events().await, root.id).join("\n");
    assert!(
        refused.contains("checks, contract_refs and covers belong to the items of a plan"),
        "{refused}"
    );
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
}
