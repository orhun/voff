//! The token ledger (Phase 4). Every provider call is recorded once, as a
//! [`CanonicalEventKind::TokensSpent`] entry attributed to the run (the root
//! task), the milestone, the item, the answering role and what the call was
//! for. A call whose provider reports no usage is estimated from the
//! characters sent and received, and marked as estimated.
//!
//! The ledger reconciles with the provider's own usage reports: the
//! `Usage` events recorded from the same responses.
use super::*;
use std::collections::BTreeMap;

/// Input and output tokens one item may spend, reviews of its actions
/// included, unless its budget sets fewer.
pub const DEFAULT_MAX_TOKENS: u64 = 2_000_000;
pub const TOKEN_BUDGET_PREFIX: &str = "token budget exhausted";

/// Estimated tokens of `chars` characters: 3.5 characters per token,
/// rounded up.
#[must_use]
pub fn estimated_tokens(chars: usize) -> u64 {
    u64::try_from(chars.saturating_mul(2).div_ceil(7)).unwrap_or(u64::MAX)
}

/// Characters a request sends: its messages and its tool definitions.
pub(super) fn request_chars(request: &CanonicalRequest) -> usize {
    request
        .messages
        .iter()
        .map(|message| message.content.chars().count())
        .sum::<usize>()
        + request
            .tools
            .iter()
            .map(|tool| {
                tool.name.chars().count()
                    + tool.description.chars().count()
                    + tool.input_schema.chars().count()
            })
            .sum::<usize>()
}

/// Characters a response returned: its text and its tool calls.
fn response_chars(response: &[ProviderEvent]) -> usize {
    response
        .iter()
        .map(|event| match event {
            ProviderEvent::TextDelta(text) => text.chars().count(),
            ProviderEvent::ToolRequest(call) => {
                call.name.chars().count() + call.arguments_json.chars().count()
            }
            _ => 0,
        })
        .sum()
}

/// The usage the provider reported in a response, summed over its usage
/// reports, and the model it named; None if it reported none.
pub(super) fn reported_usage(response: &[ProviderEvent]) -> Option<(TokenCount, Option<String>)> {
    let mut found = None::<(TokenCount, Option<String>)>;
    for event in response {
        if let ProviderEvent::Usage(usage) = event {
            let (count, model) = found.get_or_insert_with(Default::default);
            count.add(TokenCount {
                input: usage.input_tokens,
                cached_input: usage.cached_input_tokens,
                output: usage.output_tokens,
            });
            if usage.model.as_ref().is_some_and(|m| !m.trim().is_empty()) {
                model.clone_from(&usage.model);
            }
        }
    }
    found
}

/// What a work turn was spent on, from what it did: a turn that only sent
/// messages is communication; otherwise a turn after an automatic repair
/// is a retry, a planner's turn is planning, and a worker's is
/// implementation.
pub(super) fn work_category(
    response: &[ProviderEvent],
    planner: bool,
    repaired: bool,
) -> TokenCategory {
    let mut calls = response.iter().filter_map(|event| match event {
        ProviderEvent::ToolRequest(call) => Some(call.name.as_str()),
        _ => None,
    });
    let first = calls.next();
    if first == Some(messages::MESSAGE_TOOL) && calls.all(|name| name == messages::MESSAGE_TOOL) {
        TokenCategory::Communication
    } else if repaired {
        TokenCategory::Retry
    } else if planner {
        TokenCategory::Planning
    } else {
        TokenCategory::Implementation
    }
}

/// Ledger totals of one run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenSummary {
    pub total: TokenCount,
    /// By milestone order; None for calls outside any milestone (the first
    /// plan, and the acceptance turn after the last milestone).
    pub milestones: Vec<(Option<u16>, TokenCount)>,
    pub categories: Vec<(TokenCategory, TokenCount)>,
    pub calls: usize,
    /// Calls whose provider reported no usage.
    pub estimated_calls: usize,
}

/// Totals of `entries`.
#[must_use]
pub fn summarize<'a>(entries: impl IntoIterator<Item = &'a TokenEntry>) -> TokenSummary {
    let mut summary = TokenSummary::default();
    let mut milestones = BTreeMap::<Option<u16>, TokenCount>::new();
    let mut categories = BTreeMap::<TokenCategory, TokenCount>::new();
    for entry in entries {
        summary.total.add(entry.tokens);
        summary.calls += 1;
        summary.estimated_calls += usize::from(entry.estimated);
        milestones
            .entry(entry.milestone_order)
            .or_default()
            .add(entry.tokens);
        categories
            .entry(entry.category)
            .or_default()
            .add(entry.tokens);
    }
    summary.milestones = milestones.into_iter().collect();
    summary.categories = categories.into_iter().collect();
    summary
}

