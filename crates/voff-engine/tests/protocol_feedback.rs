//! Phase 1: protocol mistakes are feedback, and the actions of one response
//! run in order.
mod common;

use common::capture::{Capture, text};
use common::*;
use std::{sync::Arc, time::Duration};
use voff_core::*;
use voff_provider::{CanonicalRequest, MessageRole, ProviderEvent, StructuredToolRequest};
use voff_storage::{InMemoryRepository, Repository};

const ORIGINAL: &str = "const greeting = \"hello\";\nconsole.log(greeting);\n";
const CHANGED: &str = "const greeting = \"hi\";\nconsole.log(greeting);\n";

/// Several tool calls in one response.
fn calls(list: &[(&str, serde_json::Value)]) -> Response {
    let mut events = list
        .iter()
        .map(|(name, args)| {
            ProviderEvent::ToolRequest(StructuredToolRequest {
                id: ToolCallId::new(),
                name: (*name).into(),
                arguments_json: args.to_string(),
            })
        })
        .collect::<Vec<_>>();
    events.push(ProviderEvent::Completed);
    Ok(events)
}

fn read(path: &str) -> (&'static str, serde_json::Value) {
    ("file.read", serde_json::json!({"path": path, "offset": 0}))
}

fn patch_app() -> (&'static str, serde_json::Value) {
    (
        "file.patch",
        serde_json::json!({"path": "app.js", "replacement": CHANGED}),
    )
}

fn node_test() -> (&'static str, serde_json::Value) {
    (
        "process.test",
        serde_json::json!({"program": "node", "args": ["app.js"], "purpose": "Run app.js", "verification": true}),
    )
}

fn delegate() -> Response {
    call(
        "task.delegate",
        serde_json::json!({
            "target_agent": "Api",
            "objective": "In app.js change the greeting from \"hello\" to \"hi\".",
            "owned_paths": ["app.js"],
            "acceptance_criteria": ["app.js prints hi when run with node"],
        }),
    )
}

fn patched(c: &Call<'_>) -> bool {
    own_artifacts(c, "task_checkpoint")
        .iter()
        .any(|a| a.preview.contains("workspace patch was applied"))
}

/// The worker's turn once it has read app.js: `batch` decides how it sends
/// the patch and the test.
fn worker_after_read(c: &Call<'_>, batch: bool) -> Response {
    if !patched(c) {
        if batch {
            calls(&[patch_app(), node_test()])
        } else {
            calls(&[patch_app()])
        }
    } else if let Some(report) = own_artifacts(c, "test_report").last() {
        complete(c, &[report.id])
    } else {
        calls(&[node_test()])
    }
}

struct Run {
    engine: Arc<voff_engine::Engine<InMemoryRepository>>,
    repo: Arc<InMemoryRepository>,
    capture: Arc<Capture>,
    team: Arc<Team>,
    session: SessionId,
    root: TaskId,
    dir: tempfile::TempDir,
}

async fn start(script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static) -> Run {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), ORIGINAL).unwrap();
    std::fs::write(dir.path().join("other.js"), "// not owned\n").unwrap();
    let options = Options::default();
    let agents = agents(&options);
    let repo = Arc::new(InMemoryRepository::default());
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let team = Arc::new(Team::new(repo.clone(), script));
    let capture = Arc::new(Capture::new(team.clone()));
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        capture.clone(),
        session,
        &agents,
        dir.path(),
        &options,
    );
    let root = engine
        .create_task(
            agents[0].id,
            "In app.js change the greeting from \"hello\" to \"hi\".",
            vec!["app.js prints hi when run with node".into()],
        )
        .await
        .unwrap();
    engine.mark_ready(root.id).await.unwrap();
    Run {
        engine,
        repo,
        capture,
        team,
        session,
        root: root.id,
        dir,
    }
}

