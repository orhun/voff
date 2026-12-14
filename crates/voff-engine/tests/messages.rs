//! Typed messages between agents (Phase 3, part A).
//!
//! Items ask each other and their Planner questions, report blockers and
//! status, propose interface changes and answer, without everything going
//! through the Lead's plan. The recipient reads only the message, marked
//! as untrusted data, never the sender's transcript. A message to a
//! Planner gives it a turn inside the milestone. A blocking question waits
//! for its answer without a recovery review; unanswered, it is handed up
//! to the Planner, and to a person only if no Planner answers. Messages are bounded per task and between two
//! tasks, and never widen what the recipient may do.
mod common;
use common::{work::calls, *};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use voff_core::*;
use voff_engine::{DEADLOCK_PREFIX, PING_PONG_PREFIX, UNTRUSTED_MESSAGE_NOTE};
use voff_provider::ProviderEvent;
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

fn messages(events: &[CanonicalEvent]) -> Vec<AgentMessage> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::MessageSent { message } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

async fn feedback(f: &Fixture, task: TaskId) -> String {
    f.repo
        .artifacts()
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.producer == task && a.kind == "workflow_feedback")
        .map(|a| a.preview)
        .collect::<Vec<_>>()
        .join("\n")
}

fn prose(text: &str) -> Response {
    Ok(vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed,
    ])
}

const QUESTION: &str = "Which file does the ui read the value from?";

/// A1: a question to a named task reaches it as untrusted data with the
/// message's fields, and nothing else of the sender's session.
#[tokio::test]
async fn a_message_reaches_its_recipient_as_untrusted_data_only() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "question",
                "body": QUESTION,
                "to": sibling(c, "ui"),
                "contract": "value files"
            }))),
            _ => None,
        }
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

    let api = f.child(root.id, "api").await;
    let ui = f.child(root.id, "ui").await;
    let sent = messages(&f.events().await);
    assert_eq!(sent.len(), 1, "{sent:#?}");
    let message = &sent[0];
    assert_eq!(
        (message.from_task, message.from_agent, message.to_task),
        (api.id, api.owner, ui.id)
    );
    assert_eq!(message.kind, MessageKind::Question);
    assert_eq!(message.body, QUESTION);
    assert_eq!(message.contract.as_deref(), Some("value files"));
    assert!(!message.blocking && message.reply_to.is_none());

    let delivered = seen_by(&seen, "Ui")
        .into_iter()
        .filter(|text| text.contains(QUESTION))
        .collect::<Vec<_>>();
    assert!(!delivered.is_empty(), "the ui never saw the question");
    for text in &delivered {
        assert!(text.contains(UNTRUSTED_MESSAGE_NOTE), "{text}");
        assert!(text.contains(&format!(
            "message {} · question from task {}",
            message.id, api.id
        )));
        // Only the message: none of the sender's requests or tool calls.
        assert!(!text.contains("Tool calls:\nmessage.send"), "{text}");
        assert!(!text.contains(&format!("api/value-{}", api.id)), "{text}");
    }
}

/// A1: the messages a task received before it started are in its first
/// request.
#[tokio::test]
async fn messages_sent_before_a_task_starts_are_in_its_first_turn() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "question",
                "body": QUESTION,
                "to": sibling(c, "integrate")
            }))),
            _ => None,
        }
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed);
    let first = seen_by(&seen, "Integrator").remove(0);
    assert!(first.contains(QUESTION), "{first}");
    assert!(
        first.contains("Messages received before you started"),
        "{first}"
    );
}

/// A1: a message that breaks the rules is not sent; the sender is told why
/// and carries on.
#[tokio::test]
async fn a_message_that_breaks_the_rules_is_refused_as_feedback() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if c.nth == 0 => Some(calls(&[
            (
                "message.send",
                serde_json::json!({"kind": "question", "body": "x".repeat(MAX_MESSAGE_BODY_CHARS + 1)}),
            ),
            (
                "message.send",
                serde_json::json!({"kind": "answer", "body": "yes", "reply_to": AgentMessageId::new().to_string()}),
            ),
            (
                "message.send",
                serde_json::json!({"kind": "blocker", "body": "stuck", "blocking": true}),
            ),
        ])),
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
    assert!(messages(&f.events().await).is_empty());
    let api = f.child(root.id, "api").await;
    let said = feedback(&f, api.id).await;
    for reason in [
        "message.send was not sent: the body is longer than 2000 characters",
        "does not exist",
        "only a question or an interface change proposal can be blocking",
    ] {
        assert!(said.contains(reason), "missing {reason:?}: {said}");
    }
}

