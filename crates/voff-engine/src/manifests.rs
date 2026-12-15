//! Which dependencies a change to a manifest adds, changes or removes.
//!
//! Writing `package.json`, `Cargo.toml` or `pyproject.toml` is a dependency
//! change only when one of its dependency fields changes:
//!
//! - `package.json`: `dependencies`, `devDependencies`, `peerDependencies`,
//!   `optionalDependencies`, `overrides`, `resolutions`;
//! - `Cargo.toml`: `[dependencies]`, `[dev-dependencies]`,
//!   `[build-dependencies]`, `[target.*.<those>]`, `[patch.*]`,
//!   `[workspace.dependencies]`;
//! - `pyproject.toml`: `project.dependencies`,
//!   `project.optional-dependencies`, `tool.poetry.*dependencies` (and its
//!   groups), `dependency-groups`.
//!
//! A file that cannot be parsed, before or after, is reported as an error:
//! the caller treats it as a dependency change. Other manifests and every
//! lockfile are not read here; any write to them stays a dependency change.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ecosystem {
    Npm,
    Cargo,
    Pypi,
}

impl Ecosystem {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Cargo => "cargo",
            Self::Pypi => "pypi",
        }
    }
}

/// The ecosystem of a manifest this module reads, by its file name.
#[must_use]
pub fn manifest_ecosystem(path: &Path) -> Option<Ecosystem> {
    match path.file_name()?.to_str()? {
        "package.json" => Some(Ecosystem::Npm),
        "Cargo.toml" => Some(Ecosystem::Cargo),
        "pyproject.toml" => Some(Ecosystem::Pypi),
        _ => None,
    }
}

/// How one dependency is required.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Requirement {
    /// The version requirement, or the entry as written when it has none.
    pub text: String,
    /// From the package registry by version. False for a git, path or URL
    /// source, an inherited entry, an override or a patch: those are never
    /// covered by an allow-list.
    pub registry: bool,
}

/// One dependency added, changed or removed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DependencyChange {
    pub ecosystem: Ecosystem,
    /// Where it is declared, e.g. `devDependencies` or `target.x.dependencies`.
    pub section: String,
    /// The package's name (normalized for Python).
    pub name: String,
    pub before: Option<Requirement>,
    pub after: Option<Requirement>,
}

impl DependencyChange {
    /// e.g. `adds express ^4.18.2 to dependencies`.
    #[must_use]
    pub fn describe(&self) -> String {
        match (&self.before, &self.after) {
            (None, Some(after)) => {
                format!("adds {} {} to {}", self.name, after.text, self.section)
            }
            (Some(before), Some(after)) => format!(
                "changes {} from {} to {} in {}",
                self.name, before.text, after.text, self.section
            ),
            (Some(_), None) => format!("removes {} from {}", self.name, self.section),
            (None, None) => format!("touches {} in {}", self.name, self.section),
        }
    }
}

type Declared = BTreeMap<(String, String), Requirement>;

/// The dependency changes from `before` (None: the file is new) to `after`.
///
/// # Errors
/// Either text cannot be parsed as the manifest it is.
pub fn dependency_changes(
    ecosystem: Ecosystem,
    before: Option<&str>,
    after: &str,
) -> Result<Vec<DependencyChange>, String> {
    let read = |text: &str| match ecosystem {
        Ecosystem::Npm => npm(text),
        Ecosystem::Cargo => cargo(text),
        Ecosystem::Pypi => pypi(text),
    };
    let old = before.map(read).transpose()?.unwrap_or_default();
    let new = read(after)?;
    let mut changes = Vec::new();
    for (key, requirement) in &new {
        if old.get(key) != Some(requirement) {
            changes.push(DependencyChange {
                ecosystem,
                section: key.0.clone(),
                name: key.1.clone(),
                before: old.get(key).cloned(),
                after: Some(requirement.clone()),
            });
        }
    }
    for (key, requirement) in &old {
        if !new.contains_key(key) {
            changes.push(DependencyChange {
                ecosystem,
                section: key.0.clone(),
                name: key.1.clone(),
                before: Some(requirement.clone()),
                after: None,
            });
        }
    }
    Ok(changes)
}