impl Run {
    /// Drive the work until the root completes or nothing moves; returns
    /// every error the engine reported on the way.
    async fn drive(&self) -> Vec<String> {
        let mut errors = Vec::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            if let Err(error) = self.engine.run_task_and_schedule(self.root, 3).await {
                errors.push(error.to_string());
            }
            for _ in 0..20 {
                if self.status(self.root).await == TaskStatus::Completed {
                    break;
                }
                if let Err(error) = self.engine.heartbeat_tick(3).await {
                    errors.push(error.to_string());
                }
            }
        })
        .await
        .expect("work did not settle");
        errors
    }

    async fn status(&self, id: TaskId) -> TaskStatus {
        self.repo.task(id).await.unwrap().unwrap().status
    }

    async fn child(&self) -> Task {
        self.repo
            .tasks()
            .await
            .unwrap()
            .into_iter()
            .find(|t| t.parent == Some(self.root))
            .expect("the Lead delegated")
    }

    async fn worker_requests(&self) -> Vec<CanonicalRequest> {
        let child = self.child().await.id;
        self.capture
            .work_requests()
            .await
            .into_iter()
            .filter(|r| r.task_id == child)
            .collect()
    }

    async fn events(&self) -> Vec<CanonicalEvent> {
        self.repo.events(self.session).await.unwrap()
    }

    async fn feedback(&self) -> Vec<Artifact> {
        let child = self.child().await.id;
        self.repo
            .artifacts()
            .await
            .unwrap()
            .into_iter()
            .filter(|a| {
                a.producer == child && a.kind == "workflow_feedback" && a.location == "protocol"
            })
            .collect()
    }

    async fn assert_completed(&self) {
        assert_eq!(
            self.status(self.root).await,
            TaskStatus::Completed,
            "{}",
            dump(self.repo.as_ref(), self.session).await
        );
    }
}

/// The engine's own rejections, which the scheduler turns into recovery
/// requests for the Lead.
fn rejections(events: &[CanonicalEvent], needle: &str) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(&event.kind, CanonicalEventKind::WorkRecoveryRequested { reason } if reason.contains(needle))
        })
        .count()
}

fn engine_failures(events: &[CanonicalEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            CanonicalEventKind::ProviderFailed(message)
            | CanonicalEventKind::ApplicationIssue(message) => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// EXP-2: a worker that reads and patches in one response used to stop the
/// task with "one response must contain inspections, a delegation plan, or
/// one patch/test proposal". Now the read runs, the patch is explained as a
/// tool result, and the work completes without an engine error.
#[tokio::test]
async fn exp2_a_read_and_a_patch_in_one_response_complete_without_engine_error() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") if own_artifacts(c, "file_read").is_empty() => {
            Some(calls(&[read("app.js"), patch_app()]))
        }
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        _ => None,
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    assert!(engine_failures(&run.events().await).is_empty());
    let feedback = run.feedback().await;
    assert_eq!(feedback.len(), 1, "{feedback:#?}");
    assert!(feedback[0].preview.contains("file.patch not run"));
    // The read ran, and the next turn sees both its result and the reason
    // the patch did not run, as tool results.
    let second = &run.worker_requests().await[1];
    let tool_text = second
        .messages
        .iter()
        .filter(|m| matches!(m.role, MessageRole::Tool))
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tool_text.contains("const greeting"), "{tool_text}");
    assert!(tool_text.contains("file.patch not run"), "{tool_text}");
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("app.js")).unwrap(),
        CHANGED
    );
}

/// A patch followed by its test in one response: the patch waits for its
/// decision, the test is queued behind it and runs once the patch is
/// applied, without another model call.
#[tokio::test]
async fn a_patch_and_its_test_in_one_response_run_in_order() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") if own_artifacts(c, "file_read").is_empty() => {
            Some(calls(&[read("app.js")]))
        }
        (Kind::Work, "Api") => Some(worker_after_read(c, true)),
        _ => None,
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    let child = run.child().await.id;
    assert_eq!(
        run.team.task_calls(child, &Kind::Work).await,
        3,
        "read, patch and test, complete"
    );
    let events = run.events().await;
    let queued = count(
        &events,
        child,
        |kind| matches!(kind, CanonicalEventKind::ActionsQueued { actions } if !actions.is_empty()),
    );
    assert_eq!(queued, 1);
    // The test ran after the patch was applied.
    let position = |f: &dyn Fn(&CanonicalEventKind) -> bool| {
        events
            .iter()
            .position(|e| e.task_id == Some(child) && f(&e.kind))
            .unwrap()
    };
    let applied = position(
        &|kind| matches!(kind, CanonicalEventKind::ArtifactPublished { kind, .. } if kind == "task_checkpoint"),
    );
    let tested = position(&|kind| matches!(kind, CanonicalEventKind::ProcessFinished { .. }));
    assert!(applied < tested);
    assert!(engine_failures(&events).is_empty());
}

