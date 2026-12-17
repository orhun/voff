//! Phase 2 B1: every delegated item runs in its own git worktree.
mod common;
use common::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use voff_core::*;
use voff_storage::Repository;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A repository with one committed file.
fn repository(dir: &Path) {
    std::fs::write(dir.join("README.md"), "project\n").unwrap();
    git(dir, &["init", "--quiet"]);
    git(dir, &["add", "--all"]);
    git(dir, &["commit", "--quiet", "-m", "start"]);
}

fn worktree(root: &Path, item: TaskId) -> PathBuf {
    root.join(".voff/worktrees").join(item.to_string())
}

fn worktree_options() -> Options {
    Options {
        worktrees: true,
        ..Options::default()
    }
}

/// Files under `dir` in a worktree, relative to it.
fn files_under(root: &Path, dir: &str) -> Vec<String> {
    std::fs::read_dir(root.join(dir))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| format!("{dir}/{}", entry.file_name().to_string_lossy()))
                .collect()
        })
        .unwrap_or_default()
}

fn pending_delivery(approvals: &[Approval]) -> Option<&Approval> {
    approvals
        .iter()
        .find(|a| a.action == "workspace.deliver" && a.decision == ApprovalDecision::Pending)
}

/// Two parallel items never see each other's files: each works in its own
/// worktree, branched before either merged. Verified items merge cleanly
/// into the integration branch, the integration item sees both, and
/// nothing reaches the user's branch until a person approves the delivery,
/// which never merges over their uncommitted changes.
#[tokio::test]
async fn parallel_items_work_apart_and_reach_the_user_only_by_approval() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let root_dir = Arc::new(std::sync::OnceLock::<PathBuf>::new());
    let script = {
        let seen = seen.clone();
        let root_dir = root_dir.clone();
        move |c: &Call<'_>| {
            if c.kind == Kind::Work && c.agent != "Lead" {
                let tree = worktree(root_dir.get().unwrap(), c.task.id);
                let mut files = files_under(&tree, "api");
                files.extend(files_under(&tree, "ui"));
                seen.lock().unwrap().push((c.agent.to_owned(), files));
            }
            None
        }
    };
    let f = fixture(worktree_options(), script).await;
    let root = f.dir.path().canonicalize().unwrap();
    root_dir.set(root.clone()).unwrap();
    repository(&root);
    // An uncommitted change of the user's own.
    std::fs::write(root.join("README.md"), "project\nmy local edit\n").unwrap();

    let task = f.start("build api and ui").await;
    f.drive(task.id).await;
    wait_for_delivery(&f).await;

    // Each item only ever saw its own files.
    let seen = seen.lock().unwrap().clone();
    for (agent, files) in &seen {
        match agent.as_str() {
            "Api" => assert!(files.iter().all(|f| f.starts_with("api/")), "{seen:?}"),
            "Ui" => assert!(files.iter().all(|f| f.starts_with("ui/")), "{seen:?}"),
            _ => {}
        }
    }
    // The integration item, which runs after both merged, sees both.
    let integrator = seen
        .iter()
        .rev()
        .find(|(agent, _)| agent == "Integrator")
        .unwrap();
    assert!(
        integrator.1.iter().any(|f| f.starts_with("api/")),
        "{seen:?}"
    );
    assert!(
        integrator.1.iter().any(|f| f.starts_with("ui/")),
        "{seen:?}"
    );
    // Both items started before anything merged: they really ran side by
    // side.
    let events = f.events().await;
    let children = f.children(task.id).await;
    let first = |pred: &dyn Fn(&CanonicalEvent) -> bool| events.iter().position(pred).unwrap();
    let first_merge = first(&|e| matches!(e.kind, CanonicalEventKind::WorktreeMerged { .. }));
    for name in ["Api", "Ui"] {
        let child = children
            .iter()
            .find(|c| f.agents.iter().any(|a| a.id == c.owner && a.name == name))
            .unwrap();
        let started = first(&|e| {
            e.task_id == Some(child.id) && matches!(e.kind, CanonicalEventKind::ProviderStarted)
        });
        assert!(started < first_merge, "{name} started after a merge");
        // Merged and cleaned up.
        assert!(!worktree(&root, child.id).exists());
    }
    let merges = events
        .iter()
        .filter(|e| matches!(e.kind, CanonicalEventKind::WorktreeMerged { .. }))
        .count();
    assert_eq!(merges, 3);
    assert!(
        git(&root, &["branch", "--list", "voff/item/*"])
            .trim()
            .is_empty()
    );

    // Nothing reached the user's branch or working tree.
    assert!(!root.join("api").exists() && !root.join("ui").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("README.md")).unwrap(),
        "project\nmy local edit\n"
    );
    assert_eq!(f.status(task.id).await, TaskStatus::WaitingApproval);
    assert!(events.iter().any(|e| e.task_id == Some(task.id)
        && matches!(&e.kind, CanonicalEventKind::AwaitingHumanDecision { reason } if reason.contains("workspace.deliver"))));

    // A delivery over uncommitted changes is refused and asked again.
    let approvals = f.repo.approvals(f.session).await.unwrap();
    let delivery = pending_delivery(&approvals).unwrap().clone();
    f.engine
        .decide_approval(delivery.id, ApprovalDecision::ApprovedOnce)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("README.md")).unwrap(),
        "project\nmy local edit\n"
    );
    assert!(!root.join("api").exists());
    assert_eq!(f.status(task.id).await, TaskStatus::WaitingApproval);

    // Once the user committed their own change, the approved delivery
    // merges the run into their branch.
    git(&root, &["commit", "--quiet", "-am", "mine"]);
    let approvals = f.repo.approvals(f.session).await.unwrap();
    let again = pending_delivery(&approvals).unwrap().clone();
    assert_ne!(again.id, delivery.id);
    f.engine
        .decide_approval(again.id, ApprovalDecision::ApprovedOnce)
        .await
        .unwrap();
    assert_eq!(f.status(task.id).await, TaskStatus::Completed);
    assert!(!files_under(&root, "api").is_empty());
    assert!(!files_under(&root, "ui").is_empty());
    assert!(git(&root, &["status", "--porcelain"]).trim().is_empty());
}

