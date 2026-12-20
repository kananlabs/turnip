//! Background bash jobs and the `job` tool that manages them.
//!
//! Each job writes its combined output to a spill file under the working
//! directory's session bucket; reads are incremental through a per-job
//! cursor so a chatty job never has to be buffered in memory in full.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::bash::terminate_child;
use super::{cap_output, Tool, ToolEnv, ToolIo};
use crate::provider::{ToolDef, ToolParam};
use crate::text;

/// Longest output kept in a job's spill file; further bytes are drained
/// from the pipes but not stored.
const JOB_OUTPUT_CAP_BYTES: u64 = 64 * 1024 * 1024;
/// Ended jobs retained for inspection before the oldest are pruned.
const ENDED_JOB_RETENTION: usize = 16;
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Directory holding spill files for a working directory.
pub(crate) fn jobs_dir(cwd: &Path) -> PathBuf {
    crate::session::bucket_dir(cwd)
        .map(|dir| dir.join("jobs"))
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "turnip-jobs-{}",
                crate::session::bucket_for(cwd)
            ))
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobState {
    Running,
    Exited(i32),
    Stopped,
    TimedOut,
}

impl JobState {
    fn is_running(self) -> bool {
        self == JobState::Running
    }

    fn describe(self) -> String {
        match self {
            JobState::Running => "running".into(),
            JobState::Exited(code) => format!("exited {code}"),
            JobState::Stopped => "stopped".into(),
            JobState::TimedOut => "timed out".into(),
        }
    }
}

struct OutputFile {
    file: File,
    written: u64,
    total: u64,
}

impl OutputFile {
    fn create(path: &Path) -> io::Result<OutputFile> {
        let file = crate::private::create_private_read_write(path)?;
        Ok(OutputFile {
            file,
            written: 0,
            total: 0,
        })
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        if self.written >= JOB_OUTPUT_CAP_BYTES {
            return;
        }
        let remaining = (JOB_OUTPUT_CAP_BYTES - self.written) as usize;
        let slice = &bytes[..bytes.len().min(remaining)];
        if self.file.write_all(slice).is_ok() {
            self.written += slice.len() as u64;
        }
    }

    fn read_from(&mut self, offset: u64, limit: usize) -> io::Result<(Vec<u8>, u64)> {
        let start = offset.min(self.written);
        let available = (self.written - start).min(limit as u64) as usize;
        self.file.flush()?;
        self.file.seek(SeekFrom::Start(start))?;
        let mut buffer = vec![0u8; available];
        if available > 0 {
            self.file.read_exact(&mut buffer)?;
        }
        Ok((buffer, start + available as u64))
    }
}

struct Job {
    id: u32,
    command: String,
    output: Arc<Mutex<OutputFile>>,
    output_path: PathBuf,
    cursor: Mutex<u64>,
    child: Mutex<Child>,
    state: Mutex<JobState>,
    readers: Arc<AtomicUsize>,
    timeout_ms: Option<u64>,
    started: Instant,
}

impl Job {
    fn state(&self) -> JobState {
        *self.state.lock().unwrap()
    }

    fn status_line(&self) -> String {
        let state = self.state();
        let (written, total) = {
            let output = self.output.lock().unwrap();
            (output.written, output.total)
        };
        let bytes = if total > written {
            format!("{written} of {total} bytes, capped at 64 MiB")
        } else {
            format!("{total} bytes")
        };
        format!(
            "job {}: {} — `{}` ({bytes}, file {})",
            self.id,
            state.describe(),
            self.command.replace('\n', " "),
            self.output_path.display()
        )
    }

    /// Read output after the last cursor, returning the text, the new cursor,
    /// the job state, and whether more stored output remains.
    fn read_new(&self, limit: usize) -> (Vec<u8>, u64, JobState, bool) {
        let mut cursor = self.cursor.lock().unwrap();
        let mut output = self.output.lock().unwrap();
        let (bytes, next) = output
            .read_from(*cursor, limit)
            .unwrap_or_else(|_| (Vec::new(), *cursor));
        *cursor = next;
        let remaining = next < output.written;
        (bytes, next, self.state(), remaining)
    }
}

