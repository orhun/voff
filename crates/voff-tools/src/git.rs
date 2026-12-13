//! Git worktrees for isolated work items.
//!
//! Every running item gets its own worktree under `.voff/worktrees/<name>`
//! on branch `voff/item/<name>`, branched from the run's integration branch
//! `voff/integration/<run>`. Nothing here touches the user's own working
//! tree or branch except [`GitWorkspace::deliver`], which the engine runs
//! only after a person approves it and only when that tree is clean.
//!
//! Commands run with the user's hooks, signing and pager turned off and a
//! fixed author, so a worktree commit never runs project code or asks for a
//! key.
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where worktrees live, relative to the workspace root.
pub const WORKTREE_DIR: &str = ".voff/worktrees";

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git {command} failed: {message}")]
    Command { command: String, message: String },
    #[error("git could not be started: {0}")]
    Io(#[from] std::io::Error),
}

/// The result of merging one branch into another.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MergeOutcome {
    /// Merged, or nothing to merge.
    Merged,
    /// Not merged: these files conflict. The target is left as it was.
    Conflict(Vec<String>),
}

/// The workspace's repository, seen from its main worktree.
#[derive(Clone, Debug)]
pub struct GitWorkspace {
    root: PathBuf,
}

fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=voff",
            "-c",
            "user.email=voff@localhost",
            "-c",
            "merge.conflictstyle=merge",
        ]);
    command
}

