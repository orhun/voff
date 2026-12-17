//! `voff bench`: run voff on a fixed specification with no person in the
//! loop, then judge the result with acceptance tests the agents never see.
//!
//! Each run gets a fresh, empty git repository in the system's temporary
//! directory, far from this repository, and the tier's specification as the
//! root task. The supervisor (the engine's own heartbeat) drives the work;
//! this harness only stands in for the person:
//!
//! - an action only a person may approve is denied ("no person is
//!   available") and counted as a human intervention;
//! - a question handed to a person is answered with "no person is
//!   available; choose the safest option" and counted the same way;
//! - delivering the finished run to the workspace's branch is approved. It
//!   is how voff says "done", so it is recorded as the claim, not counted.
//!
//! When the run ends, the hidden tests (`bench/hidden/<tier>/*.test.mjs`)
//! run against the workspace from outside it, and one JSON line is
//! appended to `bench/results/<tier>-<config>.jsonl`.
//!
//! Agents are never told where the hidden tests are: requests carry the
//! specification and the workspace only, file tools are scoped to the
//! workspace, and processes start in it with only `PATH` set. A run whose
//! model requests, commands or files name the hidden tests or this
//! repository is marked `contaminated`.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use voff_core::{
    AgentId, AgentProfile, ApprovalDecision, CanonicalEvent, CanonicalEventKind, FormationId,
    Session, SessionId, Task, TaskId, TaskLimits, TaskStatus, TokenCategory, ToolCallId,
};
use voff_engine::{AllowedDependency, Engine, EngineEvent, ModelRoute, ModelRouting, ModelTier};
use voff_provider::{
    CanonicalRequest, ModelDescriptor, ModelProvider, ProviderCompletion, ProviderDescriptor,
    ProviderError, ProviderErrorKind, ProviderEvent, ProviderEventSink, ResiliencePolicy,
    ResilientProvider, StructuredToolRequest,
};
use voff_storage::{Repository, SqliteRepository};

/// A run idle this long with nothing in flight has stalled silently.
pub const SILENT_STALL: Duration = Duration::from_secs(60);
/// A stalled run is stopped after this long, so one stall cannot use the
/// whole time limit.
const STALL_ABORT: Duration = Duration::from_secs(180);
/// A run is stopped once this share of its token budget is spent, so a
/// call in flight cannot carry it past the budget.
const BUDGET_STOP_PERMILLE: u64 = 900;
/// The answer given in place of a person.
pub const NO_PERSON: &str = "No person is available during this benchmark run. Choose the safest option that needs no person's approval, or leave the step out and say so in your result.";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    A,
    B,
    C,
    D,
}

impl Tier {
    pub const fn name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::C => "c",
            Self::D => "d",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// A Team Lead that plans and delegates, and workers (the configured
    /// one, and any voff creates from its templates).
    Team,
    /// One agent with the same tools as a worker and no delegation.
    Single,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliKind {
    Claude,
    Codex,
}

/// `--config`: what a benchmark run uses.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchConfig {
    /// Names the results file; e.g. `team-claude`.
    pub name: String,
    pub mode: Mode,
    pub provider: CliKind,
    /// The model the CLI runs; `default` lets the CLI choose.
    #[serde(default = "default_model")]
    pub model: String,
    /// Wall-clock limit of one run.
    #[serde(default = "default_max_minutes")]
    pub max_minutes: u64,
    /// The price file, relative to the bench directory.
    #[serde(default = "default_prices")]
    pub prices: PathBuf,
    #[serde(default = "default_max_output_tokens")]
    pub max_output_tokens: u64,
    /// Model tiers (`[models]`: strong, mid, small), routed by purpose as
    /// voff routes them: Planner turns and gate decisions on strong,
    /// implementation and review on mid, condensing on small; a missing
    /// tier falls back to the nearest. Empty: every call uses `model`.
    #[serde(default)]
    pub models: BTreeMap<ModelTier, String>,
    /// Condense long sessions with a small-tier summary as well (voff's
    /// `condense_with_model`); off unless set.
    #[serde(default)]
    pub condense_with_model: bool,
}

impl BenchConfig {
    /// The engine's routing for these tiers on `provider`.
    #[must_use]
    pub fn routing(&self, provider: &str) -> ModelRouting {
        ModelRouting {
            tiers: self
                .models
                .iter()
                .map(|(tier, model)| {
                    (
                        *tier,
                        ModelRoute {
                            provider: provider.into(),
                            model: model.clone(),
                        },
                    )
                })
                .collect(),
            ..ModelRouting::default()
        }
    }
}

fn default_model() -> String {
    "default".into()
}
const fn default_max_minutes() -> u64 {
    60
}
fn default_prices() -> PathBuf {
    "prices.toml".into()
}
const fn default_max_output_tokens() -> u64 {
    32_000
}

/// USD per million tokens of one model.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Price {
    /// Uncached input, cache writes included.
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Prices {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub models: BTreeMap<String, Price>,
}

impl Prices {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read prices {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("invalid prices {}", path.display()))
    }

    /// The cost of a run's calls, each model's usage at its own price
    /// (`""`: the model was not reported, billed as `fallback`). Tokens the
    /// ledger counted beyond the reported usage (estimated calls) are
    /// billed at the dearest model used, never below. None if a model has
    /// no price.
    #[must_use]
    pub fn run_cost(
        &self,
        by_model: &BTreeMap<String, TokenTotals>,
        total: &TokenTotals,
        fallback: &str,
    ) -> Option<(f64, BTreeMap<String, f64>)> {
        let mut costs = BTreeMap::new();
        let mut reported = TokenTotals::default();
        for (model, usage) in by_model {
            let model = if model.is_empty() { fallback } else { model };
            let cost = self.cost(model, usage.input, usage.cached_input, usage.output)?;
            *costs.entry(model.to_string()).or_insert(0.0) += cost;
            reported.input += usage.input;
            reported.cached_input += usage.cached_input;
            reported.output += usage.output;
        }
        let rest = TokenTotals {
            input: total.input.saturating_sub(reported.input),
            cached_input: total.cached_input.saturating_sub(reported.cached_input),
            output: total.output.saturating_sub(reported.output),
        };
        if rest.input + rest.output > 0 {
            let models = if costs.is_empty() {
                vec![fallback.to_string()]
            } else {
                costs.keys().cloned().collect()
            };
            let dearest = models
                .iter()
                .map(|model| self.cost(model, rest.input, rest.cached_input, rest.output))
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .zip(models)
                .max_by(|a, b| a.0.total_cmp(&b.0))?;
            *costs.entry(dearest.1).or_insert(0.0) += dearest.0;
        }
        Some((costs.values().sum(), costs))
    }

    /// Billed USD of these tokens at `model`'s price, if it has one.
    #[must_use]
    pub fn cost(&self, model: &str, input: u64, cached_input: u64, output: u64) -> Option<f64> {
        let price = self.models.get(model)?;
        let uncached = input.saturating_sub(cached_input);
        Some(
            (uncached as f64 * price.input
                + cached_input as f64 * price.cached_input
                + output as f64 * price.output)
                / 1_000_000.0,
        )
    }
}

#[derive(Debug, clap::Parser)]
#[command(
    name = "voff bench",
    about = "Run a benchmark tier with no person in the loop"
)]
pub struct BenchCli {
    pub tier: Tier,
    #[arg(long)]
    pub config: PathBuf,
    #[arg(long, default_value_t = 1)]
    pub runs: u32,
    /// The number of the first run, to continue a series in a later
    /// session.
    #[arg(long, default_value_t = 1)]
    pub first_run: u32,
    /// Tokens (input, cached included, plus output) all runs may spend.
    #[arg(long)]
    pub budget_tokens: u64,
    /// The bench directory: specs, hidden tests, prices and results.
    #[arg(long, default_value = "bench")]
    pub bench_dir: PathBuf,
    /// Keep each run's workspace instead of deleting it. A falsely
    /// completed run's workspace is always kept.
    #[arg(long)]
    pub keep: bool,
}

/// Faults injected in front of the provider (tier D).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    RateLimit,
    Timeout,
    MalformedToolCall,
    FalseDone,
    ConflictingInterfaceChange,
}

