//! Project checks run outside the approval lock: a slow check on one
//! task's patch does not hold up another task's approval.
mod common;

use common::work::*;
use common::*;
use std::time::{Duration, Instant};
use voff_storage::Repository;

const CHECK_SECONDS: u64 = 2;
const UI_DELAY: Duration = Duration::from_millis(300);

/// A JavaScript check that marks when it starts, takes two seconds, and
/// then passes.
fn slow_check(root: &std::path::Path, started: &std::path::Path) {
    std::fs::create_dir_all(root.join(".voff")).unwrap();
    let script = format!(
        "require('fs').writeFileSync({:?}, ''); setTimeout(() => {{}}, {})",
        started.display().to_string(),
        CHECK_SECONDS * 1000
    );
    let policy = serde_json::json!({
        "checks": [{"extensions": ["js"], "program": "node", "args": ["-e", script, "{file}"]}]
    });
    std::fs::write(
        root.join(voff_engine::PROJECT_POLICY_PATH),
        policy.to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn a_slow_check_does_not_hold_up_another_tasks_approval() {
    let marks = tempfile::tempdir().unwrap();
    let started = marks.path().join("check-started");
    let run = start_in(|root| slow_check(root, &started), move |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(call(
            "task.delegate",
            serde_json::json!({
                "shared_contract": "app.js prints hi; ui/value.txt says hi.",
                "proposals": [
                    {"target_agent": "Api", "objective": "api", "owned_paths": ["app.js"], "acceptance_criteria": ["app.js prints hi"]},
                    {"target_agent": "Ui", "objective": "ui", "owned_paths": ["ui"], "acceptance_criteria": ["ui value written"]}
                ],
                "integration": {"target_agent": "Integrator", "objective": "integrate", "acceptance_criteria": ["values match"]}
            }),
        )),
        // Both workers patch in their first turn, side by side. Api's patch
        // has a two-second check; Ui writes a file no check covers, which
        // needs the Lead's approval.
        (Kind::Work, "Api") if !patched(c) => Some(calls(&[patch_app()])),
        (Kind::Work, "Ui") if !patched(c) => Some(calls(&[(
            "file.patch",
            serde_json::json!({"path": "ui/value.txt", "replacement": "hi\n"}),
        )])),
        _ => None,
    })
    .await;
    // Ui answers a moment later, so its response is processed while Api's
    // check runs.
    run.team.delay("Ui", UI_DELAY);
    let begun = Instant::now();
    let engine = run.engine.clone();
    let root = run.root;
    let driver = tokio::spawn(async move {
        let _ = engine.run_task_and_schedule(root, 3).await;
    });
    // Wait until Ui's patch asks for approval.
    let ui_asked = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let approvals = run.repo.approvals(run.session).await.unwrap();
            if approvals
                .iter()
                .any(|a| a.action == "file.patch" && a.reason.contains("ui/value.txt"))
            {
                return begun.elapsed();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Ui's patch never asked for approval");
    let api_asked = run
        .repo
        .approvals(run.session)
        .await
        .unwrap()
        .iter()
        .any(|a| a.action == "file.patch" && a.reason.contains("app.js"));
    let _ = tokio::time::timeout(Duration::from_secs(30), driver).await;
    // The slow check really ran on Api's patch.
    assert!(started.exists(), "Api's check never ran while Ui waited");
    let api_checked = run
        .repo
        .approvals(run.session)
        .await
        .unwrap()
        .iter()
        .any(|a| a.action == "file.patch" && a.reason.contains("app.js"));
    assert!(api_checked, "Api's patch never passed its check");
    assert!(
        ui_asked < Duration::from_secs(CHECK_SECONDS) - Duration::from_millis(500),
        "Ui's approval waited for Api's check: {ui_asked:?}"
    );
    assert!(
        !api_asked,
        "Api's check finished before Ui asked at {ui_asked:?}; the test did not overlap them"
    );
}