fn run(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    let output = git_command(dir).args(args).output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(GitError::Command {
            command: args.first().copied().unwrap_or_default().to_owned(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

fn succeeds(dir: &Path, args: &[&str]) -> bool {
    git_command(dir)
        .args(args)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Files with unresolved conflicts in a worktree.
fn conflicted_files(dir: &Path) -> Result<Vec<String>, GitError> {
    Ok(run(dir, &["diff", "--name-only", "--diff-filter=U"])?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// The integration branch of a run.
#[must_use]
pub fn integration_branch(run: &str) -> String {
    format!("voff/integration/{run}")
}

/// The branch of one item.
#[must_use]
pub fn item_branch(item: &str) -> String {
    format!("voff/item/{item}")
}

impl GitWorkspace {
    /// The repository whose top level is exactly `root`, if `root` is one
    /// and has a commit to branch from.
    #[must_use]
    pub fn open(root: &Path) -> Option<Self> {
        let root = root.canonicalize().ok()?;
        let top = run(&root, &["rev-parse", "--show-toplevel"]).ok()?;
        let top = PathBuf::from(top.trim()).canonicalize().ok()?;
        (top == root && succeeds(&root, &["rev-parse", "--verify", "--quiet", "HEAD"]))
            .then_some(Self { root })
    }

    /// Make `root` a repository whose first commit is a snapshot of its
    /// files. Only after a person approved it.
    pub fn init_with_snapshot(root: &Path) -> Result<Self, GitError> {
        let root = root.canonicalize()?;
        if !succeeds(&root, &["rev-parse", "--git-dir"]) {
            run(&root, &["init", "--quiet"])?;
        }
        exclude_worktrees(&root)?;
        run(&root, &["add", "--all"])?;
        run(
            &root,
            &[
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "voff: snapshot before the first run",
            ],
        )?;
        Self::open(&root).ok_or_else(|| GitError::Command {
            command: "init".into(),
            message: "the new repository has no commit".into(),
        })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path of a named worktree.
    #[must_use]
    pub fn worktree_path(&self, name: &str) -> PathBuf {
        self.root.join(WORKTREE_DIR).join(name)
    }

    fn branch_exists(&self, branch: &str) -> bool {
        succeeds(
            &self.root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
    }

    /// Create `branch` at the user's current commit, if it does not exist.
    /// The user's checkout is not changed.
    pub fn ensure_branch(&self, branch: &str) -> Result<(), GitError> {
        if !self.branch_exists(branch) {
            run(&self.root, &["branch", branch, "HEAD"])?;
        }
        Ok(())
    }

    /// The worktree `name` on `branch`, created from `from` if it is not
    /// there. An existing worktree is reused as it is, so work survives a
    /// restart.
    pub fn ensure_worktree(
        &self,
        name: &str,
        branch: &str,
        from: &str,
    ) -> Result<PathBuf, GitError> {
        let path = self.worktree_path(name);
        if path.join(".git").exists() {
            return Ok(path);
        }
        exclude_worktrees(&self.root)?;
        // A directory left by an interrupted creation is not a worktree.
        let _ = run(&self.root, &["worktree", "prune"]);
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let target = path.to_string_lossy().into_owned();
        if self.branch_exists(branch) {
            run(&self.root, &["worktree", "add", "--quiet", &target, branch])?;
        } else {
            run(
                &self.root,
                &["worktree", "add", "--quiet", "-b", branch, &target, from],
            )?;
        }
        Ok(path)
    }

    /// Commit everything changed in a worktree. False when nothing changed.
    pub fn commit_all(&self, worktree: &Path, message: &str) -> Result<bool, GitError> {
        run(worktree, &["add", "--all"])?;
        if succeeds(worktree, &["diff", "--cached", "--quiet"]) {
            return Ok(false);
        }
        run(worktree, &["commit", "--quiet", "-m", message])?;
        Ok(true)
    }

    /// Commit only `paths` (files the work changed on purpose): build
    /// output and other files a command left behind stay out of history.
    /// False when none of them changed.
    pub fn commit_paths(
        &self,
        worktree: &Path,
        paths: &[PathBuf],
        message: &str,
    ) -> Result<bool, GitError> {
        let paths = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .filter(|path| {
                worktree.join(path).exists()
                    || succeeds(worktree, &["ls-files", "--error-unmatch", "--", path])
            })
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return Ok(false);
        }
        let mut add = vec!["add", "--all", "--"];
        add.extend(paths.iter().map(String::as_str));
        run(worktree, &add)?;
        if succeeds(worktree, &["diff", "--cached", "--quiet"]) {
            return Ok(false);
        }
        run(worktree, &["commit", "--quiet", "-m", message])?;
        Ok(true)
    }

    /// Merge `branch` into the branch checked out in `worktree`. A conflict
    /// is never resolved here: the merge is aborted and the files named.
    pub fn merge(&self, worktree: &Path, branch: &str) -> Result<MergeOutcome, GitError> {
        let message = format!("voff: merge {branch}");
        if run(
            worktree,
            &["merge", "--no-ff", "--no-edit", "-m", &message, branch],
        )
        .is_ok()
        {
            return Ok(MergeOutcome::Merged);
        }
        let files = conflicted_files(worktree)?;
        let _ = run(worktree, &["merge", "--abort"]);
        if files.is_empty() {
            return Err(GitError::Command {
                command: "merge".into(),
                message: format!("{branch} could not be merged"),
            });
        }
        Ok(MergeOutcome::Conflict(files))
    }

    /// Merge `branch` into `worktree` and commit the result with its
    /// conflict markers, for a person or the Planner to resolve as an
    /// ordinary change.
    pub fn merge_with_markers(
        &self,
        worktree: &Path,
        branch: &str,
    ) -> Result<Vec<String>, GitError> {
        let _ = run(worktree, &["merge", "--no-ff", "--no-commit", branch]);
        let files = conflicted_files(worktree)?;
        run(worktree, &["add", "--all"])?;
        run(
            worktree,
            &[
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                &format!("voff: conflicting merge of {branch}, to be resolved"),
            ],
        )?;
        Ok(files)
    }

    /// Remove a worktree and its branch. Missing ones are not an error.
    pub fn remove_worktree(&self, name: &str, branch: &str) -> Result<(), GitError> {
        let path = self.worktree_path(name);
        if path.exists() {
            let target = path.to_string_lossy().into_owned();
            if run(&self.root, &["worktree", "remove", "--force", &target]).is_err() {
                std::fs::remove_dir_all(&path)?;
            }
        }
        let _ = run(&self.root, &["worktree", "prune"]);
        if self.branch_exists(branch) {
            run(&self.root, &["branch", "-D", branch])?;
        }
        Ok(())
    }

    /// Whether the user's working tree has changes of its own, Voff's
    /// worktrees left out.
    pub fn user_tree_is_dirty(&self) -> Result<bool, GitError> {
        Ok(run(
            &self.root,
            &["status", "--porcelain", "--untracked-files=all"],
        )?
        .lines()
        .any(|line| !line.get(3..).unwrap_or_default().starts_with(".voff/")))
    }

    /// Merge `branch` into the user's checked-out branch. Only after a
    /// person approved it, and never over uncommitted changes of theirs.
    pub fn deliver(&self, branch: &str) -> Result<MergeOutcome, GitError> {
        if self.user_tree_is_dirty()? {
            return Err(GitError::Command {
                command: "merge".into(),
                message: "the working tree has uncommitted changes; commit or stash them first"
                    .into(),
            });
        }
        self.merge(&self.root, branch)
    }
}

/// Keep Voff's worktrees out of the user's `git status`.
fn exclude_worktrees(root: &Path) -> Result<(), GitError> {
    let git_dir = run(root, &["rev-parse", "--git-common-dir"])?;
    let git_dir = root.join(git_dir.trim());
    let exclude = git_dir.join("info").join("exclude");
    let line = format!("/{WORKTREE_DIR}/");
    let current = std::fs::read_to_string(&exclude).unwrap_or_default();
    if !current.lines().any(|existing| existing == line) {
        std::fs::create_dir_all(exclude.parent().unwrap_or(&git_dir))?;
        let mut text = current;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&line);
        text.push('\n');
        std::fs::write(&exclude, text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, GitWorkspace) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let git = GitWorkspace::init_with_snapshot(dir.path()).unwrap();
        (dir, git)
    }

    #[test]
    fn a_directory_without_a_repository_is_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        assert!(GitWorkspace::open(dir.path()).is_none());
    }

    #[test]
    fn items_merge_cleanly_or_name_their_conflicts() {
        let (_dir, git) = repo();
        let run = integration_branch("r");
        git.ensure_branch(&run).unwrap();
        let integration = git.ensure_worktree("integration", &run, &run).unwrap();
        let a = git.ensure_worktree("a", &item_branch("a"), &run).unwrap();
        let b = git.ensure_worktree("b", &item_branch("b"), &run).unwrap();
        std::fs::write(a.join("a.txt"), "from a\n").unwrap();
        std::fs::write(b.join("a.txt"), "from b\n").unwrap();
        assert!(git.commit_all(&a, "a").unwrap());
        assert!(git.commit_all(&b, "b").unwrap());
        assert_eq!(
            git.merge(&integration, &item_branch("a")).unwrap(),
            MergeOutcome::Merged
        );
        assert_eq!(
            git.merge(&integration, &item_branch("b")).unwrap(),
            MergeOutcome::Conflict(vec!["a.txt".into()])
        );
        // The aborted merge left the integration branch as it was.
        assert_eq!(
            std::fs::read_to_string(integration.join("a.txt")).unwrap(),
            "from a\n"
        );
        assert!(!git.user_tree_is_dirty().unwrap());
    }

    #[test]
    fn only_the_named_paths_are_committed() {
        let (_dir, git) = repo();
        let run = integration_branch("r");
        git.ensure_branch(&run).unwrap();
        let a = git.ensure_worktree("a", &item_branch("a"), &run).unwrap();
        std::fs::write(a.join("a.txt"), "changed\n").unwrap();
        std::fs::create_dir_all(a.join("target")).unwrap();
        std::fs::write(a.join("target/out.bin"), "build output").unwrap();
        assert!(
            git.commit_paths(&a, &[PathBuf::from("a.txt")], "a")
                .unwrap()
        );
        let committed = run_in(&a, &["show", "--name-only", "--format=", "HEAD"]);
        assert_eq!(committed.trim(), "a.txt");
        assert!(
            !git.commit_paths(&a, &[PathBuf::from("missing.txt")], "none")
                .unwrap()
        );
    }

    fn run_in(dir: &Path, args: &[&str]) -> String {
        run(dir, args).unwrap()
    }

    #[test]
    fn delivery_never_merges_over_uncommitted_changes() {
        let (dir, git) = repo();
        let run = integration_branch("r");
        git.ensure_branch(&run).unwrap();
        let integration = git.ensure_worktree("integration", &run, &run).unwrap();
        std::fs::write(integration.join("b.txt"), "new\n").unwrap();
        git.commit_all(&integration, "b").unwrap();
        std::fs::write(dir.path().join("a.txt"), "mine\n").unwrap();
        assert!(git.deliver(&run).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "mine\n"
        );
        assert!(!dir.path().join("b.txt").exists());
    }
}
