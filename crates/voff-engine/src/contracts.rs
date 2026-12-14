//! Versioned contracts: interface files under `contracts/`.
//!
//! A contract is a file of the workspace (`contracts/<name>`) of one kind:
//! openapi, sql, rust-trait, ts-types or prose. Each version is an event
//! (`ContractVersioned`) carrying its content and digest, recorded by the
//! Planner that owns it. Known kinds are parse-checked before a version is
//! published. Contract files belong to the Planner: a worker's patch to
//! one is refused, and the worker is told to send an interface change
//! proposal instead.
use super::*;
use sha2::{Digest, Sha256};

/// What a worker is told when it tries to patch a contract file.
pub(super) const CONTRACT_PATCH_REFUSED: &str = "contracts/ files belong to the Planner and are never patched directly. To change a contract, send message.send kind interface_change_proposal with contract (its name) and content (the whole new file)";

/// One contract as its latest version left it.
#[derive(Clone, Debug)]
pub(super) struct Contract {
    pub(super) kind: ContractKind,
    pub(super) version: u32,
    pub(super) digest: String,
    /// The Planner task that published the latest version.
    pub(super) owner: TaskId,
}

/// A contract given in a plan.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ContractSpec {
    pub(super) name: String,
    pub(super) kind: ContractKind,
    pub(super) content: String,
}

/// Whether `path` (workspace-relative) is a contract file.
pub(super) fn is_contract_path(path: &Path) -> bool {
    path.components()
        .find(|component| !matches!(component, std::path::Component::CurDir))
        == Some(std::path::Component::Normal(std::ffi::OsStr::new(
            CONTRACTS_DIR,
        )))
}

/// The workspace path of contract `name`.
pub(super) fn contract_path(name: &str) -> PathBuf {
    Path::new(CONTRACTS_DIR).join(name)
}

