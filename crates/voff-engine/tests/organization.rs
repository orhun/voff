//! Phase 4 (B1): the team grows and shrinks with the project. A planned
//! item may leave its agent to voff (`target_agent: "auto"`) and name the
//! capabilities it needs. When it becomes ready, the supervisor gives it an
//! agent of the user's team that has them, else reuses an idle agent voff
//! created, else creates one from a capability template. No more agents
//! than the limit work at once, and agents voff created are retired when
//! their milestone is over.
mod common;
use common::*;
use std::time::Duration;
use voff_core::*;
use voff_storage::Repository;

/// A plan whose items leave their agent to voff: (objective, path,
/// capabilities) each.
fn auto_plan(items: &[(&str, &str, &[&str])]) -> serde_json::Value {
    serde_json::json!({
        "shared_contract": "Each item writes its own value file.",
        "proposals": items.iter().map(|(objective, path, capabilities)| serde_json::json!({
            "target_agent": "auto",
            "objective": objective,
            "owned_paths": [path],
            "acceptance_criteria": [format!("{objective} written")],
            "capabilities": capabilities,
        })).collect::<Vec<_>>(),
        "integration": {"target_agent":"Integrator","objective":"integrate","acceptance_criteria":["values match"]}
    })
}

async fn run(options: Options, plan: serde_json::Value) -> (Fixture, Task) {
    let f = fixture(options, move |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", plan.clone())),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    (f, root)
}

fn spawned(events: &[CanonicalEvent]) -> Vec<(AgentId, String, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::AgentSpawned {
                agent_id,
                name,
                capability,
            } => Some((*agent_id, name.clone(), capability.clone())),
            _ => None,
        })
        .collect()
}

fn retired(events: &[CanonicalEvent]) -> Vec<AgentId> {
    events
        .iter()
        .filter_map(|e| match e.kind {
            CanonicalEventKind::AgentRetired { agent_id, .. } => Some(agent_id),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_missing_capability_gets_a_new_agent_and_the_project_completes() {
    let (f, root) = run(
        Options::default(),
        auto_plan(&[("schema", "db", &["database"])]),
    )
    .await;
    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let events = f.events().await;
    let created = spawned(&events);
    assert_eq!(created.len(), 1, "{dump}");
    let (agent, name, capability) = &created[0];
    assert_eq!(capability, "database");
    assert_eq!(name, "Database developer 1");
    let schema = f.child(root.id, "schema").await;
    assert_eq!(schema.owner, *agent);
    assert_eq!(schema.status, TaskStatus::Completed);
    assert!(events.iter().any(|e| e.task_id == Some(schema.id)
        && matches!(&e.kind, CanonicalEventKind::ItemAssigned { owner, reason }
            if owner == agent && reason.contains("no agent of the team has database"))));
    // Once its milestone is over the agent is retired; the user's team
    // is untouched.
    assert_eq!(retired(&events), [*agent], "{dump}");
    assert!(!f.repo.agent(*agent).await.unwrap().unwrap().enabled);
    for configured in &f.agents {
        let now = f.repo.agent(configured.id).await.unwrap().unwrap();
        assert!(now.enabled, "{} was disabled", now.name);
        assert_eq!(now.tools, configured.tools);
        assert_eq!(now.role, configured.role);
    }
}

#[tokio::test]
async fn the_team_takes_what_it_can_least_loaded_first() {
    // Api and Ui both read and patch: no agent is created, and the two
    // items go to different members.
    let (f, root) = run(
        Options::default(),
        auto_plan(&[
            ("left", "left", &["file.read"]),
            ("right", "right", &["file.read"]),
        ]),
    )
    .await;
    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    assert!(spawned(&f.events().await).is_empty(), "{dump}");
    let owner = |id| {
        f.agents
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.clone())
            .unwrap()
    };
    let mut owners = vec![
        owner(f.child(root.id, "left").await.owner),
        owner(f.child(root.id, "right").await.owner),
    ];
    owners.sort();
    assert_eq!(owners, ["Api", "Ui"], "{dump}");
}

#[tokio::test]
async fn an_idle_created_agent_is_reused_before_another_is_created() {
    let (f, root) = run(
        Options::default(),
        auto_plan(&[
            ("tables", "db/tables", &["database"]),
            ("views", "db/views", &["database"]),
        ]),
    )
    .await;
    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let created = spawned(&f.events().await);
    assert_eq!(created.len(), 1, "{dump}");
    assert_eq!(f.child(root.id, "tables").await.owner, created[0].0);
    assert_eq!(f.child(root.id, "views").await.owner, created[0].0);
}

/// The largest number of agents whose items ran at the same time.
fn peak_agents_at_work(events: &[CanonicalEvent], tasks: &[Task]) -> usize {
    let owner = |id: TaskId| {
        tasks
            .iter()
            .find(|t| t.id == id)
            .map(|t| (t.owner, t.parent))
    };
    let mut running = std::collections::HashMap::<TaskId, AgentId>::new();
    let mut peak = 0;
    for event in events {
        let (Some(task), CanonicalEventKind::TaskTransition { from, to }) =
            (event.task_id, &event.kind)
        else {
            continue;
        };
        let Some((agent, Some(_))) = owner(task) else {
            continue;
        };
        if *to == TaskStatus::Running {
            running.insert(task, agent);
        } else if *from == TaskStatus::Running {
            running.remove(&task);
        }
        peak = peak.max(
            running
                .values()
                .collect::<std::collections::HashSet<_>>()
                .len(),
        );
    }
    peak
}

#[tokio::test]
async fn no_more_agents_work_at_once_than_the_limit() {
    let plan = auto_plan(&[
        ("schema", "db", &["database"]),
        ("screens", "web", &["frontend"]),
        ("service", "srv", &["backend"]),
    ]);
    let f = fixture(
        Options {
            max_agents: Some(2),
            max_children: Some(4),
            ..Options::default()
        },
        move |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", plan.clone())),
            _ => None,
        },
    )
    .await;
    // Slow turns, so items that may run together do overlap.
    for name in [
        "Database developer 1",
        "Frontend developer 1",
        "Backend developer 1",
    ] {
        f.team.delay(name, Duration::from_millis(30));
    }
    let root = f.start("Build the app").await;
    f.settle().await;
    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let events = f.events().await;
    assert_eq!(spawned(&events).len(), 3, "{dump}");
    let tasks = f.repo.tasks().await.unwrap();
    assert_eq!(peak_agents_at_work(&events, &tasks), 2, "{dump}");
}

/// Phase 4 (B1): a team configured before Phase 4 runs as it was. The
/// project names its agents, so voff creates none and retires none.
#[tokio::test]
async fn a_named_plan_creates_no_agents() {
    let f = fixture(Options::default(), |_| None).await;
    let root = f.start("Build the app").await;
    f.settle().await;
    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let events = f.events().await;
    assert!(spawned(&events).is_empty(), "{dump}");
    assert!(retired(&events).is_empty(), "{dump}");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::ItemAssigned { .. }))
    );
}

