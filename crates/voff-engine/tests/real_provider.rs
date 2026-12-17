//! Phase 4 (B5): EXP-6 against a real provider, run by hand only.
//!
//! The scenario of `phase1_bench.rs` (change one line of app.js, verified
//! with node, delegated by the Lead) runs once with a model behind a local
//! CLI the user is signed in to. The token ledger is compared with the
//! usage the provider reported for each call, which this test sums on its
//! own as the calls finish.
//!
//! It is not part of the automatic test suite: it is ignored, and does
//! nothing unless `VOFF_REAL_PROVIDER` names the CLI (`claude` or
//! `codex`). It spends tokens of the user's account.
//!
//! ```text
//! VOFF_REAL_PROVIDER=claude cargo test -p voff-engine --test real_provider -- --ignored --nocapture
//! ```
//!
//! `VOFF_REAL_PROVIDER_OUT` writes the report as JSON. Nothing of the
//! credentials is read: the CLI uses its own sign-in.
mod common;

use common::*;
use std::sync::Arc;
use tokio::sync::Mutex;
use voff_core::*;
use voff_provider::*;
use voff_storage::{InMemoryRepository, Repository};

const ORIGINAL: &str = "const greeting = \"hello\";\nconsole.log(greeting);\n";
const PROJECT_POLICY: &str = r#"{
    "checks": [{"extensions": ["js"], "program": "node", "args": ["--check", "{file}"]}],
    "allowed_commands": [["node", "app.js"]]
}"#;

/// Sums the usage each finished call reported.
struct Reported {
    inner: Arc<dyn ModelProvider>,
    calls: Mutex<Vec<Option<Usage>>>,
    /// Why calls failed, cut short.
    failures: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ModelProvider for Reported {
    fn descriptor(&self) -> ProviderDescriptor {
        self.inner.descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        self.inner.models().await
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        let completion = self.inner.start(request, sink, cancel).await;
        if let Err(error) = &completion {
            self.failures
                .lock()
                .await
                .push(error.to_string().chars().take(300).collect());
        }
        self.calls.lock().await.push(
            completion
                .as_ref()
                .ok()
                .and_then(|completion| completion.usage.clone()),
        );
        completion
    }
}

fn difference_percent(ledger: u64, reported: u64) -> f64 {
    if reported == 0 {
        return if ledger == 0 { 0.0 } else { 100.0 };
    }
    ((ledger as f64 - reported as f64).abs() / reported as f64 * 10_000.0).round() / 100.0
}

#[tokio::test]
#[ignore = "spends real tokens; run by hand with VOFF_REAL_PROVIDER"]
async fn exp6_with_a_real_provider() {
    let kind = match std::env::var("VOFF_REAL_PROVIDER").as_deref() {
        Ok("claude") => LocalCliKind::Claude,
        Ok("codex") => LocalCliKind::Codex,
        _ => {
            eprintln!("VOFF_REAL_PROVIDER is not claude or codex: nothing to run");
            return;
        }
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), ORIGINAL).unwrap();
    std::fs::create_dir_all(dir.path().join(".voff")).unwrap();
    std::fs::write(dir.path().join(".voff/policy.json"), PROJECT_POLICY).unwrap();

    let cli: Arc<dyn ModelProvider> = Arc::new(LocalCliProvider::new(kind, dir.path()).unwrap());
    let options = Options::default();
    let mut agents = agents(&options);
    for agent in &mut agents {
        agent.provider = cli.descriptor().id;
        agent.model = "default".into();
    }
    let repo = Arc::new(InMemoryRepository::default());
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let provider = Arc::new(Reported {
        inner: cli,
        calls: Mutex::new(Vec::new()),
        failures: Mutex::new(Vec::new()),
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
    let mut errors = Vec::new();
    let settled = tokio::time::timeout(std::time::Duration::from_secs(1_200), async {
        if let Err(error) = engine.run_task_and_schedule(root.id, 3).await {
            errors.push(error.to_string());
        }
        for _ in 0..40 {
            let status = repo.task(root.id).await.unwrap().unwrap().status;
            if status.is_terminal() || status == TaskStatus::Blocked {
                break;
            }
            if let Err(error) = engine.heartbeat_tick(3).await {
                errors.push(error.to_string());
            }
        }
    })
    .await
    .is_ok();

    let status = repo.task(root.id).await.unwrap().unwrap().status;
    let changed = std::fs::read_to_string(dir.path().join("app.js")).unwrap() != ORIGINAL;
    let calls = provider.calls.lock().await.clone();
    let mut reported = Usage::default();
    for usage in calls.iter().flatten() {
        reported.input_tokens += usage.input_tokens;
        reported.cached_input_tokens += usage.cached_input_tokens;
        reported.output_tokens += usage.output_tokens;
    }
    let ledger = engine.token_summary(root.id).await.unwrap();
    let reconciliation = engine.token_reconciliation().await.unwrap();
    let report = serde_json::json!({
        "scenario": "EXP-6 with a real provider",
        "provider": format!("{kind:?} CLI, its default model"),
        "settled_in_time": settled,
        "engine_errors": errors,
        "provider_failures": provider.failures.lock().await.clone(),
        "root_status": format!("{status:?}"),
        "app_js_changed": changed,
        "model_calls": calls.len(),
        "calls_without_reported_usage": calls.iter().filter(|usage| usage.is_none()).count(),
        "reported_by_provider": {
            "input": reported.input_tokens,
            "cached_input": reported.cached_input_tokens,
            "output": reported.output_tokens,
        },
        "ledger": {
            "calls": ledger.calls,
            "input": ledger.total.input,
            "cached_input": ledger.total.cached_input,
            "output": ledger.total.output,
        },
        "difference_percent": {
            "input": difference_percent(ledger.total.input, reported.input_tokens),
            "cached_input": difference_percent(ledger.total.cached_input, reported.cached_input_tokens),
            "output": difference_percent(ledger.total.output, reported.output_tokens),
            "ledger_against_usage_events": reconciliation.difference_percent(),
        },
    });
    let json = serde_json::to_string_pretty(&report).unwrap();
    println!("{json}");
    if let Ok(path) = std::env::var("VOFF_REAL_PROVIDER_OUT") {
        std::fs::write(path, format!("{json}\n")).unwrap();
    }
    assert!(!calls.is_empty(), "no model call was made\n{json}");
    assert_eq!(ledger.calls, calls.len(), "a call missing from the ledger");
    for (ledger, reported) in [
        (ledger.total.input, reported.input_tokens),
        (ledger.total.cached_input, reported.cached_input_tokens),
        (ledger.total.output, reported.output_tokens),
    ] {
        assert!(difference_percent(ledger, reported) < 1.0, "{json}");
    }
}
