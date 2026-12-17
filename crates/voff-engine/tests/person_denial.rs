//! Phase 5: when a person denies an action only a person may approve,
//! the agent learns the rule, the file or command and how to avoid it, and
//! the same request sent again in the run is stopped without asking anyone.
mod common;

use common::*;
use std::sync::{Arc, Mutex};
use voff_core::*;
use voff_storage::Repository;

const RULE: &str = "person: dependency change";

fn adds_left_pad(version: &str) -> Response {
    patch(
        "package.json",
        &format!(r#"{{"name": "notes", "dependencies": {{"left-pad": "{version}"}}}}"#),
    )
}

fn feedback_of(artifacts: &[Artifact], task: TaskId) -> Vec<String> {
    artifacts
        .iter()
        .filter(|artifact| {
            artifact.producer == task
                && artifact.kind == "workflow_feedback"
                && artifact.location.starts_with("person.denied:")
        })
        .map(|artifact| artifact.preview.clone())
        .collect()
}

#[tokio::test]
async fn a_denied_request_sent_again_is_stopped_and_explained() {
    let transcripts = Arc::new(Mutex::new(Vec::<(TaskId, String)>::new()));
    let seen = transcripts.clone();
    let fixture = fixture(Options::default(), move |call| {
        seen.lock()
            .unwrap()
            .push((call.task.id, call.transcript.to_string()));
        if call.kind != Kind::Work {
            return Some(deny("Waiting for the person's decision."));
        }
        // The first attempt asks for left-pad; the retry rewords the same
        // request with another version.
        Some(match (call.task.retry_of, call.nth) {
            (None, 0) => adds_left_pad("^1.3.0"),
            (Some(_), 0) => adds_left_pad("1.4.x"),
            _ => blocked("No other way to pad strings."),
        })
    })
    .await;
    let root = fixture.start("Pad the note titles").await;
    fixture.drive(root.id).await;

    let approvals = fixture.repo.approvals(fixture.session).await.unwrap();
    assert_eq!(approvals.len(), 1, "{}", fixture.dump().await);
    let first = approvals[0].clone();
    assert_eq!(first.decision, ApprovalDecision::Pending);
    assert_eq!(fixture.engine.person_rule(&first).await, Some(RULE));
    fixture
        .engine
        .decide_approval(first.id, ApprovalDecision::Denied)
        .await
        .unwrap();

    // The denial says which rule, which file, and how to avoid it.
    let artifacts = fixture.repo.artifacts().await.unwrap();
    let denial = feedback_of(&artifacts, root.id);
    assert_eq!(denial.len(), 1, "{}", fixture.dump().await);
    let denial = &denial[0];
    assert!(
        denial.contains(&format!(
            "policy rule \"{RULE}\" because package.json adds left-pad"
        )),
        "{denial}"
    );
    assert!(denial.contains("package.json"), "{denial}");
    assert!(denial.contains("left-pad"), "{denial}");
    assert!(denial.contains("standard library"), "{denial}");
    // Deciding again does not repeat it.
    let _ = fixture
        .engine
        .decide_approval(first.id, ApprovalDecision::Denied)
        .await;
    let artifacts = fixture.repo.artifacts().await.unwrap();
    assert_eq!(feedback_of(&artifacts, root.id).len(), 1);

    let announced_before = fixture
        .events()
        .await
        .iter()
        .filter(|event| matches!(event.kind, CanonicalEventKind::AwaitingHumanDecision { .. }))
        .count();
    let retry = fixture.engine.retry_task(root.id).await.unwrap();
    fixture.engine.mark_ready(retry.id).await.ok();
    fixture.drive(retry.id).await;
    fixture.settle().await;

    // The reworded request was stopped without asking anyone.
    let approvals = fixture.repo.approvals(fixture.session).await.unwrap();
    let second = approvals
        .iter()
        .find(|approval| approval.task_id == retry.id)
        .expect("no retry approval");
    assert_eq!(second.decision, ApprovalDecision::Denied);
    assert!(!fixture.dir.path().join("package.json").exists());
    let events = fixture.events().await;
    let person_announcements = events
        .iter()
        .filter(|event| {
            matches!(&event.kind, CanonicalEventKind::AwaitingHumanDecision { reason }
                if reason.contains("needs a person's approval"))
        })
        .count();
    assert_eq!(
        person_announcements,
        announced_before,
        "a person was asked again\n{}",
        fixture.dump().await
    );
    assert!(events.iter().any(|event| {
        event.task_id == Some(retry.id)
            && matches!(&event.kind, CanonicalEventKind::RevisionStopped(reason)
                if reason.contains(RULE))
    }));
    assert!(events.iter().any(|event| {
        event.task_id == Some(retry.id)
            && matches!(&event.kind, CanonicalEventKind::WorkRecoveryRequested { reason }
                if reason.contains(RULE) && reason.contains("package.json"))
    }));

    // The retry's agent was told the rule and the file.
    let artifacts = fixture.repo.artifacts().await.unwrap();
    let repeat = feedback_of(&artifacts, retry.id);
    assert_eq!(repeat.len(), 1);
    assert!(repeat[0].contains("repeats a request a person already denied"));
    assert!(repeat[0].contains(RULE) && repeat[0].contains("package.json"));
    let shown = transcripts
        .lock()
        .unwrap()
        .iter()
        .filter(|(task, _)| *task == retry.id)
        .skip(1)
        .any(|(_, transcript)| transcript.contains(RULE) && transcript.contains("package.json"));
    assert!(shown, "the agent never saw why\n{}", fixture.dump().await);
}

#[tokio::test]
async fn another_package_after_a_denial_still_goes_to_a_person() {
    let fixture = fixture(Options::default(), move |call| {
        if call.kind != Kind::Work {
            return Some(deny("Waiting for the person's decision."));
        }
        Some(match (call.task.retry_of, call.nth) {
            (None, 0) => adds_left_pad("^1.3.0"),
            // A different request: another package in the same file.
            (Some(_), 0) => patch(
                "package.json",
                r#"{"name": "notes", "dependencies": {"chalk": "^5.3.0"}}"#,
            ),
            _ => blocked("Nothing else to try."),
        })
    })
    .await;
    let root = fixture.start("Colour the note titles").await;
    fixture.drive(root.id).await;
    let first = fixture.repo.approvals(fixture.session).await.unwrap()[0].clone();
    fixture
        .engine
        .decide_approval(first.id, ApprovalDecision::Denied)
        .await
        .unwrap();
    let retry = fixture.engine.retry_task(root.id).await.unwrap();
    fixture.engine.mark_ready(retry.id).await.ok();
    fixture.drive(retry.id).await;
    let approvals = fixture.repo.approvals(fixture.session).await.unwrap();
    let second = approvals
        .iter()
        .find(|approval| approval.task_id == retry.id)
        .expect("retry approval");
    assert_eq!(second.decision, ApprovalDecision::Pending);
    assert!(fixture.events().await.iter().any(|event| {
        event.task_id == Some(retry.id)
            && matches!(
                &event.kind,
                CanonicalEventKind::AwaitingHumanDecision { .. }
            )
    }));
}