/// The root waits for its delivery: the supervisor has nothing left.
async fn wait_for_delivery(f: &Fixture) {
    for _ in 0..60 {
        let approvals = f.repo.approvals(f.session).await.unwrap();
        if pending_delivery(&approvals).is_some() {
            return;
        }
        f.engine.heartbeat_tick(3).await.unwrap();
    }
    panic!("no delivery was requested\n{}", f.dump().await);
}

fn single(agent: &str, path: &str) -> serde_json::Value {
    serde_json::json!({
        "target_agent": agent,
        "objective": format!("write {path}"),
        "owned_paths": [path],
        "acceptance_criteria": [format!("{path} written")],
    })
}

/// A worker that writes `content` to `path`, tests and completes.
fn writer(c: &Call<'_>, path: &str, content: &str) -> Response {
    let checkpoints = own_artifacts(c, "task_checkpoint");
    match (
        checkpoints.is_empty(),
        own_artifacts(c, "test_report").last(),
    ) {
        (true, _) => patch(path, content),
        (false, None) => test_call(c),
        (false, Some(report)) => complete(c, &[report.id]),
    }
}

/// A conflict is never resolved silently: the item's branch is not
/// merged, and the Planner gets an integration item whose worktree holds
/// the conflicting merge. Its completion merges the resolution.
#[tokio::test]
async fn a_conflict_becomes_an_integration_item_for_the_planner() {
    let markers = Arc::new(std::sync::Mutex::new(None::<String>));
    let root_dir = Arc::new(std::sync::OnceLock::<PathBuf>::new());
    let script = {
        let markers = markers.clone();
        let root_dir = root_dir.clone();
        move |c: &Call<'_>| match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if c.task.parent.is_none() => {
                Some(if latest_children(c).is_empty() {
                    call("task.delegate", single("Api", "shared.txt"))
                } else {
                    lead(c)
                })
            }
            // The Planner's integration item: look at the conflict, then
            // resolve it as an ordinary change.
            (Kind::Work, "Lead") => {
                let tree = worktree(root_dir.get().unwrap(), c.task.id);
                markers.lock().unwrap().get_or_insert_with(|| {
                    std::fs::read_to_string(tree.join("shared.txt")).unwrap()
                });
                Some(writer(c, "shared.txt", "api and other\n"))
            }
            (Kind::Work, "Api") => {
                // Before the item completes, the integration branch moves
                // under it, as another merged item would move it.
                if !own_artifacts(c, "test_report").is_empty() {
                    let root = root_dir.get().unwrap();
                    let integration = root
                        .join(".voff/worktrees")
                        .join(format!("integration-{}", c.task.parent.unwrap()));
                    if !integration.join("shared.txt").exists() {
                        std::fs::write(integration.join("shared.txt"), "other\n").unwrap();
                        git(&integration, &["add", "shared.txt"]);
                        git(&integration, &["commit", "--quiet", "-m", "other"]);
                    }
                }
                Some(writer(c, "shared.txt", "api\n"))
            }
            _ => None,
        }
    };
    let f = fixture(worktree_options(), script).await;
    let root = f.dir.path().canonicalize().unwrap();
    root_dir.set(root.clone()).unwrap();
    repository(&root);
    let task = f.start("write shared.txt").await;
    f.drive(task.id).await;
    wait_for_delivery(&f).await;

    let events = f.events().await;
    let (branch, files, resolution) = events
        .iter()
        .find_map(|e| match &e.kind {
            CanonicalEventKind::MergeConflict {
                branch,
                files,
                resolution,
            } => Some((branch.clone(), files.clone(), *resolution)),
            _ => None,
        })
        .expect("the conflict was not reported");
    assert_eq!(files, ["shared.txt"]);
    // The conflicting branch itself was never merged.
    assert!(!events.iter().any(|e| matches!(&e.kind,
        CanonicalEventKind::WorktreeMerged { branch: merged, .. } if *merged == branch)));
    // The Planner owns the integration item, which saw the markers.
    let item = f.repo.task(resolution).await.unwrap().unwrap();
    assert_eq!(item.owner, f.lead);
    assert_eq!(item.status, TaskStatus::Completed);
    let seen = markers.lock().unwrap().clone().unwrap();
    assert!(
        seen.contains("<<<<<<<") && seen.contains(">>>>>>>"),
        "{seen}"
    );
    // Its resolution is what the integration branch holds; every item
    // worktree and branch is gone.
    let integration = root
        .join(".voff/worktrees")
        .join(format!("integration-{}", task.id));
    assert_eq!(
        std::fs::read_to_string(integration.join("shared.txt")).unwrap(),
        "api and other\n"
    );
    assert!(
        git(&root, &["branch", "--list", "voff/item/*"])
            .trim()
            .is_empty()
    );
}

