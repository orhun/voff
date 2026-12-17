//! Provider- and UI-independent voff domain.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use thiserror::Error;
use uuid::Uuid;

macro_rules! typed_id {
    ($name:ident, $prefix:literal) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
        pub struct $name(Uuid);
        impl $name {
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }
        }
        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, concat!($prefix, "_{}"), self.0.simple())
            }
        }
        impl std::str::FromStr for $name {
            type Err = String;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let raw = value
                    .strip_prefix(concat!($prefix, "_"))
                    .ok_or_else(|| format!("expected {}_ prefixed identifier", $prefix))?;
                Uuid::parse_str(raw)
                    .map(Self)
                    .map_err(|error| format!("invalid {} identifier: {error}", $prefix))
            }
        }
    };
}
typed_id!(SessionId, "ses");
typed_id!(AgentId, "agt");

impl AgentId {
    /// The owner of a planned item that waits for the supervisor to give it
    /// an agent by capability. No agent has this id.
    pub const UNASSIGNED: Self = Self(Uuid::nil());
}
typed_id!(FormationId, "frm");
typed_id!(TaskId, "tsk");
typed_id!(MessageId, "msg");
typed_id!(ToolCallId, "tool");
typed_id!(ApprovalId, "apr");
typed_id!(ArtifactId, "art");
typed_id!(EventId, "evt");
typed_id!(MilestoneId, "mil");
typed_id!(AgentMessageId, "amg");

mod work;
pub use work::{
    Amendment, CheckCommand, GraphItem, ItemSpec, ItemState, Milestone, MilestoneStatus, PlanError,
    PlanRules, WorkBudget, WorkGraph, paths_overlap, safe_path,
};

