//! Built-in descriptions supplied to model tool calls.

pub const FILE_READ: &str = "Read one page (up to 6000 characters from a character offset) of a workspace text file. No approval is needed; results are file_read artifacts. A missing file reads as absent: create it with file.patch.";
pub const SEARCH_TEXT: &str = "Search workspace text for an exact string (up to 256 bytes, at most 100 result lines). Use it only for a specific unknown symbol or phrase. No approval is needed; results are search_result artifacts.";
pub const FILE_PATCH: &str = "Propose one coherent patch set: one file with path, or patches with 2–12 distinct files. Change an existing file with edits: blocks of old_text (quoted exactly from the file, with enough lines to match once) and new_text. Use replacement (the whole new content) only for new files or small files. Each file is checked against its current base, and one approval reviews the exact set.";
pub const PROCESS_TEST: &str = "Run one command, given as an exact executable and argv array, from the workspace root without a shell (5-minute timeout, capped output). State its purpose and whether it verifies acceptance. Run test scripts directly; never pass code through flags such as node -e or python -c. Commands that install or change dependencies, use the network, delete files or touch secrets wait for a person.";
pub const DELEGATE: &str = "Delegate to enabled direct reports. Keep small, tightly coupled work under one owner. For several workstreams, give each disjoint workspace-relative owned_paths and add integration work that checks the combined result. Map every acceptance criterion to an owner with the needed tools and paths.";
pub const AMEND: &str = "Change the current milestone of your plan: add an item, split a waiting item into several, cancel a waiting item, make an item wait for another, or set the milestone's gate checks. Items that can run at the same time need disjoint owned_paths. Checks must be on the project's allow-list; removing or changing a gate check of a started milestone needs a person. Use task.delegate to plan the next milestone.";
pub const COMPLETE: &str = "Request completion with exactly one evidence entry per acceptance criterion, citing recorded artifact IDs of this task, its retries or its supplied context. Run the required verification after your latest patch unless a separate integration task owns it. To finish without unfinished direct children, list each blocked or failed one in superseded_children.";
pub const BLOCKED: &str = "Report a concrete blocker when no permitted path within your scope can meet the requirement. It does not complete the task or widen permissions.";
pub const REVIEW: &str = "Request review by delegating a bounded evidence review task.";
pub const WORKFLOW_DECIDE: &str = "Return a review verdict; no side effects are performed by this tool. During a blocked-task recovery review, approve=true authorizes the safe recovery plan to continue the original task; approve=false means no safe permitted route remains. If changing owner, set reassign_to to an exact listed recovery owner ID; encode scope corrections in workspace-relative owned_paths. A valid listed reassign_to authorizes the recovery even if approve was mistakenly returned false. Preserve the user's acceptance criteria.";
pub const JSON_TOOL_ARGUMENTS: &str = "Tool arguments encoded as one JSON object string";

pub const DELEGATION_PLAN_TEMPLATE: &str = "Propose the complete bounded child-task plan in one call. Put one independently approvable workstream in each proposals item and assign it to the best-qualified enabled target. Independent items can run concurrently. Map every acceptance criterion to an owner with the required tools and owned paths. If requested behavioral verification needs a test file and no harness exists, include its path in the implementation or verifier owner's owned_paths before dispatch. Prefer one implementation owner for small, tightly coupled work. Exact target_agent values: {targets}.";
pub const DELEGATION_TEMPLATE: &str =
    "{description} Use an exact target_agent value from: {targets}.";

fn interpolate(template: &str, values: &[(&str, &str)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut remaining = template;
    while let Some((index, key, value)) = values
        .iter()
        .filter_map(|(key, value)| remaining.find(key).map(|index| (index, *key, *value)))
        .min_by_key(|(index, _, _)| *index)
    {
        output.push_str(&remaining[..index]);
        output.push_str(value);
        remaining = &remaining[index + key.len()..];
    }
    output.push_str(remaining);
    output
}

pub fn delegation_plan(targets: &str) -> String {
    interpolate(DELEGATION_PLAN_TEMPLATE, &[("{targets}", targets)])
}

pub fn delegation(description: &str, targets: &str) -> String {
    interpolate(
        DELEGATION_TEMPLATE,
        &[("{description}", description), ("{targets}", targets)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_tool_descriptions_preserve_template_markers() {
        assert!(delegation("Review {targets}", "Backend").contains("Review {targets}"));
        assert!(delegation_plan("{targets}").ends_with("Exact target_agent values: {targets}."));
    }
}