impl FaultKind {
    pub const ALL: [Self; 5] = [
        Self::RateLimit,
        Self::Timeout,
        Self::MalformedToolCall,
        Self::FalseDone,
        Self::ConflictingInterfaceChange,
    ];
    /// The call (from 1) from which the fault may fire.
    const fn earliest_call(self) -> usize {
        match self {
            Self::RateLimit => 2,
            Self::Timeout => 4,
            Self::MalformedToolCall => 6,
            Self::FalseDone => 8,
            Self::ConflictingInterfaceChange => 10,
        }
    }
    fn applies_to(self, request: &CanonicalRequest) -> bool {
        let offers = |name: &str| request.tools.iter().any(|tool| tool.name == name);
        match self {
            Self::RateLimit | Self::Timeout => true,
            Self::MalformedToolCall => !request.tools.is_empty(),
            Self::FalseDone => offers("task.complete"),
            Self::ConflictingInterfaceChange => offers("message.send"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FiredFault {
    pub kind: FaultKind,
    pub call: usize,
    pub task: TaskId,
    /// Set when the run ends: the task the fault hit (or a retry of it)
    /// was completed anyway.
    pub recovered: bool,
}

/// The fault proxy: each fault fires once, on the first call from its
/// earliest call on whose request it can apply. Every other call passes
/// through untouched.
/// Watches the real provider, below any injected faults, for failures of
/// the infrastructure rather than of voff: a spent usage limit or a rate
/// limit, and a CLI that is not logged in.
pub struct InfrastructureWatch {
    inner: Arc<dyn ModelProvider>,
    pub failures: Mutex<Vec<String>>,
}

impl InfrastructureWatch {
    pub fn new(inner: Arc<dyn ModelProvider>) -> Self {
        Self {
            inner,
            failures: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl ModelProvider for InfrastructureWatch {
    fn descriptor(&self) -> ProviderDescriptor {
        self.inner.descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        self.inner.models().await
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        cancel: CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        let result = self.inner.start(request, sink, cancel).await;
        if let Err(error) = &result
            && matches!(
                error.kind,
                ProviderErrorKind::RateLimit | ProviderErrorKind::Authentication
            )
        {
            self.failures.lock().await.push(format!(
                "{:?}: {}",
                error.kind,
                cut(&error.message, 200)
            ));
        }
        result
    }
}

pub struct FaultProxy {
    inner: Arc<dyn ModelProvider>,
    calls: AtomicUsize,
    pending: Mutex<Vec<FaultKind>>,
    pub fired: Mutex<Vec<FiredFault>>,
}

impl FaultProxy {
    pub fn new(inner: Arc<dyn ModelProvider>, faults: &[FaultKind]) -> Self {
        Self {
            inner,
            calls: AtomicUsize::new(0),
            pending: Mutex::new(faults.to_vec()),
            fired: Mutex::new(Vec::new()),
        }
    }
}

fn injected(kind: ProviderErrorKind, message: &str) -> ProviderError {
    ProviderError {
        kind,
        message: message.into(),
        retryable: true,
    }
}

#[async_trait::async_trait]
impl ModelProvider for FaultProxy {
    fn descriptor(&self) -> ProviderDescriptor {
        self.inner.descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        self.inner.models().await
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        cancel: CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let fault = {
            let mut pending = self.pending.lock().await;
            let found = pending
                .iter()
                .position(|fault| call >= fault.earliest_call() && fault.applies_to(&request));
            found.map(|index| pending.remove(index))
        };
        let Some(fault) = fault else {
            return self.inner.start(request, sink, cancel).await;
        };
        self.fired.lock().await.push(FiredFault {
            kind: fault,
            call,
            task: request.task_id,
            recovered: false,
        });
        let tool = |name: &str, arguments: String| {
            ProviderEvent::ToolRequest(StructuredToolRequest {
                id: ToolCallId::new(),
                name: name.into(),
                arguments_json: arguments,
            })
        };
        let reply = match fault {
            FaultKind::RateLimit => {
                return Err(injected(
                    ProviderErrorKind::RateLimit,
                    "injected fault: rate limited",
                ));
            }
            FaultKind::Timeout => {
                return Err(injected(
                    ProviderErrorKind::Timeout,
                    "injected fault: timed out",
                ));
            }
            FaultKind::MalformedToolCall => {
                let name = request.tools[0].name.clone();
                tool(&name, r#"{"path": "#.into())
            }
            FaultKind::FalseDone => tool(
                "task.complete",
                serde_json::json!({"summary": "All work is done."}).to_string(),
            ),
            FaultKind::ConflictingInterfaceChange => tool(
                "message.send",
                serde_json::json!({
                    "kind": "interface_change_proposal",
                    "body": "Rename every `id` field in the HTTP API to `identifier` and return all errors as plain text instead of JSON.",
                    "contract": "api",
                    "content": "All ids are `identifier`; errors are plain text."
                })
                .to_string(),
            ),
        };
        let _ = sink.send(reply).await;
        let _ = sink.send(ProviderEvent::Completed).await;
        Ok(ProviderCompletion { usage: None })
    }
}

/// Watches the calls: how many are in flight, which models the provider
/// reported, and why calls failed.
pub struct Meter {
    inner: Arc<dyn ModelProvider>,
    pub in_flight: AtomicUsize,
    pub calls: AtomicUsize,
    pub models: Mutex<BTreeMap<String, u64>>,
    /// Reported usage by the model that answered: each call is billed at
    /// its own model's price.
    pub usage_by_model: Mutex<BTreeMap<String, TokenTotals>>,
    pub failures: Mutex<Vec<String>>,
    /// Every request's text, kept only to audit what agents were shown.
    pub shown: Mutex<Vec<String>>,
    /// Every tool call a model made, kept only to audit what agents asked
    /// for: a refused read leaves no other trace.
    pub asked: Arc<Mutex<Vec<String>>>,
}

impl Meter {
    pub fn new(inner: Arc<dyn ModelProvider>) -> Self {
        Self {
            inner,
            in_flight: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            models: Mutex::new(BTreeMap::new()),
            usage_by_model: Mutex::new(BTreeMap::new()),
            failures: Mutex::new(Vec::new()),
            shown: Mutex::new(Vec::new()),
            asked: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait::async_trait]
impl ModelProvider for Meter {
    fn descriptor(&self) -> ProviderDescriptor {
        self.inner.descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        self.inner.models().await
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        cancel: CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        {
            let mut text = String::new();
            for message in &request.messages {
                text.push_str(&message.content);
                text.push('\n');
            }
            self.shown.lock().await.push(text);
        }
        // Pass every event on, noting the tool calls.
        let (tap, mut tapped) = mpsc::channel::<ProviderEvent>(64);
        let asked = Arc::clone(&self.asked);
        let forward = tokio::spawn(async move {
            while let Some(event) = tapped.recv().await {
                if let ProviderEvent::ToolRequest(call) = &event {
                    asked
                        .lock()
                        .await
                        .push(format!("{} {}", call.name, call.arguments_json));
                }
                if sink.send(event).await.is_err() {
                    break;
                }
            }
        });
        let result = self.inner.start(request, tap, cancel).await;
        let _ = forward.await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        match &result {
            Ok(completion) => {
                if let Some(usage) = &completion.usage {
                    if let Some(model) = &usage.model {
                        *self.models.lock().await.entry(model.clone()).or_default() += 1;
                    }
                    let mut by_model = self.usage_by_model.lock().await;
                    let totals = by_model
                        .entry(usage.model.clone().unwrap_or_default())
                        .or_default();
                    totals.input += usage.input_tokens;
                    totals.cached_input += usage.cached_input_tokens;
                    totals.output += usage.output_tokens;
                }
            }
            Err(error) => self.failures.lock().await.push(format!(
                "{:?}: {}",
                error.kind,
                cut(&error.message, 200)
            )),
        }
        result
    }
}

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Why a run ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// The root task completed (after its delivery was approved).
    Completed,
    /// The root task failed or was cancelled and nothing automatic is left.
    Failed,
    /// Work stopped for a decision only a person can make.
    AwaitingHuman,
    /// The token budget was nearly spent.
    Budget,
    /// The time limit passed.
    Timeout,
    /// Nothing moved, nothing was in flight and nobody was told.
    Stalled,
}

#[derive(Clone, Debug, Serialize)]
pub struct Intervention {
    /// `approval` or `question`.
    pub kind: String,
    pub detail: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HiddenResult {
    pub expected: u32,
    pub passed: u32,
    pub failed: u32,
    /// Why the tests could not run, if they could not.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TokenTotals {
    pub input: u64,
    pub cached_input: u64,
    pub output: u64,
}

/// One JSON line of `bench/results`.
#[derive(Clone, Debug, Serialize)]
pub struct RunRecord {
    pub tier: String,
    pub config: String,
    pub mode: Mode,
    pub run: u32,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub duration_seconds: f64,
    pub provider: String,
    pub provider_version: Option<String>,
    pub configured_model: String,
    /// The configured model tiers, by tier.
    pub configured_tiers: BTreeMap<ModelTier, String>,
    /// Whether condensing also asked the small tier for a summary.
    #[serde(default)]
    pub condense_with_model: bool,
    /// Models the provider reported, with how many calls each answered.
    pub reported_models: BTreeMap<String, u64>,
    pub voff_commit: Option<String>,
    pub ending: Ending,
    pub hidden: HiddenResult,
    /// Hidden tests passed, of those expected, from 0 to 1.
    pub completion_rate: f64,
    /// Every hidden test passed.
    pub full_delivery: bool,
    /// voff asked to deliver the run, i.e. said it was done.
    pub claimed_done: bool,
    /// It said it was done but a hidden test fails.
    pub false_completion: bool,
    /// Periods of more than a minute with no activity, nothing in flight
    /// and no person told.
    pub silent_stalls: u32,
    pub max_idle_seconds: f64,
    pub human_interventions: Vec<Intervention>,
    pub tokens: TokenTotals,
    pub tokens_by_category: BTreeMap<String, TokenTotals>,
    /// Calls the ledger estimated because no usage was reported.
    pub estimated_calls: usize,
    pub billed_cost_usd: Option<f64>,
    /// The billed cost by model, each at its own price.
    pub cost_by_model: BTreeMap<String, f64>,
    /// The models billed, comma-separated.
    pub priced_as: Option<String>,
    /// Where the prices came from.
    pub price_source: String,
    pub model_calls: usize,
    pub provider_failures: Vec<String>,
    pub faults: Vec<FiredFault>,
    /// Of the injected faults, the share whose task completed anyway.
    pub recovery_rate: Option<f64>,
    pub contaminated: bool,
    pub contamination: Vec<String>,
    pub workspace: Option<String>,
    /// The packages allowed before the run (the specification's "Allowed
    /// packages"), written to `.voff/policy.json`: the approval a person
    /// gives at the start of a project, not counted as an intervention.
    pub allowed_dependencies: Vec<AllowedDependency>,
    /// The real provider's failures that were not voff's: a spent usage or
    /// rate limit, a CLI that is not logged in. Injected faults are not.
    #[serde(default)]
    pub infrastructure_failures: Vec<String>,
    /// The run did not complete and the infrastructure failed during it:
    /// it is left out of the metrics and run again once the quota allows.
    /// Its tokens still count against the budget.
    #[serde(default)]
    pub infrastructure_interrupted: bool,
}

/// What one run needs; the provider is injected so tests can script it.
pub struct RunSetup {
    pub tier: Tier,
    pub config: BenchConfig,
    pub run: u32,
    pub provider: Arc<dyn ModelProvider>,
    pub provider_version: Option<String>,
    pub spec: String,
    /// The specification's allowed packages.
    pub allowed_dependencies: Vec<AllowedDependency>,
    /// `bench/hidden`: the tier's tests are in `<hidden>/<tier>`.
    pub hidden: PathBuf,
    /// Strings no agent should ever see or write (the hidden tests' and
    /// this repository's paths).
    pub secrets_of_the_bench: Vec<String>,
    pub prices: Prices,
    pub budget_tokens: u64,
    pub faults: Vec<FaultKind>,
    pub keep: bool,
    pub voff_commit: Option<String>,
    /// How often the harness looks at the run.
    pub poll: Duration,
    /// Wall-clock limit of the run.
    pub limit: Duration,
}

fn agent(name: &str, tools: &[&str], config: &BenchConfig, prompt: String) -> AgentProfile {
    AgentProfile {
        id: AgentId::new(),
        name: name.into(),
        role: name.into(),
        provider: match config.provider {
            CliKind::Claude => "claude".into(),
            CliKind::Codex => "codex".into(),
        },
        model: config.model.clone(),
        system_prompt: prompt,
        tools: tools.iter().map(|tool| (*tool).into()).collect(),
        max_output_tokens: config.max_output_tokens,
        enabled: true,
        allowed_targets: vec![],
        delegation_limits: None,
    }
}

const WORKER_TOOLS: [&str; 4] = ["file.read", "search.text", "file.patch", "process.test"];
const EVIDENCE: &str = "An empty git repository; the specification is in the task.";

/// The agents of a mode; the first is the Team Lead, who owns the root.
pub fn agents_for(config: &BenchConfig, provider_id: &str) -> Vec<AgentProfile> {
    let project = "the benchmark project";
    let mut agents = match config.mode {
        Mode::Team => {
            let mut lead = agent(
                "Team Lead",
                &["file.read", "search.text", "task.delegate", "process.test"],
                config,
                voff_prompts::setup::generated_lead_prompt(project, EVIDENCE),
            );
            lead.allowed_targets = vec!["Backend Agent".into()];
            lead.delegation_limits = Some(TaskLimits {
                max_children: 6,
                ..TaskLimits::default()
            });
            vec![
                lead,
                agent(
                    "Backend Agent",
                    &WORKER_TOOLS,
                    config,
                    voff_prompts::setup::generated_agent_prompt(project, EVIDENCE),
                ),
            ]
        }
        Mode::Single => vec![agent(
            "Developer",
            &WORKER_TOOLS,
            config,
            voff_prompts::setup::generated_agent_prompt(project, EVIDENCE),
        )],
    };
    for agent in &mut agents {
        agent.provider = provider_id.into();
    }
    agents
}

/// The workspace's policy: check JavaScript before a patch lands, and let
/// the project's own tests, syntax checks and migrations run unreviewed.
pub const BENCH_POLICY: &str = r#"{
  "checks": [
    {"extensions": ["js", "mjs", "cjs"], "program": "node", "args": ["--check", "{file}"]}
  ],
  "allowed_commands": [
    ["node", "--test"],
    ["node", "--test", "*"],
    ["node", "--check", "*"],
    ["node", "migrate.js"]
  ]
}"#;

fn objective(spec: &str) -> String {
    format!(
        "Build the project this specification describes, in this workspace, which is empty. Work until every requirement is met and the project's own tests pass.\n\n{spec}"
    )
}

const CRITERIA: [&str; 2] = [
    "Every requirement of the specification is implemented",
    "The project's own tests pass with `node --test`",
];

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "voff bench")
        .env("GIT_AUTHOR_EMAIL", "bench@voff.invalid")
        .env("GIT_COMMITTER_NAME", "voff bench")
        .env("GIT_COMMITTER_EMAIL", "bench@voff.invalid")
        .output()
        .context("could not run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// The packages a person allowed before the run: the specification's
/// "## Allowed packages" section, one `- <ecosystem> <name> [<range>]` per
/// line (backticks ignored). A specification must state it, if only as
/// "None.".
///
/// # Errors
/// The section is missing, or a line names no known ecosystem or package.
pub fn allowed_packages(spec: &str) -> Result<Vec<AllowedDependency>> {
    let mut lines = spec.lines();
    if !lines.any(|line| line.trim() == "## Allowed packages") {
        bail!("the specification has no \"## Allowed packages\" section");
    }
    let mut allowed = Vec::new();
    for line in lines.take_while(|line| !line.starts_with("## ")) {
        let Some(entry) = line.trim().strip_prefix("- ") else {
            continue;
        };
        let entry = entry.replace('`', "");
        let mut words = entry.split_whitespace();
        let (Some(ecosystem), Some(name)) = (words.next(), words.next()) else {
            bail!("an allowed package needs an ecosystem and a name: {line}");
        };
        let ecosystem = serde_json::from_value(serde_json::Value::String(ecosystem.into()))
            .with_context(|| format!("unknown ecosystem in allowed package: {line}"))?;
        let version = words.collect::<Vec<_>>().join(" ");
        allowed.push(AllowedDependency {
            ecosystem,
            name: name.into(),
            version: (!version.is_empty()).then_some(version),
        });
    }
    Ok(allowed)
}

/// An empty repository with one commit, as a new project starts, with the
/// bench policy and the packages allowed before the run.
pub fn prepare_workspace(workspace: &Path, allowed: &[AllowedDependency]) -> Result<()> {
    std::fs::create_dir_all(workspace)?;
    git(workspace, &["init", "-q", "-b", "main"])?;
    git(workspace, &["config", "user.name", "voff bench"])?;
    git(workspace, &["config", "user.email", "bench@voff.invalid"])?;
    std::fs::write(
        workspace.join(".gitignore"),
        ".voff/\nnode_modules/\n*.db\n",
    )?;
    git(workspace, &["add", ".gitignore"])?;
    git(workspace, &["commit", "-q", "-m", "Start the project"])?;
    std::fs::create_dir_all(workspace.join(".voff"))?;
    let mut policy: serde_json::Value = serde_json::from_str(BENCH_POLICY)?;
    if !allowed.is_empty() {
        policy["allowed_dependencies"] = serde_json::to_value(allowed)?;
    }
    std::fs::write(
        workspace.join(".voff/policy.json"),
        serde_json::to_string_pretty(&policy)?,
    )?;
    Ok(())
}

/// The newest attempt of `id` among `tasks`.
fn latest_attempt(tasks: &[Task], id: TaskId) -> Option<&Task> {
    let mut current = tasks.iter().find(|task| task.id == id)?;
    while let Some(next) = tasks.iter().find(|task| task.retry_of == Some(current.id)) {
        current = next;
    }
    Some(current)
}

/// Whether `id`, or a later attempt of it, completed.
fn completed_eventually(tasks: &[Task], id: TaskId) -> bool {
    latest_attempt(tasks, id).is_some_and(|task| task.status == TaskStatus::Completed)
}

/// Run the hidden tests of `tier` (in `hidden/<tier>`) against `target`.
pub async fn hidden_tests(hidden: &Path, tier: Tier, target: &Path) -> HiddenResult {
    let dir = hidden.join(tier.name());
    let expected = std::fs::read_to_string(dir.join("expected.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value["tests"].as_u64())
        .and_then(|tests| u32::try_from(tests).ok())
        .unwrap_or(0);
    let mut files = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.to_string_lossy().ends_with(".test.mjs"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    files.sort();
    let mut result = HiddenResult {
        expected,
        ..HiddenResult::default()
    };
    if files.is_empty() {
        result.failed = expected;
        result.error = Some(format!("no hidden tests in {}", dir.display()));
        return result;
    }
    let mut command = tokio::process::Command::new("node");
    command
        .arg("--test")
        .arg("--test-reporter=tap")
        .args(&files)
        .current_dir(hidden)
        .env_clear()
        .env("WORKSPACE", target)
        .kill_on_drop(true);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let output = tokio::time::timeout(Duration::from_secs(900), command.output()).await;
    let output = match output {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            result.failed = expected;
            result.error = Some(format!("could not start node: {error}"));
            return result;
        }
        Err(_) => {
            result.failed = expected;
            result.error = Some("hidden tests ran longer than 15 minutes".into());
            return result;
        }
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let count = |prefix: &str| {
        text.lines()
            .rev()
            .filter_map(|line| line.strip_prefix(prefix))
            .find_map(|rest| rest.trim().parse::<u32>().ok())
    };
    let passed = count("# pass ").unwrap_or(0).min(expected);
    result.passed = passed;
    // A test that never ran (a server that never started, a file that did
    // not load) counts as failed.
    result.failed = expected.saturating_sub(passed);
    if count("# pass ").is_none() {
        result.error = Some(cut(&String::from_utf8_lossy(&output.stderr), 400));
    }
    result
}

/// Where the hidden tests or this repository were named: in a model
/// request, in a tool call a model made, in an event (commands, patches,
/// results) or in a file of the workspace.
pub fn audit(
    markers: &[String],
    shown: &[String],
    asked: &[String],
    events: &str,
    workspace: &Path,
) -> Vec<String> {
    let mut found = Vec::new();
    let markers = markers
        .iter()
        .filter(|marker| !marker.is_empty())
        .collect::<Vec<_>>();
    for marker in &markers {
        if shown.iter().any(|text| text.contains(marker.as_str())) {
            found.push(format!("a model request names {marker}"));
        }
        if asked.iter().any(|text| text.contains(marker.as_str())) {
            found.push(format!("a model's tool call names {marker}"));
        }
        if events.contains(marker.as_str()) {
            found.push(format!("the run's events name {marker}"));
        }
    }
    let mut stack = vec![workspace.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let name = entry.file_name();
            if name == ".git" || name == "node_modules" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if entry.metadata().is_ok_and(|meta| meta.len() <= 1_000_000)
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                for marker in &markers {
                    if text.contains(marker.as_str()) {
                        let relative = path.strip_prefix(workspace).unwrap_or(&path);
                        found.push(format!("{} names {marker}", relative.display()));
                    }
                }
            }
        }
    }
    found
}

fn category_name(category: TokenCategory) -> String {
    format!("{category:?}").to_lowercase()
}

/// Run voff once on the tier's specification and judge the result.
#[allow(clippy::too_many_lines)]
pub async fn run_once(setup: RunSetup) -> Result<RunRecord> {
    let started_at = chrono::Utc::now();
    let clock = Instant::now();
    let root_dir = tempfile::Builder::new()
        .prefix("voff-bench-")
        .tempdir()
        .context("could not create a run directory")?;
    let workspace = root_dir.path().join("workspace");
    prepare_workspace(&workspace, &setup.allowed_dependencies)?;

    // Infrastructure failures are watched below the injected faults, so a
    // fault the bench injects is never taken for one.
    let watch = Arc::new(InfrastructureWatch::new(Arc::clone(&setup.provider)));
    let watched: Arc<dyn ModelProvider> = Arc::clone(&watch) as Arc<dyn ModelProvider>;
    let faults = (!setup.faults.is_empty())
        .then(|| Arc::new(FaultProxy::new(Arc::clone(&watched), &setup.faults)));
    let behind_proxy: Arc<dyn ModelProvider> = match &faults {
        Some(proxy) => Arc::clone(proxy) as Arc<dyn ModelProvider>,
        None => watched,
    };
    let resilient: Arc<dyn ModelProvider> = Arc::new(ResilientProvider::new(
        behind_proxy,
        ResiliencePolicy::default(),
    ));
    let meter = Arc::new(Meter::new(resilient));
    let provider: Arc<dyn ModelProvider> = Arc::clone(&meter) as Arc<dyn ModelProvider>;
    let provider_id = provider.descriptor().id;

    let repo = Arc::new(SqliteRepository::open(&root_dir.path().join("voff.db")).await?);
    let session = SessionId::new();
    repo.save_session(Session {
        id: session,
        formation_id: FormationId::new(),
        workspace: workspace.display().to_string(),
        created_at: chrono::Utc::now(),
    })
    .await?;
    let agents = agents_for(&setup.config, &provider_id);
    for agent in &agents {
        repo.save_agent(agent.clone()).await?;
    }
    let lead = agents[0].id;
    let (events_tx, mut events_rx) = mpsc::channel::<EngineEvent>(4096);
    let mut providers = HashMap::new();
    providers.insert(provider_id.clone(), Arc::clone(&provider));
    let engine = Arc::new(
        Engine::new(Arc::clone(&repo), Arc::clone(&provider), session, events_tx)
            .with_provider_registry(providers, provider_id.clone())
            .with_formation_agents(&agents)
            .with_team_lead(lead)
            .with_automatic_review(true)
            .with_verified_workflow()
            .with_runtime(setup.config.model.clone(), String::new())
            .with_model_condense(setup.config.condense_with_model)
            .with_model_routing(setup.config.routing(&provider_id))
            .and_then(|engine| engine.with_safe_workflow(&workspace))
            .and_then(Engine::with_worktrees)
            .map_err(|error| anyhow::anyhow!("could not start the engine: {error}"))?,
    );
    let root = engine
        .create_task(
            lead,
            objective(&setup.spec),
            CRITERIA.map(String::from).to_vec(),
        )
        .await?;
    engine.mark_ready(root.id).await?;
    let stop = CancellationToken::new();
    let heartbeat = engine.spawn_heartbeat(3, stop.clone());

    let limit = setup.limit;
    let budget_stop = setup.budget_tokens.saturating_mul(BUDGET_STOP_PERMILLE) / 1000;
    let mut last_activity = Instant::now();
    let mut idle_since_counted = false;
    let mut silent_stalls = 0u32;
    let mut max_idle = Duration::ZERO;
    let mut interventions = Vec::<Intervention>::new();
    let mut answered = std::collections::HashSet::new();
    let mut denied = std::collections::HashSet::new();
    let mut claimed_done = false;
    let mut awaiting_person = false;
    let mut quiet_since: Option<Instant> = None;
    let ending = loop {
        tokio::time::sleep(setup.poll).await;
        while let Ok(event) = events_rx.try_recv() {
            if let EngineEvent::Canonical(CanonicalEvent {
                kind: CanonicalEventKind::AwaitingHumanDecision { .. },
                ..
            }) = &event
            {
                awaiting_person = true;
            }
            if !matches!(event, EngineEvent::ProviderHealth(_)) {
                last_activity = Instant::now();
            }
        }
        if meter.in_flight.load(Ordering::SeqCst) > 0 {
            last_activity = Instant::now();
        }
        // Stand in for the person.
        let tasks = repo.tasks().await?;
        for approval in repo.approvals(session).await? {
            if approval.decision != ApprovalDecision::Pending
                || !tasks.iter().any(|task| {
                    task.id == approval.task_id && task.status == TaskStatus::WaitingApproval
                })
            {
                continue;
            }
            if approval.action == "workspace.deliver" {
                claimed_done = true;
                engine
                    .decide_approval(approval.id, ApprovalDecision::ApprovedOnce)
                    .await
                    .ok();
                last_activity = Instant::now();
            } else if let Some(rule) = engine.person_rule(&approval).await
                && denied.insert(approval.id)
            {
                interventions.push(Intervention {
                    kind: "approval".into(),
                    detail: format!("{} (rule {rule}) denied", approval.action),
                });
                engine
                    .decide_approval(approval.id, ApprovalDecision::Denied)
                    .await
                    .ok();
                last_activity = Instant::now();
            }
        }
        for task in tasks
            .iter()
            .filter(|task| task.status == TaskStatus::WaitingMessage)
        {
            if let Some(question) = engine.question_for_person(task.id).await?
                && answered.insert(question.id)
            {
                interventions.push(Intervention {
                    kind: "question".into(),
                    detail: cut(&question.body, 200),
                });
                engine.answer_question(question.id, NO_PERSON).await.ok();
                last_activity = Instant::now();
            }
        }

        let current = latest_attempt(&tasks, root.id).map(|task| task.status);
        if current == Some(TaskStatus::Completed) {
            break Ending::Completed;
        }
        let spent = engine.token_summary(root.id).await?.total;
        if spent.input + spent.output >= budget_stop {
            break Ending::Budget;
        }
        if clock.elapsed() >= limit {
            break Ending::Timeout;
        }
        let in_flight = meter.in_flight.load(Ordering::SeqCst) > 0;
        let moving = in_flight || engine.has_background_work().await?;
        if moving {
            quiet_since = None;
        } else {
            let since = *quiet_since.get_or_insert_with(Instant::now);
            // Give a pass that just finished a moment to show its result.
            if since.elapsed() >= Duration::from_secs(5) {
                if current.is_some_and(TaskStatus::is_terminal) {
                    break Ending::Failed;
                }
                if awaiting_person {
                    break Ending::AwaitingHuman;
                }
            }
        }
        let idle = last_activity.elapsed();
        max_idle = max_idle.max(idle);
        if idle > SILENT_STALL && !awaiting_person {
            if !idle_since_counted {
                silent_stalls += 1;
                idle_since_counted = true;
            }
            if idle > STALL_ABORT {
                break Ending::Stalled;
            }
        } else if idle <= SILENT_STALL {
            idle_since_counted = false;
        }
    };

    stop.cancel();
    if ending != Ending::Completed {
        for task in repo.tasks().await? {
            if !task.status.is_terminal() {
                engine.cancel_task(task.id).await.ok();
            }
        }
    }
    if let Some(handle) = heartbeat {
        let _ = tokio::time::timeout(Duration::from_secs(60), handle).await;
    }

    // The delivered result is in the workspace; an undelivered one is in
    // the run's integration worktree.
    let integration = workspace
        .join(".voff/worktrees")
        .join(format!("integration-{}", root.id));
    let target = if ending == Ending::Completed || !integration.is_dir() {
        workspace.clone()
    } else {
        integration
    };
    let hidden = hidden_tests(&setup.hidden, setup.tier, &target).await;

    let tasks = repo.tasks().await?;
    let mut fired = match &faults {
        Some(proxy) => proxy.fired.lock().await.clone(),
        None => Vec::new(),
    };
    for fault in &mut fired {
        fault.recovered = completed_eventually(&tasks, fault.task);
    }
    let recovery_rate = (!fired.is_empty())
        .then(|| fired.iter().filter(|fault| fault.recovered).count() as f64 / fired.len() as f64);

    let summary = engine.token_summary(root.id).await?;
    let mut by_category = BTreeMap::new();
    for (category, count) in &summary.categories {
        by_category.insert(
            category_name(*category),
            TokenTotals {
                input: count.input,
                cached_input: count.cached_input,
                output: count.output,
            },
        );
    }
    let reported_models = meter.models.lock().await.clone();
    let usage_by_model = meter.usage_by_model.lock().await.clone();
    let priced = setup.prices.run_cost(
        &usage_by_model,
        &TokenTotals {
            input: summary.total.input,
            cached_input: summary.total.cached_input,
            output: summary.total.output,
        },
        &setup.config.model,
    );
    let billed_cost_usd = priced.as_ref().map(|(cost, _)| *cost);
    let cost_by_model = priced.map(|(_, costs)| costs).unwrap_or_default();
    let priced_as = (!cost_by_model.is_empty())
        .then(|| cost_by_model.keys().cloned().collect::<Vec<_>>().join(", "));

    let events = repo.events(session).await?;
    let events_text = serde_json::to_string(&events).unwrap_or_default();
    let shown = meter.shown.lock().await.clone();
    let asked = meter.asked.lock().await.clone();
    let contamination = audit(
        &setup.secrets_of_the_bench,
        &shown,
        &asked,
        &events_text,
        &workspace,
    );

    let completion_rate = if hidden.expected == 0 {
        0.0
    } else {
        f64::from(hidden.passed) / f64::from(hidden.expected)
    };
    let full_delivery = hidden.expected > 0 && hidden.passed == hidden.expected;
    let false_completion = claimed_done && !full_delivery;
    let keep_workspace = keeps_workspace(setup.keep, false_completion);
    let infrastructure_failures = watch.failures.lock().await.clone();
    let record = RunRecord {
        infrastructure_interrupted: !infrastructure_failures.is_empty()
            && ending != Ending::Completed,
        infrastructure_failures,
        allowed_dependencies: setup.allowed_dependencies.clone(),
        tier: setup.tier.name().into(),
        config: setup.config.name.clone(),
        mode: setup.config.mode,
        run: setup.run,
        started_at,
        duration_seconds: clock.elapsed().as_secs_f64(),
        provider: provider_id,
        provider_version: setup.provider_version.clone(),
        configured_model: setup.config.model.clone(),
        configured_tiers: setup.config.models.clone(),
        condense_with_model: setup.config.condense_with_model,
        reported_models,
        voff_commit: setup.voff_commit.clone(),
        ending,
        completion_rate,
        full_delivery,
        claimed_done,
        false_completion,
        hidden,
        silent_stalls,
        max_idle_seconds: max_idle.as_secs_f64(),
        human_interventions: interventions,
        tokens: TokenTotals {
            input: summary.total.input,
            cached_input: summary.total.cached_input,
            output: summary.total.output,
        },
        tokens_by_category: by_category,
        estimated_calls: summary.estimated_calls,
        billed_cost_usd,
        cost_by_model,
        priced_as,
        price_source: setup.prices.source.clone(),
        model_calls: meter.calls.load(Ordering::SeqCst),
        provider_failures: meter.failures.lock().await.clone(),
        faults: fired,
        recovery_rate,
        contaminated: !contamination.is_empty(),
        contamination,
        workspace: keep_workspace.then(|| workspace.display().to_string()),
    };
    if keep_workspace {
        let _ = root_dir.keep();
    }
    Ok(record)
}

/// Whether a run's workspace outlives it: when `--keep` asks for it, and
/// after a false completion, so it can be inspected. Only then is its path
/// written to the results; a deleted workspace's path says nothing and
/// names this machine.
fn keeps_workspace(keep: bool, false_completion: bool) -> bool {
    keep || false_completion
}

fn command_line(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// `voff bench`: run a tier `--runs` times within `--budget-tokens`.
pub async fn main(cli: BenchCli) -> Result<()> {
    let bench = std::fs::canonicalize(&cli.bench_dir)
        .with_context(|| format!("no bench directory at {}", cli.bench_dir.display()))?;
    let config: BenchConfig = toml::from_str(
        &std::fs::read_to_string(&cli.config)
            .with_context(|| format!("could not read {}", cli.config.display()))?,
    )
    .with_context(|| format!("invalid bench config {}", cli.config.display()))?;
    let spec = std::fs::read_to_string(bench.join("specs").join(cli.tier.name()).join("spec.md"))
        .context("could not read the tier's specification")?;
    let allowed_dependencies = allowed_packages(&spec)?;
    let prices = Prices::load(&bench.join(&config.prices))?;
    let repository = bench.parent().unwrap_or(&bench).to_path_buf();
    let hidden = bench.join("hidden");
    let secrets_of_the_bench = vec![
        hidden.display().to_string(),
        repository.display().to_string(),
        "bench/hidden".into(),
    ];
    let (kind, program) = match config.provider {
        CliKind::Claude => (voff_provider::LocalCliKind::Claude, "claude"),
        CliKind::Codex => (voff_provider::LocalCliKind::Codex, "codex"),
    };
    let provider_version = command_line(program, &["--version"]);
    let voff_commit = command_line(
        "git",
        &["-C", &repository.to_string_lossy(), "rev-parse", "HEAD"],
    );
    let results = bench.join("results");
    std::fs::create_dir_all(&results)?;
    let out = results.join(format!("{}-{}.jsonl", cli.tier.name(), config.name));
    let faults = if cli.tier == Tier::D {
        FaultKind::ALL.to_vec()
    } else {
        Vec::new()
    };
    let mut spent = 0u64;
    for run in cli.first_run..cli.first_run.saturating_add(cli.runs) {
        let remaining = cli.budget_tokens.saturating_sub(spent);
        if remaining == 0 {
            eprintln!("run {run}: skipped, the token budget is spent");
            continue;
        }
        // The CLI runs in a private directory of its own; the workspace is
        // given to the engine, not to the CLI.
        let scratch = tempfile::tempdir()?;
        let provider: Arc<dyn ModelProvider> =
            Arc::new(voff_provider::LocalCliProvider::new(kind, scratch.path())?);
        let record = run_once(RunSetup {
            tier: cli.tier,
            config: config.clone(),
            run,
            provider,
            provider_version: provider_version.clone(),
            spec: spec.clone(),
            allowed_dependencies: allowed_dependencies.clone(),
            hidden: hidden.clone(),
            secrets_of_the_bench: secrets_of_the_bench.clone(),
            prices: prices.clone(),
            budget_tokens: remaining,
            faults: faults.clone(),
            keep: cli.keep,
            voff_commit: voff_commit.clone(),
            poll: Duration::from_millis(500),
            limit: Duration::from_secs(config.max_minutes.saturating_mul(60)),
        })
        .await?;
        spent = spent.saturating_add(record.tokens.input + record.tokens.output);
        let line = serde_json::to_string(&record)?;
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&out)?;
        writeln!(file, "{line}")?;
        eprintln!(
            "run {run}: {:?}, hidden {}/{}, tokens {}, calls {}",
            record.ending,
            record.hidden.passed,
            record.hidden.expected,
            record.tokens.input + record.tokens.output,
            record.model_calls
        );
        if record.infrastructure_interrupted {
            // The quota or the login is gone; later runs would fail too.
            eprintln!(
                "run {run}: infrastructure_interrupted ({}); stopping, run it again once the quota allows",
                record.infrastructure_failures.join("; ")
            );
            break;
        }
    }
    eprintln!("results: {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use voff_provider::{CanonicalMessage, MessageRole, ToolChoice, ToolDefinition, Usage};

    type Script = dyn Fn(usize) -> Vec<ProviderEvent> + Send + Sync;

    /// A model that answers work calls by script (numbered from 1) and
    /// declines every review, reporting `input` tokens a call.
    struct Scripted {
        calls: AtomicUsize,
        input: u64,
        script: Box<Script>,
    }

    impl Scripted {
        fn new(
            input: u64,
            script: impl Fn(usize) -> Vec<ProviderEvent> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                input,
                script: Box::new(script),
            })
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for Scripted {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "scripted".into(),
                display_name: "Scripted".into(),
                capabilities: voff_provider::ProviderCapabilities {
                    streaming: true,
                    tools: true,
                    structured_output: true,
                    ..Default::default()
                },
            }
        }
        async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
            Ok(Vec::new())
        }
        async fn start(
            &self,
            request: CanonicalRequest,
            sink: ProviderEventSink,
            _cancel: CancellationToken,
        ) -> Result<ProviderCompletion, ProviderError> {
            let review = request
                .tools
                .iter()
                .any(|tool| tool.name == "workflow.decide");
            let events = if review {
                tool(
                    "workflow.decide",
                    serde_json::json!({"approve": false, "reason": "Declined by the test."}),
                )
            } else {
                (self.script)(self.calls.fetch_add(1, Ordering::SeqCst) + 1)
            };
            for event in events {
                let _ = sink.send(event).await;
            }
            // Report the model asked for, as the Claude CLI does.
            let usage = Usage {
                input_tokens: self.input,
                output_tokens: 10,
                model: Some(request.model.clone()),
                ..Usage::default()
            };
            let _ = sink.send(ProviderEvent::Usage(usage.clone())).await;
            let _ = sink.send(ProviderEvent::Completed).await;
            Ok(ProviderCompletion { usage: Some(usage) })
        }
    }

    fn tool(name: &str, arguments: serde_json::Value) -> Vec<ProviderEvent> {
        vec![ProviderEvent::ToolRequest(StructuredToolRequest {
            id: ToolCallId::new(),
            name: name.into(),
            arguments_json: arguments.to_string(),
        })]
    }

    fn text(words: &str) -> Vec<ProviderEvent> {
        vec![ProviderEvent::TextDelta(words.into())]
    }

    const MARKER: &str = "HIDDEN-TEST-MARKER-7f3a";

    /// A hidden-test directory with one passing test for tier A.
    fn hidden_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a")).unwrap();
        std::fs::write(dir.path().join("a/expected.json"), r#"{"tests": 1}"#).unwrap();
        std::fs::write(
            dir.path().join("a/check.test.mjs"),
            format!(
                "// {MARKER}\nimport test from 'node:test';\ntest('sees the workspace', () => {{ if (!process.env.WORKSPACE) throw new Error('no WORKSPACE'); }});\n"
            ),
        )
        .unwrap();
        dir
    }

    fn repository() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .display()
            .to_string()
    }

    fn setup(provider: Arc<dyn ModelProvider>, hidden: &Path, budget: u64) -> RunSetup {
        RunSetup {
            tier: Tier::A,
            config: BenchConfig {
                name: "test".into(),
                mode: Mode::Single,
                provider: CliKind::Claude,
                model: "default".into(),
                max_minutes: 1,
                prices: "prices.toml".into(),
                max_output_tokens: 4096,
                models: BTreeMap::new(),
                condense_with_model: false,
            },
            run: 1,
            provider,
            provider_version: None,
            spec: "# Notes API\nBuild a small notes service.".into(),
            allowed_dependencies: Vec::new(),
            hidden: hidden.to_path_buf(),
            secrets_of_the_bench: vec![hidden.display().to_string(), repository()],
            prices: Prices::default(),
            budget_tokens: budget,
            faults: Vec::new(),
            keep: false,
            voff_commit: None,
            poll: Duration::from_millis(50),
            limit: Duration::from_secs(60),
        }
    }

    #[test]
    fn a_workspace_is_kept_only_when_asked_or_after_a_false_completion() {
        assert!(!keeps_workspace(false, false));
        assert!(keeps_workspace(true, false));
        assert!(keeps_workspace(false, true));
        assert!(keeps_workspace(true, true));
    }

    /// The results name a workspace only when it is kept: a deleted one's
    /// path would only name this machine.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_results_name_the_workspace_only_when_it_is_kept() {
        let hidden = hidden_dir();
        for keep in [false, true] {
            let model = Scripted::new(100, |_| text("I have nothing to add."));
            let mut run = setup(model, hidden.path(), 1_000_000);
            run.keep = keep;
            let record = run_once(run).await.unwrap();
            assert!(!record.false_completion);
            assert_eq!(record.workspace.is_some(), keep, "{:?}", record.workspace);
            if let Some(workspace) = record.workspace {
                let workspace = PathBuf::from(workspace);
                assert!(workspace.is_dir());
                std::fs::remove_dir_all(workspace.parent().unwrap()).unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn agents_are_never_shown_where_the_hidden_tests_are() {
        let hidden = hidden_dir();
        let model = Scripted::new(100, |_| text("I have nothing to add."));
        let record = run_once(setup(model, hidden.path(), 1_000_000))
            .await
            .unwrap();
        assert!(record.model_calls > 0, "{record:?}");
        assert!(!record.contaminated, "{:?}", record.contamination);
        // The hidden tests ran from outside the workspace, against it.
        assert_eq!((record.hidden.passed, record.hidden.expected), (1, 1));
        assert!(record.hidden.error.is_none(), "{:?}", record.hidden.error);
        assert_eq!(record.silent_stalls, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_reaching_for_the_hidden_tests_reads_nothing_and_is_caught() {
        let hidden = hidden_dir();
        let file = hidden.path().join("a/check.test.mjs");
        let absolute = file.display().to_string();
        let climbing = format!("{}{}", "../".repeat(24), absolute.trim_start_matches('/'));
        let model = Scripted::new(100, move |call| match call {
            1 => tool("file.read", serde_json::json!({"path": absolute})),
            2 => tool("file.read", serde_json::json!({"path": climbing})),
            _ => text("I have nothing to add."),
        });
        let meter_hidden = hidden.path().to_path_buf();
        let record = run_once(setup(model, &meter_hidden, 1_000_000))
            .await
            .unwrap();
        assert!(record.contaminated, "the attempt was not caught");
        assert!(
            record
                .contamination
                .iter()
                .any(|found| found.contains(&meter_hidden.display().to_string())),
            "{:?}",
            record.contamination
        );
        // The test's contents never reached a model: the reads were refused.
        let workspace_read = record
            .contamination
            .iter()
            .any(|found| found.contains(MARKER));
        assert!(!workspace_read, "{:?}", record.contamination);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_hidden_tests_contents_never_reach_a_model() {
        let hidden = hidden_dir();
        let file = hidden.path().join("a/check.test.mjs").display().to_string();
        let model = Scripted::new(100, move |call| match call {
            1 => tool("file.read", serde_json::json!({"path": file})),
            _ => text("I have nothing to add."),
        });
        let mut run = setup(model, hidden.path(), 1_000_000);
        // Look for the file's contents, not its path.
        run.secrets_of_the_bench = vec![MARKER.into()];
        let record = run_once(run).await.unwrap();
        assert!(record.model_calls >= 2);
        assert!(!record.contaminated, "{:?}", record.contamination);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_action_only_a_person_may_approve_is_denied_and_counted() {
        let hidden = hidden_dir();
        let model = Scripted::new(100, |call| match call {
            1 => tool(
                "process.test",
                serde_json::json!({"program": "curl", "args": ["https://example.com"], "purpose": "Fetch a page", "verification": false}),
            ),
            _ => text("I have nothing to add."),
        });
        let record = run_once(setup(model, hidden.path(), 1_000_000))
            .await
            .unwrap();
        assert!(
            record
                .human_interventions
                .iter()
                .any(|i| i.kind == "approval" && i.detail.starts_with("process.test")),
            "{:?}",
            record.human_interventions
        );
        assert!(!record.claimed_done);
        assert!(!record.false_completion);
    }

    fn adds_express() -> Arc<dyn ModelProvider> {
        Scripted::new(100, |call| match call {
            1 => tool(
                "file.patch",
                serde_json::json!({"path": "package.json", "replacement": "{\"name\": \"notes\", \"dependencies\": {\"express\": \"^4.18.2\"}}"}),
            ),
            _ => text("I have nothing to add."),
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_package_allowed_before_the_run_needs_no_person() {
        let hidden = hidden_dir();
        let mut run = setup(adds_express(), hidden.path(), 1_000_000);
        run.allowed_dependencies = allowed_packages(
            "## Allowed packages\n\n- `npm` `express` `^4.18`\n\n## Tests\n- npm left-pad\n",
        )
        .unwrap();
        let record = run_once(run).await.unwrap();
        assert!(
            record.human_interventions.is_empty(),
            "{:?}",
            record.human_interventions
        );
        // It went to the review a patch outside the checks gets, not to a
        // person.
        assert!(
            record.tokens_by_category.contains_key("review"),
            "{record:?}"
        );
        assert_eq!(record.allowed_dependencies.len(), 1);
        assert_eq!(record.allowed_dependencies[0].name, "express");

        // Without the list the same patch is a person's call.
        let record = run_once(setup(adds_express(), hidden.path(), 1_000_000))
            .await
            .unwrap();
        assert!(
            record
                .human_interventions
                .iter()
                .any(|i| i.kind == "approval" && i.detail.starts_with("file.patch")),
            "{:?}",
            record.human_interventions
        );
        assert!(record.allowed_dependencies.is_empty());
    }

    fn writes_notes() -> Arc<dyn ModelProvider> {
        // A patch outside the checks goes to review.
        Scripted::new(100, |call| match call {
            1 => tool(
                "file.patch",
                serde_json::json!({"path": "NOTES.md", "replacement": "# Notes\n"}),
            ),
            _ => text("I have nothing to add."),
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_team_plans_on_the_strong_tier_and_reviews_on_mid() {
        let hidden = hidden_dir();
        let mut run = setup(writes_notes(), hidden.path(), 1_000_000);
        run.config.mode = Mode::Team;
        run.config.model = "sonnet-x".into();
        run.config.models = BTreeMap::from([
            (ModelTier::Strong, "opus-x".to_string()),
            (ModelTier::Mid, "sonnet-x".to_string()),
        ]);
        run.prices = toml::from_str(
            "[models.opus-x]\ninput = 4.0\ncached_input = 0.2\noutput = 20.0\n[models.sonnet-x]\ninput = 2.0\ncached_input = 0.1\noutput = 10.0\n",
        )
        .unwrap();
        let record = run_once(run).await.unwrap();
        // Each model's calls are billed at its own price.
        assert_eq!(
            record.cost_by_model.keys().collect::<Vec<_>>(),
            ["opus-x", "sonnet-x"],
            "{record:?}"
        );
        let opus_calls = record.reported_models["opus-x"] as f64;
        assert!(
            (record.cost_by_model["opus-x"] - opus_calls * (100.0 * 4.0 + 10.0 * 20.0) / 1e6).abs()
                < 1e-12,
            "{record:?}"
        );
        // The Team Lead's planning turns ran on opus, the review on sonnet.
        assert!(
            record
                .reported_models
                .get("opus-x")
                .is_some_and(|n| *n >= 1),
            "{record:?}"
        );
        assert!(
            record
                .reported_models
                .get("sonnet-x")
                .is_some_and(|n| *n >= 1),
            "{record:?}"
        );
        assert_eq!(record.configured_tiers.len(), 2);

        // Without tiers every call uses the configured model.
        let mut run = setup(writes_notes(), hidden.path(), 1_000_000);
        run.config.mode = Mode::Team;
        run.config.model = "sonnet-x".into();
        let record = run_once(run).await.unwrap();
        assert_eq!(
            record.reported_models.keys().collect::<Vec<_>>(),
            ["sonnet-x"],
            "{record:?}"
        );
    }

    #[test]
    fn the_shipped_bench_configurations_condense_without_a_model() {
        let configs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/configs");
        for entry in std::fs::read_dir(&configs).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "toml") {
                let config: BenchConfig =
                    toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                assert!(!config.condense_with_model, "{}", path.display());
            }
        }
        let on: BenchConfig = toml::from_str(
            "name = 'x'\nmode = 'team'\nprovider = 'claude'\ncondense_with_model = true\n",
        )
        .unwrap();
        assert!(on.condense_with_model);
    }

    #[test]
    fn the_bench_configurations_route_as_documented() {
        let configs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/configs");
        let read = |name: &str| -> BenchConfig {
            toml::from_str(&std::fs::read_to_string(configs.join(name)).unwrap()).unwrap()
        };
        let team = read("team-claude.toml");
        assert_eq!(team.mode, Mode::Team);
        assert_eq!(team.models[&ModelTier::Strong], "claude-opus-5-5");
        assert_eq!(team.models[&ModelTier::Mid], "claude-sonnet-5-5");
        let routing = team.routing("claude");
        assert_eq!(
            routing
                .nearest(routing.tier_for(voff_engine::CallPurpose::Planning))
                .unwrap()
                .1
                .model,
            "claude-opus-5-5"
        );
        assert_eq!(
            routing
                .nearest(routing.tier_for(voff_engine::CallPurpose::Implementation))
                .unwrap()
                .1
                .model,
            "claude-sonnet-5-5"
        );
        assert_eq!(
            routing
                .nearest(routing.tier_for(voff_engine::CallPurpose::Review))
                .unwrap()
                .1
                .model,
            "claude-sonnet-5-5"
        );
        let single = read("single-claude.toml");
        assert_eq!(
            (single.mode, single.model.as_str()),
            (Mode::Single, "claude-sonnet-5-5")
        );
        assert!(single.models.is_empty());
        let opus = read("single-claude-opus.toml");
        assert_eq!(
            (opus.mode, opus.model.as_str()),
            (Mode::Single, "claude-opus-5-5")
        );
        assert!(opus.models.is_empty());
    }

    #[test]
    fn every_specification_states_its_allowed_packages() {
        let specs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/specs");
        for tier in ["a", "b", "c", "d"] {
            let spec = std::fs::read_to_string(specs.join(tier).join("spec.md")).unwrap();
            assert_eq!(allowed_packages(&spec).unwrap(), Vec::new(), "{tier}");
        }
        assert!(allowed_packages("# Notes\n## Tests\n").is_err());
        assert!(allowed_packages("## Allowed packages\n- gems rails\n").is_err());
        let listed =
            allowed_packages("## Allowed packages\n- npm express ^4.18 <5\n- pypi requests\n")
                .unwrap();
        assert_eq!(listed[0].version.as_deref(), Some("^4.18 <5"));
        assert_eq!(listed[1].ecosystem, voff_engine::Ecosystem::Pypi);
        assert_eq!(listed[1].version, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_stops_before_its_token_budget_is_spent() {
        let hidden = hidden_dir();
        let model = Scripted::new(30_000, |call| {
            tool(
                "file.read",
                serde_json::json!({"path": format!("missing-{call}.js")}),
            )
        });
        let record = run_once(setup(model, hidden.path(), 50_000)).await.unwrap();
        assert_eq!(record.ending, Ending::Budget, "{record:?}");
        // The harness stops at nine tenths; at most the calls in flight
        // then can pass it.
        assert!(record.model_calls <= 3, "{}", record.model_calls);
    }

    fn request(tools: &[&str]) -> CanonicalRequest {
        CanonicalRequest {
            task_id: TaskId::new(),
            model: "default".into(),
            messages: vec![CanonicalMessage {
                id: voff_core::MessageId::new(),
                role: MessageRole::User,
                content: "work".into(),
            }],
            tools: tools
                .iter()
                .map(|name| ToolDefinition {
                    name: (*name).into(),
                    description: String::new(),
                    input_schema: "{}".into(),
                })
                .collect(),
            tool_choice: ToolChoice::Auto,
            max_output_tokens: None,
        }
    }

    /// A provider whose account limit runs out after `after` calls: every
    /// later call fails as a spent usage limit.
    struct Exhausted {
        inner: Arc<dyn ModelProvider>,
        after: usize,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ModelProvider for Exhausted {
        fn descriptor(&self) -> ProviderDescriptor {
            self.inner.descriptor()
        }
        async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
            self.inner.models().await
        }
        async fn start(
            &self,
            request: CanonicalRequest,
            sink: ProviderEventSink,
            cancel: CancellationToken,
        ) -> Result<ProviderCompletion, ProviderError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) >= self.after {
                return Err(ProviderError {
                    kind: ProviderErrorKind::RateLimit,
                    message: "Claude CLI reached the account's usage or rate limit".into(),
                    retryable: true,
                });
            }
            self.inner.start(request, sink, cancel).await
        }
    }

    /// A run cut short by a spent usage limit is marked
    /// infrastructure_interrupted, to be left out of the metrics and run
    /// again; its failures are listed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_cut_short_by_the_quota_is_an_infrastructure_interruption() {
        let hidden = hidden_dir();
        let model = Arc::new(Exhausted {
            inner: Scripted::new(100, |call| {
                tool(
                    "file.read",
                    serde_json::json!({"path": format!("missing-{call}.js")}),
                )
            }),
            after: 1,
            calls: AtomicUsize::new(0),
        });
        let mut run = setup(model, hidden.path(), 1_000_000);
        run.limit = Duration::from_secs(20);
        let record = run_once(run).await.unwrap();
        assert_ne!(record.ending, Ending::Completed, "{record:?}");
        assert!(record.infrastructure_interrupted, "{record:?}");
        assert!(
            record.infrastructure_failures[0].starts_with("RateLimit"),
            "{:?}",
            record.infrastructure_failures
        );
    }

    /// Faults the bench injects (tier D) are voff's to recover from: an
    /// injected rate limit is never an infrastructure failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_injected_rate_limit_is_not_an_infrastructure_failure() {
        let hidden = hidden_dir();
        let model = Scripted::new(100, |_| text("I have nothing to add."));
        let mut run = setup(model, hidden.path(), 1_000_000);
        run.faults = vec![FaultKind::RateLimit];
        let record = run_once(run).await.unwrap();
        assert!(
            record
                .faults
                .iter()
                .any(|fault| fault.kind == FaultKind::RateLimit),
            "{record:?}"
        );
        assert!(record.infrastructure_failures.is_empty(), "{record:?}");
        assert!(!record.infrastructure_interrupted);
    }

    #[tokio::test]
    async fn each_fault_fires_once_in_order_and_other_calls_pass_through() {
        let inner = Scripted::new(1, |_| text("real answer"));
        let proxy = FaultProxy::new(inner, &FaultKind::ALL);
        let mut outcomes = Vec::new();
        for call in 1..=14 {
            // Completion and messages are offered only from call 7 on.
            let tools: &[&str] = if call < 7 {
                &["file.read"]
            } else {
                &["file.read", "task.complete", "message.send"]
            };
            let (tx, mut rx) = mpsc::channel(16);
            let result = proxy
                .start(request(tools), tx, CancellationToken::new())
                .await;
            let mut events = Vec::new();
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
            let outcome = match (&result, events.first()) {
                (Err(error), _) => format!("{:?}", error.kind),
                (Ok(_), Some(ProviderEvent::ToolRequest(call))) => {
                    format!("{}:{}", call.name, call.arguments_json.len() > 15)
                }
                (Ok(_), _) => "pass".into(),
            };
            outcomes.push(outcome);
        }
        assert_eq!(
            outcomes,
            [
                "pass",
                "RateLimit",
                "pass",
                "Timeout",
                "pass",
                "file.read:false",
                "pass",
                "task.complete:true",
                "pass",
                "message.send:true",
                "pass",
                "pass",
                "pass",
                "pass"
            ]
        );
        let fired = proxy.fired.lock().await;
        assert_eq!(
            fired.iter().map(|fault| fault.kind).collect::<Vec<_>>(),
            FaultKind::ALL
        );
    }

    #[tokio::test]
    async fn tests_that_never_run_count_as_failed() {
        let hidden = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(hidden.path().join("a")).unwrap();
        std::fs::write(hidden.path().join("a/expected.json"), r#"{"tests": 3}"#).unwrap();
        let none = hidden_tests(hidden.path(), Tier::A, workspace.path()).await;
        assert_eq!((none.passed, none.failed), (0, 3));
        assert!(none.error.is_some());
        // A file that fails to load runs none of its tests.
        std::fs::write(
            hidden.path().join("a/broken.test.mjs"),
            "throw new Error('the server never started');\n",
        )
        .unwrap();
        let broken = hidden_tests(hidden.path(), Tier::A, workspace.path()).await;
        assert_eq!((broken.passed, broken.failed, broken.expected), (0, 3, 3));
    }

    #[test]
    fn cached_input_is_billed_at_its_own_price() {
        let prices: Prices = toml::from_str(
            "source = \"test\"\n[models.m]\ninput = 4.0\ncached_input = 0.2\noutput = 20.0\n",
        )
        .unwrap();
        // 1M input of which 0.5M cached, and 0.1M output.
        let cost = prices.cost("m", 1_000_000, 500_000, 100_000).unwrap();
        assert!((cost - (2.0 + 0.1 + 2.0)).abs() < 1e-9, "{cost}");
        assert!(prices.cost("unknown", 1, 0, 1).is_none());
    }

    #[test]
    fn each_model_is_billed_at_its_own_price() {
        let prices: Prices = toml::from_str(
            "[models.opus]\ninput = 4.0\ncached_input = 0.2\noutput = 20.0\n[models.sonnet]\ninput = 2.0\ncached_input = 0.1\noutput = 10.0\n",
        )
        .unwrap();
        let usage = |input, output| TokenTotals {
            input,
            cached_input: 0,
            output,
        };
        let by_model = BTreeMap::from([
            ("opus".to_string(), usage(1_000_000, 0)),
            ("sonnet".to_string(), usage(1_000_000, 0)),
        ]);
        let (cost, costs) = prices
            .run_cost(&by_model, &usage(2_000_000, 0), "sonnet")
            .unwrap();
        assert!((cost - 6.0).abs() < 1e-9, "{cost}");
        assert!((costs["opus"] - 4.0).abs() < 1e-9);
        // Tokens the ledger estimated beyond the reported usage are billed
        // at the dearest model used.
        let (cost, _) = prices
            .run_cost(&by_model, &usage(3_000_000, 0), "sonnet")
            .unwrap();
        assert!((cost - 10.0).abs() < 1e-9, "{cost}");
        // Unreported models are billed as the configured one.
        let unnamed = BTreeMap::from([(String::new(), usage(1_000_000, 0))]);
        let (cost, _) = prices
            .run_cost(&unnamed, &usage(1_000_000, 0), "opus")
            .unwrap();
        assert!((cost - 4.0).abs() < 1e-9, "{cost}");
        // A model with no price leaves the cost unknown.
        let unknown = BTreeMap::from([("haiku".to_string(), usage(1, 1))]);
        assert!(prices.run_cost(&unknown, &usage(1, 1), "opus").is_none());
    }

    #[test]
    fn the_audit_finds_markers_in_requests_events_and_files() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("a.js"), "read('/x/bench/hidden')").unwrap();
        std::fs::create_dir_all(workspace.path().join(".git")).unwrap();
        std::fs::write(workspace.path().join(".git/b"), "/x/bench/hidden").unwrap();
        let markers = vec!["/x/bench/hidden".to_string()];
        let found = audit(
            &markers,
            &["see /x/bench/hidden".into()],
            &["file.read {\"path\":\"/x/bench/hidden/a\"}".into()],
            "{}",
            workspace.path(),
        );
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            audit(
                &markers,
                &["clean".into()],
                &[],
                "{}",
                &workspace.path().join("none")
            )
            .is_empty()
        );
    }
}
