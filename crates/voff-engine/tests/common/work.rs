//! A one-file change worked by the Lead and the Api worker, with the
//! worker's responses scripted per test.
use super::capture::Capture;
use super::*;
use std::{sync::Arc, time::Duration};
use voff_core::*;
use voff_provider::{CanonicalRequest, ProviderEvent, StructuredToolRequest};
use voff_storage::{InMemoryRepository, Repository};

pub const ORIGINAL: &str = "const greeting = \"hello\";\nconsole.log(greeting);\n";
pub const CHANGED: &str = "const greeting = \"hi\";\nconsole.log(greeting);\n";

/// Several tool calls in one response.
pub fn calls(list: &[(&str, serde_json::Value)]) -> Response {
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

pub fn read(path: &str) -> (&'static str, serde_json::Value) {
    ("file.read", serde_json::json!({"path": path, "offset": 0}))
}

pub fn patch_app() -> (&'static str, serde_json::Value) {
    (
        "file.patch",
        serde_json::json!({"path": "app.js", "replacement": CHANGED}),
    )
}

pub fn node_test() -> (&'static str, serde_json::Value) {
    (
        "process.test",
        serde_json::json!({"program": "node", "args": ["app.js"], "purpose": "Run app.js", "verification": true}),
    )
}

pub fn delegate() -> Response {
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

/// The Lead's turn: delegate the change, then (in the acceptance turn the
/// root gets once it is done) accept the root on the worker's test
/// reports.
pub fn delegate_or_accept(c: &Call<'_>) -> Response {
    if latest_children(c).is_empty() {
        delegate()
    } else {
        complete(c, &delegated_reports(c))
    }
}

pub fn patched(c: &Call<'_>) -> bool {
    own_artifacts(c, "task_checkpoint")
        .iter()
        .any(|a| a.preview.contains("workspace patch was applied"))
}

/// The worker's turn once it has read app.js: `batch` decides how it sends
/// the patch and the test.
pub fn worker_after_read(c: &Call<'_>, batch: bool) -> Response {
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

pub struct Run {
    pub engine: Arc<voff_engine::Engine<InMemoryRepository>>,
    pub repo: Arc<InMemoryRepository>,
    pub capture: Arc<Capture>,
    pub team: Arc<Team>,
    pub session: SessionId,
    pub root: TaskId,
    pub dir: tempfile::TempDir,
}

pub async fn start(script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static) -> Run {
    start_in(|_| {}, script).await
}

/// Like `start`, after `setup` prepared the workspace (before the engine
/// reads its project policy).
pub async fn start_in(
    setup: impl FnOnce(&std::path::Path),
    script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static,
) -> Run {
    start_configured(setup, Options::default(), script).await
}

/// Like `start`, with engine `options`.
pub async fn start_with(
    options: Options,
    script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static,
) -> Run {
    start_configured(|_| {}, options, script).await
}

async fn start_configured(
    setup: impl FnOnce(&std::path::Path),
    options: Options,
    script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static,
) -> Run {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), ORIGINAL).unwrap();
    std::fs::write(dir.path().join("other.js"), "// not owned\n").unwrap();
    setup(dir.path());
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
    pub async fn drive(&self) -> Vec<String> {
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

    pub async fn status(&self, id: TaskId) -> TaskStatus {
        self.repo.task(id).await.unwrap().unwrap().status
    }

    pub async fn child(&self) -> Task {
        self.repo
            .tasks()
            .await
            .unwrap()
            .into_iter()
            .find(|t| t.parent == Some(self.root))
            .expect("the Lead delegated")
    }

    pub async fn worker_requests(&self) -> Vec<CanonicalRequest> {
        let child = self.child().await.id;
        self.capture
            .work_requests()
            .await
            .into_iter()
            .filter(|r| r.task_id == child)
            .collect()
    }

    pub async fn events(&self) -> Vec<CanonicalEvent> {
        self.repo.events(self.session).await.unwrap()
    }

    pub async fn feedback(&self) -> Vec<Artifact> {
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

    pub async fn assert_completed(&self) {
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
pub fn rejections(events: &[CanonicalEvent], needle: &str) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(&event.kind, CanonicalEventKind::WorkRecoveryRequested { reason } if reason.contains(needle))
        })
        .count()
}

pub fn engine_failures(events: &[CanonicalEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            CanonicalEventKind::ProviderFailed(message)
            | CanonicalEventKind::ApplicationIssue(message) => Some(message.clone()),
            _ => None,
        })
        .collect()
}

pub fn edit_app(old_text: &str, new_text: &str) -> (&'static str, serde_json::Value) {
    (
        "file.patch",
        serde_json::json!({"path": "app.js", "edits": [{"old_text": old_text, "new_text": new_text}]}),
    )
}