fn npm(text: &str) -> Result<Declared, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("invalid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or("package.json is not a JSON object")?;
    let mut declared = Declared::new();
    for (section, registry) in [
        ("dependencies", true),
        ("devDependencies", true),
        ("peerDependencies", true),
        ("optionalDependencies", true),
        ("overrides", false),
        ("resolutions", false),
    ] {
        let Some(entries) = object.get(section) else {
            continue;
        };
        let entries = entries
            .as_object()
            .ok_or_else(|| format!("{section} is not an object"))?;
        for (name, spec) in entries {
            let requirement = match spec.as_str() {
                Some(text) => Requirement {
                    text: text.to_owned(),
                    registry: registry && npm_registry_spec(text),
                },
                None => Requirement {
                    text: spec.to_string(),
                    registry: false,
                },
            };
            declared.insert((section.to_owned(), name.clone()), requirement);
        }
    }
    Ok(declared)
}

/// A version range, not a URL, path, git, tag or alias.
fn npm_registry_spec(text: &str) -> bool {
    !text.contains(':') && !text.contains('/') && !text.starts_with("latest")
}

fn toml_table(text: &str) -> Result<toml::Table, String> {
    text.parse::<toml::Table>()
        .map_err(|error| format!("invalid TOML: {error}"))
}

fn cargo(text: &str) -> Result<Declared, String> {
    let table = toml_table(text)?;
    let mut declared = Declared::new();
    let kinds = ["dependencies", "dev-dependencies", "build-dependencies"];
    for kind in kinds {
        cargo_section(&mut declared, kind, table.get(kind), true)?;
    }
    if let Some(targets) = table.get("target") {
        let targets = targets.as_table().ok_or("target is not a table")?;
        for (cfg, target) in targets {
            let target = target
                .as_table()
                .ok_or_else(|| format!("target.{cfg} is not a table"))?;
            for kind in kinds {
                cargo_section(
                    &mut declared,
                    &format!("target.{cfg}.{kind}"),
                    target.get(kind),
                    true,
                )?;
            }
        }
    }
    if let Some(patches) = table.get("patch") {
        let patches = patches.as_table().ok_or("patch is not a table")?;
        for (source, entries) in patches {
            cargo_section(
                &mut declared,
                &format!("patch.{source}"),
                Some(entries),
                false,
            )?;
        }
    }
    if let Some(workspace) = table.get("workspace") {
        let workspace = workspace.as_table().ok_or("workspace is not a table")?;
        cargo_section(
            &mut declared,
            "workspace.dependencies",
            workspace.get("dependencies"),
            true,
        )?;
    }
    Ok(declared)
}

fn cargo_section(
    declared: &mut Declared,
    section: &str,
    entries: Option<&toml::Value>,
    registry: bool,
) -> Result<(), String> {
    let Some(entries) = entries else {
        return Ok(());
    };
    let entries = entries
        .as_table()
        .ok_or_else(|| format!("{section} is not a table"))?;
    for (key, spec) in entries {
        let (name, requirement) = match spec {
            toml::Value::String(version) => (
                key.clone(),
                Requirement {
                    text: version.clone(),
                    registry,
                },
            ),
            toml::Value::Table(fields) => {
                let name = fields
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(key)
                    .to_owned();
                let version = fields.get("version").and_then(toml::Value::as_str);
                let elsewhere = ["git", "path", "registry", "workspace"]
                    .iter()
                    .any(|field| fields.contains_key(*field));
                (
                    name,
                    Requirement {
                        text: version.map_or_else(|| spec.to_string(), str::to_owned),
                        registry: registry && version.is_some() && !elsewhere,
                    },
                )
            }
            other => (
                key.clone(),
                Requirement {
                    text: other.to_string(),
                    registry: false,
                },
            ),
        };
        declared.insert((section.to_owned(), name), requirement);
    }
    Ok(())
}

