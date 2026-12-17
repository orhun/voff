//! Shared, state-driven team script for supervisor and recovery tests.
//!
//! Workers run concurrently, so responses are derived from persisted task
//! state instead of a fixed queue. Each test overrides only the behavior it
//! injects (a blocker, a transient review, a rejected plan, ...).
#![allow(dead_code)]
pub mod capture;
pub mod counting;
pub mod plans;
pub mod work;
#[allow(unused_imports)]
pub use plans::*;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use voff_core::*;
use voff_engine::{Engine, EngineEvent};
use voff_provider::*;
use voff_storage::{InMemoryRepository, Repository};

pub type Response = Result<Vec<ProviderEvent>, ProviderError>;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Kind {
    Work,
    /// Review of a pending approval, carrying the exact action name.
    ActionReview(String),
    /// Tool-free recovery review of a Blocked or Failed task.
    RecoveryReview,
}

pub struct Call<'a> {
    pub task: &'a Task,
    pub tasks: &'a [Task],
    pub artifacts: &'a [Artifact],
    pub kind: Kind,
    /// Number of earlier calls for this task with the same kind.
    pub nth: usize,
    /// Owner name for work; "Lead" for reviews.
    pub agent: &'a str,
    /// The request's messages, joined: what the model was shown.
    pub transcript: &'a str,
}

