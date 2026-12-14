//! Isolated work: every delegated item runs in its own git worktree.
//!
//! With worktrees on, a run (a root task) works on the integration branch
//! `voff/integration/<run>`, checked out in `.voff/worktrees/integration-<run>`.
//! Each delegated item gets `.voff/worktrees/<item>` on `voff/item/<item>`,
//! branched from the integration branch when the item first runs, so
//! parallel items never see each other's unmerged files. Retries of an item
//! continue in the same worktree, and a worktree on disk is reused after a
//! restart.
//!
//! A verified completion commits the item's worktree and merges its branch
//! into the integration branch. A conflict is never resolved silently: the
//! merge is aborted and the Planner gets an integration item whose worktree
//! holds the conflicting merge, markers included. Moving the integration
//! branch into the user's own branch always needs a person's approval
//! (`workspace.deliver`), and never happens over their uncommitted changes.
//! A workspace that is not a git repository waits for a person to approve
//! `workspace.git_init` before any work runs.
use super::*;
use voff_tools::git::{GitError, GitWorkspace, MergeOutcome, integration_branch, item_branch};

/// Approval action that makes the workspace a git repository.
pub(super) const GIT_INIT: &str = "workspace.git_init";
/// Approval action that merges a finished run into the user's branch.
pub(super) const DELIVER: &str = "workspace.deliver";

/// The worktree state of one engine.
pub(super) struct Worktrees {
    root: PathBuf,
    git: std::sync::Mutex<Option<GitWorkspace>>,
}

impl Worktrees {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            git: std::sync::Mutex::new(None),
        }
    }

    /// The repository, opened once it exists. Holding the returned guard
    /// serializes git commands, which share the repository's lock files.
    fn repository(&self) -> std::sync::MutexGuard<'_, Option<GitWorkspace>> {
        let mut git = self
            .git
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if git.is_none() {
            *git = GitWorkspace::open(&self.root);
        }
        git
    }
}

/// Where one task works.
enum Placement {
    /// The run's integration worktree: root tasks.
    Integration { run: TaskId },
    /// The item's own worktree: delegated tasks.
    Item { run: TaskId, item: TaskId },
}

fn integration_name(run: TaskId) -> String {
    format!("integration-{run}")
}

fn git_error(error: GitError) -> EngineError {
    EngineError::InvalidDelegationPlan(format!("git: {error}"))
}

/// Arguments of a delivery approval: the result to publish once the run
/// is in the user's branch.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Delivery {
    pub(super) branch: String,
    pub(super) summary: String,
    pub(super) evidence: Vec<ArtifactId>,
}