/// A provider that hangs, once, on the Api worker's second turn.
struct HangOnSecondTurn {
    team: Arc<Team>,
    entered: Arc<tokio::sync::Notify>,
    turns: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl voff_provider::ModelProvider for HangOnSecondTurn {
    fn descriptor(&self) -> voff_provider::ProviderDescriptor {
        self.team.descriptor()
    }
    async fn models(
        &self,
    ) -> Result<Vec<voff_provider::ModelDescriptor>, voff_provider::ProviderError> {
        self.team.models().await
    }
    async fn start(
        &self,
        request: voff_provider::CanonicalRequest,
        sink: voff_provider::ProviderEventSink,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<voff_provider::ProviderCompletion, voff_provider::ProviderError> {
        let task = self.team.repo.task(request.task_id).await.unwrap().unwrap();
        let worker =
            task.parent.is_some() && !request.tools.iter().any(|t| t.name == "workflow.decide");
        if worker && self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        self.team.start(request, sink, cancel).await
    }
}

/// A restart keeps every worktree: the item continues from its worktree
/// on disk, the patch it already applied is not applied again, and it
/// merges as usual.
#[tokio::test]
async fn worktrees_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("voff.sqlite");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace = workspace.canonicalize().unwrap();
    repository(&workspace);
    let options = worktree_options();
    let agents = agents(&options);
    let session = SessionId::new();
    let script = |c: &Call<'_>| match (&c.kind, c.agent) {
        (Kind::Work, "Lead") if latest_children(c).is_empty() => {
            Some(call("task.delegate", single("Api", "api.txt")))
        }
        (Kind::Work, "Api") => Some(writer(c, "api.txt", "api\n")),
        _ => None,
    };
    let (root, item) = {
        let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
        for agent in &agents {
            repo.save_agent(agent.clone()).await.unwrap();
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let provider = Arc::new(HangOnSecondTurn {
            team: Arc::new(Team::new(repo.clone(), script)),
            entered: entered.clone(),
            turns: 0.into(),
        });
        let engine = engine(
            repo.clone(),
            provider,
            session,
            &agents,
            &workspace,
            &options,
        );
        let root = engine
            .create_task(
                agents[0].id,
                "write api.txt",
                vec!["api.txt written".into()],
            )
            .await
            .unwrap();
        engine.mark_ready(root.id).await.unwrap();
        let run = tokio::spawn({
            let engine = engine.clone();
            async move {
                let _ = engine.run_task_and_schedule(root.id, 3).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(20), entered.notified())
            .await
            .expect("the second turn never started");
        run.abort();
        let _ = run.await;
        let item = repo
            .tasks()
            .await
            .unwrap()
            .into_iter()
            .find(|t| t.parent == Some(root.id))
            .unwrap();
        // The patch is applied in the item's worktree only.
        assert_eq!(
            std::fs::read_to_string(worktree(&workspace, item.id).join("api.txt")).unwrap(),
            "api\n"
        );
        assert!(!workspace.join("api.txt").exists());
        (root, item)
    };

    let repo = Arc::new(voff_storage::SqliteRepository::open(&db).await.unwrap());
    voff_engine::recover_interrupted_turns(repo.as_ref(), session)
        .await
        .unwrap();
    let team = Arc::new(Team::new(repo.clone(), script));
    let engine = engine(repo.clone(), team, session, &agents, &workspace, &options);
    for _ in 0..30 {
        engine.heartbeat_tick(3).await.unwrap();
        if repo.task(item.id).await.unwrap().unwrap().status == TaskStatus::Completed {
            break;
        }
    }
    assert_eq!(
        repo.task(item.id).await.unwrap().unwrap().status,
        TaskStatus::Completed,
        "{}",
        dump(repo.as_ref(), session).await
    );
    let approvals = repo.approvals(session).await.unwrap();
    assert_eq!(
        approvals
            .iter()
            .filter(|a| a.action == "file.patch" && a.decision == ApprovalDecision::ApprovedOnce)
            .count(),
        1
    );
    let integration = workspace
        .join(".voff/worktrees")
        .join(format!("integration-{}", root.id));
    assert_eq!(
        std::fs::read_to_string(integration.join("api.txt")).unwrap(),
        "api\n"
    );
    assert!(!worktree(&workspace, item.id).exists());
}

/// A cancelled item's worktree and branch are removed.
#[tokio::test]
async fn a_cancelled_item_leaves_no_worktree() {
    let f = fixture(worktree_options(), |c: &Call<'_>| {
        match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                Some(call("task.delegate", single("Api", "api.txt")))
            }
            // The item stops after its first patch, waiting for a decision.
            (Kind::Work, "Api") if !own_artifacts(c, "task_checkpoint").is_empty() => {
                Some(blocked("waiting for the product owner"))
            }
            (Kind::Work, "Api") => Some(writer(c, "api.txt", "api\n")),
            (Kind::RecoveryReview, _) => Some(deny("Keep it stopped.")),
            _ => None,
        }
    })
    .await;
    let root = f.dir.path().canonicalize().unwrap();
    repository(&root);
    let task = f.start("write api.txt").await;
    f.drive(task.id).await;
    f.settle().await;
    let item = f.children(task.id).await.remove(0);
    let tree = worktree(&root, item.id);
    assert!(tree.join("api.txt").exists(), "{}", f.dump().await);
    assert!(
        !git(&root, &["branch", "--list", "voff/item/*"])
            .trim()
            .is_empty()
    );