pub type Script = dyn Fn(&Call<'_>) -> Option<Response> + Send + Sync;

pub struct Team {
    pub repo: Arc<dyn Repository>,
    pub script: Box<Script>,
    pub log: Mutex<Vec<(TaskId, String, Kind)>>,
    counts: Mutex<HashMap<(TaskId, Kind), usize>>,
    /// A pause before an agent's work responses, to order concurrent turns.
    delays: std::sync::Mutex<HashMap<String, Duration>>,
    /// Every usage report sent: input, cached input and output tokens.
    pub reported: std::sync::Mutex<TokenCount>,
}

impl Team {
    pub fn new(
        repo: Arc<dyn Repository>,
        script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static,
    ) -> Self {
        Self {
            repo,
            script: Box::new(script),
            log: Mutex::new(vec![]),
            counts: Mutex::new(HashMap::new()),
            delays: std::sync::Mutex::new(HashMap::new()),
            reported: std::sync::Mutex::new(TokenCount::default()),
        }
    }

    /// Pause before each work response of `agent`.
    pub fn delay(&self, agent: &str, pause: Duration) {
        self.delays.lock().unwrap().insert(agent.to_owned(), pause);
    }

    pub async fn calls(&self, agent: &str, kind: &Kind) -> usize {
        self.log
            .lock()
            .await
            .iter()
            .filter(|(_, name, logged)| name == agent && logged == kind)
            .count()
    }

    pub async fn task_calls(&self, task: TaskId, kind: &Kind) -> usize {
        self.log
            .lock()
            .await
            .iter()
            .filter(|(id, _, logged)| *id == task && logged == kind)
            .count()
    }
}

#[async_trait::async_trait]
impl ModelProvider for Team {
    fn descriptor(&self) -> ProviderDescriptor {
        MockProvider::success("").descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        Ok(vec![])
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        _: CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        let tasks = self.repo.tasks().await.unwrap();
        let task = tasks.iter().find(|t| t.id == request.task_id).unwrap();
        let artifacts = self.repo.artifacts().await.unwrap();
        let reviewing = request.tools.iter().any(|t| t.name == "workflow.decide");
        let text = request
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let kind = if !reviewing {
            Kind::Work
        } else if let Some(rest) = text.split("Review this exact action: ").nth(1) {
            Kind::ActionReview(rest.lines().next().unwrap_or_default().trim().to_owned())
        } else {
            Kind::RecoveryReview
        };
        let agent = if reviewing {
            "Lead".to_owned()
        } else {
            self.repo
                .agent(task.owner)
                .await
                .unwrap()
                .map_or_else(String::new, |a| a.name)
        };
        let nth = {
            let mut counts = self.counts.lock().await;
            let entry = counts.entry((task.id, kind.clone())).or_insert(0);
            let nth = *entry;
            *entry += 1;
            nth
        };
        self.log
            .lock()
            .await
            .push((task.id, agent.clone(), kind.clone()));
        let call = Call {
            task,
            tasks: &tasks,
            artifacts: &artifacts,
            kind,
            nth,
            agent: &agent,
            transcript: &text,
        };
        let pause = (call.kind == Kind::Work)
            .then(|| self.delays.lock().unwrap().get(&agent).copied())
            .flatten();
        if let Some(pause) = pause {
            tokio::time::sleep(pause).await;
        }
        let response = (self.script)(&call).unwrap_or_else(|| default_response(&call));
        let mut events = response?;
        // Synthetic usage, as a real provider reports it: a quarter of the
        // characters sent and received, a quarter of the input cached.
        if !events.iter().any(|e| matches!(e, ProviderEvent::Usage(_))) {
            let usage = synthetic_usage(&request, &events);
            {
                let mut reported = self.reported.lock().unwrap();
                reported.add(TokenCount {
                    input: usage.input_tokens,
                    cached_input: usage.cached_input_tokens,
                    output: usage.output_tokens,
                });
            }
            let at = events
                .iter()
                .position(|e| matches!(e, ProviderEvent::Completed))
                .unwrap_or(events.len());
            events.insert(at, ProviderEvent::Usage(usage));
        }
        for event in events {
            sink.send(event).await.unwrap();
        }
        Ok(ProviderCompletion { usage: None })
    }
}

/// What the scripted team reports for one call.
pub fn synthetic_usage(request: &CanonicalRequest, events: &[ProviderEvent]) -> Usage {
    let sent = request
        .messages
        .iter()
        .map(|m| m.content.chars().count())
        .sum::<usize>()
        + request
            .tools
            .iter()
            .map(|t| t.name.len() + t.description.chars().count() + t.input_schema.len())
            .sum::<usize>();
    let received = events
        .iter()
        .map(|e| match e {
            ProviderEvent::TextDelta(text) => text.chars().count(),
            ProviderEvent::ToolRequest(call) => call.name.len() + call.arguments_json.len(),
            _ => 0,
        })
        .sum::<usize>();
    let input = sent.div_ceil(4) as u64;
    Usage {
        input_tokens: input,
        cached_input_tokens: input / 4,
        output_tokens: received.div_ceil(4) as u64 + 1,
        model: Some(request.model.clone()),
    }
}

pub fn call(name: &str, args: serde_json::Value) -> Response {
    Ok(vec![
        ProviderEvent::ToolRequest(StructuredToolRequest {
            id: ToolCallId::new(),
            name: name.into(),
            arguments_json: args.to_string(),
        }),
        ProviderEvent::Completed,
    ])
}

pub fn approve() -> Response {
    call(
        "workflow.decide",
        serde_json::json!({"approve":true,"reason":"Reviewed; continue with the same owner."}),
    )
}

pub fn deny(reason: &str) -> Response {
    call(
        "workflow.decide",
        serde_json::json!({"approve": false, "reason": reason}),
    )
}

/// Missing `reason`: the engine treats this as a temporary review failure.
pub fn invalid_review() -> Response {
    call("workflow.decide", serde_json::json!({"approve":true}))
}

/// A `message.send` call.
pub fn send(args: serde_json::Value) -> Response {
    call("message.send", args)
}

/// IDs of the messages delivered to this call's task, oldest first.
pub fn received_messages(call: &Call<'_>) -> Vec<String> {
    call.transcript
        .match_indices("\nmessage amg_")
        .map(|(at, _)| {
            call.transcript[at + "\nmessage ".len()..]
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned()
        })
        .collect()
}

/// The latest message delivered to this call's task that it has not
/// answered yet.
pub fn unanswered(call: &Call<'_>) -> Option<String> {
    received_messages(call)
        .into_iter()
        .rev()
        .find(|id| !call.transcript.contains(&format!("\"reply_to\":\"{id}\"")))
}

/// An answer to message `id`.
pub fn answer(id: &str, body: &str) -> (&'static str, serde_json::Value) {
    (
        "message.send",
        serde_json::json!({"kind": "answer", "body": body, "reply_to": id}),
    )
}

/// The item owned by `asker` asks its Planner a blocking question on its
/// first turn. That gives the Planner a turn inside the running milestone,
/// as any message to it does.
pub fn asks_planner(call: &Call<'_>, asker: &str) -> Option<Response> {
    (call.kind == Kind::Work && call.agent == asker && call.nth == 0).then(|| {
        send(serde_json::json!({
            "kind": "question",
            "body": "Does the plan still need my item as it is?",
            "blocking": true
        }))
    })
}

/// The Lead, woken by a question: on its first such turn it sends `then`
/// with its answer; later it only answers, and otherwise does as usual.
pub fn lead_answers_with(
    call: &Call<'_>,
    then: impl FnOnce(&Call<'_>) -> (&'static str, serde_json::Value),
) -> Option<Response> {
    let question = unanswered(call)?;
    let reply = answer(&question, "Carry on with your item as planned.");
    Some(if call.nth == 1 {
        work::calls(&[then(call), reply])
    } else {
        work::calls(&[reply])
    })
}

pub fn blocked(reason: &str) -> Response {
    call("task.blocked", serde_json::json!({ "reason": reason }))
}

pub fn phase_one_plan() -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"api/value.txt and ui/value.txt both contain value=1.",
        "proposals":[
            {"target_agent":"Api","objective":"api","owned_paths":["api"],"acceptance_criteria":["api value written"]},
            {"target_agent":"Ui","objective":"ui","owned_paths":["ui"],"acceptance_criteria":["ui value written"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"integrate","acceptance_criteria":["values match"]}
    })
}

