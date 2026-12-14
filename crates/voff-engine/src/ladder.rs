//! The escalation ladder (Phase 4), extending Phase 0's budgets. An item
//! that keeps failing climbs one step each time the automatic repairs or
//! the progress of its current step are spent:
//!
//! 1. retry with the same worker, within the repair budget (Phase 0);
//! 2. the same worker on the strong model tier;
//! 3. another capable agent, in a new session that starts from a short
//!    handoff summary instead of the transcript;
//! 4. the Planner re-plans it: split it or withdraw it with a reason;
//! 5. a person decides (the item fails and is escalated, as in Phase 0).
//!
//! Each step is taken once, in order; a step that cannot apply (no
//! stronger tier configured, no other capable agent) is recorded as
//! skipped. Each step starts with fresh repair and progress counts; the
//! turn and token budgets stay whole-item safety nets. Root tasks have no
//! Planner above them and go straight to a person.
use super::*;

/// Steps this task's ladder has recorded, taken or skipped, in order.
pub(super) fn ladder_steps(events: &[CanonicalEvent], task: TaskId) -> Vec<(EscalationStep, bool)> {
    events
        .iter()
        .filter(|event| event.task_id == Some(task))
        .filter_map(|event| match &event.kind {
            CanonicalEventKind::LadderStep { step, taken, .. } => Some((*step, *taken)),
            _ => None,
        })
        .collect()
}

/// The events after the task's latest ladder step: the current step's
/// attempts. All events when it has climbed no step.
pub(super) fn since_last_step(events: &[CanonicalEvent], task: TaskId) -> &[CanonicalEvent] {
    let start = events
        .iter()
        .rposition(|event| {
            event.task_id == Some(task)
                && matches!(event.kind, CanonicalEventKind::LadderStep { .. })
        })
        .map_or(0, |at| at + 1);
    &events[start..]
}

/// Whether the task was moved to the stronger model.
pub(super) fn on_stronger_model(events: &[CanonicalEvent], task: TaskId) -> bool {
    ladder_steps(events, task).contains(&(EscalationStep::StrongerModel, true))
}

/// Whether the task waits for its Planner to re-plan it.
pub(super) fn awaiting_replan(events: &[CanonicalEvent], task: TaskId) -> bool {
    ladder_steps(events, task).last() == Some(&(EscalationStep::Replan, true))
}

/// Tools that do an item's work; another agent needs the ones its owner
/// had.
const WORK_TOOLS: [&str; 4] = ["file.read", "search.text", "file.patch", "process.test"];

enum Outcome {
    Taken,
    Skipped(String),
}

