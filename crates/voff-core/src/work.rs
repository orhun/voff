//! Milestones: a large project is built in ordered stages. Each milestone
//! groups the work items planned for it and ends with gate checks that must
//! pass before the next milestone is planned.
use crate::{AgentId, DomainError, MilestoneId, TaskId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

/// A runnable check: a program and its arguments, run in the workspace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CheckCommand {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// A work item's own automatic-recovery budget. `None` keeps the engine's
/// default (Phase 0: 3 repairs, 40 turns; Phase 4: 2,000,000 tokens).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkBudget {
    #[serde(default)]
    pub max_repairs: Option<u32>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// Input and output tokens the item may spend, reviews of its actions
    /// included.
    #[serde(default)]
    pub max_tokens: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MilestoneStatus {
    /// Planned, waiting for the milestones before it.
    Planned,
    /// Its work items run.
    Active,
    /// Every item is done; the gate checks run.
    Gating,
    /// The gate passed. Terminal.
    Passed,
    /// The gate failed and its repairs ran out; a person decides.
    Failed,
    /// Terminal.
    Cancelled,
}

impl MilestoneStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Passed | Self::Cancelled)
    }
}

/// One stage of a root task's plan.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Milestone {
    pub id: MilestoneId,
    /// The root task whose plan this milestone belongs to.
    pub root: TaskId,
    /// Position in the plan, from 1; milestones run in this order.
    pub order: u16,
    pub title: String,
    /// Checks run on the integrated work once every item is done.
    #[serde(default)]
    pub gate_checks: Vec<CheckCommand>,
    pub status: MilestoneStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Milestone {
    #[must_use]
    pub fn new(
        root: TaskId,
        order: u16,
        title: impl Into<String>,
        gate_checks: Vec<CheckCommand>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: MilestoneId::new(),
            root,
            order,
            title: title.into(),
            gate_checks,
            status: MilestoneStatus::Planned,
            created_at: now,
            updated_at: now,
        }
    }

    /// Planned → Active → Gating → Passed. A failed gate returns the
    /// milestone to Active for its repair items, or to Failed once repairs
    /// are spent; a person can make a Failed milestone Active again. Any
    /// unfinished milestone can be cancelled.
    pub fn transition(&mut self, to: MilestoneStatus) -> Result<(), DomainError> {
        use MilestoneStatus::{Active, Cancelled, Failed, Gating, Passed, Planned};
        let valid = matches!(
            (self.status, to),
            (Planned, Active | Cancelled)
                | (Active, Gating | Failed | Cancelled)
                | (Gating, Passed | Active | Failed | Cancelled)
                | (Failed, Active | Cancelled)
        );
        if !valid {
            return Err(DomainError::InvalidMilestoneTransition {
                from: self.status,
                to,
            });
        }
        self.status = to;
        self.updated_at = Utc::now();
        Ok(())
    }
}

/// One work item as the plan graph sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphItem {
    pub id: TaskId,
    pub milestone: MilestoneId,
    pub owner: AgentId,
    pub capabilities: Vec<String>,
    pub owned_paths: Vec<PathBuf>,
    pub budget: WorkBudget,
    pub state: ItemState,
}

/// What a plan amendment may still do to an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemState {
    /// Not started (Queued or Ready): may be split or cancelled.
    Waiting,
    /// Running, waiting for approval, or stopped for recovery: still live,
    /// but its work is under way.
    Started,
    /// Completed, failed for good or cancelled: no longer runs.
    Done,
}

/// A new item an amendment adds. Its ID is chosen by the caller so the
/// amendment can be applied exactly as validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemSpec {
    pub id: TaskId,
    pub owner: AgentId,
    pub capabilities: Vec<String>,
    pub owned_paths: Vec<PathBuf>,
    pub depends_on: Vec<TaskId>,
    pub budget: WorkBudget,
}

/// A change the planner makes to the plan of the current milestone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Amendment {
    Add {
        milestone: MilestoneId,
        item: ItemSpec,
    },
    /// Replace a waiting item with several: they take over its
    /// prerequisites, and its dependents wait for all of them.
    Split {
        item: TaskId,
        into: Vec<ItemSpec>,
    },
    Cancel {
        item: TaskId,
    },
    Depend {
        item: TaskId,
        on: TaskId,
    },
}

