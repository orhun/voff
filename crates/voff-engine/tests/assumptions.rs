//! Autonomous answers (Phase 3, part B).
//!
//! An unanswered blocking question goes to the Planner, not to a person.
//! The Planner answers from its brief, the plan's contracts and earlier
//! decisions, or makes a reversible assumption (a decision with
//! `assumption` and a reason) so the work goes on. Assumptions are listed
//! at root acceptance, and a user who rejects one has the work that relied
//! on it verified again. Only the topics the policy sends to a person
//! (deletion, network access, dependency changes, secrets, deploys, writes
//! outside the workspace, irreversible changes) go to a person, who answers
//! from the TUI; a Planner cannot assume them. Every test runs on the
//! heartbeat; none starts a turn by hand.
mod common;
use common::*;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use voff_core::*;
use voff_engine::PERSON_MESSAGE_NOTE;
use voff_storage::Repository;

/// Every work request each agent was shown, in order.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

fn remember(seen: &Seen, c: &Call<'_>) {
    if c.kind == Kind::Work {
        seen.lock()
            .unwrap()
            .push((c.agent.to_owned(), c.transcript.to_owned()));
    }
}

fn seen_by(seen: &Seen, agent: &str) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(who, _)| who == agent)
        .map(|(_, text)| text.clone())
        .collect()
}

fn sibling(c: &Call<'_>, name: &str) -> String {
    c.tasks
        .iter()
        .find(|t| t.parent.is_some() && t.parent == c.task.parent && objective(t) == name)
        .map(|t| t.id.to_string())
        .unwrap()
}

fn handed(events: &[CanonicalEvent], task: TaskId) -> Vec<Option<TaskId>> {
    events
        .iter()
        .filter(|e| e.task_id == Some(task))
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::MessageEscalated { to_task, .. } => Some(*to_task),
            _ => None,
        })
        .collect()
}

fn human_waits(events: &[CanonicalEvent], task: TaskId) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.task_id == Some(task))
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::AwaitingHumanDecision { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

/// A decision that assumes, with its reason.
fn assume(id: &str, body: &str, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "kind": "decision",
        "body": body,
        "reply_to": id,
        "assumption": true,
        "reason": reason
    })
}

async fn root_summary(f: &Fixture, root: TaskId) -> String {
    f.repo
        .task(root)
        .await
        .unwrap()
        .unwrap()
        .result
        .map(|result| result.summary)
        .unwrap_or_default()
}

/// 1a: a question its recipient leaves unanswered is handed to the
/// Planner, who answers it with its brief at hand. No person is asked.
#[tokio::test]
async fn an_unanswered_question_goes_to_the_planner_who_answers_it() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(
        Options {
            message_timeout: Some(Duration::ZERO),
            ..Options::default()
        },
        move |c| {
            remember(&record, c);
            match (&c.kind, c.agent) {
                (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                    "kind": "question",
                    "body": "Which file do you write?",
                    "to": sibling(c, "ui"),
                    "blocking": true
                }))),
                // The ui item never answers; the Planner does.
                (Kind::Work, "Lead") if c.nth > 0 => unanswered(c)
                    .map(|id| work_calls(&[answer(&id, "ui/value-<id>.txt, one per item.")])),
                _ => None,
            }
        },
    )
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let api = f.child(root.id, "api").await;
    let events = f.events().await;
    assert_eq!(handed(&events, api.id), [Some(root.id)], "{dump}");
    assert!(human_waits(&events, api.id).is_empty(), "{dump}");
    // The Planner was given its brief and how to answer or assume.
    let lead = seen_by(&seen, "Lead");
    let asked = lead
        .iter()
        .find(|text| text.contains("Which file do you write?"))
        .unwrap();
    assert!(asked.contains("You are this question's Planner"), "{asked}");
    assert!(asked.contains("Your brief: Build the app"), "{asked}");
    assert!(asked.contains("- c0 The app works"), "{asked}");
    assert!(asked.contains("assumption true"), "{asked}");
    // The asker continued with the Planner's answer.
    let api_seen = seen_by(&seen, "Api");
    assert!(
        api_seen[1].contains("ui/value-<id>.txt, one per item."),
        "{}",
        api_seen[1]
    );
    assert_eq!(f.team.calls("Lead", &Kind::RecoveryReview).await, 0);
}

