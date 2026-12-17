//! Milestones of a root task's plan.
//!
//! Each approved task.delegate plan becomes one milestone of the task that
//! submitted it; a plan after a plan is the next milestone, in the order the
//! plans were proposed. A milestone's items run only while it is Active,
//! and it becomes Active once every milestone before it has passed.
//!
//! When all of its items are done its gate runs (Gating): each gate check
//! runs on the integrated work (the run's integration worktree, or the
//! shared workspace) and is recorded as a test report of the root task. If
//! every check passes the milestone passes. A failing check becomes a
//! repair item in the same milestone, which goes back to Active; after the
//! repair budget (Phase 0's, 3 by default) the milestone fails and the run
//! is escalated to a person.
//!
//! Once every milestone planned so far has passed, the supervisor gives
//! the root task a Planner turn: the Team Lead sees what each milestone
//! produced and plans the next one or completes the root.
use super::*;

/// The prefix of a milestone's title; the rest is its plan's contract.
const TITLE_LENGTH: usize = 80;
/// A gate check builds or tests the integrated work.
pub(super) const GATE_TIMEOUT_SECONDS: u64 = 600;
/// Output of a gate check kept in its report and shown to a repair item.
pub(super) const GATE_OUTPUT_CHARS: usize = 4_000;

impl<R: Repository + 'static> Engine<R> {
    /// Create the milestone an approved plan dispatches into. Its order is
    /// the plan's position among the task's proposed plans, so plans sent
    /// together keep their order whatever order they are approved in.
    pub(super) async fn plan_milestone(
        &self,
        parent: &Task,
        approval: &Approval,
        contract: &str,
        gate_checks: Vec<CheckCommand>,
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
        let milestone = Milestone::new(parent.id, order, title.clone(), gate_checks);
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

    /// Add a milestone after every milestone of `root`'s plan: it runs
    /// once they have all finished.
    pub(super) async fn append_milestone(
        &self,
        root: TaskId,
        title: &str,
        gate_checks: Vec<CheckCommand>,
    ) -> Result<MilestoneId, EngineError> {
        let order = self
            .repo
            .milestones(root)
            .await?
            .iter()
            .map(|milestone| milestone.order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let title = title.chars().take(TITLE_LENGTH).collect::<String>();
        let milestone = Milestone::new(root, order, title.clone(), gate_checks);
        let id = milestone.id;
        self.repo.save_milestone(milestone).await?;
        self.record(
            Some(root),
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
                if milestone.status == MilestoneStatus::Gating {
                    milestone = Box::pin(self.run_gate(milestone, tasks)).await?;
                }
                earlier_done = earlier_done && milestone.status.is_terminal();
                statuses.insert(milestone.id, milestone.status);
            }
        }
        Ok(statuses)
    }
}

