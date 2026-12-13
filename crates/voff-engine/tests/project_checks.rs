//! Phase 2 B2: whole-project checks (`cargo check`) judge a patch in a
//! private copy of the task's working tree, before any review.
mod common;
use common::*;
use std::path::Path;
use voff_core::*;
use voff_storage::Repository;

const VALID: &str = "pub fn one() -> u32 {\n    1\n}\n";
const BROKEN: &str = "pub fn one() -> u32 {\n    \"one\"\n}\n";

/// A one-file crate whose policy runs `cargo check` on every Rust patch.
fn crate_with_policy(dir: &Path) {
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn one() -> u32 {\n    0\n}\n").unwrap();
    std::fs::create_dir_all(dir.join(".voff")).unwrap();
    std::fs::write(
        dir.join(".voff/policy.json"),
        r#"{"checks": [{"extensions": ["rs"], "program": "cargo", "args": ["check", "--quiet", "--offline"]}]}"#,
    )
    .unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
        .args(args)
        .output()
        .unwrap();
    assert!(status.status.success());
}

/// The worker first sends a patch that does not compile, then a valid one,
/// then verifies and completes.
fn script(c: &Call<'_>) -> Option<Response> {
    if c.kind != Kind::Work {
        return None;
    }
    let feedback = c.artifacts.iter().any(|a| {
        a.producer == c.task.id
            && a.kind == "workflow_feedback"
            && a.preview.contains("cargo check")
    });
    let patched = own_artifacts(c, "task_checkpoint")
        .iter()
        .any(|a| a.preview.contains("workspace patch was applied"));
    Some(if !feedback && !patched {
        patch("src/lib.rs", BROKEN)
    } else if !patched {
        patch("src/lib.rs", VALID)
    } else if let Some(report) = own_artifacts(c, "test_report").last() {
        complete(c, &[report.id])
    } else {
        test_call(c)
    })
}

async fn run(worktrees: bool) {
    let f = fixture(
        Options {
            worktrees,
            ..Options::default()
        },
        script,
    )
    .await;
    let root = f.dir.path().canonicalize().unwrap();
    crate_with_policy(&root);
    if worktrees {
        git(&root, &["init", "--quiet"]);
        git(&root, &["add", "--all"]);
        git(&root, &["commit", "--quiet", "-m", "start"]);
    }
    // The fixture loaded the policy before the files existed: build the
    // engine again over the same repository.
    let engine = engine(
        f.repo.clone(),
        f.team.clone(),
        f.session,
        &f.agents,
        &root,
        &Options {
            worktrees,
            ..Options::default()
        },
    );
    let task = engine
        .create_task(
            f.lead,
            "make one() return 1",
            vec!["one() returns 1".into()],
        )
        .await
        .unwrap();
    engine.mark_ready(task.id).await.unwrap();
    let _ = engine.run_task_and_schedule(task.id, 3).await;
    for _ in 0..20 {
        if !engine.heartbeat_tick(3).await.unwrap() {
            break;
        }
    }

    // The patch that does not compile never reached a reviewer, and the
    // worker was told why.
    let log = f.team.log.lock().await.clone();
    assert!(
        !log.iter()
            .any(|(_, _, kind)| matches!(kind, Kind::ActionReview(action) if action.starts_with("file.patch"))),
        "{log:?}"
    );
    let feedback = f
        .repo
        .artifacts()
        .await
        .unwrap()
        .into_iter()
        .find(|a| {
            a.producer == task.id
                && a.kind == "workflow_feedback"
                && a.preview.contains("cargo check")
        })
        .expect("the failing check was not reported");
    assert!(
        feedback.preview.contains("mismatched types"),
        "{}",
        feedback.preview
    );
    // Only the valid patch became an approval, and it was approved without
    // a review.
    let patches = f
        .repo
        .approvals(f.session)
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.action == "file.patch")
        .collect::<Vec<_>>();
    assert_eq!(patches.len(), 1, "{}", f.dump().await);
    assert_eq!(patches[0].decision, ApprovalDecision::ApprovedOnce);
    assert!(patches[0].reason.contains("1"));
    let lib = if worktrees {
        root.join(".voff/worktrees")
            .join(format!("integration-{}", task.id))
            .join("src/lib.rs")
    } else {
        root.join("src/lib.rs")
    };
    assert_eq!(std::fs::read_to_string(lib).unwrap(), VALID);
    // The check ran in a copy: nothing it built is in the working tree.
    assert!(!root.join("target").exists() || worktrees);
}

#[tokio::test]
async fn a_valid_rust_patch_is_approved_and_a_broken_one_never_reviewed() {
    run(false).await;
}

#[tokio::test]
async fn whole_project_checks_run_in_the_tasks_worktree() {
    run(true).await;
}
