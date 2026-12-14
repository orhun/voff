//! Phase 4 (A1): the token ledger. Every provider call is recorded once,
//! attributed to its run, milestone, item, role and category, and the
//! ledger reconciles with the usage the provider reported. An item that
//! spends its token budget fails and is escalated, as Phase 0's budgets do.
mod common;
use common::work::*;
use common::*;
use voff_core::*;
use voff_engine::TOKEN_BUDGET_PREFIX;
use voff_storage::Repository;

/// The worker first claims completion with no evidence (rejected before
/// anything in the response runs), then reports a blocker (repaired after
/// a recovery review), then reads, patches, tests and completes.
fn rejected_then_repaired(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate_or_accept(c)),
        (Kind::Work, "Api") => Some(match c.nth {
            0 => complete(c, &[]),
            1 => blocked("I need to know whether app.js may change."),
            2 => calls(&[read("app.js")]),
            _ => worker_after_read(c, true),
        }),
        _ => None,
    }
}

#[tokio::test]
async fn the_ledger_reconciles_with_the_providers_usage() {
    let run = start(rejected_then_repaired).await;
    let errors = run.drive().await;
    run.assert_completed().await;
    assert!(errors.is_empty(), "{errors:?}");

    let ledger = run.engine.token_ledger().await.unwrap();
    let calls = run.team.log.lock().await.len();
    assert_eq!(ledger.len(), calls, "one ledger entry per provider call");
    assert!(ledger.iter().all(|entry| !entry.estimated));

    // Against the Usage events recorded from the same responses...
    let reconciliation = run.engine.token_reconciliation().await.unwrap();
    assert!(
        reconciliation.difference_percent() < 1.0,
        "{reconciliation:?}"
    );
    // ...and against what the provider itself reported.
    let reported = *run.team.reported.lock().unwrap();
    let mut ledger_total = TokenCount::default();
    for entry in &ledger {
        ledger_total.add(entry.tokens);
    }
    let gap = |a: u64, b: u64| a.abs_diff(b) as f64 * 100.0 / b.max(1) as f64;
    assert!(
        gap(ledger_total.input, reported.input) < 1.0
            && gap(ledger_total.cached_input, reported.cached_input) < 1.0
            && gap(ledger_total.output, reported.output) < 1.0,
        "ledger {ledger_total:?} against reported {reported:?}"
    );
    let summary = run.engine.token_summary(run.root).await.unwrap();
    assert_eq!(summary.total, ledger_total);
    assert_eq!(summary.calls, calls);
}

#[tokio::test]
async fn each_call_is_attributed_to_run_milestone_item_role_and_category() {
    let run = start(rejected_then_repaired).await;
    run.drive().await;
    run.assert_completed().await;
    let child = run.child().await;
    let ledger = run.engine.token_ledger().await.unwrap();
    assert!(ledger.iter().all(|entry| entry.run == run.root));

    let of = |item: TaskId, category: TokenCategory| {
        ledger
            .iter()
            .filter(|entry| entry.item == item && entry.category == category)
            .collect::<Vec<_>>()
    };
    // The Lead plans before any milestone exists, and accepts after the
    // only one passed: both outside milestones.
    let planning = of(run.root, TokenCategory::Planning);
    assert_eq!(planning.len(), 2, "{ledger:#?}");
    assert!(planning.iter().all(|entry| entry.role == "Lead"));
    assert!(planning.iter().all(|entry| entry.milestone_order.is_none()));
    // A single delegation is not a milestone: the worker's calls are
    // outside milestones too.
    let worker = ledger
        .iter()
        .filter(|entry| entry.item == child.id && entry.role == "Api")
        .collect::<Vec<_>>();
    assert!(child.milestone.is_none());
    assert!(worker.iter().all(|entry| entry.milestone_order.is_none()));
    // Before the repair it implements; after it, every turn is a retry.
    assert_eq!(of(child.id, TokenCategory::Implementation).len(), 2);
    assert!(!of(child.id, TokenCategory::Retry).is_empty());
    // The recovery review and the action reviews are the item's, made by
    // the reviewing Lead.
    let reviews = of(child.id, TokenCategory::Review);
    assert!(!reviews.is_empty());
    assert!(reviews.iter().all(|entry| entry.role == "Lead"));
}

