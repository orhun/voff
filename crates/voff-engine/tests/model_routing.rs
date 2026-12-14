//! Phase 4 (A3): model routing. Planner turns use the strong tier,
//! implementation items and reviews the mid tier, and reviews of actions
//! on security-sensitive paths the strong tier. A pinned role keeps its
//! model, and a single configured model serves every call.
mod common;
use common::capture::Capture;
use common::*;
use std::{collections::HashMap, sync::Arc};
use voff_core::*;
use voff_engine::{EngineError, ModelRoute, ModelRouting, ModelTier};
use voff_provider::CanonicalRequest;
use voff_storage::{InMemoryRepository, Repository};

fn route(model: &str) -> ModelRoute {
    ModelRoute {
        provider: "mock".into(),
        model: model.into(),
    }
}

fn tiers(list: &[(ModelTier, &str)]) -> ModelRouting {
    ModelRouting {
        tiers: list
            .iter()
            .map(|(tier, model)| (*tier, route(model)))
            .collect(),
        pins: HashMap::new(),
        purposes: HashMap::new(),
    }
}

/// Api owns `auth`, a security-sensitive path; Ui owns `ui`.
fn plan() -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"auth/value.txt and ui/value.txt both contain value=1.",
        "proposals":[
            {"target_agent":"Api","objective":"api","owned_paths":["auth"],"acceptance_criteria":["api value written"]},
            {"target_agent":"Ui","objective":"ui","owned_paths":["ui"],"acceptance_criteria":["ui value written"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"integrate","acceptance_criteria":["values match"]}
    })
}

struct Routed {
    requests: Vec<CanonicalRequest>,
    repo: Arc<InMemoryRepository>,
    engine: Arc<voff_engine::Engine<InMemoryRepository>>,
    root: TaskId,
    agents: Vec<AgentProfile>,
}

async fn run(routing: ModelRouting) -> Routed {
    let dir = tempfile::tempdir().unwrap();
    let options = Options {
        model_routing: routing,
        ..Options::default()
    };
    let agents = agents(&options);
    let repo = Arc::new(InMemoryRepository::default());
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let team = Arc::new(Team::new(repo.clone(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", plan())),
        _ => None,
    }));
    let capture = Arc::new(Capture::new(team));
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        capture.clone(),
        session,
        &agents,
        dir.path(),
        &options,
    );
    let root = engine
        .create_task(agents[0].id, "Build the app", vec!["The app works".into()])
        .await
        .unwrap();
    engine.mark_ready(root.id).await.unwrap();
    let _ = engine.run_task_and_schedule(root.id, 3).await;
    for _ in 0..50 {
        if !engine.heartbeat_tick(3).await.unwrap() {
            break;
        }
    }
    assert_eq!(
        repo.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), session).await
    );
    let requests = capture.requests.lock().await.clone();
    drop(dir);
    Routed {
        requests,
        repo,
        engine,
        root: root.id,
        agents,
    }
}

impl Routed {
    async fn owner(&self, task: TaskId) -> String {
        let task = self.repo.task(task).await.unwrap().unwrap();
        self.agents
            .iter()
            .find(|a| a.id == task.owner)
            .unwrap()
            .name
            .clone()
    }

    /// The models used, by caller: "review <action>" for reviews,
    /// otherwise the owner's name.
    async fn models(&self) -> HashMap<String, Vec<String>> {
        let mut models = HashMap::<String, Vec<String>>::new();
        for request in &self.requests {
            let key = if request.tools.iter().any(|t| t.name == "workflow.decide") {
                let text = common::capture::text(request);
                let action = text
                    .split("Review this exact action: ")
                    .nth(1)
                    .and_then(|rest| rest.lines().next())
                    .map_or("recovery".to_owned(), |a| a.trim().to_owned());
                let sensitive = text.contains("auth/value-");
                format!(
                    "review {action}{}",
                    if sensitive && action == "file.patch" {
                        " auth"
                    } else {
                        ""
                    }
                )
            } else {
                self.owner(request.task_id).await
            };
            models.entry(key).or_default().push(request.model.clone());
        }
        models
    }
}

fn only(models: &HashMap<String, Vec<String>>, key: &str, expected: &str) {
    let used = models
        .get(key)
        .unwrap_or_else(|| panic!("no {key} calls in {models:?}"));
    assert!(used.iter().all(|m| m == expected), "{key}: {used:?}");
}

#[tokio::test]
async fn calls_use_the_tier_their_purpose_needs() {
    let routed = run(tiers(&[
        (ModelTier::Strong, "strong-model"),
        (ModelTier::Mid, "mid-model"),
        (ModelTier::Small, "small-model"),
    ]))
    .await;
    let models = routed.models().await;
    // The Planner plans and accepts on the strong tier.
    only(&models, "Lead", "strong-model");
    // Implementation items work on the mid tier.
    for worker in ["Api", "Ui", "Integrator"] {
        only(&models, worker, "mid-model");
    }
    // Reviews are mid, except the review of a patch to auth/, a
    // security-sensitive path, which is strong.
    only(&models, "review file.patch", "mid-model");
    only(&models, "review file.patch auth", "strong-model");
    only(&models, "review process.test", "mid-model");
    // The ledger records the model that answered.
    let ledger = routed.engine.token_ledger().await.unwrap();
    assert!(
        ledger
            .iter()
            .filter(|e| e.item == routed.root)
            .all(|e| e.model == "strong-model")
    );
    assert!(ledger.iter().all(|e| e.model != "mock-v1"));
}

#[tokio::test]
async fn a_pinned_role_keeps_its_model() {
    let mut routing = tiers(&[
        (ModelTier::Strong, "strong-model"),
        (ModelTier::Mid, "mid-model"),
    ]);
    // By name: the Ui worker; by role: the Integrator's role is its name.
    routing.pins.insert("Ui".into(), route("ui-model"));
    routing.pins.insert("Lead".into(), route("lead-model"));
    let routed = run(routing).await;
    let models = routed.models().await;
    only(&models, "Ui", "ui-model");
    only(&models, "Api", "mid-model");
    // The Lead's pin covers its planning and the reviews it makes.
    only(&models, "Lead", "lead-model");
    only(&models, "review file.patch auth", "lead-model");
    only(&models, "review file.patch", "lead-model");
}

#[tokio::test]
async fn a_single_configured_model_serves_every_call() {
    let routed = run(tiers(&[(ModelTier::Mid, "only-model")])).await;
    assert!(!routed.requests.is_empty());
    assert!(
        routed.requests.iter().all(|r| r.model == "only-model"),
        "{:?}",
        routed.models().await
    );
}

#[tokio::test]
async fn without_routing_each_agent_uses_its_own_model() {
    let routed = run(ModelRouting::default()).await;
    assert!(routed.requests.iter().all(|r| r.model == "mock-v1"));
}

#[tokio::test]
async fn a_route_to_an_unknown_provider_is_refused() {
    let repo = Arc::new(InMemoryRepository::default());
    let team = Arc::new(Team::new(repo.clone(), |_| None));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let mut routing = tiers(&[(ModelTier::Strong, "strong-model")]);
    routing.tiers.insert(
        ModelTier::Small,
        ModelRoute {
            provider: "nowhere".into(),
            model: "m".into(),
        },
    );
    let result =
        voff_engine::Engine::new(repo, team, SessionId::new(), tx).with_model_routing(routing);
    assert!(matches!(
        result,
        Err(EngineError::ProviderRouteNotFound(route)) if route == "nowhere"
    ));
}
