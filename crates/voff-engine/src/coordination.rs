//! Bounded coordinator reviews. Model verdicts cannot enlarge runtime grants.
use super::*;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use voff_prompts::{
    tool_descriptions,
    workflow::{self as prompts, REVIEW_POLICY},
};
const REVIEW_TIMEOUT_SECONDS: u64 = 300;
/// Default pause before a temporarily failed review is attempted again.
pub(super) const DEFAULT_REVIEW_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_secs(30);
const MAX_PARALLEL_REVIEWS: usize = 4;
const TEMPORARY_REVIEW_PREFIX: &str = "Reporting-agent review temporarily unavailable";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    approve: bool,
    reason: String,
    #[serde(default)]
    reassign_to: Option<String>,
    #[serde(default)]
    owned_paths: Option<Vec<String>>,
    #[serde(skip)]
    validated: bool,
    #[serde(skip)]
    transient: bool,
}

fn has_approved_verification(approval: &Approval, approvals: &[Approval]) -> bool {
    if approval.action != "process.test" {
        return false;
    }
    let Ok(current) = serde_json::from_str::<TestArguments>(&approval.reason) else {
        return false;
    };
    let Ok((program, args, _, verification)) = current.invocation() else {
        return false;
    };
    if !verification {
        return false;
    }

    approvals.iter().any(|prior| {
        if prior.task_id != approval.task_id
            || prior.action != "process.test"
            || prior.decision != ApprovalDecision::ApprovedOnce
            || prior.working_directory != approval.working_directory
        {
            return false;
        }
        let Ok(prior) = serde_json::from_str::<TestArguments>(&prior.reason) else {
            return false;
        };
        matches!(
            prior.invocation(),
            Ok((prior_program, prior_args, _, true))
                if prior_program == program && prior_args == args
        )
    })
}

/// Recovery reason of a task failed only because a prerequisite failed. It
/// is never reviewed: the task waits again once that prerequisite recovers.
pub const DEPENDENCY_FAILED_PREFIX: &str = "dependency failed";

/// Whether the task's current failure came from a failed prerequisite:
/// reconciliation records the dependency reason right before the
/// transition to Failed, so a later failure of another kind does not match.
pub(super) fn failed_by_dependency(task: TaskId, events: &[CanonicalEvent]) -> bool {
    let mut relevant = events.iter().rev().filter(|event| {
        event.task_id == Some(task)
            && matches!(
                event.kind,
                CanonicalEventKind::WorkRecoveryRequested { .. }
                    | CanonicalEventKind::TaskTransition { .. }
            )
    });
    matches!(
        (relevant.next().map(|e| &e.kind), relevant.next().map(|e| &e.kind)),
        (
            Some(CanonicalEventKind::TaskTransition {
                to: TaskStatus::Failed,
                ..
            }),
            Some(CanonicalEventKind::WorkRecoveryRequested { reason })
        ) if reason.starts_with(DEPENDENCY_FAILED_PREFIX)
    )
}

/// Whether the task ended without success and no automatic recovery is
/// left for it. A Blocked or Failed task under recovery is still active.
pub(super) fn settled_unsuccessfully(
    task: &Task,
    tasks: &[Task],
    events: &[CanonicalEvent],
) -> bool {
    match task.status {
        TaskStatus::Cancelled => true,
        TaskStatus::Failed | TaskStatus::Blocked => !recovery_pending(task, tasks, events),
        _ => false,
    }
}

/// Whether a prerequisite's failure must fail its dependents. A Blocked
/// prerequisite never does: it may still be recovered, re-planned or
/// retried, so its dependents keep waiting.
pub(super) fn fails_dependents(
    prerequisite: &Task,
    tasks: &[Task],
    events: &[CanonicalEvent],
) -> bool {
    matches!(
        prerequisite.status,
        TaskStatus::Failed | TaskStatus::Cancelled
    ) && settled_unsuccessfully(prerequisite, tasks, events)
}

/// Whether a task failed by its dependency can wait again: every
/// prerequisite's latest attempt can still complete, and its parent still
/// coordinates work.
pub(super) fn resumable_dependency_failure(
    task: &Task,
    tasks: &[Task],
    dependencies: &[TaskDependency],
    events: &[CanonicalEvent],
) -> bool {
    task.status == TaskStatus::Failed
        && failed_by_dependency(task.id, events)
        && !tasks.iter().any(|retry| retry.retry_of == Some(task.id))
        && !budget::escalated(task.id, events)
        && task.parent.is_none_or(|parent| {
            tasks
                .iter()
                .any(|p| p.id == parent && !p.status.is_terminal())
        })
        && dependencies
            .iter()
            .filter(|dependency| dependency.task_id == task.id)
            .all(|dependency| {
                latest_attempt(tasks, dependency.depends_on)
                    .is_some_and(|prerequisite| !fails_dependents(prerequisite, tasks, events))
            })
}

/// The recovery review that answers the task's latest recovery request: the
/// newest recovery review after both its latest repair and its latest
/// request. A review that answered an earlier request never authorizes a
/// later repair, so every repair has a review of its own.
pub(super) fn current_recovery_review(
    task: TaskId,
    events: &[CanonicalEvent],
) -> Option<&CanonicalEvent> {
    let own = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.task_id == Some(task));
    let since = own
        .clone()
        .filter(|(_, event)| {
            matches!(
                event.kind,
                CanonicalEventKind::WorkRetrying { .. }
                    | CanonicalEventKind::WorkRecoveryRequested { .. }
            )
        })
        .map(|(index, _)| index)
        .max();
    own.filter(|(index, _)| since.is_none_or(|since| *index > since))
        .filter(|(_, event)| {
            matches!(
                event.kind,
                CanonicalEventKind::LeadReviewStarted {
                    approval_id: None,
                    ..
                } | CanonicalEventKind::LeadReviewFinished {
                    approval_id: None,
                    ..
                }
            )
        })
        .map(|(_, event)| event)
        .next_back()
}