/// 1b, 1d: a Planner that cannot answer for certain assumes; the asker
/// continues on it at once, and root acceptance lists the assumption with
/// its reason.
#[tokio::test]
async fn a_planners_assumption_keeps_the_work_going_and_is_listed_at_acceptance() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "question",
                "body": "Should value be a number or a string?",
                "blocking": true
            }))),
            (Kind::Work, "Lead") if c.nth > 0 => unanswered(c).map(|id| {
                send(assume(
                    &id,
                    "Use a number.",
                    "The shared contract writes value=1, a number.",
                ))
            }),
            _ => None,
        }
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let api = f.child(root.id, "api").await;
    let events = f.events().await;
    let decision = events
        .iter()
        .find_map(|e| match &e.kind {
            CanonicalEventKind::MessageSent { message } if message.assumption => {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("no assumption was recorded");
    assert_eq!(decision.to_task, api.id);
    assert_eq!(
        decision.reason.as_deref(),
        Some("The shared contract writes value=1, a number.")
    );
    // The asker was not stopped and read it as an assumption.
    assert!(handed(&events, api.id).is_empty(), "{dump}");
    assert!(human_waits(&events, api.id).is_empty(), "{dump}");
    let api_seen = seen_by(&seen, "Api");
    assert!(
        api_seen[1].contains("an assumption, not a definite answer"),
        "{}",
        api_seen[1]
    );
    // Listed at acceptance: in the Lead's acceptance turn and in the root's
    // result.
    let summary = root_summary(&f, root.id).await;
    assert!(summary.contains("Assumptions:"), "{summary}");
    assert!(
        summary.contains(&format!("assumption {}", decision.id)),
        "{summary}"
    );
    assert!(
        summary.contains("reason: The shared contract writes value=1, a number."),
        "{summary}"
    );
    let lead = seen_by(&seen, "Lead");
    assert!(
        lead.last()
            .unwrap()
            .contains(&format!("- assumption {}", decision.id)),
        "{}",
        lead.last().unwrap()
    );
    assert_eq!(f.engine.assumption_lines(root.id).await.unwrap().len(), 1);
}

/// 1c: a question about deleting data is a person's call. It goes to a
/// person at once; the Planner's attempt to assume it is refused, and the
/// asker waits, announced, until the person answers from the TUI. Then it
/// continues where it stopped, with the answer marked as a person's.
#[tokio::test]
async fn a_critical_question_cannot_be_assumed_and_continues_on_a_persons_answer() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "question",
                "body": "May I delete the old rows in api/value.txt?",
                "blocking": true,
                "category": "deletion"
            }))),
            // Shown the question, the Planner tries to assume it anyway;
            // refused, it waits for the person with the others.
            (Kind::Work, "Lead") if c.nth > 0 => {
                // Its refused reply names the question too, so it is still
                // the latest message it received.
                let id = received_messages(c).last().cloned()?;
                if !c.transcript.contains("message.send was not sent") {
                    Some(send(assume(
                        &id,
                        "Yes, delete them.",
                        "Old rows are not needed.",
                    )))
                } else if latest_children(c)
                    .iter()
                    .any(|t| t.status != TaskStatus::Completed)
                {
                    Some(prose("The api item waits for a person's answer."))
                } else {
                    None
                }
            }
            _ => None,
        }
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let api = f.child(root.id, "api").await;
    let dump = f.dump().await;
    assert_eq!(f.status(api.id).await, TaskStatus::WaitingMessage, "{dump}");
    assert_ne!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let events = f.events().await;
    assert_eq!(handed(&events, api.id), [None], "{dump}");
    let waits = human_waits(&events, api.id);
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert!(waits[0].contains("it is about deletion"), "{}", waits[0]);
    // No assumption was recorded; the Planner was told why.
    assert!(!events.iter().any(|e| matches!(&e.kind,
        CanonicalEventKind::MessageSent { message } if message.assumption)));
    let lead = seen_by(&seen, "Lead").join("\n");
    assert!(lead.contains("so a person answers it"), "{lead}");
    assert!(lead.contains("only a person answers it"), "{lead}");
    let calls_before = f.team.calls("Api", &Kind::Work).await;

    // The person answers, as the TUI does; then only the heartbeat runs.
    let question = f
        .engine
        .question_for_person(api.id)
        .await
        .unwrap()
        .expect("the question does not wait for a person");
    assert!(question.body.contains("delete the old rows"));
    f.engine
        .answer_question(question.id, "Yes, the old rows can go.")
        .await
        .unwrap();
    f.settle().await;

    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    assert!(f.team.calls("Api", &Kind::Work).await > calls_before);
    let api_seen = seen_by(&seen, "Api");
    let resumed = &api_seen[calls_before];
    assert!(resumed.contains(PERSON_MESSAGE_NOTE), "{resumed}");
    assert!(resumed.contains("Yes, the old rows can go."), "{resumed}");
    assert!(resumed.contains("answer from a person"), "{resumed}");
    // Only a person's question takes a person's answer.
    assert!(
        f.engine
            .answer_question(question.id, "again")
            .await
            .is_err()
    );
    assert_eq!(
        f.team.calls("Lead", &Kind::RecoveryReview).await,
        0,
        "{}",
        f.dump().await
    );
}