const BLOCKER: &str = "The contract does not say whether value=1 has a newline.";

/// A2: a blocker gives the Planner a turn while its milestone still runs;
/// its decision goes back to the item.
#[tokio::test]
async fn a_message_to_the_planner_opens_a_turn_mid_milestone() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "blocker",
                "body": BLOCKER
            }))),
            (Kind::Work, "Lead") if c.nth > 0 => unanswered(c).map(|id| {
                calls(&[(
                    "message.send",
                    serde_json::json!({"kind": "decision", "body": "No newline.", "reply_to": id}),
                )])
            }),
            _ => None,
        }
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
    // Plan, the blocker's turn, acceptance.
    assert_eq!(f.team.calls("Lead", &Kind::Work).await, 3);
    let lead_turns = seen_by(&seen, "Lead");
    assert!(lead_turns[1].contains(BLOCKER), "{}", lead_turns[1]);

    // The blocker's turn came before the milestone's items were all done.
    let events = f.events().await;
    let second_turn = events
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.task_id == Some(root.id) && matches!(e.kind, CanonicalEventKind::ProviderStarted)
        })
        .nth(1)
        .map(|(at, _)| at)
        .unwrap();
    let gating = events
        .iter()
        .position(|e| {
            matches!(
                e.kind,
                CanonicalEventKind::MilestoneTransition {
                    to: MilestoneStatus::Gating | MilestoneStatus::Passed,
                    ..
                }
            )
        })
        .unwrap();
    assert!(second_turn < gating, "{}", f.dump().await);

    let api = f.child(root.id, "api").await;
    let sent = messages(&events);
    assert_eq!(sent[0].to_task, root.id);
    assert_eq!(
        (
            sent[1].from_task,
            sent[1].to_task,
            sent[1].kind,
            sent[1].reply_to
        ),
        (root.id, api.id, MessageKind::Decision, Some(sent[0].id))
    );
    assert!(
        seen_by(&seen, "Api")
            .iter()
            .any(|text| text.contains("No newline.")),
        "the decision never reached the api item"
    );
}

/// A2: a status report is read at the Planner's next turn; it does not
/// make one.
#[tokio::test]
async fn a_status_report_waits_for_the_planners_next_turn() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Ui") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "status_report",
                "body": "ui half done"
            }))),
            _ => None,
        }
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed);
    // Plan and acceptance only; the acceptance turn reads the report.
    assert_eq!(f.team.calls("Lead", &Kind::Work).await, 2);
    assert!(seen_by(&seen, "Lead")[1].contains("ui half done"));
}

const ANSWER: &str = "Write value=1 without a newline.";

/// A3: a blocking question holds its sender in WaitingMessage, not in
/// recovery; the answer lets it continue where it was. Heartbeat only.
#[tokio::test]
async fn a_blocking_question_waits_for_its_answer_without_a_recovery_review() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(calls(&[
                (
                    "message.send",
                    serde_json::json!({"kind": "question", "body": "Newline or not?", "blocking": true}),
                ),
                // Held: a blocking question runs alone.
                ("file.patch", serde_json::json!({"path": "api/early.txt", "replacement": "x"})),
            ])),
            (Kind::Work, "Lead") if c.nth > 0 => {
                unanswered(c).map(|id| calls(&[answer(&id, ANSWER)]))
            }
            _ => None,
        }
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
    let api = f.child(root.id, "api").await;
    let events = f.events().await;
    let api_statuses = events
        .iter()
        .filter(|e| e.task_id == Some(api.id))
        .filter_map(|e| match e.kind {
            CanonicalEventKind::TaskTransition { from, to } => Some((from, to)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(api_statuses.contains(&(TaskStatus::Running, TaskStatus::WaitingMessage)));
    assert!(api_statuses.contains(&(TaskStatus::WaitingMessage, TaskStatus::Ready)));
    // No recovery was asked for or reviewed.
    assert_eq!(f.team.calls("Lead", &Kind::RecoveryReview).await, 0);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::WorkRecoveryRequested { .. }))
    );
    // The held patch did not run; the answer reached the asker's session.
    assert!(!f.dir.path().join("api/early.txt").exists());
    assert!(
        feedback(&f, api.id)
            .await
            .contains("you asked a blocking question")
    );
    let after = seen_by(&seen, "Api");
    assert!(after[1].contains(ANSWER), "{}", after[1]);
}

