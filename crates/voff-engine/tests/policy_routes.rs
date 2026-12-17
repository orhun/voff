//! Phase 1: the policy rule table decides who approves each action.
mod common;

use common::work::*;
use common::*;
use voff_core::*;
use voff_storage::Repository;

/// A project that parses JavaScript, accepts JSON files after a no-op
/// check, and allow-lists running app.js and (deliberately) installing
/// packages.
fn project_policy(root: &std::path::Path) {
    std::fs::create_dir_all(root.join(".voff")).unwrap();
    std::fs::write(
        root.join(voff_engine::PROJECT_POLICY_PATH),
        r#"{
            "checks": [
                {"extensions": ["js"], "program": "node", "args": ["--check", "{file}"]},
                {"extensions": ["json"], "program": "true", "args": ["{file}"]}
            ],
            "allowed_commands": [["node", "app.js"], ["npm", "install", "*"]]
        }"#,
    )
    .unwrap();
    std::fs::write(root.join("package.json"), "{\"name\": \"app\"}\n").unwrap();
}

fn reviews(log: &[(TaskId, String, Kind)], action: &str) -> usize {
    log.iter()
        .filter(|(_, _, kind)| matches!(kind, Kind::ActionReview(a) if a.starts_with(action)))
        .count()
}

/// Owned, checked patches and allow-listed commands run without the Lead;
/// only the completion, with its diff and evidence, is reviewed.
#[tokio::test]
async fn checked_patches_and_allow_listed_commands_need_no_review() {
    let run = start_in(project_policy, |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate_or_accept(c)),
        (Kind::Work, "Api") => Some(worker_after_read(c, true)),
        _ => None,
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    let log = run.team.log.lock().await.clone();
    assert_eq!(reviews(&log, "file.patch"), 0, "{log:#?}");
    assert_eq!(reviews(&log, "process.test"), 0, "{log:#?}");
    assert_eq!(reviews(&log, "task.complete"), 1, "{log:#?}");
    // That review sees the full diff and the evidence.
    let review = run
        .capture
        .requests
        .lock()
        .await
        .iter()
        .map(common::capture::text)
        .find(|text| text.contains("Review this exact action: task.complete"))
        .unwrap();
    assert!(review.contains("+const greeting = \"hi\";"), "{review}");
    assert!(review.contains("-const greeting = \"hello\";"), "{review}");
    assert!(review.contains("hi"), "{review}");
}

/// A patch no project check covers is risky: the Lead reviews it.
#[tokio::test]
async fn an_unchecked_patch_goes_to_the_lead() {
    let run = start_in(project_policy, |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(call(
            "task.delegate",
            serde_json::json!({
                "target_agent": "Api",
                "objective": "Document the greeting in NOTES.md.",
                "owned_paths": ["NOTES.md"],
                "acceptance_criteria": ["NOTES.md describes the greeting"],
            }),
        )),
        (Kind::Work, "Api") if !patched(c) => Some(calls(&[(
            "file.patch",
            serde_json::json!({"path": "NOTES.md", "replacement": "The app says hello.\n"}),
        )])),
        (Kind::Work, "Api") => Some(complete(
            c,
            &own_artifacts(c, "task_checkpoint")
                .iter()
                .map(|a| a.id)
                .collect::<Vec<_>>(),
        )),
        _ => None,
    })
    .await;
    let _ = run.drive().await;
    let log = run.team.log.lock().await.clone();
    assert_eq!(reviews(&log, "file.patch"), 1, "{log:#?}");
}