impl<R: Repository + 'static> Engine<R> {
    /// Run a Gating milestone's checks on the integrated work and settle
    /// it: Passed, back to Active with a repair item, or Failed once its
    /// repairs are spent.
    async fn run_gate(
        &self,
        milestone: Milestone,
        tasks: &[Task],
    ) -> Result<Milestone, EngineError> {
        let _gate = self.gate_lock.lock().await;
        // Another pass may have settled it meanwhile.
        let Some(milestone) = self
            .repo
            .milestones(milestone.root)
            .await?
            .into_iter()
            .find(|current| {
                current.id == milestone.id && current.status == MilestoneStatus::Gating
            })
        else {
            return Ok(milestone);
        };
        let root = self
            .repo
            .task(milestone.root)
            .await?
            .ok_or(EngineError::TaskNotFound)?;
        let workspace = self.task_workspace(&root).await?;
        let executor = ControlledExecutor::new(workspace.root())?;
        for check in &milestone.gate_checks {
            let command = integrated::check_line(check);
            let spec = CommandSpec {
                program: check.program.clone(),
                args: check.args.clone(),
                cwd: workspace.root().to_path_buf(),
                timeout_seconds: GATE_TIMEOUT_SECONDS,
                output_limit: 64 * 1024,
                network: false,
            };
            let (exit_code, output, truncated) = match executor
                .execute(&spec, ExecutionGrant::project_check())
                .await
            {
                Ok(result) => (result.exit_code, result.output, result.truncated),
                Err(error) => (None, format!("could not run: {error}"), false),
            };
            let passed = exit_code == Some(0);
            self.record(
                Some(root.id),
                CanonicalEventKind::ProcessFinished {
                    program: format!("gate of milestone {}: {command}", milestone.order),
                    verification: true,
                    exit_code,
                    truncated,
                },
            )
            .await?;
            let output = output.chars().take(GATE_OUTPUT_CHARS).collect::<String>();
            let report = ArtifactId::new();
            self.publish_artifact(Artifact {
                id: report,
                producer: root.id,
                kind: "test_report".into(),
                location: format!("gate of milestone {}: {command}", milestone.order),
                digest: String::new(),
                preview: format!("exit code {exit_code:?}\n{output}"),
            })
            .await?;
            self.record(
                Some(root.id),
                CanonicalEventKind::GateFinished {
                    milestone: milestone.id,
                    passed,
                    command: command.clone(),
                    report,
                },
            )
            .await?;
            if !passed {
                return Box::pin(self.gate_failed(milestone, &root, tasks, &command, &output))
                    .await;
            }
        }
        self.transition_milestone(&milestone, MilestoneStatus::Passed)
            .await
    }

    /// A gate check failed: repair it in the milestone, within the repair
    /// budget; past it, the milestone fails and a person decides.
    async fn gate_failed(
        &self,
        milestone: Milestone,
        root: &Task,
        tasks: &[Task],
        command: &str,
        output: &str,
    ) -> Result<Milestone, EngineError> {
        let failures = self
            .session_log()
            .await?
            .iter()
            .filter(|event| {
                matches!(&event.kind, CanonicalEventKind::GateFinished { milestone: id, passed: false, .. } if *id == milestone.id)
            })
            .count();
        let repairs = u32::try_from(failures.saturating_sub(1)).unwrap_or(u32::MAX);
        if repairs >= self.max_repairs {
            let failed = self
                .transition_milestone(&milestone, MilestoneStatus::Failed)
                .await?;
            Box::pin(self.record(
                Some(root.id),
                CanonicalEventKind::Escalated {
                    reason: format!(
                        "the gate of milestone {} still fails after {repairs} repairs: {command}",
                        milestone.order
                    ),
                },
            ))
            .await?;
            if self
                .repo
                .task(root.id)
                .await?
                .is_some_and(|task| task.status == TaskStatus::Running)
            {
                self.transition(root.id, TaskStatus::Blocked).await?;
            }
            return Ok(failed);
        }
        let items = milestone_items(tasks, milestone.id);
        // The item that built most of the milestone repairs it, with every
        // path the milestone owns: nothing else in it runs now.
        let template = items
            .iter()
            .filter(|item| {
                item.work
                    .as_ref()
                    .is_some_and(|work| !work.owned_paths.is_empty())
            })
            .min_by_key(|item| item.created_at)
            .or_else(|| items.first())
            .copied()
            .ok_or(EngineError::TaskNotFound)?;
        let mut owned_paths = items
            .iter()
            .filter_map(|item| item.work.as_ref())
            .flat_map(|work| work.owned_paths.iter().cloned())
            .collect::<Vec<_>>();
        owned_paths.sort();
        owned_paths.dedup();
        let now = chrono::Utc::now();
        let mut repair = template.clone();
        repair.id = TaskId::new();
        repair.attempt = 1;
        repair.retry_of = None;
        repair.status = TaskStatus::Queued;
        repair.result = None;
        repair.created_at = now;
        repair.updated_at = now;
        repair.objective = format!(
            "Repair the gate of milestone {}: `{command}` fails on the integrated work.\n{output}",
            milestone.order
        );
        repair.acceptance_criteria = vec![format!("`{command}` passes on the integrated work")];
        repair.checks = milestone
            .gate_checks
            .iter()
            .filter(|check| integrated::check_line(check) == command)
            .cloned()
            .collect();
        if let Some(work) = &mut repair.work {
            work.owned_paths = owned_paths;
            work.turns = 0;
            work.integration = false;
        }
        self.repo.save_task(repair.clone()).await?;
        self.record(
            Some(repair.id),
            CanonicalEventKind::TaskDelegated {
                parent: root.id,
                child: repair.id,
                owner: repair.owner,
            },
        )
        .await?;
        self.transition_milestone(&milestone, MilestoneStatus::Active)
            .await
    }

    /// Give a root task its Planner turn once every milestone planned so
    /// far has passed and its items are done, once per round of work.
    /// A root never completes from its items' summaries: in this turn the
    /// Planner plans more work or completes the root against its own
    /// acceptance criteria. Returns whether it did.
    pub(super) async fn planner_turn(
        &self,
        root: &Task,
        children: &[&Task],
    ) -> Result<bool, EngineError> {
        let milestones = self.repo.milestones(root.id).await?;
        if !milestones.iter().all(|m| {
            matches!(
                m.status,
                MilestoneStatus::Passed | MilestoneStatus::Cancelled
            )
        }) {
            return Ok(false);
        }
        let events = self.session_log().await?;
        // One turn per round: after it, only new delegated work (a new
        // milestone, a repair, an integration item) earns another.
        let last_turn = events.iter().rposition(|event| {
            event.task_id == Some(root.id)
                && matches!(event.kind, CanonicalEventKind::PlannerTurnRequested { .. })
        });
        let last_delegation = events.iter().rposition(|event| {
            matches!(event.kind, CanonicalEventKind::TaskDelegated { parent, .. } if parent == root.id)
        });
        if last_turn.is_some_and(|turn| last_delegation.is_none_or(|delegated| delegated < turn)) {
            return Ok(false);
        }
        let summary = self.milestone_summary(root, &milestones, children).await?;
        self.publish_artifact(Artifact {
            id: ArtifactId::new(),
            producer: root.id,
            kind: "workflow_feedback".into(),
            location: "planner turn".into(),
            digest: String::new(),
            preview: summary.clone(),
        })
        .await?;
        self.record(
            Some(root.id),
            CanonicalEventKind::PlannerTurnRequested { summary },
        )
        .await?;
        self.transition(root.id, TaskStatus::Ready).await?;
        Ok(true)
    }

    /// What the Planner is told: each milestone's gate results and items.
    async fn milestone_summary(
        &self,
        root: &Task,
        milestones: &[Milestone],
        children: &[&Task],
    ) -> Result<String, EngineError> {
        let events = self.task_events(root.id).await?;
        let mut lines = vec![if milestones.is_empty() {
            "Delegated work is done.".to_owned()
        } else {
            "Every milestone planned so far is done.".to_owned()
        }];
        for item in children.iter().filter(|item| item.milestone.is_none()) {
            lines.push(item_line(item));
        }
        for milestone in milestones {
            lines.push(format!(
                "Milestone {} \"{}\": {:?}.",
                milestone.order, milestone.title, milestone.status
            ));
            for event in &events {
                if let CanonicalEventKind::GateFinished {
                    milestone: id,
                    passed,
                    command,
                    report,
                } = &event.kind
                    && *id == milestone.id
                {
                    lines.push(format!(
                        "- gate `{command}` {} (test_report {report})",
                        if *passed { "passed" } else { "failed" }
                    ));
                }
            }
            for item in children
                .iter()
                .filter(|item| item.milestone == Some(milestone.id))
            {
                lines.push(item_line(item));
            }
        }
        let tasks = self.session_tasks().await?;
        let log = self.session_log().await?;
        for withdrawn in withdrawn_items(root, &tasks, &log) {
            lines.push(format!(
                "- withdrawn {}: {} — reason: {}{}",
                withdrawn.item.id,
                withdrawn.item.objective.lines().next().unwrap_or_default(),
                withdrawn.reason,
                if withdrawn.uncovered.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; its criteria are not met by completed work: {}",
                        withdrawn.unmet(root)
                    )
                }
            ));
        }
        for assumption in messages::assumptions(root.id, &tasks, &log) {
            lines.push(format!("- {}", assumption.line()));
        }
        lines.push(
            "Next: task.delegate another milestone, or task.complete citing these test reports per criterion.".into(),
        );
        Ok(lines.join("\n"))
    }
}

