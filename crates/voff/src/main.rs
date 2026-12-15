mod bench;
mod credential;
mod logging;
mod model_catalog;
mod onboarding;
mod runtime;
mod theme;
mod tui;

use crate::model_catalog::ModelCatalog;
use crate::onboarding::{DeveloperRole, ProviderChoice, SetupDraft};
use crate::runtime::{
    AgentConfig, DelegationConfig, FormationAgentConfig, FormationConfig, NamedProviderConfig,
    ProviderConfig, RuntimeTeam,
};
use anyhow::{Context, Result};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::Arc,
};
use voff_core::{
    AgentId, AgentProfile, CanonicalEvent, CanonicalEventKind, EventId, FormationId, Session,
    SessionId, Task, TaskLimits, TaskStatus,
};
use voff_provider::{
    AnthropicProvider, LlamaCppProvider, LocalCliKind, LocalCliProvider, MockProvider, MockStep,
    OllamaProvider, OpenAiProvider,
};
use voff_provider::{ModelProvider, ResiliencePolicy, ResilientProvider};
use voff_storage::{Repository, SqliteRepository};
use voff_tools::ScopedWorkspace;

fn main() -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    // `voff bench` is its own command; anything else is a workspace.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|first| first == "bench")
    {
        let cli = bench::BenchCli::parse_from(std::env::args_os().skip(1));
        return runtime.block_on(bench::main(cli));
    }
    runtime.block_on(application(Cli::parse()))
}

#[derive(Debug, Parser)]
#[command(
    name = "voff",
    version,
    about = "Build and run terminal agent workflows"
)]
struct Cli {
    /// Load agents and workspace settings from a TOML file.
    #[arg(long, conflicts_with = "setup")]
    config: Option<PathBuf>,
    /// Start the setup flow over for the selected workspace.
    #[arg(long, conflicts_with = "config")]
    setup: bool,
    /// Workspace directory (defaults to the current directory).
    workspace: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    workspace: Option<PathBuf>,
    #[serde(default)]
    setup_prompts: onboarding::SetupPrompts,
    #[serde(default)]
    agent: Vec<FileAgent>,
    /// Read on its own by `load_workspace_models`; declared here so the
    /// file may carry it.
    #[serde(default)]
    #[allow(dead_code)]
    models: FileModels,
    /// Read on its own by `load_workspace_organization`.
    #[serde(default)]
    #[allow(dead_code)]
    organization: FileOrganization,
}

/// `[organization]`: how the team grows with the project.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct FileOrganization {
    /// Agents that may work at once, the team's and those voff creates.
    #[serde(default)]
    max_agents: Option<usize>,
}

#[derive(Deserialize, Default)]
struct OrganizationConfig {
    #[serde(default)]
    organization: FileOrganization,
}

/// The `[organization]` table of the workspace's configuration, if any.
fn load_workspace_organization(workspace: &Path) -> Result<FileOrganization> {
    let current = workspace.join(".voff/config.toml");
    let legacy = workspace.join("voff.toml");
    let path = if current.is_file() {
        current
    } else if legacy.is_file() {
        legacy
    } else {
        return Ok(FileOrganization::default());
    };
    let source = fs::read_to_string(&path)
        .with_context(|| format!("could not read config {}", path.display()))?;
    let parsed: OrganizationConfig = toml::from_str(&source)
        .with_context(|| format!("invalid organization in config {}", path.display()))?;
    anyhow::ensure!(
        parsed.organization.max_agents != Some(0),
        "[organization] max_agents must be at least 1"
    );
    Ok(parsed.organization)
}

/// `[models]`: model tiers and pinned roles. Each names an agent whose
/// provider and model serve it, so tiers map onto the providers and models
/// already configured.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct FileModels {
    #[serde(default)]
    strong: Option<String>,
    #[serde(default)]
    mid: Option<String>,
    #[serde(default)]
    small: Option<String>,
    /// Agent name or role → the agent whose model it always uses.
    #[serde(default)]
    pin: std::collections::BTreeMap<String, String>,
    /// A purpose (planning, implementation, review, sensitive_review,
    /// condense, status) → the tier it uses instead of its default.
    #[serde(default)]
    purpose: std::collections::BTreeMap<String, String>,
    /// Condense long sessions with a summary from the small tier as well;
    /// off unless set.
    #[serde(default)]
    condense_with_model: bool,
}

#[derive(Deserialize, Default)]
struct ModelsConfig {
    #[serde(default)]
    models: FileModels,
}

/// The `[models]` table of the workspace's configuration, if it has one.
fn load_workspace_models(workspace: &Path) -> Result<FileModels> {
    let current = workspace.join(".voff/config.toml");
    let legacy = workspace.join("voff.toml");
    let path = if current.is_file() {
        current
    } else if legacy.is_file() {
        legacy
    } else {
        return Ok(FileModels::default());
    };
    let source = fs::read_to_string(&path)
        .with_context(|| format!("could not read config {}", path.display()))?;
    let parsed: ModelsConfig = toml::from_str(&source)
        .with_context(|| format!("invalid models in config {}", path.display()))?;
    Ok(parsed.models)
}