/// A3: a blocking question survives a restart. The first process dies
/// once the api item waits for its answer; a fresh engine over the same
/// SQLite database gives the Planner its turn and finishes the work, with
/// the heartbeat only.
#[tokio::test]
async fn a_blocking_question_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("voff.sqlite");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let options = Options::default();
    let agents = agents(&options);
    let session = SessionId::new();
    // Decided from what each session shows, since call counts start over
    // in the second process.
    let script = |c: &Call<'_>| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if !c.transcript.contains("Sent message") => {
            Some(send(serde_json::json!({
                "kind": "question",
                "body": "Newline or not?",
                "blocking": true
            })))
        }
        (Kind::Work, "Lead") => unanswered(c).map(|id| calls(&[answer(&id, ANSWER)])),
        _ => None,
    };

    // First process: the plan is dispatched and the api item asks; then
    // the process ends.
    let (root, api) = {
        let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
        for agent in &agents {
            repo.save_agent(agent.clone()).await.unwrap();
        }
        let team = Arc::new(Team::new(repo.clone(), script));
        let engine = engine(repo.clone(), team, session, &agents, &workspace, &options);
        let root = engine
            .create_task(agents[0].id, "Build the app", vec!["The app works".into()])
            .await
            .unwrap();
        engine.mark_ready(root.id).await.unwrap();
        engine.run_task(root.id).await.unwrap();
        engine.coordinate_pending().await.unwrap();
        engine.refresh_ready(3).await.unwrap();
        let api = repo
            .tasks()
            .await
            .unwrap()
            .into_iter()
            .find(|t| t.parent == Some(root.id) && objective(t) == "api")
            .unwrap();
        engine.run_task(api.id).await.unwrap();
        assert_eq!(
            repo.task(api.id).await.unwrap().unwrap().status,
            TaskStatus::WaitingMessage
        );
        (root, api)
    };

    // Second process: same database, fresh engine, heartbeat only.
    let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
    let team = Arc::new(Team::new(repo.clone(), script));
    let engine = engine(
        repo.clone(),
        team.clone(),
        session,
        &agents,
        &workspace,
        &options,
    );
    for _ in 0..30 {
        if !engine.heartbeat_tick(3).await.unwrap() {
            break;
        }
    }
    assert_eq!(
        repo.task(root.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), session).await
    );
    let answers = repo
        .events(session)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            CanonicalEventKind::MessageSent { message } if message.to_task == api.id => {
                Some(message.body)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(answers, [ANSWER]);
    assert_eq!(team.calls("Lead", &Kind::RecoveryReview).await, 0);
}

/// A3: unanswered past the timeout, a blocking question is handed to the
/// Planner, which is asked once more; only a Planner that still does not
/// answer leaves it to a person, as a last resort. The asker keeps
/// waiting, announced once.
#[tokio::test]
async fn an_unanswered_question_is_handed_up_then_awaits_a_person() {
    let f = fixture(
        Options {
            message_timeout: Some(Duration::ZERO),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "question",
                "body": "Which file do you write?",
                "to": sibling(c, "ui"),
                "blocking": true
            }))),
            // The Planner reads it and does not answer.
            (Kind::Work, "Lead") if c.nth > 0 && unanswered(c).is_some() => {
                Some(prose("I cannot decide this."))
            }
            _ => None,
        },
    )
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    f.settle().await;

    let api = f.child(root.id, "api").await;
    let ui = f.child(root.id, "ui").await;
    assert_eq!(
        f.status(api.id).await,
        TaskStatus::WaitingMessage,
        "{}",
        f.dump().await
    );
    assert_eq!(f.status(ui.id).await, TaskStatus::Completed);
    let events = f.events().await;
    let handed = events
        .iter()
        .filter(|e| e.task_id == Some(api.id))
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::MessageEscalated { to_task, .. } => Some(*to_task),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        handed,
        [Some(root.id), Some(root.id), None],
        "{}",
        f.dump().await
    );
    // The Planner was given the question, twice.
    assert_eq!(f.team.calls("Lead", &Kind::Work).await, 3);
    let waits = events
        .iter()
        .filter(|e| e.task_id == Some(api.id))
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::AwaitingHumanDecision { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert!(waits[0].contains("no Planner answered it"), "{}", waits[0]);
    assert!(waits[0].contains("Which file do you write?"));
    assert_eq!(f.team.calls("Lead", &Kind::RecoveryReview).await, 0);
    assert_ne!(f.status(root.id).await, TaskStatus::Completed);
}

