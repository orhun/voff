//! Repository ports plus in-memory and SQLite adapters.
use async_trait::async_trait;
use std::{collections::HashMap, sync::Arc};
use thiserror::Error;
use tokio::sync::RwLock;
use tokio_rusqlite::rusqlite::{self, OptionalExtension};
use voff_core::*;

pub const PROMPT_HISTORY_LIMIT: usize = 200;

#[derive(Debug, Error)]
pub enum RepositoryError {
    #[error("record not found")]
    NotFound,
    #[error("repository invariant: {0}")]
    Invariant(String),
}
#[async_trait]
pub trait Repository: Send + Sync {
    async fn save_session(&self, v: Session) -> Result<(), RepositoryError>;
    async fn session(&self, id: SessionId) -> Result<Option<Session>, RepositoryError>;
    async fn sessions(&self) -> Result<Vec<Session>, RepositoryError>;
    async fn save_agent(&self, v: AgentProfile) -> Result<(), RepositoryError>;
    async fn agent(&self, id: AgentId) -> Result<Option<AgentProfile>, RepositoryError>;
    async fn agents(&self) -> Result<Vec<AgentProfile>, RepositoryError>;
    async fn save_task(&self, v: Task) -> Result<(), RepositoryError>;
    async fn task(&self, id: TaskId) -> Result<Option<Task>, RepositoryError>;
    async fn tasks(&self) -> Result<Vec<Task>, RepositoryError>;
    async fn append_event(&self, v: CanonicalEvent) -> Result<(), RepositoryError>;
    /// The session's log in `seq` order. Every event appended to a session
    /// gets the next `seq` (from 1), so this is the order the events were
    /// appended in, whatever their timestamps. Every repository returns
    /// this same order.
    async fn events(&self, s: SessionId) -> Result<Vec<CanonicalEvent>, RepositoryError>;
    /// This session's events with a `seq` above `cursor`, in `seq` order,
    /// and the cursor for the next call: the last `seq` read. Start from 0.
    /// Events are never removed, so a caller that keeps what it read sees
    /// every event exactly once and reads only the new ones.
    async fn events_after(
        &self,
        s: SessionId,
        cursor: u64,
    ) -> Result<(Vec<CanonicalEvent>, u64), RepositoryError> {
        let events = self.events(s).await?;
        let next = events.len() as u64;
        let skip = usize::try_from(cursor).unwrap_or(usize::MAX);
        Ok((events.into_iter().skip(skip).collect(), next.max(cursor)))
    }
    async fn save_approval(&self, v: Approval) -> Result<(), RepositoryError>;
    async fn approval(&self, id: ApprovalId) -> Result<Option<Approval>, RepositoryError>;
    async fn approvals(&self, s: SessionId) -> Result<Vec<Approval>, RepositoryError>;
    /// The approvals of these tasks, through the task index: unlike
    /// `approvals`, the session's event log is not read to find its tasks.
    async fn approvals_for_tasks(&self, ids: &[TaskId]) -> Result<Vec<Approval>, RepositoryError>;
    async fn save_artifact(&self, v: Artifact) -> Result<(), RepositoryError>;
    async fn artifacts(&self) -> Result<Vec<Artifact>, RepositoryError>;
    async fn save_dependency(&self, v: TaskDependency) -> Result<(), RepositoryError>;
    async fn dependencies(&self) -> Result<Vec<TaskDependency>, RepositoryError>;
    /// Drop one dependency edge (a plan amendment moved it elsewhere).
    async fn remove_dependency(&self, v: TaskDependency) -> Result<(), RepositoryError>;
    /// The tasks with these IDs; a scoped, indexed read instead of every
    /// task of every session.
    async fn tasks_by_ids(&self, ids: &[TaskId]) -> Result<Vec<Task>, RepositoryError> {
        let wanted = ids.iter().collect::<std::collections::HashSet<_>>();
        Ok(self
            .tasks()
            .await?
            .into_iter()
            .filter(|task| wanted.contains(&task.id))
            .collect())
    }
    /// The artifacts these tasks produced.
    async fn artifacts_for_tasks(&self, ids: &[TaskId]) -> Result<Vec<Artifact>, RepositoryError> {
        let wanted = ids.iter().collect::<std::collections::HashSet<_>>();
        Ok(self
            .artifacts()
            .await?
            .into_iter()
            .filter(|artifact| wanted.contains(&artifact.producer))
            .collect())
    }
    /// The dependencies these tasks declare.
    async fn dependencies_for_tasks(
        &self,
        ids: &[TaskId],
    ) -> Result<Vec<TaskDependency>, RepositoryError> {
        let wanted = ids.iter().collect::<std::collections::HashSet<_>>();
        Ok(self
            .dependencies()
            .await?
            .into_iter()
            .filter(|dependency| wanted.contains(&dependency.task_id))
            .collect())
    }
    async fn update_task_status(&self, id: TaskId, to: TaskStatus)
    -> Result<Task, RepositoryError>;
    async fn transition_task_with_event(
        &self,
        id: TaskId,
        to: TaskStatus,
        event: CanonicalEvent,
    ) -> Result<Task, RepositoryError>;
    /// Reopen a completed root for a rejected assumption
    /// ([`Task::reopen_for_correction`]) and append `event`, atomically.
    async fn reopen_task_with_event(
        &self,
        id: TaskId,
        event: CanonicalEvent,
    ) -> Result<Task, RepositoryError>;
    async fn save_milestone(&self, v: Milestone) -> Result<(), RepositoryError>;
    async fn milestone(&self, id: MilestoneId) -> Result<Option<Milestone>, RepositoryError>;
    /// A root task's milestones, by `order`.
    async fn milestones(&self, root: TaskId) -> Result<Vec<Milestone>, RepositoryError>;
    /// Move a milestone to `to` and append `event`, atomically.
    async fn transition_milestone_with_event(
        &self,
        id: MilestoneId,
        to: MilestoneStatus,
        event: CanonicalEvent,
    ) -> Result<Milestone, RepositoryError>;
    /// Append one entry to a task's model session transcript.
    async fn append_transcript(&self, entry: TranscriptEntry) -> Result<(), RepositoryError>;
    /// A task's transcript, in order.
    async fn transcript(&self, task: TaskId) -> Result<Vec<TranscriptEntry>, RepositoryError>;
    /// Replace a task's transcript (used to condense it in place).
    async fn replace_transcript(
        &self,
        task: TaskId,
        entries: Vec<TranscriptEntry>,
    ) -> Result<(), RepositoryError>;
}
#[derive(Default)]
struct State {
    sessions: HashMap<SessionId, Session>,
    agents: HashMap<AgentId, AgentProfile>,
    tasks: HashMap<TaskId, Task>,
    /// Each session's log; an event's `seq` is its index plus one.
    events: HashMap<SessionId, Vec<CanonicalEvent>>,
    approvals: HashMap<ApprovalId, Approval>,
    artifacts: HashMap<ArtifactId, Artifact>,
    dependencies: Vec<TaskDependency>,
    transcripts: HashMap<TaskId, Vec<TranscriptEntry>>,
    milestones: HashMap<MilestoneId, Milestone>,
}
impl State {
    /// Append at the end of the event's session log.
    fn append(&mut self, event: CanonicalEvent) {
        self.events.entry(event.session_id).or_default().push(event);
    }
}
#[derive(Clone, Default)]
pub struct InMemoryRepository {
    state: Arc<RwLock<State>>,
}
#[async_trait]
impl Repository for InMemoryRepository {
    async fn save_session(&self, v: Session) -> Result<(), RepositoryError> {
        self.state.write().await.sessions.insert(v.id, v);
        Ok(())
    }
    async fn session(&self, id: SessionId) -> Result<Option<Session>, RepositoryError> {
        Ok(self.state.read().await.sessions.get(&id).cloned())
    }
    async fn sessions(&self) -> Result<Vec<Session>, RepositoryError> {
        Ok(self.state.read().await.sessions.values().cloned().collect())
    }
    async fn save_agent(&self, v: AgentProfile) -> Result<(), RepositoryError> {
        self.state.write().await.agents.insert(v.id, v);
        Ok(())
    }
    async fn agent(&self, id: AgentId) -> Result<Option<AgentProfile>, RepositoryError> {
        Ok(self.state.read().await.agents.get(&id).cloned())
    }
    async fn agents(&self) -> Result<Vec<AgentProfile>, RepositoryError> {
        Ok(self.state.read().await.agents.values().cloned().collect())
    }
    async fn save_task(&self, v: Task) -> Result<(), RepositoryError> {
        self.state.write().await.tasks.insert(v.id, v);
        Ok(())
    }
    async fn task(&self, id: TaskId) -> Result<Option<Task>, RepositoryError> {
        Ok(self.state.read().await.tasks.get(&id).cloned())
    }
    async fn tasks(&self) -> Result<Vec<Task>, RepositoryError> {
        Ok(self.state.read().await.tasks.values().cloned().collect())
    }
    async fn append_event(&self, v: CanonicalEvent) -> Result<(), RepositoryError> {
        self.state.write().await.append(v);
        Ok(())
    }
    async fn events(&self, s: SessionId) -> Result<Vec<CanonicalEvent>, RepositoryError> {
        Ok(self
            .state
            .read()
            .await
            .events
            .get(&s)
            .cloned()
            .unwrap_or_default())
    }
    async fn events_after(
        &self,
        s: SessionId,
        cursor: u64,
    ) -> Result<(Vec<CanonicalEvent>, u64), RepositoryError> {
        // The cursor is the newest `seq` read: the count of events read.
        let state = self.state.read().await;
        let log = state.events.get(&s).map(Vec::as_slice).unwrap_or_default();
        let skip = usize::try_from(cursor).unwrap_or(usize::MAX);
        let events = log.iter().skip(skip).cloned().collect();
        Ok((events, (log.len() as u64).max(cursor)))
    }
    async fn save_approval(&self, v: Approval) -> Result<(), RepositoryError> {
        self.state.write().await.approvals.insert(v.id, v);
        Ok(())
    }
    async fn approval(&self, id: ApprovalId) -> Result<Option<Approval>, RepositoryError> {
        Ok(self.state.read().await.approvals.get(&id).cloned())
    }
    async fn approvals(&self, s: SessionId) -> Result<Vec<Approval>, RepositoryError> {
        let state = self.state.read().await;
        let task_ids: std::collections::HashSet<_> = state
            .events
            .get(&s)
            .into_iter()
            .flatten()
            .filter_map(|e| e.task_id)
            .collect();
        Ok(state
            .approvals
            .values()
            .filter(|a| task_ids.contains(&a.task_id))
            .cloned()
            .collect())
    }
    async fn approvals_for_tasks(&self, ids: &[TaskId]) -> Result<Vec<Approval>, RepositoryError> {
        let wanted = ids.iter().collect::<std::collections::HashSet<_>>();
        let state = self.state.read().await;
        let mut approvals = state
            .approvals
            .values()
            .filter(|a| wanted.contains(&a.task_id))
            .cloned()
            .collect::<Vec<_>>();
        approvals.sort_by_key(|a| a.created_at);
        Ok(approvals)
    }
    async fn save_artifact(&self, v: Artifact) -> Result<(), RepositoryError> {
        self.state.write().await.artifacts.insert(v.id, v);
        Ok(())
    }
    async fn artifacts(&self) -> Result<Vec<Artifact>, RepositoryError> {
        Ok(self
            .state
            .read()
            .await
            .artifacts
            .values()
            .cloned()
            .collect())
    }
    async fn save_dependency(&self, v: TaskDependency) -> Result<(), RepositoryError> {
        let mut state = self.state.write().await;
        if !state.dependencies.contains(&v) {
            state.dependencies.push(v);
        }
        Ok(())
    }
    async fn dependencies(&self) -> Result<Vec<TaskDependency>, RepositoryError> {
        Ok(self.state.read().await.dependencies.clone())
    }
    async fn remove_dependency(&self, v: TaskDependency) -> Result<(), RepositoryError> {
        self.state.write().await.dependencies.retain(|d| *d != v);
        Ok(())
    }
    async fn update_task_status(
        &self,
        id: TaskId,
        to: TaskStatus,
    ) -> Result<Task, RepositoryError> {
        let mut state = self.state.write().await;
        let task = state.tasks.get_mut(&id).ok_or(RepositoryError::NotFound)?;
        task.transition(to).map_err(invariant)?;
        Ok(task.clone())
    }
    async fn transition_task_with_event(
        &self,
        id: TaskId,
        to: TaskStatus,
        event: CanonicalEvent,
    ) -> Result<Task, RepositoryError> {
        let mut state = self.state.write().await;
        let task = state.tasks.get_mut(&id).ok_or(RepositoryError::NotFound)?;
        task.transition(to).map_err(invariant)?;
        let result = task.clone();
        state.append(event);
        Ok(result)
    }
    async fn reopen_task_with_event(
        &self,
        id: TaskId,
        event: CanonicalEvent,
    ) -> Result<Task, RepositoryError> {
        let mut state = self.state.write().await;
        let task = state.tasks.get_mut(&id).ok_or(RepositoryError::NotFound)?;
        task.reopen_for_correction().map_err(invariant)?;
        let result = task.clone();
        state.append(event);
        Ok(result)
    }
    async fn save_milestone(&self, v: Milestone) -> Result<(), RepositoryError> {
        self.state.write().await.milestones.insert(v.id, v);
        Ok(())
    }
    async fn milestone(&self, id: MilestoneId) -> Result<Option<Milestone>, RepositoryError> {
        Ok(self.state.read().await.milestones.get(&id).cloned())
    }
    async fn milestones(&self, root: TaskId) -> Result<Vec<Milestone>, RepositoryError> {
        let mut milestones = self
            .state
            .read()
            .await
            .milestones
            .values()
            .filter(|m| m.root == root)
            .cloned()
            .collect::<Vec<_>>();
        milestones.sort_by_key(|m| m.order);
        Ok(milestones)
    }
    async fn transition_milestone_with_event(
        &self,
        id: MilestoneId,
        to: MilestoneStatus,
        event: CanonicalEvent,
    ) -> Result<Milestone, RepositoryError> {
        let mut state = self.state.write().await;
        let milestone = state
            .milestones
            .get_mut(&id)
            .ok_or(RepositoryError::NotFound)?;
        milestone.transition(to).map_err(invariant)?;
        let result = milestone.clone();
        state.append(event);
        Ok(result)
    }
    async fn append_transcript(&self, entry: TranscriptEntry) -> Result<(), RepositoryError> {
        self.state
            .write()
            .await
            .transcripts
            .entry(entry.task_id)
            .or_default()
            .push(entry);
        Ok(())
    }
    async fn transcript(&self, task: TaskId) -> Result<Vec<TranscriptEntry>, RepositoryError> {
        Ok(self
            .state
            .read()
            .await
            .transcripts
            .get(&task)
            .cloned()
            .unwrap_or_default())
    }
    async fn replace_transcript(
        &self,
        task: TaskId,
        entries: Vec<TranscriptEntry>,
    ) -> Result<(), RepositoryError> {
        self.state.write().await.transcripts.insert(task, entries);
        Ok(())
    }
}