/// Resolve `[models]` against the team: each tier and pin takes the named
/// agent's provider route and model.
fn model_routing(
    models: &FileModels,
    agents: &[voff_core::AgentProfile],
    default_provider: &str,
) -> Result<voff_engine::ModelRouting> {
    let route = |name: &str| -> Result<voff_engine::ModelRoute> {
        let agent = agents
            .iter()
            .find(|agent| agent.name == name)
            .with_context(|| format!("[models] names unknown agent {name:?}"))?;
        Ok(voff_engine::ModelRoute {
            provider: if agent.provider.trim().is_empty() {
                default_provider.to_owned()
            } else {
                agent.provider.clone()
            },
            model: agent.model.clone(),
        })
    };
    let mut routing = voff_engine::ModelRouting::default();
    for (tier, name) in [
        (voff_engine::ModelTier::Strong, &models.strong),
        (voff_engine::ModelTier::Mid, &models.mid),
        (voff_engine::ModelTier::Small, &models.small),
    ] {
        if let Some(name) = name {
            routing.tiers.insert(tier, route(name)?);
        }
    }
    for (role, name) in &models.pin {
        routing.pins.insert(role.clone(), route(name)?);
    }
    for (purpose, tier) in &models.purpose {
        use voff_engine::{CallPurpose, ModelTier};
        let purpose = match purpose.as_str() {
            "planning" => CallPurpose::Planning,
            "implementation" => CallPurpose::Implementation,
            "review" => CallPurpose::Review,
            "sensitive_review" => CallPurpose::SensitiveReview,
            "condense" => CallPurpose::Condense,
            "status" => CallPurpose::StatusSummary,
            other => anyhow::bail!("[models.purpose] names unknown purpose {other:?}"),
        };
        let tier = match tier.as_str() {
            "strong" => ModelTier::Strong,
            "mid" => ModelTier::Mid,
            "small" => ModelTier::Small,
            other => anyhow::bail!("[models.purpose] names unknown tier {other:?}"),
        };
        routing.purposes.insert(purpose, tier);
    }
    Ok(routing)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SetupPromptsConfig {
    setup_prompts: onboarding::SetupPrompts,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileAgent {
    #[serde(default)]
    base_url: Option<String>,
    name: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<voff_provider::ReasoningEffort>,
    #[serde(default, alias = "prompt")]
    system_prompt: String,
    #[serde(default)]
    reports_to: Option<String>,
    #[serde(default = "default_output_tokens")]
    max_output_tokens: u64,
    /// The model's context limit in tokens, for providers that do not
    /// report one; it comes before anything a provider reports.
    #[serde(default)]
    context_limit: Option<u64>,
}

#[derive(Serialize)]
struct GeneratedFileConfig {
    workspace: &'static str,
    setup_prompts: onboarding::SetupPrompts,
    agent: Vec<GeneratedFileAgent>,
}

#[derive(Serialize)]
struct GeneratedFileAgent {
    #[serde(skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<voff_provider::ReasoningEffort>,
    name: String,
    provider: String,
    model: String,
    #[serde(rename = "prompt")]
    system_prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reports_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_limit: Option<u64>,
}

#[derive(Clone)]
struct StartupState {
    scan_pending: bool,
    setup_prompts: onboarding::SetupPrompts,
    goal: Option<String>,
    popup_size: Option<(u16, u16)>,
}

const GENERATED_CONFIG_HEADER: &str = "# Generated by Voff's workspace team builder.\n";

fn default_output_tokens() -> u64 {
    voff_core::DEFAULT_MAX_OUTPUT_TOKENS
}

async fn application(cli: Cli) -> Result<()> {
    let explicit_config = cli.config.is_some();
    let auto_config = if explicit_config || cli.setup {
        None
    } else {
        let candidate = cli.workspace.clone().unwrap_or(std::env::current_dir()?);
        let candidate = requested_workspace(Some(candidate), None)?;
        let path = candidate.join(".voff/config.toml");
        if path.is_file() {
            Some(path)
        } else {
            // Keep loading existing workspace-root configs for compatibility.
            let legacy_path = candidate.join("voff.toml");
            legacy_path.is_file().then_some(legacy_path)
        }
    };
    let config_path = cli.config.as_ref().or(auto_config.as_ref());
    let (mut file_setup, config_workspace, mut setup_prompts) =
        if let Some(config_path) = config_path {
            let source = fs::read_to_string(config_path)
                .with_context(|| format!("could not read config {}", config_path.display()))?;
            let parsed: FileConfig = toml::from_str(&source)
                .with_context(|| format!("invalid TOML config {}", config_path.display()))?;
            let config_root = config_path
                .canonicalize()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf))
                .unwrap_or(std::env::current_dir()?);
            let configured_workspace = parsed.workspace.as_ref().map(|path| {
                if path.is_absolute() {
                    path.clone()
                } else {
                    config_root.join(path)
                }
            });
            let setup_prompts = parsed.setup_prompts.clone();
            (
                setup_from_file(parsed)?,
                configured_workspace,
                setup_prompts,
            )
        } else if cli.setup {
            let setup_workspace = requested_workspace(cli.workspace.clone(), None)?;
            (None, None, load_workspace_setup_prompts(&setup_workspace)?)
        } else {
            (None, None, onboarding::SetupPrompts::default())
        };
    let mut launch_directory = requested_workspace(cli.workspace, config_workspace)?;
    let _log_guard = logging::init(&launch_directory)?;
    if explicit_config {
        onboarding::show_splash()?;
    }
    let mut pending_startup = None;
    let mut startup_terminal_handoff = None;
    loop {
        let state_path = launch_directory.join(".voff/voff.db");
        let state_existed = state_path.exists();
        let repository = SqliteRepository::open(&state_path).await?;
        let saved = repository.setting("team").await?;
        let mut startup_notice = None;
        let mut startup = StartupState {
            scan_pending: false,
            setup_prompts: setup_prompts.clone(),
            goal: None,
            popup_size: None,
        };
        let saved_draft = if cli.setup {
            None
        } else {
            saved
                .as_deref()
                .map(|saved| {
                    serde_json::from_str::<SetupDraft>(saved)
                        .context("saved team is invalid; workspace database needs repair")
                })
                .transpose()?
        };
        let use_file_setup = explicit_config
            || (!cli.setup
                && pending_startup.is_none()
                && file_setup.is_some()
                && saved_draft.is_none());
        let draft = if use_file_setup {
            let Some(file_setup) = &file_setup else {
                unreachable!("file setup selected only when present")
            };
            let mut draft = file_setup.clone();
            draft.working_directory = launch_directory.clone();
            draft
        } else if let Some(draft) = saved_draft.as_ref() {
            draft.clone()
        } else if state_existed
            && !cli.setup
            && !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
        {
            let (draft, notice) =
                onboarding::scan_workspace(&launch_directory, None, ModelCatalog::default())?;
            startup_notice = Some(notice);
            draft
        } else {
            anyhow::ensure!(
                std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
                "team setup needs an interactive terminal; launch voff from a terminal"
            );
            let mut choice = if let Some(choice) = pending_startup.take() {
                choice
            } else {
                onboarding::startup_choice(&launch_directory)?
            };
            let Some(selected_workspace) = choice.workspace() else {
                return Ok(());
            };
            let selected_workspace = selected_workspace.canonicalize().with_context(|| {
                format!("workspace is unavailable: {}", selected_workspace.display())
            })?;
            anyhow::ensure!(
                selected_workspace.is_dir(),
                "selected workspace is not a directory"
            );
            if selected_workspace != launch_directory {
                drop(repository);
                launch_directory = selected_workspace;
                if !explicit_config && cli.setup {
                    setup_prompts = load_workspace_setup_prompts(&launch_directory)?;
                } else if !explicit_config {
                    (file_setup, setup_prompts) = load_workspace_setup_config(&launch_directory)?;
                }
                choice.set_workspace(launch_directory.clone());
                pending_startup = Some(choice);
                continue;
            }
            startup.popup_size = choice.popup_size();
            startup_terminal_handoff = choice.take_terminal_handoff();
            let (provider, model, api_token, goal) = match choice {
                onboarding::StartupChoice::Quit => return Ok(()),
                onboarding::StartupChoice::Scan {
                    provider,
                    model,
                    api_token,
                    ..
                } => (provider, model, api_token, None),
                onboarding::StartupChoice::Build {
                    provider,
                    model,
                    api_token,
                    description,
                    ..
                } => (provider, model, api_token, Some(description)),
            };
            startup.scan_pending = true;
            startup.goal = goal;
            let mut draft = onboarding::scan_placeholder(
                &launch_directory,
                saved_draft.as_ref(),
                ModelCatalog::default(),
            );
            if let Some(lead) = draft.developers.first_mut() {
                lead.provider = provider;
                lead.model = model;
                lead.api_token = api_token.unwrap_or_default();
            }
            draft
        };
        drop(repository);
        let Some(next_workspace) = run(
            draft,
            &state_path,
            startup_notice,
            startup,
            startup_terminal_handoff.take(),
        )
        .await?
        else {
            return Ok(());
        };
        launch_directory = next_workspace
            .canonicalize()
            .with_context(|| format!("workspace is unavailable: {}", next_workspace.display()))?;
        anyhow::ensure!(
            launch_directory.is_dir(),
            "selected workspace is not a directory"
        );
    }
}

fn requested_workspace(argument: Option<PathBuf>, configured: Option<PathBuf>) -> Result<PathBuf> {
    let requested = argument.or(configured).unwrap_or(std::env::current_dir()?);
    let workspace = requested
        .canonicalize()
        .with_context(|| format!("workspace not found: {}", requested.display()))?;
    anyhow::ensure!(
        workspace.is_dir(),
        "workspace is not a directory: {}",
        workspace.display()
    );
    Ok(workspace)
}

fn load_workspace_setup_config(
    workspace: &Path,
) -> Result<(Option<SetupDraft>, onboarding::SetupPrompts)> {
    let current = workspace.join(".voff/config.toml");
    let legacy = workspace.join("voff.toml");
    let path = if current.is_file() {
        current
    } else if legacy.is_file() {
        legacy
    } else {
        return Ok((None, onboarding::SetupPrompts::default()));
    };
    let source = fs::read_to_string(&path)
        .with_context(|| format!("could not read config {}", path.display()))?;
    let parsed: FileConfig = toml::from_str(&source)
        .with_context(|| format!("invalid TOML config {}", path.display()))?;
    let setup_prompts = parsed.setup_prompts.clone();
    Ok((setup_from_file(parsed)?, setup_prompts))
}

fn load_workspace_setup_prompts(workspace: &Path) -> Result<onboarding::SetupPrompts> {
    let current = workspace.join(".voff/config.toml");
    let legacy = workspace.join("voff.toml");
    let path = if current.is_file() {
        current
    } else if legacy.is_file() {
        legacy
    } else {
        return Ok(onboarding::SetupPrompts::default());
    };
    let source = fs::read_to_string(&path)
        .with_context(|| format!("could not read config {}", path.display()))?;
    let parsed: SetupPromptsConfig = toml::from_str(&source)
        .with_context(|| format!("invalid setup prompts in config {}", path.display()))?;
    Ok(parsed.setup_prompts)
}

