//! Phase 1 benchmark: EXP-6, a one-line change delegated by the Lead to a
//! worker who verifies it with node, after which the root completes.
//!
//! It measures model calls, input characters per request and per role
//! (lead, worker, review) and storage reads per model call, with and without
//! unrelated history in other sessions. Set `VOFF_BENCH_OUT` to a path to
//! write the measurement as JSON (bench/phase1-baseline.json was recorded
//! this way before any Phase 1 change).
mod common;

use common::counting::Counting;
use common::*;
use std::sync::Arc;
use tokio::sync::Mutex;
use voff_core::*;
use voff_provider::*;
use voff_storage::{InMemoryRepository, Repository};

const ORIGINAL: &str = "const greeting = \"hello\";\nconsole.log(greeting);\n";
const CHANGED: &str = "const greeting = \"hi\";\nconsole.log(greeting);\n";

#[derive(Clone, Debug, serde::Serialize)]
struct Request {
    role: &'static str,
    kind: String,
    message_chars: usize,
    tool_chars: usize,
    input_chars: usize,
}

/// Records every request before the scripted team answers it.
struct Recorder {
    team: Arc<Team>,
    repo: Arc<dyn Repository>,
    requests: Mutex<Vec<Request>>,
}

#[async_trait::async_trait]
impl ModelProvider for Recorder {
    fn descriptor(&self) -> ProviderDescriptor {
        self.team.descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        self.team.models().await
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        let reviewing = request.tools.iter().any(|t| t.name == "workflow.decide");
        let text = request
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<String>();
        let (role, kind) = if reviewing {
            let action = text
                .split("Review this exact action: ")
                .nth(1)
                .and_then(|rest| rest.lines().next())
                .map_or_else(|| "recovery".to_owned(), |a| a.trim().to_owned());
            ("review", action)
        } else {
            let task = self.repo.task(request.task_id).await.unwrap().unwrap();
            let owner = self.repo.agent(task.owner).await.unwrap().unwrap();
            (
                if owner.name == "Lead" {
                    "lead"
                } else {
                    "worker"
                },
                "work".to_owned(),
            )
        };
        let message_chars = request
            .messages
            .iter()
            .map(|m| m.content.chars().count())
            .sum::<usize>();
        let tool_chars = request
            .tools
            .iter()
            .map(|t| t.name.len() + t.description.chars().count() + t.input_schema.len())
            .sum::<usize>();
        self.requests.lock().await.push(Request {
            role,
            kind,
            message_chars,
            tool_chars,
            input_chars: message_chars + tool_chars,
        });
        self.team.start(request, sink, cancel).await
    }
}

/// The worker reads app.js, changes the line, runs it with node and
/// completes; each step is taken as soon as the previous one is recorded.
fn worker_step(c: &Call<'_>) -> Response {
    let reads = own_artifacts(c, "file_read");
    let patched = own_artifacts(c, "task_checkpoint")
        .iter()
        .any(|a| a.preview.contains("workspace patch was applied"));
    let reports = own_artifacts(c, "test_report");
    if reads.is_empty() {
        call(
            "file.read",
            serde_json::json!({"path": "app.js", "offset": 0}),
        )
    } else if !patched {
        call(
            "file.patch",
            serde_json::json!({"path": "app.js", "replacement": CHANGED}),
        )
    } else if let Some(report) = reports.last() {
        complete(c, &[report.id])
    } else {
        call(
            "process.test",
            serde_json::json!({"program": "node", "args": ["app.js"], "purpose": "Run app.js with node", "verification": true}),
        )
    }
}

fn script(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(call(
            "task.delegate",
            serde_json::json!({
                "target_agent": "Api",
                "objective": "In app.js change the greeting from \"hello\" to \"hi\".",
                "owned_paths": ["app.js"],
                "acceptance_criteria": ["app.js prints hi when run with node"],
            }),
        )),
        (Kind::Work, "Api") => Some(worker_step(c)),
        _ => None,
    }
}

#[derive(Debug, serde::Serialize)]
struct Measurement {
    scenario: &'static str,
    model_calls: usize,
    calls_by_role: std::collections::BTreeMap<&'static str, usize>,
    input_chars_total: usize,
    input_chars_by_role: std::collections::BTreeMap<&'static str, usize>,
    requests: Vec<Request>,
    storage_read_calls: u64,
    storage_rows_read: u64,
    storage_read_calls_per_model_call: f64,
    storage_rows_per_model_call: f64,
    foreign_artifacts: usize,
}