pub fn objective(task: &Task) -> &str {
    task.objective.lines().next().unwrap_or_default()
}

pub fn own_artifacts<'a>(call: &'a Call<'_>, kind: &str) -> Vec<&'a Artifact> {
    call.artifacts
        .iter()
        .filter(|a| a.producer == call.task.id && a.kind == kind)
        .collect()
}

pub fn latest_children<'a>(call: &'a Call<'_>) -> Vec<&'a Task> {
    call.tasks
        .iter()
        .filter(|t| t.parent == Some(call.task.id))
        .collect()
}

pub fn patch(path: &str, replacement: &str) -> Response {
    call(
        "file.patch",
        serde_json::json!({"path": path, "replacement": replacement}),
    )
}

pub fn test_call(call: &Call<'_>) -> Response {
    // Unique argv per task keeps verification reuse task-local.
    crate::common::call(
        "process.test",
        serde_json::json!({"program":"true","args":[call.task.id.to_string()],"purpose":"Verify the assigned work","verification":true}),
    )
}

pub fn complete(call: &Call<'_>, ids: &[ArtifactId]) -> Response {
    let evidence = (0..call.task.acceptance_criteria.len())
        .map(|criterion| {
            serde_json::json!({
                "criterion": criterion,
                "artifact_ids": ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "explanation": "Recorded evidence covers this criterion"
            })
        })
        .collect::<Vec<_>>();
    crate::common::call(
        "task.complete",
        serde_json::json!({
            "summary": format!("{} done", objective(call.task)),
            "evidence": evidence,
        }),
    )
}

/// Workers patch their owned file, verify, then complete.
pub fn worker(call: &Call<'_>) -> Response {
    let dir = call
        .task
        .work
        .as_ref()
        .and_then(|work| work.owned_paths.first())
        .map_or_else(
            || objective(call.task).to_owned(),
            |p| p.display().to_string(),
        );
    let checkpoints = own_artifacts(call, "task_checkpoint");
    let reports = own_artifacts(call, "test_report");
    match (checkpoints.is_empty(), reports.last()) {
        (true, _) => patch(&format!("{dir}/value-{}.txt", call.task.id), "value=1"),
        (false, None) => test_call(call),
        // A later patch by another task voided the check (the working
        // tree is shared unless worktrees are on): check again.
        (false, Some(_)) if verification_voided(call) => test_call(call),
        (false, Some(report)) => complete(call, &[report.id]),
    }
}

