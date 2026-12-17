//! plan.amend: the planner changes the current milestone of its plan.
//!
//! Operations add an item, split a waiting item into several, cancel a
//! waiting item, or add a dependency between items of the milestone. The
//! whole amendment is checked against the plan graph (`WorkGraph`): no
//! cycle, no two items that can run at the same time with overlapping
//! owned_paths, owners with the tools their items need, budgets within the
//! engine's, and the delegation depth and child limits. It is checked when
//! proposed and again, against the plan as it then is, when applied.
use super::*;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AmendArguments {
    pub(super) operations: Vec<AmendOperation>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum AmendOperation {
    Add(NewItem),
    Split {
        item: String,
        into: Vec<NewItem>,
    },
    /// Withdraw a waiting item; the reason is required and is shown when
    /// the root is accepted.
    Cancel {
        item: String,
        reason: String,
    },
    Depend {
        item: String,
        on: String,
    },
    /// Set the milestone's gate checks (argv each).
    Gates {
        checks: Vec<Vec<String>>,
    },
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct NewItem {
    target_agent: String,
    objective: String,
    acceptance_criteria: Vec<String>,
    #[serde(default)]
    owned_paths: Vec<std::path::PathBuf>,
    /// Items of the same milestone this one waits for.
    #[serde(default)]
    depends_on: Vec<String>,
    /// Commands (argv) that show the item is done.
    #[serde(default)]
    checks: Vec<Vec<String>>,
    /// Contracts (names under `contracts/`) the item builds against.
    #[serde(default)]
    contract_refs: Vec<String>,
    /// Ids of the planner's acceptance criteria the item delivers.
    #[serde(default)]
    covers: Vec<String>,
    /// Capabilities the item needs; with the target `auto` they choose its
    /// agent.
    #[serde(default)]
    capabilities: Vec<String>,
}

/// One validated item to create.
struct Planned {
    spec: ItemSpec,
    objective: String,
    criteria: Vec<String>,
    checks: Vec<CheckCommand>,
    contract_refs: Vec<String>,
    covers: Vec<String>,
}

/// A validated amendment, ready to apply.
pub(super) struct ValidAmendment {
    milestone: Milestone,
    steps: Vec<(Amendment, Vec<Planned>)>,
    /// New gate checks for the milestone, if the amendment sets them.
    gates: Option<Vec<CheckCommand>>,
    /// Why each cancelled item is withdrawn.
    reasons: HashMap<TaskId, String>,
}

/// Whether `new` gates drop or change any check of a milestone that has
/// started. Adding checks only makes a gate stricter.
pub(super) fn weakens_gates(milestone: &Milestone, new: &[CheckCommand]) -> bool {
    milestone.status != MilestoneStatus::Planned
        && milestone.gate_checks.iter().any(|old| !new.contains(old))
}

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::InvalidDelegationPlan(message.into())
}

fn item_id(text: &str) -> Result<TaskId, EngineError> {
    text.trim()
        .parse()
        .map_err(|_| invalid(format!("{text} is not a work item ID")))
}

fn item_state(status: TaskStatus) -> ItemState {
    match status {
        TaskStatus::Queued | TaskStatus::Ready => ItemState::Waiting,
        TaskStatus::Completed | TaskStatus::Cancelled => ItemState::Done,
        _ => ItemState::Started,
    }
}

impl<R: Repository + 'static> Engine<R> {
    /// The milestone a plan amendment changes: the first unfinished one.
    pub(super) async fn current_milestone(
        &self,
        root: TaskId,
    ) -> Result<Option<Milestone>, EngineError> {
        Ok(self
            .repo
            .milestones(root)
            .await?
            .into_iter()
            .find(|m| !m.status.is_terminal()))
    }

    /// Check a plan.amend proposal of `task` against its plan as it is now.
    pub(super) async fn validate_plan_amendment(
        &self,
        task: &Task,
        agent: &AgentProfile,
        json: &str,
    ) -> Result<ValidAmendment, EngineError> {
        if !agent.tools.iter().any(|tool| tool == "task.delegate") {
            return Err(invalid(
                "only a planner with task.delegate can amend a plan",
            ));
        }
        let args: AmendArguments =
            serde_json::from_str(json).map_err(EngineError::InvalidToolArguments)?;
        if args.operations.is_empty() {
            return Err(invalid("plan.amend needs at least one operation"));
        }
        let milestone = self.current_milestone(task.id).await?.ok_or_else(|| {
            invalid("there is no unfinished milestone to amend; plan one with task.delegate")
        })?;
        let tasks = self.session_tasks().await?;
        let items = tasks
            .iter()
            .filter(|t| t.parent == Some(task.id))
            .filter(|t| t.milestone == Some(milestone.id))
            .filter(|t| !tasks.iter().any(|retry| retry.retry_of == Some(t.id)))
            .collect::<Vec<_>>();
        let mut agent_tools = HashMap::new();
        for item in &items {
            if let Some(owner) = self.repo.agent(item.owner).await? {
                agent_tools.insert(owner.id, owner_capabilities(&owner));
            }
        }
        // An item without an agent yet may count on whatever an agent or a
        // template could bring.
        agent_tools.insert(
            AgentId::UNASSIGNED,
            Box::pin(self.assignable_capabilities()).await?,
        );
        // Every operation's new items, resolved to their owners.
        let mut resolved = Vec::new();
        for operation in &args.operations {
            let new_items = match operation {
                AmendOperation::Add(item) => std::slice::from_ref(item),
                AmendOperation::Split { into, .. } => into.as_slice(),
                _ => &[],
            };
            let mut planned = Vec::new();
            for item in new_items {
                if item.acceptance_criteria.is_empty()
                    || item.acceptance_criteria.iter().any(|c| c.trim().is_empty())
                {
                    return Err(invalid("every new item needs explicit acceptance criteria"));
                }
                let proposal = DelegationProposal {
                    target_agent: item.target_agent.clone(),
                    objective: item.objective.clone(),
                    owned_paths: item.owned_paths.clone(),
                    acceptance_criteria: item.acceptance_criteria.clone(),
                    checks: item.checks.clone(),
                    contract_refs: item.contract_refs.clone(),
                    covers: item.covers.clone(),
                    capabilities: item.capabilities.clone(),
                };
                let checks = item
                    .checks
                    .iter()
                    .map(|argv| self.allowed_check(argv))
                    .collect::<Result<Vec<_>, _>>()?;
                self.validate_proposals(task, agent, std::slice::from_ref(&proposal), true)
                    .await?;
                Box::pin(self.validate_contracts(task, &[], &[&item.contract_refs])).await?;
                integrated::covers_problem(task, &item.covers)?;
                let owner = if item.target_agent == crate::org::AUTO_TARGET {
                    AgentId::UNASSIGNED
                } else {
                    let owner = self
                        .delegation_target(&item.target_agent)
                        .await?
                        .ok_or(EngineError::TaskNotFound)?;
                    agent_tools.insert(owner.id, owner_capabilities(&owner));
                    owner.id
                };
                planned.push(Planned {
                    spec: ItemSpec {
                        id: TaskId::new(),
                        owner,
                        capabilities: item.capabilities.clone(),
                        owned_paths: item.owned_paths.clone(),
                        depends_on: item
                            .depends_on
                            .iter()
                            .map(|id| item_id(id))
                            .collect::<Result<_, _>>()?,
                        budget: WorkBudget::default(),
                    },
                    objective: item.objective.clone(),
                    criteria: item.acceptance_criteria.clone(),
                    checks,
                    contract_refs: item.contract_refs.clone(),
                    covers: item.covers.clone(),
                });
            }
            resolved.push(planned);
        }
        let mut graph = WorkGraph::new(PlanRules {
            max_items_per_milestone: usize::from(task.limits.max_children),
            can_delegate: task.depth.saturating_add(1) <= task.limits.max_delegation_depth,
            max_repairs: self.max_repairs,
            max_turns: self.max_turns,
            max_tokens: self.max_tokens,
            agent_tools,
        });
        graph.open_milestone(milestone.id);
        let escalations = self.session_log().await?;
        let ids = items.iter().map(|t| t.id).collect::<HashSet<_>>();
        for item in &items {
            graph.insert_item(GraphItem {
                id: item.id,
                milestone: milestone.id,
                owner: item.owner,
                capabilities: item.capabilities.clone(),
                owned_paths: item.owned_paths().to_vec(),
                budget: item.budget,
                // An item handed back for re-planning has stopped: it can
                // be split or cancelled like one that has not started.
                state: if ladder::awaiting_replan(&escalations, item.id)
                    && !item.status.is_terminal()
                {
                    ItemState::Waiting
                } else {
                    item_state(item.status)
                },
            });
        }
        for dependency in self.session_dependencies().await? {
            if ids.contains(&dependency.task_id) && ids.contains(&dependency.depends_on) {
                graph.insert_dependency(dependency.task_id, dependency.depends_on);
            }
        }
        let mut steps = Vec::new();
        let mut gates = None;
        let mut reasons = HashMap::new();
        for (operation, planned) in args.operations.iter().zip(resolved) {
            let amendment = match operation {
                AmendOperation::Gates { checks } => {
                    if gates.is_some() {
                        return Err(invalid("set the gate checks once per amendment"));
                    }
                    gates = Some(
                        checks
                            .iter()
                            .map(|argv| self.allowed_check(argv))
                            .collect::<Result<Vec<_>, _>>()?,
                    );
                    continue;
                }
                AmendOperation::Add(_) => Amendment::Add {
                    milestone: milestone.id,
                    item: planned[0].spec.clone(),
                },
                AmendOperation::Split { item, .. } => Amendment::Split {
                    item: item_id(item)?,
                    into: planned.iter().map(|p| p.spec.clone()).collect(),
                },
                AmendOperation::Cancel { item, reason } => {
                    if reason.trim().is_empty() {
                        return Err(invalid(format!(
                            "cancel of {item} needs a reason: say why the plan no longer needs it"
                        )));
                    }
                    let id = item_id(item)?;
                    if items
                        .iter()
                        .any(|t| t.id == id && t.status == TaskStatus::Completed)
                    {
                        return Err(invalid(format!(
                            "item {item} is completed; a completed item cannot be withdrawn"
                        )));
                    }
                    reasons.insert(id, reason.trim().to_owned());
                    Amendment::Cancel { item: id }
                }
                AmendOperation::Depend { item, on } => Amendment::Depend {
                    item: item_id(item)?,
                    on: item_id(on)?,
                },
            };
            graph
                .amend(&amendment)
                .map_err(|error| invalid(error.to_string()))?;
            steps.push((amendment, planned));
        }
        Ok(ValidAmendment {
            milestone,
            steps,
            gates,
            reasons,
        })
    }

    /// Whether a proposed plan.amend drops or changes a gate check of the
    /// milestone it changes once that milestone has started. Such an
    /// amendment needs a person. `None` when it cannot be read.
    pub(super) async fn amendment_weakens_gates(&self, approval: &Approval) -> Option<bool> {
        let args = serde_json::from_str::<AmendArguments>(&approval.reason).ok()?;
        let Some(new) = args
            .operations
            .iter()
            .find_map(|operation| match operation {
                AmendOperation::Gates { checks } => Some(checks),
                _ => None,
            })
        else {
            return Some(false);
        };
        let new = new
            .iter()
            .map(|argv| integrated::check_command(argv))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let milestone = self.current_milestone(approval.task_id).await.ok()??;
        Some(weakens_gates(&milestone, &new))
    }

    /// Apply an approved plan.amend, checked again against the plan as it
    /// is now.
    pub(super) async fn apply_plan_amendment(
        &self,
        approval: &Approval,
    ) -> Result<(), EngineError> {
        let root = self
            .repo
            .task(approval.task_id)
            .await?
            .ok_or(EngineError::TaskNotFound)?;
        let agent = self
            .repo
            .agent(root.owner)
            .await?
            .ok_or(EngineError::TaskNotFound)?;
        let valid = self
            .validate_plan_amendment(&root, &agent, &approval.reason)
            .await?;
        let contract = self
            .session_tasks()
            .await?
            .into_iter()
            .filter(|t| t.milestone == Some(valid.milestone.id))
            .find_map(|t| t.work.map(|work| work.contract))
            .unwrap_or_else(|| valid.milestone.title.clone());
        let mut summary = Vec::new();
        for (amendment, planned) in valid.steps {
            match amendment {
                Amendment::Add { .. } => {
                    for item in planned {
                        let id = Box::pin(self.create_amended_item(
                            &root,
                            valid.milestone.id,
                            &contract,
                            item,
                            false,
                        ))
                        .await?;
                        summary.push(format!("added {id}"));
                    }
                }
                Amendment::Split { item, .. } => {
                    // The parts of an integration item still integrate.
                    let integration = self
                        .repo
                        .task(item)
                        .await?
                        .and_then(|original| original.work)
                        .is_some_and(|work| work.integration);
                    let dependencies = self.session_dependencies().await?;
                    let prerequisites = dependencies
                        .iter()
                        .filter(|d| d.task_id == item)
                        .map(|d| d.depends_on)
                        .collect::<Vec<_>>();
                    let dependents = dependencies
                        .iter()
                        .filter(|d| d.depends_on == item)
                        .map(|d| d.task_id)
                        .collect::<Vec<_>>();
                    Box::pin(self.retire_item(item)).await?;
                    for dependency in dependencies
                        .iter()
                        .filter(|d| d.task_id == item || d.depends_on == item)
                    {
                        self.repo.remove_dependency(dependency.clone()).await?;
                        self.record(
                            Some(dependency.task_id),
                            CanonicalEventKind::DependencyRemoved {
                                task: dependency.task_id,
                                depends_on: dependency.depends_on,
                            },
                        )
                        .await?;
                    }
                    // The parts deliver what the item delivered, unless they
                    // say otherwise.
                    let tasks = self.session_tasks().await?;
                    let delivered = tasks
                        .iter()
                        .find(|t| t.id == item)
                        .map(|original| milestones::delivered_criteria(original, &tasks))
                        .unwrap_or_default();
                    let mut parts = Vec::new();
                    for mut part in planned {
                        if part.covers.is_empty() && !integration {
                            part.covers = delivered.clone();
                        }
                        part.spec.depends_on.extend(prerequisites.iter().copied());
                        parts.push(
                            Box::pin(self.create_amended_item(
                                &root,
                                valid.milestone.id,
                                &contract,
                                part,
                                integration,
                            ))
                            .await?,
                        );
                    }
                    for dependent in &dependents {
                        for part in &parts {
                            self.add_dependency(*dependent, *part).await?;
                        }
                    }
                    let into = parts
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.record(
                        Some(item),
                        CanonicalEventKind::ItemWithdrawn {
                            reason: format!("split into {into}"),
                            replacements: parts.clone(),
                            criteria: delivered,
                        },
                    )
                    .await?;
                    summary.push(format!("split {item} into {into}"));
                }
                Amendment::Cancel { item } => {
                    let reason = valid.reasons.get(&item).cloned().unwrap_or_default();
                    let tasks = self.session_tasks().await?;
                    let criteria = tasks
                        .iter()
                        .find(|t| t.id == item)
                        .map(|original| milestones::delivered_criteria(original, &tasks))
                        .unwrap_or_default();
                    Box::pin(self.retire_item(item)).await?;
                    self.record(
                        Some(item),
                        CanonicalEventKind::ItemWithdrawn {
                            reason: reason.clone(),
                            replacements: Vec::new(),
                            criteria,
                        },
                    )
                    .await?;
                    summary.push(format!("cancelled {item}: {reason}"));
                }
                Amendment::Depend { item, on } => {
                    self.add_dependency(item, on).await?;
                    summary.push(format!("{item} waits for {on}"));
                }
            }
        }
        if let Some(gates) = valid.gates {
            // Read again: the milestone may have moved since validation.
            let mut milestone = self
                .repo
                .milestone(valid.milestone.id)
                .await?
                .ok_or(EngineError::TaskNotFound)?;
            summary.push(format!(
                "gate checks {} → {}",
                gate_lines(&milestone.gate_checks),
                gate_lines(&gates)
            ));
            milestone.gate_checks = gates;
            milestone.updated_at = chrono::Utc::now();
            self.repo.save_milestone(milestone).await?;
        }
        self.record(
            Some(root.id),
            CanonicalEventKind::PlanAmended {
                milestone: valid.milestone.id,
                summary: summary.join("; "),
            },
        )
        .await
    }

    /// Cancel a waiting item the plan no longer needs; the caller records
    /// why (`ItemWithdrawn`). It has not started, so no turn or approval of
    /// its own is open; this runs under the approval lock, which
    /// `cancel_task` would take again.
    async fn retire_item(&self, item: TaskId) -> Result<(), EngineError> {
        self.transition(item, TaskStatus::Cancelled).await?;
        self.record(Some(item), CanonicalEventKind::TaskCancelled)
            .await
    }

    async fn create_amended_item(
        &self,
        root: &Task,
        milestone: MilestoneId,
        contract: &str,
        item: Planned,
        integration: bool,
    ) -> Result<TaskId, EngineError> {
        let mut child = self
            .delegate_task_in(
                root.id,
                Some(milestone),
                item.spec.owner,
                item.objective,
                item.criteria,
            )
            .await?;
        child.work = Some(WorkProgress {
            contract: contract.to_owned(),
            owned_paths: item.spec.owned_paths,
            integration,
            turns: 0,
        });
        child.checks = item.checks;
        Box::pin(self.publish_plan_contracts(root, Vec::new(), &item.contract_refs)).await?;
        child.contract_refs = item.contract_refs;
        child.covers = item.covers;
        child.capabilities = item.spec.capabilities;
        self.repo.save_task(child.clone()).await?;
        for on in item.spec.depends_on {
            self.add_dependency(child.id, on).await?;
        }
        self.events
            .send(EngineEvent::TaskUpdated(Box::new(child.clone())))
            .await
            .map_err(|_| EngineError::ChannelClosed)?;
        Ok(child.id)
    }
}

