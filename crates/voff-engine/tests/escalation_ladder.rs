//! Phase 4 (A4): the escalation ladder. An item that keeps failing is
//! retried with its worker, then moved to a stronger model, then to another
//! agent (a new session with a short handoff), then handed to its Planner to
//! split or withdraw, and only then to a person. Each step happens once, in
//! order, driven by the supervisor's heartbeat alone.
mod common;
use common::capture::{Capture, text};
use common::*;
use std::{collections::HashMap, sync::Arc};
use voff_core::*;
use voff_engine::{ModelRoute, ModelRouting, ModelTier};
use voff_provider::{CanonicalRequest, ProviderEvent};
use voff_storage::{InMemoryRepository, Repository};

fn routing() -> ModelRouting {
    let route = |model: &str| ModelRoute {
        provider: "mock".into(),
        model: model.into(),
    };
    ModelRouting {
        tiers: HashMap::from([
            (ModelTier::Strong, route("strong-model")),
            (ModelTier::Mid, route("mid-model")),
        ]),
        pins: HashMap::new(),
        purposes: HashMap::new(),
    }
}

/// The item "api" never finishes, whoever works it: it reports a blocker
/// every turn.
fn api_always_blocked(c: &Call<'_>) -> Option<Response> {
    (c.kind == Kind::Work && objective(c.task) == "api")
        .then(|| blocked("The api layout is still unclear to me."))
}

/// The item the Planner was asked to re-plan, from the escalation message.
fn escalated_item(c: &Call<'_>) -> Option<String> {
    let at = c.transcript.find("Voff escalated item ")?;
    c.transcript[at + "Voff escalated item ".len()..]
        .split_whitespace()
        .next()
        .map(str::to_owned)
}

struct Ladder {
    repo: Arc<InMemoryRepository>,
    capture: Arc<Capture>,
    session: SessionId,
    root: TaskId,
    agents: Vec<AgentProfile>,
    _dir: tempfile::TempDir,
}

async fn run(
    options: Options,
    script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static,
) -> Ladder {
    let dir = tempfile::tempdir().unwrap();
    let agents = agents(&options);
    let repo = Arc::new(InMemoryRepository::default());
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let capture = Arc::new(Capture::new(Arc::new(Team::new(repo.clone(), script))));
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
    // Only the supervisor's heartbeat drives the work.
    for _ in 0..80 {
        if !engine.heartbeat_tick(3).await.unwrap() {
            break;
        }
    }
    Ladder {
        repo,
        capture,
        session,
        root: root.id,
        agents,
        _dir: dir,
    }
}

impl Ladder {
    async fn api(&self) -> Task {
        self.repo
            .tasks()
            .await
            .unwrap()
            .into_iter()
            .find(|t| t.parent == Some(self.root) && objective(t) == "api")
            .unwrap()
    }

    async fn steps(&self, task: TaskId) -> Vec<(EscalationStep, bool)> {
        self.repo
            .events(self.session)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.task_id == Some(task))
            .filter_map(|e| match e.kind {
                CanonicalEventKind::LadderStep { step, taken, .. } => Some((step, taken)),
                _ => None,
            })
            .collect()
    }

    /// The item's work requests, each with the step it was made in.
    async fn work_requests(&self, task: TaskId) -> Vec<CanonicalRequest> {
        self.capture
            .work_requests()
            .await
            .into_iter()
            .filter(|r| r.task_id == task)
            .collect()
    }

    fn name(&self, id: AgentId) -> &str {
        &self.agents.iter().find(|a| a.id == id).unwrap().name
    }

    async fn dump(&self) -> String {
        dump(self.repo.as_ref(), self.session).await
    }
}

/// Requests whose text shows who answered them: a request of the item
/// after the handoff carries the handoff summary.
fn handed_off(request: &CanonicalRequest) -> bool {
    text(request).contains("Handoff: this item moved from Api to Ui")
}

