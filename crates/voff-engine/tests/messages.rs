//! Typed messages between agents (Phase 3, part A).
//!
//! Items ask each other and their Planner questions, report blockers and
//! status, propose interface changes and answer, without everything going
//! through the Lead's plan. The recipient reads only the message, marked
//! as untrusted data, never the sender's transcript. A message to a
//! Planner gives it a turn inside the milestone. A blocking question waits
//! for its answer without a recovery review; unanswered, it is handed up
//! and finally to a person. Messages are bounded per task and between two
//! tasks, and never widen what the recipient may do.
mod common;
use common::{work::calls, *};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use voff_core::*;
use voff_engine::UNTRUSTED_MESSAGE_NOTE;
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
        "only a question can be blocking",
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