#[tokio::test]
async fn an_auto_item_needing_what_nobody_has_is_refused() {
    let plan = auto_plan(&[("rocket", "rocket", &["rocketry"])]);
    let f = fixture(Options::default(), move |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", plan.clone())),
        // After the refusal the Lead stops: it sends no other plan.
        (Kind::Work, "Lead") => Some(blocked("Nobody can build rockets.")),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    let events = f.events().await;
    assert!(spawned(&events).is_empty());
    assert!(f.children(root.id).await.is_empty());
    let refused = f.repo.artifacts().await.unwrap().into_iter().any(|a| {
        a.producer == root.id
            && a.preview
                .contains("no agent of the team and no capability template has rocketry")
    });
    assert!(refused, "{}", f.dump().await);
}

/// The team `crates/voff/tests/fixtures/phase3-team.toml` loads as (the
/// voff crate's `a_phase3_team_configuration_loads_unchanged` pins it):
/// a Team Lead and two specialists whose speciality is only in their names.
fn phase3_team() -> Vec<AgentProfile> {
    let worker = ["file.read", "search.text", "file.patch", "process.test"];
    let mut lead = profile(
        "Team Lead",
        &[
            "file.read",
            "search.text",
            "task.delegate",
            "review.request",
            "file.patch",
            "process.test",
        ],
    );
    lead.role = "team_lead".into();
    lead.allowed_targets = vec!["Backend Agent".into(), "Frontend Agent".into()];
    lead.delegation_limits = Some(TaskLimits {
        max_children: 2,
        max_delegation_depth: 4,
        ..TaskLimits::default()
    });
    let mut backend = profile("Backend Agent", &worker);
    backend.role = "custom_agent".into();
    let mut frontend = profile("Frontend Agent", &worker);
    frontend.role = "custom_agent".into();
    vec![lead, backend, frontend]
}

/// Phase 4 (B1): the Phase 3 team runs as configured. Its plan names its
/// agents, or asks for a capability one of them has: voff gives that item
/// to the team's own Backend Agent, creates no agent and retires none.
#[tokio::test]
async fn a_phase3_team_runs_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let team = phase3_team();
    let repo = std::sync::Arc::new(voff_storage::InMemoryRepository::default());
    for agent in &team {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let plan = serde_json::json!({
        "shared_contract": "api/value.txt and ui/value.txt both contain value=1.",
        "proposals": [{"target_agent":"auto","objective":"api","owned_paths":["api"],
            "acceptance_criteria":["api value written"],"capabilities":["backend"]}],
        "integration": {"target_agent":"Frontend Agent","objective":"integrate","acceptance_criteria":["values match"]}
    });
    let provider =
        std::sync::Arc::new(Team::new(repo.clone(), move |c| match (&c.kind, c.agent) {
            (Kind::Work, "Team Lead") if c.nth == 0 => Some(call("task.delegate", plan.clone())),
            (Kind::Work, "Team Lead") => Some(complete(c, &delegated_reports(c))),
            _ => None,
        }));
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        provider,
        session,
        &team,
        dir.path(),
        &Options::default(),
    );
    let root = engine
        .create_task(team[0].id, "Build the app", vec!["The app works".into()])
        .await
        .unwrap();
    engine.mark_ready(root.id).await.unwrap();
    for _ in 0..50 {
        if !engine.heartbeat_tick(3).await.unwrap() {
            break;
        }
    }
    let dump = dump(repo.as_ref(), session).await;
    assert_eq!(
        repo.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{dump}"
    );
    let events = repo.events(session).await.unwrap();
    assert!(spawned(&events).is_empty(), "{dump}");
    assert!(retired(&events).is_empty(), "{dump}");
    let tasks = repo.tasks().await.unwrap();
    let api = tasks.iter().find(|t| objective(t) == "api").unwrap();
    assert_eq!(api.owner, team[1].id, "{dump}");
    for agent in &team {
        let now = repo.agent(agent.id).await.unwrap().unwrap();
        assert!(now.enabled);
        assert_eq!(now.tools, agent.tools);
        assert_eq!(now.allowed_targets, agent.allowed_targets);
    }
}

