//! Regression tests for the Phase 0 audit experiments on stalled work and
//! endless repair loops (EXP-1, EXP-3, EXP-7, EXP-8, and a restart). Each
//! test reproduces the experiment's scenario and asserts the fixed behavior.
mod common;
use common::*;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use voff_core::*;
use voff_storage::Repository;

async fn wait_for(f: &Fixture, id: TaskId, status: TaskStatus, within: Duration) {
    if tokio::time::timeout(within, async {
        while f.status(id).await != status {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_err()
    {
        panic!("task did not reach {status:?}\n{}", f.dump().await);
    }
}

/// The scripted team finishes the default plan end to end.
#[tokio::test]
async fn the_default_team_completes_its_plan() {
    let f = fixture(Options::default(), |_| None).await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
}

/// EXP-1: a review that fails temporarily used to leave the work stalled
/// until the user acted again. The engine's supervisor retries it once the
/// retry delay passes, and the work completes on its own.
#[tokio::test]
async fn exp1_supervisor_resumes_after_a_transient_review_failure() {
    let f = fixture(
        Options {
            review_retry_delay: Duration::from_millis(200),
            heartbeat_period: Some(Duration::from_millis(50)),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::ActionReview(action), _)
                if action == "file.patch" && objective(c.task) == "api" && c.nth == 0 =>
            {
                Some(invalid_review())
            }
            _ => None,
        },
    )
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    // The user's drain ended with the review due later: before the fix,
    // nothing ever came back to it.
    let api = f.child(root.id, "api").await;
    assert_eq!(
        api.status,
        TaskStatus::WaitingApproval,
        "{}",
        f.dump().await
    );
    assert_ne!(f.status(root.id).await, TaskStatus::Completed);
    assert!(f.engine.has_background_work().await.unwrap());

    let cancel = CancellationToken::new();
    let heartbeat = f.engine.spawn_heartbeat(3, cancel.clone()).unwrap();
    wait_for(&f, root.id, TaskStatus::Completed, Duration::from_secs(10)).await;
    cancel.cancel();
    heartbeat.await.unwrap();
    assert!(!f.engine.has_background_work().await.unwrap());
}

/// EXP-1: the supervisor also reacts to events, not only to its period. A
/// task made ready outside any user-driven drain starts at once, even with a
/// one-minute period.
#[tokio::test]
async fn exp1_supervisor_wakes_on_every_event() {
    let f = fixture(
        Options {
            heartbeat_period: Some(Duration::from_secs(60)),
            review_retry_delay: Duration::from_secs(60),
            ..Options::default()
        },
        |_| None,
    )
    .await;
    let cancel = CancellationToken::new();
    let heartbeat = f.engine.spawn_heartbeat(3, cancel.clone()).unwrap();
    // A second supervisor for the same engine is refused.
    assert!(f.engine.spawn_heartbeat(3, cancel.clone()).is_none());
    let root = f.start("Build the app").await;
    wait_for(&f, root.id, TaskStatus::Completed, Duration::from_secs(10)).await;
    cancel.cancel();
    heartbeat.await.unwrap();
}

/// Without automatic review the user drives every step: no supervisor runs.
#[tokio::test]
async fn no_supervisor_runs_without_automatic_review() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Arc::new(voff_storage::InMemoryRepository::default());
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let engine = Arc::new(
        voff_engine::Engine::new(
            repo,
            Arc::new(voff_provider::MockProvider::success("ok")),
            SessionId::new(),
            tx,
        )
        .with_safe_workflow(dir.path())
        .unwrap(),
    );
    assert!(
        engine
            .spawn_heartbeat(1, CancellationToken::new())
            .is_none()
    );
    assert!(!engine.has_background_work().await.unwrap());
}

fn escalation(events: &[CanonicalEvent], task: TaskId) -> Option<String> {
    events.iter().find_map(|e| match &e.kind {
        CanonicalEventKind::Escalated { reason } if e.task_id == Some(task) => Some(reason.clone()),
        _ => None,
    })
}

/// Phase 4 (B): a root task that spends its budgets is not handed to a
/// person at once. Without model tiers its stronger-model step is skipped,
/// it runs once more in a new session with fresh budgets, and only then a
/// person decides. The task's events before and after that new session:
/// each part shows the Phase 0 budget on its own.
fn root_ladder_halves(
    events: &[CanonicalEvent],
    task: TaskId,
) -> (Vec<CanonicalEvent>, Vec<CanonicalEvent>) {
    let own = events
        .iter()
        .filter(|e| e.task_id == Some(task))
        .cloned()
        .collect::<Vec<_>>();
    let steps = own
        .iter()
        .filter_map(|e| match e.kind {
            CanonicalEventKind::LadderStep { step, taken, .. } => Some((step, taken)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        steps,
        [
            (EscalationStep::StrongerModel, false),
            (EscalationStep::NewSession, true),
            (EscalationStep::Person, true),
        ]
    );
    let at = own
        .iter()
        .position(|e| {
            matches!(
                e.kind,
                CanonicalEventKind::LadderStep {
                    step: EscalationStep::NewSession,
                    ..
                }
            )
        })
        .unwrap();
    (own[..at].to_vec(), own[at..].to_vec())
}

fn repairs_in(events: &[CanonicalEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e.kind, CanonicalEventKind::WorkRetrying { .. }))
        .count()
}

fn turns(events: &[CanonicalEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e.kind, CanonicalEventKind::ProviderStarted))
        .count()
}

/// EXP-8: a worker that reports the same blocker after every repair used to
/// be repaired forever. Each attempt makes progress (a new accepted patch),
/// so only the repair budget ends it: three repairs, then the task fails
/// and is escalated.
#[tokio::test]
async fn exp8_repeated_blockers_stop_at_the_repair_budget() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth % 2 == 0 => {
            Some(patch("api/value.txt", &format!("value={}", c.nth)))
        }
        (Kind::Work, "Lead") => Some(blocked("The api schema is still unclear.")),
        _ => None,
    })
    .await;
    let api = f.start("api").await;
    f.drive(api.id).await;
    f.settle().await;
    let events = f.events().await;
    assert_eq!(
        f.status(api.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    // Each step of the root's ladder has the repair budget on its own:
    // three repairs, then the new session's three, then a person.
    let (before, after) = root_ladder_halves(&events, api.id);
    assert_eq!(repairs_in(&before), 3);
    assert_eq!(repairs_in(&after), 3);
    assert!(
        escalation(&events, api.id)
            .is_some_and(|reason| reason.starts_with(voff_engine::REPAIR_BUDGET_PREFIX)),
        "{}",
        f.dump().await
    );
    // Four attempts of patch + blocker; the spent budget runs no fifth.
    assert_eq!(turns(&before), 8);
    // The new session: three attempts, its first repair being the step's.
    assert_eq!(f.team.task_calls(api.id, &Kind::Work).await, 14);
    assert!(!f.engine.has_background_work().await.unwrap());
}

/// A repair used to reuse the approval of the previous recovery review: the
/// approval was recorded after the repair started, so it landed inside the
/// repaired attempt and every second blocker was repaired without a review.
/// Every repair must now follow its own approved review, recorded after the
/// recovery request it answers.
#[tokio::test]
async fn every_recovery_is_reviewed() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth % 2 == 0 => {
            Some(patch("api/value.txt", &format!("value={}", c.nth)))
        }
        (Kind::Work, "Lead") => Some(blocked("The api schema is still unclear.")),
        _ => None,
    })
    .await;
    let api = f.start("api").await;
    f.drive(api.id).await;
    f.settle().await;
    let events = f.events().await;
    let own = events
        .iter()
        .filter(|event| event.task_id == Some(api.id))
        .collect::<Vec<_>>();
    let mut repairs_seen = 0;
    let mut reviewed = false;
    for event in &own {
        match &event.kind {
            CanonicalEventKind::WorkRecoveryRequested { .. } => reviewed = false,
            CanonicalEventKind::LeadReviewFinished {
                approval_id: None,
                approved: true,
                ..
            } => reviewed = true,
            CanonicalEventKind::WorkRetrying { .. } => {
                assert!(
                    reviewed,
                    "repair {} ran without a review of its own\n{}",
                    repairs_seen + 1,
                    f.dump().await
                );
                repairs_seen += 1;
                reviewed = false;
            }
            _ => {}
        }
    }
    // Three repairs before the root's new session and three in it, the
    // step's own repair included: each after a review of its own.
    assert_eq!(repairs_seen, 6, "{}", f.dump().await);
    assert_eq!(
        f.team.task_calls(api.id, &Kind::RecoveryReview).await,
        6,
        "{}",
        f.dump().await
    );
}

