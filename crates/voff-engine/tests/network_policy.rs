//! Phase 5: an agent's process runs without the network unless the user's
//! project policy names the command in `network_commands`.
mod common;

use common::*;
use std::sync::Arc;
use voff_core::*;
use voff_storage::{InMemoryRepository, Repository};

/// Connects to a routable address and prints what happened.
const PROBE: &str = "import socket\ns=socket.socket(); s.settimeout(3)\ntry:\n    s.connect(('1.1.1.1', 443)); print('probe: connected')\nexcept PermissionError as e: print('probe: denied', e)\nexcept Exception as e: print('probe: failed', type(e).__name__)\n";

/// What the probe printed when the Lead ran it, with `network_commands`.
async fn probe(network_commands: serde_json::Value) -> String {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("probe.py"), PROBE).unwrap();
    std::fs::create_dir_all(dir.path().join(".voff")).unwrap();
    std::fs::write(
        dir.path().join(voff_engine::PROJECT_POLICY_PATH),
        serde_json::json!({ "network_commands": network_commands }).to_string(),
    )
    .unwrap();
    let repo = Arc::new(InMemoryRepository::default());
    let options = Options::default();
    let agents = agents(&options);
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let team = Arc::new(Team::new(repo.clone(), |call| {
        Some(match (&call.kind, call.nth) {
            (Kind::Work, 0) => common::call(
                "process.test",
                serde_json::json!({"program": "python3", "args": ["probe.py"], "purpose": "Run the probe", "verification": false}),
            ),
            (Kind::Work, _) => blocked("Done probing."),
            _ => approve(),
        })
    }));
    let session = SessionId::new();
    let engine = engine(repo.clone(), team, session, &agents, dir.path(), &options);
    let root = engine
        .create_task(agents[0].id, "Probe the network", vec!["It ran".into()])
        .await
        .unwrap();
    engine.mark_ready(root.id).await.unwrap();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        engine.run_task_and_schedule(root.id, 3),
    )
    .await;
    repo.artifacts()
        .await
        .unwrap()
        .into_iter()
        .filter(|artifact| artifact.kind == "test_report")
        .map(|artifact| artifact.preview)
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn a_process_reaches_the_network_only_if_the_policy_names_it() {
    let isolation = voff_tools::network_isolation();
    let voff_tools::NetworkIsolation::Isolated(_) = isolation else {
        eprintln!("network isolation unavailable here: {isolation:?}");
        return;
    };
    let blocked = probe(serde_json::json!([])).await;
    assert!(blocked.contains("probe: denied"), "{blocked}");
    // Another command on the list does not open this one.
    let other = probe(serde_json::json!([["npm", "install"]])).await;
    assert!(other.contains("probe: denied"), "{other}");
    let allowed = probe(serde_json::json!([["python3", "probe.py"]])).await;
    assert!(allowed.contains("probe: "), "{allowed}");
    assert!(!allowed.contains("probe: denied"), "{allowed}");
}
