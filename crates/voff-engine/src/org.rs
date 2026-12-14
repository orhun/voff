//! Phase 4 (B1): the team grows and shrinks with the project.
//!
//! A planned item may name an agent, or ask for capabilities with the
//! target `auto`. When an unassigned item becomes ready, the supervisor gives
//! it an agent whose capabilities match: one of the user's own team first,
//! then an idle agent Voff created earlier, and only then a new agent from a
//! capability template (role prompt, tools and model tier). At most
//! `max_agents` agents work at once. Agents Voff created are retired when
//! they are idle after their milestone finished; the user's team is never
//! retired.
use super::*;
use crate::routing::ModelTier;

/// The plan target that leaves the choice of agent to the supervisor.
pub const AUTO_TARGET: &str = "auto";
/// Agents that may work at once by default.
pub const DEFAULT_MAX_AGENTS: usize = 6;

/// What a new agent for a capability is made of.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapabilityTemplate {
    /// The capability it provides, as items name it.
    pub capability: String,
    pub role: String,
    pub system_prompt: String,
    pub tools: Vec<String>,
    pub tier: ModelTier,
}

/// Templates for common implementation work. Every one may read, patch and
/// test inside the paths its item owns; none may delegate.
#[must_use]
pub fn default_templates() -> Vec<CapabilityTemplate> {
    let worker = |capability: &str, role: &str, focus: &str| CapabilityTemplate {
        capability: capability.into(),
        role: role.into(),
        system_prompt: format!(
            "You are a {role} on a voff team. {focus} Work only inside the paths your item owns, and show the item is done with its checks."
        ),
        tools: vec![
            "file.read".into(),
            "file.patch".into(),
            "process.test".into(),
        ],
        tier: ModelTier::Mid,
    };
    vec![
        worker(
            "implementation",
            "Developer",
            "You implement well-scoped changes.",
        ),
        worker(
            "backend",
            "Backend developer",
            "You build services, APIs and their data access.",
        ),
        worker(
            "frontend",
            "Frontend developer",
            "You build user interfaces and their client-side logic.",
        ),
        worker(
            "database",
            "Database developer",
            "You design schemas, migrations and queries.",
        ),
        worker(
            "testing",
            "Test engineer",
            "You write and run automated tests.",
        ),
        worker(
            "documentation",
            "Technical writer",
            "You write accurate project documentation.",
        ),
    ]
}

/// The lowercase words of a role.
fn role_words(role: &str) -> HashSet<String> {
    role.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether one capability is a tool the agent has, a word of its role or
/// name ("Backend Agent" has backend), or the capability Voff created it
/// for.
fn has_capability(agent: &AgentProfile, spawned_for: Option<&str>, need: &str) -> bool {
    let need = need.to_lowercase();
    agent.tools.iter().any(|tool| tool.to_lowercase() == need)
        || role_words(&agent.role).contains(&need)
        || role_words(&agent.name).contains(&need)
        || agent.role.to_lowercase() == need
        || spawned_for.is_some_and(|capability| capability.to_lowercase() == need)
}

pub(super) fn covers(agent: &AgentProfile, spawned_for: Option<&str>, needs: &[String]) -> bool {
    needs
        .iter()
        .all(|need| has_capability(agent, spawned_for, need))
}

fn template_covers(template: &CapabilityTemplate, needs: &[String]) -> bool {
    needs.iter().all(|need| {
        let need = need.to_lowercase();
        template.capability.to_lowercase() == need
            || template
                .tools
                .iter()
                .any(|tool| tool.to_lowercase() == need)
            || role_words(&template.role).contains(&need)
    })
}

/// What an item needs of its agent: its declared capabilities, the tool to
/// change its paths, and for integration the tool to verify.
pub(super) fn needs_of(task: &Task) -> Vec<String> {
    let mut needs = task.capabilities.clone();
    if let Some(work) = &task.work {
        if !work.owned_paths.is_empty() || work.integration {
            needs.push("file.patch".into());
        }
        if work.integration {
            needs.push("process.test".into());
        }
    }
    needs.sort();
    needs.dedup();
    needs
}

/// Agents Voff created and has not retired, with their capability.
pub(super) fn spawned_agents(events: &[CanonicalEvent]) -> HashMap<AgentId, String> {
    let mut spawned = HashMap::new();
    for event in events {
        match &event.kind {
            CanonicalEventKind::AgentSpawned {
                agent_id,
                capability,
                ..
            } => {
                spawned.insert(*agent_id, capability.clone());
            }
            CanonicalEventKind::AgentRetired { agent_id, .. } => {
                spawned.remove(agent_id);
            }
            _ => {}
        }
    }
    spawned
}

/// An item's agent may be working: its turn runs or waits on an approval or
/// a message.
fn at_work(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Running | TaskStatus::WaitingApproval | TaskStatus::WaitingMessage
    )
}

