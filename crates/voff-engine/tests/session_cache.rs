//! The session's task IDs are cached: a pass reads only the events
//! recorded since the previous pass, and an event written by another
//! engine on the same storage is still seen.
mod common;
use common::counting::Counting;
use std::sync::Arc;
use tokio::sync::mpsc;
use voff_core::*;
use voff_engine::Engine;
use voff_provider::MockProvider;
use voff_storage::{InMemoryRepository, Repository};

type Repo = Counting<InMemoryRepository>;

fn engine(repo: Arc<Repo>, session: SessionId) -> Engine<Repo> {
    let (events, mut receiver) = mpsc::channel(1024);
    tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    Engine::new(repo, Arc::new(MockProvider::new(vec![])), session, events)
        .with_automatic_review(true)
}

#[tokio::test]
async fn each_event_is_read_once_for_the_session_task_ids() {
    let repo = Arc::new(Counting::new(InMemoryRepository::default()));
    let session = SessionId::new();
    let first = engine(Arc::clone(&repo), session);
    for title in ["a", "b", "c"] {
        first
            .create_task(AgentId::new(), title, vec![])
            .await
            .unwrap();
    }
    first.has_background_work().await.unwrap();
    let recorded = repo.inner.events(session).await.unwrap().len() as u64;
    assert!(recorded >= 3);
    assert_eq!(
        repo.reads.events_after_rows(),
        recorded,
        "each recorded event is read exactly once"
    );

    // Passes with nothing new read no event for the task IDs.
    let before = repo.reads.events_after_rows();
    for _ in 0..5 {
        first.has_background_work().await.unwrap();
    }
    let unchanged = repo.inner.events(session).await.unwrap().len() as u64;
    assert_eq!(
        repo.reads.events_after_rows() - before,
        unchanged - recorded,
        "idle passes read old events again"
    );

    // Another engine on the same storage records a task; the next pass
    // reads only what is new.
    let second = engine(Arc::clone(&repo), session);
    second
        .create_task(AgentId::new(), "d", vec![])
        .await
        .unwrap();
    let before = repo.reads.events_after_rows();
    let known = repo.inner.events(session).await.unwrap().len() as u64;
    first.has_background_work().await.unwrap();
    let read = repo.reads.events_after_rows() - before;
    assert!(read >= 1, "the new task's event was not read");
    assert!(
        read <= known - unchanged + 1,
        "old events were read again: {read}"
    );
}