fn setup_from_file(config: FileConfig) -> Result<Option<SetupDraft>> {
    if config.agent.is_empty() {
        return Ok(None);
    }
    let catalog = ModelCatalog::default();
    let fallback_provider = ProviderChoice::default_provider();
    let names = config
        .agent
        .iter()
        .map(|agent| agent.name.clone())
        .collect::<Vec<_>>();
    anyhow::ensure!(
        names
            .iter()
            .enumerate()
            .all(|(index, name)| !name.trim().is_empty() && !names[..index].contains(name)),
        "agent names must be non-empty and unique"
    );
    let developers = config
        .agent
        .into_iter()
        .enumerate()
        .map(|(index, agent)| {
            let provider = agent
                .provider
                .as_deref()
                .map(ProviderChoice::from_config_name)
                .transpose()
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("unknown provider for agent {}", agent.name))?
                .unwrap_or(fallback_provider);
            let role = if index == 0 {
                DeveloperRole::Lead
            } else {
                DeveloperRole::Custom
            };
            let reports_to = match agent.reports_to.as_deref() {
                Some(parent) => Some(names.iter().position(|name| name == parent).with_context(
                    || {
                        format!(
                            "unknown reports_to agent {parent:?} for agent {}",
                            agent.name
                        )
                    },
                )?),
                None if index > 0 => Some(0),
                None => None,
            };
            let model = agent
                .model
                .unwrap_or_else(|| catalog.first_model(provider.id()));
            Ok(onboarding::DeveloperDraft {
                base_url: agent
                    .base_url
                    .unwrap_or_else(onboarding::default_llama_base_url),
                name: agent.name,
                reasoning_effort: agent.reasoning_effort,
                role,
                reports_to,
                system_prompt: agent.system_prompt,
                provider,
                model,
                max_output_tokens: agent.max_output_tokens,
                api_token: String::new(),
                credential_reference: None,
                context_limit: agent.context_limit,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(SetupDraft {
        developers,
        working_directory: config.workspace.unwrap_or(std::env::current_dir()?),
    }))
}

async fn save_team(repository: &SqliteRepository, draft: &SetupDraft) -> Result<()> {
    let mut persisted = draft.clone();
    for developer in &mut persisted.developers {
        developer.api_token.clear();
    }
    repository
        .save_setting("team", &serde_json::to_string(&persisted)?)
        .await?;
    Ok(())
}

/// Write a default `.voff/policy.json` for the workspace's languages when it
/// has none, and say what happened. An existing policy is left unchanged.
fn default_policy_notice(workspace: &Path) -> String {
    match voff_engine::write_default_project_policy(workspace) {
        Ok(Some(path)) => {
            let suggested = voff_engine::ProjectPolicy::load(workspace)
                .map(|policy| policy.suggested_commands.len())
                .unwrap_or(0);
            if suggested > 0 {
                format!(
                    " Voff found {suggested} build or test commands for this project and listed them in {} as suggestions; none runs without review until you move it to allowed_commands.",
                    path.display()
                )
            } else {
                format!(
                    " Default project policy written to {}; edit it to change the checks and allowed commands.",
                    path.display()
                )
            }
        }
        Ok(None) => String::new(),
        Err(error) => format!(" Default project policy was not written: {error}."),
    }
}

fn save_workspace_team_config(
    draft: &SetupDraft,
    setup_prompts: &onboarding::SetupPrompts,
) -> Result<PathBuf> {
    anyhow::ensure!(
        draft.developers.iter().all(|agent| agent
            .reports_to
            .is_none_or(|parent| parent < draft.developers.len())),
        "agent has an invalid reporting target"
    );
    let directory = draft.working_directory.join(".voff");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => anyhow::ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "{} must be a real directory",
            directory.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&directory)
                .with_context(|| format!("could not create {}", directory.display()))?;
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not inspect {}", directory.display()));
        }
    }
    let path = directory.join("config.toml");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            anyhow::ensure!(
                !metadata.file_type().is_symlink(),
                "{} is a symlink; leaving it unchanged",
                path.display()
            );
            let existing = fs::read_to_string(&path)
                .with_context(|| format!("could not read existing {}", path.display()))?;
            anyhow::ensure!(
                existing.starts_with(GENERATED_CONFIG_HEADER),
                "{} already exists and was left unchanged",
                path.display()
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("could not inspect {}", path.display()));
        }
    }
    let config = GeneratedFileConfig {
        workspace: "..",
        setup_prompts: setup_prompts.clone(),
        agent: draft
            .developers
            .iter()
            .map(|developer| GeneratedFileAgent {
                base_url: (developer.provider == ProviderChoice::LlamaCpp)
                    .then(|| developer.base_url.clone()),
                reasoning_effort: developer.reasoning_effort,
                name: developer.name.clone(),
                provider: developer.provider.id().into(),
                model: developer.model.clone(),
                system_prompt: developer.system_prompt.clone(),
                reports_to: developer
                    .reports_to
                    .map(|parent| draft.developers[parent].name.clone()),
                context_limit: developer.context_limit,
            })
            .collect(),
    };
    let contents = format!(
        "{GENERATED_CONFIG_HEADER}\n{}",
        toml::to_string_pretty(&config).context("could not serialize generated team config")?
    );
    fs::write(&path, contents).with_context(|| format!("could not save {}", path.display()))?;
    Ok(path)
}

fn config_from_setup(setup: &SetupDraft) -> Result<RuntimeTeam> {
    let first = setup
        .developers
        .first()
        .context("the team must contain at least one developer")?;
    anyhow::ensure!(
        first.role == DeveloperRole::Lead,
        "guided setup requires the first developer to be the Team Lead"
    );
    anyhow::ensure!(
        setup
            .developers
            .iter()
            .skip(1)
            .all(|developer| developer.role != DeveloperRole::Lead),
        "guided setup permits exactly one Team Lead"
    );
    for (index, developer) in setup.developers.iter().enumerate() {
        anyhow::ensure!(
            !developer.name.trim().is_empty() && developer.name.len() <= 80,
            "agent names must contain 1–80 bytes"
        );
        anyhow::ensure!(
            setup
                .developers
                .iter()
                .take(index)
                .all(|other| other.name != developer.name),
            "agent names must be unique"
        );
        anyhow::ensure!(
            developer.reasoning_effort.is_none() || developer.provider == ProviderChoice::LlamaCpp,
            "reasoning_effort is currently supported only for llama.cpp agents"
        );
        anyhow::ensure!(
            developer.system_prompt.len() <= 16_000,
            "agent prompt cannot exceed 16,000 bytes"
        );
        anyhow::ensure!(
            developer.reports_to.is_none() == (index == 0),
            "only the Team Lead can be root"
        );
        let mut parent = developer.reports_to;
        for depth in 0..=4 {
            if let Some(parent_index) = parent {
                anyhow::ensure!(
                    parent_index < setup.developers.len() && parent_index != index && depth < 4,
                    "invalid or too-deep reporting chain"
                );
                parent = setup.developers[parent_index].reports_to;
            } else {
                break;
            }
        }
        anyhow::ensure!(
            parent.is_none(),
            "reporting chains must be acyclic and at most four levels deep"
        );
    }
    let has_specialists = setup
        .developers
        .iter()
        .any(|agent| agent.reports_to == Some(0));
    let first_tools = tools_for(first.role, true, has_specialists);
    let mut config = RuntimeTeam {
        workspace: runtime::WorkspaceConfig {
            root: setup.working_directory.clone(),
        },
        provider: provider_from_developer(first),
        agent: AgentConfig {
            name: first.name.clone(),
            role: first.role.config_role().into(),
            system_prompt: first.system_prompt.clone(),
            tools: first_tools,
            max_output_tokens: first.max_output_tokens,
        },
        context_limits: setup
            .developers
            .iter()
            .filter_map(|developer| {
                developer
                    .context_limit
                    .map(|tokens| (developer.model.clone(), tokens))
            })
            .collect(),
        ..RuntimeTeam::default()
    };
    if setup.developers.len() == 1 {
        return RuntimeTeam::validate(config).context("generated configuration is invalid");
    }

    let ids = (1..=setup.developers.len())
        .map(|index| format!("developer-{index}"))
        .collect::<Vec<_>>();
    config.providers = setup
        .developers
        .iter()
        .enumerate()
        .map(|(index, developer)| NamedProviderConfig {
            id: setup_provider_route(developer, index),
            config: provider_from_developer(developer),
        })
        .collect();
    config.provider = config.providers[0].config.clone();
    config.agents = setup
        .developers
        .iter()
        .enumerate()
        .map(|(index, developer)| FormationAgentConfig {
            id: ids[index].clone(),
            name: developer.name.clone(),
            role: developer.role.config_role().into(),
            system_prompt: developer.system_prompt.clone(),
            tools: tools_for(
                developer.role,
                index == 0,
                setup
                    .developers
                    .iter()
                    .any(|agent| agent.reports_to == Some(index)),
            ),
            provider: Some(setup_provider_route(developer, index)),
            model: Some(developer.model.clone()),
            max_output_tokens: developer.max_output_tokens,
            delegation: {
                let allowed_targets = setup
                    .developers
                    .iter()
                    .enumerate()
                    .filter(|(_, agent)| agent.reports_to == Some(index))
                    .map(|(child, _)| ids[child].clone())
                    .collect::<Vec<_>>();
                DelegationConfig {
                    max_children: u16::try_from(allowed_targets.len()).unwrap_or(u16::MAX),
                    allowed_targets,
                    max_depth: 4,
                }
            },
        })
        .collect();
    config.formation = Some(FormationConfig {
        name: format!("{}-agent team", setup.developers.len()),
        entry_agent: ids[0].clone(),
        max_parallel_tasks: setup.developers.len().min(4),
    });
    RuntimeTeam::validate(config).context("generated configuration is invalid")
}

