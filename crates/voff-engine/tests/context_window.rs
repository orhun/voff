//! In real use no fixed context window is set: a session is condensed at
//! ~60% of the context limit its provider reports for the model.
mod common;

use common::capture::Capture;
use common::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use voff_core::*;
use voff_provider::*;
use voff_storage::{InMemoryRepository, Repository};

const ORIGINAL: &str = "const greeting = \"hello\";\nconsole.log(greeting);\n";
const CHANGED: &str = "const greeting = \"hi\";\nconsole.log(greeting);\n";

/// The Lead delegates; the worker reads, patches, verifies and completes,
/// one step per turn.
fn script(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if !latest_children(c).is_empty() => {
            Some(complete(c, &delegated_reports(c)))
        }
        (Kind::Work, "Lead") => Some(call(
            "task.delegate",
            serde_json::json!({
                "target_agent": "Api",
                "objective": "In app.js change the greeting from \"hello\" to \"hi\".",
                "owned_paths": ["app.js"],
                "acceptance_criteria": ["app.js prints hi when run with node"],
            }),
        )),
        (Kind::Work, "Api") => {
            let patched = own_artifacts(c, "task_checkpoint")
                .iter()
                .any(|a| a.preview.contains("workspace patch was applied"));
            Some(if own_artifacts(c, "file_read").is_empty() {
                call(
                    "file.read",
                    serde_json::json!({"path": "app.js", "offset": 0}),
                )
            } else if !patched {
                call(
                    "file.patch",
                    serde_json::json!({"path": "app.js", "replacement": CHANGED}),
                )
            } else if let Some(report) = own_artifacts(c, "test_report").last() {
                complete(c, &[report.id])
            } else {
                call(
                    "process.test",
                    serde_json::json!({"program": "node", "args": ["app.js"], "purpose": "Run app.js", "verification": true}),
                )
            })
        }
        _ => None,
    }
}

/// The test team, with a model list that reports a context limit.
struct Reporting {
    inner: Arc<Capture>,
    /// Context limit of `mock-v1` in tokens; None fails the model list.
    tokens: Option<u64>,
    lists: AtomicUsize,
}

#[async_trait::async_trait]
impl ModelProvider for Reporting {
    fn descriptor(&self) -> ProviderDescriptor {
        self.inner.descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        let tokens = self.tokens.ok_or_else(|| ProviderError {
            kind: ProviderErrorKind::Timeout,
            message: "model list unavailable".into(),
            retryable: true,
        })?;
        Ok(vec![
            ModelDescriptor {
                id: "other-model".into(),
                display_name: "Other".into(),
                context_limit: Some(1),
            },
            ModelDescriptor {
                id: "mock-v1".into(),
                display_name: "Mock".into(),
                context_limit: Some(tokens),
            },
        ])
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        cancellation: CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        self.inner.start(request, sink, cancellation).await
    }
}

/// Run the work with no fixed window; returns whether the worker's
/// session was condensed and how often the model list was read.
async fn condensed_with(tokens: Option<u64>) -> (bool, usize) {
    condensed_configured(tokens, None).await
}

/// As `condensed_with`, with a context limit for `mock-v1` set in the
/// configuration.
async fn condensed_configured(tokens: Option<u64>, configured: Option<u64>) -> (bool, usize) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), ORIGINAL).unwrap();
    let options = Options {
        context_limits: configured
            .map(|tokens| ("mock-v1".to_owned(), tokens))
            .into_iter()
            .collect(),
        ..Options::default()
    };
    let agents = agents(&options);
    let repo = Arc::new(InMemoryRepository::default());
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let provider = Arc::new(Reporting {
        inner: Arc::new(Capture::new(Arc::new(Team::new(repo.clone(), script)))),
        tokens,
        lists: AtomicUsize::new(0),
    });
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        provider.clone(),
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
    tokio::time::timeout(Duration::from_secs(60), async {
        let _ = engine.run_task_and_schedule(root.id, 3).await;
        for _ in 0..20 {
            if repo.task(root.id).await.unwrap().unwrap().status == TaskStatus::Completed {
                break;
            }
            engine.heartbeat_tick(3).await.unwrap();
        }
    })
    .await
    .expect("work did not settle");
    assert_eq!(
        repo.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), session).await
    );
    let child = repo
        .tasks()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.parent == Some(root.id))
        .unwrap();
    let transcript = repo.transcript(child.id).await.unwrap();
    (
        transcript.iter().any(|entry| entry.condensed),
        provider.lists.load(Ordering::SeqCst),
    )
}

/// A model with a small context limit (1,700 tokens, about 5,100
/// characters) gets its session condensed; the same work on a model with a
/// large limit is not. The model list is read once per model.
#[tokio::test]
async fn the_condense_threshold_comes_from_the_models_context_limit() {
    let (small, small_lists) = condensed_with(Some(1_700)).await;
    assert!(small, "a 1,700-token model kept its whole session");
    assert_eq!(small_lists, 1, "the model's limit is learned once");
    let (large, _) = condensed_with(Some(1_000_000)).await;
    assert!(!large, "a 1,000,000-token model had its session condensed");
}

/// Without a reported limit the default window applies, and work goes on.
#[tokio::test]
async fn an_unavailable_model_list_falls_back_to_the_default_window() {
    let (condensed, lists) = condensed_with(None).await;
    assert!(!condensed);
    assert!(lists >= 1);
}

/// Phase 2 B6: a provider that reports no limit (OpenAI, Codex) gets the
/// configured one; it also comes before a limit the provider reports.
#[tokio::test]
async fn a_configured_context_limit_comes_first() {
    let (condensed, _) = condensed_configured(None, Some(1_700)).await;
    assert!(condensed, "the configured 1,700-token limit was not used");
    let (condensed, lists) = condensed_configured(Some(1_000_000), Some(1_700)).await;
    assert!(condensed, "the reported limit beat the configured one");
    assert_eq!(lists, 0, "a configured limit needs no model list");
}
