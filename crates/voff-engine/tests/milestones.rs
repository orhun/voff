//! Milestone plans (Phase 2, A4).
//!
//! EXP-5 (reconstructed: the original audit file is not in the
//! repository): a project too large for one plan. The Lead plans the
//! database schema, then the API on top of it, as two task.delegate plans.
//! Before milestones the second plan was rejected when it was dispatched
//! ("task already dispatched a plan; do not duplicate work"), so the API was
//! never built. Now the second plan becomes the next milestone: its items
//! wait until every item of the first milestone is done, then run.
mod common;
use common::*;
use std::{sync::Arc, time::Duration};
use voff_core::*;
use voff_storage::Repository;

fn schema_plan() -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"db/schema.sql defines table items(id, name).",
        "proposals":[
            {"target_agent":"Api","objective":"schema","owned_paths":["db"],"acceptance_criteria":["schema written"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"check schema","acceptance_criteria":["schema loads"]}
    })
}

fn api_plan() -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"api/items reads table items from db/schema.sql.",
        "proposals":[
            {"target_agent":"Api","objective":"endpoint","owned_paths":["api"],"acceptance_criteria":["endpoint written"]},
            {"target_agent":"Ui","objective":"client","owned_paths":["ui"],"acceptance_criteria":["client written"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"check api","acceptance_criteria":["api serves items"]}
    })
}

/// The Lead's first turn: both plans, in order.
fn two_plans(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(Ok(vec![
            voff_provider::ProviderEvent::ToolRequest(voff_provider::StructuredToolRequest {
                id: ToolCallId::new(),
                name: "task.delegate".into(),
                arguments_json: schema_plan().to_string(),
            }),
            voff_provider::ProviderEvent::ToolRequest(voff_provider::StructuredToolRequest {
                id: ToolCallId::new(),
                name: "task.delegate".into(),
                arguments_json: api_plan().to_string(),
            }),
            voff_provider::ProviderEvent::Completed,
        ])),
        _ => None,
    }
}

#[tokio::test]
async fn exp5_the_second_plan_becomes_the_next_milestone() {
    let f = fixture(Options::default(), two_plans).await;
    let root = f.start("Build the items service").await;
    f.drive(root.id).await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );

    let milestones = f.repo.milestones(root.id).await.unwrap();
    assert_eq!(
        milestones
            .iter()
            .map(|m| (m.order, m.status))
            .collect::<Vec<_>>(),
        [(1, MilestoneStatus::Passed), (2, MilestoneStatus::Passed)],
        "{}",
        f.dump().await
    );
    let children = f.children(root.id).await;
    let of = |milestone: &Milestone| {
        children
            .iter()
            .filter(|c| c.milestone == Some(milestone.id))
            .map(|c| objective(c).to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        of(&milestones[0]),
        ["check schema", "schema"].map(String::from).into()
    );
    assert_eq!(
        of(&milestones[1]),
        ["check api", "client", "endpoint"].map(String::from).into()
    );
    assert!(children.iter().all(|c| c.status == TaskStatus::Completed));

    // No item of the second milestone started before every item of the
    // first one was done.
    let events = f.repo.events(f.session).await.unwrap();
    let position = |id: TaskId, to: TaskStatus| {
        events.iter().position(|e| {
            e.task_id == Some(id)
                && matches!(e.kind, CanonicalEventKind::TaskTransition { to: t, .. } if t == to)
        })
    };
    let first_done = children
        .iter()
        .filter(|c| c.milestone == Some(milestones[0].id))
        .filter_map(|c| position(c.id, TaskStatus::Completed))
        .max()
        .unwrap();
    for item in children
        .iter()
        .filter(|c| c.milestone == Some(milestones[1].id))
    {
        let started = position(item.id, TaskStatus::Running).unwrap();
        assert!(started > first_done, "{} started early", objective(item));
    }
    // And the plan was never rejected as a duplicate.
    assert!(!events.iter().any(|e| matches!(
        &e.kind,
        CanonicalEventKind::ProviderWarning(text) | CanonicalEventKind::ProviderFailed(text)
            if text.contains("already dispatched")
    )));
}

