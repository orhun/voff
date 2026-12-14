//! Phase 1 benchmark: EXP-6, a one-line change delegated by the Lead to a
//! worker who verifies it with node, after which the root completes.
//!
//! It measures model calls, input characters per request and per role
//! (lead, worker, review) and storage reads per model call, with and without
//! unrelated history in other sessions. Set `VOFF_BENCH_OUT` to a path to
//! write the measurement as JSON (bench/phase1-baseline.json was recorded
//! this way before any Phase 1 change).
//!
//! Two workers run the same scenario. The baseline worker takes one action
//! per turn, as the pre-Phase-1 protocol required. The Phase 1 worker uses
//! what Phase 1 added: it edits from the workspace snapshot it was given,
//! sends the edit and its node check in one response, and the project's
//! policy file lets the checked edit and the allow-listed command run
//! without a review. `VOFF_BENCH_RESULT_OUT` writes its measurement
//! (bench/phase1-result.json was recorded this way at the end of Phase 1).
//!
//! Phase 2 gives the root an acceptance turn of its own instead of closing
//! it from the worker's summary. The Phase 2 worker sends its edit, check
//! and completion in one response, citing `latest:test_report`.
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

/// The Phase 1 worker: one edit and its check in one response, then the
/// completion citing the test report.
fn phase1_worker_step(c: &Call<'_>) -> Response {
    let patched = own_artifacts(c, "task_checkpoint")
        .iter()
        .any(|a| a.preview.contains("workspace patch was applied"));
    if let Some(report) = own_artifacts(c, "test_report").last() {
        return complete(c, &[report.id]);
    }
    let test = ProviderEvent::ToolRequest(StructuredToolRequest {
        id: ToolCallId::new(),
        name: "process.test".into(),
        arguments_json: serde_json::json!({"program": "node", "args": ["app.js"], "purpose": "Run app.js with node", "verification": true}).to_string(),
    });
    if patched {
        return Ok(vec![test, ProviderEvent::Completed]);
    }
    let edit = ProviderEvent::ToolRequest(StructuredToolRequest {
        id: ToolCallId::new(),
        name: "file.patch".into(),
        arguments_json: serde_json::json!({"path": "app.js", "edits": [{"old_text": "\"hello\"", "new_text": "\"hi\""}]}).to_string(),
    });
    Ok(vec![edit, test, ProviderEvent::Completed])
}

/// The Phase 2 worker: the edit, its check and the completion in one
/// response. The completion cites `latest:test_report`, the report the
/// check records just before it runs.
fn phase2_worker_step(c: &Call<'_>) -> Response {
    let edit = ProviderEvent::ToolRequest(StructuredToolRequest {
        id: ToolCallId::new(),
        name: "file.patch".into(),
        arguments_json: serde_json::json!({"path": "app.js", "edits": [{"old_text": "\"hello\"", "new_text": "\"hi\""}]}).to_string(),
    });
    let test = ProviderEvent::ToolRequest(StructuredToolRequest {
        id: ToolCallId::new(),
        name: "process.test".into(),
        arguments_json: serde_json::json!({"program": "node", "args": ["app.js"], "purpose": "Run app.js with node", "verification": true}).to_string(),
    });
    let done = ProviderEvent::ToolRequest(StructuredToolRequest {
        id: ToolCallId::new(),
        name: "task.complete".into(),
        arguments_json: serde_json::json!({
            "summary": "app.js now greets with hi",
            "evidence": (0..c.task.acceptance_criteria.len()).map(|criterion| serde_json::json!({
                "criterion": criterion,
                "artifact_ids": ["latest:test_report"],
                "explanation": "node app.js printed hi"
            })).collect::<Vec<_>>(),
        })
        .to_string(),
    });
    Ok(vec![edit, test, done, ProviderEvent::Completed])
}

/// The project policy of the Phase 1 run: JavaScript is parsed before any
/// patch is approved, and running app.js is allow-listed.
const PROJECT_POLICY: &str = r#"{
    "checks": [{"extensions": ["js"], "program": "node", "args": ["--check", "{file}"]}],
    "allowed_commands": [["node", "app.js"]]
}"#;

#[derive(Clone, Copy, PartialEq)]
enum Worker {
    OneActionPerTurn,
    Phase1,
    Phase2,
}

fn phase2_script(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Api") => Some(phase2_worker_step(c)),
        _ => script(c),
    }
}

fn phase1_script(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Api") => Some(phase1_worker_step(c)),
        _ => script(c),
    }
}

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
    /// Reads of the session's whole event log.
    full_log_reads: u64,
    /// Events the session recorded, and event rows read incrementally.
    events_recorded: u64,
    events_read: u64,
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
    run_exp6_with(foreign_artifacts, Worker::OneActionPerTurn).await
}