/// When the first action is denied, the actions queued behind it are
/// dropped and the worker is told; the test never runs against a workspace
/// the patch did not change.
#[tokio::test]
async fn a_denied_action_drops_the_actions_queued_behind_it() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") if own_artifacts(c, "file_read").is_empty() => {
            Some(calls(&[read("app.js")]))
        }
        (Kind::Work, "Api") => Some(worker_after_read(c, true)),
        (Kind::ActionReview(action), _) if action.starts_with("file.patch") && c.nth == 0 => {
            Some(deny("Keep the semicolon style; send the patch again."))
        }
        _ => None,
    })
    .await;
    let _ = run.drive().await;
    let events = run.events().await;
    // Every test run happened after an applied patch.
    let first_test = events
        .iter()
        .position(|e| matches!(e.kind, CanonicalEventKind::ProcessFinished { .. }));
    let first_applied = events.iter().position(|e| {
        matches!(&e.kind, CanonicalEventKind::ArtifactPublished { kind, .. } if kind == "task_checkpoint")
    });
    if let Some(test) = first_test {
        assert!(
            first_applied.is_some_and(|applied| applied < test),
            "a queued test ran after its patch was denied\n{}",
            dump(run.repo.as_ref(), run.session).await
        );
    }
    let dropped = run
        .repo
        .artifacts()
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "workflow_feedback" && a.location == "protocol")
        .any(|a| a.preview.contains("process.test not run") && a.preview.contains("denied"));
    assert!(
        dropped,
        "the worker is told why its test did not run\n{}",
        dump(run.repo.as_ref(), run.session).await
    );
}

/// The same read twice in one response runs once; the worker is told.
#[tokio::test]
async fn a_repeated_read_in_one_response_runs_once_with_feedback() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") if own_artifacts(c, "file_read").is_empty() => {
            Some(calls(&[read("app.js"), read("app.js")]))
        }
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        _ => None,
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    let child = run.child().await.id;
    let reads = run
        .repo
        .artifacts()
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.producer == child && a.kind == "file_read")
        .count();
    assert_eq!(reads, 1);
    let second = text(&run.worker_requests().await[1]);
    assert!(second.contains("more than once"), "{second}");
}

/// More than eight inspections: eight run, each extra one is explained.
#[tokio::test]
async fn more_than_eight_reads_run_eight_and_explain_the_rest() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") if own_artifacts(c, "file_read").is_empty() => {
            let mut list = vec![read("app.js")];
            list.extend((0..9).map(|offset| {
                (
                    "file.read",
                    serde_json::json!({"path": "app.js", "offset": offset + 1}),
                )
            }));
            Some(calls(&list))
        }
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        _ => None,
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    let feedback = run.feedback().await;
    assert_eq!(feedback.len(), 1);
    assert_eq!(feedback[0].preview.matches("at most 8").count(), 2);
}

/// Security checks still reject: a patch outside the task's ownership is
/// refused even when it is queued behind a valid patch in the same
/// response, and the unowned file is never written.
#[tokio::test]
async fn a_queued_patch_outside_ownership_is_still_rejected() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(call(
            "task.delegate",
            serde_json::json!({
                "shared_contract": "app.js prints hi.",
                "proposals": [
                    {"target_agent": "Api", "objective": "api", "owned_paths": ["app.js"], "acceptance_criteria": ["app.js prints hi"]},
                    {"target_agent": "Ui", "objective": "ui", "owned_paths": ["ui"], "acceptance_criteria": ["ui value written"]}
                ],
                "integration": {"target_agent": "Integrator", "objective": "integrate", "acceptance_criteria": ["values match"]}
            }),
        )),
        (Kind::Work, "Api") if !patched(c) => Some(calls(&[
            patch_app(),
            (
                "file.patch",
                serde_json::json!({"path": "other.js", "replacement": "// taken over\n"}),
            ),
        ])),
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        _ => None,
    })
    .await;
    let _ = run.drive().await;
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("other.js")).unwrap(),
        "// not owned\n"
    );
    let events = run.events().await;
    assert!(
        rejections(&events, "outside the authorized root") > 0,
        "the ownership violation is rejected\n{}",
        dump(run.repo.as_ref(), run.session).await
    );
    let approvals = run.repo.approvals(run.session).await.unwrap();
    assert!(
        approvals.iter().any(|a| a.reason.contains("app.js")),
        "the owned patch before it ran"
    );
    assert!(
        !approvals.iter().any(|a| a.reason.contains("other.js")),
        "no approval is ever asked for the unowned path"
    );
}