/// Phase 4 B4 with B1: an item built by an agent voff created is verified
/// again after that agent was retired. A user rejects, after the project
/// completed, the assumption the item relied on. The root reopens with an
/// assumption correction milestone that runs the item's milestone gate
/// again, and the recheck gets a working agent by the item's
/// capabilities, not the retired one.
#[tokio::test]
async fn a_recheck_of_a_retired_agents_item_gets_a_new_agent() {
    let mut plan = auto_plan(&[("schema", "db", &["database"])]);
    plan["gate_checks"] = serde_json::json!([["test", "-f", "db/schema.sql"]]);
    let options = Options {
        allowed_commands: vec![vec!["test".into(), "*".into()]],
        ..Options::default()
    };
    let f = fixture(options, move |c| {
        let database = c.agent.starts_with("Database developer");
        match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", plan.clone())),
            (Kind::Work, "Lead") => unanswered(c).map(|id| {
                send(serde_json::json!({
                    "kind": "decision",
                    "body": "Use integer ids.",
                    "reply_to": id,
                    "assumption": true,
                    "reason": "The contract does not say."
                }))
            }),
            (Kind::Work, _)
                if database && !objective(c.task).starts_with("Re-verify") && c.nth == 0 =>
            {
                Some(send(serde_json::json!({
                    "kind": "question",
                    "body": "Are ids integers?",
                    "blocking": true
                })))
            }
            (Kind::Work, _) if database => Some(
                match (
                    own_artifacts(c, "task_checkpoint").is_empty()
                        && !objective(c.task).starts_with("Re-verify"),
                    own_artifacts(c, "test_report").last(),
                ) {
                    (true, _) => patch("db/schema.sql", "items(id, name)"),
                    (false, None) => test_call(c),
                    (false, Some(report)) => complete(c, &[report.id]),
                },
            ),
            _ => None,
        }
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let events = f.events().await;
    let first = spawned(&events);
    assert_eq!(first.len(), 1, "{dump}");
    assert_eq!(retired(&events), [first[0].0], "{dump}");
    let decision = events
        .iter()
        .find_map(|e| match &e.kind {
            CanonicalEventKind::MessageSent { message } if message.assumption => Some(message.id),
            _ => None,
        })
        .expect("no assumption was made");

    f.engine
        .reject_assumption(decision, "ids are strings.")
        .await
        .unwrap();
    f.settle().await;

    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let schema = f.child(root.id, "schema").await;
    let recheck = f
        .repo
        .tasks()
        .await
        .unwrap()
        .into_iter()
        .find(|t| {
            t.objective
                .starts_with(&format!("Re-verify task {}", schema.id))
        })
        .unwrap_or_else(|| panic!("no recheck\n{dump}"));
    assert_eq!(recheck.status, TaskStatus::Completed, "{dump}");
    assert_ne!(recheck.owner, first[0].0, "{dump}");
    // The correction milestone ran the schema milestone's gate again.
    let milestones = f.repo.milestones(root.id).await.unwrap();
    let correction = milestones.iter().max_by_key(|m| m.order).unwrap();
    assert_eq!(Some(correction.id), recheck.milestone);
    assert_eq!(
        correction.gate_checks,
        milestones
            .iter()
            .find(|m| Some(m.id) == schema.milestone)
            .unwrap()
            .gate_checks
    );
    assert!(!correction.gate_checks.is_empty());
    let gates = f
        .events()
        .await
        .iter()
        .filter(|e| matches!(&e.kind, CanonicalEventKind::GateFinished { milestone, passed: true, .. } if *milestone == correction.id))
        .count();
    assert_eq!(gates, 1, "{dump}");
}