/// The ledger against the usage the providers reported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reconciliation {
    /// Ledger entries with reported usage.
    pub ledger: TokenCount,
    /// `Usage` events: what the providers reported.
    pub reported: TokenCount,
}

impl Reconciliation {
    /// The largest relative difference of input, cached input and output
    /// tokens, in percent of the reported count.
    #[must_use]
    pub fn difference_percent(&self) -> f64 {
        let gap = |ledger: u64, reported: u64| {
            if ledger == reported {
                0.0
            } else if reported == 0 {
                100.0
            } else {
                (ledger.abs_diff(reported) as f64) * 100.0 / reported as f64
            }
        };
        gap(self.ledger.input, self.reported.input)
            .max(gap(self.ledger.cached_input, self.reported.cached_input))
            .max(gap(self.ledger.output, self.reported.output))
    }
}

/// Input and output tokens spent on `task`.
pub(super) fn tokens_spent(events: &[CanonicalEvent], task: TaskId) -> u64 {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            CanonicalEventKind::TokensSpent(entry) if entry.item == task => {
                Some(entry.tokens.total())
            }
            _ => None,
        })
        .fold(0, u64::saturating_add)
}

/// The model call a ledger entry is made for.
pub(super) struct ModelCall<'a> {
    /// The task the call served: the item, or the reviewed task.
    pub item: &'a Task,
    pub role: &'a str,
    pub category: TokenCategory,
    pub model: &'a str,
    pub request_chars: usize,
    /// Where the provider's `Usage` events are recorded.
    pub usage_task: Option<TaskId>,
}