/// Default per-response generation limit for agent profiles.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 16_384;
/// Hard safety ceiling for one provider response.
pub const MAX_OUTPUT_TOKENS: u64 = 1_000_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub formation_id: FormationId,
    pub workspace: String,
    pub created_at: DateTime<Utc>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentProfile {
    pub id: AgentId,
    pub name: String,
    pub role: String,
    pub provider: String,
    pub model: String,
    pub system_prompt: String,
    pub tools: Vec<String>,
    /// Maximum tokens the model may generate for one provider response.
    pub max_output_tokens: u64,
    pub enabled: bool,
    pub allowed_targets: Vec<String>,
    pub delegation_limits: Option<TaskLimits>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Artifact {
    pub id: ArtifactId,
    pub producer: TaskId,
    pub kind: String,
    pub location: String,
    pub digest: String,
    pub preview: String,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    Pending,
    ApprovedOnce,
    Denied,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Approval {
    pub id: ApprovalId,
    pub task_id: TaskId,
    pub tool_call_id: ToolCallId,
    pub action: String,
    pub working_directory: String,
    pub reason: String,
    pub decision: ApprovalDecision,
    pub created_at: DateTime<Utc>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskDependency {
    pub task_id: TaskId,
    pub depends_on: TaskId,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskLimits {
    pub max_delegation_depth: u16,
    pub max_children: u16,
    pub max_duration_seconds: u64,
}
impl Default for TaskLimits {
    fn default() -> Self {
        Self {
            max_delegation_depth: 2,
            max_children: 5,
            max_duration_seconds: 1800,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskResult {
    pub summary: String,
    pub evidence: Vec<ArtifactId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TaskStatus {
    Queued,
    Ready,
    Running,
    WaitingApproval,
    /// The task asked a blocking question and waits for its answer. This
    /// is not a failure: no recovery review is spent on it.
    WaitingMessage,
    Blocked,
    Completed,
    Failed,
    Cancelled,
}
impl TaskStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    #[must_use]
    pub const fn can_retry(self) -> bool {
        self.is_terminal() || matches!(self, Self::Blocked)
    }
}
/// Durable contract and progress count for evidence-gated implementation work.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkProgress {
    /// Shared interface contract supplied to every implementation and integrator.
    pub contract: String,
    /// Workspace-relative files or directories this task may modify. Empty for
    /// legacy and unscoped work, which the scheduler runs serially.
    #[serde(default)]
    pub owned_paths: Vec<std::path::PathBuf>,
    /// Integration work must wait for its implementation prerequisites.
    pub integration: bool,
    /// Persisted model-turn count for progress reporting.
    pub turns: u16,
}

/// Earlier name of [`WorkItem`]; every task is a work item.
pub type Task = WorkItem;

/// A unit of planned work: its goal (`objective`), the capabilities and
/// paths it needs (`capabilities`, `work.owned_paths`), the contracts it
/// builds against (`work.contract`, `contract_refs`), the checks that show
/// it is done, its milestone and budget, and its status. Its `depends_on`
/// edges (to items of the same milestone) are stored as task dependencies.
///
/// Fields added with milestones default when absent, so work items saved
/// before them still load: they belong to no milestone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkItem {
    pub id: TaskId,
    /// One-based execution attempt number.
    pub attempt: u16,
    /// The immediately preceding attempt when this task was explicitly re-run.
    pub retry_of: Option<TaskId>,
    /// Verified multi-step workflow.
    pub work: Option<WorkProgress>,
    /// Agent explicitly selected by the user for this root task, if any.
    #[serde(default)]
    pub requested_target: Option<AgentId>,
    pub parent: Option<TaskId>,
    pub owner: AgentId,
    pub objective: String,
    pub acceptance_criteria: Vec<String>,
    pub limits: TaskLimits,
    pub depth: u16,
    pub status: TaskStatus,
    pub result: Option<TaskResult>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// The milestone this item belongs to; None for work planned before
    /// milestones and for root tasks.
    #[serde(default)]
    pub milestone: Option<MilestoneId>,
    /// Tools the owner must have to do this item.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Contracts (names under `contracts/`) this item builds against. A
    /// new version of one voids the item's verification.
    #[serde(default)]
    pub contract_refs: Vec<String>,
    /// Ids of the parent's acceptance criteria this item delivers (see
    /// [`criterion_id`]). An integration item that names none delivers
    /// the ones no other item of its plan names.
    #[serde(default)]
    pub covers: Vec<String>,
    /// Runnable checks that show this item is done.
    #[serde(default)]
    pub checks: Vec<CheckCommand>,
    #[serde(default)]
    pub budget: WorkBudget,
}
impl WorkItem {
    /// The item's goal.
    #[must_use]
    pub fn goal(&self) -> &str {
        &self.objective
    }

    /// Workspace paths this item may change; empty for unscoped work.
    #[must_use]
    pub fn owned_paths(&self) -> &[std::path::PathBuf] {
        self.work
            .as_ref()
            .map_or(&[][..], |work| work.owned_paths.as_slice())
    }

    #[must_use]
    pub fn root(
        owner: AgentId,
        objective: impl Into<String>,
        criteria: Vec<String>,
        limits: TaskLimits,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: TaskId::new(),
            attempt: 1,
            retry_of: None,
            work: None,
            requested_target: None,
            parent: None,
            owner,
            objective: objective.into(),
            acceptance_criteria: criteria,
            limits,
            depth: 0,
            status: TaskStatus::Queued,
            result: None,
            created_at: now,
            updated_at: now,
            milestone: None,
            capabilities: Vec::new(),
            contract_refs: Vec::new(),
            covers: Vec::new(),
            checks: Vec::new(),
            budget: WorkBudget::default(),
        }
    }
    /// Reopen a completed root when the user rejects one of its
    /// assumptions: it runs again to wait for the corrected work, then is
    /// accepted again. The only way back from Completed: [`Task::transition`]
    /// never leaves it.
    ///
    /// # Errors
    /// The task is not a completed root.
    pub fn reopen_for_correction(&mut self) -> Result<(), DomainError> {
        if self.status != TaskStatus::Completed || self.parent.is_some() {
            return Err(DomainError::InvalidTransition {
                from: self.status,
                to: TaskStatus::Running,
            });
        }
        self.status = TaskStatus::Running;
        self.updated_at = Utc::now();
        Ok(())
    }

    pub fn transition(&mut self, to: TaskStatus) -> Result<(), DomainError> {
        let valid = matches!(
            (self.status, to),
            (
                TaskStatus::Queued,
                TaskStatus::Ready | TaskStatus::Failed | TaskStatus::Cancelled
            ) | (
                TaskStatus::Ready,
                // Failed: its turn budget was spent before it could start.
                TaskStatus::Running | TaskStatus::Cancelled | TaskStatus::Failed
            ) | (
                TaskStatus::Running,
                TaskStatus::Ready
                    | TaskStatus::WaitingApproval
                    | TaskStatus::Blocked
                    | TaskStatus::Completed
                    | TaskStatus::Failed
                    | TaskStatus::Cancelled
            ) | (
                TaskStatus::WaitingApproval,
                TaskStatus::Running
                    | TaskStatus::Ready
                    | TaskStatus::Cancelled
                    | TaskStatus::Blocked
                    | TaskStatus::Failed
            ) | (
                TaskStatus::Running,
                // A blocking question was sent.
                TaskStatus::WaitingMessage
            ) | (
                // Answered, cancelled, or its budget was spent.
                TaskStatus::WaitingMessage,
                TaskStatus::Ready | TaskStatus::Cancelled | TaskStatus::Failed
            ) | (
                TaskStatus::Blocked | TaskStatus::Failed,
                TaskStatus::Ready | TaskStatus::Cancelled
            ) | (
                // A spent repair or turn budget ends automatic recovery.
                TaskStatus::Blocked,
                TaskStatus::Failed
            ) | (
                // Failed only because a prerequisite failed: it waits again
                // once that prerequisite can complete.
                TaskStatus::Failed,
                TaskStatus::Queued
            )
        );
        if !valid {
            return Err(DomainError::InvalidTransition {
                from: self.status,
                to,
            });
        }
        self.status = to;
        self.updated_at = Utc::now();
        Ok(())
    }
    pub fn complete(&mut self, result: TaskResult) -> Result<(), DomainError> {
        self.transition(TaskStatus::Completed)?;
        self.result = Some(result);
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CanonicalEventKind {
    TaskCreated,
    TaskRetried {
        previous: TaskId,
        retry: TaskId,
        attempt: u16,
    },
    /// Automatic repair resumes the existing task after review feedback.
    WorkRetrying {
        attempt: u32,
        owner: AgentId,
    },
    TaskTransition {
        from: TaskStatus,
        to: TaskStatus,
    },
    ProviderStarted,
    TextDelta(String),
    /// Live structured-output preview, not an approved action or task result.
    GenerationDelta(String),
    /// A failed request attempt was discarded before any actionable output.
    ProviderRetrying {
        attempt: u16,
    },
    Usage {
        input_tokens: u64,
        /// Cached input tokens are included in `input_tokens`.
        #[serde(default)]
        cached_input_tokens: u64,
        output_tokens: u64,
        /// Effective provider model, when reported by the provider.
        #[serde(default)]
        model: Option<String>,
    },
    ProviderCompleted,
    ProviderFailed(String),
    /// Nonfatal provider diagnostic; does not imply task failure.
    ProviderWarning(String),
    /// An application/account problem requiring user intervention, not model repair.
    ApplicationIssue(String),
    /// Work failure or stall awaiting a coordinator recovery decision.
    WorkRecoveryRequested {
        reason: String,
    },
    /// A validated Lead rejection returned to the same owner for new work.
    RevisionRequested {
        approval_id: ApprovalId,
        feedback: String,
    },
    /// Automatic revision stopped without applying the rejected proposal.
    RevisionStopped(String),
    /// Persisted start of a tool-free coordinator review. None means failure review.
    LeadReviewStarted {
        lead: AgentId,
        approval_id: Option<ApprovalId>,
    },
    /// Auditable coordinator verdict; this alone never authorizes execution.
    LeadReviewFinished {
        lead: AgentId,
        approval_id: Option<ApprovalId>,
        approved: bool,
        reason: String,
    },
    TaskCancelled,
    ToolProposed {
        tool_call_id: ToolCallId,
        name: String,
    },
    ApprovalRequested {
        approval_id: ApprovalId,
        summary: String,
    },
    ApprovalDecided {
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    },
    ArtifactPublished {
        artifact_id: ArtifactId,
        kind: String,
    },
    PatchConflict {
        artifact_id: ArtifactId,
        path: String,
    },
    ProcessFinished {
        program: String,
        #[serde(default)]
        verification: bool,
        exit_code: Option<i32>,
        truncated: bool,
    },
    TaskDelegated {
        parent: TaskId,
        child: TaskId,
        owner: AgentId,
    },
    DependencyAdded {
        task: TaskId,
        depends_on: TaskId,
    },
    /// A plan amendment moved a dependency to the items that replaced it.
    DependencyRemoved {
        task: TaskId,
        depends_on: TaskId,
    },
    /// A plan amendment removed this item from its milestone: it was
    /// cancelled or split, and its parent no longer waits for it. The
    /// planner gives the reason; a split names the items that replace it.
    ItemWithdrawn {
        reason: String,
        #[serde(default)]
        replacements: Vec<TaskId>,
        /// Ids of the root's criteria the item delivered when it was
        /// withdrawn. Empty in events written before criterion ids.
        #[serde(default)]
        criteria: Vec<String>,
    },
    /// A verified item's branch was merged into its run's integration
    /// branch.
    WorktreeMerged {
        branch: String,
        into: String,
    },
    /// A verified item's branch conflicts with the integration branch. It
    /// was not merged; `resolution` is the integration item that will
    /// resolve it.
    MergeConflict {
        branch: String,
        files: Vec<String>,
        resolution: TaskId,
    },
    /// An item's worktree and branch were removed.
    WorktreeRemoved {
        branch: String,
    },
    /// One gate check of a milestone ran on the integrated work. `report`
    /// is its test_report artifact.
    GateFinished {
        milestone: MilestoneId,
        passed: bool,
        command: String,
        report: ArtifactId,
    },
    /// The root task gets a Planner turn: every milestone planned so far
    /// passed. `summary` is what the Planner is told.
    PlannerTurnRequested {
        summary: String,
    },
    /// A plan amendment changed the current milestone.
    PlanAmended {
        milestone: MilestoneId,
        summary: String,
    },
    /// A milestone was added to a root task's plan.
    MilestonePlanned {
        milestone: MilestoneId,
        order: u16,
        title: String,
    },
    MilestoneTransition {
        milestone: MilestoneId,
        from: MilestoneStatus,
        to: MilestoneStatus,
    },
    TaskResultPublished {
        summary: String,
        evidence: Vec<ArtifactId>,
    },
    AgentAvailabilityChanged {
        agent_id: AgentId,
        name: String,
        enabled: bool,
    },
    AgentAdded {
        agent_id: AgentId,
        name: String,
        role: String,
    },
    /// Voff created an agent from a capability template because no agent
    /// of the team had the capability an item needs. The task is the item
    /// it was created for.
    AgentSpawned {
        agent_id: AgentId,
        name: String,
        /// The template's capability.
        capability: String,
    },
    /// An agent Voff created went idle after its milestone finished and was
    /// disabled. Agents of the user's own team are never retired.
    AgentRetired {
        agent_id: AgentId,
        reason: String,
    },
    /// The supervisor gave an item without an owner to an agent whose
    /// capabilities match, when the item became ready.
    ItemAssigned {
        owner: AgentId,
        reason: String,
    },
    /// Automatic work on the task stopped and was handed to the reporting
    /// lead (or the user, for a root task): a budget was spent or retries
    /// stopped making progress. The task is Failed.
    Escalated {
        reason: String,
    },
    /// Nothing automatic can move the task any further: it waits for a
    /// person to retry, re-plan or cancel it (or a prerequisite or child it
    /// depends on). Recorded once each time a task comes to such a stop.
    AwaitingHumanDecision {
        reason: String,
    },
    /// An action only a person may approve is waiting for one: the policy
    /// rule that sent it to a person and its category. The person approves
    /// or denies the approval.
    PersonApprovalRequested {
        approval: ApprovalId,
        rule: String,
        category: ActionCategory,
    },
    /// A typed message from one task's agent to another task. The body is
    /// data from a model: it is shown to the recipient as untrusted and
    /// never changes anyone's tools, paths or permissions.
    MessageSent {
        message: AgentMessage,
    },
    /// An unanswered blocking question was handed one level up: to the
    /// Planner of its current recipient, or to a person (`to_task` None).
    MessageEscalated {
        message: AgentMessageId,
        to_task: Option<TaskId>,
        reason: String,
    },
    /// An item that kept failing moved one step up the escalation ladder
    /// (retry with the same worker, a stronger model, another agent, the
    /// Planner re-planning it, a person). A step that cannot apply is
    /// recorded as skipped. Each step is taken at most once, in order.
    LadderStep {
        step: EscalationStep,
        taken: bool,
        detail: String,
    },
    /// One model call in the token ledger, attributed to the run, milestone,
    /// item, role and purpose it was spent on. Recorded for every provider
    /// call; the task is the item.
    TokensSpent(TokenEntry),
    /// The user rejected a Planner's assumption (a decision with
    /// `assumption`). The work that relied on it verifies again.
    AssumptionRejected {
        decision: AgentMessageId,
        reason: String,
    },
    /// Tool calls of one response that wait behind a pending approval; they
    /// run in order once it is decided, without another model call. An
    /// empty list clears the queue.
    ActionsQueued {
        actions: Vec<QueuedAction>,
    },
    /// A version of a contract file (`contracts/<name>`) was published by
    /// the Planner that owns it (the event's task). `proposal` is the
    /// interface change proposal it accepts, if any.
    ContractVersioned {
        name: String,
        kind: ContractKind,
        version: u32,
        /// SHA-256 of `content`.
        digest: String,
        content: String,
        #[serde(default)]
        proposal: Option<AgentMessageId>,
    },
    /// The event's item can no longer rely on its verification: a contract
    /// it builds against changed, or an assumption it relied on was
    /// rejected. A running item checks again before it completes; a
    /// completed one gets `recheck`, an item that verifies it again.
    VerificationVoided {
        reason: String,
        #[serde(default)]
        contract: Option<String>,
        #[serde(default)]
        recheck: Option<TaskId>,
    },
}

/// Workspace directory of contract files. They belong to the Planner:
/// workers propose changes, they never patch them.
pub const CONTRACTS_DIR: &str = "contracts";
/// Largest contract file, in bytes.
pub const MAX_CONTRACT_BYTES: usize = 32 * 1024;

/// What a contract file describes, and so how it is parse-checked.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContractKind {
    Openapi,
    Sql,
    RustTrait,
    TsTypes,
    Prose,
}

impl ContractKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Openapi => "openapi",
            Self::Sql => "sql",
            Self::RustTrait => "rust-trait",
            Self::TsTypes => "ts-types",
            Self::Prose => "prose",
        }
    }

    /// The kind a contract file's name suggests.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".sql") {
            Self::Sql
        } else if lower.ends_with(".rs") {
            Self::RustTrait
        } else if lower.ends_with(".ts") {
            Self::TsTypes
        } else if [".yaml", ".yml", ".json"]
            .iter()
            .any(|ext| lower.ends_with(ext))
        {
            Self::Openapi
        } else {
            Self::Prose
        }
    }
}
/// Longest message body, in characters.
pub const MAX_MESSAGE_BODY_CHARS: usize = 2_000;

