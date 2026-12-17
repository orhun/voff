//! Visible waiting: when nothing automatic can move a task any further, the
//! engine records [`CanonicalEventKind::AwaitingHumanDecision`] once, so a
//! stop that needs a person is never silent.
use super::*;

/// Why the task waits for a person, if nothing automatic can move it: no
/// recovery, repair, dependency resume or parent wake is left, and none of
/// its delegated children is still working.
pub(super) fn human_wait_reason(
    task: &Task,
    tasks: &[Task],
    dependencies: &[TaskDependency],
    events: &[CanonicalEvent],
) -> Option<String> {
    if tasks.iter().any(|retry| retry.retry_of == Some(task.id))
        || events.iter().any(|event| {
            event.task_id == Some(task.id)
                && matches!(event.kind, CanonicalEventKind::TaskCancelled)
        })
    {
        return None;
    }
    let stopped_prerequisite = |task: &Task| {
        dependencies
            .iter()
            .filter(|dependency| dependency.task_id == task.id)
            .filter_map(|dependency| latest_attempt(tasks, dependency.depends_on))
            .find(|prerequisite| coordination::settled_unsuccessfully(prerequisite, tasks, events))
    };
    match task.status {
        TaskStatus::Queued => stopped_prerequisite(task).map(|prerequisite| {
            format!(
                "waiting for prerequisite \"{}\", which stopped without success",
                first_line(&prerequisite.objective)
            )
        }),
        TaskStatus::Blocked | TaskStatus::Failed => {
            if coordination::recovery_pending(task, tasks, events)
                || coordination::resumable_dependency_failure(task, tasks, dependencies, events)
                || coordination::child_completed_since_decision(task, tasks, events).is_some()
            {
                return None;
            }
            // A child that is still working (or about to) may yet change
            // the parent's situation; one that waits on a stopped
            // prerequisite will not.
            let children_stopped = tasks
                .iter()
                .filter(|child| child.parent == Some(task.id))
                .filter_map(|child| latest_attempt(tasks, child.id))
                .all(|child| match child.status {
                    TaskStatus::Queued => stopped_prerequisite(child).is_some(),
                    TaskStatus::Ready
                    | TaskStatus::Running
                    | TaskStatus::WaitingApproval
                    | TaskStatus::WaitingMessage => false,
                    _ => true,
                });
            children_stopped.then(|| stop_reason(task.id, events))
        }
        _ => None,
    }
}

/// The human wait not yet announced since the task's last event.
pub(super) fn unannounced_human_wait(
    task: &Task,
    tasks: &[Task],
    dependencies: &[TaskDependency],
    events: &[CanonicalEvent],
) -> Option<String> {
    let announced = events
        .iter()
        .rev()
        .find(|event| event.task_id == Some(task.id))
        .is_some_and(|event| {
            matches!(event.kind, CanonicalEventKind::AwaitingHumanDecision { .. })
        });
    if announced {
        return None;
    }
    human_wait_reason(task, tasks, dependencies, events)
}

/// The latest recorded cause of the stop, in words a person can act on.
fn stop_reason(task: TaskId, events: &[CanonicalEvent]) -> String {
    events
        .iter()
        .rev()
        .filter(|event| event.task_id == Some(task))
        .find_map(|event| match &event.kind {
            CanonicalEventKind::Escalated { reason } => {
                Some(format!("automatic work stopped: {reason}"))
            }
            CanonicalEventKind::LeadReviewFinished {
                approval_id: None,
                approved: false,
                reason,
                ..
            } => Some(format!("recovery was rejected: {reason}")),
            CanonicalEventKind::WorkRecoveryRequested { reason } => Some(reason.clone()),
            CanonicalEventKind::ProviderFailed(error) => Some(format!("provider failed: {error}")),
            CanonicalEventKind::RevisionStopped(reason) => Some(reason.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "automatic work cannot continue".into())
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

impl<R: Repository + 'static> Engine<R> {
    /// Record each task that has just come to a stop only a person can
    /// resolve.
    pub(super) async fn announce_human_waits(&self) -> Result<(), EngineError> {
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
        let dependencies = self.session_dependencies().await?;
        let events = self.session_log().await?;
        for task in &tasks {
            if let Some(reason) = unannounced_human_wait(task, &tasks, &dependencies, &events) {
                Box::pin(self.record(
                    Some(task.id),
                    CanonicalEventKind::AwaitingHumanDecision { reason },
                ))
                .await?;
            }
        }
        Ok(())
    }
}
