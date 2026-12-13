//! Milestones: a large project is built in ordered stages. Each milestone
//! groups the work items planned for it and ends with gate checks that must
//! pass before the next milestone is planned.
use crate::{DomainError, MilestoneId, TaskId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A runnable check: a program and its arguments, run in the workspace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CheckCommand {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// A work item's own automatic-recovery budget. `None` keeps the engine's
/// default (Phase 0: 3 repairs, 40 turns).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkBudget {
    #[serde(default)]
    pub max_repairs: Option<u32>,
    #[serde(default)]
    pub max_turns: Option<u32>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use MilestoneStatus::*;

    const ALL: [MilestoneStatus; 6] = [Planned, Active, Gating, Passed, Failed, Cancelled];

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
