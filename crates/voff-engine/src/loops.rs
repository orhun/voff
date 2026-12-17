//! Loop detection. A task can loop without ever failing outright: the same
//! action proposed again and again, a rejected plan reworded and resubmitted
//! (audit EXP-7: 146 times), or repairs that never produce anything new.
//! Each is detected here and handed to the reporting lead or escalated.
use super::*;

/// Consecutive identical proposals of one action that count as a loop.
pub const MAX_IDENTICAL_ACTIONS: usize = 3;
/// Consecutive attempts without new evidence before the task escalates.
pub const DEFAULT_MAX_STALLED_ATTEMPTS: u32 = 3;
pub const NO_PROGRESS_PREFIX: &str = "no progress";

/// Tool arguments as compared for repetition: engine correlation ids are not
/// part of the action.
fn normalized_arguments(json: &str) -> Result<serde_json::Value, serde_json::Error> {
    let mut value: serde_json::Value = serde_json::from_str(json)?;
    if let Some(object) = value.as_object_mut() {
        object.remove("artifact_id");
        if let Some(patches) = object
            .get_mut("patches")
            .and_then(serde_json::Value::as_array_mut)
        {
            for patch in patches {
                if let Some(patch) = patch.as_object_mut() {
                    patch.remove("artifact_id");
                }
            }
        }
    }
    Ok(value)
}

/// Whether `approval` is the latest of [`MAX_IDENTICAL_ACTIONS`] consecutive
/// identical proposals by its task, whatever action it is and whatever the
/// earlier decisions were.
pub(super) fn repeats_recent_action(approval: &Approval, approvals: &[Approval]) -> bool {
    let Ok(proposed) = normalized_arguments(&approval.reason) else {
        return false;
    };
    let mut own = approvals
        .iter()
        .filter(|candidate| {
            candidate.task_id == approval.task_id
                && candidate.action != "provider.continue"
                && candidate.created_at <= approval.created_at
        })
        .collect::<Vec<_>>();
    own.sort_by_key(|candidate| candidate.created_at);
    own.len() >= MAX_IDENTICAL_ACTIONS
        && own
            .iter()
            .rev()
            .take(MAX_IDENTICAL_ACTIONS)
            .all(|candidate| {
                candidate.action == approval.action
                    && normalized_arguments(&candidate.reason).is_ok_and(|args| args == proposed)
            })
}

/// Stable marker of a rejected action and its cause, kept in the feedback so
/// a reworded resubmission rejected for the same cause is recognised.
pub(super) fn rejected_action_summary(action: &str, error: &EngineError) -> String {
    format!("Action summary: {action} rejected: {error}")
}

/// Attempts at the end of the task's history that produced no new
/// evidence. An attempt ends at each automatic repair. New evidence is an
/// accepted patch with new content, a verification command passing for the
/// first time, or a delegated task dispatched or completed.
///
/// `since_step`: the events start at an escalation step, which is followed
/// at once by the repair that starts the step's first attempt; nothing
/// before that repair is an attempt.
pub(super) fn stalled_attempts(
    task: TaskId,
    tasks: &[Task],
    approvals: &[Approval],
    events: &[CanonicalEvent],
    since_step: bool,
) -> u32 {
    let mut seen = HashSet::new();
    let mut attempts = Vec::new();
    let mut progressed = false;
    let mut leading = since_step;
    for event in events {
        let mark = match &event.kind {
            CanonicalEventKind::WorkRetrying { .. } if event.task_id == Some(task) => {
                if !std::mem::take(&mut leading) {
                    attempts.push(progressed);
                }
                progressed = false;
                None
            }
            CanonicalEventKind::ApprovalDecided {
                approval_id,
                decision: ApprovalDecision::ApprovedOnce,
            } if event.task_id == Some(task) => approvals
                .iter()
                .find(|approval| approval.id == *approval_id && approval.action == "file.patch")
                .and_then(|approval| normalized_arguments(&approval.reason).ok())
                .map(|args| format!("patch:{args}")),
            CanonicalEventKind::ProcessFinished {
                program,
                verification: true,
                exit_code: Some(0),
                ..
            } if event.task_id == Some(task) => Some(format!("test:{program}")),
            CanonicalEventKind::TaskDelegated { parent, child, .. } if *parent == task => {
                Some(format!("delegated:{child}"))
            }
            CanonicalEventKind::TaskTransition {
                to: TaskStatus::Completed,
                ..
            } => event
                .task_id
                .filter(|id| {
                    tasks
                        .iter()
                        .any(|child| child.id == *id && child.parent == Some(task))
                })
                .map(|id| format!("completed:{id}")),
            _ => None,
        };
        if let Some(mark) = mark {
            progressed |= seen.insert(mark);
        }
    }
    attempts.push(progressed);
    let stalled = attempts
        .iter()
        .rev()
        .take_while(|progress| !**progress)
        .count();
    u32::try_from(stalled).unwrap_or(u32::MAX)
}