/// A Python project name as packaging compares it.
#[must_use]
pub fn normalize_python_name(name: &str) -> String {
    let mut normalized = String::new();
    let mut separator = false;
    for character in name.trim().chars() {
        if matches!(character, '-' | '_' | '.') {
            separator = true;
        } else {
            if separator && !normalized.is_empty() {
                normalized.push('-');
            }
            separator = false;
            normalized.extend(character.to_lowercase());
        }
    }
    normalized
}

/// A PEP 508 requirement: its name and version specifier.
fn pep508(text: &str) -> Result<(String, Requirement), String> {
    let text = text.trim();
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(text.len());
    let name = &text[..end];
    if name.is_empty() {
        return Err(format!("not a requirement: {text}"));
    }
    let mut rest = text[end..].trim_start();
    if rest.starts_with('[') {
        rest = rest
            .find(']')
            .map_or("", |close| &rest[close + 1..])
            .trim_start();
    }
    let specifier = rest.split(';').next().unwrap_or_default().trim();
    let direct = specifier.starts_with('@');
    Ok((
        normalize_python_name(name),
        Requirement {
            text: specifier.to_owned(),
            registry: !direct,
        },
    ))
}

fn requirement_list(
    declared: &mut Declared,
    section: &str,
    entries: &toml::Value,
) -> Result<(), String> {
    let entries = entries
        .as_array()
        .ok_or_else(|| format!("{section} is not an array"))?;
    for entry in entries {
        match entry {
            toml::Value::String(text) => {
                let (name, requirement) = pep508(text)?;
                declared.insert((section.to_owned(), name), requirement);
            }
            // `{include-group = "..."}` in dependency-groups.
            toml::Value::Table(fields) => {
                declared.insert(
                    (section.to_owned(), entry.to_string()),
                    Requirement {
                        text: fields.to_string(),
                        registry: false,
                    },
                );
            }
            other => return Err(format!("{section} has an entry {other}")),
        }
    }
    Ok(())
}

fn poetry_section(
    declared: &mut Declared,
    section: &str,
    entries: &toml::Value,
) -> Result<(), String> {
    let entries = entries
        .as_table()
        .ok_or_else(|| format!("{section} is not a table"))?;
    for (name, spec) in entries {
        // The interpreter's version, not a package.
        if name == "python" {
            continue;
        }
        let requirement = match spec {
            toml::Value::String(version) => Requirement {
                text: version.clone(),
                registry: true,
            },
            toml::Value::Table(fields) => {
                let version = fields.get("version").and_then(toml::Value::as_str);
                let elsewhere = ["git", "path", "url", "source"]
                    .iter()
                    .any(|field| fields.contains_key(*field));
                Requirement {
                    text: version.map_or_else(|| spec.to_string(), str::to_owned),
                    registry: version.is_some() && !elsewhere,
                }
            }
            other => Requirement {
                text: other.to_string(),
                registry: false,
            },
        };
        declared.insert(
            (section.to_owned(), normalize_python_name(name)),
            requirement,
        );
    }
    Ok(())
}