async fn run_exp6_with(foreign_artifacts: usize, worker: Worker) -> Measurement {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), ORIGINAL).unwrap();
    if worker != Worker::OneActionPerTurn {
        std::fs::create_dir_all(dir.path().join(".voff")).unwrap();
        std::fs::write(dir.path().join(".voff/policy.json"), PROJECT_POLICY).unwrap();
    }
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
        team: Arc::new(match worker {
            Worker::OneActionPerTurn => Team::new(observer.clone(), script),
            Worker::Phase1 => Team::new(observer.clone(), phase1_script),
            Worker::Phase2 => Team::new(observer.clone(), phase2_script),
        }),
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
    let events_recorded = inner.events(session).await.unwrap().len() as u64;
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
        full_log_reads: repo.reads.full_log_reads(),
        events_recorded,
        events_read: repo.reads.events_after_rows(),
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

/// Phase 1 acceptance: EXP-6 completes in at most 4 model calls with at
/// least 40% fewer input characters than bench/phase1-baseline.json.
#[tokio::test]
async fn exp6_meets_the_phase1_targets() {
    let baseline: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../bench/phase1-baseline.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let baseline_chars = baseline["exp6"]["input_chars_total"].as_u64().unwrap() as usize;
    let baseline_calls = baseline["exp6"]["model_calls"].as_u64().unwrap() as usize;
    // Phase 2 gives the root an acceptance turn of its own (one more Lead
    // call), so the four calls are met by the worker that sends its edit,
    // check and completion in one response (latest:test_report).
    let result = run_exp6_with(0, Worker::Phase2).await;
    let with_history = run_exp6_with(1_000, Worker::Phase2).await;
    // The Phase 1 worker (edit and check, then completion in a second
    // turn), kept for comparison: five calls now.
    let phase1_worker = run_exp6_with(0, Worker::Phase1).await;
    let saved = 1.0 - result.input_chars_total as f64 / baseline_chars as f64;
    let report = serde_json::json!({
        "phase1_worker": {"model_calls": phase1_worker.model_calls, "input_chars_total": phase1_worker.input_chars_total},
        "baseline": {"model_calls": baseline_calls, "input_chars_total": baseline_chars},
        "exp6": result,
        "exp6_with_foreign_history": with_history,
        "input_chars_saved_percent": (saved * 1000.0).round() / 10.0,
    });
    let json = serde_json::to_string_pretty(&report).unwrap();
    println!("{json}");
    if let Ok(path) = std::env::var("VOFF_BENCH_RESULT_OUT") {
        std::fs::write(path, format!("{json}\n")).unwrap();
    }
    assert!(
        result.model_calls <= 4,
        "{} model calls",
        result.model_calls
    );
    assert!(
        result.input_chars_total * 10 <= baseline_chars * 6,
        "{} input characters against a baseline of {baseline_chars}",
        result.input_chars_total
    );
    assert_eq!(result.storage_rows_read, with_history.storage_rows_read);
}

/// Phase 2 acceptance (A2): with the session projection, a model call reads
/// fewer than the Phase 1 baseline's 418 storage rows, independent of other
/// sessions' history. No pass reads the whole event log; each recorded event
/// is read once. `VOFF_BENCH_PHASE2_OUT` writes bench/phase2-result.json.
#[tokio::test]
async fn exp6_reads_from_the_session_projection() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench");
    let read = |name: &str| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(root.join(name)).unwrap()).unwrap()
    };
    let phase1 = read("phase1-result.json");
    let baseline_rows = phase1["session_task_id_cache"]["storage_rows_per_model_call_baseline"]
        .as_f64()
        .unwrap();
    let phase1_rows = phase1["exp6"]["storage_rows_per_model_call"]
        .as_f64()
        .unwrap();
    let phase1_chars = phase1["exp6"]["input_chars_total"].as_u64().unwrap() as usize;
    let phase1_calls = phase1["exp6"]["model_calls"].as_u64().unwrap() as usize;
    let result = run_exp6_with(0, Worker::Phase2).await;
    let with_history = run_exp6_with(1_000, Worker::Phase2).await;
    let report = serde_json::json!({
        "model_calls": {"phase1": phase1_calls, "phase2": result.model_calls},
        "input_chars_total": {
            "phase1": phase1_chars,
            "phase2": result.input_chars_total,
            "phase2_over_phase1_percent":
                ((result.input_chars_total as f64 / phase1_chars as f64 - 1.0) * 1000.0).round() / 10.0,
        },
        "storage_rows_per_model_call": {
            "baseline": baseline_rows,
            "phase1": phase1_rows,
            "phase2": result.storage_rows_per_model_call,
            "phase2_with_foreign_history": with_history.storage_rows_per_model_call,
        },
        "exp6": result,
        "exp6_with_foreign_history": with_history,
    });
    let json = serde_json::to_string_pretty(&report).unwrap();
    println!("{json}");
    if let Ok(path) = std::env::var("VOFF_BENCH_PHASE2_OUT") {
        std::fs::write(path, format!("{json}\n")).unwrap();
    }
    // EXP-6 does not regress: the root's acceptance turn is one more Lead
    // call, so the worker sends its edit, check and completion at once.
    assert!(
        result.model_calls <= 4,
        "{} model calls",
        result.model_calls
    );
    // Phase 3 redefined the target (B6): typed messages add the
    // message.send tool to every work request, so EXP-6 may use at most 15%
    // more input than Phase 2 measured.
    let phase2_chars = read("phase2-result.json")["input_chars_total"]["phase2"]
        .as_u64()
        .unwrap() as usize;
    assert!(
        result.input_chars_total * 100 <= phase2_chars * 115,
        "{} input characters against Phase 2's {phase2_chars} (at most 15% more)",
        result.input_chars_total
    );
    assert!(
        result.storage_rows_per_model_call < baseline_rows,
        "{} rows per model call against a baseline of {baseline_rows}",
        result.storage_rows_per_model_call
    );
    assert_eq!(result.storage_rows_read, with_history.storage_rows_read);
    assert_eq!(result.full_log_reads, 0, "a pass read the whole event log");
    assert_eq!(
        result.events_read, result.events_recorded,
        "an event was read more than once"
    );
}

