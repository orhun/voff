//! Phase 1: deterministic checks run on every patch before any review.
mod common;

use common::work::*;
use common::*;
use voff_core::*;
use voff_storage::Repository;

const BROKEN: &str = "const greeting = \"hi\"\nconsole.log(greeting;\n";

/// A project policy that parses every JavaScript patch with node.
fn node_check(root: &std::path::Path, extra: &str) {
    std::fs::create_dir_all(root.join(".voff")).unwrap();
    std::fs::write(
        root.join(voff_engine::PROJECT_POLICY_PATH),
        format!(
            r#"{{"checks":[{{"extensions":["js"],"program":"node","args":["--check","{{file}}"]}}]{extra}}}"#
        ),
    )
    .unwrap();
}

fn patch_reviews(log: &[(TaskId, String, Kind)]) -> usize {
    log.iter()
        .filter(|(_, _, kind)| matches!(kind, Kind::ActionReview(action) if action.starts_with("file.patch")))
        .count()
}

/// A patch that does not parse never reaches the Lead: the project's own
/// check refuses it, the worker gets the check's output as a tool result,
/// the test queued behind it is dropped, and the workspace is untouched.
/// The corrected patch then passes the check and is reviewed as usual.
#[tokio::test]
async fn a_patch_that_fails_the_project_check_never_reaches_review() {
    let run = start_in(
        |root| node_check(root, ""),
        |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") => Some(delegate_or_accept(c)),
            (Kind::Work, "Api") if !patched(c) && c.nth == 0 => Some(calls(&[
                (
                    "file.patch",
                    serde_json::json!({"path": "app.js", "replacement": BROKEN}),
                ),
                node_test(),
            ])),
            (Kind::Work, "Api") if !patched(c) => Some(calls(&[patch_app()])),
            (Kind::Work, "Api") => Some(worker_after_read(c, false)),
            _ => None,
        },
    )
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    let notes = run
        .feedback()
        .await
        .into_iter()
        .map(|a| a.preview)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        notes.contains("project check `node --check {file}`"),
        "{notes}"
    );
    assert!(notes.contains("app.js"), "{notes}");
    assert!(notes.contains("process.test not run"), "{notes}");
    // No reviewer ever saw a patch: the broken one stopped at the check,
    // and the corrected one passed it and was approved by policy.
    let log = run.team.log.lock().await.clone();
    assert_eq!(patch_reviews(&log), 0, "{log:#?}");
    let approvals = run.repo.approvals(run.session).await.unwrap();
    assert!(
        !approvals
            .iter()
            .any(|a| a.reason.contains("console.log(greeting;"))
    );
    assert_eq!(
        approvals
            .iter()
            .filter(|a| a.action == "file.patch")
            .count(),
        1,
        "only the corrected patch asked for approval"
    );
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("app.js")).unwrap(),
        CHANGED
    );
    // The check's output reached the worker in its next turn.
    let second = common::capture::text(&run.worker_requests().await[1]);
    assert!(second.contains("project check"), "{second}");
}

/// A patch set larger than the project's limit is refused before review.
#[tokio::test]
async fn a_patch_over_the_size_limit_never_reaches_review() {
    let big = (0..6)
        .map(|n| format!("console.log({n});\n"))
        .collect::<String>();
    let run = start_in(
        |root| node_check(root, r#","max_patch_lines":4"#),
        move |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") => Some(delegate_or_accept(c)),
            (Kind::Work, "Api") if !patched(c) && c.nth == 0 => Some(calls(&[(
                "file.patch",
                serde_json::json!({"path": "app.js", "replacement": big}),
            )])),
            (Kind::Work, "Api") if !patched(c) => Some(calls(&[patch_app()])),
            (Kind::Work, "Api") => Some(worker_after_read(c, false)),
            _ => None,
        },
    )
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    let notes = run
        .feedback()
        .await
        .into_iter()
        .map(|a| a.preview)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        notes.contains("more than the project's limit of 4"),
        "{notes}"
    );
    let approvals = run.repo.approvals(run.session).await.unwrap();
    assert_eq!(
        approvals
            .iter()
            .filter(|a| a.action == "file.patch")
            .count(),
        1,
        "only the small patch asked for approval"
    );
    let log = run.team.log.lock().await.clone();
    assert_eq!(patch_reviews(&log), 0, "checked patches need no review");
}

/// A malformed project policy stops the engine from starting instead of
/// silently running without its checks.
#[tokio::test]
async fn a_malformed_project_policy_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".voff")).unwrap();
    std::fs::write(
        dir.path().join(voff_engine::PROJECT_POLICY_PATH),
        r#"{"checks":"node"}"#,
    )
    .unwrap();
    let repo = std::sync::Arc::new(voff_storage::InMemoryRepository::default());
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let team = std::sync::Arc::new(Team::new(repo.clone(), |_| None));
    let result =
        voff_engine::Engine::new(repo, team, SessionId::new(), tx).with_safe_workflow(dir.path());
    assert!(matches!(
        result,
        Err(voff_engine::EngineError::InvalidProjectPolicy(_))
    ));
}