/// SHA-256 of a contract's content, hex.
pub(super) fn digest(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

/// Why `name` cannot name a contract, if it cannot: it must be a safe,
/// relative path inside `contracts/`, without the directory itself.
pub(super) fn name_problem(name: &str) -> Option<String> {
    let path = Path::new(name);
    let safe = !name.trim().is_empty()
        && name.len() <= 128
        && name == name.trim()
        && path.components().all(|component| {
            matches!(component, std::path::Component::Normal(part)
                if !part.to_string_lossy().starts_with('.'))
        });
    (!safe).then(|| {
        format!(
            "contract name {name:?} must be a relative file name under contracts/, such as api.yaml"
        )
    })
}

/// Why `content` is not a well-formed contract of `kind`, if it is not.
pub(super) fn parse_problem(kind: ContractKind, content: &str) -> Option<String> {
    if content.trim().is_empty() {
        return Some("a contract cannot be empty".into());
    }
    if content.len() > MAX_CONTRACT_BYTES {
        return Some(format!("a contract is at most {MAX_CONTRACT_BYTES} bytes"));
    }
    let problem = match kind {
        ContractKind::Openapi => openapi_problem(content),
        ContractKind::Sql => sql_problem(content),
        ContractKind::RustTrait => rust_trait_problem(content),
        ContractKind::TsTypes => ts_types_problem(content),
        ContractKind::Prose => None,
    };
    problem.map(|problem| format!("not a valid {} contract: {problem}", kind.as_str()))
}

fn openapi_problem(content: &str) -> Option<String> {
    let document = match serde_json::from_str::<serde_json::Value>(content) {
        Ok(document) => document,
        Err(_) => match serde_yaml_ng::from_str::<serde_json::Value>(content) {
            Ok(document) => document,
            Err(error) => return Some(format!("it is neither JSON nor YAML ({error})")),
        },
    };
    let Some(object) = document.as_object() else {
        return Some("the document must be an object".into());
    };
    if !object.contains_key("openapi") && !object.contains_key("swagger") {
        return Some("it has no openapi version field".into());
    }
    if !object
        .get("paths")
        .is_some_and(serde_json::Value::is_object)
    {
        return Some("it has no paths object".into());
    }
    None
}

fn rust_trait_problem(content: &str) -> Option<String> {
    match syn::parse_file(content) {
        Err(error) => Some(format!("Rust does not parse ({error})")),
        Ok(file) => (!file
            .items
            .iter()
            .any(|item| matches!(item, syn::Item::Trait(_))))
        .then(|| "it declares no trait".into()),
    }
}

/// Characters outside strings and comments, for the bracket checks.
/// `line_comments` are the markers that start a comment to the line's end.
fn code_only(content: &str, line_comments: &[&str], quotes: &[char]) -> Result<String, String> {
    let chars = content.chars().collect::<Vec<_>>();
    let mut code = String::new();
    let mut i = 0;
    while i < chars.len() {
        let rest = chars[i..].iter().take(2).collect::<String>();
        if line_comments.iter().any(|marker| rest.starts_with(marker)) {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if rest == "/*" {
            let mut closed = false;
            i += 2;
            while i + 1 < chars.len() {
                if chars[i] == '*' && chars[i + 1] == '/' {
                    closed = true;
                    i += 2;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("a block comment is not closed".into());
            }
            continue;
        }
        if quotes.contains(&chars[i]) {
            let quote = chars[i];
            i += 1;
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '\\' && quote != '\'' {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    // SQL escapes a quote by doubling it.
                    if quote == '\'' && chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    closed = true;
                    i += 1;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(format!("a {quote} string is not closed"));
            }
            code.push(' ');
            continue;
        }
        code.push(chars[i]);
        i += 1;
    }
    Ok(code)
}

fn brackets_problem(code: &str) -> Option<String> {
    let mut open = Vec::new();
    for ch in code.chars() {
        match ch {
            '(' | '[' | '{' => open.push(ch),
            ')' | ']' | '}' => {
                let expected = match ch {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                if open.pop() != Some(expected) {
                    return Some(format!("an unmatched {ch}"));
                }
            }
            _ => {}
        }
    }
    open.last().map(|ch| format!("an unclosed {ch}"))
}

fn ts_types_problem(content: &str) -> Option<String> {
    let code = match code_only(content, &["//"], &['"', '\'', '`']) {
        Ok(code) => code,
        Err(problem) => return Some(problem),
    };
    if let Some(problem) = brackets_problem(&code) {
        return Some(problem);
    }
    let declares = code
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .any(|word| matches!(word, "interface" | "type" | "enum" | "declare" | "export"));
    (!declares).then(|| "it declares no type, interface or enum".into())
}

const SQL_STATEMENTS: &[&str] = &[
    "CREATE", "ALTER", "DROP", "INSERT", "UPDATE", "DELETE", "SELECT", "WITH", "PRAGMA", "COMMENT",
    "GRANT", "BEGIN", "COMMIT",
];

fn sql_problem(content: &str) -> Option<String> {
    let code = match code_only(content, &["--"], &['\'', '"']) {
        Ok(code) => code,
        Err(problem) => return Some(problem),
    };
    if let Some(problem) = brackets_problem(&code) {
        return Some(problem);
    }
    let statements = code
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .collect::<Vec<_>>();
    if statements.is_empty() {
        return Some("it has no statement".into());
    }
    if !code.trim_end().ends_with(';') {
        return Some("its last statement does not end with ;".into());
    }
    statements.iter().find_map(|statement| {
        let first = statement
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        (!SQL_STATEMENTS.contains(&first.as_str()))
            .then(|| format!("a statement starts with {first:?}, not an SQL keyword"))
    })
}

/// Every contract's latest version, by name.
pub(super) fn latest(events: &[CanonicalEvent]) -> HashMap<String, Contract> {
    let mut contracts = HashMap::new();
    for event in events {
        if let CanonicalEventKind::ContractVersioned {
            name,
            kind,
            version,
            digest,
            ..
        } = &event.kind
        {
            contracts.insert(
                name.clone(),
                Contract {
                    kind: *kind,
                    version: *version,
                    digest: digest.clone(),
                    owner: event.task_id.unwrap_or_else(TaskId::new),
                },
            );
        }
    }
    contracts
}

/// The contracts `task` builds against, one line each, for its context.
pub(super) fn context_lines(task: &Task, events: &[CanonicalEvent]) -> Option<String> {
    if task.contract_refs.is_empty() {
        return None;
    }
    let contracts = latest(events);
    let lines = task
        .contract_refs
        .iter()
        .map(|name| match contracts.get(name) {
            Some(contract) => format!(
                "{} ({} v{})",
                contract_path(name).display(),
                contract.kind.as_str(),
                contract.version
            ),
            None => format!("{} (not published)", contract_path(name).display()),
        })
        .collect::<Vec<_>>();
    Some(format!(
        "Contracts you build against (owned by the Planner; read them, and propose changes with an interface_change_proposal): {}",
        lines.join(", ")
    ))
}

impl<R: Repository + 'static> Engine<R> {
    /// Check the contracts a plan publishes and the ones its items refer
    /// to: every name is safe, every new content parses, and every
    /// reference names a published contract, one of the plan's, or a file
    /// already under `contracts/`.
    pub(super) async fn validate_contracts(
        &self,
        planner: &Task,
        specs: &[ContractSpec],
        refs: &[&[String]],
    ) -> Result<(), EngineError> {
        let mut named = HashSet::new();
        for spec in specs {
            if let Some(problem) = name_problem(&spec.name) {
                return Err(integrated::invalid(problem));
            }
            if !named.insert(spec.name.as_str()) {
                return Err(integrated::invalid(format!(
                    "contract {} is given twice",
                    spec.name
                )));
            }
            if let Some(problem) = parse_problem(spec.kind, &spec.content) {
                return Err(integrated::invalid(format!(
                    "contract {}: {problem}",
                    spec.name
                )));
            }
        }
        let published = latest(&self.session_log().await?);
        let root = self.work_root(planner).await?;
        for name in refs.iter().flat_map(|refs| refs.iter()) {
            if let Some(problem) = name_problem(name) {
                return Err(integrated::invalid(problem));
            }
            if named.contains(name.as_str()) || published.contains_key(name) {
                continue;
            }
            let file = root.join(contract_path(name));
            let Ok(content) = std::fs::read_to_string(&file) else {
                return Err(integrated::invalid(format!(
                    "contract_refs names {name}, but no contract of that name is published or under contracts/; give it in the plan's contracts"
                )));
            };
            if let Some(problem) = parse_problem(ContractKind::from_name(name), &content) {
                return Err(integrated::invalid(format!("contracts/{name}: {problem}")));
            }
        }
        Ok(())
    }

    /// Publish what a plan needs: its contracts, and the version 1 of any
    /// file under `contracts/` an item refers to that is not published yet.
    pub(super) async fn publish_plan_contracts(
        &self,
        planner: &Task,
        specs: Vec<ContractSpec>,
        refs: &[String],
    ) -> Result<(), EngineError> {
        let mut given = HashSet::new();
        for spec in specs {
            given.insert(spec.name.clone());
            Box::pin(self.publish_contract(planner, &spec.name, spec.kind, spec.content, None))
                .await?;
        }
        let published = latest(&self.session_log().await?);
        let root = self.work_root(planner).await?;
        for name in refs {
            if given.contains(name) || published.contains_key(name) {
                continue;
            }
            let content =
                std::fs::read_to_string(root.join(contract_path(name))).map_err(ToolError::from)?;
            let kind = ContractKind::from_name(name);
            Box::pin(self.publish_contract(planner, name, kind, content, None)).await?;
        }
        Ok(())
    }

    /// Write and record a contract version, owned by `planner`. Unchanged
    /// content publishes nothing. Returns the version now current.
    pub(super) async fn publish_contract(
        &self,
        planner: &Task,
        name: &str,
        kind: ContractKind,
        content: String,
        proposal: Option<AgentMessageId>,
    ) -> Result<u32, EngineError> {
        if let Some(problem) = name_problem(name).or_else(|| parse_problem(kind, &content)) {
            return Err(integrated::invalid(format!("contract {name}: {problem}")));
        }
        let previous = latest(&self.session_log().await?).remove(name);
        let digest = digest(&content);
        if let Some(previous) = &previous
            && previous.digest == digest
            && previous.kind == kind
        {
            return Ok(previous.version);
        }
        let version = previous.map_or(1, |previous| previous.version + 1);
        let root = self.work_root(planner).await?;
        let directory = root.join(CONTRACTS_DIR);
        if std::fs::symlink_metadata(&directory).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(ToolError::OutsideWorkspace.into());
        }
        let path = contract_path(name);
        let file = root.join(&path);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(ToolError::from)?;
        }
        if std::fs::symlink_metadata(&file).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(ToolError::OutsideWorkspace.into());
        }
        std::fs::write(&file, &content).map_err(ToolError::from)?;
        Box::pin(self.commit_contract(planner, &path, name, version)).await?;
        Box::pin(self.record(
            Some(planner.id),
            CanonicalEventKind::ContractVersioned {
                name: name.to_owned(),
                kind,
                version,
                digest,
                content,
                proposal,
            },
        ))
        .await?;
        Ok(version)
    }
}

