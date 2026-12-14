//! Phase 3 B3: an item's own checks run when it completes.
//!
//! A plan item may carry checks (argv on the project's allow-list). When
//! the item claims completion they run where it works: its worktree, or
//! the shared workspace. A failing check is returned to the worker as a
//! tool result and nothing is recorded; a passing one is verification
//! with a test report.
mod common;
use common::*;
use std::path::Path;
use std::sync::{Arc, Mutex};
use voff_core::*;
use voff_storage::Repository;

/// The phase one plan; the api item must leave api/done.txt behind.
fn checked_plan() -> serde_json::Value {
    let mut plan = phase_one_plan();
    plan["proposals"][0]["checks"] = serde_json::json!([["test", "-f", "api/done.txt"]]);
    plan
}

fn options(worktrees: bool) -> Options {
    Options {
        worktrees,
        allowed_commands: vec![vec!["test".into(), "*".into()]],
        ..Options::default()
    }
}

/// Item checks that ran for `task`: exit codes, in order.
fn item_checks(events: &[CanonicalEvent], task: TaskId) -> Vec<Option<i32>> {
    events
        .iter()
        .filter(|e| e.task_id == Some(task))
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::ProcessFinished {
                program, exit_code, ..
            } if program.starts_with("item check: ") => Some(*exit_code),
            _ => None,
        })
        .collect()
}

/// The api worker completes too early once, then leaves the file the
/// check wants and completes again.
fn api_worker(c: &Call<'_>) -> Option<Response> {
    if c.kind != Kind::Work || c.agent != "Api" {
        return None;
    }
    Some(match c.nth {
        0 => patch("api/value.txt", "value=1"),
        1 => test_call(c),
        2 => complete(c, &[own_artifacts(c, "test_report")[0].id]),
        3 => patch("api/done.txt", "done"),
        4 => test_call(c),
        _ => complete(c, &[own_artifacts(c, "test_report").last().unwrap().id]),
    })
}

/// A failing item check returns to the worker as feedback and nothing is
/// recorded; once the work passes it, the item completes.
#[tokio::test]
async fn a_failing_item_check_keeps_the_item_open() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let f = {
        let seen = seen.clone();
        fixture(options(false), move |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                Some(call("task.delegate", checked_plan()))
            }
            (Kind::Work, "Api") => {
                seen.lock().unwrap().push(c.transcript.to_owned());
                api_worker(c)
            }
            _ => None,
        })
        .await
    };
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    let api = f.child(root.id, "api").await;
    assert_eq!(api.checks.len(), 1);
    let events = f.events().await;
    assert_eq!(item_checks(&events, api.id), [Some(1), Some(0)], "{dump}");
    let after_failure = seen.lock().unwrap()[3].clone();
    assert!(
        after_failure.contains("the item check `test -f api/done.txt` failed (exit code 1)"),
        "{after_failure}"
    );
    assert_eq!(f.status(api.id).await, TaskStatus::Completed, "{dump}");
    // The passing run is a test report of the item.
    let reports = f.repo.artifacts().await.unwrap();
    assert!(reports.iter().any(|a| a.producer == api.id
        && a.kind == "test_report"
        && a.location == "item check: test -f api/done.txt"
        && a.preview.starts_with("exit code Some(0)")));
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    assert_eq!(f.team.calls("Lead", &Kind::RecoveryReview).await, 0);
}

fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
}

/// In worktree mode the check runs in the item's own worktree, where its
/// file is; the user's tree does not have it.
#[tokio::test]
async fn an_item_check_runs_in_the_items_worktree() {
    let f = fixture(options(true), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => {
            Some(call("task.delegate", checked_plan()))
        }
        (Kind::Work, "Api") => Some(match c.nth {
            0 => patch("api/done.txt", "done"),
            1 => test_call(c),
            _ => complete(c, &[own_artifacts(c, "test_report").last().unwrap().id]),
        }),
        _ => None,
    })
    .await;
    std::fs::write(f.dir.path().join("README.md"), "project\n").unwrap();
    git(f.dir.path(), &["init", "--quiet"]);
    git(f.dir.path(), &["add", "--all"]);
    git(f.dir.path(), &["commit", "--quiet", "-m", "start"]);
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    let api = f.child(root.id, "api").await;
    assert_eq!(item_checks(&f.events().await, api.id), [Some(0)], "{dump}");
    assert_eq!(f.status(api.id).await, TaskStatus::Completed, "{dump}");
    assert!(!f.dir.path().join("api/done.txt").exists());
}

/// An item that keeps claiming completion without passing its check is
/// not retried without end: the repeated rejection goes to recovery, and
/// the Phase 0 repair budget stops it.
#[tokio::test]
async fn an_item_that_never_passes_its_check_is_stopped() {
    let f = fixture(options(false), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => {
            Some(call("task.delegate", checked_plan()))
        }
        (Kind::Work, "Api") => Some(match c.nth {
            0 => patch("api/value.txt", "value=1"),
            1 => test_call(c),
            _ => complete(c, &[own_artifacts(c, "test_report")[0].id]),
        }),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    let api = f.children(root.id).await;
    let attempts = api
        .iter()
        .filter(|t| objective(t) == "api")
        .collect::<Vec<_>>();
    assert!(
        attempts.iter().all(|t| t.status != TaskStatus::Completed),
        "{dump}"
    );
    let events = f.events().await;
    let runs = attempts
        .iter()
        .map(|t| item_checks(&events, t.id).len())
        .sum::<usize>();
    assert!(runs <= 8, "{runs} check runs\n{dump}");
    assert!(
        events.iter().any(|e| matches!(
            e.kind,
            CanonicalEventKind::WorkRecoveryRequested { .. } | CanonicalEventKind::Escalated { .. }
        )),
        "{dump}"
    );
    assert_ne!(f.status(root.id).await, TaskStatus::Completed);
}