/// The kind of action a question or an assumption is about: one of the
/// kinds only a person approves, or none.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionCategory {
    None,
    Deletion,
    Network,
    Dependency,
    Secrets,
    Deploy,
    OutsideWorkspace,
    Irreversible,
}

impl ActionCategory {
    /// Every category, `None` first.
    pub const ALL: [Self; 8] = [
        Self::None,
        Self::Deletion,
        Self::Network,
        Self::Dependency,
        Self::Secrets,
        Self::Deploy,
        Self::OutsideWorkspace,
        Self::Irreversible,
    ];

    /// Its name in a tool's arguments.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Deletion => "deletion",
            Self::Network => "network",
            Self::Dependency => "dependency",
            Self::Secrets => "secrets",
            Self::Deploy => "deploy",
            Self::OutsideWorkspace => "outside_workspace",
            Self::Irreversible => "irreversible",
        }
    }

    /// What it is about, for a sentence; `None` for the category none.
    #[must_use]
    pub const fn topic(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Deletion => Some("deletion"),
            Self::Network => Some("network access"),
            Self::Dependency => Some("a dependency change"),
            Self::Secrets => Some("secrets"),
            Self::Deploy => Some("a deploy"),
            Self::OutsideWorkspace => Some("writing outside the workspace"),
            Self::Irreversible => Some("an irreversible change"),
        }
    }
}

