//! The project's own policy, read from `.voff/policy.json` in the workspace.
//!
//! The file is written by the user. `.voff` is a sensitive path, so the
//! model can neither read nor change it: nothing in it comes from a model.
//! It names the deterministic checks every patch passes before any review,
//! and the size limit of one patch set.
use super::*;

/// Where the project policy lives, relative to the workspace root.
pub const PROJECT_POLICY_PATH: &str = ".voff/policy.json";
/// Placeholder in a check's arguments for the checked file.
pub const CHECKED_FILE: &str = "{file}";
const DEFAULT_MAX_PATCH_LINES: usize = 400;
const CHECK_TIMEOUT_SECONDS: u64 = 60;
const CHECK_OUTPUT_CHARS: usize = 4_000;

fn default_max_patch_lines() -> usize {
    DEFAULT_MAX_PATCH_LINES
}

/// A parse or lint command run on every patched file with one of its
/// extensions, before any review.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchCheck {
    /// File extensions without the dot, e.g. `["js", "mjs"]`.
    pub extensions: Vec<String>,
    pub program: String,
    /// Arguments; `{file}` is replaced by the path of the proposed content.
    pub args: Vec<String>,
}

/// The project's policy file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPolicy {
    /// Most changed lines (removed plus added) in one patch set.
    #[serde(default = "default_max_patch_lines")]
    pub max_patch_lines: usize,
    #[serde(default)]
    pub checks: Vec<PatchCheck>,
}

impl Default for ProjectPolicy {
    fn default() -> Self {
        Self {
            max_patch_lines: DEFAULT_MAX_PATCH_LINES,
            checks: Vec::new(),
        }
    }
}

impl ProjectPolicy {
    /// Read the policy of the workspace at `root`; a missing file is the
    /// default policy, a malformed one is an error.
    pub fn load(root: &Path) -> Result<Self, EngineError> {
        let path = root.join(PROJECT_POLICY_PATH);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(ToolError::Io(error).into()),
        };
        let policy: Self = serde_json::from_str(&text).map_err(|error| {
            EngineError::InvalidProjectPolicy(format!("{PROJECT_POLICY_PATH}: {error}"))
        })?;
        for check in &policy.checks {
            validate_process_argv(&check.program, &check.args).map_err(|error| {
                EngineError::InvalidProjectPolicy(format!(
                    "{PROJECT_POLICY_PATH}: check {}: {error}",
                    check.program
                ))
            })?;
            if check.extensions.is_empty() {
                return Err(EngineError::InvalidProjectPolicy(format!(
                    "{PROJECT_POLICY_PATH}: check {} names no extensions",
                    check.program
                )));
            }
        }
        Ok(policy)
    }
}

/// Lines a replacement changes: everything between the common first and
/// last lines, counted on both sides.
pub(super) fn changed_lines(before: &str, after: &str) -> usize {
    let old = before.lines().collect::<Vec<_>>();
    let new = after.lines().collect::<Vec<_>>();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (old.len() - prefix - suffix) + (new.len() - prefix - suffix)
}

fn bounded(text: &str) -> String {
    let mut kept = text.chars().take(CHECK_OUTPUT_CHARS).collect::<String>();
    if kept.len() < text.len() {
        kept.push_str("\n[output truncated]");
    }
    kept
}

impl<R: Repository + 'static> Engine<R> {
    /// Run the deterministic checks on a proposed patch set. Returns why it
    /// fails, if it does; a failing patch never reaches a reviewer.
    pub(super) async fn precheck_patch(
        &self,
        proposals: &[PatchProposal],
    ) -> Result<Option<String>, EngineError> {
        let workspace = self
            .workspace
            .as_ref()
            .ok_or(EngineError::WorkflowNotConfigured)?;
        let mut lines = 0;
        for proposal in proposals {
            let current = if workspace.existing_len(&proposal.path)?.is_some() {
                std::fs::read_to_string(workspace.root().join(&proposal.path))
                    .map_err(ToolError::Io)?
            } else {
                String::new()
            };
            lines += changed_lines(&current, &proposal.replacement);
        }
        let limit = self.project_policy.max_patch_lines;
        if lines > limit {
            return Ok(Some(format!(
                "the patch set changes {lines} lines, more than the project's limit of {limit}; split the change into smaller patches"
            )));
        }
        let executor = self
            .executor
            .as_ref()
            .ok_or(EngineError::WorkflowNotConfigured)?;
        for proposal in proposals {
            let extension = proposal
                .path
                .extension()
                .map(|extension| extension.to_string_lossy().into_owned())
                .unwrap_or_default();
            for check in self
                .project_policy
                .checks
                .iter()
                .filter(|check| check.extensions.contains(&extension))
            {
                // The proposed content is checked in a private copy; the
                // workspace is not touched before an approval.
                let scratch = tempfile::tempdir().map_err(ToolError::Io)?;
                let file_name = proposal
                    .path
                    .file_name()
                    .map_or_else(|| "checked".into(), |name| name.to_os_string());
                let copy = scratch.path().join(file_name);
                std::fs::write(&copy, &proposal.replacement).map_err(ToolError::Io)?;
                let args = check
                    .args
                    .iter()
                    .map(|arg| arg.replace(CHECKED_FILE, &copy.to_string_lossy()))
                    .collect::<Vec<_>>();
                let spec = CommandSpec {
                    program: check.program.clone(),
                    args,
                    cwd: workspace.root().to_path_buf(),
                    timeout_seconds: CHECK_TIMEOUT_SECONDS,
                    output_limit: 64 * 1024,
                };
                let result = executor
                    .execute(&spec, ExecutionGrant::project_check())
                    .await;
                let failure = match result {
                    Ok(result) if result.exit_code == Some(0) => None,
                    Ok(result) => Some(format!(
                        "exited with {:?}:\n{}",
                        result.exit_code,
                        bounded(&result.output.replace(
                            &*copy.to_string_lossy(),
                            &proposal.path.display().to_string()
                        ))
                    )),
                    Err(error) => Some(format!("could not run: {error}")),
                };
                if let Some(failure) = failure {
                    return Ok(Some(format!(
                        "the project check `{} {}` on {} {failure}",
                        check.program,
                        check.args.join(" "),
                        proposal.path.display()
                    )));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_lines_counts_both_sides_of_the_changed_middle() {
        assert_eq!(changed_lines("a\nb\nc\n", "a\nb\nc\n"), 0);
        assert_eq!(changed_lines("a\nb\nc\n", "a\nx\nc\n"), 2);
        assert_eq!(changed_lines("", "a\nb\n"), 2);
        assert_eq!(changed_lines("a\nb\n", "a\nb\nc\nd\n"), 2);
    }

    #[test]
    fn a_missing_policy_is_the_default_and_a_malformed_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            ProjectPolicy::load(dir.path()).unwrap(),
            ProjectPolicy::default()
        );
        std::fs::create_dir_all(dir.path().join(".voff")).unwrap();
        std::fs::write(dir.path().join(PROJECT_POLICY_PATH), "{\"unknown\": 1}").unwrap();
        assert!(matches!(
            ProjectPolicy::load(dir.path()),
            Err(EngineError::InvalidProjectPolicy(_))
        ));
        std::fs::write(
            dir.path().join(PROJECT_POLICY_PATH),
            r#"{"checks":[{"extensions":["js"],"program":"sh","args":["-c","true"]}]}"#,
        )
        .unwrap();
        assert!(
            matches!(ProjectPolicy::load(dir.path()), Err(EngineError::InvalidProjectPolicy(message)) if message.contains("sh")),
            "a shell is never a project check"
        );
    }
}