impl<R: Repository + 'static> Engine<R> {
    /// Contract `name` is now `version`, accepting `proposal`: every item
    /// that builds against it can no longer rely on its verification.
    pub(super) async fn void_for_contract(
        &self,
        name: &str,
        version: u32,
        proposal: &AgentMessage,
    ) -> Result<(), EngineError> {
        let reason = format!(
            "contracts/{name} is now version {version} (accepted proposal {} from task {})",
            proposal.id, proposal.from_task
        );
        let tasks = self.session_tasks().await?;
        let affected = tasks
            .iter()
            .filter(|task| task.contract_refs.iter().any(|r| r == name))
            .filter(|task| !tasks.iter().any(|retry| retry.retry_of == Some(task.id)))
            .map(|task| task.id)
            .collect::<Vec<_>>();
        Box::pin(self.void_verification(&affected, &reason, Some(name))).await
    }

    /// `items` can no longer rely on their verification. A running item
    /// is told, and must verify again before it completes. A completed
    /// one gets a recheck item: same owner, paths, criteria, checks and
    /// contracts, in the milestone running now; work that waits for the
    /// completed item and has not started waits for the recheck too.
    pub(super) async fn void_verification(
        &self,
        items: &[TaskId],
        reason: &str,
        contract: Option<&str>,
    ) -> Result<(), EngineError> {
        let events = self.session_log().await?;
        for id in items {
            let tasks = self.session_tasks().await?;
            let Some(item) = tasks.iter().find(|task| task.id == *id) else {
                continue;
            };
            if matches!(item.status, TaskStatus::Failed | TaskStatus::Cancelled) {
                continue;
            }
            let recheck = if item.status == TaskStatus::Completed {
                // A recheck still under way covers this change as well.
                let open = events.iter().any(|event| {
                    event.task_id == Some(item.id)
                        && matches!(&event.kind, CanonicalEventKind::VerificationVoided {
                            recheck: Some(recheck), ..
                        } if tasks.iter().any(|t| t.id == *recheck && !t.status.is_terminal()))
                });
                if open {
                    continue;
                }
                Some(Box::pin(self.open_recheck(item, reason)).await?)
            } else {
                None
            };
            Box::pin(self.record(
                Some(item.id),
                CanonicalEventKind::VerificationVoided {
                    reason: reason.to_owned(),
                    contract: contract.map(str::to_owned),
                    recheck,
                },
            ))
            .await?;
        }
        Ok(())
    }

    /// An item that verifies a completed item again after `reason`.
    async fn open_recheck(&self, item: &Task, reason: &str) -> Result<TaskId, EngineError> {
        let parent = item.parent.ok_or(EngineError::TaskNotFound)?;
        let root = self.first_root(item).await?;
        let milestone = match item.milestone {
            Some(milestone)
                if self
                    .repo
                    .milestones(root)
                    .await?
                    .iter()
                    .any(|m| m.id == milestone && !m.status.is_terminal()) =>
            {
                Some(milestone)
            }
            _ => self.current_milestone(root).await?.map(|m| m.id),
        };
        let now = chrono::Utc::now();
        let mut recheck = item.clone();
        recheck.id = TaskId::new();
        recheck.attempt = 1;
        recheck.retry_of = None;
        recheck.status = TaskStatus::Queued;
        recheck.result = None;
        recheck.created_at = now;
        recheck.updated_at = now;
        recheck.milestone = milestone;
        // An agent Voff created and retired since cannot take it: the item
        // is staffed again by its capabilities.
        if self
            .repo
            .agent(item.owner)
            .await?
            .is_some_and(|agent| !agent.enabled)
        {
            recheck.owner = AgentId::UNASSIGNED;
        }
        recheck.objective = format!(
            "Re-verify task {}: {reason}.\nCheck its completed work against the change, adapt it if needed, run its checks, and complete.\n\nIts objective was:\n{}",
            item.id, item.objective
        );
        if let Some(work) = &mut recheck.work {
            work.turns = 0;
        }
        self.repo.save_task(recheck.clone()).await?;
        Box::pin(self.record(
            Some(recheck.id),
            CanonicalEventKind::TaskDelegated {
                parent,
                child: recheck.id,
                owner: recheck.owner,
            },
        ))
        .await?;
        let tasks = self.session_tasks().await?;
        for dependency in self.session_dependencies().await? {
            if dependency.depends_on == item.id
                && tasks.iter().any(|task| {
                    task.id == dependency.task_id
                        && matches!(task.status, TaskStatus::Queued | TaskStatus::Ready)
                })
            {
                Box::pin(self.add_dependency(dependency.task_id, recheck.id)).await?;
            }
        }
        self.events
            .send(EngineEvent::TaskUpdated(Box::new(recheck.clone())))
            .await
            .map_err(|_| EngineError::ChannelClosed)?;
        Ok(recheck.id)
    }

    /// The root of `task`'s plan.
    pub(super) async fn first_root(&self, task: &Task) -> Result<TaskId, EngineError> {
        let tasks = self.session_tasks().await?;
        let mut current = task.clone();
        for _ in 0..tasks.len() {
            match current
                .parent
                .and_then(|parent| tasks.iter().find(|t| t.id == parent))
            {
                Some(parent) => current = parent.clone(),
                None => break,
            }
        }
        Ok(current.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_kinds_are_parse_checked() {
        let ok = |kind, content: &str| parse_problem(kind, content).is_none();
        assert!(ok(
            ContractKind::Openapi,
            "openapi: 3.0.0\ninfo: {title: x, version: '1'}\npaths:\n  /value:\n    get: {}\n"
        ));
        assert!(ok(
            ContractKind::Openapi,
            r#"{"openapi":"3.1.0","paths":{}}"#
        ));
        assert!(!ok(ContractKind::Openapi, "openapi: 3.0.0\n"));
        assert!(!ok(ContractKind::Openapi, "paths: [unclosed\n"));
        assert!(ok(
            ContractKind::Sql,
            "-- values\nCREATE TABLE value (id INTEGER PRIMARY KEY, name TEXT DEFAULT 'it''s');\n"
        ));
        assert!(!ok(ContractKind::Sql, "CREATE TABLE value (id INTEGER;"));
        assert!(!ok(ContractKind::Sql, "CREATE TABLE value (id INTEGER)"));
        assert!(!ok(ContractKind::Sql, "MAKE TABLE value (id INTEGER);"));
        assert!(ok(
            ContractKind::RustTrait,
            "pub trait Store { fn value(&self) -> u32; }"
        ));
        assert!(!ok(ContractKind::RustTrait, "pub struct Store;"));
        assert!(!ok(
            ContractKind::RustTrait,
            "pub trait Store { fn value(&self) -> }"
        ));
        assert!(ok(
            ContractKind::TsTypes,
            "// the response\nexport interface Value { amount: number; note: \"a}\" }\n"
        ));
        assert!(!ok(
            ContractKind::TsTypes,
            "export interface Value { amount: number;"
        ));
        assert!(!ok(ContractKind::TsTypes, "const value = 1;"));
        assert!(ok(ContractKind::Prose, "Values are integers."));
        assert!(!ok(ContractKind::Prose, "  \n"));
        assert!(!ok(
            ContractKind::Prose,
            &"x".repeat(MAX_CONTRACT_BYTES + 1)
        ));
    }

    #[test]
    fn contract_names_and_paths_are_checked() {
        assert!(name_problem("api.yaml").is_none());
        assert!(name_problem("db/schema.sql").is_none());
        for bad in [
            "",
            "../api.yaml",
            "/etc/passwd",
            ".hidden",
            "a/../b",
            " api.yaml",
        ] {
            assert!(name_problem(bad).is_some(), "{bad:?}");
        }
        assert!(is_contract_path(Path::new("contracts/api.yaml")));
        assert!(is_contract_path(Path::new("./contracts/db/schema.sql")));
        assert!(!is_contract_path(Path::new("src/contracts/api.yaml")));
        assert!(!is_contract_path(Path::new("contracts.md")));
        assert_eq!(ContractKind::from_name("db.sql"), ContractKind::Sql);
        assert_eq!(ContractKind::from_name("api.yaml"), ContractKind::Openapi);
        assert_eq!(ContractKind::from_name("store.rs"), ContractKind::RustTrait);
        assert_eq!(ContractKind::from_name("types.ts"), ContractKind::TsTypes);
        assert_eq!(ContractKind::from_name("notes.md"), ContractKind::Prose);
    }
}