/// Shared table of background jobs for one tool registry/session.
pub struct JobStore {
    cwd: PathBuf,
    inner: Mutex<StoreInner>,
}

struct StoreInner {
    next_id: u32,
    jobs: HashMap<u32, Arc<Job>>,
    foreground_spills: Vec<PathBuf>,
}

impl JobStore {
    pub fn new(cwd: PathBuf) -> JobStore {
        JobStore {
            cwd,
            inner: Mutex::new(StoreInner {
                next_id: 1,
                jobs: HashMap::new(),
                foreground_spills: Vec::new(),
            }),
        }
    }

    /// Adopt a foreground spill file so it is removed when this tool registry
    /// is dropped.
    pub(crate) fn track_foreground_spill(&self, path: &Path) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.foreground_spills.push(path.to_path_buf());
    }

    pub(crate) fn spawn(
        &self,
        command: &str,
        mut child: Child,
        timeout_ms: Option<u64>,
    ) -> Result<u32, String> {
        let dir = jobs_dir(&self.cwd);
        crate::private::ensure_private_dir(&dir)
            .map_err(|error| format!("cannot create jobs directory: {error}"))?;
        let mut inner = self.inner.lock().unwrap();
        let id = inner.next_id;
        inner.next_id += 1;
        let output_path = dir.join(format!("job-{id}.log"));
        let output = match OutputFile::create(&output_path) {
            Ok(output) => output,
            Err(error) => {
                terminate_child(&mut child);
                return Err(format!("cannot create job output file: {error}"));
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let output = Arc::new(Mutex::new(output));
        let readers = Arc::new(AtomicUsize::new(0));
        let job = Arc::new(Job {
            id,
            command: command.to_string(),
            output,
            output_path,
            cursor: Mutex::new(0),
            child: Mutex::new(child),
            state: Mutex::new(JobState::Running),
            readers: Arc::clone(&readers),
            timeout_ms,
            started: Instant::now(),
        });
        inner.jobs.insert(id, Arc::clone(&job));
        prune_ended(&mut inner);
        drop(inner);

        if let Some(pipe) = stdout {
            readers.fetch_add(1, Ordering::SeqCst);
            spawn_reader(pipe, Arc::clone(&job.output), Arc::clone(&readers));
        }
        if let Some(pipe) = stderr {
            readers.fetch_add(1, Ordering::SeqCst);
            spawn_reader(pipe, Arc::clone(&job.output), Arc::clone(&readers));
        }
        spawn_monitor(job);
        Ok(id)
    }

    fn get(&self, id: u32) -> Option<Arc<Job>> {
        self.inner.lock().unwrap().jobs.get(&id).cloned()
    }

    fn all(&self) -> Vec<Arc<Job>> {
        let inner = self.inner.lock().unwrap();
        let mut jobs: Vec<Arc<Job>> = inner.jobs.values().cloned().collect();
        jobs.sort_by_key(|job| job.id);
        jobs
    }
}

impl Drop for JobStore {
    fn drop(&mut self) {
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        for job in inner.jobs.values() {
            let running = job.state.lock().map(|state| state.is_running()).unwrap_or(false);
            if running {
                if let Ok(mut child) = job.child.lock() {
                    terminate_child(&mut child);
                }
            }
            let _ = fs::remove_file(&job.output_path);
        }
        for path in &inner.foreground_spills {
            let _ = fs::remove_file(path);
        }
    }
}

fn prune_ended(inner: &mut StoreInner) {
    let mut ended: Vec<(u32, PathBuf)> = inner
        .jobs
        .iter()
        .filter(|(_, job)| !job.state().is_running())
        .map(|(id, job)| (*id, job.output_path.clone()))
        .collect();
    ended.sort_by_key(|(id, _)| *id);
    while ended.len() > ENDED_JOB_RETENTION {
        let (id, path) = ended.remove(0);
        inner.jobs.remove(&id);
        let _ = fs::remove_file(path);
    }
}

fn spawn_reader<R: Read + Send + 'static>(
    mut pipe: R,
    output: Arc<Mutex<OutputFile>>,
    readers: Arc<AtomicUsize>,
) {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8 * 1024];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut output) = output.lock() {
                        output.push(&chunk[..n]);
                    }
                }
            }
        }
        readers.fetch_sub(1, Ordering::SeqCst);
    });
}