/// An action a question or an assumption refers to, in the shape of a
/// tool call: the engine routes it through the policy's rule table.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReferencedAction {
    pub tool: String,
    /// The tool's arguments, as JSON.
    #[serde(default)]
    pub arguments: serde_json::Value,
}

/// What a message between agents is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Question,
    Answer,
    Blocker,
    InterfaceChangeProposal,
    Decision,
    StatusReport,
}
impl MessageKind {
    /// The name used in the tool schema and in transcripts.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Answer => "answer",
            Self::Blocker => "blocker",
            Self::InterfaceChangeProposal => "interface_change_proposal",
            Self::Decision => "decision",
            Self::StatusReport => "status_report",
        }
    }

    /// Answers and decisions reply to an earlier message.
    #[must_use]
    pub const fn is_reply(self) -> bool {
        matches!(self, Self::Answer | Self::Decision)
    }
}

/// A typed message between the agents of two tasks of one plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: AgentMessageId,
    pub from_task: TaskId,
    pub from_agent: AgentId,
    pub to_task: TaskId,
    pub kind: MessageKind,
    /// At most [`MAX_MESSAGE_BODY_CHARS`] characters.
    pub body: String,
    #[serde(default)]
    pub reply_to: Option<AgentMessageId>,
    /// A blocking question holds its sender until it is answered.
    #[serde(default)]
    pub blocking: bool,
    /// The contract a question or proposal is about, if any.
    #[serde(default)]
    pub contract: Option<String>,
    /// An interface change proposal's whole new contract file.
    #[serde(default)]
    pub content: Option<String>,
    /// A decision on an interface change proposal: accepted or rejected.
    #[serde(default)]
    pub accepted: Option<bool>,
    /// A Planner's decision on a question it could not answer for certain:
    /// a reversible assumption, listed at root acceptance, that the user
    /// may reject later.
    #[serde(default)]
    pub assumption: bool,
    /// Why the assumption is reasonable.
    #[serde(default)]
    pub reason: Option<String>,
    /// Written by a person, not by an agent.
    #[serde(default)]
    pub by_person: bool,
    /// The kind of action a question or an assumption is about, as Voff
    /// classified it from the sender's category and the referenced
    /// action's policy rule. A blocking question of a category other than
    /// none is a person's to answer.
    #[serde(default)]
    pub category: Option<ActionCategory>,
    /// The action a question or an assumption refers to, if any.
    #[serde(default)]
    pub action: Option<ReferencedAction>,
}

