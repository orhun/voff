//! Phase 5: a manifest write is a dependency change only when its
//! dependency fields change, and packages a person allowed in
//! `.voff/policy.json` need no person.
mod common;

use common::*;
use std::sync::Arc;
use voff_core::*;
use voff_storage::{InMemoryRepository, Repository};

const DEPENDENCY: &str = "person: dependency change";

/// The rule that leaves this patch to a person in a workspace holding
/// `files`, with `allowed` as the project's allowed dependencies.
async fn person_rule(
    files: &[(&str, &str)],
    allowed: serde_json::Value,
    patch: serde_json::Value,
) -> Option<&'static str> {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        std::fs::write(dir.path().join(path), text).unwrap();
    }
    std::fs::create_dir_all(dir.path().join(".voff")).unwrap();
    std::fs::write(
        dir.path().join(voff_engine::PROJECT_POLICY_PATH),
        serde_json::json!({ "allowed_dependencies": allowed }).to_string(),
    )
    .unwrap();
    let repo = Arc::new(InMemoryRepository::default());
    let options = Options::default();
    let agents = agents(&options);
    for agent in &agents {
        repo.save_agent(agent.clone()).await.unwrap();
    }
    let team = Arc::new(Team::new(repo.clone(), |_| None));
    let engine = engine(
        repo.clone(),
        team,
        SessionId::new(),
        &agents,
        dir.path(),
        &options,
    );
    let task = engine
        .create_task(agents[0].id, "Set up the project", vec!["It runs".into()])
        .await
        .unwrap();
    let approval = Approval {
        id: ApprovalId::new(),
        task_id: task.id,
        tool_call_id: ToolCallId::new(),
        action: "file.patch".into(),
        working_directory: ".".into(),
        reason: patch.to_string(),
        decision: ApprovalDecision::Pending,
        created_at: chrono::Utc::now(),
    };
    engine.person_rule(&approval).await
}

fn none() -> serde_json::Value {
    serde_json::json!([])
}

fn write(path: &str, text: &str) -> serde_json::Value {
    serde_json::json!({"path": path, "replacement": text})
}

#[tokio::test]
async fn a_new_package_json_without_dependencies_needs_no_person() {
    let rule = person_rule(
        &[],
        none(),
        write(
            "package.json",
            r#"{"name": "notes", "type": "module", "scripts": {"test": "node --test"}}"#,
        ),
    )
    .await;
    assert_eq!(rule, None);
}

#[tokio::test]
async fn editing_a_package_json_outside_its_dependencies_needs_no_person() {
    let rule = person_rule(
        &[(
            "package.json",
            "{\n  \"name\": \"notes\",\n  \"dependencies\": {\"x\": \"1\"},\n  \"scripts\": {}\n}\n",
        )],
        none(),
        serde_json::json!({"path": "package.json", "edits": [
            {"old_text": "\"scripts\": {}", "new_text": "\"scripts\": {\"start\": \"node server.js\"}"}
        ]}),
    )
    .await;
    assert_eq!(rule, None);
}

