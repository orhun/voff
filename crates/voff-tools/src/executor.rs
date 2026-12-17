//! Structured, approval-gated process execution. No shell is involved.
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::{Mutex, mpsc},
};
use voff_core::{ApprovalDecision, ApprovalId};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub timeout_seconds: u64,
    pub output_limit: usize,
    /// Reach the network. Without it the process runs where the platform
    /// can isolate it (see [`network_isolation`]): loopback and local
    /// sockets work, nothing else does. Only a command the user's project
    /// policy names gets it.
    #[serde(default)]
    pub network: bool,
}

/// Whether processes can be kept off the network on this machine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NetworkIsolation {
    /// Processes without [`CommandSpec::network`] run under this mechanism.
    Isolated(&'static str),
    /// They run with the network; why.
    Unavailable(String),
}

/// The macOS sandbox profile: everything a build or test needs, except
/// the network beyond this machine. Loopback (a project's own test server,
/// bound on any address) and local sockets stay open.
pub const MACOS_NO_NETWORK_PROFILE: &str = concat!(
    "(version 1)(allow default)(deny network*)",
    "(allow network-outbound (remote ip \"localhost:*\"))",
    "(allow network-outbound (remote unix-socket))",
    "(allow network-bind (local ip \"localhost:*\"))",
    "(allow network-inbound (local ip \"localhost:*\"))",
);

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// How this machine keeps processes off the network, checked once.
#[must_use]
pub fn network_isolation() -> NetworkIsolation {
    static ISOLATION: std::sync::OnceLock<NetworkIsolation> = std::sync::OnceLock::new();
    ISOLATION.get_or_init(probe_isolation).clone()
}

fn runs(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(target_os = "macos")]
fn probe_isolation() -> NetworkIsolation {
    if runs(
        SANDBOX_EXEC,
        &["-p", MACOS_NO_NETWORK_PROFILE, "/usr/bin/true"],
    ) {
        NetworkIsolation::Isolated("sandbox-exec")
    } else {
        NetworkIsolation::Unavailable("sandbox-exec did not run on this Mac".into())
    }
}