/// A Lead that waits for the person once its children cannot finish.
fn waiting_lead(c: &Call<'_>) -> Option<Response> {
    latest_children(c)
        .iter()
        .any(|t| t.status != TaskStatus::Completed)
        .then(|| prose("The api item waits for a person's answer."))
}

/// The process.test arguments of `rm -r api/old`.
fn removal() -> serde_json::Value {
    serde_json::json!({
        "tool": "process.test",
        "arguments": {"program": "rm", "args": ["-r", "api/old"], "purpose": "Remove the old fixtures", "verification": false}
    })
}

/// Phase 4 B3: a question is classified by its category and by the policy
/// rule of the action it refers to, not by its words. This one names no
/// critical word and gives the category none, but the action it refers to
/// deletes files, which only a person approves: it goes to a person.
#[tokio::test]
async fn a_question_referring_to_a_deletion_goes_to_a_person_whatever_its_words() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
            "kind": "question",
            "body": "Can the fixtures under api/old go before I add the new ones?",
            "blocking": true,
            "category": "none",
            "action": removal()
        }))),
        (Kind::Work, "Lead") if c.nth > 0 => waiting_lead(c),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let api = f.child(root.id, "api").await;
    let dump = f.dump().await;
    assert_eq!(f.status(api.id).await, TaskStatus::WaitingMessage, "{dump}");
    let events = f.events().await;
    assert_eq!(handed(&events, api.id), [None], "{dump}");
    let waits = human_waits(&events, api.id);
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert!(waits[0].contains("it is about deletion"), "{}", waits[0]);
    let question = f
        .engine
        .question_for_person(api.id)
        .await
        .unwrap()
        .expect("the question does not wait for a person");
    assert_eq!(question.category, Some(ActionCategory::Deletion));
    assert_eq!(
        question.action.as_ref().map(|action| action.tool.as_str()),
        Some("process.test")
    );

    f.engine
        .answer_question(question.id, "Yes, api/old can go.")
        .await
        .unwrap();
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
}

/// Phase 4 B3: an action Voff cannot read is not taken for harmless. A
/// question that refers to a process.test without its required fields
/// goes to a person.
#[tokio::test]
async fn a_question_referring_to_an_unreadable_action_goes_to_a_person() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
            "kind": "question",
            "body": "May I run this?",
            "blocking": true,
            "category": "none",
            "action": {"tool": "process.test", "arguments": {"program": "rm"}}
        }))),
        (Kind::Work, "Lead") if c.nth > 0 => waiting_lead(c),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let api = f.child(root.id, "api").await;
    let dump = f.dump().await;
    assert_eq!(f.status(api.id).await, TaskStatus::WaitingMessage, "{dump}");
    assert_eq!(handed(&f.events().await, api.id), [None], "{dump}");
}

/// Phase 4 B3: words alone no longer send a question to a person. A
/// question that says "delete" but has category none and refers to no
/// action is the Planner's to answer.
#[tokio::test]
async fn words_alone_do_not_send_a_question_to_a_person() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
            "kind": "question",
            "body": "Should I delete the trailing newline in api/value.txt?",
            "blocking": true,
            "category": "none"
        }))),
        (Kind::Work, "Lead") if c.nth > 0 => {
            unanswered(c).map(|id| work_calls(&[answer(&id, "Keep it.")]))
        }
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let api = f.child(root.id, "api").await;
    let events = f.events().await;
    assert!(handed(&events, api.id).is_empty(), "{dump}");
    assert!(human_waits(&events, api.id).is_empty(), "{dump}");
}