/// Without milestones a single plan still runs as before, now as
/// milestone 1.
#[tokio::test]
async fn a_single_plan_is_milestone_one() {
    let f = fixture(Options::default(), |_| None).await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let milestones = f.repo.milestones(root.id).await.unwrap();
    assert_eq!(milestones.len(), 1);
    assert_eq!(milestones[0].status, MilestoneStatus::Passed);
    assert!(
        f.children(root.id)
            .await
            .iter()
            .all(|c| c.milestone == Some(milestones[0].id))
    );
    let _ = Duration::ZERO;
}

/// The ID of the child with this objective.
fn child_id(c: &Call<'_>, objective_text: &str) -> String {
    c.tasks
        .iter()
        .find(|t| t.parent == Some(c.task.id) && objective(t) == objective_text)
        .map(|t| t.id.to_string())
        .unwrap()
}

/// The Lead plans (api, ui, integrate). The api item asks it a blocking
/// question on its first turn, which gives the Lead a turn inside the
/// milestone: it sends `amendment` with its answer.
fn plan_then(
    amendment: impl Fn(&Call<'_>) -> serde_json::Value + Send + Sync + 'static,
) -> impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static {
    move |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", phase_one_plan())),
        (Kind::Work, "Lead") => lead_answers_with(c, |c| ("plan.amend", amendment(c))),
        _ => asks_planner(c, "Api"),
    }
}

/// Dispatch the plan and run it: the api item's question gives the Lead its
/// turn inside the milestone, while the integration still waits for api.
async fn plan_and_amend(f: &Fixture, root: TaskId) {
    f.drive(root).await;
    f.settle().await;
    assert!(
        f.team.calls("Lead", &Kind::Work).await >= 2,
        "{}",
        f.dump().await
    );
}

fn plan_events(events: &[CanonicalEvent], root: TaskId) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.task_id == Some(root))
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::PlanAmended { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .collect()
}

/// plan.amend adds an item to the current milestone; the milestone (and
/// the root) finish only once that item is done too.
#[tokio::test]
async fn an_amendment_adds_an_item_to_the_current_milestone() {
    let f = fixture(
        Options {
            max_children: Some(6),
            ..Options::default()
        },
        plan_then(|_| {
            serde_json::json!({"operations":[
                {"op":"add","target_agent":"Ui","objective":"docs","owned_paths":["docs"],"acceptance_criteria":["docs written"]}
            ]})
        }),
    )
    .await;
    let root = f.start("Build the app").await;
    plan_and_amend(&f, root.id).await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let milestones = f.repo.milestones(root.id).await.unwrap();
    assert_eq!(milestones.len(), 1);
    assert_eq!(milestones[0].status, MilestoneStatus::Passed);
    let children = f.children(root.id).await;
    let docs = children.iter().find(|c| objective(c) == "docs").unwrap();
    assert_eq!(docs.milestone, Some(milestones[0].id));
    assert_eq!(docs.owned_paths(), [std::path::PathBuf::from("docs")]);
    assert_eq!(docs.status, TaskStatus::Completed);
    let events = f.events().await;
    assert_eq!(plan_events(&events, root.id).len(), 1);
    // The milestone passed after the added item completed.
    let docs_done = events
        .iter()
        .position(|e| {
            e.task_id == Some(docs.id)
                && matches!(
                    e.kind,
                    CanonicalEventKind::TaskTransition {
                        to: TaskStatus::Completed,
                        ..
                    }
                )
        })
        .unwrap();
    let passed = events
        .iter()
        .position(|e| {
            matches!(
                e.kind,
                CanonicalEventKind::MilestoneTransition {
                    to: MilestoneStatus::Passed,
                    ..
                }
            )
        })
        .unwrap();
    assert!(docs_done < passed);
}

/// Splitting a waiting item hands its prerequisites to the new items and
/// withdraws it; the plan finishes without it.
#[tokio::test]
async fn an_amendment_splits_a_waiting_item() {
    let f = fixture(
        Options {
            max_children: Some(6),
            ..Options::default()
        },
        plan_then(|c| {
            serde_json::json!({"operations":[
                {"op":"split","item":child_id(c, "integrate"),"into":[
                    {"target_agent":"Integrator","objective":"integrate api","acceptance_criteria":["api value matches"]},
                    {"target_agent":"Integrator","objective":"integrate ui","acceptance_criteria":["ui value matches"]}
                ]}
            ]})
        }),
    )
    .await;
    let root = f.start("Build the app").await;
    plan_and_amend(&f, root.id).await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let children = f.children(root.id).await;
    let find = |name: &str| children.iter().find(|c| objective(c) == name).unwrap();
    assert_eq!(find("integrate").status, TaskStatus::Cancelled);
    let dependencies = f.repo.dependencies().await.unwrap();
    for part in ["integrate api", "integrate ui"] {
        let part = find(part);
        assert_eq!(part.status, TaskStatus::Completed);
        for prerequisite in ["api", "ui"] {
            assert!(dependencies.contains(&TaskDependency {
                task_id: part.id,
                depends_on: find(prerequisite).id
            }));
        }
    }
    assert!(
        !dependencies
            .iter()
            .any(|d| d.task_id == find("integrate").id)
    );
    assert_eq!(
        f.repo.milestones(root.id).await.unwrap()[0].status,
        MilestoneStatus::Passed
    );
}