#[tokio::test]
async fn a_package_json_that_adds_a_dependency_needs_a_person() {
    let rule = person_rule(
        &[("package.json", r#"{"name": "notes"}"#)],
        none(),
        write(
            "package.json",
            r#"{"name": "notes", "dependencies": {"left-pad": "^1.3.0"}}"#,
        ),
    )
    .await;
    assert_eq!(rule, Some(DEPENDENCY));
}

#[tokio::test]
async fn a_manifest_that_cannot_be_parsed_needs_a_person() {
    for (path, text) in [
        ("package.json", "{\"name\": \"notes\","),
        ("Cargo.toml", "[package\nname = \"x\""),
        ("pyproject.toml", "[project]\ndependencies = \"requests\""),
    ] {
        let rule = person_rule(&[], none(), write(path, text)).await;
        assert_eq!(rule, Some(DEPENDENCY), "{path}");
    }
    // An edit that does not apply is as unreadable.
    let rule = person_rule(
        &[("package.json", r#"{"name": "notes"}"#)],
        none(),
        serde_json::json!({"path": "package.json", "edits": [
            {"old_text": "not in the file", "new_text": "x"}
        ]}),
    )
    .await;
    assert_eq!(rule, Some(DEPENDENCY));
}

#[tokio::test]
async fn cargo_toml_is_read_by_its_dependency_tables() {
    let before = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";
    let bumped = person_rule(
        &[("Cargo.toml", before)],
        none(),
        write(
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.2.0\"\n",
        ),
    )
    .await;
    assert_eq!(bumped, None);
    for table in [
        "[dependencies]\nserde = \"1\"\n",
        "[dev-dependencies]\ntempfile = \"3\"\n",
        "[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
        "[workspace.dependencies]\ntokio = \"1\"\n",
        "[patch.crates-io]\nserde = { path = \"../serde\" }\n",
    ] {
        let added = person_rule(
            &[("Cargo.toml", before)],
            none(),
            write("Cargo.toml", &format!("{before}{table}")),
        )
        .await;
        assert_eq!(added, Some(DEPENDENCY), "{table}");
    }
}

#[tokio::test]
async fn pyproject_toml_is_read_by_its_dependency_fields() {
    let before = "[project]\nname = \"app\"\nversion = \"1.0\"\n";
    let described = person_rule(
        &[("pyproject.toml", before)],
        none(),
        write(
            "pyproject.toml",
            "[project]\nname = \"app\"\nversion = \"1.0\"\ndescription = \"An app\"\n[tool.ruff]\nline-length = 100\n",
        ),
    )
    .await;
    assert_eq!(described, None);
    for addition in [
        "dependencies = [\"requests>=2.31,<3\"]\n",
        "[project.optional-dependencies]\ndocs = [\"sphinx\"]\n",
        "[dependency-groups]\ndev = [\"pytest\"]\n",
        "[tool.poetry.dependencies]\nflask = \"^3.0\"\n",
    ] {
        let added = person_rule(
            &[("pyproject.toml", before)],
            none(),
            write("pyproject.toml", &format!("{before}{addition}")),
        )
        .await;
        assert_eq!(added, Some(DEPENDENCY), "{addition}");
    }
}

#[tokio::test]
async fn lockfiles_and_other_manifests_still_need_a_person() {
    for path in [
        "package-lock.json",
        "Cargo.lock",
        "requirements.txt",
        "go.mod",
    ] {
        let rule = person_rule(&[], none(), write(path, "")).await;
        assert_eq!(rule, Some(DEPENDENCY), "{path}");
    }
}

fn express() -> serde_json::Value {
    serde_json::json!([{"ecosystem": "npm", "name": "express", "version": "^4.18"}])
}

#[tokio::test]
async fn an_allowed_package_needs_no_person() {
    let rule = person_rule(
        &[("package.json", r#"{"name": "app"}"#)],
        express(),
        write(
            "package.json",
            r#"{"name": "app", "dependencies": {"express": "^4.19.2"}}"#,
        ),
    )
    .await;
    assert_eq!(rule, None);
    let any_version = person_rule(
        &[("Cargo.toml", "[package]\nname = \"app\"\n")],
        serde_json::json!([{"ecosystem": "cargo", "name": "serde"}]),
        write(
            "Cargo.toml",
            "[package]\nname = \"app\"\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n",
        ),
    )
    .await;
    assert_eq!(any_version, None);
}

#[tokio::test]
async fn a_package_not_on_the_list_needs_a_person() {
    let rule = person_rule(
        &[("package.json", r#"{"name": "app"}"#)],
        express(),
        write(
            "package.json",
            r#"{"name": "app", "dependencies": {"express": "^4.19.2", "koa": "^2.15.0"}}"#,
        ),
    )
    .await;
    assert_eq!(rule, Some(DEPENDENCY));
    // Allowed at any version, a listed package does not let another in.
    let any_express = person_rule(
        &[("package.json", r#"{"name": "app"}"#)],
        serde_json::json!([{"ecosystem": "npm", "name": "express"}]),
        write(
            "package.json",
            r#"{"name": "app", "dependencies": {"koa": "^2.15.0"}}"#,
        ),
    )
    .await;
    assert_eq!(any_express, Some(DEPENDENCY));
}

#[tokio::test]
async fn an_allowed_package_outside_its_range_needs_a_person() {
    for version in [
        "^5.0.0",
        "^4.0.0",
        ">=4.18.0",
        "latest",
        "github:expressjs/express",
    ] {
        let rule = person_rule(
            &[("package.json", r#"{"name": "app"}"#)],
            express(),
            write(
                "package.json",
                &serde_json::json!({"name": "app", "dependencies": {"express": version}})
                    .to_string(),
            ),
        )
        .await;
        assert_eq!(rule, Some(DEPENDENCY), "{version}");
    }
}