/// Whether `coordinate_pending` will still review or repair this Blocked or
/// Failed task. It mirrors the recovery loop, so the supervisor keeps running
/// exactly while an automatic recovery can still happen.
pub(super) fn recovery_pending(task: &Task, tasks: &[Task], events: &[CanonicalEvent]) -> bool {
    if !matches!(task.status, TaskStatus::Blocked | TaskStatus::Failed)
        || tasks
            .iter()
            .any(|candidate| candidate.retry_of == Some(task.id))
        || budget::escalated(task.id, events)
    {
        return false;
    }
    let own = events
        .iter()
        .filter(|event| event.task_id == Some(task.id))
        .collect::<Vec<_>>();
    if own
        .iter()
        .any(|event| matches!(event.kind, CanonicalEventKind::TaskCancelled))
    {
        return false;
    }
    let cycle_started = own
        .iter()
        .filter(|event| matches!(event.kind, CanonicalEventKind::WorkRetrying { .. }))
        .map(|event| event.created_at)
        .max();
    let in_cycle =
        |event: &&&CanonicalEvent| cycle_started.is_none_or(|started| event.created_at > started);
    let revision = own
        .iter()
        .filter(in_cycle)
        .any(|event| matches!(event.kind, CanonicalEventKind::RevisionRequested { .. }));
    let failure = own
        .iter()
        .filter(in_cycle)
        .any(|event| matches!(event.kind, CanonicalEventKind::WorkRecoveryRequested { .. }));
    // The coordinator waits for active children before deciding; their own
    // progress is what the supervisor watches meanwhile.
    if !(revision || failure) || !children_have_settled_attempts(task.id, tasks) {
        return false;
    }
    // Resumed by dependency reconciliation, never by a review.
    if !revision && failed_by_dependency(task.id, events) {
        return false;
    }
    if revision {
        return true;
    }
    match current_recovery_review(task.id, events).map(|event| &event.kind) {
        Some(CanonicalEventKind::LeadReviewFinished {
            approved: false,
            reason,
            ..
        }) => reason.starts_with(TEMPORARY_REVIEW_PREFIX),
        _ => true,
    }
}

/// Reason given to a proposal whose review was interrupted by a restart.
const INTERRUPTED_REVIEW_REASON: &str = "Interrupted review; proposal denied without execution. Re-run the task to obtain a fresh review.";

/// Whether this approval was denied only because its review was interrupted:
/// nobody judged it, so proposing it again is not a repeat of a rejection.
fn denied_by_interruption(approval: ApprovalId, events: &[CanonicalEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            &event.kind,
            CanonicalEventKind::LeadReviewFinished {
                approval_id: Some(id),
                approved: false,
                reason,
                ..
            } if *id == approval && reason == INTERRUPTED_REVIEW_REASON
        )
    })
}

/// Prefix of the recovery request recorded after an interrupted review.
pub const INTERRUPTED_REVIEW_PREFIX: &str = "interrupted review";

/// Prefix of the recovery request that wakes a Blocked parent once one of
/// its children completed after the parent's last recovery decision.
pub const CHILD_COMPLETED_PREFIX: &str = "child completed";

/// The child that completed after this Blocked parent's last recovery
/// decision, when the parent has no recovery under way: its situation
/// changed, so it deserves a fresh review instead of staying Blocked until
/// the user acts.
pub(super) fn child_completed_since_decision<'a>(
    parent: &Task,
    tasks: &'a [Task],
    events: &[CanonicalEvent],
) -> Option<&'a Task> {
    if parent.status != TaskStatus::Blocked
        || tasks.iter().any(|retry| retry.retry_of == Some(parent.id))
        || budget::escalated(parent.id, events)
        || recovery_pending(parent, tasks, events)
    {
        return None;
    }
    let decided = events.iter().rposition(|event| {
        event.task_id == Some(parent.id)
            && matches!(
                event.kind,
                CanonicalEventKind::WorkRecoveryRequested { .. }
                    | CanonicalEventKind::LeadReviewFinished {
                        approval_id: None,
                        ..
                    }
                    | CanonicalEventKind::WorkRetrying { .. }
                    | CanonicalEventKind::TaskCancelled
            )
    })?;
    if matches!(events[decided].kind, CanonicalEventKind::TaskCancelled) {
        return None;
    }
    events[decided + 1..].iter().find_map(|event| {
        let CanonicalEventKind::TaskTransition {
            to: TaskStatus::Completed,
            ..
        } = event.kind
        else {
            return None;
        };
        tasks.iter().find(|child| {
            Some(child.id) == event.task_id
                && child.parent == Some(parent.id)
                && child.status == TaskStatus::Completed
        })
    })
}

impl<R: Repository + 'static> Engine<R> {
    /// Ask for a fresh recovery review of every Blocked parent whose children
    /// completed work since its last recovery decision.
    pub(super) async fn wake_blocked_parents(&self) -> Result<(), EngineError> {
        if !self.automatic_review {
            return Ok(());
        }
        let session_tasks = self.session_task_ids().await?;
        let tasks = self
            .session_tasks()
            .await?
            .into_iter()
            .filter(|task| session_tasks.contains(&task.id))
            .collect::<Vec<_>>();
        let events = self.session_log().await?;
        for parent in &tasks {
            let Some(child) = child_completed_since_decision(parent, &tasks, &events) else {
                continue;
            };
            let reason = format!(
                "{CHILD_COMPLETED_PREFIX}: \"{}\" completed after this task's last recovery decision. Review whether the task can now continue.",
                child.objective.lines().next().unwrap_or_default()
            );
            Box::pin(self.record(
                Some(parent.id),
                CanonicalEventKind::WorkRecoveryRequested { reason },
            ))
            .await?;
        }
        Ok(())
    }
}