/// Phase 3 target (B6): EXP-6 takes at most five model calls and at most
/// 15% more input characters than bench/phase2-result.json measured.
/// `VOFF_BENCH_PHASE3_OUT` writes it to bench/phase3-result.json as
/// `exp6`, beside the three-milestone measurement.
#[tokio::test]
async fn exp6_meets_the_phase3_targets() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench");
    let phase2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("phase2-result.json")).unwrap())
            .unwrap();
    let phase2_chars = phase2["input_chars_total"]["phase2"].as_u64().unwrap() as usize;
    let phase2_calls = phase2["model_calls"]["phase2"].as_u64().unwrap() as usize;
    let result = run_exp6_with(0, Worker::Phase2).await;
    let limit = phase2_chars * 115 / 100;
    let report = serde_json::json!({
        "model_calls": {"phase2": phase2_calls, "phase3": result.model_calls, "limit": 5},
        "input_chars_total": {
            "phase2": phase2_chars,
            "phase3": result.input_chars_total,
            "limit": limit,
            "phase3_over_phase2_percent":
                ((result.input_chars_total as f64 / phase2_chars as f64 - 1.0) * 1000.0).round() / 10.0,
        },
        "input_tokens_estimated": estimated_tokens(result.input_chars_total),
        "input_chars_by_role": result.input_chars_by_role,
        "calls_by_role": result.calls_by_role,
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    if let Ok(path) = std::env::var("VOFF_BENCH_PHASE3_OUT") {
        write_bench_section(&path, "exp6", report);
    }
    assert!(
        result.model_calls <= 5,
        "{} model calls",
        result.model_calls
    );
    assert!(
        result.input_chars_total * 100 <= phase2_chars * 115,
        "{} input characters against Phase 2's {phase2_chars} (at most 15% more)",
        result.input_chars_total
    );
}

/// Phase 4 (A): EXP-6 spends no more than bench/phase3-result.json
/// measured, in model calls and input characters (and so estimated
/// tokens). `VOFF_BENCH_PHASE4_OUT` writes it to
/// bench/phase4-result.json as `exp6`.
#[tokio::test]
async fn exp6_spends_no_more_than_phase3() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench");
    let phase3: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("phase3-result.json")).unwrap())
            .unwrap();
    let phase3 = &phase3["exp6"];
    let phase3_chars = phase3["input_chars_total"]["phase3"].as_u64().unwrap() as usize;
    let phase3_calls = phase3["model_calls"]["phase3"].as_u64().unwrap() as usize;
    let phase3_tokens = phase3["input_tokens_estimated"].as_u64().unwrap();
    let result = run_exp6_with(0, Worker::Phase2).await;
    let tokens = estimated_tokens(result.input_chars_total);
    let report = serde_json::json!({
        "model_calls": {"phase3": phase3_calls, "phase4": result.model_calls},
        "input_chars_total": {
            "phase3": phase3_chars,
            "phase4": result.input_chars_total,
            "phase4_against_phase3_percent":
                ((result.input_chars_total as f64 / phase3_chars as f64 - 1.0) * 1000.0).round() / 10.0,
        },
        "input_tokens_estimated": {"phase3": phase3_tokens, "phase4": tokens},
        "input_chars_by_role": result.input_chars_by_role,
        "calls_by_role": result.calls_by_role,
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    if let Ok(path) = std::env::var("VOFF_BENCH_PHASE4_OUT") {
        write_bench_section(&path, "exp6", report);
    }
    assert!(
        result.model_calls <= phase3_calls,
        "{} model calls",
        result.model_calls
    );
    assert!(
        result.input_chars_total <= phase3_chars,
        "{} input characters against Phase 3's {phase3_chars}",
        result.input_chars_total
    );
    assert!(tokens <= phase3_tokens);
}