/// The limits every plan must stay within.
#[derive(Clone, Debug)]
pub struct PlanRules {
    /// Live items one milestone may hold (the planner's child limit).
    pub max_items_per_milestone: usize,
    /// Whether the planner may delegate at all (its delegation depth).
    pub can_delegate: bool,
    /// The engine's budget ceilings; an item may only lower them.
    pub max_repairs: u32,
    pub max_turns: u32,
    pub max_tokens: u64,
    /// Each agent's tools.
    pub agent_tools: HashMap<AgentId, HashSet<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error("work item {0} is not in this plan")]
    UnknownItem(TaskId),
    #[error("milestone {0} is not in this plan or has finished")]
    UnknownMilestone(MilestoneId),
    #[error("item {0} already exists")]
    DuplicateItem(TaskId),
    #[error("the dependency would create a cycle")]
    Cycle,
    #[error("an item cannot depend on itself")]
    SelfDependency,
    #[error(
        "depends_on must name items of the same milestone; later milestones wait for earlier ones already"
    )]
    CrossMilestone,
    #[error("items {0} and {1} can run at the same time and claim overlapping owned_paths")]
    OwnershipConflict(TaskId, TaskId),
    #[error("owned_paths must be safe, workspace-relative paths")]
    UnsafePath,
    #[error("the owner of item {item} lacks the {tool} tool")]
    MissingCapability { item: TaskId, tool: String },
    #[error("the owner of item {0} is not a known agent")]
    UnknownOwner(TaskId),
    #[error("a milestone may hold at most {0} live items")]
    TooManyItems(usize),
    #[error("the planner is at its delegation depth limit")]
    DepthLimit,
    #[error("an item budget may lower the engine's limits but not raise them")]
    BudgetTooLarge,
    #[error("item {0} has started or finished; only waiting items can be split or cancelled")]
    NotWaiting(TaskId),
    #[error("item {0} still has live dependents; split it instead, or cancel them first")]
    HasDependents(TaskId),
    #[error("a split needs at least two items")]
    EmptySplit,
}

/// A root task's plan: its milestones' items and their dependencies. Every
/// amendment is checked against the whole graph; a rejected amendment leaves
/// the graph as it was.
#[derive(Clone, Debug)]
pub struct WorkGraph {
    rules: PlanRules,
    /// Milestones that still accept items.
    open_milestones: HashSet<MilestoneId>,
    items: HashMap<TaskId, GraphItem>,
    /// (item, prerequisite)
    dependencies: HashSet<(TaskId, TaskId)>,
}

impl WorkGraph {
    #[must_use]
    pub fn new(rules: PlanRules) -> Self {
        Self {
            rules,
            open_milestones: HashSet::new(),
            items: HashMap::new(),
            dependencies: HashSet::new(),
        }
    }

    /// Load state: a milestone that accepts items.
    pub fn open_milestone(&mut self, milestone: MilestoneId) {
        self.open_milestones.insert(milestone);
    }

    /// Load state: an existing item, as stored.
    pub fn insert_item(&mut self, item: GraphItem) {
        self.items.insert(item.id, item);
    }

    /// Load state: an existing dependency, as stored.
    pub fn insert_dependency(&mut self, item: TaskId, on: TaskId) {
        self.dependencies.insert((item, on));
    }

    pub fn items(&self) -> impl Iterator<Item = &GraphItem> {
        self.items.values()
    }

    #[must_use]
    pub fn dependencies(&self) -> &HashSet<(TaskId, TaskId)> {
        &self.dependencies
    }

    /// Apply `amendment` if the resulting plan is valid.
    pub fn amend(&mut self, amendment: &Amendment) -> Result<(), PlanError> {
        if !self.rules.can_delegate {
            return Err(PlanError::DepthLimit);
        }
        let mut next = self.clone();
        next.apply(amendment)?;
        next.check()?;
        *self = next;
        Ok(())
    }