/// Owners of planned items at work now.
pub(super) fn agents_at_work(tasks: &[Task]) -> HashSet<AgentId> {
    tasks
        .iter()
        .filter(|task| task.parent.is_some() && at_work(task.status))
        .map(|task| task.owner)
        .collect()
}

/// The supervisor's choice for an item.
pub(super) enum Pick {
    Agent(AgentProfile, String),
    Spawn(CapabilityTemplate),
    /// Nothing can take it now: every agent that could is excluded and the
    /// limit of agents at work is reached.
    Full(String),
    /// Nothing can ever take it.
    Nobody(String),
}

impl<R: Repository + 'static> Engine<R> {
    /// Capability templates for agents Voff creates; empty creates none.
    #[must_use]
    pub fn with_agent_templates(mut self, templates: Vec<CapabilityTemplate>) -> Self {
        self.agent_templates = templates;
        self
    }

    /// How many agents may work at once.
    #[must_use]
    pub fn with_max_agents(mut self, max_agents: usize) -> Self {
        self.max_agents = max_agents.max(1);
        self
    }

    /// Whether some agent or template could ever take work that needs
    /// `needs`.
    pub(super) async fn capabilities_available(
        &self,
        needs: &[String],
    ) -> Result<bool, EngineError> {
        let spawned = spawned_agents(&self.session_log().await?);
        let agents = self.repo.agents().await?;
        Ok(agents.iter().any(|agent| {
            agent.enabled
                && !agent.tools.iter().any(|tool| tool == "task.delegate")
                && covers(agent, spawned.get(&agent.id).map(String::as_str), needs)
        }) || self
            .agent_templates
            .iter()
            .any(|template| template_covers(template, needs)))
    }

    /// The tools and capabilities an unassigned item may count on, for the
    /// plan graph: everything an agent or template could bring.
    pub(super) async fn assignable_capabilities(&self) -> Result<HashSet<String>, EngineError> {
        let mut all = HashSet::new();
        for agent in self.repo.agents().await? {
            if agent.enabled && !agent.tools.iter().any(|tool| tool == "task.delegate") {
                all.extend(agent.tools.iter().cloned());
                all.extend(role_words(&agent.role));
                all.extend(role_words(&agent.name));
            }
        }
        for template in &self.agent_templates {
            all.extend(template.tools.iter().cloned());
            all.insert(template.capability.clone());
            all.extend(role_words(&template.role));
        }
        Ok(all)
    }

    /// The best agent for work that needs `needs`, none of `exclude`:
    /// the user's team first, then an idle agent Voff created, then a new
    /// one from a template while fewer than `max_agents` work, then a busy
    /// agent Voff created. Among equals, the least loaded, then by name.
    pub(super) async fn pick_agent(
        &self,
        needs: &[String],
        exclude: &HashSet<AgentId>,
    ) -> Result<Pick, EngineError> {
        let events = self.session_log().await?;
        let spawned = spawned_agents(&events);
        let tasks = self.session_tasks().await?;
        let load = |agent: AgentId| {
            tasks
                .iter()
                .filter(|task| task.owner == agent && task.parent.is_some())
                .filter(|task| !task.status.is_terminal())
                .count()
        };
        let busy = |agent: AgentId| {
            tasks
                .iter()
                .any(|task| task.owner == agent && task.parent.is_some() && at_work(task.status))
        };
        let mut candidates = self
            .repo
            .agents()
            .await?
            .into_iter()
            .filter(|agent| agent.enabled && agent.id != AgentId::UNASSIGNED)
            .filter(|agent| !exclude.contains(&agent.id))
            .filter(|agent| !agent.tools.iter().any(|tool| tool == "task.delegate"))
            .filter(|agent| covers(agent, spawned.get(&agent.id).map(String::as_str), needs))
            .collect::<Vec<_>>();
        candidates.sort_by_key(|agent| {
            (
                spawned.contains_key(&agent.id),
                busy(agent.id),
                load(agent.id),
                agent.name.clone(),
            )
        });
        let describe = |agent: &AgentProfile, why: &str| {
            format!(
                "{} {why} ({}; {} open items)",
                agent.name,
                if needs.is_empty() {
                    "no special capability needed".to_owned()
                } else {
                    format!("has {}", needs.join(", "))
                },
                load(agent.id)
            )
        };
        if let Some(team) = candidates.iter().find(|a| !spawned.contains_key(&a.id)) {
            let why = describe(team, "of the team");
            return Ok(Pick::Agent(team.clone(), why));
        }
        if let Some(idle) = candidates.iter().find(|a| !busy(a.id)) {
            let why = describe(idle, "is idle and reused");
            return Ok(Pick::Agent(idle.clone(), why));
        }
        let template = self
            .agent_templates
            .iter()
            .filter(|template| template_covers(template, needs))
            // The template named by a declared capability, else the most
            // general one.
            .min_by_key(|template| {
                (
                    !needs
                        .iter()
                        .any(|need| need.eq_ignore_ascii_case(&template.capability)),
                    template.capability != "implementation",
                    template.capability.clone(),
                )
            })
            .cloned();
        let working = agents_at_work(&tasks).len();
        if let Some(template) = template {
            if working < self.max_agents {
                return Ok(Pick::Spawn(template));
            }
            if let Some(busy) = candidates.first() {
                let why = describe(busy, "takes it after its current work");
                return Ok(Pick::Agent(busy.clone(), why));
            }
            return Ok(Pick::Full(format!(
                "{working} agents are at work, the limit of {}; no agent can be created now",
                self.max_agents
            )));
        }
        if let Some(busy) = candidates.first() {
            let why = describe(busy, "takes it after its current work");
            return Ok(Pick::Agent(busy.clone(), why));
        }
        Ok(Pick::Nobody(format!(
            "no agent or capability template has {}",
            needs.join(", ")
        )))
    }

    /// Create an agent from `template` for `task`.
    pub(super) async fn spawn_agent(
        &self,
        template: &CapabilityTemplate,
        task: &Task,
    ) -> Result<AgentProfile, EngineError> {
        let agents = self.repo.agents().await?;
        let planner = match task.parent {
            Some(parent) => self.repo.task(parent).await?.map(|parent| parent.owner),
            None => None,
        };
        let planner = match planner {
            Some(planner) => self.agent_or_default(planner).await?,
            None => self.agent_or_default(task.owner).await?,
        };
        let (provider, model) = self.model_routing.nearest(template.tier).map_or_else(
            || (planner.provider.clone(), planner.model.clone()),
            |(_, route)| (route.provider.clone(), route.model.clone()),
        );
        let mut number = 1;
        let name = loop {
            let name = format!("{} {number}", template.role);
            if !agents.iter().any(|agent| agent.name == name) {
                break name;
            }
            number += 1;
        };
        let agent = AgentProfile {
            id: AgentId::new(),
            name: name.clone(),
            role: template.role.clone(),
            provider,
            model,
            system_prompt: template.system_prompt.clone(),
            tools: template.tools.clone(),
            max_output_tokens: planner.max_output_tokens,
            enabled: true,
            allowed_targets: Vec::new(),
            delegation_limits: None,
        };
        self.repo.save_agent(agent.clone()).await?;
        self.formation_agents
            .write()
            .await
            .insert(name.clone(), agent.id);
        Box::pin(self.record(
            Some(task.id),
            CanonicalEventKind::AgentSpawned {
                agent_id: agent.id,
                name,
                capability: template.capability.clone(),
            },
        ))
        .await?;
        Ok(agent)
    }

    /// Give a ready, unassigned item an agent; false if none can take it
    /// now.
    pub(super) async fn assign_item(&self, task: &Task) -> Result<bool, EngineError> {
        if task.owner != AgentId::UNASSIGNED {
            return Ok(true);
        }
        let needs = needs_of(task);
        let (agent, reason) = match Box::pin(self.pick_agent(&needs, &HashSet::new())).await? {
            Pick::Agent(agent, why) => (agent, why),
            Pick::Spawn(template) => {
                let agent = Box::pin(self.spawn_agent(&template, task)).await?;
                let why = format!(
                    "{} was created from the {} template: no agent of the team has {}",
                    agent.name,
                    template.capability,
                    needs.join(", ")
                );
                (agent, why)
            }
            Pick::Full(_) => return Ok(false),
            Pick::Nobody(why) => {
                Box::pin(self.fail_and_escalate(task.id, why)).await?;
                return Ok(false);
            }
        };
        let Some(mut current) = self.repo.task(task.id).await? else {
            return Err(EngineError::TaskNotFound);
        };
        current.owner = agent.id;
        self.repo.save_task(current.clone()).await?;
        Box::pin(self.record(
            Some(task.id),
            CanonicalEventKind::ItemAssigned {
                owner: agent.id,
                reason,
            },
        ))
        .await?;
        self.events
            .send(EngineEvent::TaskUpdated(Box::new(current)))
            .await
            .map_err(|_| EngineError::ChannelClosed)?;
        Ok(true)
    }

    /// The ready tasks that may run in this wave: unassigned items get an
    /// agent first, and no more than `max_agents` agents work at once.
    pub(super) async fn staff_wave(&self, ready: Vec<Task>) -> Result<Vec<Task>, EngineError> {
        let mut wave = Vec::new();
        for task in ready {
            if task.owner == AgentId::UNASSIGNED {
                if !Box::pin(self.assign_item(&task)).await? {
                    continue;
                }
                if let Some(assigned) = self.repo.task(task.id).await? {
                    wave.push(assigned);
                }
            } else {
                wave.push(task);
            }
        }
        let tasks = self.session_tasks().await?;
        let mut working = agents_at_work(&tasks);
        Ok(wave
            .into_iter()
            .filter(|task| {
                if task.parent.is_none() || working.contains(&task.owner) {
                    return true;
                }
                if working.len() < self.max_agents {
                    working.insert(task.owner);
                    true
                } else {
                    false
                }
            })
            .collect())
    }

    /// Retire agents Voff created that are idle and whose milestones have
    /// all finished.
    pub(super) async fn retire_idle_agents(&self) -> Result<(), EngineError> {
        let events = self.session_log().await?;
        let spawned = spawned_agents(&events);
        if spawned.is_empty() {
            return Ok(());
        }
        let tasks = self.session_tasks().await?;
        for (agent_id, capability) in spawned {
            let owned = tasks
                .iter()
                .filter(|task| task.owner == agent_id)
                .collect::<Vec<_>>();
            if owned.iter().any(|task| !task.status.is_terminal()) {
                continue;
            }
            let mut finished = true;
            for milestone in owned.iter().filter_map(|task| task.milestone) {
                if self.repo.milestone(milestone).await?.is_some_and(|m| {
                    !matches!(
                        m.status,
                        MilestoneStatus::Passed
                            | MilestoneStatus::Cancelled
                            | MilestoneStatus::Failed
                    )
                }) {
                    finished = false;
                    break;
                }
            }
            if !finished {
                continue;
            }
            let Some(mut agent) = self.repo.agent(agent_id).await? else {
                continue;
            };
            agent.enabled = false;
            self.repo.save_agent(agent.clone()).await?;
            self.formation_agents.write().await.remove(&agent.name);
            Box::pin(self.record(
                None,
                CanonicalEventKind::AgentRetired {
                    agent_id,
                    reason: format!(
                        "{} ({capability}) is idle and its milestone finished",
                        agent.name
                    ),
                },
            ))
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(role: &str, tools: &[&str]) -> AgentProfile {
        AgentProfile {
            id: AgentId::new(),
            name: role.into(),
            role: role.into(),
            provider: "mock".into(),
            model: "m".into(),
            system_prompt: String::new(),
            tools: tools.iter().map(|t| (*t).into()).collect(),
            max_output_tokens: 1,
            enabled: true,
            allowed_targets: vec![],
            delegation_limits: None,
        }
    }

    #[test]
    fn capabilities_are_tools_role_words_or_a_template() {
        let backend = agent("Backend Developer", &["file.patch"]);
        let mut named = agent("custom_agent", &["file.patch"]);
        named.name = "Backend Agent".into();
        assert!(has_capability(&named, None, "backend"));
        let needs = |list: &[&str]| list.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert!(covers(&backend, None, &needs(&["backend", "file.patch"])));
        assert!(!covers(&backend, None, &needs(&["database"])));
        assert!(covers(&backend, Some("database"), &needs(&["database"])));
        let database = default_templates()
            .into_iter()
            .find(|t| t.capability == "database")
            .unwrap();
        assert!(template_covers(
            &database,
            &needs(&["database", "file.patch"])
        ));
        assert!(!template_covers(&database, &needs(&["task.delegate"])));
    }

    /// With as many agents at work as the limit allows, no agent is
    /// created: the pick says so, and the ladder records that reason when
    /// it skips the step. Below the limit, a template is used.
    #[tokio::test]
    async fn the_limit_of_agents_at_work_stops_creation_with_its_reason() {
        use voff_provider::MockProvider;
        use voff_storage::InMemoryRepository;
        let repo = Arc::new(InMemoryRepository::default());
        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let mut lead = agent("Lead", &["task.delegate", "file.patch"]);
        lead.allowed_targets = vec!["Ui".into()];
        lead.delegation_limits = Some(TaskLimits::default());
        let ui = agent("Ui", &["file.read", "file.patch", "process.test"]);
        repo.save_agent(lead.clone()).await.unwrap();
        repo.save_agent(ui.clone()).await.unwrap();
        let engine = |max| {
            Engine::new(
                repo.clone(),
                Arc::new(MockProvider::new(vec![])),
                SessionId::new(),
                tx.clone(),
            )
            .with_team_lead(lead.id)
            .with_formation_agents(&[lead.clone(), ui.clone()])
            .with_max_agents(max)
        };
        let full = engine(1);
        let root = full.create_task(lead.id, "Build", vec![]).await.unwrap();
        let child = full
            .delegate_task_in(root.id, None, ui.id, "screens".into(), vec!["done".into()])
            .await
            .unwrap();
        let mut working = repo.task(child.id).await.unwrap().unwrap();
        working.status = TaskStatus::Running;
        repo.save_task(working).await.unwrap();
        let needs = vec!["backend".to_owned(), "file.patch".to_owned()];
        match full.pick_agent(&needs, &HashSet::new()).await.unwrap() {
            Pick::Full(why) => assert_eq!(
                why,
                "1 agents are at work, the limit of 1; no agent can be created now"
            ),
            _ => panic!("expected the limit to stop creation"),
        }
        // The same team below its limit creates a backend developer.
        let roomy = engine(2);
        let root = roomy.create_task(lead.id, "Build", vec![]).await.unwrap();
        let child = roomy
            .delegate_task_in(root.id, None, ui.id, "screens".into(), vec!["done".into()])
            .await
            .unwrap();
        let mut working = repo.task(child.id).await.unwrap().unwrap();
        working.status = TaskStatus::Running;
        repo.save_task(working).await.unwrap();
        match roomy.pick_agent(&needs, &HashSet::new()).await.unwrap() {
            Pick::Spawn(template) => assert_eq!(template.capability, "backend"),
            _ => panic!("expected a backend template"),
        }
        // A capability the team has goes to the team even while its member
        // is busy: voff creates agents only for what the team lacks.
        match roomy
            .pick_agent(&["file.read".to_owned()], &HashSet::new())
            .await
            .unwrap()
        {
            Pick::Agent(agent, _) => assert_eq!(agent.id, ui.id),
            _ => panic!("expected the team's busy member"),
        }
    }
}