/// An item a plan amendment withdrew from a root's plan, why, and the
/// ids of the root's criteria it delivered that no completed item of the
/// root delivers. A split's parts replace it, so a split leaves nothing
/// uncovered.
pub(super) struct Withdrawn {
    pub(super) item: Task,
    pub(super) reason: String,
    pub(super) uncovered: Vec<String>,
}

impl Withdrawn {
    /// What it leaves unmet, in words: its own criteria, and the root's
    /// criteria (by id) that nothing completed delivers.
    pub(super) fn unmet(&self, root: &Task) -> String {
        let ids = self
            .uncovered
            .iter()
            .map(|id| {
                let text = criterion_index(id)
                    .and_then(|index| root.acceptance_criteria.get(index))
                    .map_or_else(String::new, |text| format!(" \"{text}\""));
                format!("{id}{text}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{} (root criteria {ids})",
            self.item.acceptance_criteria.join("; ")
        )
    }
}

/// The ids of its parent's criteria an item delivers: the ones it names
/// in `covers`; an integration item that names none delivers those no
/// other item of its plan names.
pub(super) fn delivered_criteria(item: &Task, tasks: &[Task]) -> Vec<String> {
    if !item.covers.is_empty() {
        return item.covers.clone();
    }
    if !item.work.as_ref().is_some_and(|work| work.integration) {
        return Vec::new();
    }
    let Some(parent) = tasks.iter().find(|t| Some(t.id) == item.parent) else {
        return Vec::new();
    };
    let named = tasks
        .iter()
        .filter(|t| t.id != item.id && t.parent == item.parent && t.milestone == item.milestone)
        .flat_map(|t| t.covers.iter().map(String::as_str))
        .collect::<HashSet<_>>();
    (0..parent.acceptance_criteria.len())
        .map(criterion_id)
        .filter(|id| !named.contains(id.as_str()))
        .collect()
}

/// The items withdrawn from `root`'s plan.
pub(super) fn withdrawn_items(
    root: &Task,
    tasks: &[Task],
    events: &[CanonicalEvent],
) -> Vec<Withdrawn> {
    let lineage = integrated::retry_lineage_ids(root, tasks);
    let met = tasks
        .iter()
        .filter(|t| t.parent.is_some_and(|parent| lineage.contains(&parent)))
        .filter(|t| t.status == TaskStatus::Completed)
        .flat_map(|t| delivered_criteria(t, tasks))
        .collect::<HashSet<_>>();
    events
        .iter()
        .filter_map(|event| match &event.kind {
            CanonicalEventKind::ItemWithdrawn {
                reason,
                replacements,
                criteria,
            } => {
                let item = tasks.iter().find(|t| Some(t.id) == event.task_id)?;
                // Events written before criterion ids name none: the item
                // delivered what it delivers now.
                let delivered = if criteria.is_empty() {
                    delivered_criteria(item, tasks)
                } else {
                    criteria.clone()
                };
                item.parent
                    .is_some_and(|parent| lineage.contains(&parent))
                    .then(|| Withdrawn {
                        item: item.clone(),
                        reason: reason.clone(),
                        uncovered: if replacements.is_empty() {
                            delivered
                                .into_iter()
                                .filter(|id| !met.contains(id))
                                .collect()
                        } else {
                            Vec::new()
                        },
                    })
            }
            _ => None,
        })
        .collect()
}

/// One item for the Planner: its state, objective, result and the
/// evidence it completed with.
fn item_line(item: &Task) -> String {
    format!(
        "- {} {:?}: {}{}",
        item.id,
        item.status,
        item.objective.lines().next().unwrap_or_default(),
        item.result
            .as_ref()
            .map(|result| format!(
                " — {} [evidence {}]",
                result.summary.lines().next().unwrap_or_default(),
                result
                    .evidence
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .unwrap_or_default()
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    fn item(root: &Task, covers: &[&str], integration: bool, status: TaskStatus) -> Task {
        let mut item = Task::root(
            AgentId::new(),
            "item",
            vec!["own".into()],
            TaskLimits::default(),
        );
        item.parent = Some(root.id);
        item.covers = covers.iter().map(|id| (*id).to_owned()).collect();
        item.work = Some(WorkProgress {
            contract: String::new(),
            owned_paths: Vec::new(),
            integration,
            turns: 0,
        });
        item.status = status;
        item
    }

    fn withdrawn(item: &Task, criteria: &[&str], replacements: Vec<TaskId>) -> CanonicalEvent {
        CanonicalEvent {
            id: EventId::new(),
            session_id: SessionId::new(),
            task_id: Some(item.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::ItemWithdrawn {
                reason: "too hard".into(),
                replacements,
                criteria: criteria.iter().map(|id| (*id).to_owned()).collect(),
            },
        }
    }

    fn uncovered(root: &Task, tasks: &[Task], events: &[CanonicalEvent]) -> Vec<Vec<String>> {
        withdrawn_items(root, tasks, events)
            .into_iter()
            .map(|w| w.uncovered)
            .collect()
    }

    /// Criteria are tracked by id, not by text: an item delivers what it
    /// names, an integration item what no other item of its plan names.
    #[test]
    fn criteria_are_delivered_by_id() {
        let root = Task::root(
            AgentId::new(),
            "app",
            vec!["works".into(), "answers".into(), "fast".into()],
            TaskLimits::default(),
        );
        let api = item(&root, &["c1"], false, TaskStatus::Completed);
        let ui = item(&root, &[], false, TaskStatus::Completed);
        let integrate = item(&root, &[], true, TaskStatus::Completed);
        let tasks = vec![root.clone(), api.clone(), ui.clone(), integrate.clone()];
        assert_eq!(delivered_criteria(&api, &tasks), ["c1"]);
        assert!(delivered_criteria(&ui, &tasks).is_empty());
        assert_eq!(delivered_criteria(&integrate, &tasks), ["c0", "c2"]);
    }

    /// A withdrawn item leaves its criteria unmet until a completed item
    /// delivers the same ids, whatever its criteria say. A split leaves
    /// nothing unmet; an event without ids uses what the item delivers.
    #[test]
    fn a_withdrawn_items_criteria_are_met_by_id() {
        let root = Task::root(
            AgentId::new(),
            "app",
            vec!["works".into(), "answers".into()],
            TaskLimits::default(),
        );
        let mut api = item(&root, &["c1"], false, TaskStatus::Cancelled);
        api.acceptance_criteria = vec!["values match".into()];
        let integrate = item(&root, &[], true, TaskStatus::Completed);
        let tasks = vec![root.clone(), api.clone(), integrate.clone()];
        let events = vec![withdrawn(&api, &["c1"], Vec::new())];
        assert_eq!(uncovered(&root, &tasks, &events), [["c1"]]);
        let unmet = withdrawn_items(&root, &tasks, &events)
            .remove(0)
            .unmet(&root);
        assert_eq!(unmet, "values match (root criteria c1 \"answers\")");

        // A later item with other words delivers c1.
        let mut again = item(&root, &["c1"], false, TaskStatus::Completed);
        again.acceptance_criteria = vec!["the API answers again".into()];
        let met = vec![root.clone(), api.clone(), integrate.clone(), again];
        assert_eq!(uncovered(&root, &met, &events), [Vec::<String>::new()]);

        // An event written before ids: what the item delivers now.
        let legacy = vec![withdrawn(&api, &[], Vec::new())];
        assert_eq!(uncovered(&root, &tasks, &legacy), [["c1"]]);

        // A split's parts replace it.
        let split = vec![withdrawn(&api, &["c1"], vec![TaskId::new()])];
        assert_eq!(uncovered(&root, &tasks, &split), [Vec::<String>::new()]);
    }
}