/// One tool call kept for later in its response's order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueuedAction {
    pub id: ToolCallId,
    pub name: String,
    pub arguments_json: String,
}
/// Who wrote one entry of a task's model session transcript.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TranscriptRole {
    System,
    User,
    Assistant,
    /// A tool result returned to the model (untrusted data).
    Tool,
}

/// One message of a task's persistent, multi-turn model session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub task_id: TaskId,
    /// Position in the transcript, from zero.
    pub seq: u32,
    pub role: TranscriptRole,
    pub content: String,
    /// Number of session events already reflected in the transcript when
    /// this entry was written; later events are synced as tool results.
    pub cursor: u64,
    /// Shortened to keep the session within its context window.
    #[serde(default)]
    pub condensed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CanonicalEvent {
    pub id: EventId,
    pub session_id: SessionId,
    pub task_id: Option<TaskId>,
    pub created_at: DateTime<Utc>,
    #[serde(deserialize_with = "legacy_event_kind")]
    pub kind: CanonicalEventKind,
}

/// The stable id of the acceptance criterion at `index` of a task: `c0`
/// is the first. A task's criteria never change, so neither do the ids.
#[must_use]
pub fn criterion_id(index: usize) -> String {
    format!("c{index}")
}

/// The index of criterion id `id`, if it is one.
#[must_use]
pub fn criterion_index(id: &str) -> Option<usize> {
    id.trim().strip_prefix('c')?.parse().ok()
}

/// An event kind, including shapes written by earlier builds: an
/// `ItemWithdrawn` without fields reads as one with no recorded reason.
fn legacy_event_kind<'de, D>(deserializer: D) -> Result<CanonicalEventKind, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let value = match value {
        serde_json::Value::String(name) if name == "ItemWithdrawn" => {
            serde_json::json!({"ItemWithdrawn": {"reason": "no reason was recorded"}})
        }
        value => value,
    };
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum DomainError {
    #[error("invalid task transition from {from:?} to {to:?}")]
    InvalidTransition { from: TaskStatus, to: TaskStatus },
    #[error("invalid milestone transition from {from:?} to {to:?}")]
    InvalidMilestoneTransition {
        from: MilestoneStatus,
        to: MilestoneStatus,
    },
    #[error("task cannot depend on itself")]
    SelfDependency,
    #[error("dependency would create a cycle")]
    Cycle,
    #[error("parent task was not found")]
    ParentNotFound,
    #[error("delegation depth limit exceeded")]
    DepthLimit,
    #[error("child task limit exceeded")]
    ChildLimit,
    #[error("task was not found")]
    TaskNotFound,
}

