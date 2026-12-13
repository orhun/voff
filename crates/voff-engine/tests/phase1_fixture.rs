//! A database written by phase-1-done opens with the work-item model and
//! its session continues.
//!
//! `fixtures/phase1-done/voff.sqlite` was written by the phase-1-done code:
//! the scripted team's plan ("Build the app", delegated to api, ui and
//! integrate), with the process killed while the lead reviewed the
//! workers' patches. `ids.json` names its session and root task. The
//! database has no event `seq` column, no milestones table, and its tasks
//! have none of the work-item fields.
mod common;
use common::*;
use std::sync::Arc;
use voff_core::*;
use voff_storage::Repository;

struct Fixture {
    _dir: tempfile::TempDir,
    db: std::path::PathBuf,
    workspace: std::path::PathBuf,
    session: SessionId,
    root: TaskId,
}

/// A private copy of the fixture: opening a database migrates it.
fn copy_fixture() -> Fixture {
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/phase1-done");
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("voff.sqlite");
    std::fs::copy(source.join("voff.sqlite"), &db).unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ids: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(source.join("ids.json")).unwrap()).unwrap();
    Fixture {
        _dir: dir,
        db,
        workspace,
        session: ids["session"].as_str().unwrap().parse().unwrap(),
        root: ids["root"].as_str().unwrap().parse().unwrap(),
    }
}

/// The fixture's agents in the order the test helpers expect: Lead first.
async fn saved_agents(repo: &impl Repository) -> Vec<AgentProfile> {
    let saved = repo.agents().await.unwrap();
    ["Lead", "Api", "Ui", "Integrator"]
        .into_iter()
        .map(|name| saved.iter().find(|a| a.name == name).unwrap().clone())
        .collect()
}

#[tokio::test]
async fn a_phase1_database_opens_as_work_items() {
    let f = copy_fixture();
    let repo = voff_storage::SqliteRepository::open(&f.db).await.unwrap();
    let events = repo.events(f.session).await.unwrap();
    assert!(events.len() >= 30, "{} events", events.len());
    // The log reads in its old order and incremental reads agree with it.
    let (tail, cursor) = repo.events_after(f.session, 10).await.unwrap();
    assert_eq!(cursor, events.len() as u64);
    assert_eq!(
        tail.iter().map(|e| e.id).collect::<Vec<_>>(),
        events[10..].iter().map(|e| e.id).collect::<Vec<_>>()
    );
    let root = repo.task(f.root).await.unwrap().unwrap();
    assert_eq!(root.goal(), "Build the app");
    let children = repo
        .tasks()
        .await
        .unwrap()
        .into_iter()
        .filter(|t| t.parent == Some(f.root))
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 3);
    for item in children.iter().chain([&root]) {
        assert_eq!(item.milestone, None);
        assert!(item.capabilities.is_empty() && item.checks.is_empty());
        assert_eq!(item.budget, WorkBudget::default());
    }
    // The workers' scopes survive as the items' owned paths.
    assert!(children.iter().any(|item| !item.owned_paths().is_empty()));
    assert!(repo.milestones(f.root).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_phase1_session_continues_to_completion() {
    let f = copy_fixture();
    let repo = Arc::new(voff_storage::SqliteRepository::open(&f.db).await.unwrap());
    let agents = saved_agents(repo.as_ref()).await;
    // Open the session as the app does, then heartbeat only.
    voff_engine::recover_interrupted_turns(repo.as_ref(), f.session)
        .await
        .unwrap();
    let script = |_: &Call<'_>| None;
    let team = Arc::new(Team::new(repo.clone(), script));
    let engine = engine(
        repo.clone(),
        team,
        f.session,
        &agents,
        &f.workspace,
        &Options::default(),
    );
    for _ in 0..40 {
        engine.heartbeat_tick(3).await.unwrap();
        if repo.task(f.root).await.unwrap().unwrap().status == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        repo.task(f.root).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), f.session).await
    );
    assert!(!engine.has_background_work().await.unwrap());
    // New events continue the old log.
    let events = repo.events(f.session).await.unwrap();
    let (_, cursor) = repo.events_after(f.session, 0).await.unwrap();
    assert_eq!(cursor, events.len() as u64);
}
