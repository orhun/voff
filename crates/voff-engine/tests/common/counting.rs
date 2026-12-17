//! A repository wrapper that counts storage reads, for benchmarks.
use std::sync::atomic::{AtomicU64, Ordering};
use voff_core::*;
use voff_storage::{Repository, RepositoryError};

/// Read calls and the rows they returned.
#[derive(Default)]
pub struct Reads {
    calls: AtomicU64,
    rows: AtomicU64,
    /// Rows returned by incremental event reads, a part of `rows`.
    events_after_rows: AtomicU64,
    /// Reads of a session's whole event log, including the one a
    /// repository makes to find a session's approvals.
    full_log_reads: AtomicU64,
}

impl Reads {
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }
    pub fn rows(&self) -> u64 {
        self.rows.load(Ordering::SeqCst)
    }
    pub fn events_after_rows(&self) -> u64 {
        self.events_after_rows.load(Ordering::SeqCst)
    }
    pub fn full_log_reads(&self) -> u64 {
        self.full_log_reads.load(Ordering::SeqCst)
    }
    fn one<T>(&self, value: &Option<T>) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.rows
            .fetch_add(u64::from(value.is_some()), Ordering::SeqCst);
    }
    fn many<T>(&self, values: &[T]) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.rows.fetch_add(values.len() as u64, Ordering::SeqCst);
    }
}

pub struct Counting<R> {
    pub inner: R,
    pub reads: Reads,
}

impl<R> Counting<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            reads: Reads::default(),
        }
    }
}

macro_rules! read_one {
    ($self:ident, $call:expr) => {{
        let value = $call?;
        $self.reads.one(&value);
        Ok(value)
    }};
}
macro_rules! read_many {
    ($self:ident, $call:expr) => {{
        let values = $call?;
        $self.reads.many(&values);
        Ok(values)
    }};
}