#[derive(Clone)]
pub struct SqliteRepository {
    connection: tokio_rusqlite::Connection,
    /// The database file; None in memory.
    path: Option<std::path::PathBuf>,
}

impl SqliteRepository {
    /// Load the most recent submitted prompts for a workspace, oldest first.
    pub async fn prompt_history(
        &self,
        workspace: &std::path::Path,
    ) -> Result<Vec<String>, RepositoryError> {
        let workspace = workspace.to_string_lossy().into_owned();
        self.call(move |connection| {
            let mut query = connection
                .prepare(
                    "SELECT prompt FROM (
                        SELECT id, prompt FROM composer_history
                        WHERE workspace=?1 ORDER BY id DESC LIMIT ?2
                    ) ORDER BY id ASC",
                )
                .map_err(db)?;
            query
                .query_map(
                    rusqlite::params![workspace, PROMPT_HISTORY_LIMIT as i64],
                    |row| row.get::<_, String>(0),
                )
                .map_err(db)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db)
        })
        .await
    }

    /// Store a submitted prompt, retaining only the latest 200 per workspace.
    pub async fn save_prompt_history(
        &self,
        workspace: &std::path::Path,
        prompt: &str,
    ) -> Result<(), RepositoryError> {
        if prompt.trim().is_empty() {
            return Err(RepositoryError::Invariant(
                "prompt history entry must not be empty".into(),
            ));
        }
        let workspace = workspace.to_string_lossy().into_owned();
        let prompt = prompt.to_owned();
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db)?;
            let previous: Option<String> = transaction
                .query_row(
                    "SELECT prompt FROM composer_history WHERE workspace=?1 ORDER BY id DESC LIMIT 1",
                    [&workspace],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?;
            if previous.as_deref() != Some(prompt.as_str()) {
                transaction
                    .execute(
                        "INSERT INTO composer_history(workspace, prompt) VALUES(?1, ?2)",
                        rusqlite::params![workspace, prompt],
                    )
                    .map_err(db)?;
                transaction
                    .execute(
                        "DELETE FROM composer_history WHERE workspace=?1 AND id NOT IN (
                            SELECT id FROM composer_history WHERE workspace=?1
                            ORDER BY id DESC LIMIT ?2
                        )",
                        rusqlite::params![workspace, PROMPT_HISTORY_LIMIT as i64],
                    )
                    .map_err(db)?;
            }
            transaction.commit().map_err(db)
        })
        .await
    }

    /// Persist a secret-free workspace/team preference.
    pub async fn save_setting(&self, key: &str, value: &str) -> Result<(), RepositoryError> {
        if key.trim().is_empty() {
            return Err(RepositoryError::Invariant(
                "setting key must not be empty".into(),
            ));
        }
        let key = key.to_owned();
        let value = value.to_owned();
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO team_settings(key,value) VALUES(?1,?2)",
                    rusqlite::params![key, value],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    /// Read a persisted workspace/team preference.
    pub async fn setting(&self, key: &str) -> Result<Option<String>, RepositoryError> {
        let key = key.to_owned();
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT value FROM team_settings WHERE key=?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)
        })
        .await
    }

    pub async fn open(path: &std::path::Path) -> Result<Self, RepositoryError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| RepositoryError::Invariant(error.to_string()))?;
        }
        let connection = tokio_rusqlite::Connection::open(path).await.map_err(db)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| RepositoryError::Invariant(error.to_string()))?;
        }
        let repository = Self {
            connection,
            path: Some(path.to_path_buf()),
        };
        repository.initialize().await?;
        Ok(repository)
    }

    /// Close the database, writing its log into the file.
    pub async fn close(self) -> Result<(), RepositoryError> {
        self.connection
            .close()
            .await
            .map_err(|error| RepositoryError::Invariant(error.to_string()))
    }

    /// The database file, or None for an in-memory database.
    #[must_use]
    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    pub async fn open_in_memory() -> Result<Self, RepositoryError> {
        let connection = tokio_rusqlite::Connection::open_in_memory()
            .await
            .map_err(db)?;
        let repository = Self {
            connection,
            path: None,
        };
        repository.initialize().await?;
        Ok(repository)
    }

    /// Store a provider credential in the workspace-local SQLite database.
    ///
    /// Legacy: voff keeps secrets in the operating system's keychain and
    /// only reads this table to move what an older version left there.
    pub async fn save_credential(
        &self,
        reference: &str,
        secret: &str,
    ) -> Result<(), RepositoryError> {
        if reference.trim().is_empty() || secret.trim().is_empty() {
            return Err(RepositoryError::Invariant(
                "credential reference and value must not be empty".into(),
            ));
        }
        let reference = reference.to_owned();
        let secret = secret.to_owned();
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO credentials(reference,secret) VALUES(?1,?2)",
                    rusqlite::params![reference, secret],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    /// The references of the credentials still in this database.
    pub async fn credential_references(&self) -> Result<Vec<String>, RepositoryError> {
        self.call(|connection| {
            let mut statement = connection
                .prepare("SELECT reference FROM credentials ORDER BY reference")
                .map_err(db)?;
            let references = statement
                .query_map([], |row| row.get(0))
                .map_err(db)?
                .collect::<Result<Vec<String>, _>>()
                .map_err(db)?;
            Ok(references)
        })
        .await
    }

    /// Remove a credential so that no copy of it stays in the database
    /// files: the row is deleted with `secure_delete` on (SQLite zeroes the
    /// deleted content, and the free space of the page it was on, where a
    /// replaced value lay), then the write-ahead log is checkpointed and
    /// truncated.
    pub async fn forget_credential(&self, reference: &str) -> Result<(), RepositoryError> {
        let reference = reference.to_owned();
        self.call(move |connection| {
            connection
                .execute_batch("PRAGMA secure_delete=ON;")
                .map_err(db)?;
            connection
                .execute("DELETE FROM credentials WHERE reference=?1", [reference])
                .map_err(db)?;
            connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    /// Resolve a provider credential from the workspace-local SQLite database.
    pub async fn credential(&self, reference: &str) -> Result<Option<String>, RepositoryError> {
        let reference = reference.to_owned();
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT secret FROM credentials WHERE reference=?1",
                    [reference],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)
        })
        .await
    }

    async fn initialize(&self) -> Result<(), RepositoryError> {
        self.call(|connection| {
            connection
                // NORMAL avoids syncing the WAL on every small event commit.
                // Transactions remain atomic; a power failure can lose recent commits.
                .execute_batch(
                    "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
                )
                .map_err(db)?;
            connection
                .execute_batch(include_str!("../schema.sql"))
                .map_err(db)?;
            migrate_event_seq(connection)?;
            Ok(())
        })
        .await
    }

    async fn call<R, F>(&self, operation: F) -> Result<R, RepositoryError>
    where
        R: Send + 'static,
        F: FnOnce(&mut rusqlite::Connection) -> Result<R, RepositoryError> + Send + 'static,
    {
        self.connection.call(operation).await.map_err(worker)
    }

    fn encode<T: serde::Serialize>(value: &T) -> Result<String, RepositoryError> {
        serde_json::to_string(value).map_err(|error| RepositoryError::Invariant(error.to_string()))
    }

    fn decode<T: serde::de::DeserializeOwned>(value: String) -> Result<T, RepositoryError> {
        serde_json::from_str(&value).map_err(|error| RepositoryError::Invariant(error.to_string()))
    }
}

