//! The `bash` tool: run a shell command with live output streaming, a
//! configurable timeout, and cooperative interruption.
//!
//! On Unix the default shell is `bash`. On Windows turnip prefers a `bash`
//! found on `PATH` (WSL or Git Bash) and falls back to PowerShell, so the
//! same tool works natively on every platform; `bash.shell` configures it.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::job::{jobs_dir, JobStore};
use super::{cap_output, config_patterns, glob_match, Tool, ToolEnv, ToolIo};
use crate::provider::{ToolDef, ToolParam};

const BASH_DESCRIPTION: &str = "Run a bash command and return its combined output.\n\n\
    Working directory is preserved through the command itself: use absolute paths or `cd` \
    within a single command. Commands receive a safe baseline environment plus variables \
    allowed by configuration. Long-running commands keep streaming; set timeout_seconds above \
    the default for slow builds and tests. Set background: true to start a long-running \
    command as a job and manage it with the job tool.";

const BASELINE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "USERPROFILE",
    "SystemRoot",
    "ComSpec",
    "PATHEXT",
    "APPDATA",
    "LOCALAPPDATA",
];

pub struct BashTool {
    pub env: ToolEnv,
    jobs: Arc<JobStore>,
}

impl Tool for BashTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "bash",
            description: BASH_DESCRIPTION,
            params: &[
                ToolParam {
                    name: "command",
                    r#type: "string",
                    item_type: None,
                    description: "Shell command to run.",
                    required: true,
                },
                ToolParam {
                    name: "timeout_seconds",
                    r#type: "integer",
                    item_type: None,
                    description: "Optional override of the default timeout. Use a higher \
                                  value for slow builds or tests. Background jobs default to \
                                  no timeout.",
                    required: false,
                },
                ToolParam {
                    name: "background",
                    r#type: "boolean",
                    item_type: None,
                    description: "Run the command as a background job and return its job number.",
                    required: false,
                },
            ],
        }
    }

    fn run(&self, args: &Value, io: &mut ToolIo) -> String {
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return "error: 'command' is required".into();
        };
        if command.trim().is_empty() {
            return "error: 'command' is empty".into();
        }
        if args
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let timeout_ms = self.requested_timeout_ms(args.get("timeout_seconds"));
            return match self.spawn(command) {
                Err(error) => format!("error: cannot start shell: {error}"),
                Ok((program, child)) => match self.jobs.spawn(command, child, timeout_ms) {
                    Ok(id) => format!(
                        "Started background job {id}: {program} -c {command}\n\
                         Use the job tool with action=output, wait, status, or stop to manage it."
                    ),
                    Err(error) => format!("error: {error}"),
                },
            };
        }
        let timeout_ms = self.timeout_ms(args.get("timeout_seconds"));
        match self.spawn(command) {
            Err(error) => format!("error: cannot start shell: {error}"),
            Ok((program, mut child)) => {
                let (output, timed_out) = self.pump(&mut child, io, timeout_ms);
                finish_output(output, &mut child, program, io, timed_out, timeout_ms)
            }
        }
    }
}

impl BashTool {
    pub fn new(env: ToolEnv) -> BashTool {
        let jobs = Arc::new(JobStore::new(env.cwd.clone()));
        BashTool { env, jobs }
    }

    pub(crate) fn with_jobs(env: ToolEnv, jobs: Arc<JobStore>) -> BashTool {
        BashTool { env, jobs }
    }

    fn requested_timeout_ms(&self, requested: Option<&Value>) -> Option<u64> {
        let maximum = self.env.config.duration_ms_or("bash.timeout_max", 1_800_000).max(0) as u64;
        requested
            .and_then(Value::as_i64)
            .map(|seconds| ((seconds.max(1) as u64) * 1000).min(maximum))
    }

    fn timeout_ms(&self, requested: Option<&Value>) -> u64 {
        let default = self.env.config.duration_ms_or("bash.timeout", 120_000);
        let maximum = self.env.config.duration_ms_or("bash.timeout_max", 1_800_000);
        let requested = requested
            .and_then(Value::as_i64)
            .map(|s| (s.max(1) * 1000) as u64)
            .unwrap_or(default as u64);
        requested.min(maximum as u64)
    }

