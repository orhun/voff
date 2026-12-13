//! The session projection: state derived from the session's event log,
//! kept up to date by applying only the events recorded since the last read.
//!
//! The log is the source of truth. The projection holds the log read so far
//! plus what the engine derives from it again and again (the session's
//! tasks, each task's last recorded status, each task's events). Applying
//! events one batch at a time gives exactly the state a full replay of the
//! same log gives, which `tests::incremental_equals_replay` checks over random
//! logs and batch splits.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use voff_core::{CanonicalEvent, CanonicalEventKind, TaskId, TaskStatus};

#[derive(Clone, Debug, Default)]
pub(crate) struct SessionProjection {
    /// The `seq` of the last applied event; the log holds `seq` 1..=cursor.
    cursor: u64,
    /// The session's log in `seq` order. Shared with readers: a reader keeps
    /// the snapshot it was given while later events extend a copy.
    log: Arc<Vec<CanonicalEvent>>,
    /// Tasks this session created, retried or delegated.
    task_ids: HashSet<TaskId>,
    /// Each task's status after its last recorded transition.
    statuses: HashMap<TaskId, TaskStatus>,
    /// Positions in `log` of each task's events, in order. Its keys are
    /// every task with an event in the session.
    by_task: HashMap<TaskId, Vec<usize>>,
}

impl SessionProjection {
    /// The projection of a whole log, from the first event.
    #[cfg(test)]
    pub(crate) fn replay(log: &[CanonicalEvent]) -> Self {
        let mut projection = Self::default();
        projection.apply(0, log.to_vec(), log.len() as u64);
        projection
    }

    pub(crate) fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Apply a read of the events after `from` (as `events_after` returns
    /// it, ending at `next`). Events already applied by an overlapping read
    /// are skipped, so reads may race and finish in any order.
    pub(crate) fn apply(&mut self, from: u64, events: Vec<CanonicalEvent>, next: u64) {
        // Nothing new, or a read that starts past what is applied (it would
        // leave a gap; the next read fills it in order).
        if next <= self.cursor || from > self.cursor {
            return;
        }
        // The read holds seq from+1..=next; the projection already has up
        // to `cursor`.
        let already = usize::try_from(self.cursor.saturating_sub(from)).unwrap_or(usize::MAX);
        let log = Arc::make_mut(&mut self.log);
        for event in events.into_iter().skip(already) {
            let position = log.len();
            if let Some(task) = event.task_id {
                self.by_task.entry(task).or_default().push(position);
            }
            match &event.kind {
                CanonicalEventKind::TaskCreated
                | CanonicalEventKind::TaskRetried { .. }
                | CanonicalEventKind::TaskDelegated { .. } => {
                    self.task_ids.extend(event.task_id);
                }
                CanonicalEventKind::TaskTransition { to, .. } => {
                    if let Some(task) = event.task_id {
                        self.statuses.insert(task, *to);
                    }
                }
                _ => {}
            }
            log.push(event);
        }
        self.cursor = next;
    }

    /// The log read so far, in `seq` order.
    pub(crate) fn log(&self) -> Arc<Vec<CanonicalEvent>> {
        Arc::clone(&self.log)
    }

    pub(crate) fn task_ids(&self) -> &HashSet<TaskId> {
        &self.task_ids
    }

    /// Every task with an event in the session: whose approvals belong to
    /// the session.
    pub(crate) fn tasks_with_events(&self) -> impl Iterator<Item = TaskId> + '_ {
        self.by_task.keys().copied()
    }

