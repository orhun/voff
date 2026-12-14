//! Engine-owned supervisor: keeps work moving without user actions.
//!
//! The scheduler used to run only when the user acted in the TUI, so a
//! review that failed temporarily, a recovery that became due or a task that
//! became ready stalled until the next keypress. The supervisor drains the
//! same coordinator and scheduler passes on every recorded event and at
//! least every [`DEFAULT_HEARTBEAT_PERIOD`].
use super::*;
use std::time::Duration;

/// Prefix of the warning recorded when a model turn interrupted by a
/// restart is run again.
pub const INTERRUPTED_TURN_PREFIX: &str = "interrupted turn";

/// Return model turns left Running by a previous process to Ready, so they
/// run again from the beginning. Call it when a session is opened, before
/// any engine drives it.
///
/// A turn's side effects only happen through approved actions, each of
/// which first leaves the task WaitingApproval, so an interrupted turn has
/// applied nothing of its own and is safe to redo; anything it proposes again
/// is reviewed again. A Running task with delegated children is a parent
/// waiting for them, not a turn in flight, and is left to the scheduler.
pub async fn recover_interrupted_turns<R: Repository + ?Sized>(
    repo: &R,
    session: SessionId,
) -> Result<Vec<TaskId>, EngineError> {
    let session_tasks = repo
        .events(session)
        .await?
        .into_iter()
        .filter_map(|event| event.task_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let tasks = repo.tasks_by_ids(&session_tasks).await?;
    let mut recovered = Vec::new();
    for task in tasks.iter().filter(|task| {
        task.status == TaskStatus::Running
            && !tasks.iter().any(|child| child.parent == Some(task.id))
    }) {
        repo.append_event(CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: Some(task.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::ProviderWarning(format!(
                "{INTERRUPTED_TURN_PREFIX}: Voff stopped during this task's model turn. The turn runs again from the beginning; nothing it proposed ran without approval."
            )),
        })
        .await?;
        let transition = CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: Some(task.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TaskTransition {
                from: TaskStatus::Running,
                to: TaskStatus::Ready,
            },
        };
        repo.transition_task_with_event(task.id, TaskStatus::Ready, transition)
            .await?;
        recovered.push(task.id);
    }
    Ok(recovered)
}

/// Longest pause between two supervisor passes when nothing happens.
pub const DEFAULT_HEARTBEAT_PERIOD: Duration = Duration::from_secs(3);
/// Shortest pause, so a misconfigured period cannot spin.
const MIN_HEARTBEAT_PERIOD: Duration = Duration::from_millis(20);
/// One turn records a burst of events; one pass handles all of them.
const ACTIVITY_DEBOUNCE: Duration = Duration::from_millis(50);

impl<R: Repository + 'static> Engine<R> {
    /// Run the supervisor until `cancel` fires. Returns None when automatic
    /// review is off (the user drives every step) or a supervisor already
    /// runs for this engine.
    pub fn spawn_heartbeat(
        self: &Arc<Self>,
        max_parallel: usize,
        cancel: CancellationToken,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if !self.automatic_review
            || self
                .heartbeat_active
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return None;
        }
        let engine = Arc::clone(self);
        // A due review is found within one retry delay, and stalled work
        // within one period, even when nothing else happens.
        let period = self
            .heartbeat_period
            .min(self.review_retry_delay)
            .max(MIN_HEARTBEAT_PERIOD);
        Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(period) => {}
                    () = engine.activity.notified() => {
                        tokio::select! {
                            () = cancel.cancelled() => break,
                            () = tokio::time::sleep(ACTIVITY_DEBOUNCE) => {}
                        }
                    }
                }
                if engine.heartbeat_tick(max_parallel).await.is_err() {
                    // Failures are recorded as task events; never log payloads.
                    tracing::warn!(session_id = %engine.session, "background workflow pass failed");
                }
            }
            engine
                .heartbeat_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }))
    }

    /// One bounded supervisor pass. It is skipped while another driver holds
    /// the workflow, so two drivers never run at once. True if it ran.
    pub async fn heartbeat_tick(
        self: &Arc<Self>,
        max_parallel: usize,
    ) -> Result<bool, EngineError> {
        let Ok(_workflow_guard) = self.workflow_lock.try_lock() else {
            return Ok(false);
        };
        if !self.has_background_work().await? {
            return Ok(false);
        }
        self.drive_until_idle(max_parallel).await?;
        Ok(true)
    }

    /// Whether a supervisor pass could change anything: a pending action to
    /// review, work to start, or a recovery to review or repair.
    pub async fn has_background_work(&self) -> Result<bool, EngineError> {
        if !self.automatic_review {
            return Ok(false);
        }
        let session_tasks = self.session_task_ids().await?;
        let tasks = self
            .session_tasks()
            .await?
            .into_iter()
            .filter(|task| session_tasks.contains(&task.id))
            .collect::<Vec<_>>();
        let events = self.session_log().await?;
        for approval in self.session_approvals().await?.iter().filter(|approval| {
            approval.decision == ApprovalDecision::Pending
                && approval.action != "provider.continue"
                && tasks.iter().any(|task| {
                    task.id == approval.task_id && task.status == TaskStatus::WaitingApproval
                })
        }) {
            // An approval only a person can give is work for the
            // supervisor until it has been announced, not after.
            let announced = events
                .iter()
                .rev()
                .find(|event| event.task_id == Some(approval.task_id))
                .is_some_and(|event| {
                    matches!(event.kind, CanonicalEventKind::AwaitingHumanDecision { .. })
                });
            if !announced || self.approval_route(approval).await.0 != policy::Route::Person {
                return Ok(true);
            }
        }
        let dependencies = self.session_dependencies().await?;
        let startable = |task: &Task| {
            !tasks.iter().any(|retry| retry.retry_of == Some(task.id))
                && parent_allows_scheduling(task, &tasks)
                && match task.status {
                    TaskStatus::Ready => true,
                    TaskStatus::Queued => dependencies
                        .iter()
                        .filter(|dependency| dependency.task_id == task.id)
                        .all(|dependency| {
                            latest_attempt(&tasks, dependency.depends_on).is_some_and(
                                |prerequisite| prerequisite.status == TaskStatus::Completed,
                            )
                        }),
                    _ => false,
                }
        };
        if tasks.iter().any(startable) || self.has_message_work(&tasks, &events).await? {
            return Ok(true);
        }
        Ok(tasks.iter().any(|task| {
            coordination::recovery_pending(task, &tasks, &events)
                || coordination::resumable_dependency_failure(task, &tasks, &dependencies, &events)
                || coordination::child_completed_since_decision(task, &tasks, &events).is_some()
                || waiting::unannounced_human_wait(task, &tasks, &dependencies, &events).is_some()
        }))
    }
}