/// A planned milestone: its items' calls, and the reviews of their
/// actions, belong to it; the Lead's plan before it and its acceptance
/// after it do not.
#[tokio::test]
async fn calls_are_attributed_to_the_milestone_they_serve() {
    let f = fixture(Options::default(), |c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if c.nth == 0 => Some(call("task.delegate", phase_one_plan())),
        _ => None,
    })
    .await;
    let root = f.start("Build the app").await;
    f.drive(root.id).await;
    f.settle().await;
    assert_eq!(
        f.status(root.id).await,
        TaskStatus::Completed,
        "{}",
        f.dump().await
    );
    let children = f.children(root.id).await;
    let ledger = f.engine.token_ledger().await.unwrap();
    for child in &children {
        let own = ledger
            .iter()
            .filter(|entry| entry.item == child.id)
            .collect::<Vec<_>>();
        assert!(!own.is_empty(), "{}", objective(child));
        assert!(
            own.iter().all(|entry| entry.milestone == child.milestone
                && child.milestone.is_some()
                && entry.milestone_order == Some(1)),
            "{own:#?}"
        );
    }
    let lead = ledger
        .iter()
        .filter(|entry| entry.item == root.id)
        .collect::<Vec<_>>();
    assert!(
        lead.iter().all(|entry| entry.milestone_order.is_none()),
        "{lead:#?}"
    );
    let summary = f.engine.token_summary(root.id).await.unwrap();
    let orders = summary
        .milestones
        .iter()
        .map(|(order, _)| *order)
        .collect::<Vec<_>>();
    assert_eq!(orders, [None, Some(1)]);
    let mut by_milestone = TokenCount::default();
    for (_, tokens) in &summary.milestones {
        by_milestone.add(*tokens);
    }
    assert_eq!(by_milestone, summary.total);
}

/// A worker that never finishes: each turn reads another part of app.js.
fn endless_reader(c: &Call<'_>) -> Option<Response> {
    match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate_or_accept(c)),
        (Kind::Work, "Api") => Some(calls(&[(
            "file.read",
            serde_json::json!({"path": "app.js", "offset": c.nth}),
        )])),
        _ => None,
    }
}

async fn spent(run: &Run, item: TaskId) -> u64 {
    run.engine
        .token_ledger()
        .await
        .unwrap()
        .iter()
        .filter(|entry| entry.item == item)
        .map(|entry| entry.tokens.total())
        .sum()
}

#[tokio::test]
async fn a_spent_token_budget_fails_and_escalates_the_item() {
    let run = start_with(
        Options {
            max_tokens: Some(12_000),
            ..Options::default()
        },
        endless_reader,
    )
    .await;
    run.drive().await;
    let child = run.child().await;
    assert_eq!(
        run.status(child.id).await,
        TaskStatus::Failed,
        "{}",
        dump(run.repo.as_ref(), run.session).await
    );
    let events = run.events().await;
    let reasons = events
        .iter()
        .filter(|e| e.task_id == Some(child.id))
        .filter_map(|e| match &e.kind {
            CanonicalEventKind::Escalated { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(reasons[0].starts_with(TOKEN_BUDGET_PREFIX), "{reasons:?}");
    let used = spent(&run, child.id).await;
    assert!(used >= 12_000, "{used}");
    // Far below the 40-turn budget: the token budget stopped it.
    let turns = run.team.task_calls(child.id, &Kind::Work).await;
    assert!(turns < 10, "{turns} turns");
    // Nothing runs on it afterwards.
    for _ in 0..5 {
        run.engine.heartbeat_tick(3).await.unwrap();
    }
    assert_eq!(run.team.task_calls(child.id, &Kind::Work).await, turns);
}

#[tokio::test]
async fn an_items_own_token_budget_is_kept() {
    let run = start(endless_reader).await;
    // The Lead delegates; its plan is approved and the item created.
    run.engine.run_task(run.root).await.unwrap();
    for _ in 0..5 {
        if run
            .repo
            .tasks()
            .await
            .unwrap()
            .iter()
            .any(|t| t.parent == Some(run.root))
        {
            break;
        }
        run.engine.heartbeat_tick(0).await.unwrap();
    }
    let mut child = run.child().await;
    assert_eq!(run.team.task_calls(child.id, &Kind::Work).await, 0);
    child.budget.max_tokens = Some(8_000);
    run.repo.save_task(child.clone()).await.unwrap();
    run.drive().await;
    assert_eq!(run.status(child.id).await, TaskStatus::Failed);
    let used = spent(&run, child.id).await;
    assert!((8_000..12_000).contains(&used), "{used}");
    assert!(run.events().await.iter().any(|e| {
        e.task_id == Some(child.id)
            && matches!(&e.kind, CanonicalEventKind::Escalated { reason } if reason.contains("of 8000 tokens"))
    }));
}
