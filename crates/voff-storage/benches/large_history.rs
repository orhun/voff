//! Large history: event throughput, and the reads of one model turn in a
//! database full of other sessions.
//!
//! The second part runs the session-scoped reads a turn makes (its
//! session's events, approvals, tasks, artifacts and dependencies) with no
//! other sessions and with many, and checks that the rows they read stay
//! the same: other sessions' records are never loaded.
use std::time::Instant;
use voff_core::{
    AgentId, Artifact, ArtifactId, CanonicalEvent, CanonicalEventKind, EventId, FormationId,
    Session, SessionId, Task, TaskId, TaskLimits,
};
use voff_storage::{Repository, SqliteRepository};

const FOREIGN_SESSIONS: usize = 2_000;
const ARTIFACTS_PER_FOREIGN_SESSION: usize = 5;

async fn session_with_work(
    repository: &SqliteRepository,
    artifacts: usize,
) -> (SessionId, Vec<TaskId>) {
    let session = SessionId::new();
    let task = Task::root(AgentId::new(), "work", vec![], TaskLimits::default());
    repository.save_task(task.clone()).await.expect("task");
    repository
        .append_event(CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: Some(task.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TaskCreated,
        })
        .await
        .expect("event");
    for _ in 0..artifacts {
        repository
            .save_artifact(Artifact {
                id: ArtifactId::new(),
                producer: task.id,
                kind: "file_read".into(),
                location: "app.js".into(),
                digest: String::new(),
                preview: "x".repeat(200),
            })
            .await
            .expect("artifact");
    }
    (session, vec![task.id])
}

/// Rows the scoped reads of one turn return.
async fn turn_rows(repository: &SqliteRepository, session: SessionId, tasks: &[TaskId]) -> usize {
    repository.events(session).await.expect("events").len()
        + repository
            .approvals(session)
            .await
            .expect("approvals")
            .len()
        + repository.tasks_by_ids(tasks).await.expect("tasks").len()
        + repository
            .artifacts_for_tasks(tasks)
            .await
            .expect("artifacts")
            .len()
        + repository
            .dependencies_for_tasks(tasks)
            .await
            .expect("dependencies")
            .len()
}

fn main() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let repository = SqliteRepository::open_in_memory()
            .await
            .expect("repository");
        let session = Session {
            id: SessionId::new(),
            formation_id: FormationId::new(),
            workspace: ".".into(),
            created_at: chrono::Utc::now(),
        };
        repository
            .save_session(session.clone())
            .await
            .expect("session");

        let started = Instant::now();
        for index in 0..10_000 {
            repository
                .append_event(CanonicalEvent {
                    id: EventId::new(),
                    session_id: session.id,
                    task_id: None,
                    created_at: chrono::Utc::now(),
                    kind: CanonicalEventKind::TextDelta(format!("event {index}")),
                })
                .await
                .expect("event");
        }
        let write_elapsed = started.elapsed();
        let started = Instant::now();
        let events = repository.events(session.id).await.expect("events");
        let read_elapsed = started.elapsed();
        assert_eq!(events.len(), 10_000);
        println!(
            "large_history events=10000 write_ms={} read_ms={}",
            write_elapsed.as_millis(),
            read_elapsed.as_millis()
        );

        // One turn's reads, alone in the database and among other sessions.
        let scoped = SqliteRepository::open_in_memory()
            .await
            .expect("repository");
        let (mine, tasks) = session_with_work(&scoped, 10).await;
        let started = Instant::now();
        let alone = turn_rows(&scoped, mine, &tasks).await;
        let alone_elapsed = started.elapsed();
        for _ in 0..FOREIGN_SESSIONS {
            session_with_work(&scoped, ARTIFACTS_PER_FOREIGN_SESSION).await;
        }
        let started = Instant::now();
        let crowded = turn_rows(&scoped, mine, &tasks).await;
        let crowded_elapsed = started.elapsed();
        println!(
            "large_history turn_rows foreign_artifacts=0 rows={alone} read_us={} foreign_artifacts={} rows={crowded} read_us={}",
            alone_elapsed.as_micros(),
            FOREIGN_SESSIONS * ARTIFACTS_PER_FOREIGN_SESSION,
            crowded_elapsed.as_micros()
        );
        assert_eq!(
            alone, crowded,
            "a turn's reads must not grow with other sessions' history"
        );
    });
}