/// Whether the latest word on this task's verification is that a later
/// patch voided it.
pub fn verification_voided(call: &Call<'_>) -> bool {
    let rejected = call
        .transcript
        .rfind("requires successful verification appropriate to the request after the latest workspace patch");
    let verified = [
        "Verification succeeded",
        "This exact verification already passed",
        "The previously recorded verification is valid",
    ]
    .iter()
    .filter_map(|said| call.transcript.rfind(said))
    .max();
    rejected > verified
}

/// The Lead delegates once; its later turn accepts the root, citing the
/// test reports of the completed delegated work.
pub fn lead(call: &Call<'_>) -> Response {
    if latest_children(call).is_empty() {
        crate::common::call("task.delegate", phase_one_plan())
    } else {
        complete(call, &delegated_reports(call))
    }
}

/// Test reports of the completed tasks below this one.
pub fn delegated_reports(call: &Call<'_>) -> Vec<ArtifactId> {
    let mut below = vec![call.task.id];
    let mut found = Vec::new();
    while let Some(parent) = below.pop() {
        for child in call
            .tasks
            .iter()
            .filter(|t| t.parent == Some(parent) && t.status == TaskStatus::Completed)
        {
            below.push(child.id);
            found.extend(
                call.artifacts
                    .iter()
                    .filter(|a| a.producer == child.id && a.kind == "test_report")
                    .map(|a| a.id),
            );
        }
    }
    found
}

pub fn default_response(call: &Call<'_>) -> Response {
    match (&call.kind, call.agent) {
        (Kind::ActionReview(_) | Kind::RecoveryReview, _) => approve(),
        (Kind::Work, "Lead") => lead(call),
        (Kind::Work, _) => worker(call),
    }
}

pub fn profile(name: &str, tools: &[&str]) -> AgentProfile {
    AgentProfile {
        id: AgentId::new(),
        name: name.into(),
        role: name.into(),
        provider: "mock".into(),
        model: "mock-v1".into(),
        system_prompt: String::new(),
        tools: tools.iter().map(|t| (*t).into()).collect(),
        max_output_tokens: 4096,
        enabled: true,
        allowed_targets: vec![],
        delegation_limits: None,
    }
}

/// The Lead and its three reports.
pub fn agents(options: &Options) -> Vec<AgentProfile> {
    // Workspace tools let tests run work on the root task itself, away
    // from sibling and parent scheduling.
    let mut lead = profile("Lead", &["task.delegate", "file.patch", "process.test"]);
    lead.allowed_targets = vec!["Api".into(), "Ui".into(), "Integrator".into()];
    lead.delegation_limits = Some(TaskLimits {
        max_children: options.max_children.unwrap_or(3),
        max_delegation_depth: options
            .max_delegation_depth
            .unwrap_or(TaskLimits::default().max_delegation_depth),
        ..TaskLimits::default()
    });
    vec![
        lead,
        profile("Api", &["file.read", "file.patch", "process.test"]),
        profile("Ui", &["file.read", "file.patch", "process.test"]),
        profile("Integrator", &["file.patch", "process.test"]),
    ]
}

pub struct Options {
    /// The Lead's delegation depth limit; None keeps the default.
    pub max_delegation_depth: Option<u16>,
    pub review_retry_delay: Duration,
    /// None keeps the engine defaults.
    pub heartbeat_period: Option<Duration>,
    pub max_repairs: Option<u32>,
    pub max_turns: Option<u32>,
    /// Tokens one item may spend; None keeps the default.
    pub max_tokens: Option<u64>,
    /// Agents that may work at once; None keeps the default.
    pub max_agents: Option<usize>,
    /// Model tiers and pinned roles; empty routes nothing.
    pub model_routing: voff_engine::ModelRouting,
    /// The Lead's child limit (per milestone); None keeps 3.
    pub max_children: Option<u16>,
    /// Run every delegated item in its own git worktree.
    pub worktrees: bool,
    /// Context limits in tokens from the configuration, by model.
    pub context_limits: HashMap<String, u64>,
    /// The project's allow-list, written to `.voff/policy.json` before the
    /// engine starts; empty writes no policy file.
    pub allowed_commands: Vec<Vec<String>>,
    /// Messages per task and exchanges without progress; None keeps the
    /// defaults.
    pub message_limits: Option<(u32, u32)>,
    /// How long a blocking question waits; None keeps the default.
    pub message_timeout: Option<Duration>,
    /// `questions` in `.voff/policy.json`: timeout in seconds and
    /// hand-ons; None writes none.
    pub question_policy: Option<(u64, u32)>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_delegation_depth: None,
            review_retry_delay: Duration::ZERO,
            heartbeat_period: None,
            max_repairs: None,
            max_turns: None,
            max_tokens: None,
            max_agents: None,
            model_routing: voff_engine::ModelRouting::default(),
            max_children: None,
            worktrees: false,
            context_limits: HashMap::new(),
            allowed_commands: Vec::new(),
            message_limits: None,
            message_timeout: None,
            question_policy: None,
        }
    }
}

