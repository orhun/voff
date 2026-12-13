//! Milestones of a root task's plan.
//!
//! Each approved task.delegate plan becomes one milestone of the task that
//! submitted it; a plan after a plan is the next milestone, in the order the
//! plans were proposed. A milestone's items run only while it is Active,
//! and it becomes Active once every milestone before it has passed. When
//! all of its items are done its gate runs (Gating) and it passes.
use super::*;

/// The prefix of a milestone's title; the rest is its plan's contract.
const TITLE_LENGTH: usize = 80;

impl<R: Repository + 'static> Engine<R> {
    /// Create the milestone an approved plan dispatches into. Its order is
    /// the plan's position among the task's proposed plans, so plans sent
    /// together keep their order whatever order they are approved in.
    pub(super) async fn plan_milestone(
        &self,
        parent: &Task,
        approval: &Approval,
        contract: &str,
    ) -> Result<MilestoneId, EngineError> {
        let mut plans = self
            .session_approvals()
            .await?
            .into_iter()
            .filter(|a| a.task_id == parent.id && a.action == "task.plan")
            .collect::<Vec<_>>();
        plans.sort_by_key(|a| (a.created_at, a.id.to_string()));
        let position = plans
            .iter()
            .position(|a| a.id == approval.id)
            .unwrap_or(plans.len());
        let order = u16::try_from(position + 1).unwrap_or(u16::MAX);
        let title = contract
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(TITLE_LENGTH)
            .collect::<String>();
        let milestone = Milestone::new(parent.id, order, title.clone(), Vec::new());
        let id = milestone.id;
        self.repo.save_milestone(milestone).await?;
        self.record(
            Some(parent.id),
            CanonicalEventKind::MilestonePlanned {
                milestone: id,
                order,
                title,
            },
        )
        .await?;
        Ok(id)
    }

    async fn transition_milestone(
        &self,
        milestone: &Milestone,
        to: MilestoneStatus,
    ) -> Result<Milestone, EngineError> {
        let event = CanonicalEvent {
            id: EventId::new(),
            session_id: self.session,
            task_id: Some(milestone.root),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::MilestoneTransition {
                milestone: milestone.id,
                from: milestone.status,
                to,
            },
        };
        let updated = self
            .repo
            .transition_milestone_with_event(milestone.id, to, event.clone())
            .await?;
        self.events
            .send(EngineEvent::Canonical(event))
            .await
            .map_err(|_| EngineError::ChannelClosed)?;
        Ok(updated)
    }

    /// Move every plan's milestones forward and return each milestone's
    /// status, for the scheduler.
    pub(super) async fn advance_milestones(
        &self,
        tasks: &[Task],
    ) -> Result<HashMap<MilestoneId, MilestoneStatus>, EngineError> {
        let mut statuses = HashMap::new();
        let roots = tasks
            .iter()
            .filter(|task| task.milestone.is_some())
            .filter_map(|task| task.parent)
            .collect::<HashSet<_>>();
        if roots.is_empty() {
            return Ok(statuses);
        }
        let pending_plans = self
            .session_approvals()
            .await?
            .into_iter()
            .filter(|a| {
                roots.contains(&a.task_id)
                    && a.action == "task.plan"
                    && a.decision == ApprovalDecision::Pending
            })
            .collect::<Vec<_>>();
        for root in roots {
            let mut earlier_done = true;
            for mut milestone in self.repo.milestones(root).await? {
                // A plan proposed before this one but not yet decided may
                // still become an earlier milestone.
                let earlier_plan_pending = pending_plans
                    .iter()
                    .any(|a| a.task_id == root && a.created_at < milestone.created_at);
                if milestone.status == MilestoneStatus::Planned
                    && earlier_done
                    && !earlier_plan_pending
                {
                    milestone = self
                        .transition_milestone(&milestone, MilestoneStatus::Active)
                        .await?;
                }
                if milestone.status == MilestoneStatus::Active {
                    let items = milestone_items(tasks, milestone.id);
                    if !items.is_empty()
                        && items.iter().all(|item| {
                            matches!(item.status, TaskStatus::Completed | TaskStatus::Cancelled)
                        })
                    {
                        milestone = self
                            .transition_milestone(&milestone, MilestoneStatus::Gating)
                            .await?;
                    }
                }
                if milestone.status == MilestoneStatus::Gating && milestone.gate_checks.is_empty() {
                    milestone = self
                        .transition_milestone(&milestone, MilestoneStatus::Passed)
                        .await?;
                }
                earlier_done = earlier_done && milestone.status.is_terminal();
                statuses.insert(milestone.id, milestone.status);
            }
        }
        Ok(statuses)
    }
}

/// A milestone's items: the latest attempt of each.
pub(super) fn milestone_items(tasks: &[Task], milestone: MilestoneId) -> Vec<&Task> {
    tasks
        .iter()
        .filter(|task| task.milestone == Some(milestone))
        .filter(|task| !tasks.iter().any(|retry| retry.retry_of == Some(task.id)))
        .collect()
}

/// Whether an item may start: work outside milestones always may; a
/// milestone's items only while it is Active.
pub(super) fn milestone_allows(
    task: &Task,
    statuses: &HashMap<MilestoneId, MilestoneStatus>,
) -> bool {
    task.milestone
        .is_none_or(|milestone| statuses.get(&milestone) == Some(&MilestoneStatus::Active))
}