#[derive(Default)]
pub struct TaskGraph {
    tasks: HashMap<TaskId, Task>,
    dependencies: HashSet<(TaskId, TaskId)>,
}
impl TaskGraph {
    pub fn add_root(&mut self, task: Task) {
        self.tasks.insert(task.id, task);
    }
    pub fn add_child(
        &mut self,
        parent: TaskId,
        owner: AgentId,
        objective: impl Into<String>,
        criteria: Vec<String>,
    ) -> Result<TaskId, DomainError> {
        self.add_child_in(parent, None, owner, objective, criteria)
    }
    /// Add a child to `milestone` of the parent's plan. The child limit
    /// counts the children of that milestone; None is work planned without
    /// milestones.
    pub fn add_child_in(
        &mut self,
        parent: TaskId,
        milestone: Option<MilestoneId>,
        owner: AgentId,
        objective: impl Into<String>,
        criteria: Vec<String>,
    ) -> Result<TaskId, DomainError> {
        let p = self.tasks.get(&parent).ok_or(DomainError::ParentNotFound)?;
        if p.depth >= p.limits.max_delegation_depth {
            return Err(DomainError::DepthLimit);
        }
        if self
            .tasks
            .values()
            .filter(|t| t.parent == Some(parent) && t.milestone == milestone)
            .filter(|t| milestone.is_none() || t.status != TaskStatus::Cancelled)
            .count()
            >= usize::from(p.limits.max_children)
        {
            return Err(DomainError::ChildLimit);
        }
        let now = Utc::now();
        let task = Task {
            id: TaskId::new(),
            attempt: 1,
            retry_of: None,
            work: p.work.as_ref().map(|work| WorkProgress {
                contract: work.contract.clone(),
                owned_paths: work.owned_paths.clone(),
                integration: false,
                turns: 0,
            }),
            requested_target: None,
            parent: Some(parent),
            owner,
            objective: objective.into(),
            acceptance_criteria: criteria,
            limits: p.limits.clone(),
            depth: p.depth + 1,
            status: TaskStatus::Queued,
            result: None,
            created_at: now,
            updated_at: now,
            milestone,
            capabilities: Vec::new(),
            contract_refs: Vec::new(),
            covers: Vec::new(),
            checks: Vec::new(),
            budget: WorkBudget::default(),
        };
        let id = task.id;
        self.tasks.insert(id, task);
        Ok(id)
    }
    pub fn add_dependency(&mut self, task: TaskId, on: TaskId) -> Result<(), DomainError> {
        if task == on {
            return Err(DomainError::SelfDependency);
        }
        if !self.tasks.contains_key(&task) || !self.tasks.contains_key(&on) {
            return Err(DomainError::TaskNotFound);
        }
        if self.reachable(on, task) {
            return Err(DomainError::Cycle);
        }
        self.dependencies.insert((task, on));
        Ok(())
    }
    fn reachable(&self, from: TaskId, target: TaskId) -> bool {
        let mut stack = vec![from];
        let mut seen = HashSet::new();
        while let Some(n) = stack.pop() {
            if n == target {
                return true;
            }
            if seen.insert(n) {
                stack.extend(
                    self.dependencies
                        .iter()
                        .filter(|(t, _)| *t == n)
                        .map(|(_, d)| *d),
                );
            }
        }
        false
    }
    #[must_use]
    pub fn ready(&self) -> Vec<TaskId> {
        self.tasks
            .values()
            .filter(|t| {
                matches!(t.status, TaskStatus::Queued | TaskStatus::Ready)
                    && self
                        .dependencies
                        .iter()
                        .filter(|(id, _)| *id == t.id)
                        .all(|(_, d)| {
                            self.tasks
                                .get(d)
                                .is_some_and(|x| x.status == TaskStatus::Completed)
                        })
            })
            .map(|t| t.id)
            .collect()
    }
    #[must_use]
    pub fn tasks(&self) -> Vec<Task> {
        self.tasks.values().cloned().collect()
    }
}

/// A step of the escalation ladder after automatic repairs with the same
/// worker are spent, in order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationStep {
    /// The same worker again, on the strong model tier.
    StrongerModel,
    /// Another capable agent, in a new session with a short handoff.
    OtherAgent,
    /// A root task's Planner again, in a new session that starts from a
    /// short handoff instead of its earlier transcript.
    NewSession,
    /// The Planner splits the item or withdraws it with a reason.
    Replan,
    /// A person decides.
    Person,
}

impl EscalationStep {
    /// The steps of a work item.
    pub const LADDER: [Self; 4] = [
        Self::StrongerModel,
        Self::OtherAgent,
        Self::Replan,
        Self::Person,
    ];
    /// The steps of a root task: it has no other agent to move to and no
    /// Planner above it.
    pub const ROOT_LADDER: [Self; 3] = [Self::StrongerModel, Self::NewSession, Self::Person];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::StrongerModel => "stronger model",
            Self::OtherAgent => "another agent",
            Self::NewSession => "a new session",
            Self::Replan => "Planner re-plans",
            Self::Person => "a person decides",
        }
    }
}

/// What a model call was spent on.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenCategory {
    /// A Planner's turn: planning, amending, accepting.
    Planning,
    /// A turn spent only on messages to other agents.
    Communication,
    /// A worker's turn on its item.
    Implementation,
    /// A reviewer's verdict on an action or a recovery.
    Review,
    /// A turn after the item was automatically repaired.
    Retry,
    /// Shortening a transcript to fit the context window.
    Condense,
}

impl TokenCategory {
    pub const ALL: [Self; 6] = [
        Self::Planning,
        Self::Communication,
        Self::Implementation,
        Self::Review,
        Self::Retry,
        Self::Condense,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Communication => "communication",
            Self::Implementation => "implementation",
            Self::Review => "review",
            Self::Retry => "retry",
            Self::Condense => "condense",
        }
    }
}

/// Tokens of one or more model calls.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenCount {
    /// Every input token, cached ones included.
    pub input: u64,
    /// Input tokens served from the provider's prompt cache.
    pub cached_input: u64,
    pub output: u64,
}

impl TokenCount {
    /// Input and output tokens together.
    #[must_use]
    pub const fn total(self) -> u64 {
        self.input.saturating_add(self.output)
    }

    pub fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.cached_input = self.cached_input.saturating_add(other.cached_input);
        self.output = self.output.saturating_add(other.output);
    }
}