    fn add(&mut self, milestone: MilestoneId, spec: &ItemSpec) -> Result<(), PlanError> {
        if self.items.contains_key(&spec.id) {
            return Err(PlanError::DuplicateItem(spec.id));
        }
        if !self.open_milestones.contains(&milestone) {
            return Err(PlanError::UnknownMilestone(milestone));
        }
        self.items.insert(
            spec.id,
            GraphItem {
                id: spec.id,
                milestone,
                owner: spec.owner,
                capabilities: spec.capabilities.clone(),
                owned_paths: spec.owned_paths.clone(),
                budget: spec.budget,
                state: ItemState::Waiting,
            },
        );
        for on in &spec.depends_on {
            self.depend(spec.id, *on)?;
        }
        Ok(())
    }

    fn depend(&mut self, item: TaskId, on: TaskId) -> Result<(), PlanError> {
        if item == on {
            return Err(PlanError::SelfDependency);
        }
        let (a, b) = (self.item(item)?, self.item(on)?);
        if a.milestone != b.milestone {
            return Err(PlanError::CrossMilestone);
        }
        self.dependencies.insert((item, on));
        Ok(())
    }

    fn item(&self, id: TaskId) -> Result<&GraphItem, PlanError> {
        self.items.get(&id).ok_or(PlanError::UnknownItem(id))
    }

    fn live_dependents(&self, id: TaskId) -> Vec<TaskId> {
        self.dependencies
            .iter()
            .filter(|(item, on)| *on == id && self.items[item].state != ItemState::Done)
            .map(|(item, _)| *item)
            .collect()
    }

    fn apply(&mut self, amendment: &Amendment) -> Result<(), PlanError> {
        match amendment {
            Amendment::Add { milestone, item } => self.add(*milestone, item),
            Amendment::Depend { item, on } => self.depend(*item, *on),
            Amendment::Cancel { item } => {
                if self.item(*item)?.state != ItemState::Waiting {
                    return Err(PlanError::NotWaiting(*item));
                }
                if !self.live_dependents(*item).is_empty() {
                    return Err(PlanError::HasDependents(*item));
                }
                if let Some(item) = self.items.get_mut(item) {
                    item.state = ItemState::Done;
                }
                Ok(())
            }
            Amendment::Split { item, into } => {
                let original = self.item(*item)?.clone();
                if original.state != ItemState::Waiting {
                    return Err(PlanError::NotWaiting(*item));
                }
                if into.len() < 2 {
                    return Err(PlanError::EmptySplit);
                }
                let prerequisites = self
                    .dependencies
                    .iter()
                    .filter(|(from, _)| from == item)
                    .map(|(_, on)| *on)
                    .collect::<Vec<_>>();
                let dependents = self.live_dependents(*item);
                if let Some(original) = self.items.get_mut(item) {
                    original.state = ItemState::Done;
                }
                // The original's edges move to the items that replace it.
                self.dependencies
                    .retain(|(from, on)| from != item && on != item);
                for spec in into {
                    self.add(original.milestone, spec)?;
                    for on in &prerequisites {
                        self.depend(spec.id, *on)?;
                    }
                    for dependent in &dependents {
                        self.depend(*dependent, spec.id)?;
                    }
                }
                Ok(())
            }
        }
    }