fn setup_provider_route(developer: &onboarding::DeveloperDraft, index: usize) -> String {
    format!("{}-developer-{}", developer.provider.id(), index + 1)
}

fn provider_from_developer(developer: &onboarding::DeveloperDraft) -> ProviderConfig {
    let mut provider = provider_from_choice(developer.provider, &developer.model);
    if let ProviderConfig::LlamaCpp {
        reasoning_effort,
        base_url,
        ..
    } = &mut provider
    {
        *base_url = developer.base_url.clone();
        *reasoning_effort = developer.reasoning_effort;
    }
    if let ProviderConfig::Openai { api_key_env, .. }
    | ProviderConfig::Anthropic { api_key_env, .. } = &mut provider
    {
        // A replacement gets a fresh per-role credential reference.
        *api_key_env = if developer.api_token.trim().is_empty() {
            developer.credential_reference.clone().unwrap_or_else(|| {
                developer
                    .provider
                    .credential_env()
                    .unwrap_or_default()
                    .into()
            })
        } else {
            format!(
                "VOFF_{}_ROLE_{}",
                developer
                    .provider
                    .credential_env()
                    .unwrap_or("API_KEY")
                    .trim_end_matches("_API_KEY"),
                AgentId::new().to_string().to_uppercase()
            )
        };
    }
    provider
}

async fn store_setup_credentials(
    draft: &SetupDraft,
    config: &RuntimeTeam,
    repository: &SqliteRepository,
) -> Result<()> {
    for (index, developer) in draft.developers.iter().enumerate() {
        if !developer.provider.uses_api_key() || developer.api_token.trim().is_empty() {
            continue;
        }
        let configured = if draft.developers.len() == 1 {
            &config.provider
        } else {
            &config.providers[index].config
        };
        if let Some(reference) = provider_api_key_env(configured) {
            credential::store(
                reference,
                developer.api_token.trim(),
                repository,
                Arc::new(credential::OsKeychain),
            )
            .await?;
        }
    }
    Ok(())
}