/// An engine over `repo` configured as the TUI configures it.
pub fn engine<R: Repository + 'static>(
    repo: Arc<R>,
    team: Arc<dyn ModelProvider>,
    session: SessionId,
    agents: &[AgentProfile],
    workspace: &std::path::Path,
    options: &Options,
) -> Arc<Engine<R>> {
    if !options.allowed_commands.is_empty() || options.question_policy.is_some() {
        let mut policy = serde_json::json!({ "allowed_commands": options.allowed_commands });
        if let Some((timeout_seconds, handoffs)) = options.question_policy {
            policy["questions"] =
                serde_json::json!({"timeout_seconds": timeout_seconds, "handoffs": handoffs});
        }
        std::fs::create_dir_all(workspace.join(".voff")).unwrap();
        std::fs::write(workspace.join(".voff/policy.json"), policy.to_string()).unwrap();
    }
    let (tx, mut rx) = mpsc::channel::<EngineEvent>(1024);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let mut engine = Engine::new(repo, team, session, tx)
        .with_team_lead(agents[0].id)
        .with_formation_agents(agents)
        .with_automatic_review(true)
        .with_verified_workflow()
        .with_review_retry_delay(options.review_retry_delay);
    if let Some(period) = options.heartbeat_period {
        engine = engine.with_heartbeat_period(period);
    }
    if let Some(repairs) = options.max_repairs {
        engine = engine.with_max_repairs(repairs);
    }
    if let Some(turns) = options.max_turns {
        engine = engine.with_max_turns(turns);
    }
    if let Some(agents) = options.max_agents {
        engine = engine.with_max_agents(agents);
    }
    if let Some(tokens) = options.max_tokens {
        engine = engine.with_max_tokens(tokens);
    }
    if let Some((per_task, exchanges)) = options.message_limits {
        engine = engine.with_message_limits(per_task, exchanges);
    }
    if let Some(timeout) = options.message_timeout {
        engine = engine.with_message_timeout(timeout);
    }
    let engine = engine
        .with_context_limits(options.context_limits.clone())
        .with_model_routing(options.model_routing.clone())
        .unwrap()
        .with_safe_workflow(workspace)
        .unwrap();
    Arc::new(if options.worktrees {
        engine.with_worktrees().unwrap()
    } else {
        engine
    })
}

pub struct Fixture {
    pub engine: Arc<Engine<InMemoryRepository>>,
    pub repo: Arc<InMemoryRepository>,
    pub team: Arc<Team>,
    pub session: SessionId,
    pub lead: AgentId,
    pub agents: Vec<AgentProfile>,
    pub dir: tempfile::TempDir,
}

