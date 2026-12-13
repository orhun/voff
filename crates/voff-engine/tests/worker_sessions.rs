//! Phase 1: multi-turn worker sessions.
mod common;

use common::capture::{Capture, text};
use common::*;
use std::{sync::Arc, time::Duration};
use voff_core::*;
use voff_provider::{CanonicalRequest, MessageRole};
use voff_storage::{InMemoryRepository, Repository};

const ORIGINAL: &str = "const greeting = \"hello\";\nconsole.log(greeting);\n";
const CHANGED: &str = "const greeting = \"hi\";\nconsole.log(greeting);\n";

/// The Lead delegates the change; the worker reads, patches, verifies and
/// completes, one step per turn.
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

struct Run {
    engine: Arc<voff_engine::Engine<InMemoryRepository>>,
    repo: Arc<InMemoryRepository>,
    capture: Arc<Capture>,
    session: SessionId,
    root: TaskId,
    _dir: tempfile::TempDir,
}

async fn start(context_window: Option<usize>) -> Run {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), ORIGINAL).unwrap();
    let options = Options::default();
    let agents = agents(&options);
    let repo = Arc::new(InMemoryRepository::default());
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let capture = Arc::new(Capture::new(Arc::new(Team::new(repo.clone(), script))));
    let session = SessionId::new();
    let mut engine = engine(
        repo.clone(),
        capture.clone(),
        session,
        &agents,
        dir.path(),
        &options,
    );
    if let Some(window) = context_window {
        engine = Arc::new(
            Arc::try_unwrap(engine)
                .ok()
                .expect("engine is not shared yet")
                .with_context_window_chars(window),
        );
    }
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
        session,
        root: root.id,
        _dir: dir,
    }
}

async fn finish(run: &Run) {
    tokio::time::timeout(Duration::from_secs(60), async {
        let _ = run.engine.run_task_and_schedule(run.root, 3).await;
        for _ in 0..20 {
            if run.repo.task(run.root).await.unwrap().unwrap().status == TaskStatus::Completed {
                break;
            }
            run.engine.heartbeat_tick(3).await.unwrap();
        }
    })
    .await
    .expect("work did not settle");
    assert_eq!(
        run.repo.task(run.root).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(run.repo.as_ref(), run.session).await
    );
}

async fn worker_requests(run: &Run) -> Vec<CanonicalRequest> {
    let child = run
        .repo
        .tasks()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.parent == Some(run.root))
        .unwrap();
    run.capture
        .work_requests()
        .await
        .into_iter()
        .filter(|r| r.task_id == child.id)
        .collect()
}

/// Each worker turn used to rebuild a fresh [system, user] request. Now a
/// turn sends the same session, extended: the first two messages never
/// change, every earlier message is kept, and the read result and approval
/// outcomes arrive as tool results.
#[tokio::test]
async fn a_worker_turn_continues_its_session() {
    let run = start(None).await;
    finish(&run).await;
    let requests = worker_requests(&run).await;
    assert_eq!(requests.len(), 4, "read, patch, test, complete");
    for pair in requests.windows(2) {
        let (earlier, later) = (&pair[0], &pair[1]);
        assert!(later.messages.len() > earlier.messages.len());
        for (a, b) in earlier.messages.iter().zip(&later.messages) {
            assert_eq!(a.content, b.content, "an earlier message changed");
        }
    }
    let second = &requests[1];
    assert!(matches!(second.messages[0].role, MessageRole::System));
    assert!(matches!(second.messages[1].role, MessageRole::User));
    assert!(matches!(second.messages[2].role, MessageRole::Assistant));
    assert!(second.messages[2].content.contains("file.read"));
    assert!(
        second
            .messages
            .iter()
            .any(|m| matches!(m.role, MessageRole::Tool) && m.content.contains("const greeting")),
        "the read result returns as a tool result\n{}",
        text(second)
    );
    // After the patch waited for approval, its outcome joins the session.
    let third = text(&requests[2]);
    assert!(third.contains("file.patch approved"), "{third}");
    assert!(third.contains("task_checkpoint"), "{third}");
    let fourth = text(&requests[3]);
    assert!(fourth.contains("process.test approved"), "{fourth}");
    assert!(fourth.contains("test_report"), "{fourth}");
}

/// A transcript that outgrows ~60% of the context window is condensed in
/// place: old tool results are shortened, nothing is deleted.
#[tokio::test]
async fn a_long_session_is_condensed_not_deleted() {
    let run = start(Some(5_000)).await;
    finish(&run).await;
    let child = run
        .repo
        .tasks()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.parent == Some(run.root))
        .unwrap();
    let transcript = run.repo.transcript(child.id).await.unwrap();
    let requests = worker_requests(&run).await;
    let last = requests.last().unwrap();
    assert!(
        transcript
            .iter()
            .any(|entry| entry.condensed && entry.content.contains(voff_engine::CONDENSED_MARKER)),
        "{transcript:#?}"
    );
    // Nothing was deleted: the last request has every entry written before
    // it, and the condensed read keeps its header with the artifact id.
    assert!(transcript.len() >= last.messages.len());
    let read = transcript
        .iter()
        .find(|entry| entry.content.contains("file_read · app.js"))
        .expect("the read result is still in the session");
    assert!(read.condensed, "{read:#?}");
    assert!(!read.content.contains("console.log"));
    // The system and objective messages are never condensed.
    assert!(!transcript[0].condensed && !transcript[1].condensed);
}

/// The session lives in SQLite: killed mid-session, the reopened engine
/// continues from the stored transcript instead of starting over.
#[tokio::test]
async fn a_session_resumes_from_its_transcript_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("voff.sqlite");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("app.js"), ORIGINAL).unwrap();
    let options = Options::default();
    let agents = agents(&options);
    let session = SessionId::new();
    let root = {
        let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
        for agent in &agents {
            repo.save_agent(agent.clone()).await.unwrap();
        }
        // Hang on the worker's second turn, after its read was recorded.
        let capture = Arc::new(Capture::hanging(
            Arc::new(Team::new(repo.clone(), script)),
            |request, _| text(request).contains("const greeting = \"hello\""),
        ));
        let engine = engine(
            repo.clone(),
            capture.clone(),
            session,
            &agents,
            &workspace,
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
        let run = tokio::spawn({
            let engine = engine.clone();
            async move {
                let _ = engine.run_task_and_schedule(root.id, 3).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), capture.entered.notified())
            .await
            .expect("the second worker turn never started");
        run.abort();
        let _ = run.await;
        root
    };
    let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
    voff_engine::recover_interrupted_turns(repo.as_ref(), session)
        .await
        .unwrap();
    let capture = Arc::new(Capture::new(Arc::new(Team::new(repo.clone(), script))));
    let engine = engine(
        repo.clone(),
        capture.clone(),
        session,
        &agents,
        &workspace,
        &options,
    );
    for _ in 0..30 {
        engine.heartbeat_tick(3).await.unwrap();
        if repo.task(root.id).await.unwrap().unwrap().status == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        repo.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), session).await
    );
    let first_after_restart = capture.work_requests().await.remove(0);
    let resumed = text(&first_after_restart);
    assert!(
        resumed.contains("const greeting = \"hello\"") && resumed.contains("file.read"),
        "the reopened session starts from its transcript\n{resumed}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("app.js")).unwrap(),
        CHANGED
    );
}
