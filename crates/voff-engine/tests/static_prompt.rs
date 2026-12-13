//! Phase 1: the static instructions are short and go first, identical on
//! every work request, so providers can cache them.
mod common;

use common::work::*;
use common::*;
use voff_provider::CanonicalRequest;

/// A conservative token estimate: 3.5 characters per token (English text
/// usually runs near 4).
fn tokens(text: &str) -> usize {
    (text.chars().count() * 2).div_ceil(7)
}

fn static_text(request: &CanonicalRequest) -> String {
    let mut text = voff_prompts::workflow::WORK_INSTRUCTIONS.to_owned();
    for tool in &request.tools {
        text.push('\n');
        text.push_str(&tool.description);
    }
    text
}

async fn finished_run() -> Run {
    let run = start(|c| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") => Some(delegate_or_accept(c)),
        (Kind::Work, "Api") => Some(worker_after_read(c, true)),
        _ => None,
    })
    .await;
    let errors = run.drive().await;
    assert!(errors.is_empty(), "{errors:?}");
    run.assert_completed().await;
    run
}

/// WORK_INSTRUCTIONS and every tool description a work request carries
/// stay under 2,000 tokens, for the Lead and for a worker.
#[tokio::test]
async fn static_instructions_stay_under_two_thousand_tokens() {
    let run = finished_run().await;
    let requests = run.capture.work_requests().await;
    assert!(requests.len() >= 3);
    for request in &requests {
        let text = static_text(request);
        let estimate = tokens(&text);
        assert!(
            estimate < 2_000,
            "static instructions are about {estimate} tokens ({} characters)",
            text.chars().count()
        );
    }
}

/// Every work request, Lead or worker, first turn or later, starts with
/// the same static instructions.
#[tokio::test]
async fn every_work_request_starts_with_the_same_static_prefix() {
    let run = finished_run().await;
    let requests = run.capture.work_requests().await;
    for request in &requests {
        assert!(
            request.messages[0]
                .content
                .starts_with(voff_prompts::workflow::WORK_INSTRUCTIONS),
            "{}",
            &request.messages[0].content[..200.min(request.messages[0].content.len())]
        );
    }
    // A worker's tool definitions are the same on each of its turns.
    let child = run.child().await.id;
    let worker = requests
        .iter()
        .filter(|r| r.task_id == child)
        .collect::<Vec<_>>();
    assert!(worker.len() >= 2);
    for pair in worker.windows(2) {
        let names = |r: &CanonicalRequest| {
            r.tools
                .iter()
                .map(|t| {
                    (
                        t.name.clone(),
                        t.description.clone(),
                        t.input_schema.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(names(pair[0]), names(pair[1]));
    }
}
