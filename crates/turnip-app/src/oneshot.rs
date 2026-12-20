//! One-shot mode (`turnip -p "..."`): run a single agent turn with tools and
//! print the assistant's answer plainly on stdout, keeping stdout clean for
//! piping. `--json` prints the conversation as JSONL records instead.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use turnip_core::agent::{self, TurnHooks, TurnOutcome};
use turnip_core::item::usage_totals;
use turnip_core::provider::{AbortSignal, StreamEvent};
use turnip_core::session::{self, SessionLog, SessionMeta};
use turnip_core::tools::{ToolEnv, ToolRegistry};

use crate::bootstrap::{App, recording_enabled};

/// Hooks that print streamed text on stdout and tool noise on stderr;
/// JSON mode keeps stdout to records only.
struct OneshotHooks {
    json: bool,
    signal: AbortSignal,
}

static SIGINT_RECEIVED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_sigint(_signal: libc::c_int) {
    SIGINT_RECEIVED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
struct SigintGuard {
    previous: libc::sighandler_t,
}

#[cfg(unix)]
impl SigintGuard {
    fn install() -> SigintGuard {
        let previous = unsafe {
            libc::signal(
                libc::SIGINT,
                handle_sigint as *const () as libc::sighandler_t,
            )
        };
        SigintGuard { previous }
    }
}

#[cfg(unix)]
impl Drop for SigintGuard {
    fn drop(&mut self) {
        if self.previous != libc::SIG_ERR {
            unsafe {
                libc::signal(libc::SIGINT, self.previous);
            }
        }
    }
}

impl OneshotHooks {
    fn check_interrupt(&mut self) -> bool {
        if SIGINT_RECEIVED.load(Ordering::SeqCst) {
            self.signal.abort();
            true
        } else {
            false
        }
    }
}

impl TurnHooks for OneshotHooks {
    fn on_event(&mut self, event: &StreamEvent) -> bool {
        if self.check_interrupt() {
            return false;
        }
        match event {
            StreamEvent::TextDelta { text } if !self.json => {
                let mut stdout = std::io::stdout();
                let _ = stdout.write_all(text.as_bytes());
                let _ = stdout.flush();
            }
            StreamEvent::ToolCallStart { name, .. } if !self.json => {
                let mut stderr = std::io::stderr();
                let _ = writeln!(stderr, "── {name}");
            }
            StreamEvent::Retry {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } if !self.json => {
                let mut stderr = std::io::stderr();
                let _ = writeln!(
                    stderr,
                    "retrying (attempt {attempt}/{max_attempts}) in {delay_ms} ms"
                );
            }
            _ => {}
        }
        true
    }

    fn tick(&mut self) -> bool {
        !self.check_interrupt()
    }
}

/// Run one prompt to completion. Returns the process exit code.
pub fn run(app: &mut App, prompt: String) -> i32 {
    let Some(provider) = app.provider.take() else {
        eprintln!("turnip: no provider available — set TURNIP_PROVIDER or configure one");
        return 1;
    };
    let tools = ToolRegistry::new(ToolEnv {
        cwd: app.cwd.clone(),
        config: app.config.clone(),
    });
    let mut session = app.build_session(provider.as_ref(), &tools);
    if session.model.is_none() {
        eprintln!("turnip: no model selected — pass --model or set TURNIP_MODEL");
        return 1;
    }
    let items_baseline = session.items.len();
    session.add_user(prompt);
    SIGINT_RECEIVED.store(false, Ordering::SeqCst);
    let signal = AbortSignal::new();
    let mut hooks = OneshotHooks {
        json: app.json,
        signal: signal.clone(),
    };
    #[cfg(unix)]
    let _sigint_guard = SigintGuard::install();
    let outcome = agent::run_user_turn(
        &mut session,
        provider.as_ref(),
        &tools,
        &app.config,
        &mut hooks,
        &signal,
    );

    // Record the turn in the session file, and print the resume hint on
    // stderr so stdout stays pipeable.
    let mut resume_hint = String::new();
    if recording_enabled(&app.config, provider.is_local()) {
        let log = match app.session_log.take() {
            Some(log) => Some(log),
            None => SessionLog::open(
                &session.provider_id,
                session.model.as_deref(),
                session.model_label.as_deref(),
                session.effort.as_deref(),
            ),
        };
        if let Some(mut log) = log {
            log.begin();
            log.append(&session.items);
            log.user_turn(session.last_user_turn_ms);
            log.flush();
            resume_hint = format!("turnip --resume {}", log.path().display());
            app.session_log = Some(log);
        }
    }

    if !app.json {
        let _ = std::io::stdout().write_all(b"\n");
    }

    match &outcome {
        TurnOutcome::Done | TurnOutcome::MaxTurns => {
            if app.json {
                print_json_records(&session, items_baseline);
            }
            if !resume_hint.is_empty() {
                eprintln!("resume with: {resume_hint}");
            }
            0
        }
        TurnOutcome::Interrupted => 130,
        TurnOutcome::Error(message) => {
            eprintln!("turnip: {message}");
            1
        }
    }
}

/// Print the conversation as JSONL: a session header, then every record.
fn print_json_records(session: &turnip_core::AgentSession, baseline: usize) {
    let header = session::header_json(
        &SessionMeta {
            id: session.session_id.clone(),
            cwd: std::env::current_dir()
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_default(),
            provider: Some(session.provider_id.clone()),
            model: session.model.clone(),
            model_label: session.model_label.clone(),
            effort: session.effort.clone(),
        },
        None,
    );
    println!("{header}");
    for item in &session.items[baseline.min(session.items.len())..] {
        if let Ok(line) = serde_json::to_string(item) {
            println!("{line}");
        }
    }
    let totals = usage_totals(session.items.iter().chain(session.retired.iter()));
    let footer = serde_json::json!({
        "type": "usage_summary",
        "usage": totals,
        "worked_ms": session.worked_ms,
    });
    println!("{footer}");
}