fn spawn_monitor(job: Arc<Job>) {
    std::thread::spawn(move || {
        let deadline = job
            .timeout_ms
            .map(|ms| job.started + Duration::from_millis(ms));
        loop {
            let status = {
                let mut child = job.child.lock().unwrap();
                match child.try_wait() {
                    Ok(Some(status)) => Some(Some(status)),
                    Ok(None) => None,
                    Err(_) => Some(None),
                }
            };
            if let Some(status) = status {
                // Give the pipe readers a moment to drain bytes written just
                // before the process exited, so the final state is not
                // observable before the tail of its output.
                let grace = Instant::now() + Duration::from_millis(500);
                while job.readers.load(Ordering::SeqCst) > 0 && Instant::now() < grace {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let mut state = job.state.lock().unwrap();
                if *state == JobState::Running {
                    *state = JobState::Exited(
                        status.and_then(|status| status.code()).unwrap_or(-1),
                    );
                }
                break;
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                let timed_out = {
                    let mut state = job.state.lock().unwrap();
                    if state.is_running() {
                        *state = JobState::TimedOut;
                        true
                    } else {
                        false
                    }
                };
                if timed_out {
                    let mut child = job.child.lock().unwrap();
                    terminate_child(&mut child);
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    });
}

pub struct JobTool {
    pub env: ToolEnv,
    pub jobs: Arc<JobStore>,
}

impl Tool for JobTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "job",
            description: "Inspect or control background bash jobs started with `bash` and \
                `background: true`. Actions: `status` (one job by id, or all jobs), `output` \
                (new output since the last read), `wait` (wait for completion or timeout, then \
                read new output), and `stop` (terminate a running job).",
            params: &[
                ToolParam {
                    name: "action",
                    r#type: "string",
                    item_type: None,
                    description: "One of: status, output, wait, stop.",
                    required: true,
                },
                ToolParam {
                    name: "id",
                    r#type: "integer",
                    item_type: None,
                    description: "Job number. Required for output, wait, and stop; optional for status.",
                    required: false,
                },
                ToolParam {
                    name: "timeout_seconds",
                    r#type: "integer",
                    item_type: None,
                    description: "Wait timeout in seconds (default 30, max 300).",
                    required: false,
                },
            ],
        }
    }

    fn run(&self, args: &Value, io: &mut ToolIo) -> String {
        let Some(action) = args.get("action").and_then(Value::as_str) else {
            return "error: 'action' is required".into();
        };
        match action {
            "status" => {
                if let Some(id) = args.get("id").and_then(Value::as_u64) {
                    return match self.jobs.get(id as u32) {
                        Some(job) => job.status_line(),
                        None => format!("error: no background job {id}"),
                    };
                }
                let jobs = self.jobs.all();
                if jobs.is_empty() {
                    "no background jobs".into()
                } else {
                    jobs.iter()
                        .map(|job| job.status_line())
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            "output" => {
                let Some(id) = args.get("id").and_then(Value::as_u64) else {
                    return "error: 'id' is required for output".into();
                };
                let Some(job) = self.jobs.get(id as u32) else {
                    return format!("error: no background job {id}");
                };
                format_output(&self.env, &job)
            }
            "wait" => {
                let Some(id) = args.get("id").and_then(Value::as_u64) else {
                    return "error: 'id' is required for wait".into();
                };
                let Some(job) = self.jobs.get(id as u32) else {
                    return format!("error: no background job {id}");
                };
                let seconds = args
                    .get("timeout_seconds")
                    .and_then(Value::as_i64)
                    .unwrap_or(30)
                    .clamp(1, 300) as u64;
                let deadline = Instant::now() + Duration::from_secs(seconds);
                let mut timed_out = false;
                while job.state().is_running() {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        break;
                    }
                    if !io.tick() {
                        io.interrupted = true;
                        return format!("error: interrupted while waiting for job {id}");
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
                let mut output = format_output(&self.env, &job);
                if timed_out {
                    output.push_str(&format!(
                        "\n[job {id} still running after {seconds}s]"
                    ));
                }
                output
            }
            "stop" => {
                let Some(id) = args.get("id").and_then(Value::as_u64) else {
                    return "error: 'id' is required for stop".into();
                };
                let Some(job) = self.jobs.get(id as u32) else {
                    return format!("error: no background job {id}");
                };
                let stopped = {
                    let mut state = job.state.lock().unwrap();
                    if state.is_running() {
                        *state = JobState::Stopped;
                        true
                    } else {
                        false
                    }
                };
                if !stopped {
                    return format!("job {id} is already {}", job.state().describe());
                }
                let mut child = job.child.lock().unwrap();
                terminate_child(&mut child);
                drop(child);
                format!("stopped job {id}")
            }
            other => format!(
                "error: unknown job action '{other}' (expected status, output, wait, or stop)"
            ),
        }
    }
}

fn format_output(env: &ToolEnv, job: &Job) -> String {
    let limit = env.config.size_or("tool_output_cap", 50 * 1024) as usize;
    let (bytes, _cursor, state, remaining) = job.read_new(limit);
    let text = text::sanitize_utf8(&bytes);
    if text.is_empty() {
        return if state.is_running() {
            format!("(no new output from job {}; still running)", job.id)
        } else {
            format!("(no new output; {})", job.status_line())
        };
    }
    let mut output = cap_output(env, &text);
    if remaining {
        output.push_str("\n[more output available; call output again]");
    } else if !state.is_running() {
        output.push('\n');
        output.push_str(&job.status_line());
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::tools::{ToolRegistry, ToolEnv};
    use serde_json::json;

    fn registry() -> ToolRegistry {
        let cwd = std::env::temp_dir().join(format!(
            "turnip-test-jobs-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&cwd).unwrap();
        ToolRegistry::new(ToolEnv {
            cwd,
            config: Config::default(),
        })
    }

    #[test]
    fn starts_waits_reads_and_stops_background_jobs() {
        let registry = registry();
        let mut io = ToolIo::quiet();
        let started = registry.dispatch(
            "bash",
            &json!({"command": "printf 'hello '; sleep 0.1; printf 'world'", "background": true})
                .to_string(),
            &mut io,
        );
        assert!(started.contains("Started background job 1"), "{started}");
        let waited = registry.dispatch(
            "job",
            &json!({"action": "wait", "id": 1, "timeout_seconds": 5}).to_string(),
            &mut io,
        );
        assert!(waited.contains("hello world"), "{waited}");
        assert!(waited.contains("exited 0"), "{waited}");
        let again = registry.dispatch(
            "job",
            &json!({"action": "output", "id": 1}).to_string(),
            &mut io,
        );
        assert!(again.contains("no new output"), "{again}");

        let started = registry.dispatch(
            "bash",
            &json!({"command": "sleep 30", "background": true}).to_string(),
            &mut io,
        );
        assert!(started.contains("Started background job 2"), "{started}");
        let stopped = registry.dispatch(
            "job",
            &json!({"action": "stop", "id": 2}).to_string(),
            &mut io,
        );
        assert_eq!(stopped, "stopped job 2");
        let waited = registry.dispatch(
            "job",
            &json!({"action": "wait", "id": 2, "timeout_seconds": 5}).to_string(),
            &mut io,
        );
        assert!(waited.contains("stopped"), "{waited}");
    }

    #[test]
    fn lists_jobs_and_reports_unknown_ids() {
        let registry = registry();
        let mut io = ToolIo::quiet();
        let status = registry.dispatch(
            "job",
            &json!({"action": "status"}).to_string(),
            &mut io,
        );
        assert_eq!(status, "no background jobs");
        let missing = registry.dispatch(
            "job",
            &json!({"action": "output", "id": 99}).to_string(),
            &mut io,
        );
        assert!(missing.starts_with("error: no background job 99"));
    }
}