/// Phase 4 B3: a Planner's assumption is classified the same way. An
/// assumption that refers to deleting files is refused, and the question
/// it would decide goes to a person.
#[tokio::test]
async fn an_assumption_referring_to_a_deletion_is_a_persons_call() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
            "kind": "question",
            "body": "Which fixtures stay?",
            "blocking": true,
            "category": "none"
        }))),
        (Kind::Work, "Lead") if c.nth > 0 => match unanswered(c) {
            Some(id) if !c.transcript.contains("message.send was not sent") => Some(send({
                let mut decision = assume(&id, "None of the old ones.", "They are unused.");
                decision["action"] = removal();
                decision
            })),
            _ => waiting_lead(c),
        },
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let api = f.child(root.id, "api").await;
    let dump = f.dump().await;
    assert_eq!(f.status(api.id).await, TaskStatus::WaitingMessage, "{dump}");
    let events = f.events().await;
    assert_eq!(handed(&events, api.id), [None], "{dump}");
    assert!(!events.iter().any(|e| matches!(&e.kind,
        CanonicalEventKind::MessageSent { message } if message.assumption)));
    let waits = human_waits(&events, api.id);
    assert!(
        waits.iter().any(|wait| wait.contains("deletion")),
        "{waits:?}"
    );
}

/// Phase 4 B4: the user rejects an assumption after the root completed.
/// The root reopens with an assumption correction milestone: only the item
/// that relied on the assumption is verified again, completed work it did
/// not touch stays as it is, and the root is accepted again. Only the
/// heartbeat runs after the rejection.
#[tokio::test]
async fn a_rejected_assumption_reopens_a_completed_root_for_the_affected_work_only() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if objective(c.task).starts_with("Re-verify") => {
                Some(match own_artifacts(c, "test_report").last() {
                    None => test_call(c),
                    Some(report) => complete(c, &[report.id]),
                })
            }
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "question",
                "body": "Should value be a number or a string?",
                "blocking": true
            }))),
            (Kind::Work, "Lead") if c.nth > 0 => unanswered(c).map(|id| {
                send(assume(
                    &id,
                    "Use a number.",
                    "The shared contract writes value=1, a number.",
                ))
            }),
            _ => None,
        }
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let api = f.child(root.id, "api").await;
    let tasks_before = f.repo.tasks().await.unwrap();
    let milestones_before = f.repo.milestones(root.id).await.unwrap();
    let ui_calls = f.team.calls("Ui", &Kind::Work).await;
    let lead_calls = f.team.calls("Lead", &Kind::Work).await;
    let decision = f
        .events()
        .await
        .into_iter()
        .find_map(|e| match e.kind {
            CanonicalEventKind::MessageSent { message } if message.assumption => Some(message.id),
            _ => None,
        })
        .expect("no assumption was made");

    f.engine
        .reject_assumption(decision, "value is a string.")
        .await
        .unwrap();
    f.settle().await;

    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    // One new milestone, after the others, and it passed.
    let milestones = f.repo.milestones(root.id).await.unwrap();
    assert_eq!(milestones.len(), milestones_before.len() + 1, "{dump}");
    let correction = milestones.iter().max_by_key(|m| m.order).unwrap();
    assert!(
        correction
            .title
            .starts_with(voff_engine::CORRECTION_MILESTONE),
        "{}",
        correction.title
    );
    assert_eq!(
        correction.order,
        milestones_before.iter().map(|m| m.order).max().unwrap() + 1
    );
    assert_eq!(correction.status, MilestoneStatus::Passed, "{dump}");
    // Only the api item was verified again, in that milestone.
    let tasks = f.repo.tasks().await.unwrap();
    let new = tasks
        .iter()
        .filter(|t| !tasks_before.iter().any(|b| b.id == t.id))
        .collect::<Vec<_>>();
    assert_eq!(new.len(), 1, "{new:?}");
    assert!(
        new[0]
            .objective
            .starts_with(&format!("Re-verify task {}", api.id)),
        "{}",
        new[0].objective
    );
    assert_eq!(new[0].milestone, Some(correction.id));
    assert_eq!(new[0].status, TaskStatus::Completed);
    // Completed work the assumption did not touch is as it was.
    for before in tasks_before.iter().filter(|t| t.id != root.id) {
        let now = tasks.iter().find(|t| t.id == before.id).unwrap();
        assert_eq!(now.status, before.status, "{}", before.objective);
        assert_eq!(now.updated_at, before.updated_at, "{}", before.objective);
    }
    assert_eq!(f.team.calls("Ui", &Kind::Work).await, ui_calls);
    // The root was accepted again, with the assumption listed as rejected.
    assert_eq!(f.team.calls("Lead", &Kind::Work).await, lead_calls + 1);
    let acceptance = seen_by(&seen, "Lead").last().cloned().unwrap();
    assert!(
        acceptance.contains("rejected by the user: value is a string."),
        "{acceptance}"
    );
    let summary = root_summary(&f, root.id).await;
    assert!(
        summary.contains("rejected by the user: value is a string."),
        "{summary}"
    );
}