impl<R: Repository + 'static> Engine<R> {
    /// Consecutive attempts without new evidence before a task escalates
    /// (default 3).
    #[must_use]
    pub fn with_max_stalled_attempts(mut self, attempts: u32) -> Self {
        self.max_stalled_attempts = attempts;
        self
    }

    /// Fail and escalate the task if its repairs are spent or its latest
    /// attempts made no progress; true if so. Called before any review is
    /// spent on a repair.
    pub(super) async fn exhaust_spent_budgets(
        &self,
        task: &Task,
        events: &[CanonicalEvent],
    ) -> Result<bool, EngineError> {
        let tasks = self.session_tasks().await?;
        let approvals = self.session_approvals().await?;
        // Each escalation step starts with fresh counts.
        let since = ladder::since_last_step(events, task.id);
        let stepped = since.len() < events.len();
        let stalled = stalled_attempts(task.id, &tasks, &approvals, since, stepped);
        if stalled >= self.max_stalled_attempts {
            Box::pin(self.climb_ladder(
                task,
                format!(
                    "{NO_PROGRESS_PREFIX}: {stalled} attempts in a row produced no new evidence (no newly accepted patch, passing check or completed delegated work); the task failed and is escalated to the reporting lead"
                ),
            ))
            .await?;
            return Ok(true);
        }
        self.exhaust_spent_repairs(task, since).await
    }

    /// Deny the latest of several identical consecutive proposals without
    /// executing it and ask the reporting lead to recover; true if so.
    pub(super) async fn stop_repeated_action(
        &self,
        task: &Task,
        approval: &Approval,
        approvals: &[Approval],
    ) -> Result<bool, EngineError> {
        if !repeats_recent_action(approval, approvals) {
            return Ok(false);
        }
        Box::pin(self.decide_approval(approval.id, ApprovalDecision::Denied)).await?;
        Box::pin(self.record(
            Some(task.id),
            CanonicalEventKind::WorkRecoveryRequested {
                reason: format!(
                    "The same {} action was proposed {MAX_IDENTICAL_ACTIONS} times in a row with identical arguments. Nothing was executed. Choose a different next step, complete from the existing evidence, or report a blocker.",
                    approval.action
                ),
            },
        ))
        .await?;
        Ok(true)
    }

    /// Tell the task why a person's approval was needed and what to do
    /// instead, once per approval. `repeat`: Voff stopped the proposal itself
    /// because it repeats a request a person already denied in this run.
    pub(super) async fn explain_person_denial(
        &self,
        approval: &Approval,
        repeat: bool,
    ) -> Result<(), EngineError> {
        let location = format!("person.denied:{}", approval.id);
        if self
            .session_artifacts()
            .await?
            .iter()
            .any(|artifact| artifact.location == location)
        {
            return Ok(());
        }
        let Some(reason) = Box::pin(self.person_reason(approval)).await else {
            return Ok(());
        };
        let feedback = if repeat {
            format!(
                "Voff stopped this {action}: it repeats a request a person already denied in this run. It needs a person's approval under the policy rule \"{rule}\" because {cause}. Nothing was executed and no person was asked again. {advice}\n{marker}",
                action = approval.action,
                rule = reason.rule,
                cause = reason.cause,
                advice = reason.advice,
                marker = reason.marker(),
            )
        } else {
            format!(
                "A person denied this {action}. It needed a person's approval under the policy rule \"{rule}\" because {cause}. {advice} Do not propose the same change again: Voff stops a repeat without asking.\n{marker}",
                action = approval.action,
                rule = reason.rule,
                cause = reason.cause,
                advice = reason.advice,
                marker = reason.marker(),
            )
        };
        Box::pin(self.publish_artifact(Artifact {
            id: ArtifactId::new(),
            producer: approval.task_id,
            kind: "workflow_feedback".into(),
            location,
            digest: String::new(),
            preview: feedback.clone(),
        }))
        .await?;
        Box::pin(self.record(
            Some(approval.task_id),
            CanonicalEventKind::ProviderWarning(feedback),
        ))
        .await?;
        Ok(())
    }

    /// Stop, without asking anyone, an action only a person may approve
    /// when a person already denied the same request (the same rule, for
    /// the same files or command) in this run, by any of its tasks: a
    /// reworded patch or another task's attempt is the same request. The
    /// reporting lead decides the next step. True if stopped.
    pub(super) async fn stop_repeated_person_request(
        &self,
        task: &Task,
        approval: &Approval,
    ) -> Result<bool, EngineError> {
        let Some(reason) = Box::pin(self.person_reason(approval)).await else {
            return Ok(false);
        };
        let marker = reason.marker();
        let tasks = self.session_tasks().await?;
        let run = run_root(task.id, &tasks);
        let denied_before = self.session_artifacts().await?.iter().any(|artifact| {
            artifact.kind == "workflow_feedback"
                && artifact.location.starts_with("person.denied:")
                && artifact.preview.contains(&marker)
                && run_root(artifact.producer, &tasks) == run
        });
        if !denied_before {
            return Ok(false);
        }
        Box::pin(self.explain_person_denial(approval, true)).await?;
        Box::pin(self.decide_approval(approval.id, ApprovalDecision::Denied)).await?;
        Box::pin(self.record(
            Some(task.id),
            CanonicalEventKind::RevisionStopped(format!(
                "The proposal repeats a request a person already denied ({}). Nothing was executed.",
                reason.rule
            )),
        ))
        .await?;
        if self.automatic_review {
            Box::pin(self.record(
                Some(task.id),
                CanonicalEventKind::WorkRecoveryRequested {
                    reason: format!(
                        "The {} proposal repeats a request a person already denied in this run: {} because {}. Nothing was executed. {}",
                        approval.action, reason.rule, reason.cause, reason.advice
                    ),
                },
            ))
            .await?;
        }
        Ok(true)
    }

    /// Whether this task's action was already rejected, either with the same
    /// arguments or for the same reason: rewording a rejected proposal does
    /// not make it a different step.
    async fn repeats_rejected_action(
        &self,
        id: TaskId,
        action: &str,
        digest: &str,
        summary: &str,
    ) -> Result<bool, EngineError> {
        Ok(self.session_artifacts().await?.iter().any(|artifact| {
            artifact.producer == id
                && artifact.kind == "workflow_feedback"
                && artifact.location == action
                && (artifact.digest == digest || artifact.preview.contains(summary))
        }))
    }

    /// Why no task.delegate plan from this task can be accepted, if so.
    /// Delegated work still running is not a reason: a plan after a plan is
    /// the next milestone.
    async fn replanning_blocked(&self, task: &Task) -> Result<Option<String>, EngineError> {
        Ok(
            (task.depth.saturating_add(1) > task.limits.max_delegation_depth).then(|| {
                "this task is at the delegation depth limit, so it cannot delegate at all".into()
            }),
        )
    }

    /// Answer a task.delegate plan or task.complete proposal that Voff
    /// rejected during the task's turn. The feedback says plainly when
    /// re-planning cannot succeed. A proposal that repeats a rejected one
    /// (same arguments, or reworded but rejected for the same reason) is not
    /// retried automatically: the task is paused for the reporting lead.
    pub(super) async fn reject_work_action(
        &self,
        task: &Task,
        action: &str,
        arguments: &str,
        error: &EngineError,
    ) -> Result<(), EngineError> {
        let id = task.id;
        let digest = integrated::completion_proposal_digest(arguments);
        let summary = rejected_action_summary(action, error);
        let repeated = self
            .repeats_rejected_action(id, action, &digest, &summary)
            .await?;
        let replanning_blocked = if action == "task.delegate" {
            self.replanning_blocked(task).await?
        } else {
            None
        };
        let again = if repeated { " again" } else { "" };
        let paused = if repeated {
            " A recovery request has been sent to the reporting lead."
        } else {
            ""
        };
        let feedback = match (action, &replanning_blocked, repeated) {
            ("task.delegate", Some(cause), _) => format!(
                "Voff rejected this task.delegate plan{again}: {error}. Re-planning is not possible for this task right now: {cause}. Voff will reject every task.delegate plan until that changes, however the plan is revised, so do not submit another plan. Complete from the existing results with task.complete, or report a blocker with task.blocked.{paused}\n{summary}"
            ),
            ("task.delegate", None, true) => format!(
                "Voff rejected this task.delegate plan again: {error}. It repeats a previously rejected plan, so Voff will not retry it automatically.{paused}\n{summary}"
            ),
            ("task.delegate", None, false) => format!(
                "Voff rejected this task.delegate plan: {error}. No tasks were dispatched. Fix this plan and submit it again: a task.delegate plan becomes the next milestone, after the milestones already planned. To change the current milestone instead, use plan.amend (add, split or cancel items, or add dependencies).\n{summary}"
            ),
            ("plan.amend", _, repeated) => format!(
                "Voff rejected this plan.amend{again}: {error}. Nothing in the plan changed.{paused} Fix the amendment and send it again, or plan the next milestone with task.delegate.\n{summary}",
                again = if repeated { " again" } else { "" }
            ),
            (_, _, true) => format!(
                "Voff rejected this {action} proposal again: {error}. It repeats a previously rejected proposal, so Voff will not automatically retry it.{paused} Revise the evidence or task plan before submitting it again.\n{summary}"
            ),
            (_, _, false) => format!(
                "Voff rejected this {action} proposal: {error}. No completion was recorded. Correct the specific evidence issue above and submit a revised proposal.\n{summary}"
            ),
        };
        Box::pin(self.publish_artifact(Artifact {
            id: ArtifactId::new(),
            producer: id,
            kind: "workflow_feedback".into(),
            location: action.into(),
            digest,
            preview: feedback.clone(),
        }))
        .await?;
        Box::pin(self.record(Some(id), CanonicalEventKind::ProviderWarning(feedback))).await?;
        if repeated {
            Box::pin(self.pause_for_loop_recovery(
                id,
                format!(
                    "The same {action} proposal was rejected more than once: {error}. Choose a different next step, complete from the existing results, or report a blocker."
                ),
            ))
            .await?;
        } else {
            Box::pin(self.transition(id, TaskStatus::Ready)).await?;
        }
        Ok(())
    }
}

/// The root task of `task`'s run.
fn run_root(task: TaskId, tasks: &[Task]) -> TaskId {
    let mut current = task;
    for _ in 0..=tasks.len() {
        let Some(found) = tasks.iter().find(|candidate| candidate.id == current) else {
            break;
        };
        match (found.parent, found.retry_of) {
            (Some(parent), _) => current = parent,
            (None, Some(previous)) => current = previous,
            (None, None) => break,
        }
    }
    current
}