fn invariant(error: voff_core::DomainError) -> RepositoryError {
    RepositoryError::Invariant(error.to_string())
}

fn db(error: rusqlite::Error) -> RepositoryError {
    RepositoryError::Invariant(format!("sqlite: {error}"))
}

/// Artifacts of a set of tasks, through the task index.
const EVENTS_AFTER: &str =
    "SELECT seq, data FROM events WHERE session_id=?1 AND seq>?2 ORDER BY seq";
/// A root task's milestones, through the root index.
const MILESTONES_OF_ROOT: &str = "SELECT data FROM milestones WHERE root_task=?1";
/// A session's whole log, in `seq` order.
const SESSION_EVENTS: &str = "SELECT data FROM events WHERE session_id=?1 ORDER BY seq";
const ARTIFACTS_FOR_TASKS: &str =
    "SELECT data FROM artifacts WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY rowid";
/// Approvals of a set of tasks, through the task index.
const APPROVALS_FOR_TASKS: &str =
    "SELECT data FROM approvals WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY rowid";

/// Task IDs as the JSON array the scoped queries take.
fn id_list(ids: &[TaskId]) -> Result<String, RepositoryError> {
    serde_json::to_string(&ids.iter().map(ToString::to_string).collect::<Vec<_>>())
        .map_err(|error| RepositoryError::Invariant(error.to_string()))
}