    f.engine.cancel_task(item.id).await.unwrap();
    assert!(!tree.exists());
    assert!(
        git(&root, &["branch", "--list", "voff/item/*"])
            .trim()
            .is_empty()
    );
    assert!(f.events().await.iter().any(|e| e.task_id == Some(item.id)
        && matches!(e.kind, CanonicalEventKind::WorktreeRemoved { .. })));
}

/// Without a git repository nothing runs: a person is asked to approve
/// making the workspace one. After the approval the work goes on.
#[tokio::test]
async fn a_workspace_without_git_waits_for_a_person() {
    let f = fixture(worktree_options(), |c: &Call<'_>| {
        match (&c.kind, c.agent) {
            (Kind::Work, "Lead") if latest_children(c).is_empty() => {
                Some(call("task.delegate", single("Api", "api.txt")))
            }
            (Kind::Work, "Api") => Some(writer(c, "api.txt", "api\n")),
            _ => None,
        }
    })
    .await;
    let root = f.dir.path().canonicalize().unwrap();
    std::fs::write(root.join("README.md"), "project\n").unwrap();
    let task = f.start("write api.txt").await;
    f.drive(task.id).await;
    f.settle().await;
    assert_eq!(f.status(task.id).await, TaskStatus::WaitingApproval);
    assert_eq!(f.team.calls("Lead", &Kind::Work).await, 0);
    assert!(!root.join(".git").exists());
    let events = f.events().await;
    assert!(events.iter().any(|e| matches!(&e.kind,
        CanonicalEventKind::AwaitingHumanDecision { reason } if reason.contains("workspace.git_init"))));
    let approvals = f.repo.approvals(f.session).await.unwrap();
    let init = approvals
        .iter()
        .find(|a| a.action == "workspace.git_init")
        .unwrap();
    // The supervisor never approves it on its own.
    f.settle().await;
    assert_eq!(
        f.repo.approval(init.id).await.unwrap().unwrap().decision,
        ApprovalDecision::Pending
    );

    f.engine
        .decide_approval(init.id, ApprovalDecision::ApprovedOnce)
        .await
        .unwrap();
    assert!(root.join(".git").exists());
    wait_for_delivery(&f).await;
    assert!(f.team.calls("Api", &Kind::Work).await > 0);
}