#[async_trait::async_trait]
impl<R: Repository> Repository for Counting<R> {
    async fn save_session(&self, v: Session) -> Result<(), RepositoryError> {
        self.inner.save_session(v).await
    }
    async fn session(&self, id: SessionId) -> Result<Option<Session>, RepositoryError> {
        read_one!(self, self.inner.session(id).await)
    }
    async fn sessions(&self) -> Result<Vec<Session>, RepositoryError> {
        read_many!(self, self.inner.sessions().await)
    }
    async fn save_agent(&self, v: AgentProfile) -> Result<(), RepositoryError> {
        self.inner.save_agent(v).await
    }
    async fn agent(&self, id: AgentId) -> Result<Option<AgentProfile>, RepositoryError> {
        read_one!(self, self.inner.agent(id).await)
    }
    async fn agents(&self) -> Result<Vec<AgentProfile>, RepositoryError> {
        read_many!(self, self.inner.agents().await)
    }
    async fn save_task(&self, v: Task) -> Result<(), RepositoryError> {
        self.inner.save_task(v).await
    }
    async fn task(&self, id: TaskId) -> Result<Option<Task>, RepositoryError> {
        read_one!(self, self.inner.task(id).await)
    }
    async fn tasks(&self) -> Result<Vec<Task>, RepositoryError> {
        read_many!(self, self.inner.tasks().await)
    }
    async fn append_event(&self, v: CanonicalEvent) -> Result<(), RepositoryError> {
        self.inner.append_event(v).await
    }
    async fn events(&self, s: SessionId) -> Result<Vec<CanonicalEvent>, RepositoryError> {
        self.reads.full_log_reads.fetch_add(1, Ordering::SeqCst);
        read_many!(self, self.inner.events(s).await)
    }
    async fn events_after(
        &self,
        s: SessionId,
        cursor: u64,
    ) -> Result<(Vec<CanonicalEvent>, u64), RepositoryError> {
        let (events, next) = self.inner.events_after(s, cursor).await?;
        self.reads.many(&events);
        self.reads
            .events_after_rows
            .fetch_add(events.len() as u64, Ordering::SeqCst);
        Ok((events, next))
    }
    async fn save_approval(&self, v: Approval) -> Result<(), RepositoryError> {
        self.inner.save_approval(v).await
    }
    async fn approval(&self, id: ApprovalId) -> Result<Option<Approval>, RepositoryError> {
        read_one!(self, self.inner.approval(id).await)
    }
    async fn approvals(&self, s: SessionId) -> Result<Vec<Approval>, RepositoryError> {
        // Repositories find a session's approvals through its whole log.
        self.reads.full_log_reads.fetch_add(1, Ordering::SeqCst);
        read_many!(self, self.inner.approvals(s).await)
    }
    async fn approvals_for_tasks(&self, ids: &[TaskId]) -> Result<Vec<Approval>, RepositoryError> {
        read_many!(self, self.inner.approvals_for_tasks(ids).await)
    }
    async fn save_artifact(&self, v: Artifact) -> Result<(), RepositoryError> {
        self.inner.save_artifact(v).await
    }
    async fn artifacts(&self) -> Result<Vec<Artifact>, RepositoryError> {
        read_many!(self, self.inner.artifacts().await)
    }
    async fn save_dependency(&self, v: TaskDependency) -> Result<(), RepositoryError> {
        self.inner.save_dependency(v).await
    }
    async fn dependencies(&self) -> Result<Vec<TaskDependency>, RepositoryError> {
        read_many!(self, self.inner.dependencies().await)
    }
    async fn tasks_by_ids(&self, ids: &[TaskId]) -> Result<Vec<Task>, RepositoryError> {
        read_many!(self, self.inner.tasks_by_ids(ids).await)
    }
    async fn artifacts_for_tasks(&self, ids: &[TaskId]) -> Result<Vec<Artifact>, RepositoryError> {
        read_many!(self, self.inner.artifacts_for_tasks(ids).await)
    }
    async fn dependencies_for_tasks(
        &self,
        ids: &[TaskId],
    ) -> Result<Vec<TaskDependency>, RepositoryError> {
        read_many!(self, self.inner.dependencies_for_tasks(ids).await)
    }
    async fn save_milestone(&self, v: Milestone) -> Result<(), RepositoryError> {
        self.inner.save_milestone(v).await
    }
    async fn milestone(&self, id: MilestoneId) -> Result<Option<Milestone>, RepositoryError> {
        read_one!(self, self.inner.milestone(id).await)
    }
    async fn milestones(&self, root: TaskId) -> Result<Vec<Milestone>, RepositoryError> {
        read_many!(self, self.inner.milestones(root).await)
    }
    async fn transition_milestone_with_event(
        &self,
        id: MilestoneId,
        to: MilestoneStatus,
        event: CanonicalEvent,
    ) -> Result<Milestone, RepositoryError> {
        self.inner
            .transition_milestone_with_event(id, to, event)
            .await
    }
    async fn remove_dependency(&self, v: TaskDependency) -> Result<(), RepositoryError> {
        self.inner.remove_dependency(v).await
    }
    async fn update_task_status(
        &self,
        id: TaskId,
        to: TaskStatus,
    ) -> Result<Task, RepositoryError> {
        self.inner.update_task_status(id, to).await
    }
    async fn transition_task_with_event(
        &self,
        id: TaskId,
        to: TaskStatus,
        event: CanonicalEvent,
    ) -> Result<Task, RepositoryError> {
        self.inner.transition_task_with_event(id, to, event).await
    }
    async fn reopen_task_with_event(
        &self,
        id: TaskId,
        event: CanonicalEvent,
    ) -> Result<Task, RepositoryError> {
        self.inner.reopen_task_with_event(id, event).await
    }
    async fn append_transcript(&self, entry: TranscriptEntry) -> Result<(), RepositoryError> {
        self.inner.append_transcript(entry).await
    }
    async fn transcript(&self, task: TaskId) -> Result<Vec<TranscriptEntry>, RepositoryError> {
        read_many!(self, self.inner.transcript(task).await)
    }
    async fn replace_transcript(
        &self,
        task: TaskId,
        entries: Vec<TranscriptEntry>,
    ) -> Result<(), RepositoryError> {
        self.inner.replace_transcript(task, entries).await
    }
}