/// A dependency change needs a person. Every automatic path is open here:
/// the patch passes its project check, a Lead that approves everything is
/// one call away, the supervisor keeps running, and a test is queued
/// behind it. None of them approves it; it waits, announced, until a
/// person decides.
#[tokio::test]
async fn a_person_only_action_is_never_approved_automatically() {
    let run = start_in(project_policy, |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(call(
            "task.delegate",
            serde_json::json!({
                "target_agent": "Api",
                "objective": "Add a start script.",
                "owned_paths": ["package.json", "app.js"],
                "acceptance_criteria": ["package.json has a start script"],
            }),
        )),
        (Kind::Work, "Api") if !patched(c) => Some(calls(&[
            (
                "file.patch",
                serde_json::json!({"path": "package.json", "replacement": "{\"name\": \"app\", \"dependencies\": {\"left-pad\": \"1\"}}\n"}),
            ),
            node_test(),
        ])),
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        // Approve anything the Lead is shown.
        _ => None,
    })
    .await;
    let _ = run.drive().await;
    for _ in 0..5 {
        run.engine.heartbeat_tick(3).await.unwrap();
    }
    let child = run.child().await.id;
    let approvals = run.repo.approvals(run.session).await.unwrap();
    let manifest = approvals
        .iter()
        .find(|a| a.action == "file.patch")
        .expect("the patch asked for approval");
    assert_eq!(manifest.decision, ApprovalDecision::Pending);
    assert_eq!(run.status(child).await, TaskStatus::WaitingApproval);
    let log = run.team.log.lock().await.clone();
    assert_eq!(reviews(&log, "file.patch"), 0, "the Lead is never asked");
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("package.json")).unwrap(),
        "{\"name\": \"app\"}\n"
    );
    let events = run.events().await;
    let announced = events
        .iter()
        .filter(|e| {
            e.task_id == Some(child)
                && matches!(&e.kind, CanonicalEventKind::AwaitingHumanDecision { reason }
                    if reason.contains("person: dependency change"))
        })
        .count();
    assert_eq!(announced, 1, "announced once");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::ProcessFinished { .. })),
        "the queued test waits behind the person's decision"
    );
    // A person approves: the patch is applied and the work goes on.
    run.engine
        .decide_approval(manifest.id, ApprovalDecision::ApprovedOnce)
        .await
        .unwrap();
    assert!(
        std::fs::read_to_string(run.dir.path().join("package.json"))
            .unwrap()
            .contains("left-pad")
    );
}

/// Allow-listing a command does not lift a person-only rule.
#[tokio::test]
async fn an_allow_listed_dependency_install_still_needs_a_person() {
    let run = start_in(project_policy, |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate_or_accept(c)),
        (Kind::Work, "Api") => Some(calls(&[(
            "process.test",
            serde_json::json!({"program": "npm", "args": ["install", "left-pad"], "purpose": "Install", "verification": false}),
        )])),
        _ => None,
    })
    .await;
    let _ = run.drive().await;
    let approvals = run.repo.approvals(run.session).await.unwrap();
    let install = approvals
        .iter()
        .find(|a| a.action == "process.test")
        .unwrap();
    assert_eq!(install.decision, ApprovalDecision::Pending);
    let log = run.team.log.lock().await.clone();
    assert_eq!(reviews(&log, "process.test"), 0);
    assert!(
        !run.events()
            .await
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::ProcessFinished { .. }))
    );
}

/// The narrow rule: one unchecked file is enough to send the whole patch
/// set to the Lead, even when its other files passed their checks.
#[tokio::test]
async fn a_patch_with_one_unchecked_file_goes_to_the_lead() {
    let run = start_in(project_policy, |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(call(
            "task.delegate",
            serde_json::json!({
                "target_agent": "Api",
                "objective": "Change the greeting and note it.",
                "owned_paths": ["app.js", "NOTES.md"],
                "acceptance_criteria": ["app.js prints hi"],
            }),
        )),
        (Kind::Work, "Api") if !patched(c) => Some(calls(&[(
            "file.patch",
            serde_json::json!({"patches": [
                {"path": "app.js", "replacement": CHANGED},
                {"path": "NOTES.md", "replacement": "The app says hi.\n"}
            ]}),
        )])),
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        _ => None,
    })
    .await;
    let _ = run.drive().await;
    let log = run.team.log.lock().await.clone();
    assert_eq!(reviews(&log, "file.patch"), 1, "{log:#?}");
}
