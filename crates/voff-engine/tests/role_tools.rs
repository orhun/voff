//! Phase 4 (A2): each request offers only the tools its role and item can
//! use. A worker never gets the planning tools, a reviewer gets only its
//! verdict, and a Planner whose work is delegated is not offered
//! file.patch or task.answer. A root without a plan is not offered
//! message.send: it has no one to write to. Calling a tool the turn did
//! not offer is refused and runs nothing.
mod common;
use common::capture::text;
use common::work::*;
use common::*;
use voff_core::*;
use voff_provider::CanonicalRequest;
use voff_storage::Repository;

fn names(request: &CanonicalRequest) -> Vec<String> {
    let mut names = request
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn has(request: &CanonicalRequest, tool: &str) -> bool {
    request.tools.iter().any(|t| t.name == tool)
}

fn lead_then_worker(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate_or_accept(c)),
        (Kind::Work, "Api") => Some(worker_after_read(c, true)),
        _ => None,
    }
}

#[tokio::test]
async fn each_role_is_offered_only_its_tools() {
    let run = start(lead_then_worker).await;
    run.drive().await;
    run.assert_completed().await;
    let requests = run.capture.requests.lock().await.clone();
    let child = run.child().await.id;
    let lead = requests
        .iter()
        .filter(|r| r.task_id == run.root && !has(r, "workflow.decide"))
        .collect::<Vec<_>>();
    assert_eq!(lead.len(), 2);
    // Before it delegates, the Lead may still do the work itself or answer
    // directly.
    for tool in ["task.delegate", "file.patch", "process.test", "task.answer"] {
        assert!(has(lead[0], tool), "{tool}: {:?}", names(lead[0]));
    }
    // Without a plan it has no one to write to: no message.send until it
    // has delegated.
    assert!(!has(lead[0], "message.send"), "{:?}", names(lead[0]));
    assert!(has(lead[1], "message.send"), "{:?}", names(lead[1]));
    // Once its work is delegated it plans, verifies and completes: no
    // patching and no direct answer.
    assert!(!has(lead[1], "file.patch"), "{:?}", names(lead[1]));
    assert!(!has(lead[1], "task.answer"), "{:?}", names(lead[1]));
    for tool in ["task.delegate", "process.test", "task.complete"] {
        assert!(has(lead[1], tool), "{tool}: {:?}", names(lead[1]));
    }
    // The worker gets its own tools and the work protocol, never the
    // planning tools.
    let worker = requests
        .iter()
        .filter(|r| r.task_id == child && !has(r, "workflow.decide"))
        .collect::<Vec<_>>();
    assert!(!worker.is_empty());
    for request in &worker {
        assert_eq!(
            names(request),
            [
                "file.patch",
                "file.read",
                "message.send",
                "process.test",
                "task.blocked",
                "task.complete"
            ]
        );
    }
    // A reviewer gets its verdict only.
    let reviews = requests
        .iter()
        .filter(|r| has(r, "workflow.decide"))
        .collect::<Vec<_>>();
    assert!(!reviews.is_empty());
    assert!(reviews.iter().all(|r| names(r) == ["workflow.decide"]));
}

#[tokio::test]
async fn a_planner_calling_a_tool_it_was_not_offered_is_refused() {
    let run = start(|c| match (&c.kind, c.agent) {
        // The Lead, its work delegated, tries to patch the workspace
        // itself before completing.
        (Kind::Work, "Lead") if !latest_children(c).is_empty() && c.nth == 1 => Some(calls(&[(
            "file.patch",
            serde_json::json!({"path": "other.js", "replacement": "// changed by the Lead\n"}),
        )])),
        _ => lead_then_worker(c),
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("other.js")).unwrap(),
        "// not owned\n"
    );
    let approvals = run.repo.approvals(run.session).await.unwrap();
    assert!(
        !approvals
            .iter()
            .any(|a| a.task_id == run.root && a.action == "file.patch"),
        "{approvals:?}"
    );
    let feedback = run
        .repo
        .artifacts()
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.producer == run.root && a.kind == "workflow_feedback")
        .map(|a| a.preview)
        .collect::<Vec<_>>();
    assert!(
        feedback
            .iter()
            .any(|f| f.contains("Voff did not run file.patch") && f.contains("delegated")),
        "{feedback:?}"
    );
    // The Lead was told, in its next request.
    let lead = run
        .capture
        .work_requests()
        .await
        .into_iter()
        .filter(|r| r.task_id == run.root)
        .collect::<Vec<_>>();
    assert!(text(lead.last().unwrap()).contains("Voff did not run file.patch"));
}

#[tokio::test]
async fn a_worker_cannot_amend_the_plan() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", phase_one_plan())),
        (Kind::Work, "Api") if c.nth == 0 => Some(call(
            "plan.amend",
            serde_json::json!({"operations": [{"op": "cancel", "item": "ui", "reason": "not needed"}]}),
        )),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    let api = f.child(root.id, "api").await;
    let requests = f.team.log.lock().await.clone();
    assert!(requests.iter().any(|(task, _, _)| *task == api.id));
    let events = f.events().await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::PlanAmended { .. })),
        "{}",
        f.dump().await
    );
    assert!(
        !f.repo
            .approvals(f.session)
            .await
            .unwrap()
            .iter()
            .any(|a| a.action == "plan.amend")
    );
    assert_ne!(
        f.status(f.child(root.id, "ui").await.id).await,
        TaskStatus::Cancelled
    );
}

/// A root without a plan that sends a message anyway is told it has no one
/// to write to, and nothing is sent.
#[tokio::test]
async fn a_root_without_a_plan_is_not_offered_messages() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() && c.nth == 0 => Some(calls(&[(
            "message.send",
            serde_json::json!({"kind": "status_report", "body": "Starting."}),
        )])),
        _ => lead_then_worker(c),
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    let events = run.repo.events(run.session).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::MessageSent { .. })),
        "a message was sent"
    );
    let lead = run
        .capture
        .work_requests()
        .await
        .into_iter()
        .filter(|r| r.task_id == run.root)
        .collect::<Vec<_>>();
    assert!(
        lead.iter()
            .any(|r| text(r).contains("Voff did not run message.send: you have no plan yet")),
        "the Lead was not told"
    );
}
