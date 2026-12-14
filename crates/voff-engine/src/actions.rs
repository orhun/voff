//! Ordered handling of the tool calls in one work response.
//!
//! A worker may send several calls at once. They run in their order: reads
//! and searches run at once, and the first action that waits for a decision
//! holds the rest in a queue (`ActionsQueued`) that runs, without another
//! model call, once that decision is approved. Calls that break the work
//! protocol are not errors: they are left out and the worker gets one
//! `workflow_feedback` tool result saying why, while the valid calls still
//! run. Security checks (an unauthorized tool, a path outside the task's
//! ownership, a command that is not allowed) still reject the response.
use super::*;

/// Inspections one response may run.
pub(super) const MAX_INSPECTIONS: usize = 8;
/// Location of the feedback artifact for protocol notes.
pub(super) const PROTOCOL_FEEDBACK_LOCATION: &str = "protocol";

/// What to run now, what waits, and what the worker is told.
#[derive(Default)]
pub(super) struct ResponsePlan {
    pub(super) now: Vec<ProviderEvent>,
    pub(super) queued: Vec<QueuedAction>,
    pub(super) notes: Vec<String>,
}

fn is_inspection(name: &str) -> bool {
    matches!(name, "file.read" | "search.text")
}

/// Actions that end the turn on their own: nothing is queued behind them.
fn stands_alone(name: &str) -> bool {
    matches!(
        name,
        "task.delegate" | "plan.amend" | "task.answer" | "task.blocked"
    )
}

fn queued(call: &StructuredToolRequest) -> QueuedAction {
    QueuedAction {
        id: call.id,
        name: call.name.clone(),
        arguments_json: call.arguments_json.clone(),
    }
}

/// Why a call is not well formed, if it is not. These are protocol
/// mistakes the worker can correct; security checks happen later.
fn protocol_problem(call: &StructuredToolRequest) -> Option<String> {
    let name = call.name.as_str();
    let problem = match name {
        "file.read" => serde_json::from_str::<ReadArguments>(&call.arguments_json)
            .err()
            .map(|error| format!("invalid arguments ({error})")),
        "search.text" => match serde_json::from_str::<SearchArguments>(&call.arguments_json) {
            Err(error) => Some(format!("invalid arguments ({error})")),
            Ok(args)
                if args.query.trim().is_empty()
                    || args.query.len() > 256
                    || !(1..=100).contains(&args.limit) =>
            {
                Some("needs a query up to 256 bytes and a result limit from 1 to 100".into())
            }
            Ok(_) => None,
        },
        "file.patch" => match serde_json::from_str::<PatchArguments>(&call.arguments_json) {
            Err(error) => Some(format!("invalid arguments ({error})")),
            Ok(patches) => validate_patch_batch(&patches)
                .err()
                .map(|error| error.to_string()),
        },
        "process.test" => serde_json::from_str::<TestArguments>(&call.arguments_json)
            .err()
            .map(|error| format!("invalid arguments ({error})")),
        "task.blocked" => match serde_json::from_str::<BlockedReport>(&call.arguments_json) {
            Err(error) => Some(format!("invalid arguments ({error})")),
            Ok(report) if report.reason.trim().is_empty() => Some("needs a concrete reason".into()),
            Ok(_) => None,
        },
        "task.answer" => match serde_json::from_str::<AnswerArguments>(&call.arguments_json) {
            Err(error) => Some(format!("invalid arguments ({error})")),
            Ok(answer) if answer.summary.trim().is_empty() => {
                Some("needs a useful response".into())
            }
            Ok(_) => None,
        },
        "plan.amend" => serde_json::from_str::<amend::AmendArguments>(&call.arguments_json)
            .err()
            .map(|error| format!("invalid arguments ({error})")),
        "review.request" => Some(
            "is not part of work; put the whole plan, integration included, in one task.delegate"
                .into(),
        ),
        messages::MESSAGE_TOOL => messages::argument_problem(&call.arguments_json),
        _ => None,
    };
    problem.map(|problem| format!("{name} was not run: {problem}."))
}

fn inspection_key(call: &StructuredToolRequest) -> String {
    match call.name.as_str() {
        "file.read" => serde_json::from_str::<ReadArguments>(&call.arguments_json).map_or_else(
            |_| call.arguments_json.clone(),
            |args| format!("file.read:{}:{}", args.path.display(), args.offset),
        ),
        _ => serde_json::from_str::<SearchArguments>(&call.arguments_json).map_or_else(
            |_| call.arguments_json.clone(),
            |args| format!("search.text:{}", args.query),
        ),
    }
}