    /// Whether `from` waits, directly or not, for `to`.
    #[must_use]
    pub fn reaches(&self, from: TaskId, to: TaskId) -> bool {
        let mut stack = vec![from];
        let mut seen = HashSet::new();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            for (item, on) in &self.dependencies {
                if *item == node {
                    if *on == to {
                        return true;
                    }
                    stack.push(*on);
                }
            }
        }
        false
    }

    /// Every rule a plan must keep.
    pub fn check(&self) -> Result<(), PlanError> {
        for (item, _) in &self.dependencies {
            if self.reaches(*item, *item) {
                return Err(PlanError::Cycle);
            }
        }
        let live = self
            .items
            .values()
            .filter(|item| item.state != ItemState::Done)
            .collect::<Vec<_>>();
        for item in &live {
            if item.owned_paths.iter().any(|path| !safe_path(path)) {
                return Err(PlanError::UnsafePath);
            }
            let tools = self
                .rules
                .agent_tools
                .get(&item.owner)
                .ok_or(PlanError::UnknownOwner(item.id))?;
            let needs_patch = (!item.owned_paths.is_empty()).then(|| "file.patch".to_owned());
            for tool in item.capabilities.iter().cloned().chain(needs_patch) {
                if !tools.contains(&tool) {
                    return Err(PlanError::MissingCapability {
                        item: item.id,
                        tool,
                    });
                }
            }
            let over = |cap: Option<u32>, ceiling: u32| cap.is_some_and(|cap| cap > ceiling);
            if over(item.budget.max_repairs, self.rules.max_repairs)
                || over(item.budget.max_turns, self.rules.max_turns)
                || item
                    .budget
                    .max_tokens
                    .is_some_and(|cap| cap > self.rules.max_tokens)
            {
                return Err(PlanError::BudgetTooLarge);
            }
        }
        let mut per_milestone = HashMap::<MilestoneId, usize>::new();
        for item in &live {
            *per_milestone.entry(item.milestone).or_default() += 1;
        }
        if per_milestone
            .values()
            .any(|count| *count > self.rules.max_items_per_milestone)
        {
            return Err(PlanError::TooManyItems(self.rules.max_items_per_milestone));
        }
        // Items of one milestone that neither waits for can run together;
        // they must not claim the same paths. Unscoped items run alone.
        for (index, a) in live.iter().enumerate() {
            for b in &live[index + 1..] {
                if a.milestone == b.milestone
                    && !self.reaches(a.id, b.id)
                    && !self.reaches(b.id, a.id)
                    && paths_overlap(&a.owned_paths, &b.owned_paths)
                {
                    return Err(PlanError::OwnershipConflict(a.id, b.id));
                }
            }
        }
        Ok(())
    }
}

/// Whether two path sets share a path or one contains the other's.
#[must_use]
pub fn paths_overlap(a: &[PathBuf], b: &[PathBuf]) -> bool {
    a.iter()
        .any(|x| b.iter().any(|y| x.starts_with(y) || y.starts_with(x)))
}