    /// The task's status after its last recorded transition.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn status(&self, task: TaskId) -> Option<TaskStatus> {
        self.statuses.get(&task).copied()
    }

    /// The task's events, in `seq` order.
    pub(crate) fn task_events(&self, task: TaskId) -> impl Iterator<Item = &CanonicalEvent> {
        self.by_task
            .get(&task)
            .into_iter()
            .flatten()
            .map(|&position| &self.log[position])
    }

    /// Compare everything the projection derives; the log by event ID.
    #[cfg(test)]
    fn same_as(&self, other: &Self) -> bool {
        let ids = |p: &Self| p.log.iter().map(|e| e.id).collect::<Vec<_>>();
        self.cursor == other.cursor
            && ids(self) == ids(other)
            && self.task_ids == other.task_ids
            && self.statuses == other.statuses
            && self.by_task == other.by_task
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voff_core::{AgentId, EventId, SessionId};

    /// A small deterministic generator, so a failure can be replayed from
    /// its seed.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).unwrap_or(0)
        }
    }

    const STATUSES: [TaskStatus; 8] = [
        TaskStatus::Queued,
        TaskStatus::Ready,
        TaskStatus::Running,
        TaskStatus::WaitingApproval,
        TaskStatus::Blocked,
        TaskStatus::Completed,
        TaskStatus::Failed,
        TaskStatus::Cancelled,
    ];

    fn random_log(rng: &mut Rng, session: SessionId, len: usize) -> Vec<CanonicalEvent> {
        let tasks = (0..5).map(|_| TaskId::new()).collect::<Vec<_>>();
        let owner = AgentId::new();
        (0..len)
            .map(|_| {
                let task = tasks[rng.below(tasks.len())];
                let other = tasks[rng.below(tasks.len())];
                let kind = match rng.below(7) {
                    0 => CanonicalEventKind::TaskCreated,
                    1 => CanonicalEventKind::TaskRetried {
                        previous: other,
                        retry: task,
                        attempt: 2,
                    },
                    2 => CanonicalEventKind::TaskDelegated {
                        parent: other,
                        child: task,
                        owner,
                    },
                    3 | 4 => CanonicalEventKind::TaskTransition {
                        from: STATUSES[rng.below(STATUSES.len())],
                        to: STATUSES[rng.below(STATUSES.len())],
                    },
                    5 => CanonicalEventKind::TaskCancelled,
                    _ => CanonicalEventKind::TextDelta("text".into()),
                };
                CanonicalEvent {
                    id: EventId::new(),
                    session_id: session,
                    // Some events belong to no task.
                    task_id: (rng.below(6) != 0).then_some(task),
                    created_at: chrono::Utc::now(),
                    kind,
                }
            })
            .collect()
    }

    /// Applying a log in random batches, with reads that overlap what was
    /// already applied and arrive late, gives the state of a full replay.
    #[test]
    fn incremental_equals_replay() {
        for seed in 1..=300_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let session = SessionId::new();
            let len = rng.below(60);
            let log = random_log(&mut rng, session, len);
            let mut incremental = SessionProjection::default();
            let mut read_to = 0_usize;
            while read_to < log.len() {
                // A read may start before what is already applied.
                let from = read_to.saturating_sub(rng.below(4));
                let to = (read_to + 1 + rng.below(8)).min(log.len());
                let batch = log[from..to].to_vec();
                incremental.apply(from as u64, batch, to as u64);
                // A stale read that finishes late changes nothing.
                if rng.below(3) == 0 && from > 0 {
                    let stale = rng.below(from);
                    incremental.apply(stale as u64, log[stale..from].to_vec(), from as u64);
                }
                read_to = to;
            }
            let replayed = SessionProjection::replay(&log);
            assert!(incremental.same_as(&replayed), "seed {seed}");
            // And the derived state is what the log says.
            for event in &log {
                if let (Some(task), CanonicalEventKind::TaskTransition { .. }) =
                    (event.task_id, &event.kind)
                {
                    let last = log.iter().rev().find_map(|e| match e.kind {
                        CanonicalEventKind::TaskTransition { to, .. }
                            if e.task_id == Some(task) =>
                        {
                            Some(to)
                        }
                        _ => None,
                    });
                    assert_eq!(replayed.status(task), last, "seed {seed}");
                }
            }
            for task in replayed.by_task.keys() {
                let expected = log
                    .iter()
                    .filter(|e| e.task_id == Some(*task))
                    .map(|e| e.id)
                    .collect::<Vec<_>>();
                let derived = replayed
                    .task_events(*task)
                    .map(|e| e.id)
                    .collect::<Vec<_>>();
                assert_eq!(derived, expected, "seed {seed}");
            }
        }
    }

    /// A reader keeps its snapshot while later events are applied.
    #[test]
    fn a_snapshot_does_not_change_under_its_reader() {
        let mut rng = Rng(7);
        let log = random_log(&mut rng, SessionId::new(), 10);
        let mut projection = SessionProjection::default();
        projection.apply(0, log[..4].to_vec(), 4);
        let snapshot = projection.log();
        projection.apply(4, log[4..].to_vec(), 10);
        assert_eq!(snapshot.len(), 4);
        assert_eq!(projection.log().len(), 10);
    }
}
