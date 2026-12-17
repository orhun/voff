//! Phase 5: an action only a person may approve is announced with the
//! policy rule that sent it to a person and its category, and the person's
//! approval or denial decides it.
mod common;

use common::*;
use voff_core::*;
use voff_storage::Repository;

/// The Lead proposes `action` once; returns the fixture, the root and the
/// pending approval.
async fn proposed(action: Response) -> (Fixture, Task, Approval) {
    let action = std::sync::Mutex::new(Some(action));
    let fixture = fixture(Options::default(), move |call| {
        Some(match (&call.kind, call.nth) {
            (Kind::Work, 0) => action.lock().unwrap().take().unwrap(),
            (Kind::Work, _) => blocked("Nothing else to do."),
            _ => deny("Waiting for the person."),
        })
    })
    .await;
    std::fs::write(fixture.dir.path().join("old.txt"), "old").unwrap();
    let root = fixture.start("Tidy the project").await;
    fixture.drive(root.id).await;
    let approval = fixture
        .repo
        .approvals(fixture.session)
        .await
        .unwrap()
        .into_iter()
        .find(|approval| approval.task_id == root.id);
    let Some(approval) = approval else {
        panic!("no approval\n{}", fixture.dump().await);
    };
    (fixture, root, approval)
}

fn requested(events: &[CanonicalEvent], id: ApprovalId) -> Vec<(String, ActionCategory)> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            CanonicalEventKind::PersonApprovalRequested {
                approval,
                rule,
                category,
            } if *approval == id => Some((rule.clone(), *category)),
            _ => None,
        })
        .collect()
}

fn command(argv: &[&str]) -> Response {
    call(
        "process.test",
        serde_json::json!({"program": argv[0], "args": argv[1..], "purpose": "Tidy", "verification": false}),
    )
}

#[tokio::test]
async fn each_person_category_is_announced_with_its_rule() {
    // (A patch outside the workspace or to a secret file never reaches an
    // approval: the workspace refuses the path first.)
    for (action, rule, category) in [
        (
            command(&["node", "seed.js", "API_TOKEN=not-real"]),
            "person: secrets",
            ActionCategory::Secrets,
        ),
        (
            patch("package.json", r#"{"dependencies": {"left-pad": "1.3.0"}}"#),
            "person: dependency change",
            ActionCategory::Dependency,
        ),
        (
            command(&["curl", "https://example.com"]),
            "person: network access",
            ActionCategory::Network,
        ),
        (
            command(&["rm", "old.txt"]),
            "person: deletion",
            ActionCategory::Deletion,
        ),
    ] {
        let (fixture, _root, approval) = proposed(action).await;
        assert_eq!(approval.decision, ApprovalDecision::Pending, "{rule}");
        let events = fixture.events().await;
        // Once, with the rule and the category.
        assert_eq!(
            requested(&events, approval.id),
            [(rule.to_string(), category)],
            "{}",
            fixture.dump().await
        );
        // Further passes do not announce it again.
        fixture.settle().await;
        assert_eq!(requested(&fixture.events().await, approval.id).len(), 1);
    }
}

#[tokio::test]
async fn the_persons_approval_runs_the_action_and_a_denial_does_not() {
    let (fixture, _root, approval) = proposed(command(&["rm", "old.txt"])).await;
    assert!(fixture.dir.path().join("old.txt").exists());
    fixture
        .engine
        .decide_approval(approval.id, ApprovalDecision::ApprovedOnce)
        .await
        .unwrap();
    fixture.settle().await;
    assert!(
        !fixture.dir.path().join("old.txt").exists(),
        "{}",
        fixture.dump().await
    );

    let (fixture, root, approval) = proposed(patch(
        "package.json",
        r#"{"dependencies": {"left-pad": "1.3.0"}}"#,
    ))
    .await;
    fixture
        .engine
        .decide_approval(approval.id, ApprovalDecision::Denied)
        .await
        .unwrap();
    fixture.settle().await;
    assert!(!fixture.dir.path().join("package.json").exists());
    assert_eq!(fixture.status(root.id).await, TaskStatus::Blocked);
}