/// Split one work response into the calls to run now, the calls to queue
/// and notes for the worker. Every other event stays in `now`.
pub(super) fn plan_work_response(response: Vec<ProviderEvent>) -> ResponsePlan {
    let mut plan = ResponsePlan::default();
    let mut calls = Vec::new();
    for event in response {
        match event {
            ProviderEvent::ToolRequest(call) => calls.push(call),
            other => plan.now.push(other),
        }
    }
    let mut valid = Vec::new();
    for call in calls {
        match protocol_problem(&call) {
            Some(note) => plan.notes.push(note),
            None => valid.push(call),
        }
    }
    // Messages go out first, whatever else the response holds. A blocking
    // question holds everything else until it is answered.
    let (sends, mut valid): (Vec<_>, Vec<_>) = valid
        .into_iter()
        .partition(|call| call.name == messages::MESSAGE_TOOL);
    if sends
        .iter()
        .any(|call| messages::is_blocking_question(&call.arguments_json))
        && !valid.is_empty()
    {
        plan.notes.push(format!(
            "{} not run: you asked a blocking question. Send them again once it is answered.",
            valid
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        valid.clear();
    }
    plan.now
        .extend(sends.into_iter().map(ProviderEvent::ToolRequest));
    let has_inspections = valid.iter().any(|call| is_inspection(&call.name));
    let mut seen = HashSet::new();
    let mut inspections = 0;
    let mut deferred = Vec::new();
    let mut actions = Vec::new();
    for call in valid {
        if is_inspection(&call.name) {
            let key = inspection_key(&call);
            if !seen.insert(key.clone()) {
                plan.notes.push(format!(
                    "{key} appears more than once in this response; it ran once."
                ));
            } else if inspections == MAX_INSPECTIONS {
                plan.notes.push(format!(
                    "{key} was not run: one response runs at most {MAX_INSPECTIONS} reads and searches. Ask for it again if you still need it."
                ));
            } else {
                inspections += 1;
                plan.now.push(ProviderEvent::ToolRequest(call));
            }
        } else if has_inspections {
            deferred.push(call.name);
        } else {
            actions.push(call);
        }
    }
    if !deferred.is_empty() {
        plan.notes.push(format!(
            "{} not run: this response also reads or searches, and those results are shown first. Send the change again based on them.",
            deferred.join(", ")
        ));
    }
    let mut actions = actions.into_iter();
    if let Some(first) = actions.next() {
        let mut rest = actions.collect::<Vec<_>>();
        // Plans right after a plan are the next milestones: each is
        // reviewed on its own, in order.
        let mut more_plans = Vec::new();
        if first.name == "task.delegate" {
            let count = rest
                .iter()
                .take_while(|call| call.name == "task.delegate")
                .count();
            more_plans = rest.drain(..count).collect();
        }
        if stands_alone(&first.name) && !rest.is_empty() {
            plan.notes.push(format!(
                "{} not run: {} is handled on its own.",
                rest.iter()
                    .map(|call| call.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                first.name
            ));
        } else {
            plan.queued = rest.iter().map(queued).collect();
        }
        plan.now.push(ProviderEvent::ToolRequest(first));
        plan.now
            .extend(more_plans.into_iter().map(ProviderEvent::ToolRequest));
    }
    plan
}

impl<R: Repository + 'static> Engine<R> {
    /// The queued actions of a task, if any wait, and whether a decision
    /// denied since they were queued.
    pub(super) async fn pending_queue(
        &self,
        task_id: TaskId,
    ) -> Result<Option<(Vec<QueuedAction>, bool)>, EngineError> {
        let events = self.task_events(task_id).await?;
        let Some(position) = events
            .iter()
            .rposition(|event| matches!(event.kind, CanonicalEventKind::ActionsQueued { .. }))
        else {
            return Ok(None);
        };
        let CanonicalEventKind::ActionsQueued { actions } = &events[position].kind else {
            unreachable!("matched above");
        };
        if actions.is_empty() {
            return Ok(None);
        }
        let denied = events[position + 1..].iter().any(|event| {
            matches!(
                event.kind,
                CanonicalEventKind::ApprovalDecided {
                    decision: ApprovalDecision::Denied,
                    ..
                }
            )
        });
        Ok(Some((actions.clone(), denied)))
    }

    /// Clear a task's queue; with a reason, tell the worker what was dropped.
    pub(super) async fn clear_queue(
        &self,
        task_id: TaskId,
        dropped: &[QueuedAction],
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        self.record(
            Some(task_id),
            CanonicalEventKind::ActionsQueued { actions: vec![] },
        )
        .await?;
        if let Some(reason) = reason {
            let names = dropped
                .iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            self.protocol_feedback(task_id, &[format!("{names} not run: {reason}.")])
                .await?;
        }
        Ok(())
    }

    /// Publish protocol notes as one feedback tool result.
    pub(super) async fn protocol_feedback(
        &self,
        task_id: TaskId,
        notes: &[String],
    ) -> Result<(), EngineError> {
        if notes.is_empty() {
            return Ok(());
        }
        self.publish_artifact(Artifact {
            id: ArtifactId::new(),
            producer: task_id,
            kind: "workflow_feedback".into(),
            location: PROTOCOL_FEEDBACK_LOCATION.into(),
            digest: String::new(),
            preview: notes.join("\n"),
        })
        .await
    }

    /// Run a task's queued actions without a model call. Returns false when
    /// nothing was queued, or when the queue was dropped because a decision
    /// before it was denied; the caller then takes a normal model turn.
    pub(super) async fn run_queued_actions(&self, id: TaskId) -> Result<bool, EngineError> {
        let Some((actions, denied)) = self.pending_queue(id).await? else {
            return Ok(false);
        };
        if denied {
            self.clear_queue(
                id,
                &actions,
                Some("the action before them was denied, so they no longer apply"),
            )
            .await?;
            return Ok(false);
        }
        self.clear_queue(id, &actions, None).await?;
        let task = self.transition(id, TaskStatus::Running).await?;
        let agent = self.agent_or_default(task.owner).await?;
        let mut response = actions
            .into_iter()
            .map(|action| {
                ProviderEvent::ToolRequest(StructuredToolRequest {
                    id: action.id,
                    name: action.name,
                    arguments_json: action.arguments_json,
                })
            })
            .collect::<Vec<_>>();
        response.push(ProviderEvent::Completed);
        // Queued calls were checked against the tools of the turn that
        // made them.
        Box::pin(self.process_response(id, &task, &agent, RunMode::Work, response, None))
            .await
            .map(|()| true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, arguments: serde_json::Value) -> ProviderEvent {
        ProviderEvent::ToolRequest(StructuredToolRequest {
            id: ToolCallId::new(),
            name: name.into(),
            arguments_json: arguments.to_string(),
        })
    }

    fn names(events: &[ProviderEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ToolRequest(call) => Some(call.name.clone()),
                _ => None,
            })
            .collect()
    }

    fn patch() -> ProviderEvent {
        call(
            "file.patch",
            serde_json::json!({"path": "a.js", "replacement": "x"}),
        )
    }

    fn test() -> ProviderEvent {
        call(
            "process.test",
            serde_json::json!({"program": "node", "args": ["a.js"]}),
        )
    }

    fn complete() -> ProviderEvent {
        call("task.complete", serde_json::json!({"summary": "done"}))
    }

    #[test]
    fn sequential_actions_run_the_first_and_queue_the_rest_in_order() {
        let plan = plan_work_response(vec![patch(), test(), complete()]);
        assert_eq!(names(&plan.now), ["file.patch"]);
        let queued = plan
            .queued
            .iter()
            .map(|action| action.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(queued, ["process.test", "task.complete"]);
        assert!(plan.notes.is_empty());
    }

    #[test]
    fn a_read_with_a_patch_runs_the_read_and_explains_the_patch() {
        let plan = plan_work_response(vec![
            call("file.read", serde_json::json!({"path": "a.js"})),
            patch(),
        ]);
        assert_eq!(names(&plan.now), ["file.read"]);
        assert!(plan.queued.is_empty());
        assert_eq!(plan.notes.len(), 1);
        assert!(
            plan.notes[0].contains("file.patch not run"),
            "{:?}",
            plan.notes
        );
    }

    #[test]
    fn a_repeated_read_runs_once_with_a_note() {
        let read = || call("file.read", serde_json::json!({"path": "a.js"}));
        let plan = plan_work_response(vec![read(), read()]);
        assert_eq!(names(&plan.now), ["file.read"]);
        assert!(plan.notes[0].contains("more than once"), "{:?}", plan.notes);
    }

    #[test]
    fn more_than_eight_inspections_run_eight_with_a_note_for_each_extra() {
        let plan = plan_work_response(
            (0..10)
                .map(|index| {
                    call(
                        "file.read",
                        serde_json::json!({"path": format!("{index}.js")}),
                    )
                })
                .collect(),
        );
        assert_eq!(names(&plan.now).len(), MAX_INSPECTIONS);
        assert_eq!(plan.notes.len(), 2);
        assert!(plan.notes.iter().all(|note| note.contains("at most 8")));
    }

    #[test]
    fn malformed_calls_become_notes_while_valid_calls_run() {
        let plan = plan_work_response(vec![
            call("search.text", serde_json::json!({"query": ""})),
            call("task.blocked", serde_json::json!({"reason": " "})),
            call("review.request", serde_json::json!({})),
            call("file.read", serde_json::json!({"path": "a.js"})),
        ]);
        assert_eq!(names(&plan.now), ["file.read"]);
        assert_eq!(plan.notes.len(), 3, "{:?}", plan.notes);
    }

    #[test]
    fn nothing_is_queued_behind_an_action_that_stands_alone() {
        let plan = plan_work_response(vec![
            call("task.blocked", serde_json::json!({"reason": "no access"})),
            patch(),
        ]);
        assert_eq!(names(&plan.now), ["task.blocked"]);
        assert!(plan.queued.is_empty());
        assert!(
            plan.notes[0].contains("handled on its own"),
            "{:?}",
            plan.notes
        );
    }
}