#[tokio::test]
async fn a_failing_item_climbs_every_step_in_order() {
    let ladder = run(
        Options {
            max_repairs: Some(1),
            model_routing: routing(),
            ..Options::default()
        },
        |c| {
            api_always_blocked(c).or_else(|| match (&c.kind, c.agent) {
                (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", phase_one_plan())),
                // Woken by the escalation, the Planner leaves the plan as
                // it is.
                (Kind::Work, "Lead") if escalated_item(c).is_some() => Some(Ok(vec![
                    ProviderEvent::TextDelta("Noted; I am not changing the plan.".into()),
                    ProviderEvent::Completed,
                ])),
                _ => None,
            })
        },
    )
    .await;
    let api = ladder.api().await;
    let dump = ladder.dump().await;
    assert_eq!(api.status, TaskStatus::Failed, "{dump}");
    assert_eq!(
        ladder.steps(api.id).await,
        [
            (EscalationStep::StrongerModel, true),
            (EscalationStep::OtherAgent, true),
            (EscalationStep::Replan, true),
            (EscalationStep::Person, true),
        ],
        "{dump}"
    );
    let requests = ladder.work_requests(api.id).await;
    let models = requests
        .iter()
        .map(|r| r.model.as_str())
        .collect::<Vec<_>>();
    // Retried on the mid tier, then moved up before another agent is tried.
    let first_strong = models.iter().position(|m| *m == "strong-model").unwrap();
    let first_handoff = requests.iter().position(handed_off).unwrap();
    assert!(first_strong >= 2, "{models:?}");
    assert!(models[..first_strong].iter().all(|m| *m == "mid-model"));
    assert!(first_strong < first_handoff, "{models:?}");
    // The other agent keeps the stronger model and starts a new session:
    // its first request has the handoff, not the earlier transcript.
    assert!(models[first_handoff..].iter().all(|m| *m == "strong-model"));
    let first = text(&requests[first_handoff]);
    assert!(
        !first.contains("The api layout is still unclear"),
        "{first}"
    );
    assert!(first.contains("Accepted patches so far: none."), "{first}");
    assert_eq!(ladder.name(api.owner), "Ui");
    // The Planner was asked to re-plan before a person was.
    let events = ladder.repo.events(ladder.session).await.unwrap();
    let asked = events
        .iter()
        .position(|e| {
            matches!(&e.kind, CanonicalEventKind::MessageSent { message }
                if message.from_task == api.id && message.to_task == ladder.root
                    && message.kind == MessageKind::Blocker)
        })
        .expect("the Planner was asked");
    let escalated = events
        .iter()
        .position(|e| {
            e.task_id == Some(api.id) && matches!(e.kind, CanonicalEventKind::Escalated { .. })
        })
        .unwrap();
    // The Planner had a turn between the request and the person.
    let planner_turn = events[asked..escalated].iter().any(|e| {
        e.task_id == Some(ladder.root) && matches!(e.kind, CanonicalEventKind::ProviderStarted)
    });
    assert!(asked < escalated && planner_turn, "{dump}");
    // Once with its Planner, the item is neither repaired nor run again.
    assert!(
        !events[asked..escalated]
            .iter()
            .any(|e| e.task_id == Some(api.id)
                && matches!(
                    e.kind,
                    CanonicalEventKind::ProviderStarted | CanonicalEventKind::WorkRetrying { .. }
                )),
        "{dump}"
    );
    // A person decides now: nothing runs on the item any more.
    let calls = requests.len();
    assert!(events.iter().any(|e| e.task_id == Some(api.id)
        && matches!(e.kind, CanonicalEventKind::AwaitingHumanDecision { .. })));
    assert_eq!(ladder.work_requests(api.id).await.len(), calls);
}

#[tokio::test]
async fn the_planner_splits_an_escalated_item_and_the_work_finishes() {
    let split = std::sync::atomic::AtomicBool::new(false);
    let ladder = run(
        Options {
            max_repairs: Some(1),
            max_children: Some(6),
            model_routing: routing(),
            ..Options::default()
        },
        move |c| {
            api_always_blocked(c).or_else(|| match (&c.kind, c.agent) {
                (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", phase_one_plan())),
                (Kind::Work, "Lead") => escalated_item(c)
                    .filter(|_| !split.swap(true, std::sync::atomic::Ordering::SeqCst))
                    .map(|item| {
                        call(
                            "plan.amend",
                            serde_json::json!({"operations":[{"op":"split","item":item,"into":[
                                {"target_agent":"Api","objective":"api schema","owned_paths":["api/schema"],"acceptance_criteria":["api schema written"]},
                                {"target_agent":"Api","objective":"api values","owned_paths":["api/values"],"acceptance_criteria":["api values written"]}
                            ]}]}),
                        )
                    }),
                _ => None,
            })
        },
    )
    .await;
    let api = ladder.api().await;
    let dump = ladder.dump().await;
    assert_eq!(api.status, TaskStatus::Cancelled, "{dump}");
    assert_eq!(
        ladder.steps(api.id).await,
        [
            (EscalationStep::StrongerModel, true),
            (EscalationStep::OtherAgent, true),
            (EscalationStep::Replan, true),
        ],
        "{dump}"
    );
    let events = ladder.repo.events(ladder.session).await.unwrap();
    assert!(events.iter().any(|e| e.task_id == Some(api.id)
        && matches!(&e.kind, CanonicalEventKind::ItemWithdrawn { reason, .. } if reason.starts_with("split into"))));
    assert!(!events.iter().any(
        |e| e.task_id == Some(api.id) && matches!(e.kind, CanonicalEventKind::Escalated { .. })
    ));
    assert_eq!(
        ladder.repo.task(ladder.root).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{dump}"
    );
}

#[tokio::test]
async fn steps_that_cannot_apply_are_skipped_in_order() {
    // Without model tiers there is no stronger model: that step is
    // recorded as skipped and the next one is taken at once.
    let ladder = run(
        Options {
            max_repairs: Some(1),
            ..Options::default()
        },
        |c| {
            api_always_blocked(c).or_else(|| match (&c.kind, c.agent) {
                (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", phase_one_plan())),
                (Kind::Work, "Lead") if escalated_item(c).is_some() => Some(Ok(vec![
                    ProviderEvent::TextDelta("No change.".into()),
                    ProviderEvent::Completed,
                ])),
                _ => None,
            })
        },
    )
    .await;
    let api = ladder.api().await;
    let dump = ladder.dump().await;
    assert_eq!(
        ladder.steps(api.id).await,
        [
            (EscalationStep::StrongerModel, false),
            (EscalationStep::OtherAgent, true),
            (EscalationStep::Replan, true),
            (EscalationStep::Person, true),
        ],
        "{dump}"
    );
    assert_eq!(api.status, TaskStatus::Failed, "{dump}");
    // Every call stayed on the agent's own model.
    assert!(
        ladder
            .work_requests(api.id)
            .await
            .iter()
            .all(|r| r.model == "mock-v1")
    );
}

/// Phase 4 (B1 with A4): the other agent is chosen by capability and load.
/// When no agent of the team has what the item needs, one is created from a
/// capability template and the item is handed to it.
#[tokio::test]
async fn the_other_agent_step_creates_an_agent_when_the_team_has_none() {
    let plan = serde_json::json!({
        "shared_contract":"api/value.txt and ui/value.txt both contain value=1.",
        "proposals":[
            {"target_agent":"Api","objective":"api","owned_paths":["api"],"acceptance_criteria":["api value written"],"capabilities":["backend"]},
            {"target_agent":"Ui","objective":"ui","owned_paths":["ui"],"acceptance_criteria":["ui value written"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"integrate","acceptance_criteria":["values match"]}
    });
    let f = fixture(
        Options {
            max_repairs: Some(1),
            ..Options::default()
        },
        move |c| {
            api_always_blocked(c).or_else(|| match (&c.kind, c.agent) {
                (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", plan.clone())),
                (Kind::Work, "Lead") if escalated_item(c).is_some() => Some(Ok(vec![
                    ProviderEvent::TextDelta("No change.".into()),
                    ProviderEvent::Completed,
                ])),
                _ => None,
            })
        },
    )
    .await;
    // Only Api is a backend developer; Ui could take the work by its tools,
    // not by its capability.
    let mut api_agent = f.agents.iter().find(|a| a.name == "Api").unwrap().clone();
    api_agent.role = "Backend developer".into();
    f.repo.save_agent(api_agent.clone()).await.unwrap();
    let root = f.start("Build the app").await;
    f.settle().await;
    let api = f.child(root.id, "api").await;
    let dump = f.dump().await;
    let events = f.events().await;
    let created = events
        .iter()
        .find_map(|e| match &e.kind {
            CanonicalEventKind::AgentSpawned {
                agent_id,
                name,
                capability,
            } if e.task_id == Some(api.id) => Some((*agent_id, name.clone(), capability.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no agent was created\n{dump}"));
    assert_eq!(created.1, "Backend developer 1");
    assert_eq!(created.2, "backend");
    assert!(events.iter().any(|e| e.task_id == Some(api.id)
        && matches!(&e.kind, CanonicalEventKind::LadderStep { step: EscalationStep::OtherAgent, taken: true, detail }
            if detail == "Api → Backend developer 1")), "{dump}");
    assert_eq!(api.owner, created.0, "{dump}");
    // The created agent worked the item in its turn.
    assert!(
        f.team
            .log
            .lock()
            .await
            .iter()
            .any(|(task, agent, kind)| *task == api.id
                && agent == "Backend developer 1"
                && *kind == Kind::Work)
    );
}

/// Phase 4 (B): a root task that keeps failing does not go to a person at
/// once. Its Planner retries on a stronger model, then in a new session that
/// starts from a handoff, and only then a person decides; all driven by the
/// heartbeat.
#[tokio::test]
async fn a_failing_root_retries_stronger_then_fresh_before_a_person() {
    let mut routing = routing();
    // Planning on the mid tier, so a stronger model exists for the root.
    routing
        .purposes
        .insert(voff_engine::CallPurpose::Planning, ModelTier::Mid);
    let ladder = run(
        Options {
            max_repairs: Some(1),
            model_routing: routing,
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") => Some(blocked("The whole plan is still unclear to me.")),
            _ => None,
        },
    )
    .await;
    let root = ladder.root;
    let dump = ladder.dump().await;
    assert_eq!(
        ladder.steps(root).await,
        [
            (EscalationStep::StrongerModel, true),
            (EscalationStep::NewSession, true),
            (EscalationStep::Person, true),
        ],
        "{dump}"
    );
    let requests = ladder.work_requests(root).await;
    let models = requests
        .iter()
        .map(|r| r.model.as_str())
        .collect::<Vec<_>>();
    let first_strong = models.iter().position(|m| *m == "strong-model").unwrap();
    assert!(first_strong >= 1, "{models:?}");
    assert!(models[..first_strong].iter().all(|m| *m == "mid-model"));
    let fresh = requests
        .iter()
        .position(|r| text(r).contains("Voff restarted this task in a new session"))
        .unwrap_or_else(|| panic!("no new session\n{dump}"));
    assert!(fresh > first_strong, "{models:?}");
    // The new session keeps the stronger model and starts without the
    // earlier transcript.
    assert_eq!(requests[fresh].model, "strong-model");
    assert!(!text(&requests[fresh]).contains("The whole plan is still unclear to me."));
    let events = ladder.repo.events(ladder.session).await.unwrap();
    assert_eq!(
        ladder.repo.task(root).await.unwrap().unwrap().status,
        TaskStatus::Failed
    );
    let waits = events
        .iter()
        .position(|e| {
            e.task_id == Some(root)
                && matches!(e.kind, CanonicalEventKind::AwaitingHumanDecision { .. })
        })
        .unwrap_or_else(|| panic!("no human decision awaited\n{dump}"));
    let person = events
        .iter()
        .position(|e| {
            e.task_id == Some(root)
                && matches!(
                    e.kind,
                    CanonicalEventKind::LadderStep {
                        step: EscalationStep::Person,
                        ..
                    }
                )
        })
        .unwrap();
    assert!(person < waits);
    // Every repair of the root, the steps' included, followed a review.
    let mut reviewed = false;
    for event in events.iter().filter(|e| e.task_id == Some(root)) {
        match &event.kind {
            CanonicalEventKind::WorkRecoveryRequested { .. } => reviewed = false,
            CanonicalEventKind::LeadReviewFinished {
                approval_id: None,
                approved: true,
                ..
            } => reviewed = true,
            CanonicalEventKind::WorkRetrying { .. } => {
                assert!(reviewed, "a repair without its review\n{dump}");
                reviewed = false;
            }
            _ => {}
        }
    }
}
