//! Phase 3 B2: interface change proposals and what they void.
//!
//! A worker proposes a new version of a contract; the Planner decides. An
//! accepted proposal becomes the contract's next version, and every item
//! that builds against the contract can no longer rely on its
//! verification: a running item is told and must verify again, a
//! completed one gets a recheck item that the work after it waits for. A
//! rejected proposal returns to the proposer as a decision with its
//! reason.
mod common;
use common::*;
use std::sync::{Arc, Mutex};
use voff_core::*;
use voff_storage::Repository;

/// Version numbers and accepted proposals of api.json, in order.
fn api_versions(events: &[CanonicalEvent]) -> Vec<(u32, Option<AgentMessageId>)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::ContractVersioned {
                name,
                version,
                proposal,
                ..
            } if name == "api.json" => Some((*version, *proposal)),
            _ => None,
        })
        .collect()
}

/// The proposals sent, in order.
fn proposals(events: &[CanonicalEvent]) -> Vec<AgentMessage> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::MessageSent { message }
                if message.kind == MessageKind::InterfaceChangeProposal =>
            {
                Some(message.clone())
            }
            _ => None,
        })
        .collect()
}

/// Voided verifications: item and recheck.
fn voided(events: &[CanonicalEvent]) -> Vec<(TaskId, Option<TaskId>)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::VerificationVoided { recheck, .. } => Some((e.task_id?, *recheck)),
            _ => None,
        })
        .collect()
}

/// When a task completed.
fn completed_at(events: &[CanonicalEvent], task: TaskId) -> Option<usize> {
    events.iter().position(|e| {
        e.task_id == Some(task)
            && matches!(
                e.kind,
                CanonicalEventKind::TaskTransition {
                    to: TaskStatus::Completed,
                    ..
                }
            )
    })
}

type Seen = Arc<Mutex<Vec<(String, String)>>>;

fn transcripts_of(seen: &Seen, agent: &str) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(who, _)| who == agent)
        .map(|(_, text)| text.clone())
        .collect()
}

/// Acceptance: Api and Ui disagree on the API's response field. Ui has
/// already completed against version 1 when Api proposes `amount`. The
/// Planner, woken by the proposal, accepts it: api.json becomes version 2,
/// Ui's work is verified again by a recheck item that the integration
/// waits for, and Api continues from the decision. Only the heartbeat
/// drives the run.
#[tokio::test]
async fn an_accepted_proposal_versions_the_contract_and_rechecks_the_other_item() {
    let seen: Seen = Arc::default();
    let f = {
        let seen = seen.clone();
        fixture(Options::default(), move |c| {
            if c.kind == Kind::Work {
                seen.lock()
                    .unwrap()
                    .push((c.agent.to_owned(), c.transcript.to_owned()));
            }
            match (&c.kind, c.agent) {
                (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                    Some(call("task.delegate", contract_plan(api_contract())))
                }
                (Kind::Work, "Lead") => unanswered(c).map(|id| {
                    send(decide(
                        &id,
                        true,
                        "Agreed: amount is the field; Ui follows it.",
                    ))
                }),
                // Ui completes against version 1 before Api proposes.
                (Kind::Work, "Api")
                    if !c.transcript.contains("interface_change_proposal, blocking") =>
                {
                    let ui_done = c
                        .tasks
                        .iter()
                        .any(|t| objective(t) == "ui" && t.status == TaskStatus::Completed);
                    Some(send(if ui_done {
                        propose_amount()
                    } else {
                        serde_json::json!({"kind": "status_report", "body": "Reading the API contract."})
                    }))
                }
                _ => None,
            }
        })
        .await
    };
    let root = f.start("Build the app").await;
    f.settle().await;

    let events = f.events().await;
    let dump = f.dump().await;
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
    let proposal = proposals(&events).remove(0);
    assert_eq!(
        api_versions(&events),
        [(1, None), (2, Some(proposal.id))],
        "{dump}"
    );
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("contracts/api.json")).unwrap(),
        API_CONTRACT_V2
    );
    let api = f.child(root.id, "api").await;
    let ui = f.child(root.id, "ui").await;
    let integrate = f.child(root.id, "integrate").await;
    // Ui was complete: a recheck item verifies it again.
    let voids = voided(&events);
    let recheck = voids
        .iter()
        .find(|(item, _)| *item == ui.id)
        .and_then(|(_, recheck)| *recheck)
        .unwrap_or_else(|| panic!("no recheck for ui\n{dump}"));
    // Api was running: it is told, with no recheck of its own.
    assert!(voids.contains(&(api.id, None)), "{voids:?}");
    let recheck = f.repo.task(recheck).await.unwrap().unwrap();
    assert_eq!(recheck.owner, ui.owner);
    assert_eq!(recheck.parent, Some(root.id));
    assert_eq!(recheck.contract_refs, ["api.json"]);
    assert!(
        recheck
            .objective
            .starts_with(&format!("Re-verify task {}", ui.id)),
        "{}",
        recheck.objective
    );
    assert_eq!(recheck.status, TaskStatus::Completed);
    let reports = f.repo.artifacts().await.unwrap();
    assert!(
        reports
            .iter()
            .any(|a| a.producer == recheck.id && a.kind == "test_report"),
        "the recheck ran its verification\n{dump}"
    );
    // The integration waited for the recheck.
    assert!(
        events.iter().any(|e| matches!(
            e.kind,
            CanonicalEventKind::DependencyAdded { task, depends_on }
                if task == integrate.id && depends_on == recheck.id
        )),
        "{dump}"
    );
    assert!(completed_at(&events, recheck.id) < completed_at(&events, integrate.id));
    // Api was given the decision and the new version.
    let api_turns = transcripts_of(&seen, "Api");
    let later = api_turns[1..].join("\n");
    assert!(later.contains("proposal accepted"), "{later}");
    assert!(later.contains("Agreed: amount is the field"), "{later}");
    assert!(
        later.contains("contracts/api.json is now version 2"),
        "{later}"
    );
    assert!(later.contains("\\\"amount\\\": 1") || later.contains("amount"));
    assert_eq!(f.team.calls("Lead", &Kind::RecoveryReview).await, 0);
}