/// An amendment that would let two items write the same paths at once, or
/// create a cycle, is rejected with the reason and changes nothing.
#[tokio::test]
async fn an_invalid_amendment_is_rejected_with_its_reason() {
    for (amendment, reason) in [
        (
            Arc::new(|_: &Call<'_>| {
                serde_json::json!({"operations":[
                    {"op":"add","target_agent":"Ui","objective":"also api","owned_paths":["api/v2"],"acceptance_criteria":["done"]}
                ]})
            }) as Arc<dyn Fn(&Call<'_>) -> serde_json::Value + Send + Sync>,
            "overlapping owned_paths",
        ),
        (
            Arc::new(|c: &Call<'_>| {
                serde_json::json!({"operations":[
                    {"op":"depend","item":child_id(c, "api"),"on":child_id(c, "integrate")}
                ]})
            }),
            "cycle",
        ),
        // The api item asked the question, so it has started: a started
        // item cannot be cancelled. (A waiting item with live dependents is
        // refused too; WorkGraph's each_rule_names_its_reason covers that.)
        (
            Arc::new(
                |c: &Call<'_>| serde_json::json!({"operations":[{"op":"cancel","item":child_id(c, "api"),"reason":"the ui covers it"}]}),
            ),
            "has started or finished",
        ),
    ] {
        let options = Options {
            max_children: Some(6),
            ..Options::default()
        };
        let f = fixture(options, plan_then(move |c| amendment(c))).await;
        let root = f.start("Build the app").await;
        plan_and_amend(&f, root.id).await;
        let events = f.events().await;
        let dump = f.dump().await;
        let feedback = events
            .iter()
            .filter(|e| e.task_id == Some(root.id))
            .find_map(|e| match &e.kind {
                CanonicalEventKind::ProviderWarning(text) if text.contains("plan.amend") => {
                    Some(text.clone())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no feedback\n{dump}"));
        // A reason may name alternatives, separated by "|".
        assert!(
            reason.split('|').any(|reason| feedback.contains(reason)),
            "{feedback}"
        );
        assert!(
            feedback.contains("Nothing in the plan changed"),
            "{feedback}"
        );
        assert!(plan_events(&events, root.id).is_empty());
        assert_eq!(f.children(root.id).await.len(), 3);
        assert!(
            !f.repo
                .approvals(f.session)
                .await
                .unwrap()
                .iter()
                .any(|a| a.action == "plan.amend")
        );
    }
}

/// A rejected plan's feedback no longer says a second plan is impossible:
/// it says a plan becomes the next milestone and that plan.amend changes
/// the current one.
#[tokio::test]
async fn plan_rejection_feedback_points_to_the_next_milestone_or_an_amendment() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => {
            let mut plan = phase_one_plan();
            plan["proposals"][1]["owned_paths"] = serde_json::json!(["api/ui"]);
            Some(call("task.delegate", plan))
        }
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.engine.run_task(root.id).await.unwrap();
    let feedback = f
        .events()
        .await
        .into_iter()
        .find_map(|e| match e.kind {
            CanonicalEventKind::ProviderWarning(text) if text.contains("task.delegate plan") => {
                Some(text)
            }
            _ => None,
        })
        .unwrap();
    assert!(feedback.contains("must not overlap"), "{feedback}");
    assert!(
        feedback.contains("becomes the next milestone"),
        "{feedback}"
    );
    assert!(feedback.contains("plan.amend"), "{feedback}");
    assert!(
        !feedback.contains("Re-planning is not possible"),
        "{feedback}"
    );
}