/// Unrelated history: finished tasks with artifacts in other sessions.
async fn seed_foreign_history(repo: &InMemoryRepository, owner: AgentId, artifacts: usize) {
    for index in 0..artifacts {
        let session = SessionId::new();
        let task = Task::root(
            owner,
            format!("old work {index}"),
            vec![],
            TaskLimits::default(),
        );
        repo.save_task(task.clone()).await.unwrap();
        repo.append_event(CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: Some(task.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TaskCreated,
        })
        .await
        .unwrap();
        repo.save_artifact(Artifact {
            id: ArtifactId::new(),
            producer: task.id,
            kind: "file_read".into(),
            location: "old.txt".into(),
            digest: String::new(),
            preview: "unrelated".into(),
        })
        .await
        .unwrap();
    }
}

async fn run_exp6(foreign_artifacts: usize) -> Measurement {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), ORIGINAL).unwrap();
    let options = Options::default();
    let agents = agents(&options);
    let inner = InMemoryRepository::default();
    for agent in &agents {
        inner.save_agent(agent.clone()).await.unwrap();
    }
    seed_foreign_history(&inner, agents[0].id, foreign_artifacts).await;
    let repo = Arc::new(Counting::new(inner.clone()));
    let observer: Arc<dyn Repository> = Arc::new(inner.clone());
    let recorder = Arc::new(Recorder {
        team: Arc::new(Team::new(observer.clone(), script)),
        repo: observer,
        requests: Mutex::new(vec![]),
    });
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        recorder.clone(),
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
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let _ = engine.run_task_and_schedule(root.id, 3).await;
        for _ in 0..20 {
            if repo.task(root.id).await.unwrap().unwrap().status == TaskStatus::Completed {
                break;
            }
            engine.heartbeat_tick(3).await.unwrap();
        }
    })
    .await
    .expect("EXP-6 did not settle");
    assert_eq!(
        inner.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(&inner, session).await
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("app.js")).unwrap(),
        CHANGED
    );
    let requests = recorder.requests.lock().await.clone();
    let mut calls_by_role = std::collections::BTreeMap::new();
    let mut input_chars_by_role = std::collections::BTreeMap::new();
    for request in &requests {
        *calls_by_role.entry(request.role).or_insert(0) += 1;
        *input_chars_by_role.entry(request.role).or_insert(0) += request.input_chars;
    }
    let model_calls = requests.len();
    let calls = repo.reads.calls();
    let rows = repo.reads.rows();
    Measurement {
        scenario: "EXP-6",
        model_calls,
        calls_by_role,
        input_chars_total: requests.iter().map(|r| r.input_chars).sum(),
        input_chars_by_role,
        requests,
        storage_read_calls: calls,
        storage_rows_read: rows,
        storage_read_calls_per_model_call: calls as f64 / model_calls as f64,
        storage_rows_per_model_call: rows as f64 / model_calls as f64,
        foreign_artifacts,
    }
}

#[tokio::test]
async fn exp6_benchmark() {
    let plain = run_exp6(0).await;
    let with_history = run_exp6(1_000).await;
    let report = serde_json::json!({
        "exp6": plain,
        "exp6_with_foreign_history": with_history,
    });
    let json = serde_json::to_string_pretty(&report).unwrap();
    println!("{json}");
    if let Ok(path) = std::env::var("VOFF_BENCH_OUT") {
        std::fs::write(path, format!("{json}\n")).unwrap();
    }
}

/// Phase 1 acceptance: what one model turn reads from storage does not
/// depend on how much history other sessions have.
#[tokio::test]
async fn storage_reads_per_turn_do_not_grow_with_other_sessions() {
    let plain = run_exp6(0).await;
    let with_history = run_exp6(1_000).await;
    assert_eq!(plain.model_calls, with_history.model_calls);
    assert_eq!(plain.storage_read_calls, with_history.storage_read_calls);
    assert_eq!(
        plain.storage_rows_read, with_history.storage_rows_read,
        "rows read per turn grew with 1000 foreign artifacts"
    );
}