fn setup_draft_for_team(config: &RuntimeTeam, agents: &[AgentProfile]) -> Option<SetupDraft> {
    let developers = agents
        .iter()
        .enumerate()
        .map(|(index, agent)| {
            let configured = provider_config(config, &agent.provider)?;
            let provider = match configured {
                ProviderConfig::LlamaCpp { .. } => ProviderChoice::LlamaCpp,
                ProviderConfig::Ollama { .. } => ProviderChoice::Ollama,
                ProviderConfig::Openai { .. } => ProviderChoice::OpenAi,
                ProviderConfig::Anthropic { .. } => ProviderChoice::ClaudeCloud,
                ProviderConfig::CodexCli { .. } => ProviderChoice::CodexCli,
                ProviderConfig::ClaudeCli { .. } => ProviderChoice::ClaudeCli,
                ProviderConfig::Mock => return None,
            };
            let role = [
                DeveloperRole::Lead,
                DeveloperRole::Backend,
                DeveloperRole::Frontend,
                DeveloperRole::Reviewer,
                DeveloperRole::Custom,
            ]
            .into_iter()
            .find(|role| role.config_role() == agent.role)?;
            Some(onboarding::DeveloperDraft {
                name: agent.name.clone(),
                base_url: match configured {
                    ProviderConfig::LlamaCpp { base_url, .. } => base_url.clone(),
                    _ => onboarding::default_llama_base_url(),
                },
                reasoning_effort: match configured {
                    ProviderConfig::LlamaCpp {
                        reasoning_effort, ..
                    } => *reasoning_effort,
                    _ => None,
                },
                role,
                reports_to: if index == 0 {
                    None
                } else {
                    agents
                        .iter()
                        .position(|candidate| candidate.allowed_targets.contains(&agent.name))
                        .or(Some(0))
                },
                system_prompt: agent.system_prompt.clone(),
                provider,
                model: agent.model.clone(),
                max_output_tokens: agent.max_output_tokens,
                api_token: String::new(),
                credential_reference: provider_api_key_env(configured).map(str::to_owned),
                context_limit: config.context_limits.get(&agent.model).copied(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(SetupDraft {
        developers,
        working_directory: config.workspace.root.clone(),
    })
}

fn provider_from_choice(provider: ProviderChoice, model: &str) -> ProviderConfig {
    match provider {
        ProviderChoice::LlamaCpp => ProviderConfig::LlamaCpp {
            reasoning_effort: None,
            base_url: "http://127.0.0.1:9931".into(),
            model: model.into(),
        },
        ProviderChoice::Ollama => ProviderConfig::Ollama {
            base_url: "http://127.0.0.1:11434".into(),
            model: model.into(),
        },
        ProviderChoice::OpenAi => ProviderConfig::Openai {
            model: model.into(),
            api_key_env: "OPENAI_API_KEY".into(),
        },
        ProviderChoice::ClaudeCloud => ProviderConfig::Anthropic {
            model: model.into(),
            api_key_env: "ANTHROPIC_API_KEY".into(),
        },
        ProviderChoice::CodexCli => ProviderConfig::CodexCli {
            model: model.into(),
        },
        ProviderChoice::ClaudeCli => ProviderConfig::ClaudeCli {
            model: model.into(),
        },
    }
}

fn tools_for(role: DeveloperRole, team_lead: bool, has_specialists: bool) -> Vec<String> {
    let mut tools = role.tools();
    if has_specialists {
        for tool in ["task.delegate", "review.request"] {
            if !tools.iter().any(|configured| configured == tool) {
                tools.push(tool.into());
            }
        }
    } else {
        tools.retain(|tool| !matches!(tool.as_str(), "task.delegate" | "review.request"));
    }
    if team_lead {
        for tool in ["file.patch", "process.test"] {
            if !tools.iter().any(|configured| configured == tool) {
                tools.push(tool.into());
            }
        }
    }
    tools
}

fn resumed_agent_id(
    name: &str,
    role: &str,
    agents: &[AgentProfile],
    tasks: &[voff_core::Task],
) -> Option<AgentId> {
    tasks.iter().find_map(|task| {
        agents
            .iter()
            .find(|agent| agent.id == task.owner && agent.name == name && agent.role == role)
            .map(|agent| agent.id)
    })
}

async fn run(
    mut draft: SetupDraft,
    state_path: &Path,
    mut startup_notice: Option<String>,
    mut startup: StartupState,
    mut startup_terminal_handoff: Option<onboarding::TerminalHandoff>,
) -> Result<Option<PathBuf>> {
    let repository = SqliteRepository::open(state_path).await?;
    let mut session = None;
    loop {
        let config = config_from_setup(&draft)?;
        store_setup_credentials(&draft, &config, &repository).await?;
        let developer_count = draft.developers.len();
        for (index, developer) in draft.developers.iter_mut().enumerate() {
            let route = if developer_count == 1 {
                &config.provider
            } else {
                &config.providers[index].config
            };
            developer.credential_reference = provider_api_key_env(route).map(str::to_owned);
            developer.api_token.clear();
        }
        save_team(&repository, &draft).await?;
        let session_startup = startup.clone();
        let outcome = run_session(
            config,
            state_path,
            session,
            startup_notice.take(),
            session_startup,
            startup_terminal_handoff.take(),
        )
        .await?;
        match outcome {
            Some((tui::TuiExit::Team(edited, notice), session_id)) => {
                draft = edited;
                session = Some(session_id);
                startup_notice = notice;
                let default_notice = if startup.scan_pending {
                    "Workspace scan completed."
                } else {
                    "Agent settings updated."
                };
                startup.scan_pending = false;
                let update_notice = startup_notice
                    .take()
                    .unwrap_or_else(|| default_notice.into());
                let config_notice = match save_workspace_team_config(&draft, &startup.setup_prompts)
                {
                    Ok(path) => {
                        format!("{update_notice} Team config saved to {}.", path.display())
                    }
                    Err(error) => {
                        format!("{update_notice} Team config was not saved: {error}.")
                    }
                };
                startup_notice = Some(format!(
                    "{config_notice}{}",
                    default_policy_notice(&draft.working_directory)
                ));
            }
            Some((tui::TuiExit::Workspace(workspace), _)) => return Ok(Some(workspace)),
            None => return Ok(None),
        }
    }
}
async fn run_session(
    config: RuntimeTeam,
    state_path: &Path,
    selected_session: Option<SessionId>,
    mut startup_notice: Option<String>,
    startup: StartupState,
    startup_terminal_handoff: Option<onboarding::TerminalHandoff>,
) -> Result<Option<(tui::TuiExit, SessionId)>> {
    let default_provider = default_provider_id(&config);
    let repo = Arc::new(SqliteRepository::open(state_path).await?);
    // Move provider keys an older version kept in the database to the
    // system keychain; whatever cannot be moved stays, and the user is told.
    let migration = credential::migrate(repo.as_ref(), Arc::new(credential::OsKeychain)).await?;
    for notice in [
        migration.notice(),
        isolation_notice(&voff_tools::network_isolation()),
    ]
    .into_iter()
    .flatten()
    {
        startup_notice = Some(match startup_notice {
            Some(earlier) => format!("{earlier}\n{notice}"),
            None => notice,
        });
    }
    let sessions = repo.sessions().await?;
    let session = if let Some(id) = selected_session {
        sessions
            .iter()
            .find(|session| session.id == id)
            .cloned()
            .context("edited session is missing")?
    } else if !sessions.is_empty() {
        newest_session_with_tasks(repo.as_ref(), &sessions)
            .await?
            .expect("non-empty checked")
    } else {
        let value = Session {
            id: SessionId::new(),
            formation_id: FormationId::new(),
            workspace: config.workspace.root.display().to_string(),
            created_at: chrono::Utc::now(),
        };
        repo.save_session(value.clone()).await?;
        value
    };
    let existing_agents = repo.agents().await?;
    let session_tasks = session_task_ids(repo.as_ref(), session.id).await?;
    let mut existing_tasks = repo
        .tasks_by_ids(&session_tasks.iter().copied().collect::<Vec<_>>())
        .await?;
    existing_tasks.sort_by_key(|task| std::cmp::Reverse(task.created_at));
    let mut agent_profiles = Vec::new();
    let mut agent_provider_kinds = HashMap::new();
    let owner = if let Some(formation) = &config.formation {
        let mut entry = None;
        let names = config
            .agents
            .iter()
            .map(|agent| (agent.id.as_str(), agent.name.as_str()))
            .collect::<HashMap<_, _>>();
        for configured in &config.agents {
            let provider_id = configured
                .provider
                .clone()
                .unwrap_or_else(|| default_provider.clone());
            let selected_provider = provider_config(&config, &provider_id)
                .with_context(|| format!("provider route {provider_id} is missing"))?;
            let profile = AgentProfile {
                id: resumed_agent_id(
                    &configured.name,
                    &configured.role,
                    &existing_agents,
                    &existing_tasks,
                )
                .unwrap_or_default(),
                name: configured.name.clone(),
                role: configured.role.clone(),
                provider: provider_id,
                model: configured
                    .model
                    .clone()
                    .unwrap_or_else(|| model_name(selected_provider)),
                system_prompt: configured.system_prompt.clone(),
                tools: configured.tools.clone(),
                max_output_tokens: configured.max_output_tokens,
                enabled: true,
                allowed_targets: configured
                    .delegation
                    .allowed_targets
                    .iter()
                    .filter_map(|id| names.get(id.as_str()).map(|name| (*name).to_owned()))
                    .collect(),
                delegation_limits: Some(voff_core::TaskLimits {
                    max_delegation_depth: configured.delegation.max_depth,
                    max_children: configured.delegation.max_children,
                    max_duration_seconds: config.runtime.default_timeout_seconds,
                }),
            };
            if configured.id == formation.entry_agent {
                entry = Some(profile.id);
            }
            agent_provider_kinds.insert(profile.id, provider_name(selected_provider).into());
            repo.save_agent(profile.clone()).await?;
            agent_profiles.push(profile);
        }
        entry.context("validated formation entry agent missing")?
    } else {
        let profile = AgentProfile {
            id: resumed_agent_id(
                &config.agent.name,
                &config.agent.role,
                &existing_agents,
                &existing_tasks,
            )
            .unwrap_or_default(),
            name: config.agent.name.clone(),
            role: config.agent.role.clone(),
            provider: default_provider.clone(),
            model: model_name(&config.provider),
            system_prompt: config.agent.system_prompt.clone(),
            tools: config.agent.tools.clone(),
            max_output_tokens: config.agent.max_output_tokens,
            enabled: true,
            allowed_targets: vec![],
            delegation_limits: None,
        };
        let id = profile.id;
        agent_provider_kinds.insert(profile.id, provider_name(&config.provider).into());
        repo.save_agent(profile.clone()).await?;
        agent_profiles.push(profile);
        id
    };
    agent_profiles.sort_by_key(|agent| agent.id != owner);
    // Turns cut off by the previous process run again from the start; this
    // runs before the startup scan task below is created Running.
    voff_engine::recover_interrupted_turns(repo.as_ref(), session.id).await?;
    let startup_task_id = if startup.scan_pending {
        let prompt = if startup.goal.is_some() {
            &startup.setup_prompts.build_from_description
        } else {
            &startup.setup_prompts.scan_workspace
        };
        let objective = startup.goal.as_ref().map_or_else(
            || prompt.clone(),
            |goal| format!("{prompt}\n\nRequested outcome:\n{goal}"),
        );
        let mut task = Task::root(
            owner,
            objective,
            vec!["Generate and save a useful workspace team from project evidence".into()],
            TaskLimits::default(),
        );
        task.transition(TaskStatus::Ready)?;
        task.transition(TaskStatus::Running)?;
        let task_id = task.id;
        repo.save_task(task).await?;
        repo.append_event(CanonicalEvent {
            id: EventId::new(),
            session_id: session.id,
            task_id: Some(task_id),
            created_at: chrono::Utc::now(),
            kind: CanonicalEventKind::TaskCreated,
        })
        .await?;
        Some(task_id)
    } else {
        None
    };
    let events = repo.events(session.id).await?;
    let task_ids = events
        .iter()
        .filter_map(|event| event.task_id)
        .collect::<HashSet<_>>();
    let scoped_ids = task_ids.iter().copied().collect::<Vec<_>>();
    let tasks = repo.tasks_by_ids(&scoped_ids).await?;
    let approvals = repo.approvals(session.id).await?;
    let artifacts = repo.artifacts_for_tasks(&scoped_ids).await?;
    let known_agents = repo
        .agents()
        .await?
        .into_iter()
        .map(|agent| (agent.id, agent))
        .collect();
    let credential_slots = credential_slots(&config, repo.as_ref()).await;
    let credential_target = provider_routes(&config)
        .into_iter()
        .find_map(|(_, configured)| {
            provider_api_key_env(configured).and_then(|api_key_env| {
                credential_slots
                    .get(api_key_env)
                    .cloned()
                    .map(|slot| (api_key_env.to_owned(), slot))
            })
        });
    let providers = provider_registry(&config, &credential_slots)?;
    let provider = Arc::clone(
        providers
            .get(&default_provider)
            .context("default provider route is missing")?,
    );
    let owner_model = agent_profiles
        .iter()
        .find(|a| a.id == owner)
        .map(|a| a.model.clone())
        .unwrap_or_else(|| model_name(&config.provider));
    let models = load_workspace_models(&config.workspace.root)?;
    let routing = model_routing(&models, &agent_profiles, &default_provider)?;
    let organization = load_workspace_organization(&config.workspace.root)?;
    let workspace_root = std::fs::canonicalize(&config.workspace.root).with_context(|| {
        format!(
            "working directory is unavailable: {}",
            config.workspace.root.display()
        )
    })?;
    let workspace = ScopedWorkspace::new(&workspace_root, 256 * 1024)?;
    let workspace_context = workspace.context_bundle(200, 64 * 1024)?;
    let team_setup = setup_draft_for_team(&config, &agent_profiles);
    let edited = tui::run_configured(tui::ConfiguredRun {
        startup_terminal_handoff,
        team_setup,
        startup_notice,
        startup_scan_pending: startup.scan_pending,
        startup_task_id,
        setup_prompts: startup.setup_prompts,
        startup_goal: startup.goal,
        startup_popup_size: startup.popup_size,
        automatic_review: config.runtime.automatic_review,
        repo,
        provider,
        providers,
        default_provider: default_provider.clone(),
        session: session.id,
        owner,
        model_name: owner_model,
        context_limits: config.context_limits.clone(),
        model_routing: routing,
        model_condense: models.condense_with_model,
        max_agents: organization
            .max_agents
            .unwrap_or(voff_engine::DEFAULT_MAX_AGENTS),
        system_prompt: config.agent.system_prompt,
        agent_profiles,
        known_agents,
        initial_tasks: tasks,
        initial_events: events,
        initial_approvals: approvals,
        initial_artifacts: artifacts,
        capacity: config.runtime.event_channel_capacity,
        workspace_context,
        workspace_root,
        max_parallel_tasks: config
            .formation
            .as_ref()
            .map_or(1, |f| f.max_parallel_tasks),
        model_catalog: ModelCatalog::default(),
        agent_provider_kinds,
        credential_target,
        team_lead: owner,
    })
    .await?;
    Ok(edited.map(|outcome| (outcome, session.id)))
}

/// A notice when agents' processes cannot be kept off the network here.
fn isolation_notice(isolation: &voff_tools::NetworkIsolation) -> Option<String> {
    match isolation {
        voff_tools::NetworkIsolation::Isolated(_) => None,
        voff_tools::NetworkIsolation::Unavailable(why) => Some(format!(
            "Agents' commands run with network access: {why}. Commands that look like network access still need your approval."
        )),
    }
}

async fn session_task_ids<R: Repository>(
    repo: &R,
    session: SessionId,
) -> Result<HashSet<voff_core::TaskId>> {
    Ok(repo
        .events(session)
        .await?
        .into_iter()
        .filter_map(|event| event.task_id)
        .collect())
}

async fn newest_session_with_tasks<R: Repository>(
    repo: &R,
    sessions: &[Session],
) -> Result<Option<Session>> {
    let mut newest_first = sessions.iter().collect::<Vec<_>>();
    newest_first.sort_by_key(|session| std::cmp::Reverse(session.created_at));
    for session in &newest_first {
        if !session_task_ids(repo, session.id).await?.is_empty() {
            return Ok(Some((*session).clone()));
        }
    }
    Ok(newest_first.first().map(|session| (**session).clone()))
}
fn provider_routes(config: &RuntimeTeam) -> Vec<(&str, &ProviderConfig)> {
    if config.providers.is_empty() {
        vec![(provider_name(&config.provider), &config.provider)]
    } else {
        config
            .providers
            .iter()
            .map(|provider| (provider.id.as_str(), &provider.config))
            .collect()
    }
}

fn default_provider_id(config: &RuntimeTeam) -> String {
    config
        .providers
        .first()
        .map_or_else(|| provider_name(&config.provider).into(), |p| p.id.clone())
}

fn provider_config<'a>(config: &'a RuntimeTeam, id: &str) -> Option<&'a ProviderConfig> {
    provider_routes(config)
        .into_iter()
        .find_map(|(candidate, provider)| (candidate == id).then_some(provider))
}

async fn credential_slots(
    config: &RuntimeTeam,
    repository: &SqliteRepository,
) -> HashMap<String, credential::CredentialSlot> {
    let mut slots = HashMap::new();
    for (_, configured) in provider_routes(config) {
        if let Some(api_key_env) = provider_api_key_env(configured)
            && !slots.contains_key(api_key_env)
        {
            let secret =
                credential::resolve(api_key_env, repository, Arc::new(credential::OsKeychain))
                    .await
                    .ok();
            slots.insert(
                api_key_env.to_owned(),
                credential::CredentialSlot::new(secret),
            );
        }
    }
    slots
}

fn provider_registry(
    config: &RuntimeTeam,
    credential_slots: &HashMap<String, credential::CredentialSlot>,
) -> Result<HashMap<String, Arc<dyn ModelProvider>>> {
    provider_routes(config)
        .into_iter()
        .map(|(id, configured)| {
            Ok((
                id.to_owned(),
                provider(configured, credential_slots, &config.workspace.root)?,
            ))
        })
        .collect()
}

fn provider_api_key_env(value: &ProviderConfig) -> Option<&str> {
    match value {
        ProviderConfig::Openai { api_key_env, .. }
        | ProviderConfig::Anthropic { api_key_env, .. } => Some(api_key_env),
        ProviderConfig::Mock
        | ProviderConfig::LlamaCpp { .. }
        | ProviderConfig::Ollama { .. }
        | ProviderConfig::CodexCli { .. }
        | ProviderConfig::ClaudeCli { .. } => None,
    }
}

fn provider_name(value: &ProviderConfig) -> &'static str {
    match value {
        ProviderConfig::Mock => "mock",
        ProviderConfig::LlamaCpp { .. } => "llamacpp",
        ProviderConfig::Ollama { .. } => "ollama",
        ProviderConfig::Openai { .. } => "openai",
        ProviderConfig::Anthropic { .. } => "anthropic",
        ProviderConfig::CodexCli { .. } => "codex_cli",
        ProviderConfig::ClaudeCli { .. } => "claude_cli",
    }
}
fn model_name(value: &ProviderConfig) -> String {
    match value {
        ProviderConfig::Mock => "mock-v1".into(),
        ProviderConfig::LlamaCpp { model, .. } => model.clone(),
        ProviderConfig::Ollama { model, .. } => model.clone(),
        ProviderConfig::Openai { model, .. } => model.clone(),
        ProviderConfig::Anthropic { model, .. } => model.clone(),
        ProviderConfig::CodexCli { model } | ProviderConfig::ClaudeCli { model } => model.clone(),
    }
}
fn provider(
    value: &ProviderConfig,
    credential_slots: &HashMap<String, credential::CredentialSlot>,
    workspace: &Path,
) -> Result<Arc<dyn ModelProvider>> {
    let inner: Arc<dyn ModelProvider> = match value {
        ProviderConfig::Mock => Arc::new(MockProvider::new(vec![
            MockStep::Event(voff_provider::ProviderEvent::TextDelta(
                "configured mock response".into(),
            )),
            MockStep::Event(voff_provider::ProviderEvent::Usage(voff_provider::Usage {
                input_tokens: 4,
                output_tokens: 3,
                ..voff_provider::Usage::default()
            })),
            MockStep::Event(voff_provider::ProviderEvent::Completed),
        ])),
        ProviderConfig::LlamaCpp {
            base_url,
            reasoning_effort,
            ..
        } => Arc::new(
            LlamaCppProvider::new(base_url.clone())?.with_reasoning_effort(*reasoning_effort),
        ),
        ProviderConfig::Ollama { base_url, .. } => Arc::new(OllamaProvider::new(base_url.clone())?),
        ProviderConfig::Openai { api_key_env, .. } => {
            let slot = credential_slots
                .get(api_key_env)
                .cloned()
                .unwrap_or_default();
            Arc::new(OpenAiProvider::new_deferred(
                "https://api.openai.com",
                Arc::new(move || slot.get()),
            )?)
        }
        ProviderConfig::Anthropic { api_key_env, .. } => {
            let slot = credential_slots
                .get(api_key_env)
                .cloned()
                .unwrap_or_default();
            Arc::new(AnthropicProvider::new_deferred(
                "https://api.anthropic.com",
                Arc::new(move || slot.get()),
            )?)
        }
        ProviderConfig::CodexCli { .. } => {
            Arc::new(LocalCliProvider::new(LocalCliKind::Codex, workspace)?)
        }
        ProviderConfig::ClaudeCli { .. } => {
            Arc::new(LocalCliProvider::new(LocalCliKind::Claude, workspace)?)
        }
    };
    Ok(Arc::new(ResilientProvider::new(
        inner,
        ResiliencePolicy::default(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_network_isolation_is_said_at_start() {
        let notice = isolation_notice(&voff_tools::NetworkIsolation::Unavailable(
            "no bwrap".into(),
        ))
        .unwrap();
        assert!(notice.contains("network access") && notice.contains("no bwrap"));
        assert!(notice.contains("still need your approval"));
        assert_eq!(
            isolation_notice(&voff_tools::NetworkIsolation::Isolated("sandbox-exec")),
            None
        );
    }

    fn draft() -> SetupDraft {
        SetupDraft {
            developers: vec![
                onboarding::DeveloperDraft::new(
                    "Team Lead",
                    DeveloperRole::Lead,
                    ProviderChoice::CodexCli,
                    "default",
                    32_768,
                ),
                onboarding::DeveloperDraft::new(
                    "Backend Agent",
                    DeveloperRole::Backend,
                    ProviderChoice::ClaudeCli,
                    "default",
                    16_384,
                ),
            ],
            working_directory: std::env::current_dir().unwrap(),
        }
    }

    #[test]
    fn setup_flag_accepts_a_workspace_path() {
        let cli = Cli::try_parse_from(["voff", "--setup", "/tmp/project"]).unwrap();
        assert!(cli.setup);
        assert_eq!(cli.workspace.as_deref(), Some(Path::new("/tmp/project")));
    }

    #[test]
    fn setup_flag_cannot_be_combined_with_an_explicit_config() {
        assert!(Cli::try_parse_from(["voff", "--setup", "--config", "team.toml"]).is_err());
    }

    #[test]
    fn generated_team_lead_can_handle_small_work_without_delegating() {
        let tools = tools_for(DeveloperRole::Lead, true, true);
        for required in [
            "file.patch",
            "process.test",
            "task.delegate",
            "review.request",
        ] {
            assert!(
                tools.iter().any(|tool| tool == required),
                "missing {required}"
            );
        }
    }

    /// The profiles a run builds for the configured agents, as far as
    /// routing reads them: name, provider route and model.
    fn agent_profiles_for_test(config: &RuntimeTeam) -> Vec<voff_core::AgentProfile> {
        config
            .agents
            .iter()
            .map(|configured| voff_core::AgentProfile {
                id: voff_core::AgentId::new(),
                name: configured.name.clone(),
                role: configured.role.clone(),
                provider: configured.provider.clone().unwrap_or_default(),
                model: configured.model.clone().unwrap_or_default(),
                system_prompt: String::new(),
                tools: configured.tools.clone(),
                max_output_tokens: configured.max_output_tokens,
                enabled: true,
                allowed_targets: vec![],
                delegation_limits: None,
            })
            .collect()
    }

    /// Phase 4 (B1): a team the Phase 3 onboarding wrote (generated with
    /// the phase-3-done code) still loads as the same team: the same
    /// names, roles, tools and reporting lines.
    #[test]
    fn a_phase3_team_configuration_loads_unchanged() {
        let file: FileConfig =
            toml::from_str(include_str!("../tests/fixtures/phase3-team.toml")).unwrap();
        let setup = setup_from_file(file).unwrap().unwrap();
        let config = config_from_setup(&setup).unwrap();
        let agents = agent_profiles_for_test(&config);
        let summary = agents
            .iter()
            .map(|agent| {
                format!(
                    "{} | {} | {}",
                    agent.name,
                    agent.role,
                    agent.tools.join(",")
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            [
                "Team Lead | team_lead | file.read,search.text,task.delegate,review.request,file.patch,process.test",
                "Backend Agent | custom_agent | file.read,search.text,file.patch,process.test",
                "Frontend Agent | custom_agent | file.read,search.text,file.patch,process.test",
            ]
        );
        let lead = config.agents.first().unwrap();
        assert_eq!(lead.delegation.allowed_targets.len(), 2);
        assert_eq!(lead.delegation.max_children, 2);
        // Nothing in it routes models; every agent keeps its own.
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir_all(workspace.path().join(".voff")).unwrap();
        fs::write(
            workspace.path().join(".voff/config.toml"),
            include_str!("../tests/fixtures/phase3-team.toml"),
        )
        .unwrap();
        let models = load_workspace_models(workspace.path()).unwrap();
        assert!(
            model_routing(&models, &agents, "default")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn suggested_commands_are_announced_as_waiting_for_a_person() {
        let workspace = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("Makefile"), "test:\n\t./run-tests\n").unwrap();
        let notice = default_policy_notice(workspace.path());
        assert!(
            notice.contains("found 1 build or test commands")
                && notice.contains("until you move it to allowed_commands"),
            "{notice}"
        );
    }

    #[test]
    fn condensing_with_a_model_is_off_unless_set() {
        let off = toml::from_str::<ModelsConfig>("[models]\nsmall = 'Api'\n")
            .unwrap()
            .models;
        assert!(!off.condense_with_model);
        assert!(!ModelsConfig::default().models.condense_with_model);
        let on = toml::from_str::<ModelsConfig>("[models]\ncondense_with_model = true\n")
            .unwrap()
            .models;
        assert!(on.condense_with_model);
    }

    #[test]
    fn a_purpose_can_be_moved_to_another_tier() {
        let file: FileConfig = toml::from_str(
            "[[agent]]\nname = 'Lead'\nprovider = 'anthropic'\nmodel = 'big'\n\
             [[agent]]\nname = 'Api'\nprovider = 'openai'\nmodel = 'medium'\n\
             [models]\nstrong = 'Lead'\nmid = 'Api'\n[models.purpose]\nplanning = 'mid'\n",
        )
        .unwrap();
        let models = file.models.clone();
        let setup = setup_from_file(file).unwrap().unwrap();
        let agents = agent_profiles_for_test(&config_from_setup(&setup).unwrap());
        let routing = model_routing(&models, &agents, "default").unwrap();
        assert_eq!(
            routing.tier_for(voff_engine::CallPurpose::Planning),
            voff_engine::ModelTier::Mid
        );
        assert_eq!(
            routing.tier_for(voff_engine::CallPurpose::Review),
            voff_engine::ModelTier::Mid
        );
        for wrong in [
            "[models.purpose]\nplanning = 'huge'\n",
            "[models.purpose]\ndreaming = 'mid'\n",
        ] {
            let models = toml::from_str::<ModelsConfig>(wrong).unwrap().models;
            assert!(
                model_routing(&models, &agents, "default").is_err(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn the_limit_of_agents_at_work_is_configured() {
        let workspace = tempfile::tempdir().unwrap();
        assert_eq!(
            load_workspace_organization(workspace.path()).unwrap(),
            FileOrganization::default()
        );
        fs::create_dir_all(workspace.path().join(".voff")).unwrap();
        let config = workspace.path().join(".voff/config.toml");
        fs::write(
            &config,
            "[[agent]]\nname = 'Lead'\n[organization]\nmax_agents = 3\n",
        )
        .unwrap();
        assert_eq!(
            load_workspace_organization(workspace.path())
                .unwrap()
                .max_agents,
            Some(3)
        );
        // The whole file still loads as a team configuration.
        assert!(toml::from_str::<FileConfig>(&fs::read_to_string(&config).unwrap()).is_ok());
        fs::write(&config, "[organization]\nmax_agents = 0\n").unwrap();
        assert!(load_workspace_organization(workspace.path()).is_err());
    }

    #[test]
    fn model_tiers_map_onto_the_configured_agents() {
        let file: FileConfig = toml::from_str(
            "[[agent]]\nname = 'Lead'\nprovider = 'anthropic'\nmodel = 'big'\n\
             [[agent]]\nname = 'Api'\nprovider = 'openai'\nmodel = 'medium'\n\
             [models]\nstrong = 'Lead'\nmid = 'Api'\n[models.pin]\nreviewer = 'Api'\n",
        )
        .unwrap();
        let models = file.models.clone();
        let setup = setup_from_file(file).unwrap().unwrap();
        let config = config_from_setup(&setup).unwrap();
        let agents = agent_profiles_for_test(&config);
        let routing = model_routing(&models, &agents, "default").unwrap();
        let lead = agents.iter().find(|a| a.name == "Lead").unwrap();
        let api = agents.iter().find(|a| a.name == "Api").unwrap();
        assert_eq!(
            routing.tiers[&voff_engine::ModelTier::Strong],
            voff_engine::ModelRoute {
                provider: lead.provider.clone(),
                model: "big".into()
            }
        );
        assert_eq!(routing.tiers[&voff_engine::ModelTier::Mid].model, "medium");
        assert_eq!(
            routing.tiers[&voff_engine::ModelTier::Mid].provider,
            api.provider
        );
        assert!(!routing.tiers.contains_key(&voff_engine::ModelTier::Small));
        assert_eq!(routing.pins["reviewer"].model, "medium");
        // An unknown agent is a configuration error, not a silent default.
        let unknown = FileModels {
            small: Some("Nobody".into()),
            ..FileModels::default()
        };
        assert!(model_routing(&unknown, &agents, "default").is_err());
        // Without [models], nothing is routed.
        assert!(
            model_routing(&FileModels::default(), &agents, "default")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_configured_context_limit_reaches_the_runtime_team() {
        let file: FileConfig = toml::from_str(
            "[[agent]]\nname = 'Lead'\nprovider = 'openai'\nmodel = 'gpt-5'\ncontext_limit = 128000\n",
        )
        .unwrap();
        let setup = setup_from_file(file).unwrap().unwrap();
        assert_eq!(setup.developers[0].context_limit, Some(128_000));
        let config = config_from_setup(&setup).unwrap();
        assert_eq!(config.context_limits.get("gpt-5"), Some(&128_000));
        // It survives the saved team draft.
        let reopened: SetupDraft =
            serde_json::from_str(&serde_json::to_string(&setup).unwrap()).unwrap();
        assert_eq!(reopened.developers[0].context_limit, Some(128_000));
    }

    #[test]
    fn llama_cpp_config_routes_without_credentials() {
        let file: FileConfig =
            toml::from_str("[[agent]]\nname = 'Lead'\nprovider = 'llamacpp'\nmodel = 'local'\n")
                .unwrap();
        let setup = setup_from_file(file).unwrap().unwrap();
        let config = config_from_setup(&setup).unwrap();
        assert!(
            matches!(&config.provider, ProviderConfig::LlamaCpp { base_url, model, .. } if base_url == "http://127.0.0.1:9931" && model == "local")
        );
        assert_eq!(provider_name(&config.provider), "llamacpp");
        assert_eq!(provider_api_key_env(&config.provider), None);
        let serialized = serde_json::to_string(&setup).unwrap();
        let reopened: SetupDraft = serde_json::from_str(&serialized).unwrap();
        assert_eq!(reopened.developers[0].provider, ProviderChoice::LlamaCpp);
        assert_eq!(reopened.developers[0].model, "local");
    }

    #[test]
    fn llama_cpp_reasoning_is_validated_routed_and_preserved() {
        let file: FileConfig = toml::from_str("[[agent]]\nname = 'Lead'\nprovider = 'llamacpp'\nmodel = 'cached-model'\nreasoning_effort = 'high'\n").unwrap();
        let mut setup = setup_from_file(file).unwrap().unwrap();
        let config = config_from_setup(&setup).unwrap();
        assert!(matches!(
            &config.provider,
            ProviderConfig::LlamaCpp {
                reasoning_effort: Some(voff_provider::ReasoningEffort::High),
                ..
            }
        ));
        let serialized = serde_json::to_string(&setup).unwrap();
        let restored: SetupDraft = serde_json::from_str(&serialized).unwrap();
        assert_eq!(
            restored.developers[0].reasoning_effort,
            Some(voff_provider::ReasoningEffort::High)
        );
        let directory = tempfile::tempdir().unwrap();
        setup.working_directory = directory.path().to_path_buf();
        let path =
            save_workspace_team_config(&setup, &onboarding::SetupPrompts::default()).unwrap();
        let generated: FileConfig = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(
            generated.agent[0].reasoning_effort,
            Some(voff_provider::ReasoningEffort::High)
        );
        let invalid = "[[agent]]\nname = 'Lead'\nreasoning_effort = 'typo'\n";
        assert!(toml::from_str::<FileConfig>(invalid).is_err());
        let mut unsupported = setup;
        unsupported.developers[0].provider = ProviderChoice::Ollama;
        assert!(config_from_setup(&unsupported).is_err());
    }

    #[test]
    fn onboarding_writes_a_default_policy_once() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("Cargo.toml"), "[package]\n").unwrap();
        let notice = default_policy_notice(directory.path());
        assert!(
            notice.contains("Default project policy written"),
            "{notice}"
        );
        let path = directory.path().join(voff_engine::PROJECT_POLICY_PATH);
        let policy = voff_engine::ProjectPolicy::load(directory.path()).unwrap();
        assert!(policy.allows_command(&["cargo".into(), "check".into()]));
        fs::write(&path, "{\"max_patch_lines\": 9}").unwrap();
        assert_eq!(default_policy_notice(directory.path()), "");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"max_patch_lines\": 9}"
        );
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(default_policy_notice(empty.path()), "");
        assert!(!empty.path().join(".voff").exists());
    }

    #[test]
    fn llama_cpp_custom_endpoint_survives_config_roundtrip() {
        let file: FileConfig = toml::from_str(
            "[[agent]]\nname = 'Lead'\nprovider = 'llamacpp'\nmodel = 'remote-model'\nbase_url = 'https://example.com/llama/v1'\n",
        ).unwrap();
        let mut setup = setup_from_file(file).unwrap().unwrap();
        let team = config_from_setup(&setup).unwrap();
        assert!(
            matches!(&team.provider, ProviderConfig::LlamaCpp { base_url, .. } if base_url == "https://example.com/llama/v1")
        );
        let restored: SetupDraft =
            serde_json::from_str(&serde_json::to_string(&setup).unwrap()).unwrap();
        assert_eq!(
            restored.developers[0].base_url,
            setup.developers[0].base_url
        );
        let directory = tempfile::tempdir().unwrap();
        setup.working_directory = directory.path().to_path_buf();
        let path =
            save_workspace_team_config(&setup, &onboarding::SetupPrompts::default()).unwrap();
        let saved: FileConfig = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(
            saved.agent[0].base_url.as_deref(),
            Some("https://example.com/llama/v1")
        );
    }

    #[test]
    fn llama_cpp_agents_keep_independent_reasoning_levels() {
        let mut setup = draft();
        setup.developers[1].reports_to = Some(0);
        for (developer, effort) in setup.developers.iter_mut().zip([
            voff_provider::ReasoningEffort::Low,
            voff_provider::ReasoningEffort::High,
        ]) {
            developer.provider = ProviderChoice::LlamaCpp;
            developer.reasoning_effort = Some(effort);
        }
        let config = config_from_setup(&setup).unwrap();
        assert!(matches!(
            &config.providers[0].config,
            ProviderConfig::LlamaCpp {
                reasoning_effort: Some(voff_provider::ReasoningEffort::Low),
                ..
            }
        ));
        assert!(matches!(
            &config.providers[1].config,
            ProviderConfig::LlamaCpp {
                reasoning_effort: Some(voff_provider::ReasoningEffort::High),
                ..
            }
        ));
    }

    #[test]
    fn setup_mode_loads_custom_setup_prompts_without_reusing_saved_agents() {
        let workspace = tempfile::tempdir().unwrap();
        let config_dir = workspace.path().join(".voff");
        fs::create_dir(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            "[[agent]]\nname = 'Old Lead'\nprovider = 'invalid'\n\
             [setup_prompts]\nscan_workspace = 'custom scan'\n\
             build_from_description = 'custom build'\n",
        )
        .unwrap();

        let prompts = load_workspace_setup_prompts(workspace.path()).unwrap();

        assert_eq!(prompts.scan_workspace, "custom scan");
        assert_eq!(prompts.build_from_description, "custom build");
    }

    #[test]
    fn setup_mode_rejects_malformed_setup_prompts() {
        let workspace = tempfile::tempdir().unwrap();
        let config_dir = workspace.path().join(".voff");
        fs::create_dir(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            "[setup_prompts]\nscan_workspace = 42\n",
        )
        .unwrap();

        assert!(load_workspace_setup_prompts(workspace.path()).is_err());
    }

    #[test]
    fn generated_team_has_explicit_delegation_and_per_role_limits() {
        let mut setup = draft();
        setup.developers[1].reports_to = Some(0);
        setup.developers[1].system_prompt = "Custom backend contract\nReturn test evidence.".into();
        let config = config_from_setup(&setup).unwrap();
        assert_eq!(config.agents.len(), 2);
        assert_eq!(config.agents[0].max_output_tokens, 32_768);
        assert_eq!(config.agents[1].max_output_tokens, 16_384);
        assert_eq!(
            config.agents[0].delegation.allowed_targets,
            vec!["developer-2"],
        );
        assert!(config.agents[1].delegation.allowed_targets.is_empty());
        assert_eq!(
            config.agents[1].system_prompt,
            "Custom backend contract\nReturn test evidence."
        );
    }

    #[test]
    fn empty_agent_prompt_is_allowed_for_generated_setup() {
        let mut setup = draft();
        setup.developers[1].reports_to = Some(0);
        setup.developers[1].system_prompt.clear();
        let config = config_from_setup(&setup).unwrap();
        assert!(config.agents[1].system_prompt.is_empty());
    }

    #[test]
    fn reporting_tree_routes_only_direct_reports_and_rejects_cycles() {
        let mut setup = draft();
        setup.developers[1].reports_to = Some(0);
        let mut child = onboarding::DeveloperDraft::new(
            "Backend Helper",
            DeveloperRole::Custom,
            ProviderChoice::CodexCli,
            "default",
            4096,
        );
        child.reports_to = Some(1);
        setup.developers.push(child);
        let config = config_from_setup(&setup).unwrap();
        assert_eq!(config.agents[0].delegation.allowed_targets, ["developer-2"]);
        assert_eq!(config.agents[1].delegation.allowed_targets, ["developer-3"]);
        assert!(config.agents[1].tools.contains(&"task.delegate".into()));
        assert!(config.agents[2].delegation.allowed_targets.is_empty());
        setup.developers[1].reports_to = Some(2);
        assert!(config_from_setup(&setup).is_err());
    }

    #[tokio::test]
    async fn team_persists_without_cloud_token() {
        let repo = SqliteRepository::open_in_memory().await.unwrap();
        let mut team = draft();
        team.developers[0].provider = ProviderChoice::OpenAi;
        team.developers[0].api_token = "test-secret".into();
        save_team(&repo, &team).await.unwrap();
        let saved = repo.setting("team").await.unwrap().unwrap();
        assert!(!saved.contains("test-secret"));
        let decoded: SetupDraft = serde_json::from_str(&saved).unwrap();
        assert!(decoded.developers[0].api_token.is_empty());
        assert_eq!(
            decoded.developers[0].system_prompt,
            team.developers[0].system_prompt
        );
    }
}