impl<R: Repository + 'static> Engine<R> {
    /// The task's repairs or progress are spent: take the next step of the
    /// ladder. Root tasks go to a person at once.
    pub(super) async fn climb_ladder(
        &self,
        task: &Task,
        reason: String,
    ) -> Result<(), EngineError> {
        if task.parent.is_none() || task.work.is_none() {
            return Box::pin(self.fail_and_escalate(task.id, reason)).await;
        }
        let events = self.session_log().await?;
        let recorded = ladder_steps(&events, task.id)
            .into_iter()
            .map(|(step, _)| step)
            .collect::<HashSet<_>>();
        for step in [
            EscalationStep::StrongerModel,
            EscalationStep::OtherAgent,
            EscalationStep::Replan,
        ] {
            if recorded.contains(&step) {
                continue;
            }
            let outcome = match step {
                EscalationStep::StrongerModel => {
                    Box::pin(self.to_stronger_model(task, &reason)).await?
                }
                EscalationStep::OtherAgent => Box::pin(self.to_other_agent(task, &reason)).await?,
                _ => Box::pin(self.to_planner(task, &reason)).await?,
            };
            match outcome {
                Outcome::Taken => return Ok(()),
                Outcome::Skipped(why) => {
                    Box::pin(self.record(
                        Some(task.id),
                        CanonicalEventKind::LadderStep {
                            step,
                            taken: false,
                            detail: why,
                        },
                    ))
                    .await?;
                }
            }
        }
        Box::pin(self.to_person(task, reason)).await
    }

    async fn to_stronger_model(&self, task: &Task, reason: &str) -> Result<Outcome, EngineError> {
        let agent = self.agent_or_default(task.owner).await?;
        let purpose = routing::CallPurpose::Implementation;
        let Some((current, source)) = self.model_routing.route(purpose, &agent, false) else {
            return Ok(Outcome::Skipped("no model tiers are configured".into()));
        };
        if source == routing::RouteSource::Pinned {
            return Ok(Outcome::Skipped(format!(
                "{} is pinned to {}",
                agent.name, current.model
            )));
        }
        let Some((stronger, _)) = self.model_routing.route(purpose, &agent, true) else {
            return Ok(Outcome::Skipped("no model tiers are configured".into()));
        };
        if stronger == current {
            return Ok(Outcome::Skipped(format!(
                "no model stronger than {} is configured",
                current.model
            )));
        }
        Box::pin(self.record(
            Some(task.id),
            CanonicalEventKind::LadderStep {
                step: EscalationStep::StrongerModel,
                taken: true,
                detail: format!("{} → {}", current.model, stronger.model),
            },
        ))
        .await?;
        Box::pin(self.schedule_repair(
            task,
            &format!(
                "Voff moved this item to a stronger model ({}) after it kept failing: {reason}",
                stronger.model
            ),
            None,
            None,
        ))
        .await?;
        Ok(Outcome::Taken)
    }

    async fn to_other_agent(&self, task: &Task, reason: &str) -> Result<Outcome, EngineError> {
        let tasks = self.session_tasks().await?;
        let Some(planner) = task
            .parent
            .and_then(|parent| tasks.iter().find(|t| t.id == parent))
        else {
            return Ok(Outcome::Skipped("the item has no Planner".into()));
        };
        let owner = self.agent_or_default(task.owner).await?;
        let planner_agent = self.agent_or_default(planner.owner).await?;
        let events = self.session_log().await?;
        let mut tried = events
            .iter()
            .filter(|event| event.task_id == Some(task.id))
            .filter_map(|event| match event.kind {
                CanonicalEventKind::WorkRetrying { owner, .. } => Some(owner),
                _ => None,
            })
            .collect::<HashSet<_>>();
        tried.insert(task.owner);
        tried.insert(planner_agent.id);
        let needed = task
            .capabilities
            .iter()
            .map(String::as_str)
            .chain(
                owner
                    .tools
                    .iter()
                    .map(String::as_str)
                    .filter(|tool| WORK_TOOLS.contains(tool)),
            )
            .collect::<HashSet<_>>();
        let mut candidates = self
            .enabled_delegation_targets(&planner_agent.allowed_targets)
            .await?
            .into_iter()
            .filter(|agent| !tried.contains(&agent.id))
            .filter(|agent| {
                needed
                    .iter()
                    .all(|tool| agent.tools.iter().any(|t| t == tool))
            })
            .collect::<Vec<_>>();
        candidates.sort_by(|a, b| a.name.cmp(&b.name));
        let Some(next) = candidates.into_iter().next() else {
            return Ok(Outcome::Skipped(
                "no other enabled agent of the Planner has the tools this item needs".into(),
            ));
        };
        let handoff = Box::pin(self.handoff_summary(task, &owner, &next, reason)).await?;
        Box::pin(self.record(
            Some(task.id),
            CanonicalEventKind::LadderStep {
                step: EscalationStep::OtherAgent,
                taken: true,
                detail: format!("{} → {}", owner.name, next.name),
            },
        ))
        .await?;
        // A new session: the next turn starts from the objective and the
        // handoff, not from the previous owner's transcript.
        self.repo.replace_transcript(task.id, Vec::new()).await?;
        Box::pin(self.schedule_repair(task, &handoff, Some(next.id), None)).await?;
        Ok(Outcome::Taken)
    }

    /// What the next owner needs to continue, in a few lines.
    async fn handoff_summary(
        &self,
        task: &Task,
        from: &AgentProfile,
        to: &AgentProfile,
        reason: &str,
    ) -> Result<String, EngineError> {
        let approvals = self.session_approvals().await?;
        let mut patched = approvals
            .iter()
            .filter(|a| {
                a.task_id == task.id
                    && a.action == "file.patch"
                    && a.decision == ApprovalDecision::ApprovedOnce
            })
            .filter_map(|a| serde_json::from_str::<serde_json::Value>(&a.reason).ok())
            .flat_map(|args| {
                let single = args.get("path").and_then(|p| p.as_str()).map(str::to_owned);
                let many = args
                    .get("patches")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.get("path").and_then(|p| p.as_str()).map(str::to_owned))
                    .collect::<Vec<_>>();
                single.into_iter().chain(many)
            })
            .collect::<Vec<_>>();
        patched.sort();
        patched.dedup();
        let events = self.task_events(task.id).await?;
        let check = events.iter().rev().find_map(|event| match &event.kind {
            CanonicalEventKind::ProcessFinished {
                program, exit_code, ..
            } => Some(format!("{program} exited with {exit_code:?}")),
            _ => None,
        });
        let reason = reason.chars().take(600).collect::<String>();
        Ok(format!(
            "Handoff: this item moved from {} to {} after it kept failing: {reason}\nThis is a new session; the earlier transcript is not carried over.\nAccepted patches so far: {}.\nLatest check: {}.\nContinue the original acceptance criteria from the workspace as it is now.",
            from.name,
            to.name,
            if patched.is_empty() {
                "none".to_owned()
            } else {
                patched.join(", ")
            },
            check.unwrap_or_else(|| "none".into())
        ))
    }

    async fn to_planner(&self, task: &Task, reason: &str) -> Result<Outcome, EngineError> {
        let tasks = self.session_tasks().await?;
        let Some(planner) = task
            .parent
            .and_then(|parent| tasks.iter().find(|t| t.id == parent))
        else {
            return Ok(Outcome::Skipped("the item has no Planner".into()));
        };
        if planner.status.is_terminal() {
            return Ok(Outcome::Skipped("its Planner has finished".into()));
        }
        Box::pin(self.record(
            Some(task.id),
            CanonicalEventKind::LadderStep {
                step: EscalationStep::Replan,
                taken: true,
                detail: format!("handed to Planner task {}", planner.id),
            },
        ))
        .await?;
        let body = format!(
            "Voff escalated item {} for re-planning after a stronger model and another agent did not finish it: {}. Re-plan it with plan.amend: split it into smaller items, or cancel it with a reason. If the plan does not change, a person decides.",
            task.id,
            reason.chars().take(800).collect::<String>()
        )
        .chars()
        .take(MAX_MESSAGE_BODY_CHARS)
        .collect::<String>();
        let message = AgentMessage {
            id: AgentMessageId::new(),
            from_task: task.id,
            from_agent: task.owner,
            to_task: planner.id,
            kind: MessageKind::Blocker,
            body,
            reply_to: None,
            blocking: false,
            contract: None,
            content: None,
            accepted: None,
            assumption: false,
            reason: None,
            by_person: false,
        };
        Box::pin(self.record(Some(task.id), CanonicalEventKind::MessageSent { message })).await?;
        Ok(Outcome::Taken)
    }

    async fn to_person(&self, task: &Task, reason: String) -> Result<(), EngineError> {
        Box::pin(self.record(
            Some(task.id),
            CanonicalEventKind::LadderStep {
                step: EscalationStep::Person,
                taken: true,
                detail: "the ladder is spent".into(),
            },
        ))
        .await?;
        Box::pin(self.fail_and_escalate(
            task.id,
            format!("{reason}; every step of the escalation ladder was tried"),
        ))
        .await
    }

    /// An item waiting for its Planner to re-plan it: once the Planner has
    /// had its turn and the item is still there, a person decides. A
    /// Planner that cannot take a turn leaves it to a person at once.
    pub(super) async fn settle_replan(&self, task: &Task) -> Result<(), EngineError> {
        let events = self.session_log().await?;
        let tasks = self.session_tasks().await?;
        let Some(planner) = task
            .parent
            .and_then(|parent| tasks.iter().find(|t| t.id == parent))
        else {
            return Box::pin(self.to_person(task, "its Planner is gone".into())).await;
        };
        let since = since_last_step(&events, task.id);
        let mut turn = None;
        for event in since.iter().filter(|e| e.task_id == Some(planner.id)) {
            match event.kind {
                CanonicalEventKind::ProviderStarted => turn = Some(false),
                CanonicalEventKind::ProviderCompleted | CanonicalEventKind::ProviderFailed(_) => {
                    turn = Some(true);
                }
                _ => {}
            }
        }
        let waiting = matches!(
            planner.status,
            TaskStatus::WaitingApproval | TaskStatus::Ready | TaskStatus::Queued
        );
        let can_wake = planner.status == TaskStatus::Running || waiting;
        let replanned = turn == Some(true) && !waiting;
        if replanned || !can_wake {
            let why = if replanned {
                "the Planner had its turn and left the item in the plan"
            } else {
                "its Planner cannot take a turn"
            };
            return Box::pin(self.to_person(
                task,
                format!("{NO_PROGRESS_PREFIX}: the item was escalated for re-planning and {why}"),
            ))
            .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(task: TaskId, kind: CanonicalEventKind) -> CanonicalEvent {
        CanonicalEvent {
            id: EventId::new(),
            session_id: SessionId::new(),
            task_id: Some(task),
            created_at: chrono::Utc::now(),
            kind,
        }
    }

    #[test]
    fn a_step_starts_fresh_counts() {
        let task = TaskId::new();
        let other = TaskId::new();
        let retry = |attempt| CanonicalEventKind::WorkRetrying {
            attempt,
            owner: AgentId::new(),
        };
        let step = |step, taken| CanonicalEventKind::LadderStep {
            step,
            taken,
            detail: String::new(),
        };
        let events = vec![
            event(task, retry(1)),
            event(task, retry(2)),
            event(task, step(EscalationStep::StrongerModel, false)),
            event(task, step(EscalationStep::OtherAgent, true)),
            event(task, retry(3)),
            event(other, step(EscalationStep::Replan, true)),
        ];
        assert_eq!(since_last_step(&events, task).len(), 2);
        assert_eq!(
            budget::repairs_used(since_last_step(&events, task), task),
            1
        );
        assert_eq!(
            ladder_steps(&events, task),
            [
                (EscalationStep::StrongerModel, false),
                (EscalationStep::OtherAgent, true)
            ]
        );
        assert!(!on_stronger_model(&events, task));
        assert!(!awaiting_replan(&events, task));
        assert!(awaiting_replan(&events, other));
    }
}