pub async fn fixture(
    options: Options,
    script: impl Fn(&Call<'_>) -> Option<Response> + Send + Sync + 'static,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo = Arc::new(InMemoryRepository::default());
    let agents = agents(&options);
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let team = Arc::new(Team::new(repo.clone(), script));
    let session = SessionId::new();
    let engine = engine(
        repo.clone(),
        team.clone(),
        session,
        &agents,
        dir.path(),
        &options,
    );
    Fixture {
        engine,
        repo,
        team,
        session,
        lead: agents[0].id,
        agents,
        dir,
    }
}

impl Fixture {
    pub async fn start(&self, objective: &str) -> Task {
        let root = self
            .engine
            .create_task(self.lead, objective, vec!["The app works".into()])
            .await
            .unwrap();
        self.engine.mark_ready(root.id).await.unwrap();
        root
    }

    /// Drive work the way the TUI does after a submission, with a bound so a
    /// livelock fails the test instead of hanging it.
    pub async fn drive(&self, root: TaskId) {
        let engine = Arc::clone(&self.engine);
        tokio::time::timeout(Duration::from_secs(30), async move {
            let _ = engine.run_task_and_schedule(root, 3).await;
        })
        .await
        .expect("scheduler livelocked");
    }

    /// Supervisor passes until nothing is left to do, bounded.
    pub async fn settle(&self) {
        for _ in 0..50 {
            if !self.engine.heartbeat_tick(3).await.unwrap() {
                return;
            }
        }
        panic!("supervisor never settled\n{}", self.dump().await);
    }

    pub async fn status(&self, id: TaskId) -> TaskStatus {
        self.repo.task(id).await.unwrap().unwrap().status
    }

    pub async fn children(&self, id: TaskId) -> Vec<Task> {
        let mut children = self
            .repo
            .tasks()
            .await
            .unwrap()
            .into_iter()
            .filter(|t| t.parent == Some(id))
            .collect::<Vec<_>>();
        children.sort_by_key(|t| t.created_at);
        children
    }

    pub async fn child(&self, root: TaskId, name: &str) -> Task {
        self.children(root)
            .await
            .into_iter()
            .find(|t| objective(t) == name)
            .unwrap_or_else(|| panic!("no child {name}"))
    }

    pub async fn events(&self) -> Vec<CanonicalEvent> {
        self.repo.events(self.session).await.unwrap()
    }

    pub async fn dump(&self) -> String {
        dump(self.repo.as_ref(), self.session).await
    }
}

pub async fn dump(repo: &dyn Repository, session: SessionId) -> String {
    let tasks = repo.tasks().await.unwrap();
    let events = repo.events(session).await.unwrap();
    let mut out = String::new();
    for task in &tasks {
        out.push_str(&format!(
            "{} {:?} {:?} parent={:?}\n",
            task.id,
            objective(task),
            task.status,
            task.parent
        ));
    }
    for event in events.iter().filter(|e| {
        matches!(
            e.kind,
            CanonicalEventKind::TaskTransition { .. }
                | CanonicalEventKind::ProviderFailed(_)
                | CanonicalEventKind::ProviderWarning(_)
                | CanonicalEventKind::WorkRecoveryRequested { .. }
                | CanonicalEventKind::WorkRetrying { .. }
                | CanonicalEventKind::LeadReviewFinished { .. }
                | CanonicalEventKind::ApplicationIssue(_)
                | CanonicalEventKind::RevisionRequested { .. }
                | CanonicalEventKind::RevisionStopped(_)
        )
    }) {
        let name = event
            .task_id
            .and_then(|id| tasks.iter().find(|t| t.id == id))
            .map_or("?", objective);
        out.push_str(&format!("  {name}: {:?}\n", event.kind));
    }
    out
}

pub fn count(
    events: &[CanonicalEvent],
    task: TaskId,
    f: impl Fn(&CanonicalEventKind) -> bool,
) -> usize {
    events
        .iter()
        .filter(|e| e.task_id == Some(task) && f(&e.kind))
        .count()
}

/// Characters per token for a token estimate where no provider counts
/// them: 3.5, as the static prompt check uses.
pub const CHARS_PER_TOKEN_ESTIMATE: f64 = 3.5;

/// Estimated tokens of `chars` characters.
pub fn estimated_tokens(chars: usize) -> u64 {
    (chars as f64 / CHARS_PER_TOKEN_ESTIMATE).ceil() as u64
}

/// Set `key` of the JSON object in the file at `path` to `value`, keeping
/// its other keys, so that two tests can write one benchmark file.
pub fn write_bench_section(path: &str, key: &str, value: serde_json::Value) {
    let mut report = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    report[key] = value;
    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(&report).unwrap()),
    )
    .unwrap();
}