fn pypi(text: &str) -> Result<Declared, String> {
    let table = toml_table(text)?;
    let mut declared = Declared::new();
    if let Some(project) = table.get("project") {
        let project = project.as_table().ok_or("project is not a table")?;
        if let Some(entries) = project.get("dependencies") {
            requirement_list(&mut declared, "project.dependencies", entries)?;
        }
        if let Some(groups) = project.get("optional-dependencies") {
            let groups = groups
                .as_table()
                .ok_or("project.optional-dependencies is not a table")?;
            for (group, entries) in groups {
                requirement_list(
                    &mut declared,
                    &format!("project.optional-dependencies.{group}"),
                    entries,
                )?;
            }
        }
    }
    if let Some(groups) = table.get("dependency-groups") {
        let groups = groups
            .as_table()
            .ok_or("dependency-groups is not a table")?;
        for (group, entries) in groups {
            requirement_list(
                &mut declared,
                &format!("dependency-groups.{group}"),
                entries,
            )?;
        }
    }
    if let Some(poetry) = table
        .get("tool")
        .and_then(toml::Value::as_table)
        .and_then(|tool| tool.get("poetry"))
    {
        let poetry = poetry.as_table().ok_or("tool.poetry is not a table")?;
        for (key, entries) in poetry {
            if key.ends_with("dependencies") {
                poetry_section(&mut declared, &format!("tool.poetry.{key}"), entries)?;
            }
        }
        if let Some(groups) = poetry.get("group") {
            let groups = groups
                .as_table()
                .ok_or("tool.poetry.group is not a table")?;
            for (group, fields) in groups {
                if let Some(entries) = fields
                    .as_table()
                    .and_then(|fields| fields.get("dependencies"))
                {
                    poetry_section(
                        &mut declared,
                        &format!("tool.poetry.group.{group}.dependencies"),
                        entries,
                    )?;
                }
            }
        }
    }
    Ok(declared)
}

/// One package a person allowed in `.voff/policy.json`
/// (`allowed_dependencies`): a change that adds or changes only allowed
/// packages, from the registry and inside their version ranges, needs no
/// person. Nothing a model writes reaches that file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowedDependency {
    pub ecosystem: Ecosystem,
    pub name: String,
    /// A version range (`^4.18`, `>=2.0, <3`); any version without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl AllowedDependency {
    /// Whether this entry covers `change`. Removals, overrides, patches and
    /// sources other than the registry are never covered.
    #[must_use]
    pub fn covers(&self, change: &DependencyChange) -> bool {
        let Some(after) = &change.after else {
            return false;
        };
        let same_name = match self.ecosystem {
            Ecosystem::Pypi => normalize_python_name(&self.name) == change.name,
            Ecosystem::Npm | Ecosystem::Cargo => self.name == change.name,
        };
        self.ecosystem == change.ecosystem
            && same_name
            && after.registry
            && self
                .version
                .as_deref()
                .is_none_or(|range| within_range(range, &after.text))
    }
}