/// One model call in the token ledger.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenEntry {
    /// The root task of the run.
    pub run: TaskId,
    /// The milestone the call served, if the run has one at the time.
    pub milestone: Option<MilestoneId>,
    /// Its order in the run's plan, from 1.
    pub milestone_order: Option<u16>,
    /// The task the call was made for: the item, or the reviewed task.
    pub item: TaskId,
    /// The role of the agent that answered.
    pub role: String,
    pub category: TokenCategory,
    pub model: String,
    pub tokens: TokenCount,
    /// The provider reported no usage, so the counts are estimated from
    /// the characters sent and received.
    pub estimated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_validate() {
        let mut t = Task::root(AgentId::new(), "x", vec![], TaskLimits::default());
        assert!(t.transition(TaskStatus::Ready).is_ok());
        assert!(t.transition(TaskStatus::Running).is_ok());
        assert!(
            t.complete(TaskResult {
                summary: "ok".into(),
                evidence: vec![]
            })
            .is_ok()
        );
        assert_eq!(
            t.transition(TaskStatus::Ready),
            Err(DomainError::InvalidTransition {
                from: TaskStatus::Completed,
                to: TaskStatus::Ready
            })
        );
        // Completed never leaves through a transition: only a rejected
        // assumption reopens a completed root.
        assert_eq!(
            t.transition(TaskStatus::Running),
            Err(DomainError::InvalidTransition {
                from: TaskStatus::Completed,
                to: TaskStatus::Running
            })
        );
        assert!(t.clone().reopen_for_correction().is_ok());
    }

    #[test]
    fn only_a_completed_root_reopens_for_a_correction() {
        let mut root = Task::root(AgentId::new(), "x", vec![], TaskLimits::default());
        for status in [TaskStatus::Queued, TaskStatus::Ready, TaskStatus::Running] {
            if status != TaskStatus::Queued {
                root.transition(status).unwrap();
            }
            assert!(root.clone().reopen_for_correction().is_err(), "{status:?}");
        }
        root.transition(TaskStatus::Completed).unwrap();
        let mut child = root.clone();
        child.parent = Some(TaskId::new());
        assert!(child.reopen_for_correction().is_err());
        root.reopen_for_correction().unwrap();
        assert_eq!(root.status, TaskStatus::Running);
    }
    /// A task asking a blocking question waits, then continues, is
    /// cancelled, or fails when its budget is spent; it never finishes or
    /// runs while waiting.
    /// `ItemWithdrawn` events of earlier builds still read: the first
    /// Phase 2 shape had no fields, the next no criterion ids.
    #[test]
    fn earlier_item_withdrawn_events_still_read() {
        let event = |kind: &str| {
            format!(
                r#"{{"id":{},"session_id":{},"task_id":null,"created_at":"2026-01-01T00:00:00Z","kind":{kind}}}"#,
                serde_json::to_string(&EventId::new()).unwrap(),
                serde_json::to_string(&SessionId::new()).unwrap()
            )
        };
        let read = |kind: &str| -> CanonicalEventKind {
            serde_json::from_str::<CanonicalEvent>(&event(kind))
                .unwrap_or_else(|error| panic!("{kind}: {error}"))
                .kind
        };
        assert!(matches!(
            read(r#""ItemWithdrawn""#),
            CanonicalEventKind::ItemWithdrawn { reason, replacements, criteria }
                if reason == "no reason was recorded" && replacements.is_empty() && criteria.is_empty()
        ));
        assert!(matches!(
            read(r#"{"ItemWithdrawn":{"reason":"too hard","replacements":[]}}"#),
            CanonicalEventKind::ItemWithdrawn { reason, criteria, .. }
                if reason == "too hard" && criteria.is_empty()
        ));
        // The current shape round-trips.
        let current = CanonicalEvent {
            id: EventId::new(),
            session_id: SessionId::new(),
            task_id: None,
            created_at: Utc::now(),
            kind: CanonicalEventKind::ItemWithdrawn {
                reason: "too hard".into(),
                replacements: Vec::new(),
                criteria: vec![criterion_id(1)],
            },
        };
        let back: CanonicalEvent =
            serde_json::from_str(&serde_json::to_string(&current).unwrap()).unwrap();
        assert!(matches!(
            back.kind,
            CanonicalEventKind::ItemWithdrawn { criteria, .. } if criteria == ["c1"]
        ));
        // Other kinds are untouched.
        assert!(matches!(
            read(r#""TaskCancelled""#),
            CanonicalEventKind::TaskCancelled
        ));
        assert_eq!(criterion_index("c3"), Some(3));
        assert_eq!(criterion_index("3"), None);
    }

    #[test]
    fn waiting_for_a_message_resumes_through_ready() {
        let mut t = Task::root(AgentId::new(), "x", vec![], TaskLimits::default());
        t.transition(TaskStatus::Ready).unwrap();
        t.transition(TaskStatus::Running).unwrap();
        t.transition(TaskStatus::WaitingMessage).unwrap();
        for to in [
            TaskStatus::Running,
            TaskStatus::Completed,
            TaskStatus::Blocked,
        ] {
            assert!(t.clone().transition(to).is_err(), "{to:?}");
        }
        for to in [TaskStatus::Ready, TaskStatus::Cancelled, TaskStatus::Failed] {
            assert!(t.clone().transition(to).is_ok(), "{to:?}");
        }
        assert!(!TaskStatus::WaitingMessage.is_terminal());
        assert!(!TaskStatus::WaitingMessage.can_retry());
    }
    #[test]
    fn cancelled_cannot_complete() {
        let mut t = Task::root(AgentId::new(), "x", vec![], TaskLimits::default());
        t.transition(TaskStatus::Cancelled).unwrap();
        assert!(
            t.complete(TaskResult {
                summary: "no".into(),
                evidence: vec![]
            })
            .is_err()
        );
    }
    #[test]
    fn cycle_and_self_dependency_rejected() {
        let mut g = TaskGraph::default();
        let a = Task::root(AgentId::new(), "a", vec![], TaskLimits::default());
        let aid = a.id;
        g.add_root(a);
        let b = g.add_child(aid, AgentId::new(), "b", vec![]).unwrap();
        assert_eq!(g.add_dependency(aid, aid), Err(DomainError::SelfDependency));
        g.add_dependency(aid, b).unwrap();
        assert_eq!(g.add_dependency(b, aid), Err(DomainError::Cycle));
    }
    #[test]
    fn child_limits_enforced() {
        let mut g = TaskGraph::default();
        let a = Task::root(
            AgentId::new(),
            "a",
            vec![],
            TaskLimits {
                max_delegation_depth: 1,
                max_children: 1,
                max_duration_seconds: 1,
            },
        );
        let aid = a.id;
        g.add_root(a);
        let b = g.add_child(aid, AgentId::new(), "b", vec![]).unwrap();
        assert_eq!(
            g.add_child(aid, AgentId::new(), "c", vec![]),
            Err(DomainError::ChildLimit)
        );
        assert_eq!(
            g.add_child(b, AgentId::new(), "c", vec![]),
            Err(DomainError::DepthLimit)
        );
    }

    #[test]
    fn typed_ids_round_trip_and_reject_wrong_prefix() {
        let id = SessionId::new();
        assert_eq!(id.to_string().parse::<SessionId>().unwrap(), id);
        assert!(id.to_string().parse::<TaskId>().is_err());
    }

    #[test]
    fn generated_dags_never_accept_a_back_edge() {
        for width in 2..=32 {
            let mut graph = TaskGraph::default();
            let root = Task::root(
                AgentId::new(),
                "root",
                vec![],
                TaskLimits {
                    max_delegation_depth: 1,
                    max_children: width,
                    max_duration_seconds: 1,
                },
            );
            let root_id = root.id;
            graph.add_root(root);
            let nodes = (0..width)
                .map(|index| {
                    graph
                        .add_child(root_id, AgentId::new(), format!("node {index}"), vec![])
                        .unwrap()
                })
                .collect::<Vec<_>>();
            for pair in nodes.windows(2) {
                graph.add_dependency(pair[1], pair[0]).unwrap();
                assert_eq!(
                    graph.add_dependency(pair[0], pair[1]),
                    Err(DomainError::Cycle)
                );
            }
        }
    }

    #[test]
    fn spent_budgets_fail_work_and_dependents_can_wait_again() {
        let mut task = Task::root(AgentId::new(), "budget", vec![], TaskLimits::default());
        // A spent turn budget fails a task before it starts a turn.
        task.transition(TaskStatus::Ready).unwrap();
        task.transition(TaskStatus::Failed).unwrap();
        // A spent repair budget fails a Blocked task.
        let mut blocked = Task::root(AgentId::new(), "budget", vec![], TaskLimits::default());
        blocked.transition(TaskStatus::Ready).unwrap();
        blocked.transition(TaskStatus::Running).unwrap();
        blocked.transition(TaskStatus::Blocked).unwrap();
        blocked.transition(TaskStatus::Failed).unwrap();
        // A dependent failed by its prerequisite waits again.
        let mut dependent = Task::root(AgentId::new(), "dependent", vec![], TaskLimits::default());
        dependent.transition(TaskStatus::Failed).unwrap();
        dependent.transition(TaskStatus::Queued).unwrap();
        // Completed and Cancelled stay terminal.
        let mut done = Task::root(AgentId::new(), "done", vec![], TaskLimits::default());
        done.transition(TaskStatus::Cancelled).unwrap();
        assert!(done.transition(TaskStatus::Queued).is_err());
    }

    #[test]
    fn generated_transition_sequences_preserve_terminal_transition_policy() {
        let terminal = [
            TaskStatus::Completed,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ];
        for final_status in terminal {
            let mut task = Task::root(AgentId::new(), "property", vec![], TaskLimits::default());
            if final_status != TaskStatus::Cancelled {
                task.transition(TaskStatus::Ready).unwrap();
                task.transition(TaskStatus::Running).unwrap();
            }
            task.transition(final_status).unwrap();
            for candidate in [
                TaskStatus::Queued,
                TaskStatus::Ready,
                TaskStatus::Running,
                TaskStatus::WaitingApproval,
                TaskStatus::Blocked,
                TaskStatus::Completed,
                TaskStatus::Failed,
                TaskStatus::Cancelled,
            ] {
                // Failed -> Queued: a task failed only by its prerequisite
                // waits again once that prerequisite can complete.
                let may_retry = final_status == TaskStatus::Failed
                    && matches!(
                        candidate,
                        TaskStatus::Ready | TaskStatus::Cancelled | TaskStatus::Queued
                    );

                let mut attempt = task.clone();
                assert_eq!(
                    attempt.transition(candidate).is_ok(),
                    may_retry,
                    "unexpected terminal transition: {final_status:?} -> {candidate:?}"
                );
                assert_eq!(task.status, final_status);
            }
        }
    }
}
