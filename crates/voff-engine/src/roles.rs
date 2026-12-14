//! Role tool sets (Phase 4). A request offers only the tools its role and
//! item can use this turn. Agents get only the tools in their profile, a
//! worker never gets the planning tools, plan.amend goes only to a Planner
//! whose plan has an unfinished milestone, a Planner whose work is
//! delegated does not patch or answer directly itself (it may still run a
//! check to verify the delegated work), and a root without a plan, which
//! has no one to write to, is not offered message.send. A call
//! to a tool the turn did not offer is refused, whatever tools the agent
//! has.
use super::*;

/// Why a Planner with a plan is not offered workspace tools.
const PLANNER_WITH_PLAN: &str = "your work is delegated, so you do not patch the workspace or answer directly yourself; amend the plan, plan the next milestone, or complete from the delegated results";

/// Why a root without a plan is not offered message.send.
const ROOT_WITHOUT_PLAN: &str =
    "you have no plan yet, so no task can receive a message: delegate first, or decide it yourself";

impl<R: Repository + 'static> Engine<R> {
    /// Tools the agent has that this turn does not offer, with the reason
    /// given if one is called anyway.
    pub(super) async fn withheld_tools(
        &self,
        task: &Task,
        agent: &AgentProfile,
        mode: RunMode,
    ) -> Result<HashMap<&'static str, &'static str>, EngineError> {
        let mut withheld = HashMap::new();
        if mode != RunMode::Work || task.work.is_none() {
            return Ok(withheld);
        }
        let planner = agent.tools.iter().any(|tool| tool == "task.delegate");
        let has_plan = self
            .session_tasks()
            .await?
            .iter()
            .any(|child| child.parent == Some(task.id));
        if planner && has_plan {
            for tool in ["file.patch", "task.answer"] {
                withheld.insert(tool, PLANNER_WITH_PLAN);
            }
        }
        // A root without a plan has no Planner and no task to write to:
        // every message it sent would be refused.
        if task.parent.is_none() && !has_plan {
            withheld.insert(messages::MESSAGE_TOOL, ROOT_WITHOUT_PLAN);
        }
        Ok(withheld)
    }

    /// Drop the calls of `response` to tools the turn did not offer, with
    /// a note for each. Tools the agent does not have at all are left for
    /// the authorization check, which rejects them.
    pub(super) fn refuse_unoffered(
        offered: &HashSet<String>,
        withheld: &HashMap<&'static str, &'static str>,
        agent: &AgentProfile,
        response: Vec<ProviderEvent>,
    ) -> (Vec<ProviderEvent>, Vec<String>) {
        let engine_tools = [
            "task.complete",
            "task.blocked",
            "task.answer",
            "plan.amend",
            messages::MESSAGE_TOOL,
        ];
        let mut notes = Vec::new();
        let kept = response
            .into_iter()
            .filter(|event| {
                let ProviderEvent::ToolRequest(call) = event else {
                    return true;
                };
                let known =
                    agent.tools.contains(&call.name) || engine_tools.contains(&call.name.as_str());
                if offered.contains(&call.name) || !known {
                    return true;
                }
                let reason = withheld
                    .get(call.name.as_str())
                    .copied()
                    .unwrap_or("it is not one of the tools offered to you in this turn");
                notes.push(format!(
                    "Voff did not run {}: {reason}. Use only the tools offered in this turn.",
                    call.name
                ));
                false
            })
            .collect();
        (kept, notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str) -> ProviderEvent {
        ProviderEvent::ToolRequest(StructuredToolRequest {
            id: ToolCallId::new(),
            name: name.into(),
            arguments_json: "{}".into(),
        })
    }

    #[test]
    fn calls_to_tools_the_turn_did_not_offer_are_refused() {
        let mut agent = AgentProfile {
            id: AgentId::new(),
            name: "Lead".into(),
            role: "Lead".into(),
            provider: String::new(),
            model: String::new(),
            system_prompt: String::new(),
            tools: vec!["task.delegate".into(), "file.patch".into()],
            max_output_tokens: 1024,
            enabled: true,
            allowed_targets: vec![],
            delegation_limits: None,
        };
        let offered = ["task.delegate", "task.complete"]
            .map(String::from)
            .into_iter()
            .collect::<HashSet<_>>();
        let withheld = HashMap::from([("file.patch", PLANNER_WITH_PLAN)]);
        let (kept, notes) = Engine::<voff_storage::InMemoryRepository>::refuse_unoffered(
            &offered,
            &withheld,
            &agent,
            vec![
                call("file.patch"),
                call("task.complete"),
                call("plan.amend"),
                call("shell.run"),
                ProviderEvent::Completed,
            ],
        );
        let names = kept
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ToolRequest(call) => Some(call.name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        // The unknown tool stays for the authorization check to reject.
        assert_eq!(names, ["task.complete", "shell.run"]);
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("your work is delegated"), "{notes:?}");
        assert!(
            notes[1].contains("not one of the tools offered"),
            "{notes:?}"
        );
        agent.tools.clear();
        let (kept, notes) = Engine::<voff_storage::InMemoryRepository>::refuse_unoffered(
            &offered,
            &withheld,
            &agent,
            vec![call("file.patch")],
        );
        assert_eq!(kept.len(), 1);
        assert!(notes.is_empty());
    }
}