impl<R: Repository + 'static> Engine<R> {
    fn review_retry_elapsed(&self, at: chrono::DateTime<chrono::Utc>) -> bool {
        (chrono::Utc::now() - at)
            .to_std()
            .is_ok_and(|elapsed| elapsed >= self.review_retry_delay)
    }

    async fn reporting_reviewer(&self, task: &Task) -> Result<AgentId, EngineError> {
        if let Some(parent) = task.parent {
            Ok(self
                .repo
                .task(parent)
                .await?
                .ok_or(EngineError::TaskNotFound)?
                .owner)
        } else {
            self.team_lead.ok_or(EngineError::TeamLeadRequired)
        }
    }

    async fn approval_reviewer(&self, task: &Task, action: &str) -> Result<AgentId, EngineError> {
        if action == "process.test" {
            self.team_lead.ok_or(EngineError::TeamLeadRequired)
        } else {
            self.reporting_reviewer(task).await
        }
    }

    /// Review pending work once, outside the render loop and approval lock.
    /// Announce, once, that an approval waits for a person.
    async fn announce_person_approval(
        &self,
        task: &Task,
        approval: &Approval,
        rule: &str,
    ) -> Result<(), EngineError> {
        let events = self.session_log().await?;
        // Say which rule and category, once per approval, so the person can
        // decide it where approvals are shown.
        let requested = events.iter().any(|event| {
            matches!(&event.kind, CanonicalEventKind::PersonApprovalRequested { approval: id, .. }
                if *id == approval.id)
        });
        if !requested {
            self.record(
                Some(task.id),
                CanonicalEventKind::PersonApprovalRequested {
                    approval: approval.id,
                    rule: rule.to_string(),
                    category: policy::rule_category(rule),
                },
            )
            .await?;
        }
        let announced = events
            .iter()
            .rev()
            .find(|event| event.task_id == Some(task.id))
            .is_some_and(|event| {
                matches!(event.kind, CanonicalEventKind::AwaitingHumanDecision { .. })
            });
        if !announced {
            self.record(
                Some(task.id),
                CanonicalEventKind::AwaitingHumanDecision {
                    reason: format!(
                        "{} needs a person's approval ({rule})",
                        approval_event_summary(approval)
                    ),
                },
            )
            .await?;
        }
        Ok(())
    }

    pub async fn coordinate_pending(&self) -> Result<(), EngineError> {
        if !self.automatic_review {
            return Ok(());
        }
        let _guard = self.coordinator_lock.lock().await;
        let _lead = self.team_lead.ok_or(EngineError::TeamLeadRequired)?;
        let mut approvals = self.session_approvals().await?;
        approvals.sort_by_key(|approval| approval.created_at);
        let mut review_jobs = Vec::new();
        let mut verdicts = Vec::new();
        for approval in approvals
            .iter()
            .filter(|a| a.decision == ApprovalDecision::Pending && a.action != "provider.continue")
            .cloned()
        {
            let task = self
                .repo
                .task(approval.task_id)
                .await?
                .ok_or(EngineError::TaskNotFound)?;
            if task.status != TaskStatus::WaitingApproval {
                continue;
            }
            let reviewer = self.approval_reviewer(&task, &approval.action).await?;
            if self.repeats_rejected_proposal(&task, &approval).await? {
                self.decide_approval(approval.id, ApprovalDecision::Denied)
                    .await?;
                self.record(
                    Some(task.id),
                    CanonicalEventKind::RevisionStopped(
                        "The proposal repeats an unchanged denied action. Nothing was executed."
                            .into(),
                    ),
                )
                .await?;
                // A repeat is a loop, not the end of the task: the reporting
                // lead decides the next step, within the task's budgets.
                if self.automatic_review {
                    Box::pin(self.record(
                        Some(task.id),
                        CanonicalEventKind::WorkRecoveryRequested {
                            reason: format!(
                                "The {} proposal repeats an unchanged denied action. Nothing was executed. Choose a different next step, complete from the existing evidence, or report a blocker.",
                                approval.action
                            ),
                        },
                    ))
                    .await?;
                }
                continue;
            }
            // Any action, not only completions: the same proposal over and
            // over is a loop even when each one was approved.
            if Box::pin(self.stop_repeated_action(&task, &approval, &approvals)).await? {
                continue;
            }
            // The rule table decides who approves. A person's approval is
            // never replaced: such an action waits, announced once, and no
            // automatic step below can reach it.
            let (route, rule) = self.approval_route(&approval).await;
            if route == policy::Route::Person {
                if Box::pin(self.stop_repeated_person_request(&task, &approval)).await? {
                    continue;
                }
                Box::pin(self.announce_person_approval(&task, &approval, rule)).await?;
                continue;
            }
            if has_approved_verification(&approval, &approvals) {
                self.record(
                    Some(task.id),
                    CanonicalEventKind::LeadReviewStarted {
                        lead: reviewer,
                        approval_id: Some(approval.id),
                    },
                )
                .await?;
                verdicts.push((
                    approval,
                    task,
                    reviewer,
                    Verdict {
                        approve: true,
                        reason: "Reused the Team Lead's approval for this identical task-scoped verification command.".into(),
                        reassign_to: None,
                        owned_paths: None,
                        validated: true,
                        transient: false,
                    },
                ));
                continue;
            }
            let events = self.session_log().await?;
            let last_review = events
                .iter()
                .filter(|event| match event.kind {
                    CanonicalEventKind::LeadReviewStarted {
                        approval_id: Some(id),
                        ..
                    }
                    | CanonicalEventKind::LeadReviewFinished {
                        approval_id: Some(id),
                        ..
                    } => id == approval.id,
                    _ => false,
                })
                .max_by_key(|event| event.created_at);
            // A crash during review must never replay an uncertain decision.
            // A recorded temporary failure is safe to retry after a short pause.
            let started = last_review.is_some_and(|event| {
                matches!(event.kind, CanonicalEventKind::LeadReviewStarted { .. })
            });
            let retry_later = last_review.is_some_and(|event| {
                matches!(
                    &event.kind,
                    CanonicalEventKind::LeadReviewFinished { reason, .. }
                        if reason.starts_with(TEMPORARY_REVIEW_PREFIX)
                            && !self.review_retry_elapsed(event.created_at)
                )
            });
            if retry_later {
                continue;
            }
            // Task-start authority, owned patches that passed the
            // deterministic checks and allow-listed commands need no review.
            let auto_approve = !started && route == policy::Route::Automatic;
            if auto_approve {
                self.decide_approval(approval.id, ApprovalDecision::ApprovedOnce)
                    .await?;
                continue;
            }
            if started {
                verdicts.push((
                    approval,
                    task,
                    reviewer,
                    Verdict {
                        approve: false,
                        reason: INTERRUPTED_REVIEW_REASON.into(),
                        reassign_to: None,
                        owned_paths: None,
                        validated: false,
                        transient: false,
                    },
                ));
                continue;
            }
            self.record(
                Some(task.id),
                CanonicalEventKind::LeadReviewStarted {
                    lead: reviewer,
                    approval_id: Some(approval.id),
                },
            )
            .await?;
            let mut evidence = self
                .session_artifacts()
                .await?
                .into_iter()
                .filter(|artifact| artifact.producer == task.id)
                .map(|artifact| artifact.preview)
                .collect::<Vec<_>>()
                .join("\n");
            if approval.action == "task.complete" {
                let tasks = self.session_tasks().await?;
                let delegated = tasks
                    .iter()
                    .filter(|candidate| candidate.parent == Some(task.id))
                    .map(|candidate| {
                        format!(
                            "{} · {:?} · {}",
                            candidate.id, candidate.status, candidate.objective
                        )
                    })
                    .collect::<Vec<_>>();
                if !delegated.is_empty() {
                    evidence.push_str("\nDelegated child task states (authoritative):\n");
                    evidence.push_str(&delegated.join("\n"));
                }
            }
            let context = prompts::exact_action_review(
                &approval.action,
                &approval.working_directory,
                &approval.reason,
                &evidence,
            );
            review_jobs.push((approval, task, reviewer, context));
        }
        let mut reviewed = stream::iter(review_jobs.into_iter().map(
            |(approval, task, reviewer, context)| async move {
                // Actions on security-sensitive paths go to the strong tier.
                let purpose = if policy::touches_sensitive_paths(&approval.action, &approval.reason)
                {
                    routing::CallPurpose::SensitiveReview
                } else {
                    routing::CallPurpose::Review
                };
                let verdict = self
                    .review_verdict_as(&task, &context, reviewer, purpose)
                    .await?;
                Ok::<_, EngineError>((approval, task, reviewer, verdict))
            },
        ))
        .buffer_unordered(MAX_PARALLEL_REVIEWS)
        .try_collect::<Vec<_>>()
        .await?;
        verdicts.append(&mut reviewed);
        for (approval, task, reviewer, verdict) in verdicts {
            self.record(
                Some(task.id),
                CanonicalEventKind::LeadReviewFinished {
                    lead: reviewer,
                    approval_id: Some(approval.id),
                    approved: verdict.approve,
                    reason: verdict.reason.clone(),
                },
            )
            .await?;
            if verdict.transient {
                continue;
            }
            // Re-read and validate under decide_approval's lock. Cancellation
            // or a prior decision during review cannot execute an action.
            if self
                .repo
                .task(task.id)
                .await?
                .is_some_and(|t| t.status == TaskStatus::WaitingApproval)
                && !(verdict.approve
                    && self.approval_route(&approval).await.0 == policy::Route::Person)
            {
                self.decide_approval(
                    approval.id,
                    if verdict.approve {
                        ApprovalDecision::ApprovedOnce
                    } else {
                        ApprovalDecision::Denied
                    },
                )
                .await?;
                // An interrupted review decided nothing: the proposal stays
                // denied, and the task goes to a fresh recovery review
                // instead of staying Blocked with nothing left to resume it.
                if !verdict.approve
                    && !verdict.validated
                    && verdict.reason == INTERRUPTED_REVIEW_REASON
                {
                    Box::pin(self.record(
                        Some(task.id),
                        CanonicalEventKind::WorkRecoveryRequested {
                            reason: format!(
                                "{INTERRUPTED_REVIEW_PREFIX}: the {} review stopped before it decided (for example because Voff was restarted); the proposal was denied without execution. Review the task again so it can resume.",
                                approval.action
                            ),
                        },
                    ))
                    .await?;
                }
                if !verdict.approve
                    && verdict.validated
                    && matches!(
                        approval.action.as_str(),
                        "file.patch" | "process.test" | "task.complete"
                    )
                {
                    self.record(
                        Some(task.id),
                        CanonicalEventKind::RevisionRequested {
                            approval_id: approval.id,
                            feedback: verdict.reason.clone(),
                        },
                    )
                    .await?;
                    if approval.action == "task.complete"
                        && verdict.reason.starts_with("EVIDENCE_ONLY:")
                    {
                        self.resume_evidence_revision(&task, &approval, &verdict.reason)
                            .await?;
                    }
                }
            }
        }

        let events = self.session_log().await?;
        let tasks = self.session_tasks().await?;
        for task in tasks
            .iter()
            .filter(|t| matches!(t.status, TaskStatus::Failed | TaskStatus::Blocked))
        {
            let cycle_started = events
                .iter()
                .filter(|event| {
                    event.task_id == Some(task.id)
                        && matches!(event.kind, CanonicalEventKind::WorkRetrying { .. })
                })
                .max_by_key(|event| event.created_at)
                .map(|event| event.created_at);
            if events.iter().any(|event| {
                event.task_id == Some(task.id)
                    && matches!(event.kind, CanonicalEventKind::TaskCancelled)
            }) {
                continue;
            }
            if tasks
                .iter()
                .any(|candidate| candidate.retry_of == Some(task.id))
                || budget::escalated(task.id, &events)
            {
                continue;
            }
            // Handed to its Planner to re-plan: no repair, no review; a
            // person decides if the plan does not change.
            if ladder::awaiting_replan(&events, task.id) {
                Box::pin(self.settle_replan(task)).await?;
                continue;
            }
            // A blocked task whose turns are spent can never run again: it
            // fails and escalates like one that hits the cap when it starts.
            if task.status == TaskStatus::Blocked
                && Box::pin(self.exhaust_spent_turns(task.id, &events)).await?
            {
                continue;
            }
            let feedback = events.iter().rev().find_map(|event| {
                if event.task_id != Some(task.id)
                    || cycle_started.is_some_and(|started| event.created_at <= started)
                {
                    return None;
                }
                match &event.kind {
                    CanonicalEventKind::RevisionRequested { feedback, .. } => Some(feedback),
                    _ => None,
                }
            });
            let failure = events.iter().rev().find_map(|event| {
                if event.task_id != Some(task.id)
                    || cycle_started.is_some_and(|started| event.created_at <= started)
                {
                    return None;
                }
                if let CanonicalEventKind::WorkRecoveryRequested { reason } = &event.kind {
                    Some(reason)
                } else {
                    None
                }
            });
            if let Some(feedback) = feedback {
                if !children_have_settled_attempts(task.id, &tasks) {
                    continue;
                }
                if Box::pin(self.exhaust_spent_budgets(task, &events)).await? {
                    continue;
                }
                let guidance = format!("{}{feedback}", prompts::REJECTED_PROPOSAL_RETRY_PREFIX);
                self.schedule_repair(task, &guidance, None, None).await?;
                continue;
            }
            let Some(failure) = failure else {
                continue;
            };
            // Reconciliation resumes it once its prerequisite recovers; a
            // review could not fix the prerequisite from here.
            if failed_by_dependency(task.id, &events) {
                continue;
            }
            if !children_have_settled_attempts(task.id, &tasks) {
                continue;
            }
            // No review is spent on a repair that could not be scheduled.
            if Box::pin(self.exhaust_spent_budgets(task, &events)).await? {
                continue;
            }
            let last_recovery_review = current_recovery_review(task.id, &events);
            if let Some(event) = last_recovery_review {
                match &event.kind {
                    CanonicalEventKind::LeadReviewFinished {
                        approved: true,
                        reason,
                        ..
                    } => {
                        // The approval is recorded before the repair is
                        // scheduled; if the process stopped in between, finish
                        // that reviewed repair rather than stranding the task.
                        self.schedule_repair(task, reason, None, None).await?;
                        continue;
                    }
                    CanonicalEventKind::LeadReviewFinished { reason, .. }
                        if !reason.starts_with(TEMPORARY_REVIEW_PREFIX) =>
                    {
                        continue;
                    }
                    _ => {}
                }
            }
            if last_recovery_review.is_some_and(|event| {
                matches!(
                    &event.kind,
                    CanonicalEventKind::LeadReviewFinished { reason, .. }
                        if reason.starts_with(TEMPORARY_REVIEW_PREFIX)
                            && !self.review_retry_elapsed(event.created_at)
                )
            }) {
                continue;
            }
            let reviewer = self.reporting_reviewer(task).await?;
            self.record(
                Some(task.id),
                CanonicalEventKind::LeadReviewStarted {
                    lead: reviewer,
                    approval_id: None,
                },
            )
            .await?;
            let mut evidence = self
                .session_artifacts()
                .await?
                .into_iter()
                .filter(|artifact| artifact.producer == task.id)
                .map(|artifact| artifact.preview)
                .collect::<Vec<_>>()
                .join("\n");
            let child_states = self
                .session_tasks()
                .await?
                .into_iter()
                .filter(|child| child.parent == Some(task.id))
                .map(|child| format!("{} · {:?} · {}", child.id, child.status, child.objective))
                .collect::<Vec<_>>();
            if !child_states.is_empty() {
                evidence.push_str("\nDirect delegated tasks (authoritative):\n");
                evidence.push_str(&child_states.join("\n"));
            }
            let recovery_history = self
                .task_events(task.id)
                .await?
                .into_iter()
                .filter_map(|event| match event.kind {
                    CanonicalEventKind::WorkRecoveryRequested { reason } => {
                        Some(format!("Recovery requested: {reason}"))
                    }
                    CanonicalEventKind::LeadReviewFinished {
                        approval_id: None,
                        approved,
                        reason,
                        ..
                    } => Some(format!(
                        "Recovery plan {}: {reason}",
                        if approved { "approved" } else { "rejected" }
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if !recovery_history.is_empty() {
                evidence.push_str("\nPrevious recovery attempts (authoritative; newest last):\n");
                evidence.push_str(
                    &recovery_history
                        .iter()
                        .rev()
                        .take(8)
                        .rev()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            let capability_evidence = if let Some(owner) = self.repo.agent(task.owner).await? {
                let reports = self
                    .enabled_delegation_targets(&owner.allowed_targets)
                    .await?
                    .iter()
                    .map(|agent| format!("{} [{}]", agent.name, agent.tools.join(", ")))
                    .collect::<Vec<_>>();
                let approvals = self
                    .session_approvals()
                    .await?
                    .into_iter()
                    .filter(|approval| approval.task_id == task.id)
                    .map(|approval| format!("{}: {:?}", approval.action, approval.decision))
                    .collect::<Vec<_>>();
                let approval_summary = if approvals.is_empty() {
                    "none".to_owned()
                } else {
                    approvals.join("; ")
                };
                let owned_paths = task
                    .work
                    .as_ref()
                    .map(|work| {
                        work.owned_paths
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|paths| !paths.is_empty())
                    .unwrap_or_else(|| "all workspace paths assigned to this task".into());
                prompts::recovery_capability_evidence(
                    &owner.name,
                    owner.enabled,
                    &owner.tools.join(", "),
                    &reports.join("; "),
                    &approval_summary,
                    &owned_paths,
                )
            } else {
                prompts::RECOVERY_PROFILE_MISSING.into()
            };
            let owner_options = self.recovery_owners(reviewer).await?;
            let owner_options_context = owner_options
                .iter()
                .map(|owner| {
                    format!(
                        "{} {} ({}) tools [{}]",
                        owner.id,
                        owner.name,
                        owner.role,
                        owner.tools.join(", ")
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            let capability_evidence = format!(
                "{capability_evidence}\nAvailable recovery owner IDs and capabilities: {owner_options_context}"
            );
            let failure_context =
                prompts::recovery_context(failure, &capability_evidence, &evidence);
            let recovery_note = if failure.starts_with("worker-reported blocker") {
                prompts::RECOVERY_BLOCKER_NOTE
            } else {
                ""
            };
            let mut verdict = self
                .review_verdict_as(
                    task,
                    &prompts::recovery_review(recovery_note, &failure_context),
                    reviewer,
                    routing::CallPurpose::Review,
                )
                .await?;
            let reassignment = match verdict.reassign_to.as_deref() {
                Some(id) => match id.parse::<AgentId>() {
                    Ok(id) if owner_options.iter().any(|owner| owner.id == id) => Some(id),
                    _ => {
                        verdict.approve = false;
                        verdict.reason = format!(
                            "Invalid recovery assignment {id:?}; choose the current owner, the reporting lead, or one of the listed enabled direct reports."
                        );
                        None
                    }
                },
                None => None,
            };
            let owned_paths = match verdict.owned_paths.as_deref() {
                Some(_) if task.work.is_none() => {
                    verdict.approve = false;
                    verdict.reason =
                        "Recovery scope cannot change because this task has no workspace work contract."
                            .into();
                    None
                }
                Some(paths) => match validate_recovery_paths(paths) {
                    Ok(paths) => Some(paths),
                    Err(reason) => {
                        verdict.approve = false;
                        verdict.reason = reason;
                        None
                    }
                },
                None => None,
            };
            if verdict.reassign_to.is_some() && reassignment.is_none() {
                verdict.approve = false;
            }
            // A valid structured reassignment is an actionable recovery plan.
            // Some providers phrase their rationale as a rejection even when
            // they populate reassign_to; honor the bounded owner selection
            // instead of leaving a recoverable task blocked indefinitely.
            if reassignment.is_some() {
                verdict.approve = true;
            }
            if verdict.transient || !verdict.approve {
                self.record(
                    Some(task.id),
                    CanonicalEventKind::LeadReviewFinished {
                        lead: reviewer,
                        approval_id: None,
                        approved: false,
                        reason: verdict.reason,
                    },
                )
                .await?;
                continue;
            }
            // Record the approval first: it answers this request, so it
            // must not land inside the repaired attempt where it would
            // later pass for the review of a different blocker.
            self.record(
                Some(task.id),
                CanonicalEventKind::LeadReviewFinished {
                    lead: reviewer,
                    approval_id: None,
                    approved: true,
                    reason: verdict.reason.clone(),
                },
            )
            .await?;
            self.schedule_repair(task, &verdict.reason, reassignment, owned_paths)
                .await?;
        }
        Ok(())
    }

    async fn resume_evidence_revision(
        &self,
        task: &Task,
        approval: &Approval,
        feedback: &str,
    ) -> Result<(), EngineError> {
        let Some(current) = self.repo.task(task.id).await? else {
            return Err(EngineError::TaskNotFound);
        };
        if current.status != TaskStatus::Blocked || approval.action != "task.complete" {
            return Ok(());
        }
        let events = self.session_log().await?;
        if Box::pin(self.exhaust_spent_budgets(&current, &events)).await? {
            return Ok(());
        }
        self.publish_artifact(Artifact {
            id: ArtifactId::new(),
            producer: task.id,
            kind: "workflow_feedback".into(),
            location: "task.complete.evidence".into(),
            digest: String::new(),
            preview: format!(
                "The completion report was denied for missing evidence only. Address this reviewer feedback in the current task attempt, then submit completion evidence again:\n{}",
                feedback.chars().take(4_000).collect::<String>()
            ),
        })
        .await?;
        let attempt = next_work_retry_attempt(&self.session_log().await?, task.id);
        self.record(
            Some(task.id),
            CanonicalEventKind::WorkRetrying {
                attempt,
                owner: task.owner,
            },
        )
        .await?;
        self.transition(task.id, TaskStatus::Ready).await?;
        self.events
            .send(EngineEvent::TaskUpdated(Box::new(
                self.repo
                    .task(task.id)
                    .await?
                    .ok_or(EngineError::TaskNotFound)?,
            )))
            .await
            .map_err(|_| EngineError::ChannelClosed)?;
        Ok(())
    }

    pub(super) async fn schedule_repair(
        &self,
        task: &Task,
        guidance: &str,
        new_owner: Option<AgentId>,
        owned_paths: Option<Vec<PathBuf>>,
    ) -> Result<(), EngineError> {
        let _approval_guard = self.approval_lock.lock().await;
        if self.session_log().await?.iter().any(|event| {
            event.task_id == Some(task.id)
                && matches!(event.kind, CanonicalEventKind::TaskCancelled)
        }) {
            return Ok(());
        }
        let Some(mut current) = self.repo.task(task.id).await? else {
            return Err(EngineError::TaskNotFound);
        };
        if !matches!(current.status, TaskStatus::Blocked | TaskStatus::Failed) {
            return Ok(());
        }
        let events = self.session_log().await?;
        let attempt = next_work_retry_attempt(&events, task.id);
        let old_owner = current.owner;
        if let Some(new_owner) = new_owner {
            current.owner = new_owner;
        }
        let scope_note = owned_paths.as_ref().map(|paths| {
            if paths.is_empty() {
                "all workspace paths".to_owned()
            } else {
                paths
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        });
        if let (Some(work), Some(owned_paths)) = (&mut current.work, owned_paths) {
            work.owned_paths = owned_paths;
        }
        self.repo.save_task(current.clone()).await?;
        self.publish_artifact(Artifact {
            id: ArtifactId::new(),
            producer: task.id,
            kind: "workflow_feedback".into(),
            location: "automatic-repair".into(),
            digest: String::new(),
            preview: format!(
                "Automatic repair attempt {attempt}. Address the latest review or recovery feedback while continuing the original task:\n{}",
                guidance.chars().take(4_000).collect::<String>()
            ),
        })
        .await?;
        self.record(
            Some(task.id),
            CanonicalEventKind::WorkRetrying {
                attempt,
                owner: current.owner,
            },
        )
        .await?;
        if current.owner != old_owner || scope_note.is_some() {
            self.publish_artifact(Artifact {
                id: ArtifactId::new(),
                producer: task.id,
                kind: "workflow_feedback".into(),
                location: "recovery.reassignment".into(),
                digest: String::new(),
                preview: format!(
                    "The reporting lead recovered this task for agent {} (previous owner: {}). {} Continue the original acceptance criteria from the existing workspace and artifacts.",
                    current.owner,
                    old_owner,
                    scope_note.map_or_else(
                        || "The existing owned paths were preserved.".to_owned(),
                        |paths| format!("The task scope is now: {paths}.")
                    )
                ),
            })
            .await?;
        }
        self.transition(task.id, TaskStatus::Ready).await?;
        Ok(())
    }

    async fn recovery_owners(&self, reviewer: AgentId) -> Result<Vec<AgentProfile>, EngineError> {
        let lead = self
            .repo
            .agent(reviewer)
            .await?
            .ok_or(EngineError::TaskNotFound)?;
        let mut owners = vec![lead.clone()];
        owners.extend(
            self.enabled_delegation_targets(&lead.allowed_targets)
                .await?,
        );
        owners.sort_by(|left, right| left.name.cmp(&right.name));
        owners.dedup_by_key(|owner| owner.id);
        Ok(owners)
    }

    async fn repeats_rejected_proposal(
        &self,
        task: &Task,
        approval: &Approval,
    ) -> Result<bool, EngineError> {
        let tasks = self.session_tasks().await?;
        let approvals = self.session_approvals().await?;
        let artifacts = self.session_artifacts().await?;
        let events = self.session_log().await?;
        fn arguments(json: &str) -> Result<serde_json::Value, serde_json::Error> {
            let mut value: serde_json::Value = serde_json::from_str(json)?;
            if let Some(object) = value.as_object_mut() {
                object.remove("artifact_id"); // Engine correlation, not a change to the action.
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
        let proposed = arguments(&approval.reason)?;
        let mut previous = Some(task.id);
        for _ in 0..tasks.len() {
            let Some(id) = previous else {
                break;
            };
            for denied in approvals.iter().filter(|candidate| {
                candidate.task_id == id
                    && candidate.action == approval.action
                    && candidate.decision == ApprovalDecision::Denied
                    && !denied_by_interruption(candidate.id, &events)
            }) {
                if arguments(&denied.reason)? == proposed {
                    // New artifacts can only reopen an identical action when
                    // the reviewer explicitly marked its finding evidence-only.
                    // This prevents unrelated retry evidence from reopening a
                    // safety or scope rejection.
                    let evidence_only = events.iter().any(|event| {
                        event.task_id == Some(id)
                            && matches!(
                                &event.kind,
                                CanonicalEventKind::RevisionRequested {
                                    approval_id,
                                    feedback,
                                } if *approval_id == denied.id
                                    && feedback.starts_with("EVIDENCE_ONLY:")
                            )
                    });
                    return Ok(!evidence_only
                        || !has_new_review_evidence(&artifacts, &events, task.id, id, denied.id));
                }
            }
            previous = tasks
                .iter()
                .find(|task| task.id == id)
                .and_then(|task| task.retry_of);
        }
        Ok(false)
    }

    async fn review_verdict_as(
        &self,
        task: &Task,
        context: &str,
        reviewer: AgentId,
        purpose: routing::CallPurpose,
    ) -> Result<Verdict, EngineError> {
        match self
            .request_review_verdict(task, context, reviewer, purpose)
            .await
        {
            Ok(verdict) => Ok(verdict),
            Err(error @ (EngineError::Repository(_) | EngineError::ChannelClosed)) => Err(error),
            Err(error) => {
                let reason = format!(
                    "Reporting-agent review unavailable: {error}. No action was authorized."
                );
                self.record(
                    Some(task.id),
                    CanonicalEventKind::ApplicationIssue(reason.clone()),
                )
                .await?;
                Ok(Verdict {
                    approve: false,
                    reason,
                    reassign_to: None,
                    owned_paths: None,
                    validated: false,
                    transient: true,
                })
            }
        }
    }

    async fn request_review_verdict(
        &self,
        task: &Task,
        context: &str,
        reviewer: AgentId,
        purpose: routing::CallPurpose,
    ) -> Result<Verdict, EngineError> {
        let lead_id = reviewer;
        let lead = self
            .repo
            .agent(lead_id)
            .await?
            .ok_or(EngineError::TaskNotFound)?;
        let recovery_owners = self.recovery_owners(lead_id).await?;
        let recovery_owner_ids = recovery_owners
            .iter()
            .map(|owner| owner.id.to_string())
            .collect::<Vec<_>>();
        let (provider_route, model) = self.call_route(purpose, &lead, false);
        let provider = self
            .providers
            .get(&provider_route)
            .ok_or_else(|| EngineError::ProviderRouteNotFound(provider_route.clone()))?;
        let tasks = self.session_tasks().await?;
        let mut billing_task = Some(task);
        for _ in 0..tasks.len() {
            if billing_task.is_none_or(|task| task.owner == lead_id) {
                break;
            }
            billing_task = billing_task
                .and_then(|task| task.parent)
                .and_then(|id| tasks.iter().find(|task| task.id == id));
        }
        let billing_task = billing_task
            .filter(|task| task.owner == lead_id)
            .map(|task| task.id);
        if !lead.enabled || !(1..=MAX_OUTPUT_TOKENS).contains(&lead.max_output_tokens) {
            return Err(EngineError::InvalidOutputTokenLimit(lead.max_output_tokens));
        }
        let cancel = CancellationToken::new();
        self.cancellations
            .lock()
            .await
            .insert(task.id, cancel.clone());
        let request_model = model.clone();
        let request = CanonicalRequest {
            task_id: task.id,
            model,
            max_output_tokens: Some(lead.max_output_tokens.min(4096)),
            messages: vec![
                CanonicalMessage { id: MessageId::new(), role: MessageRole::System, content: REVIEW_POLICY.into() },
                CanonicalMessage { id: MessageId::new(), role: MessageRole::User, content: prompts::review_user_message(&task.objective, &task.acceptance_criteria.join("\n"), context, &self.work_context(task).await?) },
            ],
            tools: vec![ToolDefinition { name: "workflow.decide".into(), description: tool_descriptions::WORKFLOW_DECIDE.into(), input_schema: serde_json::json!({"type":"object","properties":{"approve":{"type":"boolean"},"reason":{"type":"string"},"reassign_to":{"type":"string","enum":recovery_owner_ids},"owned_paths":{"type":"array","items":{"type":"string"}}},"required":["approve","reason"],"additionalProperties":false}).to_string() }],
            tool_choice: ToolChoice::Specific(vec!["workflow.decide".into()]),
        };
        let request_chars = ledger::request_chars(&request);
        let response = collect_response_with_preview(
            provider.as_ref(),
            request,
            cancel.clone(),
            std::time::Duration::from_secs(
                task.limits.max_duration_seconds.min(REVIEW_TIMEOUT_SECONDS),
            ),
            None,
        )
        .await;
        self.cancellations.lock().await.remove(&task.id);
        if matches!(&response, Err(error) if error.kind == ProviderErrorKind::Timeout) {
            let reason = format!(
                "{TEMPORARY_REVIEW_PREFIX}: review exceeded {REVIEW_TIMEOUT_SECONDS} seconds. The proposal remains pending; automatic review will retry."
            );
            self.record(
                Some(task.id),
                CanonicalEventKind::ApplicationIssue(reason.clone()),
            )
            .await?;
            return Ok(Verdict {
                approve: false,
                reason,
                reassign_to: None,
                owned_paths: None,
                validated: false,
                transient: true,
            });
        }
        if cancel.is_cancelled()
            || matches!(&response, Err(error) if error.kind == ProviderErrorKind::Cancelled)
        {
            return Ok(Verdict {
                approve: false,
                reason: "Reporting-agent review cancelled; no action was authorized.".into(),
                reassign_to: None,
                owned_paths: None,
                validated: false,
                transient: false,
            });
        }
        if let Ok(events) = &response {
            Box::pin(self.record_model_call(
                ledger::ModelCall {
                    item: task,
                    role: &lead.role,
                    category: TokenCategory::Review,
                    model: &request_model,
                    request_chars,
                    usage_task: billing_task,
                },
                events,
            ))
            .await?;
        }
        let response = match response {
            Ok(response) if !cancel.is_cancelled() => response,
            outcome => {
                let reason = match outcome {
                    Err(error) => {
                        tracing::warn!(task_id = %task.id, reviewer = %lead_id, kind = ?error.kind, retryable = error.retryable, "reporting-agent provider request failed");
                        format!(
                            "Reporting-agent review unavailable ({:?}). No action was authorized. Check provider settings; InvalidResponse alone does not establish a token problem.",
                            error.kind
                        )
                    }
                    _ => "Reporting-agent review cancelled; no action was authorized.".into(),
                };
                self.record(
                    Some(task.id),
                    CanonicalEventKind::ApplicationIssue(reason.clone()),
                )
                .await?;
                return Ok(Verdict {
                    approve: false,
                    reason: format!("{TEMPORARY_REVIEW_PREFIX}: {reason}"),
                    reassign_to: None,
                    owned_paths: None,
                    validated: false,
                    transient: true,
                });
            }
        };
        let mut verdicts = Vec::new();
        for event in response {
            match event {
                ProviderEvent::ToolRequest(call) if call.name == "workflow.decide" => {
                    if let Ok(verdict) = serde_json::from_str::<Verdict>(&call.arguments_json) {
                        verdicts.push(verdict);
                    } else {
                        return Ok(invalid_verdict());
                    }
                }
                ProviderEvent::ToolRequest(_) => return Ok(invalid_verdict()),
                _ => {}
            }
        }
        if verdicts.len() != 1 {
            return Ok(invalid_verdict());
        }
        let mut verdict = verdicts.remove(0);
        if verdict.reason.trim().is_empty() || verdict.reason.len() > 8000 {
            return Ok(invalid_verdict());
        }
        verdict.validated = true;
        Ok(verdict)
    }

    pub(super) async fn route_work_error(
        &self,
        id: TaskId,
        error: &EngineError,
    ) -> Result<bool, EngineError> {
        // A requested test command that is not installed is a task blocker,
        // not an application failure. The lead can choose another check or
        // delegate verification to an agent with a usable toolchain.
        let missing_test_program = matches!(
            error,
            EngineError::Executor(ExecutorError::Io(source))
                if source.kind() == std::io::ErrorKind::NotFound
        );
        let recoverable = matches!(
            error,
            EngineError::Tool(
                ToolError::OutsideWorkspace
                    | ToolError::PathIo { .. }
                    | ToolError::Io(_)
                    | ToolError::PatchConflict
            ) | EngineError::InvalidToolArguments(_)
                | EngineError::Executor(ExecutorError::InvalidInvocation(_))
                | EngineError::VerificationFailed { .. }
                | EngineError::Provider(ProviderError {
                    kind: ProviderErrorKind::InvalidResponse,
                    ..
                })
        ) || missing_test_program;
        let diagnosable = matches!(
            error,
            EngineError::Tool(_)
                | EngineError::InvalidDelegationPlan(_)
                | EngineError::TeamLeadRequired
                | EngineError::Executor(ExecutorError::Denied | ExecutorError::OutsideWorkspace)
        ) || missing_test_program;
        let recovery_review = self.automatic_review && (recoverable || diagnosable);
        if recovery_review {
            let reason = match error {
                EngineError::Tool(ToolError::PathIo { path, source }) => {
                    format!("Could not prepare/write {}: {source}", path.display())
                }
                _ => error.to_string(),
            };
            self.record(
                Some(id),
                CanonicalEventKind::WorkRecoveryRequested { reason },
            )
            .await?;
        } else if matches!(
            error,
            EngineError::Provider(_)
                | EngineError::ContinuationLimit
                | EngineError::ProviderRouteNotFound(_)
                | EngineError::InvalidOutputTokenLimit(_)
                | EngineError::Executor(ExecutorError::Io(_) | ExecutorError::Timeout)
        ) {
            self.record(Some(id), CanonicalEventKind::ApplicationIssue(format!("{error}. Check provider login, availability, and application limits; no automatic permission or token increase was made."))).await?;
        }
        Ok(recovery_review)
    }
}

fn has_new_review_evidence(
    artifacts: &[Artifact],
    events: &[CanonicalEvent],
    current_attempt: TaskId,
    denied_attempt: TaskId,
    denied_approval: ApprovalId,
) -> bool {
    let is_review_evidence =
        |artifact: &&Artifact| matches!(artifact.kind.as_str(), "file_read" | "test_report");
    if current_attempt == denied_attempt {
        let denied_at = events.iter().find_map(|event| {
            (event.task_id == Some(denied_attempt)
                && matches!(
                    event.kind,
                    CanonicalEventKind::ApprovalDecided {
                        approval_id,
                        decision: ApprovalDecision::Denied
                    } if approval_id == denied_approval
                ))
            .then_some(event.created_at)
        });
        let Some(denied_at) = denied_at else {
            return false;
        };
        let newer_artifacts = events
            .iter()
            .filter(|event| event.created_at > denied_at)
            .filter_map(|event| match event.kind {
                CanonicalEventKind::ArtifactPublished { artifact_id, .. } => Some(artifact_id),
                _ => None,
            })
            .collect::<HashSet<_>>();
        return artifacts.iter().any(|artifact| {
            artifact.producer == current_attempt
                && matches!(artifact.kind.as_str(), "file_read" | "test_report")
                && newer_artifacts.contains(&artifact.id)
        });
    }
    let prior = artifacts
        .iter()
        .filter(|artifact| artifact.producer == denied_attempt)
        .filter(is_review_evidence)
        .collect::<Vec<_>>();

    artifacts
        .iter()
        .filter(|artifact| artifact.producer == current_attempt)
        .filter(is_review_evidence)
        .any(|current| {
            !prior.iter().any(|previous| {
                current.kind == previous.kind
                    && current.location == previous.location
                    && current.digest == previous.digest
                    && current.preview == previous.preview
            })
        })
}

fn children_have_settled_attempts(task_id: TaskId, tasks: &[Task]) -> bool {
    tasks
        .iter()
        .filter(|task| task.parent == Some(task_id))
        .all(|child| {
            latest_attempt(tasks, child.id).is_some_and(|latest| {
                !matches!(
                    latest.status,
                    TaskStatus::Queued
                        | TaskStatus::Ready
                        | TaskStatus::Running
                        | TaskStatus::WaitingApproval
                        | TaskStatus::WaitingMessage
                )
            })
        })
}

fn next_work_retry_attempt(events: &[CanonicalEvent], task_id: TaskId) -> u32 {
    events
        .iter()
        .filter(|event| {
            event.task_id == Some(task_id)
                && matches!(event.kind, CanonicalEventKind::WorkRetrying { .. })
        })
        .count()
        .saturating_add(1)
        .min(u32::MAX as usize) as u32
}

fn invalid_verdict() -> Verdict {
    Verdict {
        approve: false,
        reassign_to: None,
        owned_paths: None,
        validated: false,
        reason: format!(
            "{TEMPORARY_REVIEW_PREFIX}: invalid review response; the proposal remains pending and will be reviewed again."
        ),
        transient: true,
    }
}

fn validate_recovery_paths(paths: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut validated = Vec::with_capacity(paths.len());
    for path in paths {
        let path = PathBuf::from(path);
        if path.as_os_str().is_empty()
            || path.is_absolute()
            || path.components().any(|component| {
                !matches!(component, std::path::Component::Normal(_))
                    || matches!(component, std::path::Component::Normal(name)
                        if [".voff", ".ssh", ".aws", ".codex", ".claude"]
                            .iter()
                            .any(|denied| name == std::ffi::OsStr::new(denied)))
            })
        {
            return Err(
                "Recovery scope rejected: owned_paths must contain only safe workspace-relative paths."
                    .into(),
            );
        }
        validated.push(path);
    }
    Ok(validated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voff_storage::InMemoryRepository;
    #[test]
    fn review_policy_allows_app_config_but_not_security_changes() {
        assert!(REVIEW_POLICY.contains("Vite proxies"));
        assert!(REVIEW_POLICY.contains("may create or edit application config"));
        assert!(REVIEW_POLICY.contains(
            "not permission to change Voff configuration, credentials, or security controls"
        ));
        assert!(REVIEW_POLICY.contains("inspect the exact executable, every argv item"));
        assert!(REVIEW_POLICY.contains("Reject shell execution"));
        assert!(REVIEW_POLICY.contains("command names are not pre-approved"));
        assert!(REVIEW_POLICY.contains("bounded local workspace command"));
        assert!(REVIEW_POLICY.contains("EVIDENCE_ONLY:"));
        assert!(REVIEW_POLICY.contains("never authorizes the action by itself"));
    }

    #[tokio::test]
    async fn review_follows_task_parent_and_rejects_missing_parent() {
        let repo = Arc::new(InMemoryRepository::default());
        let lead = AgentId::new();
        let manager = AgentId::new();
        let (tx, _rx) = mpsc::channel(8);
        let engine = Engine::new(
            repo.clone(),
            Arc::new(MockProvider::success("unused")),
            SessionId::new(),
            tx,
        )
        .with_team_lead(lead);
        let root = Task::root(lead, "root", vec![], TaskLimits::default());
        repo.save_task(root.clone()).await.unwrap();
        let mut child = Task::root(manager, "child", vec![], TaskLimits::default());
        child.parent = Some(root.id);
        repo.save_task(child.clone()).await.unwrap();
        let mut grandchild =
            Task::root(AgentId::new(), "grandchild", vec![], TaskLimits::default());
        grandchild.parent = Some(child.id);
        assert_eq!(engine.reporting_reviewer(&root).await.unwrap(), lead);
        assert_eq!(engine.reporting_reviewer(&child).await.unwrap(), lead);
        assert_eq!(
            engine.reporting_reviewer(&grandchild).await.unwrap(),
            manager
        );
        assert_eq!(
            engine
                .approval_reviewer(&grandchild, "file.patch")
                .await
                .unwrap(),
            manager
        );
        assert_eq!(
            engine
                .approval_reviewer(&grandchild, "process.test")
                .await
                .unwrap(),
            lead
        );
        grandchild.parent = Some(TaskId::new());
        assert!(matches!(
            engine.reporting_reviewer(&grandchild).await,
            Err(EngineError::TaskNotFound)
        ));
    }
}