/// An escape from the workspace is rejected the same way.
#[tokio::test]
async fn a_patch_escaping_the_workspace_is_still_rejected() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") => Some(calls(&[(
            "file.patch",
            serde_json::json!({"path": "../escape.js", "replacement": "x"}),
        )])),
        _ => None,
    })
    .await;
    let _ = run.drive().await;
    assert!(
        !run.dir.path().parent().unwrap().join("escape.js").exists(),
        "nothing is written outside the workspace"
    );
    assert!(rejections(&run.events().await, "outside the authorized root") > 0);
    assert!(
        !run.repo
            .approvals(run.session)
            .await
            .unwrap()
            .iter()
            .any(|a| a.reason.contains("escape.js"))
    );
}

fn edit_app(old_text: &str, new_text: &str) -> (&'static str, serde_json::Value) {
    (
        "file.patch",
        serde_json::json!({"path": "app.js", "edits": [{"old_text": old_text, "new_text": new_text}]}),
    )
}

/// A search/replace edit changes only the quoted text; the patch then goes
/// through the same proposal, approval and digest check as a replacement.
#[tokio::test]
async fn a_search_replace_edit_changes_the_quoted_text() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") if !patched(c) => {
            Some(calls(&[edit_app("\"hello\"", "\"hi\""), node_test()]))
        }
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        _ => None,
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("app.js")).unwrap(),
        CHANGED
    );
    // The approval reviewed the full result, as for a replacement.
    let approval = run
        .repo
        .approvals(run.session)
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.action == "file.patch")
        .unwrap();
    assert!(
        approval.reason.contains("replacement"),
        "{}",
        approval.reason
    );
    assert!(approval.reason.contains("artifact_id"));
}

/// An edit that matches nothing is not applied and asks for no approval;
/// the worker is told why, and the test queued behind it never runs.
#[tokio::test]
async fn an_edit_that_matches_nothing_is_explained_and_its_queue_dropped() {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") if !patched(c) && c.nth == 0 => {
            Some(calls(&[edit_app("\"howdy\"", "\"hi\""), node_test()]))
        }
        (Kind::Work, "Api") if !patched(c) => Some(calls(&[edit_app("\"hello\"", "\"hi\"")])),
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        _ => None,
    })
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
    assert!(notes.contains("file.patch was not applied"), "{notes}");
    assert!(notes.contains("not found"), "{notes}");
    assert!(notes.contains("process.test not run"), "{notes}");
    let second = text(&run.worker_requests().await[1]);
    assert!(second.contains("not found"), "{second}");
    let patches = run
        .repo
        .approvals(run.session)
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.action == "file.patch")
        .count();
    assert_eq!(patches, 1, "only the matching edit asked for approval");
    let events = run.events().await;
    let tests = events
        .iter()
        .filter(|e| matches!(e.kind, CanonicalEventKind::ProcessFinished { .. }))
        .count();
    assert_eq!(
        tests, 1,
        "the queued test was dropped; only the later one ran"
    );
}

/// A large existing file is changed with edits, not rewritten whole.
#[tokio::test]
async fn a_full_replacement_of_a_large_file_asks_for_edits() {
    let large = format!(
        "{}const greeting = \"hello\";\n",
        "// filler line\n".repeat(700)
    );
    let changed = large.replace("\"hello\"", "\"hi\"");
    let run = start(move |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate()),
        (Kind::Work, "Api") if !patched(c) && c.nth == 0 => Some(calls(&[(
            "file.patch",
            serde_json::json!({"path": "app.js", "replacement": changed}),
        )])),
        (Kind::Work, "Api") if !patched(c) => Some(calls(&[edit_app("\"hello\"", "\"hi\"")])),
        (Kind::Work, "Api") => Some(worker_after_read(c, false)),
        _ => None,
    })
    .await;
    std::fs::write(run.dir.path().join("app.js"), &large).unwrap();
    let _ = run.drive().await;
    let notes = run
        .feedback()
        .await
        .into_iter()
        .map(|a| a.preview)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(notes.contains("change it with edits"), "{notes}");
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("app.js")).unwrap(),
        large.replace("\"hello\"", "\"hi\"")
    );
}