/// A running item that verified before its contract changed must verify
/// again: its completion is refused until it does.
#[tokio::test]
async fn a_running_item_verifies_again_after_its_contract_changes() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => {
            Some(call("task.delegate", contract_plan(api_contract())))
        }
        (Kind::Work, "Lead") => unanswered(c).map(|id| send(decide(&id, true, "Agreed."))),
        (Kind::Work, "Api") => match c.nth {
            0 => Some(patch("api/value.txt", "amount=1")),
            1 => Some(test_call(c)),
            2 => Some(send(propose_amount())),
            // Claims completion on the verification from before version 2.
            3 => Some(complete(c, &[own_artifacts(c, "test_report")[0].id])),
            _ => None,
        },
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.settle().await;

    let dump = f.dump().await;
    let api = f.child(root.id, "api").await;
    let events = f.events().await;
    let refused = events.iter().any(|e| {
        e.task_id == Some(api.id)
            && matches!(&e.kind, CanonicalEventKind::ProviderWarning(text)
                if text.contains("requires successful verification"))
    });
    assert!(refused, "the stale completion was accepted\n{dump}");
    let version_2 = events
        .iter()
        .position(|e| {
            matches!(
                e.kind,
                CanonicalEventKind::ContractVersioned { version: 2, .. }
            )
        })
        .unwrap();
    let verified_after = events[version_2..].iter().any(|e| {
        e.task_id == Some(api.id)
            && matches!(
                e.kind,
                CanonicalEventKind::ProcessFinished {
                    verification: true,
                    exit_code: Some(0),
                    ..
                }
            )
    });
    assert!(verified_after, "{dump}");
    assert_eq!(f.status(api.id).await, TaskStatus::Completed, "{dump}");
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
}

/// A rejected proposal changes nothing and returns to the proposer as a
/// decision with the Planner's reason. A reply to a proposal that is not
/// such a decision is refused as feedback.
#[tokio::test]
async fn a_rejected_proposal_returns_a_reasoned_decision() {
    let seen: Seen = Arc::default();
    let f =
        {
            let seen = seen.clone();
            fixture(Options::default(), move |c| {
            if c.kind == Kind::Work {
                seen.lock()
                    .unwrap()
                    .push((c.agent.to_owned(), c.transcript.to_owned()));
            }
            match (&c.kind, c.agent) {
                (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                    Some(call("task.delegate", contract_plan(api_contract())))
                }
                (Kind::Work, "Lead") => {
                    let id = received_messages(c).last().cloned()?;
                    if c.transcript.contains("\"accepted\":false") {
                        None
                    } else if c.transcript.contains("reply with a decision that sets accepted") {
                        Some(send(decide(&id, false, "Keep value: the UI already ships it.")))
                    } else {
                        Some(send(
                            serde_json::json!({"kind": "answer", "body": "Fine.", "reply_to": id}),
                        ))
                    }
                }
                (Kind::Work, "Api") if c.nth == 0 => Some(send(propose_amount())),
                _ => None,
            }
        })
        .await
        };
    let root = f.start("Build the app").await;
    f.settle().await;

    let events = f.events().await;
    let dump = f.dump().await;
    assert_eq!(api_versions(&events), [(1, None)], "{dump}");
    assert!(voided(&events).is_empty());
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("contracts/api.json")).unwrap(),
        API_CONTRACT
    );
    let decisions = events
        .iter()
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::MessageSent { message } if message.kind.is_reply() => {
                Some(message.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(decisions.len(), 1, "the plain answer was refused\n{dump}");
    assert_eq!(decisions[0].accepted, Some(false));
    let later = transcripts_of(&seen, "Api")[1..].join("\n");
    assert!(later.contains("proposal rejected"), "{later}");
    assert!(later.contains("Keep value: the UI already ships it."));
    assert_eq!(f.status(root.id).await, TaskStatus::Completed, "{dump}");
}

/// A proposed contract that does not parse is not sent: the proposer is
/// told why.
#[tokio::test]
async fn a_proposal_that_does_not_parse_is_refused() {
    let seen: Seen = Arc::default();
    let f = {
        let seen = seen.clone();
        fixture(Options::default(), move |c| {
            if c.kind == Kind::Work {
                seen.lock()
                    .unwrap()
                    .push((c.agent.to_owned(), c.transcript.to_owned()));
            }
            match (&c.kind, c.agent) {
                (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                    Some(call("task.delegate", contract_plan(api_contract())))
                }
                (Kind::Work, "Api") if c.nth == 0 => {
                    let mut proposal = propose_amount();
                    proposal["content"] = "{\"paths\": [unclosed".into();
                    Some(send(proposal))
                }
                _ => None,
            }
        })
        .await
    };
    let root = f.start("Build the app").await;
    f.settle().await;

    let events = f.events().await;
    assert!(proposals(&events).is_empty());
    let second = transcripts_of(&seen, "Api")[1].clone();
    assert!(
        second.contains("the proposed contracts/api.json is not a valid openapi contract"),
        "{second}"
    );
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
}