    fn spawn(&self, command: &str) -> std::io::Result<(String, std::process::Child)> {
        let (program, args) = shell_command(&self.env, command);
        let mut command = Command::new(&program);
        command
            .args(&args)
            .current_dir(&self.env.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_safe_env(&self.env, &mut command);
        // Put the shell in its own process group so terminating it also kills
        // commands it spawned, without touching the agent's terminal group.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = command.spawn()?;
        Ok((program, child))
    }

    /// Stream both output pipes through one channel until the child exits,
    /// the timeout hits, or the user interrupts. Returns the output and
    /// whether the timeout fired.
    fn pump(
        &self,
        child: &mut std::process::Child,
        io: &mut ToolIo,
        timeout_ms: u64,
    ) -> (String, bool) {
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (sender, receiver) = mpsc::channel::<Vec<u8>>();
        if let Some(pipe) = stdout {
            spawn_reader(pipe, sender.clone());
        }
        if let Some(pipe) = stderr {
            spawn_reader(pipe, sender.clone());
        }
        drop(sender);

        let mut capture = ForegroundOutput::new(&self.env.cwd, Some(&self.jobs));
        let mut timed_out = false;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(bytes) => {
                    capture.push(&bytes);
                    io.display(&bytes);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !io.tick() {
                        terminate_child(child);
                        io.interrupted = true;
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if Instant::now() >= deadline {
                terminate_child(child);
                timed_out = true;
                break;
            }
        }
        (capture.finish(&self.env), timed_out)
    }
}

/// Foreground output stays in memory up to a threshold, then spills to a
/// session-owned file while retaining enough head and tail for the capped
/// model result.
const FOREGROUND_MEMORY_LIMIT: usize = 1024 * 1024;

struct ForegroundOutput<'a> {
    bytes: Vec<u8>,
    spill: Option<(PathBuf, File)>,
    spill_dir: PathBuf,
    owner: Option<&'a JobStore>,
}

impl<'a> ForegroundOutput<'a> {
    fn new(cwd: &std::path::Path, owner: Option<&'a JobStore>) -> ForegroundOutput<'a> {
        ForegroundOutput {
            bytes: Vec::new(),
            spill: None,
            spill_dir: jobs_dir(cwd),
            owner,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if let Some((_, file)) = &mut self.spill {
            let _ = file.write_all(chunk);
            return;
        }
        if self.bytes.len() + chunk.len() <= FOREGROUND_MEMORY_LIMIT {
            self.bytes.extend_from_slice(chunk);
            return;
        }
        let path = self
            .spill_dir
            .join(format!("bash-{}.log", uuid::Uuid::new_v4()));
        let mut spilled = false;
        if crate::private::ensure_private_dir(&self.spill_dir).is_ok() {
            if let Ok(mut file) = crate::private::create_private_read_write(&path) {
                if file.write_all(&self.bytes).is_ok() && file.write_all(chunk).is_ok() {
                    self.bytes.clear();
                    if let Some(owner) = self.owner {
                        owner.track_foreground_spill(&path);
                    }
                    self.spill = Some((path, file));
                    spilled = true;
                }
            }
        }
        if !spilled {
            // Keep memory bounded even if the spill file cannot be created.
            self.bytes.extend_from_slice(chunk);
            let limit = FOREGROUND_MEMORY_LIMIT * 2;
            if self.bytes.len() > limit {
                let excess = self.bytes.len() - limit;
                self.bytes.drain(..excess);
            }
        }
    }

    fn finish(mut self, env: &ToolEnv) -> String {
        let cap = env.config.size_or("tool_output_cap", 50 * 1024) as usize;
        if let Some((path, mut file)) = self.spill.take() {
            let _ = file.flush();
            let length = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            let note = format!("\n[full output saved to {}]", path.display());
            if note.len() >= cap {
                return cap_string(&note, cap);
            }
            let content_budget = cap - note.len();
            const MARKER: &[u8] = b"\n...[truncated]\n...\n";
            let combined = if length <= content_budget as u64 {
                let mut all = vec![0u8; length as usize];
                let _ = file
                    .seek(SeekFrom::Start(0))
                    .and_then(|_| file.read_exact(&mut all));
                all
            } else if content_budget > MARKER.len() {
                let usable = content_budget - MARKER.len();
                let head_len = usable / 2;
                let tail_len = usable - head_len;
                let mut head = vec![0u8; head_len];
                let _ = file
                    .seek(SeekFrom::Start(0))
                    .and_then(|_| file.read_exact(&mut head));
                let mut tail = vec![0u8; tail_len];
                let _ = file
                    .seek(SeekFrom::Start(length - tail_len as u64))
                    .and_then(|_| file.read_exact(&mut tail));
                head.extend_from_slice(MARKER);
                head.extend_from_slice(&tail);
                head
            } else {
                let mut head = vec![0u8; content_budget];
                let _ = file
                    .seek(SeekFrom::Start(0))
                    .and_then(|_| file.read_exact(&mut head));
                head
            };
            let mut text = crate::text::sanitize_utf8(&combined);
            if text.len() > content_budget {
                text = cap_string(&text, content_budget);
            }
            text.push_str(&note);
            return text;
        }
        cap_output(env, &crate::text::sanitize_utf8(&self.bytes))
    }
}

/// Truncate `text` to at most `cap` bytes, preserving UTF-8 boundaries.
fn cap_string(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut cut = crate::text::truncate_head_tail(text.as_bytes(), cap);
    while std::str::from_utf8(&cut).is_err() {
        cut.pop();
    }
    String::from_utf8(cut).unwrap_or_default()
}

fn is_baseline_env(name: &str) -> bool {
    BASELINE_ENV
        .iter()
        .any(|baseline| baseline.eq_ignore_ascii_case(name))
        || name.starts_with("LC_")
}

fn allowed_env_key(name: &str, allow: &[String]) -> bool {
    is_baseline_env(name) || allow.iter().any(|pattern| glob_match(pattern, name))
}

/// Keep provider credentials and unrelated host variables out of commands.
fn apply_safe_env(env: &ToolEnv, command: &mut Command) {
    command.env_clear();
    let allow_value = env.config.str("bash.env_allow").unwrap_or_default();
    let allow: Vec<String> = config_patterns(&allow_value)
        .into_iter()
        .map(String::from)
        .collect();
    for (key, value) in std::env::vars_os() {
        let Some(name) = key.to_str() else {
            continue;
        };
        if allowed_env_key(name, &allow) {
            command.env(&key, &value);
        }
    }
    command.env("TURNIP_SHELL", "1");
}

fn spawn_reader<R: Read + Send + 'static>(pipe: R, sender: mpsc::Sender<Vec<u8>>) {
    std::thread::spawn(move || {
        let mut reader = pipe;
        let mut chunk = [0u8; 8 * 1024];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sender.send(chunk[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// Shape the final model-facing output: raw output, plus exit status,
/// timeout, and interrupt notices.
fn finish_output(
    mut output: String,
    child: &mut std::process::Child,
    program: String,
    io: &mut ToolIo,
    timed_out: bool,
    timeout_ms: u64,
) -> String {
    let status = child.wait();
    let mut notes = String::new();
    if timed_out {
        notes.push_str(&format!("\n[timed out after {timeout_ms} ms]"));
    }
    if io.interrupted {
        notes.push_str("\n[interrupted]");
    }
    match status {
        Ok(status) if !status.success() => {
            if let Some(code) = status.code() {
                notes.push_str(&format!("\nExit code: {code}"));
            } else {
                notes.push_str("\nTerminated by signal");
            }
        }
        Ok(_) => {}
        Err(error) => notes.push_str(&format!("\nerror: waiting for shell: {error}")),
    }
    if output.trim().is_empty() && notes.is_empty() {
        return format!("(no output from {program})");
    }
    if !output.is_empty() {
        output.push_str(&notes);
        output
    } else {
        notes.trim_start_matches('\n').to_string()
    }
}

/// Resolve the shell program and argument list for one command.
fn shell_command(env: &ToolEnv, command: &str) -> (String, Vec<String>) {
    if let Some(shell) = env.config.str("bash.shell") {
        let shell = shell.trim();
        if !shell.is_empty() {
            if shell.contains(' ') {
                // "zsh -lc" style: program plus fixed leading arguments.
                let mut parts = shell.split_whitespace();
                let program = parts.next().unwrap_or("bash").to_string();
                let mut args: Vec<String> = parts.map(String::from).collect();
                args.push("-c".into());
                args.push(command.into());
                return (program, args);
            }
            return (shell.into(), vec!["-c".into(), command.into()]);
        }
    }
    #[cfg(windows)]
    {
        // Prefer bash (WSL/Git Bash) for command compatibility; PowerShell is
        // the fallback so the tool still works on a bare Windows install.
        if which_bash().is_some() {
            ("bash".into(), vec!["-c".into(), command.into()])
        } else {
            ("powershell.exe".into(), vec!["-Command".into(), command.into()])
        }
    }
    #[cfg(not(windows))]
    ("bash".into(), vec!["-c".into(), command.into()])
}

#[cfg(windows)]
fn which_bash() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("bash.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
pub(crate) fn terminate_child(child: &mut std::process::Child) {
    if let Ok(pid) = i32::try_from(child.id()) {
        // Negating the pid signals the whole process group created in spawn.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn terminate_child(child: &mut std::process::Child) {
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn env() -> ToolEnv {
        let cwd = std::env::temp_dir().join(format!("turnip-test-bash-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        ToolEnv {
            cwd,
            config: Config::default(),
        }
    }

    #[test]
    fn runs_echo_and_reports_status() {
        let _ = std::fs::create_dir_all(env().cwd);
        let tool = BashTool::new(env());
        let mut io = ToolIo::quiet();
        let output = tool.run(&serde_json::json!({"command": "echo hello"}), &mut io);
        assert_eq!(output.trim(), "hello");
        let mut io = ToolIo::quiet();
        let output = tool.run(
            &serde_json::json!({"command": "echo oops >&2; exit 3"}),
            &mut io,
        );
        assert!(output.contains("oops"));
        assert!(output.contains("Exit code: 3"));
    }

    #[test]
    fn timeout_kills_runaway_command() {
        let _ = std::fs::create_dir_all(env().cwd);
        let mut env = env();
        env.config.set_run("bash.timeout", Some("1"));
        let tool = BashTool::new(env);
        let mut io = ToolIo::quiet();
        let output = tool.run(
            &serde_json::json!({"command": "sleep 30; echo never"}),
            &mut io,
        );
        assert!(!output.contains("never"));
        assert!(output.contains("timed out"));
    }

    #[test]
    fn env_allowlist_filters_host_credentials() {
        assert!(allowed_env_key("PATH", &[]));
        assert!(allowed_env_key("LC_ALL", &[]));
        assert!(!allowed_env_key("OPENAI_API_KEY", &[]));
        assert!(!allowed_env_key("TURNIP_OPENAI_API_KEY", &[]));
        assert!(allowed_env_key(
            "MY_TOOL_VAR",
            &["MY_*".to_string()]
        ));
        assert!(!allowed_env_key(
            "OTHER_VAR",
            &["MY_*".to_string()]
        ));
    }

    #[test]
    fn missing_command_argument() {
        let tool = BashTool::new(env());
        let mut io = ToolIo::quiet();
        let output = tool.run(&serde_json::json!({}), &mut io);
        assert!(output.starts_with("error:"));
    }

    #[test]
    fn spilled_output_respects_cap_including_saved_path_note() {
        let dir = std::env::temp_dir().join(format!(
            "turnip-test-spill-cap-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut env = env();
        env.config.set_run("tool_output_cap", Some("200"));
        let mut capture = ForegroundOutput {
            bytes: Vec::new(),
            spill: None,
            spill_dir: dir.join("spill"),
            owner: None,
        };
        let chunk = vec![b'a'; 64 * 1024];
        for _ in 0..20 {
            capture.push(&chunk);
        }
        assert!(capture.spill.is_some());
        let output = capture.finish(&env);
        assert!(output.len() <= 200, "output len {}", output.len());
        assert!(output.contains("[full output saved to "), "{output:?}");
        assert!(output.ends_with(']'), "{output:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn spilled_output_note_alone_respects_tiny_cap() {
        let dir = std::env::temp_dir().join(format!(
            "turnip-test-spill-tiny-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut env = env();
        env.config.set_run("tool_output_cap", Some("16"));
        let mut capture = ForegroundOutput {
            bytes: Vec::new(),
            spill: None,
            spill_dir: dir.join("spill"),
            owner: None,
        };
        capture.push(&vec![b'x'; FOREGROUND_MEMORY_LIMIT + 10]);
        let output = capture.finish(&env);
        assert!(output.len() <= 16, "output len {}", output.len());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn foreground_spill_is_removed_with_its_owner() {
        let dir = std::env::temp_dir().join(format!(
            "turnip-test-spill-owner-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = JobStore::new(dir.clone());
        let spill_path = {
            let mut capture = ForegroundOutput {
                bytes: Vec::new(),
                spill: None,
                spill_dir: dir.join("spill"),
                owner: Some(&store),
            };
            capture.push(&vec![b'y'; FOREGROUND_MEMORY_LIMIT + 10]);
            let (path, _) = capture.spill.as_ref().unwrap();
            let path = path.clone();
            assert!(path.exists());
            path
        };
        assert!(spill_path.exists());
        drop(store);
        assert!(!spill_path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