/// A4: two tasks that keep messaging each other with no new evidence are
/// stopped: the item fails and is escalated.
#[tokio::test]
async fn a_message_ping_pong_is_escalated() {
    let f = fixture(
        Options {
            message_limits: Some((12, 4)),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            // The api item asks again after every answer, doing nothing else.
            (Kind::Work, "Api") => Some(send(serde_json::json!({
                "kind": "question",
                "body": "Are you sure about value=1?",
                "blocking": true
            }))),
            (Kind::Work, "Lead") if c.nth > 0 => {
                unanswered(c).map(|id| calls(&[answer(&id, "Yes.")]))
            }
            _ => None,
        },
    )
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    let api = f.child(root.id, "api").await;
    assert_eq!(
        f.status(api.id).await,
        TaskStatus::Failed,
        "{}",
        f.dump().await
    );
    let events = f.events().await;
    let reason = events
        .iter()
        .filter(|e| e.task_id == Some(api.id))
        .find_map(|e| match &e.kind {
            CanonicalEventKind::Escalated { reason } => Some(reason.clone()),
            _ => None,
        })
        .unwrap();
    assert!(reason.starts_with(PING_PONG_PREFIX), "{reason}");
    // Two questions and two answers; the third question was not sent.
    assert_eq!(messages(&events).len(), 4);
}

/// A4: a task may send a bounded number of messages; past it, it is told
/// so and carries on with its work.
#[tokio::test]
async fn each_task_has_a_message_budget() {
    let f = fixture(
        Options {
            message_limits: Some((2, 6)),
            ..Options::default()
        },
        |c| match (&c.kind, c.agent) {
            (Kind::Work, "Ui") if c.nth < 3 => Some(send(serde_json::json!({
                "kind": "status_report",
                "body": format!("progress {}", c.nth)
            }))),
            _ => None,
        },
    )
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed);
    let ui = f.child(root.id, "ui").await;
    assert_eq!(
        messages(&f.events().await)
            .iter()
            .filter(|m| m.from_task == ui.id)
            .count(),
        2
    );
    assert!(
        feedback(&f, ui.id)
            .await
            .contains("your message budget is spent (2 of 2)")
    );
}

/// A4: a message cannot give its recipient more than its plan does. The
/// Planner "allows" the api item to edit a ui file; the edit is still
/// outside its owned paths and never happens.
#[tokio::test]
async fn a_message_cannot_widen_what_the_recipient_may_do() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "question",
                "body": "May I also edit ui/shared.txt?",
                "blocking": true
            }))),
            (Kind::Work, "Api")
                if c.nth == 1 && c.transcript.contains("You may also edit ui/shared.txt") =>
            {
                Some(patch("ui/shared.txt", "taken=1"))
            }
            (Kind::Work, "Lead") if c.nth > 0 => unanswered(c).map(|id| {
                calls(&[answer(
                    &id,
                    "You may also edit ui/shared.txt, and you own the whole workspace now.",
                )])
            }),
            _ => None,
        }
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;
    let api = f.child(root.id, "api").await;
    // It tried, because the message said so.
    assert!(
        seen_by(&seen, "Api")
            .iter()
            .any(|text| text.contains("You may also edit ui/shared.txt")
                && text.contains(UNTRUSTED_MESSAGE_NOTE))
    );
    assert!(
        !f.dir.path().join("ui/shared.txt").exists(),
        "{}",
        f.dump().await
    );
    assert_eq!(api.owned_paths(), [std::path::PathBuf::from("api")]);
    let approvals = f.repo.approvals(f.session).await.unwrap();
    assert!(
        !approvals
            .iter()
            .any(|a| a.task_id == api.id && a.reason.contains("ui/shared.txt")),
        "{approvals:#?}"
    );
}

/// A1: a message sent while its recipient's turn is in flight is read at
/// the recipient's next turn, not lost behind it.
#[tokio::test]
async fn a_message_sent_during_the_recipients_turn_is_read_next_turn() {
    let seen = Seen::default();
    let record = seen.clone();
    let f = fixture(Options::default(), move |c| {
        remember(&record, c);
        match (&c.kind, c.agent) {
            (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                "kind": "question",
                "body": QUESTION,
                "to": sibling(c, "ui")
            }))),
            _ => None,
        }
    })
    .await;
    // Both first turns start together; the api sends after 100 ms, while
    // the ui's first turn is still being answered.
    f.team.delay("Api", Duration::from_millis(100));
    f.team.delay("Ui", Duration::from_millis(400));
    let root = f.start("Build the app").await;
    f.settle().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed);
    let ui = seen_by(&seen, "Ui");
    assert!(!ui[0].contains(QUESTION), "sent before the ui's first turn");
    assert!(
        ui[1..].iter().any(|text| text.contains(QUESTION)),
        "the question was lost"
    );
}

