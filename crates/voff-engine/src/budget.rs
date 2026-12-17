//! Per-task budgets for automatic work. A task that spends its automatic
//! repairs or its model turns fails and is escalated, so no failure can make
//! the engine repair or re-run the same task without end (audit EXP-3,
//! EXP-8).
use super::*;

/// Automatic repairs one task may receive.
pub const DEFAULT_MAX_REPAIRS: u32 = 3;
/// Model turns one task may use, across its automatic repairs.
pub const DEFAULT_MAX_TURNS: u32 = 40;
pub const REPAIR_BUDGET_PREFIX: &str = "repair budget exhausted";
pub const TURN_BUDGET_PREFIX: &str = "turn budget exhausted";

/// Automatic repairs this task has received.
pub(super) fn repairs_used(events: &[CanonicalEvent], task: TaskId) -> u32 {
    let repairs = events
        .iter()
        .filter(|event| {
            event.task_id == Some(task)
                && matches!(event.kind, CanonicalEventKind::WorkRetrying { .. })
        })
        .count();
    u32::try_from(repairs).unwrap_or(u32::MAX)
}

/// Model turns this task has started.
pub(super) fn turns_used(events: &[CanonicalEvent], task: TaskId) -> u32 {
    let turns = events
        .iter()
        .filter(|event| {
            event.task_id == Some(task) && matches!(event.kind, CanonicalEventKind::ProviderStarted)
        })
        .count();
    u32::try_from(turns).unwrap_or(u32::MAX)
}

/// Whether automatic work on this task was stopped and handed upwards.
/// Nothing automatic happens to it afterwards.
pub(super) fn escalated(task: TaskId, events: &[CanonicalEvent]) -> bool {
    events.iter().any(|event| {
        event.task_id == Some(task) && matches!(event.kind, CanonicalEventKind::Escalated { .. })
    })
}

impl<R: Repository + 'static> Engine<R> {
    /// Automatic repairs one task may receive (default 3).
    #[must_use]
    pub fn with_max_repairs(mut self, repairs: u32) -> Self {
        self.max_repairs = repairs;
        self
    }

    /// Model turns one task may use (default 40).
    #[must_use]
    pub fn with_max_turns(mut self, turns: u32) -> Self {
        self.max_turns = turns;
        self
    }

    /// Stop automatic work on a task: it fails, any pending proposal is
    /// closed without running, and the escalation is recorded for the
    /// reporting lead (through the parent's checkpoint) and the user.
    pub(super) async fn fail_and_escalate(
        &self,
        task: TaskId,
        reason: String,
    ) -> Result<(), EngineError> {
        Box::pin(self.record(Some(task), CanonicalEventKind::Escalated { reason })).await?;
        Box::pin(self.close_pending_approvals(task)).await?;
        Box::pin(self.transition(task, TaskStatus::Failed)).await?;
        Ok(())
    }

    /// Climb the escalation ladder if the repairs of the task's current step
    /// (`events` start at that step) are spent; true if so. Called before any
    /// review is spent on a repair that could not be scheduled.
    pub(super) async fn exhaust_spent_repairs(
        &self,
        task: &Task,
        events: &[CanonicalEvent],
    ) -> Result<bool, EngineError> {
        let used = repairs_used(events, task.id);
        if used < self.max_repairs {
            return Ok(false);
        }
        // The next escalation step, or a person once they are spent.
        Box::pin(self.climb_ladder(
            task,
            format!(
                "{REPAIR_BUDGET_PREFIX}: {used} of {} automatic repairs used; the task failed and is escalated to the reporting lead",
                self.max_repairs
            ),
        ))
        .await?;
        Ok(true)
    }

    /// Fail and escalate the task if its model turns are spent; true if so.
    pub(super) async fn exhaust_spent_turns(
        &self,
        task: TaskId,
        events: &[CanonicalEvent],
    ) -> Result<bool, EngineError> {
        let used = turns_used(events, task);
        if used < self.max_turns {
            return Ok(false);
        }
        self.fail_and_escalate(
            task,
            format!(
                "{TURN_BUDGET_PREFIX}: {used} of {} model turns used; the task failed and is escalated to the reporting lead",
                self.max_turns
            ),
        )
        .await?;
        Ok(true)
    }
}
