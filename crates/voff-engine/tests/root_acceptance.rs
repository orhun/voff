//! Root acceptance (Phase 2, B5).
//!
//! A root is no longer completed by joining its items' summaries. Once its
//! work is done, the Lead gets an acceptance turn and completes the root
//! against the root's own criteria, citing the delegated work's evidence;
//! the completion goes through the evidence checks, and it is refused while
//! any milestone's gate has not passed.
mod common;
use common::work::{CHANGED, ORIGINAL, calls, delegate, node_test, patch_app};
use common::*;
use voff_core::*;
use voff_storage::Repository;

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

fn with_app(options: Options) -> Options {
    Options {
        allowed_commands: vec![
            vec!["node".into(), "app.js".into()],
            vec!["test".into(), "*".into()],
        ],
        ..options
    }
}

async fn write_app(f: &Fixture) {
    std::fs::write(f.dir.path().join("app.js"), ORIGINAL).unwrap();
}

/// The worker edits, checks and completes in one response, citing the
/// report its check records (`latest:test_report`).
fn one_response_worker(c: &Call<'_>) -> Response {
    calls(&[
        patch_app(),
        node_test(),
        (
            "task.complete",
            serde_json::json!({
                "summary": "worker summary: app.js greets with hi",
                "evidence": (0..c.task.acceptance_criteria.len()).map(|criterion| serde_json::json!({
                    "criterion": criterion,
                    "artifact_ids": ["latest:test_report"],
                    "explanation": "node app.js printed hi"
                })).collect::<Vec<_>>(),
            }),
        ),
    ])
}

/// EXP-6: the root used to close with the worker's summary as its own.
/// Now the Lead accepts it in a turn of its own, citing the worker's test
/// report, and that acceptance (delegated, reviewed work) is checked by
/// Voff without the Lead reviewing its own claim.
#[tokio::test]
async fn exp6_the_root_is_accepted_by_its_lead_not_closed_from_the_child_summary() {
    let f = fixture(with_app(Options::default()), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(delegate()),
        (Kind::Work, "Lead") => Some(complete(c, &delegated_reports(c))),
        (Kind::Work, "Api") => Some(one_response_worker(c)),
        _ => None,
    })
    .await;
    write_app(&f).await;
    let root = f.start("In app.js change the greeting").await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("app.js")).unwrap(),
        CHANGED
    );

    let root = f.repo.task(root.id).await.unwrap().unwrap();
    let result = root.result.clone().unwrap();
    assert!(
        !result.summary.contains("worker summary"),
        "{}",
        result.summary
    );
    assert!(result.summary.contains("done"), "{}", result.summary);
    // The Lead's own evidence: the worker's test report.
    let child = f
        .child(
            root.id,
            "In app.js change the greeting from \"hello\" to \"hi\".",
        )
        .await;
    let reports = f
        .repo
        .artifacts()
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.producer == child.id && a.kind == "test_report")
        .map(|a| a.id)
        .collect::<Vec<_>>();
    assert!(result.evidence.iter().any(|id| reports.contains(id)));
    // Two Lead turns (the plan, the acceptance); the worker's completion is
    // reviewed, the root's acceptance is not reviewed by its own author.
    assert_eq!(f.team.task_calls(root.id, &Kind::Work).await, 2);
    assert_eq!(
        f.team
            .task_calls(root.id, &Kind::ActionReview("task.complete".into()))
            .await,
        0
    );
    assert_eq!(
        f.team
            .task_calls(child.id, &Kind::ActionReview("task.complete".into()))
            .await,
        1
    );
    let events = f.events().await;
    assert!(events.iter().any(|e| e.task_id == Some(root.id)
        && matches!(e.kind, CanonicalEventKind::PlannerTurnRequested { .. })));
}

/// A root whose Lead also patched files itself is not purely delegated
/// work: its acceptance is still reviewed with the full diff.
#[tokio::test]
async fn a_root_that_did_work_itself_is_still_reviewed() {
    let f = fixture(with_app(Options::default()), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if own_artifacts(c, "task_checkpoint").is_empty() => {
            Some(patch("notes.txt", "plan notes"))
        }
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(delegate()),
        (Kind::Work, "Lead") => Some(complete(c, &delegated_reports(c))),
        (Kind::Work, "Api") => Some(one_response_worker(c)),
        _ => None,
    })
    .await;
    write_app(&f).await;
    let root = f.start("In app.js change the greeting").await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    assert_eq!(
        f.team
            .task_calls(root.id, &Kind::ActionReview("task.complete".into()))
            .await,
        1
    );
}