/// The plan.amend tool, offered to a planner whose plan has an unfinished
/// milestone.
pub(super) fn amend_tool(targets: &[String]) -> ToolDefinition {
    let mut targets = targets.to_vec();
    targets.push(crate::org::AUTO_TARGET.into());
    let item = serde_json::json!({"type":"object","properties":{
        "target_agent":{"type":"string","enum":targets},"objective":{"type":"string"},
        "owned_paths":{"type":"array","items":{"type":"string"}},
        "acceptance_criteria":{"type":"array","items":{"type":"string"},"minItems":1},
        "depends_on":{"type":"array","items":{"type":"string"}},
        "checks":{"type":"array","items":{"type":"array","items":{"type":"string"},"minItems":1}},
        "contract_refs":{"type":"array","items":{"type":"string"}},
        "covers":{"type":"array","items":{"type":"string"}},
        "capabilities":{"type":"array","items":{"type":"string"}}
    },"required":["target_agent","objective","acceptance_criteria"],"additionalProperties":false});
    let mut add = item.clone();
    add["properties"]["op"] = serde_json::json!({"const":"add"});
    add["required"] = serde_json::json!(["op", "target_agent", "objective", "acceptance_criteria"]);
    let operation = serde_json::json!({"oneOf":[
        add,
        {"type":"object","properties":{"op":{"const":"split"},"item":{"type":"string"},
            "into":{"type":"array","minItems":2,"items":item}},
         "required":["op","item","into"],"additionalProperties":false},
        {"type":"object","properties":{"op":{"const":"cancel"},"item":{"type":"string"},"reason":{"type":"string","minLength":1}},
         "required":["op","item","reason"],"additionalProperties":false},
        {"type":"object","properties":{"op":{"const":"depend"},"item":{"type":"string"},"on":{"type":"string"}},
         "required":["op","item","on"],"additionalProperties":false},
        {"type":"object","properties":{"op":{"const":"gates"},
            "checks":{"type":"array","items":{"type":"array","items":{"type":"string"},"minItems":1}}},
         "required":["op","checks"],"additionalProperties":false}
    ]});
    ToolDefinition {
        name: "plan.amend".into(),
        description: tool_descriptions::AMEND.into(),
        input_schema: serde_json::json!({"type":"object","properties":{
            "operations":{"type":"array","minItems":1,"items":operation}
        },"required":["operations"],"additionalProperties":false})
        .to_string(),
    }
}

fn gate_lines(checks: &[CheckCommand]) -> String {
    if checks.is_empty() {
        return "none".into();
    }
    checks
        .iter()
        .map(|check| format!("`{}`", integrated::check_line(check)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What an agent brings to the plan graph: its tools and the words of its
/// role and name, so an item may name either.
fn owner_capabilities(agent: &AgentProfile) -> HashSet<String> {
    let words = |text: &str| {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    };
    agent
        .tools
        .iter()
        .cloned()
        .chain(words(&agent.role))
        .chain(words(&agent.name))
        .collect()
}