/// Phase 5 B4: nothing but a rejected assumption reopens a completed
/// root. Every other way to start, retry, schedule or move a task leaves it
/// Completed; the rejection then reopens it.
#[tokio::test]
async fn only_a_rejected_assumption_reopens_a_completed_root() {
    let f = fixture(Options::default(), move |c| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if objective(c.task).starts_with("Re-verify") => {
            Some(match own_artifacts(c, "test_report").last() {
                None => test_call(c),
                Some(report) => complete(c, &[report.id]),
            })
        }
        (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
            "kind": "question",
            "body": "Should value be a number or a string?",
            "blocking": true
        }))),
        (Kind::Work, "Lead") if c.nth > 0 => unanswered(c).map(|id| {
            send(assume(
                &id,
                "Use a number.",
                "The shared contract writes value=1, a number.",
            ))
        }),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let reopened = |events: &[CanonicalEvent]| {
        events.iter().any(|e| {
            e.task_id == Some(root.id)
                && matches!(
                    e.kind,
                    CanonicalEventKind::TaskTransition {
                        from: TaskStatus::Completed,
                        ..
                    }
                )
        })
    };

    // Every other way in. A retry is a new attempt: the completed root
    // itself does not move.
    let retry = f.engine.retry_task(root.id).await.unwrap();
    assert_ne!(retry.id, root.id);
    f.engine.cancel_task(retry.id).await.unwrap();
    assert_eq!(f.status(root.id).await, TaskStatus::Completed);
    assert!(f.engine.mark_ready(root.id).await.is_err());
    let _ = f.engine.run_task(root.id).await;
    let _ = f.engine.run_task_and_schedule(root.id, 3).await;
    let _ = f.engine.cancel_task(root.id).await;
    f.engine.coordinate_pending().await.unwrap();
    let _ = f.engine.run_until_idle_bounded(3).await;
    f.settle().await;
    // Nor the store's own transition, whatever the status asked for.
    for to in [
        TaskStatus::Queued,
        TaskStatus::Ready,
        TaskStatus::Running,
        TaskStatus::WaitingApproval,
        TaskStatus::WaitingMessage,
        TaskStatus::Blocked,
        TaskStatus::Failed,
        TaskStatus::Cancelled,
    ] {
        let event = CanonicalEvent {
            id: EventId::new(),
            session_id: f.session,
            task_id: Some(root.id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TaskTransition {
                from: TaskStatus::Completed,
                to,
            },
        };
        assert!(
            f.repo
                .transition_task_with_event(root.id, to, event)
                .await
                .is_err(),
            "{to:?}"
        );
    }
    assert_eq!(f.status(root.id).await, TaskStatus::Completed);
    assert!(!reopened(&f.events().await), "{}", f.dump().await);

    // The rejected assumption does.
    let decision = f
        .events()
        .await
        .into_iter()
        .find_map(|e| match e.kind {
            CanonicalEventKind::MessageSent { message } if message.assumption => Some(message.id),
            _ => None,
        })
        .expect("no assumption was made");
    f.engine
        .reject_assumption(decision, "value is a string.")
        .await
        .unwrap();
    assert!(reopened(&f.events().await));
}

/// A stopped plan does not reopen: rejecting its assumption is refused.
#[tokio::test]
async fn an_assumption_of_a_cancelled_plan_cannot_be_rejected() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
            "kind": "question",
            "body": "Should value be a number or a string?",
            "blocking": true
        }))),
        (Kind::Work, "Lead") if c.nth > 0 => unanswered(c)
            .map(|id| send(assume(&id, "Use a number.", "The contract writes value=1."))),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    let decision = f
        .events()
        .await
        .into_iter()
        .find_map(|e| match e.kind {
            CanonicalEventKind::MessageSent { message } if message.assumption => Some(message.id),
            _ => None,
        })
        .expect("no assumption was made");
    let mut stopped = f.repo.task(root.id).await.unwrap().unwrap();
    stopped.status = TaskStatus::Cancelled;
    f.repo.save_task(stopped).await.unwrap();
    let error = f
        .engine
        .reject_assumption(decision, "value is a string.")
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("the plan has stopped"),
        "{error}"
    );
}