impl<R: Repository + 'static> Engine<R> {
    /// Run every delegated item in its own git worktree. Needs the safe
    /// workflow's workspace.
    pub fn with_worktrees(mut self) -> Result<Self, EngineError> {
        let root = self
            .workspace
            .as_ref()
            .ok_or(EngineError::WorkflowNotConfigured)?
            .root()
            .to_path_buf();
        self.worktrees = Some(Worktrees::new(&root));
        Ok(self)
    }

    /// Use worktrees when the workspace is a git repository: the default.
    /// Elsewhere the shared working tree is the fallback.
    pub(super) fn worktrees_by_default(mut self, root: &Path) -> Self {
        if self.worktrees.is_none() && GitWorkspace::open(root).is_some() {
            self.worktrees = Some(Worktrees::new(root));
        }
        self
    }

    /// The working tree a task's changes land in: its item's worktree,
    /// its run's integration worktree, or (without worktrees) the one
    /// shared tree, which has no key.
    pub(super) async fn tree_key(&self, task: &Task) -> Result<Option<TaskId>, EngineError> {
        if self.worktrees.is_none() {
            return Ok(None);
        }
        Ok(Some(match self.placement(task).await? {
            Placement::Item { item, .. } => item,
            Placement::Integration { run } => run,
        }))
    }

    /// The first attempt of a task's retry lineage.
    async fn first_attempt(&self, task: &Task) -> Result<Task, EngineError> {
        let mut current = task.clone();
        for _ in 0..64 {
            let Some(previous) = current.retry_of else {
                break;
            };
            match self.repo.task(previous).await? {
                Some(previous) => current = previous,
                None => break,
            }
        }
        Ok(current)
    }

    async fn placement(&self, task: &Task) -> Result<Placement, EngineError> {
        let item = self.first_attempt(task).await?;
        let mut top = item.clone();
        for _ in 0..64 {
            let Some(parent) = top.parent else { break };
            match self.repo.task(parent).await? {
                Some(parent) => top = parent,
                None => break,
            }
        }
        let run = self.first_attempt(&top).await?.id;
        Ok(if item.parent.is_none() {
            Placement::Integration { run }
        } else {
            Placement::Item { run, item: item.id }
        })
    }

    /// The directory a task works in: its worktree, or the shared
    /// workspace when worktrees are off.
    pub(super) async fn work_root(&self, task: &Task) -> Result<PathBuf, EngineError> {
        let shared = self
            .workspace
            .as_ref()
            .ok_or(EngineError::WorkflowNotConfigured)?
            .root()
            .to_path_buf();
        let Some(worktrees) = &self.worktrees else {
            return Ok(shared);
        };
        let placement = self.placement(task).await?;
        let conflict = match &placement {
            Placement::Item { item, .. } => self.conflict_resolved_by(*item).await?,
            Placement::Integration { .. } => None,
        };
        let run_paths = match &placement {
            Placement::Item { run, .. } | Placement::Integration { run } => {
                self.patched_paths(*run).await?
            }
        };
        let guard = worktrees.repository();
        let git = guard.as_ref().ok_or_else(|| {
            EngineError::InvalidDelegationPlan(
                "the workspace is not a git repository; approve workspace.git_init first".into(),
            )
        })?;
        let integration = |run: TaskId| -> Result<PathBuf, GitError> {
            let branch = integration_branch(&run.to_string());
            git.ensure_branch(&branch)?;
            git.ensure_worktree(&integration_name(run), &branch, &branch)
        };
        match placement {
            Placement::Integration { run } => integration(run).map_err(git_error),
            Placement::Item { run, item } => {
                let name = item.to_string();
                let exists = git.worktree_path(&name).join(".git").exists();
                let branch = integration_branch(&run.to_string());
                // Work the run already did belongs to every new item.
                let integration_tree = integration(run).map_err(git_error)?;
                if !exists {
                    git.commit_paths(&integration_tree, &run_paths, "voff: run changes")
                        .map_err(git_error)?;
                }
                let path = git
                    .ensure_worktree(&name, &item_branch(&name), &branch)
                    .map_err(git_error)?;
                if !exists && let Some(conflicting) = conflict {
                    git.merge_with_markers(&path, &conflicting)
                        .map_err(git_error)?;
                }
                Ok(path)
            }
        }
    }

    /// The branch whose conflict this integration item resolves, if any.
    async fn conflict_resolved_by(&self, item: TaskId) -> Result<Option<String>, EngineError> {
        Ok(self
            .session_log()
            .await?
            .iter()
            .find_map(|event| match &event.kind {
                CanonicalEventKind::MergeConflict {
                    branch, resolution, ..
                } if *resolution == item => Some(branch.clone()),
                _ => None,
            }))
    }

    /// Files the approved patches of one worktree's tasks changed: the
    /// attempts of an item, or the root tasks of a run.
    async fn patched_paths(&self, key: TaskId) -> Result<Vec<PathBuf>, EngineError> {
        let mut paths = Vec::new();
        for approval in self.session_approvals().await? {
            if approval.action != "file.patch"
                || approval.decision != ApprovalDecision::ApprovedOnce
            {
                continue;
            }
            let Some(task) = self.repo.task(approval.task_id).await? else {
                continue;
            };
            if self.first_attempt(&task).await?.id != key {
                continue;
            }
            if let Ok(patches) = serde_json::from_str::<PatchArguments>(&approval.reason) {
                paths.extend(patches.into_patches().into_iter().map(|patch| patch.path));
            }
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// The files a task may read and change.
    pub(super) async fn task_workspace(&self, task: &Task) -> Result<ScopedWorkspace, EngineError> {
        let shared = self
            .workspace
            .as_ref()
            .ok_or(EngineError::WorkflowNotConfigured)?;
        if self.worktrees.is_none() {
            return Ok(shared.clone());
        }
        Ok(ScopedWorkspace::new(
            &self.work_root(task).await?,
            1024 * 1024,
        )?)
    }

    /// The files a task may read and change, by ID.
    pub(super) async fn workspace_of(&self, id: TaskId) -> Result<ScopedWorkspace, EngineError> {
        if self.worktrees.is_none() {
            return self
                .workspace
                .clone()
                .ok_or(EngineError::WorkflowNotConfigured);
        }
        let task = self.repo.task(id).await?.ok_or(EngineError::TaskNotFound)?;
        self.task_workspace(&task).await
    }

    /// The executor scoped to a task's working directory.
    pub(super) async fn executor_of(&self, id: TaskId) -> Result<ControlledExecutor, EngineError> {
        let shared = self
            .executor
            .as_ref()
            .ok_or(EngineError::WorkflowNotConfigured)?;
        if self.worktrees.is_none() {
            return Ok(shared.clone());
        }
        let task = self.repo.task(id).await?.ok_or(EngineError::TaskNotFound)?;
        Ok(ControlledExecutor::new(&self.work_root(&task).await?)?)
    }

    /// Whether work may start: always without worktrees; with them, only
    /// in a git repository. Otherwise the task waits for a person to
    /// approve making the workspace one, asked once per task.
    pub(super) async fn repository_ready(&self, task: &Task) -> Result<bool, EngineError> {
        let Some(worktrees) = &self.worktrees else {
            return Ok(true);
        };
        if worktrees.repository().is_some() {
            return Ok(true);
        }
        self.transition(task.id, TaskStatus::Running).await?;
        self.request_approval(
            task.id,
            ToolCallId::new(),
            GIT_INIT.into(),
            ".".into(),
            serde_json::json!({
                "purpose": "The workspace is not a git repository. Approve to run git init and commit a snapshot of its current files, so each work item can run in its own worktree."
            })
            .to_string(),
        )
        .await?;
        Ok(false)
    }

    /// Commit a contract file the Planner published into its run's
    /// integration branch, so items that start later see it. Without
    /// worktrees the file is already in the shared workspace.
    pub(super) async fn commit_contract(
        &self,
        planner: &Task,
        path: &Path,
        name: &str,
        version: u32,
    ) -> Result<(), EngineError> {
        let Some(worktrees) = &self.worktrees else {
            return Ok(());
        };
        let root = self.work_root(planner).await?;
        let guard = worktrees.repository();
        let Some(git) = guard.as_ref() else {
            return Ok(());
        };
        git.commit_paths(
            &root,
            &[path.to_path_buf()],
            &format!("voff: contract {name} v{version}"),
        )
        .map_err(git_error)?;
        Ok(())
    }

    /// Run an approved `workspace.git_init`.
    pub(super) fn initialize_repository(&self) -> Result<(), EngineError> {
        let worktrees = self
            .worktrees
            .as_ref()
            .ok_or(EngineError::WorkflowNotConfigured)?;
        let mut git = worktrees
            .git
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *git = Some(GitWorkspace::init_with_snapshot(&worktrees.root).map_err(git_error)?);
        Ok(())
    }

    /// Commit a verified item and merge it into its run's integration
    /// branch. A conflict becomes an integration item for the Planner.
    pub(super) async fn merge_finished_item(&self, task: &Task) -> Result<(), EngineError> {
        let Some(worktrees) = &self.worktrees else {
            return Ok(());
        };
        let Placement::Item { run, item } = self.placement(task).await? else {
            return Ok(());
        };
        let resolves = self.conflict_resolved_by(item).await?;
        let item_paths = self.patched_paths(item).await?;
        let run_paths = self.patched_paths(run).await?;
        let name = item.to_string();
        let branch = item_branch(&name);
        let into = integration_branch(&run.to_string());
        let outcome = {
            let guard = worktrees.repository();
            let Some(git) = guard.as_ref() else {
                return Ok(());
            };
            let path = git.worktree_path(&name);
            if !path.join(".git").exists() {
                // The item never touched a file.
                return Ok(());
            }
            git.commit_paths(
                &path,
                &item_paths,
                &format!("voff: {}", first_line(&task.objective)),
            )
            .map_err(git_error)?;
            git.ensure_branch(&into).map_err(git_error)?;
            let integration = git
                .ensure_worktree(&integration_name(run), &into, &into)
                .map_err(git_error)?;
            git.commit_paths(&integration, &run_paths, "voff: run changes")
                .map_err(git_error)?;
            let outcome = git.merge(&integration, &branch).map_err(git_error)?;
            if outcome == MergeOutcome::Merged {
                git.remove_worktree(&name, &branch).map_err(git_error)?;
                if let Some(conflicting) = &resolves {
                    git.remove_worktree(conflicting.trim_start_matches("voff/item/"), conflicting)
                        .map_err(git_error)?;
                }
            }
            outcome
        };
        match outcome {
            MergeOutcome::Merged => {
                self.record(
                    Some(task.id),
                    CanonicalEventKind::WorktreeMerged {
                        branch: branch.clone(),
                        into,
                    },
                )
                .await?;
                self.record(
                    Some(task.id),
                    CanonicalEventKind::WorktreeRemoved { branch },
                )
                .await?;
            }
            MergeOutcome::Conflict(files) => {
                Box::pin(self.open_integration_item(task, branch, files)).await?;
            }
        }
        Ok(())
    }

    /// The Planner's item for a branch that conflicts: it works on the
    /// conflicting merge, markers included, and its own completion merges
    /// the result. Whatever waited for the conflicting item waits for it.
    async fn open_integration_item(
        &self,
        item: &Task,
        branch: String,
        files: Vec<String>,
    ) -> Result<(), EngineError> {
        let planner = self.team_lead.ok_or(EngineError::TeamLeadRequired)?;
        let parent = item.parent.ok_or(EngineError::TaskNotFound)?;
        let now = chrono::Utc::now();
        let mut resolution = item.clone();
        resolution.id = TaskId::new();
        resolution.attempt = 1;
        resolution.retry_of = None;
        resolution.owner = planner;
        resolution.status = TaskStatus::Queued;
        resolution.result = None;
        resolution.created_at = now;
        resolution.updated_at = now;
        resolution.objective = format!(
            "Integrate {branch}: merging it into the run's integration branch conflicts in {}.\nThe files hold git conflict markers. Combine both sides' changes, remove every marker, and complete.",
            files.join(", ")
        );
        resolution.acceptance_criteria = vec![format!(
            "{} contain both sides' changes and no conflict markers",
            files.join(", ")
        )];
        if let Some(work) = &mut resolution.work {
            work.owned_paths = files.iter().map(PathBuf::from).collect();
            work.turns = 0;
            work.integration = true;
        }
        self.repo.save_task(resolution.clone()).await?;
        self.record(
            Some(resolution.id),
            CanonicalEventKind::TaskDelegated {
                parent,
                child: resolution.id,
                owner: planner,
            },
        )
        .await?;
        self.record(
            Some(item.id),
            CanonicalEventKind::MergeConflict {
                branch,
                files,
                resolution: resolution.id,
            },
        )
        .await?;
        let dependents = self
            .session_dependencies()
            .await?
            .into_iter()
            .filter(|dependency| dependency.depends_on == item.id)
            .map(|dependency| dependency.task_id)
            .collect::<Vec<_>>();
        for dependent in dependents {
            self.add_dependency(dependent, resolution.id).await?;
        }
        Ok(())
    }

    /// Remove a cancelled item's worktree and branch.
    pub(super) async fn remove_cancelled_worktree(&self, task: &Task) -> Result<(), EngineError> {
        let Some(worktrees) = &self.worktrees else {
            return Ok(());
        };
        if self
            .session_tasks()
            .await?
            .iter()
            .any(|retry| retry.retry_of == Some(task.id))
        {
            return Ok(());
        }
        let Placement::Item { item, .. } = self.placement(task).await? else {
            return Ok(());
        };
        let name = item.to_string();
        let branch = item_branch(&name);
        let removed = {
            let guard = worktrees.repository();
            let Some(git) = guard.as_ref() else {
                return Ok(());
            };
            let existed = git.worktree_path(&name).exists();
            git.remove_worktree(&name, &branch).map_err(git_error)?;
            existed
        };
        if removed {
            self.record(
                Some(task.id),
                CanonicalEventKind::WorktreeRemoved { branch },
            )
            .await?;
        }
        Ok(())
    }

    /// Whether a finished root must wait for a person to deliver it.
    pub(super) fn delivers_by_approval(&self, task: &Task) -> bool {
        self.worktrees.is_some() && task.parent.is_none()
    }

    /// Ask a person to merge the run into their branch; the result is
    /// published once they approve and it merged.
    pub(super) async fn request_delivery(
        &self,
        task: &Task,
        summary: String,
        evidence: Vec<ArtifactId>,
    ) -> Result<(), EngineError> {
        let run = self.first_attempt(task).await?.id;
        let delivery = Delivery {
            branch: integration_branch(&run.to_string()),
            summary,
            evidence,
        };
        if self
            .repo
            .task(task.id)
            .await?
            .is_some_and(|t| t.status == TaskStatus::Ready)
        {
            self.transition(task.id, TaskStatus::Running).await?;
        }
        self.request_approval(
            task.id,
            ToolCallId::new(),
            DELIVER.into(),
            ".".into(),
            serde_json::to_string(&delivery)?,
        )
        .await?;
        Ok(())
    }

    /// Run an approved delivery: commit what the run left in its
    /// integration worktree and merge the branch into the user's branch.
    pub(super) async fn deliver(&self, approval: &Approval) -> Result<(), EngineError> {
        let worktrees = self
            .worktrees
            .as_ref()
            .ok_or(EngineError::WorkflowNotConfigured)?;
        let delivery: Delivery = serde_json::from_str(&approval.reason)?;
        let task = self
            .repo
            .task(approval.task_id)
            .await?
            .ok_or(EngineError::TaskNotFound)?;
        let run = self.first_attempt(&task).await?.id;
        let run_paths = self.patched_paths(run).await?;
        let outcome = {
            let guard = worktrees.repository();
            let git = guard.as_ref().ok_or(EngineError::WorkflowNotConfigured)?;
            let integration = git.worktree_path(&integration_name(run));
            if integration.join(".git").exists() {
                git.commit_paths(&integration, &run_paths, "voff: run changes")
                    .map_err(git_error)?;
            }
            git.deliver(&delivery.branch).map_err(git_error)?
        };
        match outcome {
            MergeOutcome::Merged => Ok(()),
            MergeOutcome::Conflict(files) => Err(EngineError::InvalidDelegationPlan(format!(
                "{} conflicts with your branch in {}; nothing was changed. Merge it yourself or resolve and approve again.",
                delivery.branch,
                files.join(", ")
            ))),
        }
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}