/// A workspace-relative path that stays in the workspace and out of
/// configuration and credential directories.
#[must_use]
pub fn safe_path(path: &std::path::Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path.components().all(|component| match component {
            std::path::Component::Normal(name) => ![".voff", ".ssh", ".aws", ".codex", ".claude"]
                .iter()
                .any(|denied| name == std::ffi::OsStr::new(denied)),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use MilestoneStatus::*;

    const ALL: [MilestoneStatus; 6] = [Planned, Active, Gating, Passed, Failed, Cancelled];

    /// A small deterministic generator, so a failure replays from its seed.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n.max(1) as u64).unwrap_or(0)
        }
        fn pick<T: Copy>(&mut self, values: &[T]) -> T {
            values[self.below(values.len())]
        }
    }

    const PATHS: [&str; 6] = ["src", "src/db", "src/api", "web", "web/ui", "tests"];

    struct World {
        milestones: Vec<MilestoneId>,
        agents: Vec<AgentId>,
        graph: WorkGraph,
    }

    fn world(rng: &mut Rng) -> World {
        let agents = (0..3).map(|_| AgentId::new()).collect::<Vec<_>>();
        let mut agent_tools = HashMap::new();
        // The last agent cannot patch.
        for (index, agent) in agents.iter().enumerate() {
            let mut tools = HashSet::from(["process.test".to_owned()]);
            if index < 2 {
                tools.insert("file.patch".to_owned());
            }
            agent_tools.insert(*agent, tools);
        }
        let rules = PlanRules {
            max_items_per_milestone: 2 + rng.below(4),
            can_delegate: true,
            max_repairs: 3,
            max_turns: 40,
            max_tokens: 2_000_000,
            agent_tools,
        };
        let mut graph = WorkGraph::new(rules);
        let milestones = (0..2).map(|_| MilestoneId::new()).collect::<Vec<_>>();
        for milestone in &milestones {
            graph.open_milestone(*milestone);
        }
        World {
            milestones,
            agents,
            graph,
        }
    }

    fn random_spec(rng: &mut Rng, world: &World, known: &[TaskId]) -> ItemSpec {
        let owned_paths = (0..rng.below(3))
            .map(|_| PathBuf::from(rng.pick(&PATHS)))
            .collect();
        let depends_on = (0..rng.below(3))
            .filter(|_| !known.is_empty())
            .map(|_| rng.pick(known))
            .collect();
        ItemSpec {
            id: TaskId::new(),
            owner: rng.pick(&world.agents),
            capabilities: if rng.below(4) == 0 {
                vec!["file.patch".into()]
            } else {
                vec![]
            },
            owned_paths,
            depends_on,
            budget: WorkBudget {
                max_repairs: (rng.below(3) == 0).then(|| u32::try_from(rng.below(5)).unwrap_or(0)),
                max_turns: None,
                max_tokens: None,
            },
        }
    }

    fn random_amendment(rng: &mut Rng, world: &World) -> Amendment {
        let known = world.graph.items().map(|item| item.id).collect::<Vec<_>>();
        match rng.below(5) {
            0 | 1 => Amendment::Add {
                milestone: rng.pick(&world.milestones),
                item: random_spec(rng, world, &known),
            },
            2 if !known.is_empty() => Amendment::Split {
                item: rng.pick(&known),
                into: (0..rng.below(4))
                    .map(|_| random_spec(rng, world, &known))
                    .collect(),
            },
            3 if !known.is_empty() => Amendment::Cancel {
                item: rng.pick(&known),
            },
            _ if !known.is_empty() => Amendment::Depend {
                item: rng.pick(&known),
                on: rng.pick(&known),
            },
            _ => Amendment::Add {
                milestone: world.milestones[0],
                item: random_spec(rng, world, &known),
            },
        }
    }

    /// An oracle independent of `WorkGraph::check`: depth-first search for
    /// a cycle over the raw edges.
    fn has_cycle(graph: &WorkGraph) -> bool {
        fn visit(
            node: TaskId,
            edges: &HashSet<(TaskId, TaskId)>,
            on_stack: &mut HashSet<TaskId>,
            done: &mut HashSet<TaskId>,
        ) -> bool {
            if on_stack.contains(&node) {
                return true;
            }
            if !done.insert(node) {
                return false;
            }
            on_stack.insert(node);
            let found = edges
                .iter()
                .filter(|(from, _)| *from == node)
                .any(|(_, to)| visit(*to, edges, on_stack, done));
            on_stack.remove(&node);
            found
        }
        let mut done = HashSet::new();
        graph.items().any(|item| {
            visit(
                item.id,
                graph.dependencies(),
                &mut HashSet::new(),
                &mut done,
            )
        })
    }

    /// Whether two live items of one milestone, neither waiting for the
    /// other, claim overlapping paths. Uses its own transitive closure.
    fn has_ownership_conflict(graph: &WorkGraph) -> bool {
        let items = graph
            .items()
            .filter(|item| item.state != ItemState::Done)
            .collect::<Vec<_>>();
        let mut closure = graph.dependencies().clone();
        loop {
            let extra = closure
                .iter()
                .flat_map(|(a, b)| {
                    closure
                        .iter()
                        .filter(move |(c, _)| c == b)
                        .map(move |(_, d)| (*a, *d))
                })
                .filter(|edge| !closure.contains(edge))
                .collect::<Vec<_>>();
            if extra.is_empty() {
                break;
            }
            closure.extend(extra);
        }
        items.iter().enumerate().any(|(index, a)| {
            items[index + 1..].iter().any(|b| {
                a.milestone == b.milestone
                    && !closure.contains(&(a.id, b.id))
                    && !closure.contains(&(b.id, a.id))
                    && a.owned_paths.iter().any(|x| {
                        b.owned_paths
                            .iter()
                            .any(|y| x.starts_with(y) || y.starts_with(x))
                    })
            })
        })
    }

    fn snapshot(graph: &WorkGraph) -> (Vec<GraphItem>, Vec<(TaskId, TaskId)>) {
        let mut items = graph.items().cloned().collect::<Vec<_>>();
        items.sort_by_key(|item| item.id.to_string());
        let mut edges = graph.dependencies().iter().copied().collect::<Vec<_>>();
        edges.sort_by_key(|(a, b)| (a.to_string(), b.to_string()));
        (items, edges)
    }

    /// Random amendment sequences never leave a cycle, two concurrently
    /// runnable items with overlapping paths, an owner without a needed
    /// tool, a budget above the engine's, or too many items. A rejected
    /// amendment changes nothing.
    #[test]
    fn random_amendments_keep_the_plan_valid() {
        let mut accepted = 0;
        let mut rejected = 0;
        for seed in 1..=400_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut world = world(&mut rng);
            for _ in 0..30 {
                let amendment = random_amendment(&mut rng, &world);
                let before = snapshot(&world.graph);
                match world.graph.amend(&amendment) {
                    Ok(()) => accepted += 1,
                    Err(_) => {
                        rejected += 1;
                        assert_eq!(snapshot(&world.graph), before, "seed {seed}");
                    }
                }
                let graph = &world.graph;
                assert!(!has_cycle(graph), "seed {seed}: cycle after {amendment:?}");
                assert!(
                    !has_ownership_conflict(graph),
                    "seed {seed}: overlapping owned_paths after {amendment:?}"
                );
                let live = graph.items().filter(|i| i.state != ItemState::Done);
                for item in live {
                    let tools = &graph.rules.agent_tools[&item.owner];
                    assert!(
                        item.capabilities.iter().all(|c| tools.contains(c)),
                        "seed {seed}"
                    );
                    assert!(
                        item.owned_paths.is_empty() || tools.contains("file.patch"),
                        "seed {seed}"
                    );
                    assert!(
                        item.budget.max_repairs.is_none_or(|r| r <= 3),
                        "seed {seed}"
                    );
                }
                for milestone in &world.milestones {
                    let count = graph
                        .items()
                        .filter(|i| i.milestone == *milestone && i.state != ItemState::Done)
                        .count();
                    assert!(count <= graph.rules.max_items_per_milestone, "seed {seed}");
                }
            }
        }
        // The generator exercises both outcomes.
        assert!(accepted > 1000 && rejected > 1000, "{accepted}/{rejected}");
    }

    fn spec(owner: AgentId, paths: &[&str], depends_on: &[TaskId]) -> ItemSpec {
        ItemSpec {
            id: TaskId::new(),
            owner,
            capabilities: vec![],
            owned_paths: paths.iter().map(PathBuf::from).collect(),
            depends_on: depends_on.to_vec(),
            budget: WorkBudget::default(),
        }
    }

    #[test]
    fn each_rule_names_its_reason() {
        let mut rng = Rng(3);
        let mut world = world(&mut rng);
        let [patcher, _, reader] = world.agents[..] else {
            unreachable!()
        };
        world.graph.rules.max_items_per_milestone = 10;
        let (m1, m2) = (world.milestones[0], world.milestones[1]);
        let a = spec(patcher, &["src/db"], &[]);
        world
            .graph
            .amend(&Amendment::Add {
                milestone: m1,
                item: a.clone(),
            })
            .unwrap();
        let overlap = spec(patcher, &["src"], &[]);
        assert!(matches!(
            world.graph.amend(&Amendment::Add {
                milestone: m1,
                item: overlap
            }),
            Err(PlanError::OwnershipConflict(..))
        ));
        // The same paths are fine once one waits for the other, or in the
        // next milestone.
        let after = spec(patcher, &["src"], &[a.id]);
        world
            .graph
            .amend(&Amendment::Add {
                milestone: m1,
                item: after.clone(),
            })
            .unwrap();
        world
            .graph
            .amend(&Amendment::Add {
                milestone: m2,
                item: spec(patcher, &["src"], &[]),
            })
            .unwrap();
        assert_eq!(
            world.graph.amend(&Amendment::Depend {
                item: a.id,
                on: after.id
            }),
            Err(PlanError::Cycle)
        );
        let other = spec(patcher, &["tests"], &[]);
        world
            .graph
            .amend(&Amendment::Add {
                milestone: m2,
                item: other.clone(),
            })
            .unwrap();
        assert_eq!(
            world.graph.amend(&Amendment::Depend {
                item: a.id,
                on: other.id
            }),
            Err(PlanError::CrossMilestone)
        );
        let reader_patch = spec(reader, &["web"], &[]);
        assert!(matches!(
            world.graph.amend(&Amendment::Add {
                milestone: m1,
                item: reader_patch
            }),
            Err(PlanError::MissingCapability { .. })
        ));
        let mut rich = spec(patcher, &[], &[]);
        rich.budget.max_turns = Some(41);
        assert_eq!(
            world.graph.amend(&Amendment::Add {
                milestone: m1,
                item: rich
            }),
            Err(PlanError::BudgetTooLarge)
        );
        let mut costly = spec(patcher, &[], &[]);
        costly.budget.max_tokens = Some(2_000_001);
        assert_eq!(
            world.graph.amend(&Amendment::Add {
                milestone: m1,
                item: costly
            }),
            Err(PlanError::BudgetTooLarge)
        );
        assert_eq!(
            world.graph.amend(&Amendment::Cancel { item: a.id }),
            Err(PlanError::HasDependents(a.id))
        );
        assert_eq!(
            world.graph.amend(&Amendment::Add {
                milestone: m1,
                item: spec(patcher, &["../outside"], &[])
            }),
            Err(PlanError::UnsafePath)
        );
        world.graph.rules.can_delegate = false;
        assert_eq!(
            world.graph.amend(&Amendment::Cancel { item: after.id }),
            Err(PlanError::DepthLimit)
        );
    }

    /// A split hands the original's prerequisites and dependents to the
    /// new items and drops the original's edges.
    #[test]
    fn a_split_rewires_the_original_edges() {
        let mut rng = Rng(5);
        let mut world = world(&mut rng);
        let owner = world.agents[0];
        let m1 = world.milestones[0];
        world.graph.rules.max_items_per_milestone = 10;
        let first = spec(owner, &["src/db"], &[]);
        let middle = spec(owner, &["src/api"], &[first.id]);
        let last = spec(owner, &["web"], &[middle.id]);
        for item in [&first, &middle, &last] {
            world
                .graph
                .amend(&Amendment::Add {
                    milestone: m1,
                    item: item.clone(),
                })
                .unwrap();
        }
        let left = spec(owner, &["src/api/a"], &[]);
        let right = spec(owner, &["src/api/b"], &[]);
        world
            .graph
            .amend(&Amendment::Split {
                item: middle.id,
                into: vec![left.clone(), right.clone()],
            })
            .unwrap();
        let edges = world.graph.dependencies();
        assert!(
            !edges
                .iter()
                .any(|(a, b)| *a == middle.id || *b == middle.id)
        );
        for part in [left.id, right.id] {
            assert!(edges.contains(&(part, first.id)));
            assert!(edges.contains(&(last.id, part)));
        }
    }

    #[test]
    fn milestone_transitions_follow_the_table() {
        let allowed = [
            (Planned, Active),
            (Planned, Cancelled),
            (Active, Gating),
            (Active, Failed),
            (Active, Cancelled),
            (Gating, Passed),
            (Gating, Active),
            (Gating, Failed),
            (Gating, Cancelled),
            (Failed, Active),
            (Failed, Cancelled),
        ];
        for from in ALL {
            for to in ALL {
                let mut milestone = Milestone::new(TaskId::new(), 1, "m", vec![]);
                milestone.status = from;
                assert_eq!(
                    milestone.transition(to).is_ok(),
                    allowed.contains(&(from, to)),
                    "{from:?} -> {to:?}"
                );
            }
        }
        assert!(Passed.is_terminal() && Cancelled.is_terminal());
        assert!(!Failed.is_terminal(), "a person can resume a failed gate");
    }
}
