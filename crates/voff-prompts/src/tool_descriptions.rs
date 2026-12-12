//! Built-in descriptions supplied to model tool calls.

pub const FILE_READ: &str = "Inspect a bounded page of a workspace text file before editing. offset is a character offset (start at 0); each page has at most 6000 characters. First use the supplied workspace snapshot and recorded file_read artifacts, including inherited artifacts from the reporting task. Batch the relevant independent reads in the first inspection response; for a new example, read its index, one representative neighboring example, and the target widget API, then implement. Do not inspect several alternatives or request one file per provider turn unless a concrete missing fact blocks the change. Do not reread an unchanged path and offset when its complete artifact is in context. If the artifact is missing a required range or is only a partial page and file.patch needs a full-file replacement, read the next missing page at its character offset; do not repeat an already available page. A changed file invalidates its cached read automatically. If a file is missing, create it with an approved file.patch instead of rereading it. Reads are workspace-scoped and do not require approval; sensitive paths are denied. Results are persisted as file_read artifacts.";
pub const SEARCH_TEXT: &str = "Search workspace text for an exact string (query up to 256 bytes). Use this only for a specific unknown symbol or phrase; for project discovery, use the supplied file inventory and read likely entry points instead of trying generic or alternate search terms. Limit results to 100 lines. Search is workspace-scoped, bounded, read-only and does not require approval; sensitive paths and files over 256 KiB are excluded. Results are persisted as search_result artifacts and should be reused until a workspace edit makes them stale.";
pub const FILE_PATCH: &str = "Propose one coherent patch set: one file with path, or patches with 2–12 distinct files. Change an existing file with edits: blocks of old_text (quoted exactly from the file, with enough lines to match once) and new_text. Use replacement (the whole new content) only for new files or small files. Each file is checked against its current base, and one approval reviews the exact set.";
pub const PROCESS_TEST: &str = "Propose one bounded, task-scoped process using its exact executable and argv array. State its purpose and whether it verifies acceptance. The Team Lead/root reviews the first invocation. Within this task, an identical previously approved verification command (same executable, argv, and working directory) reuses that approval; a stale result still requires rerunning the command after a later patch. Runs directly without a shell, from the workspace root, with a 5-minute timeout and capped output. Ordinary project build, check, and test commands may fetch the project's declared dependencies from configured registries and run configured build scripts; these routine effects do not make the command disallowed. Run task-owned test scripts directly; never pass source code through inline execution flags such as node -e or python -c. Do not pass secrets or request unrelated network access, tool installation, dependency additions/upgrades, publication, deployment, destructive, or unrelated actions.";
pub const DELEGATE: &str = "Delegate when useful to an enabled direct report. Keep small, tightly coupled deliverables under one implementation owner unless splitting gives a clear parallel benefit. For multiple coordinated implementations, define the shared interface, disjoint workspace-relative owned_paths with one writer per path, and integration work that checks the combined result. Every acceptance criterion must map to an owner's capabilities and owned paths. If acceptance requires behavioral tests and no suitable harness exists, include a small test file in an implementation or verifier owner's paths and give that owner process.test; do not assign required test creation to a docs-only owner. A single bounded task may be assigned directly. Never invent capabilities.";
pub const COMPLETE: &str = "Request completion with one evidence entry for every acceptance criterion, citing persisted artifact IDs. For an implementation task with a separate integration verifier, use evidence from the owned patch and inspection work; the integration task runs combined verification after implementation tasks complete. Otherwise run the required verification after your latest patch. If direct delegated tasks remain unfinished, either continue/recover them or explicitly list every blocked/failed direct child task ID in superseded_children when your completed work satisfies the parent goal without them. Voff will cancel that obsolete child and its inactive descendants after the Team Lead approves completion; active descendants cannot be superseded. If Voff returns workflow feedback, continue working and resubmit only after addressing it. A patch alone cannot complete work when verification belongs to this task.";
pub const BLOCKED: &str = "Report a concrete blocker only when no permitted path can meet the required work or verification within the current scope. If one approach fails or is denied, continue with another safe, in-scope Voff action when possible. This does not complete the task or widen permissions.";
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