impl<R: Repository + 'static> Engine<R> {
    /// Input and output tokens one item may spend unless its own budget sets
    /// fewer (default 2,000,000).
    #[must_use]
    pub fn with_max_tokens(mut self, tokens: u64) -> Self {
        self.max_tokens = tokens;
        self
    }

    /// The session's ledger, in the order the calls were made.
    pub async fn token_ledger(&self) -> Result<Vec<TokenEntry>, EngineError> {
        Ok(self
            .session_log()
            .await?
            .iter()
            .filter_map(|event| match &event.kind {
                CanonicalEventKind::TokensSpent(entry) => Some(entry.clone()),
                _ => None,
            })
            .collect())
    }

    /// The ledger totals of one run.
    pub async fn token_summary(&self, run: TaskId) -> Result<TokenSummary, EngineError> {
        let ledger = self.token_ledger().await?;
        Ok(summarize(ledger.iter().filter(|entry| entry.run == run)))
    }

    /// The ledger against the providers' usage reports in this session.
    pub async fn token_reconciliation(&self) -> Result<Reconciliation, EngineError> {
        let mut reconciliation = Reconciliation::default();
        for event in self.session_log().await?.iter() {
            match &event.kind {
                CanonicalEventKind::TokensSpent(entry) if !entry.estimated => {
                    reconciliation.ledger.add(entry.tokens);
                }
                CanonicalEventKind::Usage {
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    ..
                } => reconciliation.reported.add(TokenCount {
                    input: *input_tokens,
                    cached_input: *cached_input_tokens,
                    output: *output_tokens,
                }),
                _ => {}
            }
        }
        Ok(reconciliation)
    }

    /// Record one completed provider call: the provider's own usage reports
    /// first, then the ledger entry. Called as soon as the response is
    /// complete, before anything in it is acted on, so no call goes
    /// unrecorded whatever its actions lead to.
    pub(super) async fn record_model_call(
        &self,
        call: ModelCall<'_>,
        response: &[ProviderEvent],
    ) -> Result<(), EngineError> {
        for event in response {
            if let ProviderEvent::Usage(usage) = event {
                Box::pin(self.record(
                    call.usage_task,
                    CanonicalEventKind::Usage {
                        input_tokens: usage.input_tokens,
                        cached_input_tokens: usage.cached_input_tokens,
                        output_tokens: usage.output_tokens,
                        model: usage.model.clone(),
                    },
                ))
                .await?;
            }
        }
        let (tokens, model, estimated) = match reported_usage(response) {
            Some((tokens, model)) => (tokens, model, false),
            None => (
                TokenCount {
                    input: estimated_tokens(call.request_chars),
                    cached_input: 0,
                    output: estimated_tokens(response_chars(response)),
                },
                None,
                true,
            ),
        };
        let (run, milestone) = Box::pin(self.ledger_place(call.item)).await?;
        let entry = TokenEntry {
            run,
            milestone: milestone.as_ref().map(|m| m.id),
            milestone_order: milestone.as_ref().map(|m| m.order),
            item: call.item.id,
            role: call.role.to_owned(),
            category: call.category,
            model: model.unwrap_or_else(|| call.model.to_owned()),
            tokens,
            estimated,
        };
        Box::pin(self.record(Some(call.item.id), CanonicalEventKind::TokensSpent(entry))).await
    }

    /// The run (root task) and milestone a call for `item` serves: the
    /// item's own milestone, or for a planner the first unfinished
    /// milestone of its own plan.
    async fn ledger_place(&self, item: &Task) -> Result<(TaskId, Option<Milestone>), EngineError> {
        let tasks = self.session_tasks().await?;
        let mut run = item.id;
        let mut parent = item.parent;
        for _ in 0..=tasks.len() {
            let Some(id) = parent else { break };
            run = id;
            parent = tasks
                .iter()
                .find(|task| task.id == id)
                .and_then(|t| t.parent);
        }
        let milestone = match (item.milestone, item.parent) {
            (Some(id), Some(planner)) => self
                .repo
                .milestones(planner)
                .await?
                .into_iter()
                .find(|milestone| milestone.id == id),
            _ => self.current_milestone(item.id).await?,
        };
        Ok((run, milestone))
    }

    /// Fail and escalate the task if it has spent its tokens; true if so.
    pub(super) async fn exhaust_spent_tokens(
        &self,
        task: &Task,
        events: &[CanonicalEvent],
    ) -> Result<bool, EngineError> {
        let limit = task
            .budget
            .max_tokens
            .map_or(self.max_tokens, |own| own.min(self.max_tokens));
        let spent = tokens_spent(events, task.id);
        if spent < limit {
            return Ok(false);
        }
        self.fail_and_escalate(
            task.id,
            format!(
                "{TOKEN_BUDGET_PREFIX}: {spent} of {limit} tokens spent; the task failed and is escalated to the reporting lead"
            ),
        )
        .await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, cached: u64, output: u64) -> ProviderEvent {
        ProviderEvent::Usage(voff_provider::Usage {
            input_tokens: input,
            cached_input_tokens: cached,
            output_tokens: output,
            model: Some("m".into()),
        })
    }

    fn tool(name: &str) -> ProviderEvent {
        ProviderEvent::ToolRequest(StructuredToolRequest {
            id: ToolCallId::new(),
            name: name.into(),
            arguments_json: "{}".into(),
        })
    }

    #[test]
    fn reported_usage_sums_every_report() {
        assert_eq!(reported_usage(&[tool("file.patch")]), None);
        let (count, model) = reported_usage(&[usage(10, 4, 2), usage(5, 0, 1)]).unwrap();
        assert_eq!(
            count,
            TokenCount {
                input: 15,
                cached_input: 4,
                output: 3
            }
        );
        assert_eq!(model.as_deref(), Some("m"));
    }

    #[test]
    fn a_turn_is_categorized_by_what_it_did() {
        let message = [tool(messages::MESSAGE_TOOL)];
        assert_eq!(
            work_category(&message, true, true),
            TokenCategory::Communication
        );
        let mixed = [tool(messages::MESSAGE_TOOL), tool("file.patch")];
        assert_eq!(
            work_category(&mixed, false, false),
            TokenCategory::Implementation
        );
        assert_eq!(work_category(&mixed, false, true), TokenCategory::Retry);
        assert_eq!(work_category(&mixed, true, false), TokenCategory::Planning);
        assert_eq!(
            work_category(&[], false, false),
            TokenCategory::Implementation
        );
    }

    #[test]
    fn reconciliation_reports_the_largest_relative_gap() {
        let same = TokenCount {
            input: 100,
            cached_input: 10,
            output: 50,
        };
        let exact = Reconciliation {
            ledger: same,
            reported: same,
        };
        assert!(exact.difference_percent().abs() < f64::EPSILON);
        let off = Reconciliation {
            ledger: TokenCount { output: 45, ..same },
            reported: same,
        };
        assert!((off.difference_percent() - 10.0).abs() < 1e-9);
    }
}