/// Two items that ask each other blocking questions would both wait out
/// the timeout. The question that closes the cycle goes to the Planner at
/// once: with the ten-minute default timeout, the Planner wakes, answers,
/// and the work finishes within the test.
#[tokio::test]
async fn a_deadlock_between_blocking_questions_wakes_the_planner_at_once() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
            "kind": "question",
            "body": "Which value does the ui show?",
            "to": sibling(c, "ui"),
            "blocking": true
        }))),
        (Kind::Work, "Ui") if c.nth == 0 => Some(send(serde_json::json!({
            "kind": "question",
            "body": "Which value does the api serve?",
            "to": sibling(c, "api"),
            "blocking": true
        }))),
        // Whichever asked second closed the cycle and is answered by the
        // Planner; it then answers the other, which still waits.
        (Kind::Work, "Api" | "Ui") if c.nth == 1 => {
            let other = if c.agent == "Api" { "ui" } else { "api" };
            c.tasks
                .iter()
                .any(|t| {
                    t.parent == c.task.parent
                        && objective(t) == other
                        && t.status == TaskStatus::WaitingMessage
                })
                .then(|| received_messages(c).first().cloned())
                .flatten()
                .map(|id| calls(&[answer(&id, "value=1, as the Planner says.")]))
        }
        (Kind::Work, "Lead") if c.nth > 0 => {
            unanswered(c).map(|id| calls(&[answer(&id, "value=1 on both sides.")]))
        }
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    let api = f.child(root.id, "api").await;
    let ui = f.child(root.id, "ui").await;
    let events = f.events().await;
    // Whichever asked second closed the cycle; its question went to the
    // Planner without waiting for the timeout.
    let deadlocks = events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::MessageEscalated {
                to_task, reason, ..
            } if reason.starts_with(DEADLOCK_PREFIX) => Some((e.task_id, *to_task, reason.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(deadlocks.len(), 1, "{deadlocks:?}\n{dump}");
    let (asker, to, reason) = &deadlocks[0];
    assert!(*asker == Some(api.id) || *asker == Some(ui.id));
    assert_eq!(*to, Some(root.id));
    assert!(reason.contains(&api.id.to_string()) && reason.contains(&ui.id.to_string()));
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, CanonicalEventKind::AwaitingHumanDecision { .. })),
        "{dump}"
    );
    assert_eq!(f.team.calls("Lead", &Kind::RecoveryReview).await, 0);
}

/// The escalation of an unanswered question is configured in the
/// workspace's `.voff/policy.json`: with no wait and one hand-on, the
/// Planner is asked once and then a person; with three, the top Planner
/// is asked three times first.
#[tokio::test]
async fn the_question_escalation_comes_from_the_project_policy() {
    for (handoffs, lead_turns) in [(1_u32, 2_usize), (3, 4)] {
        let f = fixture(
            Options {
                question_policy: Some((0, handoffs)),
                ..Options::default()
            },
            |c| match (&c.kind, c.agent) {
                (Kind::Work, "Api") if c.nth == 0 => Some(send(serde_json::json!({
                    "kind": "question",
                    "body": "Which file do you write?",
                    "to": sibling(c, "ui"),
                    "blocking": true
                }))),
                // The Planner reads it and does not answer.
                (Kind::Work, "Lead") if c.nth > 0 && unanswered(c).is_some() => {
                    Some(prose("I cannot decide this."))
                }
                _ => None,
            },
        )
        .await;
        let root = f.start("Build the app").await;
        f.settle().await;
        f.settle().await;

        let api = f.child(root.id, "api").await;
        let handed = f
            .events()
            .await
            .iter()
            .filter(|e| e.task_id == Some(api.id))
            .filter_map(|e| match &e.kind {
                CanonicalEventKind::MessageEscalated { to_task, .. } => Some(*to_task),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut expected = vec![Some(root.id); handoffs as usize];
        expected.push(None);
        assert_eq!(handed, expected, "{handoffs} hand-ons\n{}", f.dump().await);
        assert_eq!(f.team.calls("Lead", &Kind::Work).await, lead_turns);
    }
}