fn worker(error: tokio_rusqlite::Error<RepositoryError>) -> RepositoryError {
    match error {
        tokio_rusqlite::Error::Error(error) => error,
        other => RepositoryError::Invariant(format!("sqlite worker: {other}")),
    }
}

#[async_trait]
impl Repository for SqliteRepository {
    async fn save_session(&self, value: Session) -> Result<(), RepositoryError> {
        let id = value.id.to_string();
        let data = Self::encode(&value)?;
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO sessions(id,data) VALUES(?1,?2)",
                    rusqlite::params![id, data],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn session(&self, id: SessionId) -> Result<Option<Session>, RepositoryError> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT data FROM sessions WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?
                .map(Self::decode)
                .transpose()
        })
        .await
    }

    async fn sessions(&self) -> Result<Vec<Session>, RepositoryError> {
        self.call(|connection| {
            let mut query = connection
                .prepare("SELECT data FROM sessions ORDER BY rowid")
                .map_err(db)?;
            query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn save_approval(&self, value: Approval) -> Result<(), RepositoryError> {
        let id = value.id.to_string();
        let task_id = value.task_id.to_string();
        let data = Self::encode(&value)?;
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO approvals(id,task_id,data) VALUES(?1,?2,?3)",
                    rusqlite::params![id, task_id, data],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn approval(&self, id: ApprovalId) -> Result<Option<Approval>, RepositoryError> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT data FROM approvals WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?
                .map(Self::decode)
                .transpose()
        })
        .await
    }

    async fn approvals(&self, session: SessionId) -> Result<Vec<Approval>, RepositoryError> {
        self.call(move |connection| {
            let task_ids = {
                let mut events = connection.prepare(SESSION_EVENTS).map_err(db)?;
                events
                    .query_map([session.to_string()], |row| row.get::<_, String>(0))
                    .map_err(db)?
                    .map(|value| {
                        let event: CanonicalEvent = Self::decode(value.map_err(db)?)?;
                        Ok(event.task_id)
                    })
                    .collect::<Result<std::collections::HashSet<_>, RepositoryError>>()?
            };
            let ids = serde_json::to_string(
                &task_ids
                    .into_iter()
                    .flatten()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>(),
            )
            .map_err(|error| RepositoryError::Invariant(error.to_string()))?;
            let mut approvals = connection.prepare(APPROVALS_FOR_TASKS).map_err(db)?;
            approvals
                .query_map([ids], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn approvals_for_tasks(&self, ids: &[TaskId]) -> Result<Vec<Approval>, RepositoryError> {
        let ids = id_list(ids)?;
        self.call(move |connection| {
            let mut query = connection.prepare(APPROVALS_FOR_TASKS).map_err(db)?;
            query
                .query_map([ids], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn save_artifact(&self, value: Artifact) -> Result<(), RepositoryError> {
        let id = value.id.to_string();
        let task_id = value.producer.to_string();
        let data = Self::encode(&value)?;
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO artifacts(id,task_id,data) VALUES(?1,?2,?3)",
                    rusqlite::params![id, task_id, data],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn artifacts(&self) -> Result<Vec<Artifact>, RepositoryError> {
        self.call(|connection| {
            let mut query = connection
                .prepare("SELECT data FROM artifacts ORDER BY rowid")
                .map_err(db)?;
            query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn save_dependency(&self, value: TaskDependency) -> Result<(), RepositoryError> {
        let task_id = value.task_id.to_string();
        let depends_on = value.depends_on.to_string();
        let data = Self::encode(&value)?;
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO task_dependencies(task_id,depends_on,data) VALUES(?1,?2,?3)",
                    rusqlite::params![task_id, depends_on, data],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn dependencies(&self) -> Result<Vec<TaskDependency>, RepositoryError> {
        self.call(|connection| {
            let mut query = connection
                .prepare("SELECT data FROM task_dependencies ORDER BY rowid")
                .map_err(db)?;
            query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn remove_dependency(&self, value: TaskDependency) -> Result<(), RepositoryError> {
        let task_id = value.task_id.to_string();
        let depends_on = value.depends_on.to_string();
        self.call(move |connection| {
            connection
                .execute(
                    "DELETE FROM task_dependencies WHERE task_id=?1 AND depends_on=?2",
                    rusqlite::params![task_id, depends_on],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn save_agent(&self, value: AgentProfile) -> Result<(), RepositoryError> {
        let id = value.id.to_string();
        let data = Self::encode(&value)?;
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO agents(id,data) VALUES(?1,?2)",
                    rusqlite::params![id, data],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn agent(&self, id: AgentId) -> Result<Option<AgentProfile>, RepositoryError> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT data FROM agents WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?
                .map(Self::decode)
                .transpose()
        })
        .await
    }

    async fn agents(&self) -> Result<Vec<AgentProfile>, RepositoryError> {
        self.call(|connection| {
            let mut query = connection
                .prepare("SELECT data FROM agents ORDER BY rowid")
                .map_err(db)?;
            query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn save_task(&self, value: Task) -> Result<(), RepositoryError> {
        let id = value.id.to_string();
        let data = Self::encode(&value)?;
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO tasks(id,data) VALUES(?1,?2)",
                    rusqlite::params![id, data],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn task(&self, id: TaskId) -> Result<Option<Task>, RepositoryError> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT data FROM tasks WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?
                .map(Self::decode)
                .transpose()
        })
        .await
    }

    async fn tasks(&self) -> Result<Vec<Task>, RepositoryError> {
        self.call(|connection| {
            let mut query = connection
                .prepare("SELECT data FROM tasks ORDER BY rowid")
                .map_err(db)?;
            query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn append_event(&self, value: CanonicalEvent) -> Result<(), RepositoryError> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db)?;
            insert_event(&transaction, &value)?;
            transaction.commit().map_err(db)
        })
        .await
    }

    async fn tasks_by_ids(&self, ids: &[TaskId]) -> Result<Vec<Task>, RepositoryError> {
        let ids = id_list(ids)?;
        self.call(move |connection| {
            let mut query = connection
                .prepare("SELECT data FROM tasks WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY rowid")
                .map_err(db)?;
            query
                .query_map([ids], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn artifacts_for_tasks(&self, ids: &[TaskId]) -> Result<Vec<Artifact>, RepositoryError> {
        let ids = id_list(ids)?;
        self.call(move |connection| {
            let mut query = connection.prepare(ARTIFACTS_FOR_TASKS).map_err(db)?;
            query
                .query_map([ids], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn dependencies_for_tasks(
        &self,
        ids: &[TaskId],
    ) -> Result<Vec<TaskDependency>, RepositoryError> {
        let ids = id_list(ids)?;
        self.call(move |connection| {
            let mut query = connection
                .prepare("SELECT data FROM task_dependencies WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY rowid")
                .map_err(db)?;
            query
                .query_map([ids], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn events(&self, session: SessionId) -> Result<Vec<CanonicalEvent>, RepositoryError> {
        self.call(move |connection| {
            let mut query = connection.prepare(SESSION_EVENTS).map_err(db)?;
            query
                .query_map([session.to_string()], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn events_after(
        &self,
        session: SessionId,
        cursor: u64,
    ) -> Result<(Vec<CanonicalEvent>, u64), RepositoryError> {
        // The cursor is the newest `seq` read; events are never deleted, so
        // a session's `seq` only grows.
        self.call(move |connection| {
            let mut query = connection.prepare(EVENTS_AFTER).map_err(db)?;
            let after = i64::try_from(cursor).unwrap_or(i64::MAX);
            let rows = query
                .query_map(rusqlite::params![session.to_string(), after], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(db)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db)?;
            let mut next = cursor;
            let mut events = Vec::with_capacity(rows.len());
            for (seq, data) in rows {
                next = next.max(u64::try_from(seq).unwrap_or(0));
                events.push(Self::decode(data)?);
            }
            Ok((events, next))
        })
        .await
    }

    async fn update_task_status(
        &self,
        id: TaskId,
        to: TaskStatus,
    ) -> Result<Task, RepositoryError> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db)?;
            let mut task = load_task(&transaction, id)?;
            task.transition(to).map_err(invariant)?;
            transaction
                .execute(
                    "UPDATE tasks SET data=?2 WHERE id=?1",
                    rusqlite::params![id.to_string(), Self::encode(&task)?],
                )
                .map_err(db)?;
            transaction.commit().map_err(db)?;
            Ok(task)
        })
        .await
    }

    async fn transition_task_with_event(
        &self,
        id: TaskId,
        to: TaskStatus,
        event: CanonicalEvent,
    ) -> Result<Task, RepositoryError> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db)?;
            let mut task = load_task(&transaction, id)?;
            task.transition(to).map_err(invariant)?;
            transaction
                .execute(
                    "UPDATE tasks SET data=?2 WHERE id=?1",
                    rusqlite::params![id.to_string(), Self::encode(&task)?],
                )
                .map_err(db)?;
            insert_event(&transaction, &event)?;
            transaction.commit().map_err(db)?;
            Ok(task)
        })
        .await
    }

    async fn reopen_task_with_event(
        &self,
        id: TaskId,
        event: CanonicalEvent,
    ) -> Result<Task, RepositoryError> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db)?;
            let mut task = load_task(&transaction, id)?;
            task.reopen_for_correction().map_err(invariant)?;
            transaction
                .execute(
                    "UPDATE tasks SET data=?2 WHERE id=?1",
                    rusqlite::params![id.to_string(), Self::encode(&task)?],
                )
                .map_err(db)?;
            insert_event(&transaction, &event)?;
            transaction.commit().map_err(db)?;
            Ok(task)
        })
        .await
    }

    async fn save_milestone(&self, value: Milestone) -> Result<(), RepositoryError> {
        let id = value.id.to_string();
        let root = value.root.to_string();
        let data = Self::encode(&value)?;
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO milestones(id,root_task,data) VALUES(?1,?2,?3)",
                    rusqlite::params![id, root, data],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn milestone(&self, id: MilestoneId) -> Result<Option<Milestone>, RepositoryError> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT data FROM milestones WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?
                .map(Self::decode)
                .transpose()
        })
        .await
    }

    async fn milestones(&self, root: TaskId) -> Result<Vec<Milestone>, RepositoryError> {
        let mut milestones: Vec<Milestone> = self
            .call(move |connection| {
                let mut query = connection.prepare(MILESTONES_OF_ROOT).map_err(db)?;
                query
                    .query_map([root.to_string()], |row| row.get::<_, String>(0))
                    .map_err(db)?
                    .map(|value| Self::decode(value.map_err(db)?))
                    .collect()
            })
            .await?;
        milestones.sort_by_key(|m| m.order);
        Ok(milestones)
    }

    async fn transition_milestone_with_event(
        &self,
        id: MilestoneId,
        to: MilestoneStatus,
        event: CanonicalEvent,
    ) -> Result<Milestone, RepositoryError> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db)?;
            let data: String = transaction
                .query_row(
                    "SELECT data FROM milestones WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?
                .ok_or(RepositoryError::NotFound)?;
            let mut milestone: Milestone = Self::decode(data)?;
            milestone.transition(to).map_err(invariant)?;
            transaction
                .execute(
                    "UPDATE milestones SET data=?2 WHERE id=?1",
                    rusqlite::params![id.to_string(), Self::encode(&milestone)?],
                )
                .map_err(db)?;
            insert_event(&transaction, &event)?;
            transaction.commit().map_err(db)?;
            Ok(milestone)
        })
        .await
    }

    async fn append_transcript(&self, entry: TranscriptEntry) -> Result<(), RepositoryError> {
        let task_id = entry.task_id.to_string();
        let seq = entry.seq;
        let data = Self::encode(&entry)?;
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR REPLACE INTO transcripts(task_id,seq,data) VALUES(?1,?2,?3)",
                    rusqlite::params![task_id, seq, data],
                )
                .map_err(db)?;
            Ok(())
        })
        .await
    }

    async fn transcript(&self, task: TaskId) -> Result<Vec<TranscriptEntry>, RepositoryError> {
        self.call(move |connection| {
            let mut query = connection
                .prepare("SELECT data FROM transcripts WHERE task_id=?1 ORDER BY seq")
                .map_err(db)?;
            query
                .query_map([task.to_string()], |row| row.get::<_, String>(0))
                .map_err(db)?
                .map(|value| Self::decode(value.map_err(db)?))
                .collect()
        })
        .await
    }

    async fn replace_transcript(
        &self,
        task: TaskId,
        entries: Vec<TranscriptEntry>,
    ) -> Result<(), RepositoryError> {
        let encoded = entries
            .iter()
            .map(|entry| Ok((entry.seq, Self::encode(entry)?)))
            .collect::<Result<Vec<_>, RepositoryError>>()?;
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db)?;
            transaction
                .execute(
                    "DELETE FROM transcripts WHERE task_id=?1",
                    [task.to_string()],
                )
                .map_err(db)?;
            for (seq, data) in encoded {
                transaction
                    .execute(
                        "INSERT INTO transcripts(task_id,seq,data) VALUES(?1,?2,?3)",
                        rusqlite::params![task.to_string(), seq, data],
                    )
                    .map_err(db)?;
            }
            transaction.commit().map_err(db)?;
            Ok(())
        })
        .await
    }
}

fn load_task(transaction: &rusqlite::Transaction<'_>, id: TaskId) -> Result<Task, RepositoryError> {
    transaction
        .query_row(
            "SELECT data FROM tasks WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(db)?
        .map(SqliteRepository::decode)
        .transpose()?
        .ok_or(RepositoryError::NotFound)
}
/// Give every event of a database created before `seq` existed its place
/// in the session log: the order those databases read events in, by time,
/// then by insertion. Runs once; afterwards `seq` is set on insert.
fn migrate_event_seq(connection: &rusqlite::Connection) -> Result<(), RepositoryError> {
    let has_seq = connection
        .prepare("SELECT 1 FROM pragma_table_info('events') WHERE name='seq'")
        .map_err(db)?
        .exists([])
        .map_err(db)?;
    if !has_seq {
        connection
            .execute_batch("ALTER TABLE events ADD COLUMN seq INTEGER;")
            .map_err(db)?;
    }
    connection
        .execute_batch(
            "UPDATE events SET seq = ranked.n FROM (
                SELECT rowid AS r, ROW_NUMBER() OVER (
                    PARTITION BY session_id ORDER BY created_at, rowid
                ) AS n FROM events
             ) AS ranked WHERE events.rowid = ranked.r AND events.seq IS NULL;
             DROP INDEX IF EXISTS events_session;
             CREATE UNIQUE INDEX IF NOT EXISTS events_session_seq ON events(session_id, seq);",
        )
        .map_err(db)
}

/// Append an event at the end of its session's log.
fn insert_event(tx: &rusqlite::Transaction<'_>, v: &CanonicalEvent) -> Result<(), RepositoryError> {
    tx.execute(
        "INSERT INTO events(id,session_id,created_at,data,seq) VALUES(?1,?2,?3,?4,
            (SELECT COALESCE(MAX(seq), 0) + 1 FROM events WHERE session_id=?2))",
        rusqlite::params![
            v.id.to_string(),
            v.session_id.to_string(),
            v.created_at.to_rfc3339(),
            SqliteRepository::encode(v)?
        ],
    )
    .map_err(db)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn contract<R: Repository>(r: &R) {
        let session = Session {
            id: SessionId::new(),
            formation_id: FormationId::new(),
            workspace: ".".into(),
            created_at: chrono::Utc::now(),
        };
        r.save_session(session.clone()).await.unwrap();
        assert!(r.session(session.id).await.unwrap().is_some());
        let t = Task::root(AgentId::new(), "x", vec![], TaskLimits::default());
        let id = t.id;
        r.save_task(t).await.unwrap();
        assert!(r.task(id).await.unwrap().is_some());
        assert_eq!(
            r.update_task_status(id, TaskStatus::Ready)
                .await
                .unwrap()
                .status,
            TaskStatus::Ready
        );
        transcript_contract(r).await;
    }
    #[tokio::test]
    async fn scoped_reads_return_only_the_named_tasks_records() {
        scoped_contract(&InMemoryRepository::default()).await;
        scoped_contract(&SqliteRepository::open_in_memory().await.unwrap()).await;
    }
    #[tokio::test]
    async fn both_repositories_return_the_log_in_seq_order() {
        let memory = seq_order_contract(&InMemoryRepository::default()).await;
        let sqlite = seq_order_contract(&SqliteRepository::open_in_memory().await.unwrap()).await;
        assert_eq!(memory, sqlite);
    }
    /// Events come back in the order they were appended: equal timestamps
    /// and timestamps that go backwards do not reorder them.
    async fn seq_order_contract<R: Repository>(r: &R) -> Vec<String> {
        let session = SessionId::new();
        let other = SessionId::new();
        let now = chrono::Utc::now();
        let earlier = now - chrono::Duration::seconds(60);
        let appended = [
            (session, "a", now),
            (session, "b", now),
            (other, "x", earlier),
            (session, "c", earlier),
            (session, "d", now),
            (session, "e", now),
        ];
        for (session_id, text, created_at) in appended {
            let event = CanonicalEvent {
                id: EventId::new(),
                session_id,
                task_id: None,
                created_at,
                kind: CanonicalEventKind::TextDelta(text.into()),
            };
            r.append_event(event).await.unwrap();
        }
        let text = |events: Vec<CanonicalEvent>| {
            events
                .into_iter()
                .map(|event| match event.kind {
                    CanonicalEventKind::TextDelta(text) => text,
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let log = text(r.events(session).await.unwrap());
        assert_eq!(log, ["a", "b", "c", "d", "e"]);
        // `seq` counts from 1 within the session: after the third event
        // come exactly the fourth and fifth.
        let (tail, cursor) = r.events_after(session, 3).await.unwrap();
        assert_eq!(text(tail), ["d", "e"]);
        assert_eq!(cursor, 5);
        assert_eq!(text(r.events(other).await.unwrap()), ["x"]);
        log
    }

    /// `ItemWithdrawn` events written by earlier builds read back from a
    /// database: without fields, and without criterion ids.
    #[tokio::test]
    async fn earlier_item_withdrawn_events_read_from_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.sqlite");
        let session = SessionId::new();
        {
            let r = SqliteRepository::open(&path).await.unwrap();
            for _ in 0..2 {
                r.append_event(CanonicalEvent {
                    id: EventId::new(),
                    session_id: session,
                    task_id: None,
                    created_at: chrono::Utc::now(),
                    kind: CanonicalEventKind::TaskCancelled,
                })
                .await
                .unwrap();
            }
        }
        {
            // Rewrite the two rows as earlier builds wrote them.
            let old = rusqlite::Connection::open(&path).unwrap();
            let rows = old
                .prepare("SELECT id, data FROM events ORDER BY seq")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            for ((id, data), kind) in rows.into_iter().zip([
                r#""ItemWithdrawn""#,
                r#"{"ItemWithdrawn":{"reason":"too hard","replacements":[]}}"#,
            ]) {
                let data = data.replace(r#""TaskCancelled""#, kind);
                old.execute(
                    "UPDATE events SET data = ?1 WHERE id = ?2",
                    rusqlite::params![data, id],
                )
                .unwrap();
            }
        }
        let r = SqliteRepository::open(&path).await.unwrap();
        let reasons = r
            .events(session)
            .await
            .unwrap()
            .into_iter()
            .map(|event| match event.kind {
                CanonicalEventKind::ItemWithdrawn {
                    reason, criteria, ..
                } => (reason, criteria.len()),
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reasons,
            [
                ("no reason was recorded".to_owned(), 0),
                ("too hard".to_owned(), 0)
            ]
        );
    }

    /// A database from before `seq` keeps the order it read events in
    /// (by time, then insertion), and new events follow the old ones.
    #[tokio::test]
    async fn an_old_event_table_gets_seq_in_its_old_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.sqlite");
        let session = SessionId::new();
        let now = chrono::Utc::now();
        {
            let old = rusqlite::Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE events (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                 created_at TEXT NOT NULL, data TEXT NOT NULL);
                 CREATE INDEX events_session ON events(session_id, created_at);",
            )
            .unwrap();
            for (text, created_at) in [
                ("second", now),
                ("first", now - chrono::Duration::seconds(5)),
                ("third", now),
            ] {
                let event = CanonicalEvent {
                    id: EventId::new(),
                    session_id: session,
                    task_id: None,
                    created_at,
                    kind: CanonicalEventKind::TextDelta(text.into()),
                };
                old.execute(
                    "INSERT INTO events(id,session_id,created_at,data) VALUES(?1,?2,?3,?4)",
                    rusqlite::params![
                        event.id.to_string(),
                        session.to_string(),
                        created_at.to_rfc3339(),
                        serde_json::to_string(&event).unwrap()
                    ],
                )
                .unwrap();
            }
        }
        let r = SqliteRepository::open(&path).await.unwrap();
        r.append_event(CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: None,
            created_at: now - chrono::Duration::seconds(60),
            kind: CanonicalEventKind::TextDelta("fourth".into()),
        })
        .await
        .unwrap();
        let log = r
            .events(session)
            .await
            .unwrap()
            .into_iter()
            .map(|event| match event.kind {
                CanonicalEventKind::TextDelta(text) => text,
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(log, ["first", "second", "third", "fourth"]);
        assert_eq!(r.events_after(session, 2).await.unwrap().1, 4);
    }

    #[tokio::test]
    async fn a_removed_dependency_is_gone() {
        for r in [
            Box::new(InMemoryRepository::default()) as Box<dyn Repository>,
            Box::new(SqliteRepository::open_in_memory().await.unwrap()),
        ] {
            let (a, b, c) = (TaskId::new(), TaskId::new(), TaskId::new());
            for (task_id, depends_on) in [(a, b), (a, c)] {
                r.save_dependency(TaskDependency {
                    task_id,
                    depends_on,
                })
                .await
                .unwrap();
            }
            r.remove_dependency(TaskDependency {
                task_id: a,
                depends_on: b,
            })
            .await
            .unwrap();
            assert_eq!(
                r.dependencies_for_tasks(&[a]).await.unwrap(),
                [TaskDependency {
                    task_id: a,
                    depends_on: c
                }]
            );
        }
    }

    #[tokio::test]
    async fn milestones_are_kept_per_root_in_order() {
        milestone_contract(&InMemoryRepository::default()).await;
        milestone_contract(&SqliteRepository::open_in_memory().await.unwrap()).await;
    }
    async fn milestone_contract<R: Repository>(r: &R) {
        let (root, other) = (TaskId::new(), TaskId::new());
        let session = SessionId::new();
        let gate = vec![CheckCommand {
            program: "cargo".into(),
            args: vec!["test".into()],
        }];
        for (root, order) in [(root, 2), (other, 1), (root, 1)] {
            r.save_milestone(Milestone::new(
                root,
                order,
                format!("m{order}"),
                gate.clone(),
            ))
            .await
            .unwrap();
        }
        let milestones = r.milestones(root).await.unwrap();
        assert_eq!(
            milestones.iter().map(|m| m.order).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(milestones[0].gate_checks, gate);
        let first = milestones[0].id;
        let event = |to| CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: Some(root),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::MilestoneTransition {
                milestone: first,
                from: MilestoneStatus::Planned,
                to,
            },
        };
        let active = r
            .transition_milestone_with_event(
                first,
                MilestoneStatus::Active,
                event(MilestoneStatus::Active),
            )
            .await
            .unwrap();
        assert_eq!(active.status, MilestoneStatus::Active);
        assert_eq!(
            r.milestone(first).await.unwrap().unwrap().status,
            MilestoneStatus::Active
        );
        // An invalid transition changes nothing and records nothing.
        assert!(
            r.transition_milestone_with_event(
                first,
                MilestoneStatus::Passed,
                event(MilestoneStatus::Passed)
            )
            .await
            .is_err()
        );
        assert_eq!(
            r.milestone(first).await.unwrap().unwrap().status,
            MilestoneStatus::Active
        );
        assert_eq!(r.events(session).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn approvals_for_tasks_returns_only_those_tasks() {
        approvals_for_tasks_contract(&InMemoryRepository::default()).await;
        approvals_for_tasks_contract(&SqliteRepository::open_in_memory().await.unwrap()).await;
    }
    async fn approvals_for_tasks_contract<R: Repository>(r: &R) {
        let (mine, other) = (TaskId::new(), TaskId::new());
        for task_id in [mine, other, mine] {
            r.save_approval(Approval {
                id: ApprovalId::new(),
                task_id,
                tool_call_id: ToolCallId::new(),
                action: "file.patch".into(),
                working_directory: ".".into(),
                reason: String::new(),
                decision: ApprovalDecision::Pending,
                created_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        }
        let found = r.approvals_for_tasks(&[mine]).await.unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|a| a.task_id == mine));
        assert!(r.approvals_for_tasks(&[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn events_after_returns_only_new_events_of_the_session() {
        events_after_contract(&InMemoryRepository::default()).await;
        events_after_contract(&SqliteRepository::open_in_memory().await.unwrap()).await;
    }
    /// Incremental event reads return each of the session's events once.
    async fn events_after_contract<R: Repository>(r: &R) {
        let session = SessionId::new();
        let other = SessionId::new();
        let event = |session_id, title: &str| CanonicalEvent {
            id: EventId::new(),
            session_id,
            task_id: None,
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TextDelta(title.into()),
        };
        let (empty, start) = r.events_after(session, 0).await.unwrap();
        assert!(empty.is_empty());
        for (session_id, title) in [(session, "a"), (other, "x"), (session, "b")] {
            r.append_event(event(session_id, title)).await.unwrap();
        }
        let (first, cursor) = r.events_after(session, start).await.unwrap();
        let kinds = |events: &[CanonicalEvent]| {
            events
                .iter()
                .map(|event| match &event.kind {
                    CanonicalEventKind::TextDelta(text) => text.clone(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(kinds(&first), ["a", "b"]);
        let (none, same) = r.events_after(session, cursor).await.unwrap();
        assert!(none.is_empty());
        assert_eq!(same, cursor);
        r.append_event(event(other, "y")).await.unwrap();
        r.append_event(event(session, "c")).await.unwrap();
        let (next, later) = r.events_after(session, cursor).await.unwrap();
        assert_eq!(kinds(&next), ["c"]);
        assert!(later > cursor);
    }
    /// Scoped reads return exactly the records of the named tasks.
    async fn scoped_contract<R: Repository>(r: &R) {
        let mine = Task::root(AgentId::new(), "mine", vec![], TaskLimits::default());
        let other = Task::root(AgentId::new(), "other", vec![], TaskLimits::default());
        for task in [&mine, &other] {
            r.save_task(task.clone()).await.unwrap();
            r.save_artifact(Artifact {
                id: ArtifactId::new(),
                producer: task.id,
                kind: "note".into(),
                location: task.objective.clone(),
                digest: String::new(),
                preview: String::new(),
            })
            .await
            .unwrap();
            r.save_dependency(TaskDependency {
                task_id: task.id,
                depends_on: TaskId::new(),
            })
            .await
            .unwrap();
        }
        let tasks = r.tasks_by_ids(&[mine.id]).await.unwrap();
        assert_eq!(tasks.iter().map(|t| t.id).collect::<Vec<_>>(), [mine.id]);
        let artifacts = r.artifacts_for_tasks(&[mine.id]).await.unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].producer, mine.id);
        let dependencies = r.dependencies_for_tasks(&[mine.id]).await.unwrap();
        assert_eq!(dependencies.len(), 1);
        assert_eq!(dependencies[0].task_id, mine.id);
        assert!(r.tasks_by_ids(&[]).await.unwrap().is_empty());
    }
    /// The scoped reads use their indexes: none scans a whole table, so
    /// their cost does not grow with other sessions' records.
    #[tokio::test]
    async fn sqlite_scoped_reads_use_indexes() {
        let r = SqliteRepository::open_in_memory().await.unwrap();
        for query in [
            ARTIFACTS_FOR_TASKS.to_owned(),
            APPROVALS_FOR_TASKS.to_owned(),
            "SELECT data FROM tasks WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY rowid".to_owned(),
            "SELECT data FROM task_dependencies WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY rowid".to_owned(),
            SESSION_EVENTS.to_owned(),
            MILESTONES_OF_ROOT.to_owned(),
            EVENTS_AFTER.replace("?2", "0"),
        ] {
            let plan = r
                .connection
                .call(move |connection| {
                    let mut statement =
                        connection.prepare(&format!("EXPLAIN QUERY PLAN {query}"))?;
                    statement
                        .query_map(["[]"], |row| row.get::<_, String>(3))?
                        .collect::<Result<Vec<_>, _>>()
                })
                .await
                .unwrap();
            let plan = plan.join(" | ");
            let table = [
                "artifacts",
                "approvals",
                "tasks",
                "task_dependencies",
                "events",
                "milestones",
            ]
                .into_iter()
                .find(|table| plan.contains(&format!("SEARCH {table} ")))
                .unwrap_or_else(|| panic!("no indexed search: {plan}"));
            assert!(
                !plan.contains(&format!("SCAN {table}")),
                "{table} is scanned: {plan}"
            );
        }
    }
    async fn transcript_contract<R: Repository>(r: &R) {
        let task = TaskId::new();
        let other = TaskId::new();
        let entry = |task_id, seq, role, content: &str| TranscriptEntry {
            task_id,
            seq,
            role,
            content: content.into(),
            cursor: u64::from(seq),
            condensed: false,
        };
        r.append_transcript(entry(task, 0, TranscriptRole::System, "system"))
            .await
            .unwrap();
        r.append_transcript(entry(other, 0, TranscriptRole::System, "other"))
            .await
            .unwrap();
        r.append_transcript(entry(task, 1, TranscriptRole::User, "objective"))
            .await
            .unwrap();
        r.append_transcript(entry(task, 2, TranscriptRole::Tool, "long result"))
            .await
            .unwrap();
        let read = r.transcript(task).await.unwrap();
        assert_eq!(
            read.iter().map(|e| e.content.as_str()).collect::<Vec<_>>(),
            ["system", "objective", "long result"]
        );
        let mut condensed = read.clone();
        condensed[2].content = "short".into();
        condensed[2].condensed = true;
        r.replace_transcript(task, condensed.clone()).await.unwrap();
        assert_eq!(r.transcript(task).await.unwrap(), condensed);
        assert_eq!(r.transcript(other).await.unwrap().len(), 1);
        assert!(r.transcript(TaskId::new()).await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn sqlite_transcripts_survive_reopen() {
        // The directory, and the WAL files beside the database, go
        // when the test ends, even if it fails.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voff-tr.db");
        let task = TaskId::new();
        {
            let r = SqliteRepository::open(&path).await.unwrap();
            r.append_transcript(TranscriptEntry {
                task_id: task,
                seq: 0,
                role: TranscriptRole::Assistant,
                content: "calls".into(),
                cursor: 7,
                condensed: false,
            })
            .await
            .unwrap();
        }
        let r = SqliteRepository::open(&path).await.unwrap();
        let read = r.transcript(task).await.unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].cursor, 7);
    }
    #[tokio::test]
    async fn memory_contract() {
        contract(&InMemoryRepository::default()).await
    }
    #[tokio::test]
    async fn sqlite_contract_and_reopen() {
        // The directory, and the WAL files beside the database, go
        // when the test ends, even if it fails.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voff.db");
        {
            let r = SqliteRepository::open(&path).await.unwrap();
            contract(&r).await;
        }
        {
            let r = SqliteRepository::open(&path).await.unwrap();
            assert_eq!(r.tasks().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn sqlite_uses_wal_with_normal_synchronous_mode() {
        // The directory, and the WAL files beside the database, go
        // when the test ends, even if it fails.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voff-sync.db");
        let repository = SqliteRepository::open(&path).await.unwrap();
        let (journal_mode, synchronous) = repository
            .call(|connection| {
                let journal_mode = connection
                    .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
                    .map_err(db)?;
                let synchronous = connection
                    .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
                    .map_err(db)?;
                Ok((journal_mode, synchronous))
            })
            .await
            .unwrap();

        assert_eq!(journal_mode, "wal");
        assert_eq!(synchronous, 1);
        drop(repository);
    }

    #[tokio::test]
    async fn team_setting_survives_reopen() {
        // The directory, and the WAL files beside the database, go
        // when the test ends, even if it fails.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voff-team.db");
        {
            let repository = SqliteRepository::open(&path).await.unwrap();
            repository
                .save_setting("team", r#"{"developers":2}"#)
                .await
                .unwrap();
        }
        let repository = SqliteRepository::open(&path).await.unwrap();
        assert_eq!(
            repository.setting("team").await.unwrap().as_deref(),
            Some(r#"{"developers":2}"#)
        );
        drop(repository);
    }

    #[tokio::test]
    async fn sqlite_creates_only_current_tables() {
        let r = SqliteRepository::open_in_memory().await.unwrap();
        let tables = r
            .connection
            .call(|connection| {
                let mut statement = connection
                    .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?;
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap();
        assert_eq!(
            tables,
            [
                "agents",
                "approvals",
                "artifacts",
                "composer_history",
                "credentials",
                "events",
                "milestones",
                "sessions",
                "task_dependencies",
                "tasks",
                "team_settings",
                "transcripts",
            ]
        );
    }

    #[tokio::test]
    async fn prompt_history_survives_reopen_and_is_workspace_scoped_and_bounded() {
        // The directory, and the WAL files beside the database, go
        // when the test ends, even if it fails.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voff-prompts.db");
        let workspace = std::path::Path::new("/workspace/one");
        {
            let repository = SqliteRepository::open(&path).await.unwrap();
            for index in 0..205 {
                repository
                    .save_prompt_history(workspace, &format!("prompt {index}"))
                    .await
                    .unwrap();
            }
            repository
                .save_prompt_history(workspace, "prompt 204")
                .await
                .unwrap();
            assert_eq!(
                repository.prompt_history(workspace).await.unwrap().len(),
                200
            );
            assert!(
                repository
                    .prompt_history(std::path::Path::new("/workspace/two"))
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        let repository = SqliteRepository::open(&path).await.unwrap();
        let history = repository.prompt_history(workspace).await.unwrap();
        assert_eq!(history.len(), 200);
        assert_eq!(history.first().map(String::as_str), Some("prompt 5"));
        assert_eq!(history.last().map(String::as_str), Some("prompt 204"));
        drop(repository);
    }

    #[tokio::test]
    async fn sqlite_transition_and_event_are_persisted_together() {
        let r = SqliteRepository::open_in_memory().await.unwrap();
        let session = SessionId::new();
        let mut task = Task::root(AgentId::new(), "x", vec![], TaskLimits::default());
        task.transition(TaskStatus::Ready).unwrap();
        r.save_task(task.clone()).await.unwrap();
        let event = CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: Some(task.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TaskTransition {
                from: TaskStatus::Ready,
                to: TaskStatus::Running,
            },
        };
        r.transition_task_with_event(task.id, TaskStatus::Running, event)
            .await
            .unwrap();
        assert_eq!(r.events(session).await.unwrap().len(), 1);
        assert_eq!(
            r.task(task.id).await.unwrap().unwrap().status,
            TaskStatus::Running
        );
    }

    #[tokio::test]
    async fn sqlite_persists_workspace_credentials() {
        let r = SqliteRepository::open_in_memory().await.unwrap();
        assert_eq!(r.credential("OPENAI_API_KEY").await.unwrap(), None);

        r.save_credential("OPENAI_API_KEY", "sk-test-not-real")
            .await
            .unwrap();

        assert_eq!(
            r.credential("OPENAI_API_KEY").await.unwrap().as_deref(),
            Some("sk-test-not-real")
        );
        assert!(r.save_credential("OPENAI_API_KEY", " ").await.is_err());
    }
    #[tokio::test]
    async fn sqlite_persists_approvals_and_artifacts() {
        let r = SqliteRepository::open_in_memory().await.unwrap();
        let session = SessionId::new();
        let task = Task::root(AgentId::new(), "x", vec![], TaskLimits::default());
        r.save_task(task.clone()).await.unwrap();
        r.append_event(CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: Some(task.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TaskCreated,
        })
        .await
        .unwrap();
        let approval = Approval {
            id: ApprovalId::new(),
            task_id: task.id,
            tool_call_id: ToolCallId::new(),
            action: "file.patch".into(),
            working_directory: ".".into(),
            reason: "test".into(),
            decision: ApprovalDecision::Pending,
            created_at: chrono::Utc::now(),
        };
        r.save_approval(approval.clone()).await.unwrap();
        assert_eq!(
            r.approval(approval.id).await.unwrap().unwrap().decision,
            ApprovalDecision::Pending
        );
        assert_eq!(r.approvals(session).await.unwrap().len(), 1);
        let artifact = Artifact {
            id: ArtifactId::new(),
            producer: task.id,
            kind: "patch".into(),
            location: "a.rs".into(),
            digest: "abc".into(),
            preview: "+new".into(),
        };
        r.save_artifact(artifact).await.unwrap();
        assert_eq!(r.artifacts().await.unwrap().len(), 1);
    }
    #[tokio::test]
    async fn sqlite_dependency_survives_query() {
        let r = SqliteRepository::open_in_memory().await.unwrap();
        let first = Task::root(AgentId::new(), "first", vec![], TaskLimits::default());
        let second = Task::root(AgentId::new(), "second", vec![], TaskLimits::default());
        r.save_task(first.clone()).await.unwrap();
        r.save_task(second.clone()).await.unwrap();
        r.save_dependency(TaskDependency {
            task_id: second.id,
            depends_on: first.id,
        })
        .await
        .unwrap();
        assert_eq!(
            r.dependencies().await.unwrap(),
            vec![TaskDependency {
                task_id: second.id,
                depends_on: first.id
            }]
        );
    }
    #[tokio::test]
    async fn completed_task_graph_survives_reopen() {
        // The directory, and the WAL files beside the database, go
        // when the test ends, even if it fails.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voff-graph.db");
        let (first_id, integration_id);
        {
            let r = SqliteRepository::open(&path).await.unwrap();
            let mut first = Task::root(AgentId::new(), "worker", vec![], TaskLimits::default());
            first.transition(TaskStatus::Ready).unwrap();
            first.transition(TaskStatus::Running).unwrap();
            first
                .complete(TaskResult {
                    summary: "worker evidence".into(),
                    evidence: vec![],
                })
                .unwrap();
            let integration =
                Task::root(AgentId::new(), "integration", vec![], TaskLimits::default());
            first_id = first.id;
            integration_id = integration.id;
            r.save_task(first).await.unwrap();
            r.save_task(integration).await.unwrap();
            r.save_dependency(TaskDependency {
                task_id: integration_id,
                depends_on: first_id,
            })
            .await
            .unwrap();
        }
        {
            let r = SqliteRepository::open(&path).await.unwrap();
            assert_eq!(
                r.dependencies().await.unwrap(),
                vec![TaskDependency {
                    task_id: integration_id,
                    depends_on: first_id
                }]
            );
            assert_eq!(
                r.task(first_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .result
                    .unwrap()
                    .summary,
                "worker evidence"
            );
        }
    }
}
