//! Regression tests for the Phase 0 audit experiments on stalled work and
//! endless repair loops (EXP-1, EXP-3, EXP-7, EXP-8, and a restart). Each
//! test reproduces the experiment's scenario and asserts the fixed behavior.
mod common;
use common::*;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use voff_core::*;

async fn wait_for(f: &Fixture, id: TaskId, status: TaskStatus, within: Duration) {
    if tokio::time::timeout(within, async {
        while f.status(id).await != status {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_err()
    {
        panic!("task did not reach {status:?}\n{}", f.dump().await);
    }
}

/// The scripted team finishes the default plan end to end.
#[tokio::test]
async fn the_default_team_completes_its_plan() {
    let f = fixture(Options::default(), |_| None).await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
}

/// EXP-1: a review that fails temporarily used to leave the work stalled
/// until the user acted again. The engine's supervisor retries it once the
/// retry delay passes, and the work completes on its own.
#[tokio::test]
async fn exp1_supervisor_resumes_after_a_transient_review_failure() {
    let f = fixture(
        Options {
            review_retry_delay: Duration::from_millis(200),
            heartbeat_period: Some(Duration::from_millis(50)),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::ActionReview(action), _)
                if action == "file.patch" && objective(c.task) == "api" && c.nth == 0 =>
            {
                Some(invalid_review())
            }
            _ => None,
        },
    )
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    // The user's drain ended with the review due later: before the fix,
    // nothing ever came back to it.
    let api = f.child(root.id, "api").await;
    assert_eq!(
        api.status,
        TaskStatus::WaitingApproval,
        "{}",
        f.dump().await
    );
    assert_ne!(f.status(root.id).await, TaskStatus::Completed);
    assert!(f.engine.has_background_work().await.unwrap());

    let cancel = CancellationToken::new();
    let heartbeat = f.engine.spawn_heartbeat(3, cancel.clone()).unwrap();
    wait_for(&f, root.id, TaskStatus::Completed, Duration::from_secs(10)).await;
    cancel.cancel();
    heartbeat.await.unwrap();
    assert!(!f.engine.has_background_work().await.unwrap());
}

/// EXP-1: the supervisor also reacts to events, not only to its period. A
/// task made ready outside any user-driven drain starts at once, even with a
/// one-minute period.
#[tokio::test]
async fn exp1_supervisor_wakes_on_every_event() {
    let f = fixture(
        Options {
            heartbeat_period: Some(Duration::from_secs(60)),
            review_retry_delay: Duration::from_secs(60),
            ..Options::default()
        },
        |_| None,
    )
    .await;
    let cancel = CancellationToken::new();
    let heartbeat = f.engine.spawn_heartbeat(3, cancel.clone()).unwrap();
    // A second supervisor for the same engine is refused.
    assert!(f.engine.spawn_heartbeat(3, cancel.clone()).is_none());
    let root = f.start("Build the app").await;
    wait_for(&f, root.id, TaskStatus::Completed, Duration::from_secs(10)).await;
    cancel.cancel();
    heartbeat.await.unwrap();
}

/// Without automatic review the user drives every step: no supervisor runs.
#[tokio::test]
async fn no_supervisor_runs_without_automatic_review() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Arc::new(voff_storage::InMemoryRepository::default());
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let engine = Arc::new(
        voff_engine::Engine::new(
            repo,
            Arc::new(voff_provider::MockProvider::success("ok")),
            SessionId::new(),
            tx,
        )
        .with_safe_workflow(dir.path())
        .unwrap(),
    );
    assert!(
        engine
            .spawn_heartbeat(1, CancellationToken::new())
            .is_none()
    );
    assert!(!engine.has_background_work().await.unwrap());
}