/// Whether every version `requested` admits is inside `allowed`: its
/// lowest version must match, and it must have an upper bound unless it is
/// a caret, tilde, bare or exact requirement (which are bounded).
#[must_use]
pub fn within_range(allowed: &str, requested: &str) -> bool {
    let Ok(range) = semver::VersionReq::parse(allowed) else {
        return false;
    };
    let requested = requested.trim();
    if requested.is_empty() || requested.contains("||") || requested.contains('*') {
        return false;
    }
    if requested.contains('>') && !requested.contains('<') {
        return false;
    }
    // The first version in the requirement, before which only operators
    // may stand.
    let Some(start) = requested.find(|c: char| c.is_ascii_digit()) else {
        return false;
    };
    if !requested[..start]
        .chars()
        .all(|c| matches!(c, '^' | '~' | '=' | '>' | 'v' | ' '))
    {
        return false;
    }
    let digits = requested[start..]
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()
        .unwrap_or_default()
        .trim_end_matches('.');
    let mut parts = digits.split('.').collect::<Vec<_>>();
    if parts.len() > 3 || parts.iter().any(|part| part.is_empty()) {
        return false;
    }
    while parts.len() < 3 {
        parts.push("0");
    }
    semver::Version::parse(&parts.join(".")).is_ok_and(|lowest| range.matches(&lowest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(changes: &[DependencyChange]) -> Vec<String> {
        changes.iter().map(DependencyChange::describe).collect()
    }

    #[test]
    fn package_json_without_dependencies_changes_none() {
        let changes = dependency_changes(
            Ecosystem::Npm,
            None,
            r#"{"name": "notes", "scripts": {"test": "node --test"}, "type": "module"}"#,
        )
        .unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        let renamed = dependency_changes(
            Ecosystem::Npm,
            Some(r#"{"name": "a", "dependencies": {"x": "1"}}"#),
            r#"{"name": "b", "dependencies": {"x": "1"}}"#,
        )
        .unwrap();
        assert!(renamed.is_empty());
    }

    #[test]
    fn package_json_dependency_fields_are_read() {
        let changes = dependency_changes(
            Ecosystem::Npm,
            Some(r#"{"dependencies": {"a": "^1.0.0", "gone": "1"}}"#),
            r#"{"dependencies": {"a": "^2.0.0"}, "devDependencies": {"b": "3"},
               "peerDependencies": {"c": "4"}, "optionalDependencies": {"d": "5"},
               "overrides": {"e": "6"}, "resolutions": {"f": "7"}}"#,
        )
        .unwrap();
        assert_eq!(
            names(&changes),
            [
                "changes a from ^1.0.0 to ^2.0.0 in dependencies",
                "adds b 3 to devDependencies",
                "adds d 5 to optionalDependencies",
                "adds e 6 to overrides",
                "adds c 4 to peerDependencies",
                "adds f 7 to resolutions",
                "removes gone from dependencies",
            ]
        );
        assert!(!changes[3].after.as_ref().unwrap().registry);
    }

    #[test]
    fn cargo_dependency_tables_are_read() {
        let before = "[package]\nname = \"x\"\n";
        let after = r#"[package]
name = "x"
version = "0.2.0"
[dependencies]
serde = "1"
local = { path = "../local" }
renamed = { package = "real-name", version = "2" }
[dev-dependencies]
tempfile = "3"
[build-dependencies]
cc = "1"
[target.'cfg(unix)'.dependencies]
libc = "0.2"
[patch.crates-io]
serde = { git = "https://example.com/serde" }
[workspace.dependencies]
tokio = "1"
"#;
        let changes = dependency_changes(Ecosystem::Cargo, Some(before), after).unwrap();
        let described = names(&changes);
        for expected in [
            "adds serde 1 to dependencies",
            "adds real-name 2 to dependencies",
            "adds tempfile 3 to dev-dependencies",
            "adds cc 1 to build-dependencies",
            "adds libc 0.2 to target.cfg(unix).dependencies",
            "adds tokio 1 to workspace.dependencies",
        ] {
            assert!(described.contains(&expected.to_string()), "{described:?}");
        }
        let local = changes.iter().find(|c| c.name == "local").unwrap();
        assert!(!local.after.as_ref().unwrap().registry);
        let patch = changes
            .iter()
            .find(|c| c.section == "patch.crates-io")
            .unwrap();
        assert!(!patch.after.as_ref().unwrap().registry);
        // The package's own version is not a dependency.
        assert!(
            dependency_changes(Ecosystem::Cargo, Some(before), "[package]\nname = \"y\"\n")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pyproject_dependency_fields_are_read() {
        let after = r#"[project]
name = "app"
dependencies = ["Requests[socks]>=2.0,<3; python_version > '3.8'", "direct @ https://example.com/x.whl"]
[project.optional-dependencies]
docs = ["sphinx==7.0"]
[dependency-groups]
dev = ["pytest>=8,<9", {include-group = "docs"}]
[tool.poetry.dependencies]
python = "^3.10"
Flask_Login = "^0.6"
[tool.poetry.group.test.dependencies]
hypothesis = { version = "^6.0" }
"#;
        let changes = dependency_changes(Ecosystem::Pypi, None, after).unwrap();
        let described = names(&changes);
        for expected in [
            "adds requests >=2.0,<3 to project.dependencies",
            "adds sphinx ==7.0 to project.optional-dependencies.docs",
            "adds pytest >=8,<9 to dependency-groups.dev",
            "adds flask-login ^0.6 to tool.poetry.dependencies",
            "adds hypothesis ^6.0 to tool.poetry.group.test.dependencies",
        ] {
            assert!(described.contains(&expected.to_string()), "{described:?}");
        }
        assert!(!changes.iter().any(|c| c.name == "python"));
        let direct = changes.iter().find(|c| c.name == "direct").unwrap();
        assert!(!direct.after.as_ref().unwrap().registry);
        assert!(
            dependency_changes(
                Ecosystem::Pypi,
                None,
                "[project]\nname = \"app\"\nversion = \"1\"\n"
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn a_manifest_that_cannot_be_parsed_is_an_error() {
        assert!(dependency_changes(Ecosystem::Npm, None, "{not json").is_err());
        assert!(dependency_changes(Ecosystem::Npm, None, "[1, 2]").is_err());
        assert!(dependency_changes(Ecosystem::Npm, None, r#"{"dependencies": []}"#).is_err());
        assert!(dependency_changes(Ecosystem::Cargo, None, "[dependencies\n").is_err());
        assert!(
            dependency_changes(Ecosystem::Pypi, None, "[project]\ndependencies = 3\n").is_err()
        );
        // An unreadable old file is as unreadable as a new one.
        assert!(dependency_changes(Ecosystem::Npm, Some("{"), "{}").is_err());
    }

    fn change(ecosystem: Ecosystem, name: &str, text: &str) -> DependencyChange {
        DependencyChange {
            ecosystem,
            section: "dependencies".into(),
            name: name.into(),
            before: None,
            after: Some(Requirement {
                text: text.into(),
                registry: true,
            }),
        }
    }

    #[test]
    fn an_allowed_entry_covers_its_package_inside_its_range_only() {
        let express = AllowedDependency {
            ecosystem: Ecosystem::Npm,
            name: "express".into(),
            version: Some("^4.18".into()),
        };
        assert!(express.covers(&change(Ecosystem::Npm, "express", "^4.18.2")));
        assert!(express.covers(&change(Ecosystem::Npm, "express", "4.19.0")));
        assert!(!express.covers(&change(Ecosystem::Npm, "express", "^5.0.0")));
        assert!(!express.covers(&change(Ecosystem::Npm, "express", "^4.0.0")));
        assert!(!express.covers(&change(Ecosystem::Npm, "express", ">=4.18.0")));
        assert!(!express.covers(&change(Ecosystem::Npm, "express", "latest")));
        assert!(!express.covers(&change(Ecosystem::Npm, "express", "*")));
        assert!(!express.covers(&change(Ecosystem::Npm, "koa", "^4.18.2")));
        assert!(!express.covers(&change(Ecosystem::Cargo, "express", "4.18.2")));
        let mut removal = change(Ecosystem::Npm, "express", "^4.18.2");
        removal.after = None;
        assert!(!express.covers(&removal));
        let mut git = change(Ecosystem::Npm, "express", "^4.18.2");
        git.after.as_mut().unwrap().registry = false;
        assert!(!express.covers(&git));

        let any = AllowedDependency {
            ecosystem: Ecosystem::Pypi,
            name: "Flask_Login".into(),
            version: None,
        };
        assert!(any.covers(&change(Ecosystem::Pypi, "flask-login", ">=0.6")));
        let ranged = AllowedDependency {
            ecosystem: Ecosystem::Pypi,
            name: "requests".into(),
            version: Some(">=2.28, <3".into()),
        };
        assert!(ranged.covers(&change(Ecosystem::Pypi, "requests", ">=2.31,<3")));
        assert!(!ranged.covers(&change(Ecosystem::Pypi, "requests", ">=2.0,<3")));
        assert!(!ranged.covers(&change(Ecosystem::Pypi, "requests", ">=2.31")));
    }
}