#[cfg(target_os = "linux")]
fn probe_isolation() -> NetworkIsolation {
    if runs(
        "bwrap",
        &[
            "--dev-bind",
            "/",
            "/",
            "--unshare-net",
            "--die-with-parent",
            "--",
            "true",
        ],
    ) {
        NetworkIsolation::Isolated("bwrap --unshare-net")
    } else {
        NetworkIsolation::Unavailable(
            "bubblewrap (bwrap) is missing or cannot create a network namespace here".into(),
        )
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn probe_isolation() -> NetworkIsolation {
    NetworkIsolation::Unavailable("this platform has no supported process sandbox".into())
}

/// The program and arguments that run `spec` under `isolation`.
#[must_use]
pub fn isolated_argv(spec: &CommandSpec, isolation: &NetworkIsolation) -> (String, Vec<String>) {
    let plain = || (spec.program.clone(), spec.args.clone());
    if spec.network {
        return plain();
    }
    match isolation {
        NetworkIsolation::Isolated("sandbox-exec") => {
            let mut args = vec![
                "-p".to_string(),
                MACOS_NO_NETWORK_PROFILE.to_string(),
                spec.program.clone(),
            ];
            args.extend(spec.args.iter().cloned());
            (SANDBOX_EXEC.into(), args)
        }
        NetworkIsolation::Isolated(_) => {
            let mut args = [
                "--dev-bind",
                "/",
                "/",
                "--unshare-net",
                "--die-with-parent",
                "--",
            ]
            .map(String::from)
            .to_vec();
            args.push(spec.program.clone());
            args.extend(spec.args.iter().cloned());
            ("bwrap".into(), args)
        }
        NetworkIsolation::Unavailable(_) => plain(),
    }
}
#[derive(Clone, Debug)]
pub struct ExecutionGrant {
    /// The approval that allowed this run; None for a check the user's own
    /// project policy file configures.
    approval_id: Option<ApprovalId>,
}
impl ExecutionGrant {
    /// A deterministic check named in the project's policy file, which the
    /// user writes and the model can neither read nor change.
    #[must_use]
    pub const fn project_check() -> Self {
        Self { approval_id: None }
    }
    pub fn from_approval(approval: &voff_core::Approval) -> Result<Self, ExecutorError> {
        if approval.decision != ApprovalDecision::ApprovedOnce || approval.action != "process.test"
        {
            return Err(ExecutorError::ApprovalRequired);
        }
        Ok(Self {
            approval_id: Some(approval.id),
        })
    }
    #[must_use]
    pub const fn approval_id(&self) -> Option<ApprovalId> {
        self.approval_id
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessResult {
    pub exit_code: Option<i32>,
    pub output: String,
    pub truncated: bool,
}
#[derive(Debug, Error)]
pub enum ExecutorError {
    #[error("process invocation is invalid: {0}")]
    InvalidInvocation(&'static str),
    #[error("shell execution is denied")]
    Denied,
    #[error("working directory is outside the workspace")]
    OutsideWorkspace,
    #[error("one-time approval is required")]
    ApprovalRequired,
    #[error("process timed out")]
    Timeout,
    #[error("process I/O failed: {0}")]
    Io(#[from] std::io::Error),
}
#[derive(Clone)]
pub struct ControlledExecutor {
    root: PathBuf,
}

#[derive(Default)]
struct CapturedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
}

async fn send_output_text(sender: &mpsc::Sender<String>, text: &str) {
    if !text.is_empty() {
        let _ = sender.send(text.to_owned()).await;
    }
}

async fn stream_utf8(sender: &mpsc::Sender<String>, pending: &mut Vec<u8>, bytes: &[u8]) {
    pending.extend_from_slice(bytes);
    match std::str::from_utf8(pending) {
        Ok(text) => {
            send_output_text(sender, text).await;
            pending.clear();
        }
        Err(error) => {
            let valid = error.valid_up_to();
            if valid > 0 {
                let text = std::str::from_utf8(&pending[..valid])
                    .expect("valid UTF-8 prefix")
                    .to_owned();
                pending.drain(..valid);
                send_output_text(sender, &text).await;
            }
            if error.error_len().is_some() {
                let text = String::from_utf8_lossy(pending).into_owned();
                pending.clear();
                send_output_text(sender, &text).await;
            }
        }
    }
}

async fn capture_pipe<R>(
    mut reader: R,
    sender: Option<mpsc::Sender<String>>,
    captured: Arc<Mutex<CapturedOutput>>,
    limit: usize,
    is_stdout: bool,
) -> Result<(), std::io::Error>
where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0; 4096];
    let mut pending = Vec::new();
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }

        {
            let mut output = captured.lock().await;
            let bytes = if is_stdout {
                &mut output.stdout
            } else {
                &mut output.stderr
            };
            let remaining = limit.saturating_sub(bytes.len());
            let retained = count.min(remaining);
            bytes.extend_from_slice(&buffer[..retained]);
            output.truncated |= retained < count;
        }

        if let Some(sender) = &sender {
            stream_utf8(sender, &mut pending, &buffer[..count]).await;
        }
    }
    if let Some(sender) = &sender
        && !pending.is_empty()
    {
        let text = String::from_utf8_lossy(&pending).into_owned();
        send_output_text(sender, &text).await;
    }
    Ok(())
}

/// Check the direct-execution shape and resource bounds before a command is
/// sent to the reporting agent for semantic review.
pub fn validate_process_argv(program: &str, args: &[String]) -> Result<(), ExecutorError> {
    const MAX_ARGUMENTS: usize = 64;
    const MAX_ARGUMENT_BYTES: usize = 4 * 1024;
    const MAX_TOTAL_ARGUMENT_BYTES: usize = 16 * 1024;

    let valid_program = !program.is_empty()
        && program.len() <= 128
        && program
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && program
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+'));
    let shell = matches!(
        program.to_ascii_lowercase().as_str(),
        "sh" | "bash"
            | "dash"
            | "zsh"
            | "fish"
            | "ash"
            | "ksh"
            | "csh"
            | "tcsh"
            | "cmd"
            | "cmd.exe"
            | "powershell"
            | "pwsh"
            | "nu"
    );
    if !valid_program || shell {
        return Err(ExecutorError::Denied);
    }
    if args.len() > MAX_ARGUMENTS {
        return Err(ExecutorError::InvalidInvocation(
            "too many arguments (maximum is 64)",
        ));
    }
    if args.iter().map(String::len).sum::<usize>() > MAX_TOTAL_ARGUMENT_BYTES {
        return Err(ExecutorError::InvalidInvocation(
            "arguments exceed the 16 KiB total limit",
        ));
    }
    if args.iter().any(|arg| arg.len() > MAX_ARGUMENT_BYTES) {
        return Err(ExecutorError::InvalidInvocation(
            "an argument exceeds the 4 KiB limit",
        ));
    }
    if args.iter().any(|arg| {
        arg.chars()
            .any(|character| matches!(character, '\0' | '\n' | '\r'))
    }) {
        return Err(ExecutorError::InvalidInvocation(
            "arguments cannot contain NUL or newline characters",
        ));
    }
    Ok(())
}

impl ControlledExecutor {
    pub fn new(root: &Path) -> Result<Self, ExecutorError> {
        Ok(Self {
            root: root.canonicalize()?,
        })
    }
    fn validate(&self, spec: &CommandSpec) -> Result<PathBuf, ExecutorError> {
        validate_process_argv(&spec.program, &spec.args)?;
        let cwd = spec.cwd.canonicalize()?;
        if !cwd.starts_with(&self.root) {
            return Err(ExecutorError::OutsideWorkspace);
        }
        Ok(cwd)
    }
    pub async fn execute(
        &self,
        spec: &CommandSpec,
        grant: ExecutionGrant,
    ) -> Result<ProcessResult, ExecutorError> {
        self.execute_inner(spec, grant, None).await
    }

    pub async fn execute_streaming(
        &self,
        spec: &CommandSpec,
        grant: ExecutionGrant,
        output: mpsc::Sender<String>,
    ) -> Result<ProcessResult, ExecutorError> {
        self.execute_inner(spec, grant, Some(output)).await
    }

    async fn execute_inner(
        &self,
        spec: &CommandSpec,
        grant: ExecutionGrant,
        output: Option<mpsc::Sender<String>>,
    ) -> Result<ProcessResult, ExecutorError> {
        let _approval_id = grant.approval_id;
        let cwd = self.validate(spec)?;
        let safe_path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|path| path.is_absolute() && path != Path::new("."))
            .collect::<Vec<_>>();
        let safe_path = std::env::join_paths(safe_path)
            .map_err(|error| ExecutorError::Io(std::io::Error::other(error)))?;
        let (program, args) = isolated_argv(spec, &network_isolation());
        let mut child = Command::new(&program)
            .args(&args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", safe_path)
            .env("CI", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let limit = spec.output_limit.clamp(1, 1_048_576);
        let captured = Arc::new(Mutex::new(CapturedOutput::default()));
        let stdout_capture = capture_pipe(
            &mut stdout,
            output.clone(),
            Arc::clone(&captured),
            limit,
            true,
        );
        let stderr_capture = capture_pipe(&mut stderr, output, Arc::clone(&captured), limit, false);
        let capture = async move {
            let (stdout_result, stderr_result, status) =
                tokio::join!(stdout_capture, stderr_capture, child.wait());
            stdout_result?;
            stderr_result?;
            let status = status?;
            let mut output = captured.lock().await;
            let mut bytes = std::mem::take(&mut output.stdout);
            bytes.extend_from_slice(&output.stderr);
            let truncated = output.truncated || bytes.len() > limit;
            bytes.truncate(limit);
            Ok::<_, std::io::Error>(ProcessResult {
                exit_code: status.code(),
                output: String::from_utf8_lossy(&bytes).into_owned(),
                truncated,
            })
        };
        Ok(tokio::time::timeout(
            Duration::from_secs(spec.timeout_seconds.clamp(1, 3600)),
            capture,
        )
        .await
        .map_err(|_| ExecutorError::Timeout)??)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn denial_prevents_execution() {
        let d = tempfile::tempdir().unwrap();
        let ex = ControlledExecutor::new(d.path()).unwrap();
        let spec = CommandSpec {
            program: "sh".into(),
            args: vec!["-c".into(), "touch owned".into()],
            cwd: d.path().into(),
            timeout_seconds: 1,
            output_limit: 100,
            network: false,
        };
        let grant = ExecutionGrant {
            approval_id: Some(ApprovalId::new()),
        };
        assert!(matches!(
            ex.execute(&spec, grant).await,
            Err(ExecutorError::Denied)
        ));
        assert!(!d.path().join("owned").exists());
    }
    #[tokio::test]
    async fn pending_approval_prevents_execution() {
        assert!(matches!(
            ExecutionGrant::from_approval(&voff_core::Approval {
                id: ApprovalId::new(),
                task_id: voff_core::TaskId::new(),
                tool_call_id: voff_core::ToolCallId::new(),
                action: "process.test".into(),
                working_directory: ".".into(),
                reason: "test".into(),
                decision: ApprovalDecision::Pending,
                created_at: chrono::Utc::now()
            }),
            Err(ExecutorError::ApprovalRequired)
        ));
    }
    #[tokio::test]
    async fn approved_scoped_argv_process_runs() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("src")).unwrap();
        std::fs::write(
            d.path().join("Cargo.toml"),
            "[package]\nname='safe_test'\nversion='0.1.0'\nedition='2024'\n",
        )
        .unwrap();
        std::fs::write(d.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        let approval = voff_core::Approval {
            id: ApprovalId::new(),
            task_id: voff_core::TaskId::new(),
            tool_call_id: voff_core::ToolCallId::new(),
            action: "process.test".into(),
            working_directory: d.path().display().to_string(),
            reason: "cargo check".into(),
            decision: ApprovalDecision::ApprovedOnce,
            created_at: chrono::Utc::now(),
        };
        let result = ControlledExecutor::new(d.path())
            .unwrap()
            .execute(
                &CommandSpec {
                    program: "cargo".into(),
                    args: vec![
                        "check".into(),
                        "--target-dir".into(),
                        d.path().join("target").display().to_string(),
                    ],
                    cwd: d.path().into(),
                    timeout_seconds: 30,
                    output_limit: 16 * 1024,
                    network: false,
                },
                ExecutionGrant::from_approval(&approval).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0), "{}", result.output);
    }

    /// A Python program that connects to `host` and prints what happened.
    const CONNECT: &str = "import socket,sys\ns=socket.socket(); s.settimeout(3)\ntry:\n    s.connect((sys.argv[1], int(sys.argv[2]))); print('connected')\nexcept PermissionError as e: print('denied', e)\nexcept Exception as e: print('failed', type(e).__name__)\n";
    /// Listens on every address and connects to itself over loopback.
    const LOOPBACK: &str = "import socket\nl=socket.socket(); l.bind(('0.0.0.0',0)); l.listen(1)\nc=socket.socket(); c.settimeout(3); c.connect(('127.0.0.1', l.getsockname()[1])); print('loopback ok')\n";

    async fn python(dir: &Path, script: &str, args: &[&str], network: bool) -> String {
        std::fs::write(dir.join("probe.py"), script).unwrap();
        let mut argv = vec!["probe.py".to_string()];
        argv.extend(args.iter().map(|arg| (*arg).to_string()));
        let result = ControlledExecutor::new(dir)
            .unwrap()
            .execute(
                &CommandSpec {
                    program: "python3".into(),
                    args: argv,
                    cwd: dir.into(),
                    timeout_seconds: 20,
                    output_limit: 4096,
                    network,
                },
                ExecutionGrant::project_check(),
            )
            .await
            .unwrap();
        result.output
    }

    #[tokio::test]
    async fn processes_run_without_the_network_unless_allowed() {
        let isolation = network_isolation();
        let NetworkIsolation::Isolated(_) = isolation else {
            // Stated, not hidden: the platform cannot isolate processes.
            eprintln!("network isolation unavailable here: {isolation:?}");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // A routable address: refused by the sandbox before any packet.
        let blocked = python(dir.path(), CONNECT, &["1.1.1.1", "443"], false).await;
        assert!(blocked.starts_with("denied"), "{blocked}");
        // The project's own test server over loopback still works.
        let local = python(dir.path(), LOOPBACK, &[], false).await;
        assert!(local.starts_with("loopback ok"), "{local}");
        // A command the policy allows the network is not sandboxed (it may
        // still find no route on an offline machine).
        let allowed = python(dir.path(), CONNECT, &["1.1.1.1", "443"], true).await;
        assert!(!allowed.starts_with("denied"), "{allowed}");
    }

    #[test]
    fn the_sandbox_wraps_only_processes_without_the_network() {
        let spec = |network| CommandSpec {
            program: "node".into(),
            args: vec!["--test".into()],
            cwd: ".".into(),
            timeout_seconds: 1,
            output_limit: 1,
            network,
        };
        let mac = NetworkIsolation::Isolated("sandbox-exec");
        let (program, args) = isolated_argv(&spec(false), &mac);
        assert_eq!(program, "/usr/bin/sandbox-exec");
        assert_eq!(
            args[..2],
            ["-p".to_string(), MACOS_NO_NETWORK_PROFILE.to_string()]
        );
        assert_eq!(args[2..], ["node".to_string(), "--test".to_string()]);
        assert!(MACOS_NO_NETWORK_PROFILE.contains("(deny network*)"));
        let linux = NetworkIsolation::Isolated("bwrap --unshare-net");
        let (program, args) = isolated_argv(&spec(false), &linux);
        assert_eq!(program, "bwrap");
        assert!(args.contains(&"--unshare-net".to_string()));
        assert_eq!(
            args[args.len() - 2..],
            ["node".to_string(), "--test".to_string()]
        );
        // Allowed the network, or nothing to isolate with: run as asked.
        for isolation in [mac, NetworkIsolation::Unavailable("none".into())] {
            let wanted = if isolation == NetworkIsolation::Unavailable("none".into()) {
                spec(false)
            } else {
                spec(true)
            };
            assert_eq!(
                isolated_argv(&wanted, &isolation),
                ("node".to_string(), vec!["--test".to_string()])
            );
        }
    }

    #[test]
    fn argv_validation_is_bounded_without_an_executable_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let executor = ControlledExecutor::new(dir.path()).unwrap();
        for (program, args, allowed) in [
            ("cargo", vec!["check", "-p", "sparkline"], true),
            ("just", vec!["test", "--package", "ratatui"], true),
            ("git", vec!["diff", "--stat"], true),
            ("sh", vec!["-c", "npm test"], false),
            ("/usr/bin/ls", vec!["-la"], false),
            ("tool", vec!["line\nbreak"], false),
            ("tool", vec!["a"; 65], false),
        ] {
            let spec = CommandSpec {
                program: program.into(),
                args: args.iter().map(|s| (*s).into()).collect(),
                cwd: dir.path().into(),
                timeout_seconds: 30,
                output_limit: 1024,
                network: false,
            };
            assert_eq!(executor.validate(&spec).is_ok(), allowed, "{spec:?}");
        }
    }

    #[test]
    fn malformed_arguments_are_distinct_from_shell_denials() {
        assert!(matches!(
            validate_process_argv("python3", &["-c".into(), "print(1)\nprint(2)".into()]),
            Err(ExecutorError::InvalidInvocation(
                "arguments cannot contain NUL or newline characters"
            ))
        ));
        assert!(matches!(
            validate_process_argv("sh", &["-c".into(), "echo unsafe".into()]),
            Err(ExecutorError::Denied)
        ));
    }
}