/// 1d: the user rejects an assumption while the plan runs. Like an
/// accepted interface change, the work that relied on it verifies again:
/// the asker and the items built against the contract the question was
/// about. The root then lists the assumption as rejected.
#[tokio::test]
async fn a_rejected_assumption_makes_the_affected_items_verify_again() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => {
            Some(call("task.delegate", contract_plan(api_contract())))
        }
        (Kind::Work, "Lead") => unanswered(c).map(|id| {
            send(assume(
                &id,
                "Treat value as an integer.",
                "The contract's example is 1.",
            ))
        }),
        // A recheck verifies the completed work and completes; it has
        // nothing to change.
        (Kind::Work, "Api") if objective(c.task).starts_with("Re-verify") => {
            Some(match own_artifacts(c, "test_report").last() {
                None => test_call(c),
                Some(report) => complete(c, &[report.id]),
            })
        }
        (Kind::Work, "Ui") => match c.nth {
            0 => Some(patch("ui/value.txt", "value=1")),
            1 => Some(test_call(c)),
            2 => Some(send(serde_json::json!({
                "kind": "question",
                "body": "Is value an integer?",
                "contract": "api.json",
                "blocking": true
            }))),
            // Claims completion on the verification from before the
            // rejection.
            3 => Some(complete(c, &[own_artifacts(c, "test_report")[0].id])),
            _ => None,
        },
        _ => None,
    })
    .await;
    // Slow enough that the user's rejection lands during the ui's turn.
    f.team.delay("Ui", Duration::from_millis(300));
    let root = f.start("Build the app").await;

    // The user, watching the plan: rejects the assumption once it is made.
    let engine = Arc::clone(&f.engine);
    let repo = Arc::clone(&f.repo);
    let session = f.session;
    let user = tokio::spawn(async move {
        for _ in 0..2_000 {
            let assumption = repo
                .events(session)
                .await
                .unwrap()
                .into_iter()
                .find_map(|e| match e.kind {
                    CanonicalEventKind::MessageSent { message } if message.assumption => {
                        Some(message.id)
                    }
                    _ => None,
                });
            if let Some(id) = assumption {
                engine
                    .reject_assumption(id, "value is a string in the UI.")
                    .await
                    .unwrap();
                return id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no assumption was made");
    });
    f.settle().await;
    let decision = user.await.unwrap();

    let dump = f.dump().await;
    let ui = f.child(root.id, "ui").await;
    let api = f.child(root.id, "api").await;
    let events = f.events().await;
    let rejected = events
        .iter()
        .position(|e| {
            matches!(&e.kind, CanonicalEventKind::AssumptionRejected { decision: id, .. } if *id == decision)
        })
        .unwrap_or_else(|| panic!("no rejection\n{dump}"));
    // Both items built against api.json lost their verification.
    let voided = |task: TaskId| {
        events[rejected..].iter().any(|e| {
            e.task_id == Some(task)
                && matches!(&e.kind, CanonicalEventKind::VerificationVoided { reason, .. }
                    if reason.contains(&format!("the user rejected assumption {decision}")))
        })
    };
    assert!(voided(ui.id), "{dump}");
    assert!(voided(api.id), "{dump}");
    // The ui item's stale completion was refused, and it verified again.
    let refused = events.iter().any(|e| {
        e.task_id == Some(ui.id)
            && matches!(&e.kind, CanonicalEventKind::ProviderWarning(text)
                if text.contains("requires successful verification"))
    });
    assert!(refused, "the stale completion was accepted\n{dump}");
    let verified_after = |task: TaskId| {
        events[rejected..].iter().any(|e| {
            e.task_id == Some(task)
                && matches!(
                    e.kind,
                    CanonicalEventKind::ProcessFinished {
                        verification: true,
                        exit_code: Some(0),
                        ..
                    }
                )
        })
    };
    assert!(verified_after(ui.id), "{dump}");
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let summary = root_summary(&f, root.id).await;
    assert!(
        summary.contains("rejected by the user: value is a string in the UI."),
        "{summary}"
    );
    // Rejected once only; never after the plan finished.
    assert!(f.engine.reject_assumption(decision, "again").await.is_err());
}

fn prose(text: &str) -> Response {
    Ok(vec![
        voff_provider::ProviderEvent::TextDelta(text.into()),
        voff_provider::ProviderEvent::Completed,
    ])
}

fn work_calls(list: &[(&str, serde_json::Value)]) -> Response {
    common::work::calls(list)
}