/// EXP-3: a reviewer that rejects every revision used to send the worker
/// back for another revision forever. A rejected revision is no new
/// evidence, so after three such attempts the task fails and is escalated
/// (before its repair budget is even spent).
#[tokio::test]
async fn exp3_rejected_revisions_stop_without_progress() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(patch("api/value.txt", &format!("value={}", c.nth))),
        (Kind::ActionReview(action), _) if action == "file.patch" => Some(deny(&format!(
            "Revision {} still misses the contract.",
            c.nth
        ))),
        _ => None,
    })
    .await;
    let api = f.start("api").await;
    f.drive(api.id).await;
    f.settle().await;
    let events = f.events().await;
    assert_eq!(
        f.status(api.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    let (before, after) = root_ladder_halves(&events, api.id);
    assert_eq!(repairs_in(&before), 2);
    assert_eq!(turns(&before), 3);
    // The new session gets three attempts of its own, then a person.
    assert_eq!(repairs_in(&after), 3);
    assert!(
        escalation(&events, api.id)
            .is_some_and(|reason| reason.starts_with(voff_engine::NO_PROGRESS_PREFIX)),
        "{}",
        f.dump().await
    );
    assert_eq!(f.team.task_calls(api.id, &Kind::Work).await, 6);
    assert!(!f.engine.has_background_work().await.unwrap());
}

/// A worker that never finishes (every turn proposes a new accepted patch)
/// used to run without end. Its turn budget fails and escalates it.
#[tokio::test]
async fn turn_cap_fails_and_escalates() {
    const TURNS: u32 = 5;
    let f = fixture(
        Options {
            max_turns: Some(TURNS),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") => Some(patch("api/value.txt", &format!("value={}", c.nth))),
            _ => None,
        },
    )
    .await;
    let api = f.start("api").await;
    f.drive(api.id).await;
    f.settle().await;
    let events = f.events().await;
    assert_eq!(
        f.status(api.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    assert!(
        escalation(&events, api.id)
            .is_some_and(|reason| reason.starts_with(voff_engine::TURN_BUDGET_PREFIX)),
        "{}",
        f.dump().await
    );
    assert_eq!(f.team.task_calls(api.id, &Kind::Work).await, TURNS as usize);
    assert!(!f.engine.has_background_work().await.unwrap());
}

/// The defaults are three repairs and forty turns, and both are configurable.
#[test]
fn budgets_default_to_three_repairs_and_forty_turns() {
    assert_eq!(voff_engine::DEFAULT_MAX_REPAIRS, 3);
    assert_eq!(voff_engine::DEFAULT_MAX_TURNS, 40);
}

fn provider_exhausted() -> Response {
    Err(voff_provider::ProviderError {
        kind: voff_provider::ProviderErrorKind::Authentication,
        message: "provider login expired".into(),
        retryable: false,
    })
}

/// EXP-7 (Blocked): an implementation that blocked used to fail its
/// integration at once, which also blocked the parent, so the
/// implementation's own repair could never run. Here the implementation's
/// recovery review fails temporarily, so it stays Blocked for a while: the
/// integration waits in Queued, the parent keeps coordinating, and once the
/// review succeeds the implementation is repaired, the integration runs and
/// the plan completes without user action.
#[tokio::test]
async fn exp7_integration_waits_for_a_blocked_implementation() {
    let f = fixture(
        Options {
            review_retry_delay: Duration::from_millis(200),
            heartbeat_period: Some(Duration::from_millis(50)),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(blocked("The api directory is missing.")),
            (Kind::RecoveryReview, _) if objective(c.task) == "api" && c.nth == 0 => {
                Some(invalid_review())
            }
            _ => None,
        },
    )
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    let api = f.child(root.id, "api").await;
    let integration = f.child(root.id, "integrate").await;
    assert_eq!(api.status, TaskStatus::Blocked, "{}", f.dump().await);
    assert_eq!(integration.status, TaskStatus::Queued, "{}", f.dump().await);
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Running,
        "{}",
        f.dump().await
    );

    let cancel = CancellationToken::new();
    let heartbeat = f.engine.spawn_heartbeat(3, cancel.clone()).unwrap();
    wait_for(&f, root.id, TaskStatus::Completed, Duration::from_secs(10)).await;
    cancel.cancel();
    heartbeat.await.unwrap();
    let events = f.events().await;
    assert_eq!(f.status(integration.id).await, TaskStatus::Completed);
    // The integration never failed on the way.
    assert_eq!(
        count(&events, integration.id, |k| matches!(
            k,
            CanonicalEventKind::TaskTransition {
                to: TaskStatus::Failed,
                ..
            } | CanonicalEventKind::WorkRecoveryRequested { .. }
                | CanonicalEventKind::ProviderFailed(_)
        )),
        0
    );
}

/// EXP-7 (Failed): a dependent failed by a failed prerequisite used to stay
/// Failed for good, even after the prerequisite was fixed. It now records a
/// recovery request, is not sent to a pointless review, and runs once the
/// prerequisite's retry completes.
#[tokio::test]
async fn exp7_dependency_failure_is_recoverable() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if objective(c.task) == "first" && c.task.retry_of.is_none() => {
            Some(provider_exhausted())
        }
        (Kind::Work, "Lead") => Some(worker(c)),
        _ => None,
    })
    .await;
    let first = f.start("first").await;
    let second = f
        .engine
        .create_task(f.lead, "second", vec!["The value is written".into()])
        .await
        .unwrap();
    f.engine.add_dependency(second.id, first.id).await.unwrap();
    f.drive(first.id).await;
    f.settle().await;
    assert_eq!(
        f.status(first.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    assert_eq!(
        f.status(second.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    let events = f.events().await;
    assert!(events.iter().any(|e| e.task_id == Some(second.id)
        && matches!(&e.kind, CanonicalEventKind::WorkRecoveryRequested { reason }
            if reason.starts_with(voff_engine::DEPENDENCY_FAILED_PREFIX))));
    // No review is spent on it: only its prerequisite can fix it.
    assert_eq!(f.team.task_calls(second.id, &Kind::RecoveryReview).await, 0);
    assert!(!f.engine.has_background_work().await.unwrap());

    // The user retries the prerequisite; the dependent resumes on its own.
    let retry = f.engine.retry_task(first.id).await.unwrap();
    f.drive(retry.id).await;
    f.settle().await;
    assert_eq!(
        f.status(retry.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    assert_eq!(
        f.status(second.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let events = f.events().await;
    assert_eq!(
        count(&events, second.id, |k| matches!(
            k,
            CanonicalEventKind::TaskTransition {
                from: TaskStatus::Failed,
                to: TaskStatus::Queued
            }
        )),
        1
    );
}

/// A task that fails differently every time never repeats a failure, so
/// nothing used to stop it before its turn budget. Three attempts in a row
/// without new evidence now escalate it, whatever the failures were: far
/// below the 40-turn budget.
#[tokio::test]
async fn distinct_failures_escalate_without_progress() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(blocked(&format!("Different problem number {}.", c.nth))),
        _ => None,
    })
    .await;
    let task = f.start("api").await;
    f.drive(task.id).await;
    f.settle().await;
    let events = f.events().await;
    assert_eq!(
        f.status(task.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    assert!(
        escalation(&events, task.id)
            .is_some_and(|reason| reason.starts_with(voff_engine::NO_PROGRESS_PREFIX)),
        "{}",
        f.dump().await
    );
    let (before, _) = root_ladder_halves(&events, task.id);
    assert_eq!(turns(&before), 3);
    // Three more in the root's new session, still far below the budget.
    assert_eq!(f.team.task_calls(task.id, &Kind::Work).await, 6);
    const { assert!(6 < voff_engine::DEFAULT_MAX_TURNS) };
}

/// The same action proposed three times in a row is a loop even when every
/// proposal was approved: the third is denied without running, and the
/// reporting lead is asked to recover. This holds for every action, not
/// only task.complete.
#[tokio::test]
async fn identical_actions_are_detected_for_any_action() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(patch("api/value.txt", "value=1")),
        _ => None,
    })
    .await;
    let task = f.start("api").await;
    f.drive(task.id).await;
    f.settle().await;
    let approvals = f.repo.approvals(f.session).await.unwrap();
    let mut patches = approvals
        .iter()
        .filter(|a| a.task_id == task.id && a.action == "file.patch")
        .collect::<Vec<_>>();
    patches.sort_by_key(|a| a.created_at);
    assert!(patches.len() >= 3, "{}", f.dump().await);
    assert_eq!(patches[0].decision, ApprovalDecision::ApprovedOnce);
    assert_eq!(patches[1].decision, ApprovalDecision::ApprovedOnce);
    assert_eq!(patches[2].decision, ApprovalDecision::Denied);
    // The third one was never reviewed: it was stopped as a loop.
    assert_eq!(
        f.team
            .task_calls(task.id, &Kind::ActionReview("file.patch".into()))
            .await,
        2
    );
    let events = f.events().await;
    assert!(events.iter().any(|e| e.task_id == Some(task.id)
        && matches!(&e.kind, CanonicalEventKind::WorkRecoveryRequested { reason }
            if reason.contains("file.patch action was proposed 3 times in a row"))));
    // And the loop ends.
    assert_eq!(
        f.status(task.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    assert!(escalation(&events, task.id).is_some());
}

/// EXP-7 (re-plan loop): the Lead resubmitted a rejected plan 146 times. A
/// plan that cannot be accepted now says that re-planning is impossible, a
/// reworded resubmission counts as a repeat and pauses the task for its
/// reviewer, and the loop ends with an escalation after a few turns.
#[tokio::test]
async fn exp7_lead_stops_resubmitting_a_plan_when_replanning_is_impossible() {
    let f = fixture(
        Options {
            max_delegation_depth: Some(0),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") => {
                let mut plan = phase_one_plan();
                plan["shared_contract"] = format!("Contract, wording {}.", c.nth).into();
                Some(call("task.delegate", plan))
            }
            _ => None,
        },
    )
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    let events = f.events().await;
    let feedback = events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::ProviderWarning(text)
                if e.task_id == Some(root.id) && text.contains("task.delegate plan") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    // The first rejection already says re-planning cannot succeed.
    assert!(
        feedback[0].contains("Re-planning is not possible")
            && feedback[0].contains("do not submit another plan"),
        "{}",
        feedback[0]
    );
    // The reworded second plan is recognised as a repeat.
    assert!(feedback[1].contains("rejected this task.delegate plan again"));
    assert!(events.iter().any(|e| e.task_id == Some(root.id)
        && matches!(&e.kind, CanonicalEventKind::WorkRecoveryRequested { reason }
            if reason.contains("task.delegate proposal was rejected more than once"))));
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    assert!(escalation(&events, root.id).is_some());
    let turns = f.team.task_calls(root.id, &Kind::Work).await;
    assert!(turns <= 8, "{turns} Lead turns");
    assert!(f.children(root.id).await.is_empty());
}

/// Whether every latest-attempt child of `task` has completed.
fn children_done(c: &Call<'_>, task: TaskId) -> bool {
    let children = c
        .tasks
        .iter()
        .filter(|t| t.parent == Some(task))
        .filter(|t| !c.tasks.iter().any(|retry| retry.retry_of == Some(t.id)))
        .collect::<Vec<_>>();
    !children.is_empty() && children.iter().all(|t| t.status == TaskStatus::Completed)
}

/// A Blocked parent whose recovery was rejected used to stay Blocked for
/// good: a retried child under it never started (delegated work only ran
/// under a Running parent), and children completing later never woke it.
/// Now the heartbeat alone starts the retried child, its completion asks for
/// a fresh review of the parent, and the parent completes without any user
/// action on it.
#[tokio::test]
async fn a_blocked_parent_is_reviewed_again_when_a_child_completes() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        // One workstream, so the parent's only child settles as soon as its
        // recovery is rejected and the parent itself gets reviewed.
        (Kind::Work, "Lead") if latest_children(c).is_empty() => Some(call(
            "task.delegate",
            serde_json::json!({
                "target_agent": "Api",
                "objective": "api",
                "owned_paths": ["api"],
                "acceptance_criteria": ["api value written"],
            }),
        )),
        // Once resumed, the Lead verifies the delegated patch and completes.
        (Kind::Work, "Lead") => Some(match own_artifacts(c, "test_report").last() {
            None => test_call(c),
            Some(report) => complete(c, &[report.id]),
        }),
        (Kind::Work, "Api") if c.task.retry_of.is_none() => {
            Some(blocked("The api directory layout is unclear."))
        }
        // The parent cannot recover while a child is still broken; once all
        // its children are done it can.
        (Kind::RecoveryReview, _) if c.task.parent.is_none() => {
            if children_done(c, c.task.id) {
                Some(approve())
            } else {
                Some(deny("The api workstream is still broken."))
            }
        }
        (Kind::RecoveryReview, _) => Some(deny("No safe recovery is available right now.")),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    // The parent is Blocked and its recovery was rejected: nothing is left
    // to do in the background.
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Blocked,
        "{}",
        f.dump().await
    );
    assert!(!f.engine.has_background_work().await.unwrap());
    assert_eq!(
        f.team.task_calls(root.id, &Kind::RecoveryReview).await,
        1,
        "{}",
        f.dump().await
    );

    // The user retries the broken child only. Nothing is done to the parent
    // and no scheduler pass is run by hand: the heartbeat does the rest.
    let api = f.child(root.id, "api").await;
    let retry = f.engine.retry_task(api.id).await.unwrap();
    for _ in 0..20 {
        f.engine.heartbeat_tick(3).await.unwrap();
        if f.status(root.id).await == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        f.status(retry.id).await,
        TaskStatus::Completed,
        "the retried child never started under the Blocked parent\n{}",
        f.dump().await
    );
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    // The child's completion asked for a new review, which ran before the
    // repair: the parent was never retried by hand.
    let events = f.events().await;
    assert!(events.iter().any(|event| event.task_id == Some(root.id)
        && matches!(&event.kind, CanonicalEventKind::WorkRecoveryRequested { reason }
            if reason.starts_with(voff_engine::CHILD_COMPLETED_PREFIX))));
    assert_eq!(f.team.task_calls(root.id, &Kind::RecoveryReview).await, 2);
    assert!(
        !f.repo
            .tasks()
            .await
            .unwrap()
            .iter()
            .any(|t| t.retry_of == Some(root.id))
    );
}

/// While a parent was Blocked, none of its delegated work could start:
/// scheduling required a Running parent, so a retried child (and the
/// integration waiting on it) sat Queued until the user retried the parent.
/// The heartbeat now starts them under the Blocked parent, and the parent's
/// pending recovery request is reviewed once they settle.
#[tokio::test]
async fn children_of_a_blocked_parent_start_from_the_heartbeat() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if !latest_children(c).is_empty() => {
            Some(match own_artifacts(c, "test_report").last() {
                None => test_call(c),
                Some(report) => complete(c, &[report.id]),
            })
        }
        (Kind::Work, "Api") if c.task.retry_of.is_none() => {
            Some(blocked("The api directory layout is unclear."))
        }
        (Kind::RecoveryReview, _) if c.task.parent.is_some() => {
            Some(deny("No safe recovery is available right now."))
        }
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Blocked,
        "{}",
        f.dump().await
    );
    let integration = f.child(root.id, "integrate").await;
    assert_eq!(f.status(integration.id).await, TaskStatus::Queued);

    let api = f.child(root.id, "api").await;
    let retry = f.engine.retry_task(api.id).await.unwrap();
    for _ in 0..20 {
        f.engine.heartbeat_tick(3).await.unwrap();
        if f.status(root.id).await == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        f.status(retry.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    assert_eq!(
        f.status(integration.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    assert!(
        !f.repo
            .tasks()
            .await
            .unwrap()
            .iter()
            .any(|t| t.retry_of == Some(root.id))
    );
}

/// Where the first process is killed.
#[derive(Clone, Copy)]
enum KillPoint {
    /// While the lead reviews the first workspace patch.
    PatchReview,
    /// In the middle of the second model turn of a work task.
    SecondTurn,
}

/// A provider that never answers once the kill point is reached, so the
/// process can be killed with that request in flight.
struct HangAt {
    team: Arc<Team>,
    at: KillPoint,
    entered: Arc<tokio::sync::Notify>,
    hung: std::sync::atomic::AtomicBool,
    turns: std::sync::atomic::AtomicUsize,
}

impl HangAt {
    fn new(team: Arc<Team>, at: KillPoint, entered: Arc<tokio::sync::Notify>) -> Self {
        Self {
            team,
            at,
            entered,
            hung: false.into(),
            turns: 0.into(),
        }
    }
}

#[async_trait::async_trait]
impl voff_provider::ModelProvider for HangAt {
    fn descriptor(&self) -> voff_provider::ProviderDescriptor {
        self.team.descriptor()
    }
    async fn models(
        &self,
    ) -> Result<Vec<voff_provider::ModelDescriptor>, voff_provider::ProviderError> {
        self.team.models().await
    }
    async fn start(
        &self,
        request: voff_provider::CanonicalRequest,
        sink: voff_provider::ProviderEventSink,
        cancel: CancellationToken,
    ) -> Result<voff_provider::ProviderCompletion, voff_provider::ProviderError> {
        let reviewing = request.tools.iter().any(|t| t.name == "workflow.decide");
        let reached = match self.at {
            KillPoint::PatchReview => request
                .messages
                .iter()
                .any(|m| m.content.contains("Review this exact action: file.patch")),
            KillPoint::SecondTurn => {
                !reviewing && self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
            }
        };
        if reached && !self.hung.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        self.team.start(request, sink, cancel).await
    }
}

/// Restart: the process dies while the lead reviews a patch. Reopening the
/// same SQLite database with a fresh engine (no user action) must finish
/// the work: the interrupted review is never replayed as an approval, and
/// the task is not stranded waiting for a review that will never answer.
#[tokio::test]
async fn a_restart_during_review_finishes_the_work() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("voff.sqlite");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let options = Options::default();
    let agents = agents(&options);
    let session = SessionId::new();
    let script = |c: &Call<'_>| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(worker(c)),
        _ => None,
    };

    // First process: killed while the patch review is in flight.
    let root = {
        let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
        for agent in &agents {
            repo.save_agent(agent.clone()).await.unwrap();
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let provider = Arc::new(HangAt::new(
            Arc::new(Team::new(repo.clone(), script)),
            KillPoint::PatchReview,
            entered.clone(),
        ));
        let engine = engine(
            repo.clone(),
            provider,
            session,
            &agents,
            &workspace,
            &options,
        );
        let root = engine
            .create_task(agents[0].id, "api", vec!["api value written".into()])
            .await
            .unwrap();
        engine.mark_ready(root.id).await.unwrap();
        let run = tokio::spawn({
            let engine = engine.clone();
            async move {
                let _ = engine.run_task_and_schedule(root.id, 3).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .expect("the patch review never started");
        run.abort();
        let _ = run.await;
        assert_eq!(
            repo.task(root.id).await.unwrap().unwrap().status,
            TaskStatus::WaitingApproval
        );
        root
    };

    // Second process: same database, fresh engine and provider, heartbeat
    // only.
    let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
    let team = Arc::new(Team::new(repo.clone(), script));
    let engine = engine(repo.clone(), team, session, &agents, &workspace, &options);
    for _ in 0..30 {
        engine.heartbeat_tick(3).await.unwrap();
        if repo.task(root.id).await.unwrap().unwrap().status == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        repo.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), session).await
    );
    assert!(!engine.has_background_work().await.unwrap());
    // The interrupted review was never replayed as an approval: that
    // proposal stays denied, and the task went through a fresh recovery
    // review before it resumed.
    let patches = repo
        .approvals(session)
        .await
        .unwrap()
        .into_iter()
        .filter(|approval| approval.action == "file.patch")
        .map(|approval| approval.decision)
        .collect::<Vec<_>>();
    assert_eq!(patches.first(), Some(&ApprovalDecision::Denied));
    assert!(
        repo.events(session)
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(
                &event.kind,
                CanonicalEventKind::WorkRecoveryRequested { reason }
                    if reason.starts_with(voff_engine::INTERRUPTED_REVIEW_PREFIX)
            ))
    );
}

/// The same restart in a delegated plan: the process dies while the lead
/// reviews one worker's patch. The reopened session finishes the whole plan
/// unattended.
#[tokio::test]
async fn a_restart_during_a_team_review_finishes_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("voff.sqlite");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let options = Options::default();
    let agents = agents(&options);
    let session = SessionId::new();
    let script = |_: &Call<'_>| None;

    // First process: killed while the patch review is in flight.
    let root = {
        let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
        for agent in &agents {
            repo.save_agent(agent.clone()).await.unwrap();
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let provider = Arc::new(HangAt::new(
            Arc::new(Team::new(repo.clone(), script)),
            KillPoint::PatchReview,
            entered.clone(),
        ));
        let engine = engine(
            repo.clone(),
            provider,
            session,
            &agents,
            &workspace,
            &options,
        );
        let root = engine
            .create_task(agents[0].id, "Build the app", vec!["The app works".into()])
            .await
            .unwrap();
        engine.mark_ready(root.id).await.unwrap();
        let run = tokio::spawn({
            let engine = engine.clone();
            async move {
                let _ = engine.run_task_and_schedule(root.id, 3).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .expect("the patch review never started");
        run.abort();
        let _ = run.await;

        root
    };

    // Second process: same database, fresh engine and provider, heartbeat
    // only.
    let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
    let team = Arc::new(Team::new(repo.clone(), script));
    let engine = engine(repo.clone(), team, session, &agents, &workspace, &options);
    for _ in 0..30 {
        engine.heartbeat_tick(3).await.unwrap();
        if repo.task(root.id).await.unwrap().unwrap().status == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        repo.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), session).await
    );
    assert!(!engine.has_background_work().await.unwrap());
    // The interrupted review was never replayed as an approval: that
    // proposal stays denied, and the task went through a fresh recovery
    // review before it resumed.
    let patches = repo
        .approvals(session)
        .await
        .unwrap()
        .into_iter()
        .filter(|approval| approval.action == "file.patch")
        .map(|approval| approval.decision)
        .collect::<Vec<_>>();
    assert_eq!(patches.first(), Some(&ApprovalDecision::Denied));
    assert!(
        repo.events(session)
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(
                &event.kind,
                CanonicalEventKind::WorkRecoveryRequested { reason }
                    if reason.starts_with(voff_engine::INTERRUPTED_REVIEW_PREFIX)
            ))
    );
}

/// Restart mid-turn: the process dies while a work task's model turn is in
/// flight, after one approved patch was applied. The previous process used to
/// mark such a task Failed ("retry or cancel explicitly"). Reopening the
/// database now returns the turn to Ready, and the heartbeat alone finishes
/// the work. Redoing the turn is safe: every effect still went through an
/// approved action, and the applied patch is not applied a second time.
#[tokio::test]
async fn a_restart_mid_turn_reruns_the_turn_and_finishes_the_work() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("voff.sqlite");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let options = Options::default();
    let agents = agents(&options);
    let session = SessionId::new();
    let script = |c: &Call<'_>| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(worker(c)),
        _ => None,
    };

    // First process: the second turn (after the approved patch) hangs and
    // the process is killed.
    let root = {
        let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
        for agent in &agents {
            repo.save_agent(agent.clone()).await.unwrap();
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let provider = Arc::new(HangAt::new(
            Arc::new(Team::new(repo.clone(), script)),
            KillPoint::SecondTurn,
            entered.clone(),
        ));
        let engine = engine(
            repo.clone(),
            provider,
            session,
            &agents,
            &workspace,
            &options,
        );
        let root = engine
            .create_task(agents[0].id, "api", vec!["api value written".into()])
            .await
            .unwrap();
        engine.mark_ready(root.id).await.unwrap();
        let run = tokio::spawn({
            let engine = engine.clone();
            async move {
                let _ = engine.run_task_and_schedule(root.id, 3).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .expect("the second turn never started");
        run.abort();
        let _ = run.await;
        assert_eq!(
            repo.task(root.id).await.unwrap().unwrap().status,
            TaskStatus::Running
        );
        root
    };

    // Second process: open the session as the app does, then heartbeat only.
    let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
    let recovered = voff_engine::recover_interrupted_turns(repo.as_ref(), session)
        .await
        .unwrap();
    assert_eq!(recovered, vec![root.id]);
    let team = Arc::new(Team::new(repo.clone(), script));
    let engine = engine(repo.clone(), team, session, &agents, &workspace, &options);
    for _ in 0..30 {
        engine.heartbeat_tick(3).await.unwrap();
        if repo.task(root.id).await.unwrap().unwrap().status == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        repo.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), session).await
    );
    assert!(!engine.has_background_work().await.unwrap());
    // Every executed action was approved, and nothing ran twice: one patch
    // approved and applied, one verification approved and run.
    let approvals = repo.approvals(session).await.unwrap();
    let approved = |action: &str| {
        approvals
            .iter()
            .filter(|a| a.action == action && a.decision == ApprovalDecision::ApprovedOnce)
            .count()
    };
    assert_eq!(approved("file.patch"), 1);
    assert_eq!(approved("process.test"), 1);
    let checkpoints = repo
        .artifacts()
        .await
        .unwrap()
        .into_iter()
        .filter(|a| {
            a.producer == root.id
                && a.kind == "task_checkpoint"
                && a.preview.contains("workspace patch was applied")
        })
        .count();
    assert_eq!(checkpoints, 1, "{}", dump(repo.as_ref(), session).await);
    assert!(
        repo.events(session)
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(
                &event.kind,
                CanonicalEventKind::ProviderWarning(warning)
                    if warning.starts_with(voff_engine::INTERRUPTED_TURN_PREFIX)
            ))
    );
}

/// Startup recovery only restarts turns: a Running parent with delegated
/// children is waiting for them, not mid-turn, and keeps waiting; tasks in
/// other states are untouched.
#[tokio::test]
async fn startup_recovery_leaves_waiting_parents_and_settled_tasks_alone() {
    let repo = voff_storage::InMemoryRepository::default();
    let session = SessionId::new();
    let owner = AgentId::new();
    let running = |parent: Option<TaskId>| {
        let mut task = Task::root(owner, "work", vec![], TaskLimits::default());
        task.parent = parent;
        task.transition(TaskStatus::Ready).unwrap();
        task.transition(TaskStatus::Running).unwrap();
        task
    };
    let parent = running(None);
    let child = running(Some(parent.id));
    let lone = running(None);
    let mut waiting = Task::root(owner, "waiting", vec![], TaskLimits::default());
    waiting.transition(TaskStatus::Ready).unwrap();
    for task in [&parent, &child, &lone, &waiting] {
        repo.save_task(task.clone()).await.unwrap();
        repo.append_event(CanonicalEvent {
            id: EventId::new(),
            session_id: session,
            task_id: Some(task.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TaskCreated,
        })
        .await
        .unwrap();
    }
    let recovered = voff_engine::recover_interrupted_turns(&repo, session)
        .await
        .unwrap()
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(recovered, [child.id, lone.id].into_iter().collect());
    let status = |id| {
        let repo = &repo;
        async move { repo.task(id).await.unwrap().unwrap().status }
    };
    assert_eq!(status(parent.id).await, TaskStatus::Running);
    assert_eq!(status(child.id).await, TaskStatus::Ready);
    assert_eq!(status(lone.id).await, TaskStatus::Ready);
    assert_eq!(status(waiting.id).await, TaskStatus::Ready);
    // Running it again finds nothing left to recover.
    assert!(
        voff_engine::recover_interrupted_turns(&repo, session)
            .await
            .unwrap()
            .is_empty()
    );
}

fn human_waits(events: &[CanonicalEvent], task: TaskId) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.task_id == Some(task))
        .filter_map(|event| match &event.kind {
            CanonicalEventKind::AwaitingHumanDecision { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

/// A child whose recovery was rejected used to leave the whole plan waiting
/// in silence: the child Blocked, its dependent Queued and the parent Blocked,
/// with nothing in the session saying that a person had to act. Each of them
/// now records one AwaitingHumanDecision with its reason, and once the user
/// retries the child the plan finishes without new announcements.
#[tokio::test]
async fn a_stop_that_needs_a_person_is_announced_once() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if !latest_children(c).is_empty() => {
            Some(match own_artifacts(c, "test_report").last() {
                None => test_call(c),
                Some(report) => complete(c, &[report.id]),
            })
        }
        (Kind::Work, "Api") if c.task.retry_of.is_none() => {
            Some(blocked("The api directory layout is unclear."))
        }
        (Kind::RecoveryReview, _) if c.task.parent.is_some() => {
            Some(deny("No safe recovery is available right now."))
        }
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    // Extra passes must not repeat an announcement.
    for _ in 0..3 {
        f.engine.heartbeat_tick(3).await.unwrap();
        f.engine.run_until_idle_bounded(3).await.unwrap();
    }
    let api = f.child(root.id, "api").await;
    let integration = f.child(root.id, "integrate").await;
    let events = f.events().await;
    let api_waits = human_waits(&events, api.id);
    assert_eq!(api_waits.len(), 1, "{}", f.dump().await);
    assert!(
        api_waits[0].starts_with("recovery was rejected: No safe recovery"),
        "{api_waits:?}"
    );
    let integration_waits = human_waits(&events, integration.id);
    assert_eq!(integration_waits.len(), 1, "{}", f.dump().await);
    assert!(
        integration_waits[0].contains("prerequisite \"api\""),
        "{integration_waits:?}"
    );
    assert_eq!(human_waits(&events, root.id).len(), 1, "{}", f.dump().await);
    assert!(!f.engine.has_background_work().await.unwrap());

    let retry = f.engine.retry_task(api.id).await.unwrap();
    for _ in 0..20 {
        f.engine.heartbeat_tick(3).await.unwrap();
        if f.status(root.id).await == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let events = f.events().await;
    assert!(human_waits(&events, retry.id).is_empty());
    assert_eq!(human_waits(&events, integration.id).len(), 1);
    assert_eq!(human_waits(&events, root.id).len(), 1);
}

/// An escalated task is handed to a person, and says so once.
#[tokio::test]
async fn an_escalated_task_awaits_a_human_decision() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth % 2 == 0 => {
            Some(patch("api/value.txt", &format!("value={}", c.nth)))
        }
        (Kind::Work, "Lead") => Some(blocked("The api schema is still unclear.")),
        _ => None,
    })
    .await;
    let api = f.start("api").await;
    f.drive(api.id).await;
    f.settle().await;
    f.engine.run_until_idle_bounded(3).await.unwrap();
    let waits = human_waits(&f.events().await, api.id);
    assert_eq!(waits.len(), 1, "{}", f.dump().await);
    assert!(
        waits[0].starts_with(&format!(
            "automatic work stopped: {}",
            voff_engine::REPAIR_BUDGET_PREFIX
        )),
        "{waits:?}"
    );
}

/// Work that keeps moving, including through a transient review failure,
/// never claims to wait for a person.
#[tokio::test]
async fn moving_work_never_awaits_a_human_decision() {
    let f = fixture(Options::default(), |_| None).await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed);
    assert!(
        !f.events()
            .await
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::AwaitingHumanDecision { .. })),
        "{}",
        f.dump().await
    );
}