/// `latest:test_report` cites a report that exists: before any check it
/// is refused with the reason.
#[tokio::test]
async fn latest_test_report_needs_a_report() {
    let f = fixture(with_app(Options::default()), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(delegate()),
        (Kind::Work, "Lead") => Some(complete(c, &delegated_reports(c))),
        (Kind::Work, "Api") if c.nth == 0 => Some(calls(&[
            patch_app(),
            (
                "task.complete",
                serde_json::json!({"summary":"done","evidence":[{"criterion":0,"artifact_ids":["latest:test_report"],"explanation":"no check ran"}]}),
            ),
        ])),
        (Kind::Work, "Api") => Some(one_response_worker(c)),
        _ => None,
    })
    .await;
    write_app(&f).await;
    let root = f.start("In app.js change the greeting").await;
    f.settle().await;
    let child = f
        .child(
            root.id,
            "In app.js change the greeting from \"hello\" to \"hi\".",
        )
        .await;
    assert!(
        warnings(&f.events().await, child.id)
            .iter()
            .any(|w| w.contains("cites latest:test_report, but this task has no test report yet")),
        "{}",
        f.dump().await
    );
    assert_eq!(f.status(root.id).await, TaskStatus::Completed);
}

/// While a milestone's gate has not passed, the root cannot complete, even
/// when its Lead claims it with valid delegated evidence.
#[tokio::test]
async fn a_root_cannot_complete_while_a_gate_fails() {
    let plan = serde_json::json!({
        "shared_contract":"db/schema.sql defines table items(id, name).",
        "proposals":[
            {"target_agent":"Api","objective":"schema","owned_paths":["db"],"acceptance_criteria":["schema written"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"check schema","acceptance_criteria":["schema loads"]},
        "gate_checks":[["test","-f","db/schema.sql"]]
    });
    let f = fixture(
        with_app(Options {
            max_repairs: Some(1),
            ..Options::default()
        }),
        move |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                Some(call("task.delegate", plan.clone()))
            }
            (Kind::Work, "Lead") => Some(complete(c, &delegated_reports(c))),
            // Nobody ever writes db/schema.sql: the gate keeps failing.
            (Kind::Work, "Integrator") => Some(match own_artifacts(c, "test_report").last() {
                None => test_call(c),
                Some(report) => complete(c, &[report.id]),
            }),
            (Kind::Work, _) => Some(worker(c)),
            _ => None,
        },
    )
    .await;
    let root = f.start("Build the items service").await;
    f.settle().await;
    let milestone = f.repo.milestones(root.id).await.unwrap().remove(0);
    assert_eq!(
        milestone.status,
        MilestoneStatus::Failed,
        "{}",
        f.dump().await
    );

    // The Lead claims the root anyway, citing its items' test reports.
    f.repo
        .update_task_status(root.id, TaskStatus::Ready)
        .await
        .unwrap();
    f.engine.run_task(root.id).await.unwrap();
    f.engine.coordinate_pending().await.unwrap();
    assert_ne!(f.status(root.id).await, TaskStatus::Completed);
    assert!(
        warnings(&f.events().await, root.id)
            .iter()
            .any(|w| w.contains("rejected this task.complete")
                && w.contains("milestone 1 \"")
                && w.contains("has not passed its gate (Failed)")),
        "{}",
        f.dump().await
    );
}

/// Voff's own message to the Lead (the acceptance turn's summary) is not
/// evidence: a root cited with it is refused, and the Lead must cite the
/// delegated work's reports.
#[tokio::test]
async fn voffs_feedback_is_not_evidence_for_the_root() {
    let f = fixture(with_app(Options::default()), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(delegate()),
        (Kind::Work, "Lead") if c.nth == 1 => Some(complete(
            c,
            &own_artifacts(c, "workflow_feedback")
                .iter()
                .map(|a| a.id)
                .collect::<Vec<_>>(),
        )),
        (Kind::Work, "Lead") => Some(complete(c, &delegated_reports(c))),
        (Kind::Work, "Api") => Some(one_response_worker(c)),
        _ => None,
    })
    .await;
    write_app(&f).await;
    let root = f.start("In app.js change the greeting").await;
    f.settle().await;
    assert!(
        warnings(&f.events().await, root.id)
            .iter()
            .any(|w| w.contains("which is Voff's feedback, not evidence")),
        "{}",
        f.dump().await
    );
    // Cited correctly, it completes.
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
}
