//! The interactive REPL: input editing, slash commands, streaming rendering
//! with a live region over native scrollback, pickers, and session
//! management.

use std::path::Path;
use std::time::{Duration, Instant};

use turnip_core::agent::{self, TurnHooks, TurnOutcome, compact};
use turnip_core::config::TriState;
use turnip_core::item::{Item, StreamUsage, usage_totals};
use turnip_core::provider::{AbortSignal, Provider, ProviderDescriptor, StreamEvent};
use turnip_core::session::{self, SessionLog};
use turnip_core::tools::{ToolEnv, ToolRegistry};
use turnip_core::{AgentSession, Config};

use crate::bootstrap::{App, recording_enabled};
use crate::term::{LineEditor, LineStyle, PROMPT, StyledLine, Terminal, markdown, picker};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Minimum interval between stream-driven repaints.
const STREAM_FRAME: Duration = Duration::from_millis(30);
/// Spinner frame interval.
const SPINNER_INTERVAL_MS: u128 = 90;
const REASONING_TAIL_LINES: usize = 4;

/// Thinking traces are rendered as a dim italic aside.
fn reasoning_style() -> LineStyle {
    LineStyle {
        dim: true,
        italic: true,
        ..Default::default()
    }
}

/// Format a completed reasoning block as an aside so it is visually
/// distinct from assistant prose and preserved in scrollback.
fn reasoning_block_lines(text: &str, width: usize) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    let body_width = width.max(1);
    let style = reasoning_style();
    for raw in text.trim_matches('\n').split('\n') {
        if raw.trim().is_empty() {
            lines.push(StyledLine::styled("", style));
            continue;
        }
        for row in turnip_core::text::wrap_line(raw, body_width) {
            lines.push(StyledLine::styled(row, style));
        }
    }
    lines
}

/// Show the newest few lines of an in-progress reasoning block in the live
/// region, using the same style as the committed block.
fn reasoning_preview_lines(text: &str, width: usize) -> Vec<StyledLine> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let style = reasoning_style();
    let body_width = width.max(1);
    let tail: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(REASONING_TAIL_LINES)
        .collect();
    for line in tail.into_iter().rev() {
        lines.push(StyledLine::styled(
            turnip_core::text::truncate_columns(line, body_width),
            style,
        ));
    }
    lines
}

/// The stream channels that write to the scrollback during a turn. Blocks
/// of different kinds are separated by exactly one blank line, whatever
/// the chunk boundaries cut them at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    Assistant,
    Reasoning,
    Tool,
}

/// The interactive frontend.
pub struct Repl {
    terminal: Terminal,
    editor: LineEditor,
    provider: Box<dyn Provider>,
    session: AgentSession,
    tools: ToolRegistry,
    config: Config,
    cwd: std::path::PathBuf,
    session_log: Option<SessionLog>,
    state: RenderState,
    /// Prompt submitted while a turn was running; sent right after it.
    queued_prompt: Option<String>,
    quit: bool,
    markdown: bool,
    show_reasoning: bool,
}

/// Streaming render state, reused across turns.
struct RenderState {
    stream_text: String,
    flushed_chars: usize,
    /// Active reasoning block; rendered as a live tail and committed once at
    /// a turn/tool/message boundary.
    reasoning_text: String,
    tool: Option<ToolView>,
    status_note: Option<String>,
    turn_started: Instant,
    turn_usage: Option<StreamUsage>,
    /// Last spinner frame painted.
    spinner: usize,
    dirty: bool,
    interrupted: bool,
    last_render: Option<Instant>,
    /// Channel of the block that wrote to the scrollback last, and whether
    /// it ended on a blank line.
    last_channel: Option<Channel>,
    last_blank: bool,
}

struct ToolView {
    name: String,
    argument: String,
    output: String,
}

impl RenderState {
    fn new() -> RenderState {
        RenderState {
            stream_text: String::new(),
            flushed_chars: 0,
            reasoning_text: String::new(),
            tool: None,
            status_note: None,
            turn_started: Instant::now(),
            turn_usage: None,
            spinner: 0,
            dirty: true,
            interrupted: false,
            last_render: None,
            last_channel: None,
            last_blank: false,
        }
    }

    fn reset_turn(&mut self) {
        self.stream_text.clear();
        self.flushed_chars = 0;
        self.reasoning_text.clear();
        self.tool = None;
        self.status_note = None;
        self.turn_usage = None;
        self.spinner = 0;
        self.dirty = true;
        self.interrupted = false;
        self.turn_started = Instant::now();
        self.last_render = None;
        self.last_channel = None;
        self.last_blank = false;
    }
}

impl Repl {
    /// Build the REPL, resolving provider and model through pickers when
    /// configuration leaves them unset.
    pub fn start(mut app: App) -> Result<Repl, String> {
        let mut terminal = Terminal::new().map_err(|e| format!("cannot enter raw mode: {e}"))?;

        // Resolve the provider interactively when nothing was selected.
        let provider = match app.provider.take() {
            Some(provider) => provider,
            None => {
                let transport = turnip_core::provider::registry::transport_from_config(&app.config);
                let mut available = Vec::new();
                for descriptor in turnip_core::provider::registry::descriptors(&app.config) {
                    let status = turnip_core::provider::registry::availability(
                        &app.config,
                        &descriptor,
                        &transport,
                    );
                    available.push(picker::PickerItem {
                        id: descriptor.id.clone(),
                        label: descriptor.display_name.clone(),
                        detail: status.err(),
                    });
                }
                if available.is_empty() {
                    return Err("no providers configured".into());
                }
                let Some(id) = picker::pick(&mut terminal, "Choose a provider", available, "")
                    .ok()
                    .flatten()
                else {
                    return Err("no provider selected".into());
                };
                app.config.set_run("provider", Some(&id));
                app.select_provider()?;
                app.provider
                    .take()
                    .ok_or_else(|| format!("cannot construct provider '{id}'"))?
            }
        };
        print_banner(&mut terminal, &app);

        let cwd = app.cwd.clone();
        let config = app.config.clone();
        let history = session::history_read(&cwd);
        let tools = ToolRegistry::new(ToolEnv {
            cwd: cwd.clone(),
            config: config.clone(),
        });
        let session = app.build_session(provider.as_ref(), &tools);
        let mut repl = Repl {
            terminal,
            editor: LineEditor::new(history),
            provider,
            session,
            tools,
            config,
            cwd,
            session_log: app.session_log.take(),
            state: RenderState::new(),
            queued_prompt: None,
            quit: false,
            markdown: app.config.bool_or("markdown", true),
            show_reasoning: app.config.bool_or("show_reasoning", true),
        };

        // Resolve the model through a picker when still unset.
        if repl.session.model.is_none() {
            repl.pick_model()?;
        }
        repl.maybe_run_setup()?;

        // hax records every conversation: attach a fresh session log when
        // recording is on and nothing was resumed or forked. The file is
        // materialized lazily on the first recorded item, so an idle REPL
        // leaves no file behind.
        if repl.session_log.is_none() && recording_enabled(&repl.config, repl.provider.is_local()) {
            repl.session_log = SessionLog::open(
                &repl.session.provider_id,
                repl.session.model.as_deref(),
                repl.session.model_label.as_deref(),
                repl.session.effort.as_deref(),
            );
        }
        Ok(repl)
    }

    fn maybe_run_setup(&mut self) -> Result<(), String> {
        if self.config.resolve("setup_done").is_some() {
            return Ok(());
        }
        let outcome = crate::settings_editor::run(&mut self.terminal, &mut self.config)?;
        if outcome.changed.is_empty() {
            self.push_note("setup complete");
        } else {
            self.push_note(&format!("saved: {}", outcome.changed.join(", ")));
        }
        self.session.rebuild_system_prompt(&self.config, &self.cwd);
        Ok(())
    }

    pub fn run(mut self) -> i32 {
        let code = self.main_loop();
        // Final flush of the session log.
        if let Some(log) = &mut self.session_log {
            log.flush();
        }
        code
    }

    fn main_loop(&mut self) -> i32 {
        self.render_idle();
        while !self.quit {
            match self.terminal.wait_event(crate::term::POLL_INTERVAL) {
                Ok(Some(crate::term::TermEvent::Key(key))) => {
                    if self
                        .editor
                        .handle_key(&key, &mut self.terminal)
                        .unwrap_or(false)
                    {
                        if self.editor.quit_requested {
                            return 0;
                        }
                        let line = self.editor.take();
                        if !self.submit(line) {
                            return 0;
                        }
                    }
                }
                Ok(Some(crate::term::TermEvent::Paste(text))) => self.editor.insert_str(&text),
                Ok(Some(crate::term::TermEvent::Resize)) => {}
                // Nothing changed; do not repaint on poll timeouts.
                Ok(None) => continue,
                Err(_) => return 1,
            }
            while let Some(prompt) = self.queued_prompt.take() {
                // Input typed during the previous turn: slash commands run
                // as commands, other text starts the next turn.
                if !self.submit(prompt) {
                    return 0;
                }
            }
            self.render_idle();
        }
        0
    }

    /// Handle a submitted line. Returns false when the REPL should exit.
    fn submit(&mut self, line: String) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            // Empty submit: continue an interrupted or capped turn.
            match self.session.resume_tail() {
                turnip_core::agent::ResumeTail::Empty => {}
                _ => self.run_turn(),
            }
            return !self.quit;
        }
        if let Some(command) = trimmed.strip_prefix('/') {
            return self.slash(command.trim());
        }
        if trimmed == "quit" || trimmed == "exit" {
            return false;
        }
        self.submit_prompt(line);
        !self.quit
    }

    fn submit_prompt(&mut self, prompt: String) {
        let expanded = expand_mentions(&prompt, &self.cwd);
        self.session.add_user(expanded.clone());
        if let Some(log) = &mut self.session_log {
            log.append(&self.session.items);
        }
        let history = session::history_append(&self.cwd, &expanded);
        self.editor.history = history;
        // Echo the turn into the scrollback — one separating blank line,
        // then the prompt marked like the input line — so user turns stay
        // visible and read apart from the assistant stream, tool blocks,
        // and reasoning that follow.
        let accent = LineStyle {
            accent: true,
            ..Default::default()
        };
        let mut echo = vec![StyledLine::plain("")];
        for (index, line) in expanded.split('\n').enumerate() {
            let marker = if index == 0 { PROMPT } else { "  " };
            echo.push(StyledLine::styled(format!("{marker}{line}"), accent));
        }
        let _ = self.terminal.push_lines(&echo);
        self.run_turn();
    }

    /// Run one agent turn with live rendering.
    fn run_turn(&mut self) {
        self.state.reset_turn();
        let _ = self.terminal.hide_cursor();
        let (markdown, show_reasoning) = (self.markdown, self.show_reasoning);
        // Cancellation is per turn: Ctrl+C must not poison later prompts.
        let signal = AbortSignal::new();

        let outcome = {
            let Repl {
                provider,
                tools,
                config,
                session,
                terminal,
                editor,
                state,
                queued_prompt,
                ..
            } = self;
            let mut renderer = TurnRenderer {
                terminal,
                editor,
                state,
                signal: &signal,
                queued_prompt,
                markdown,
                show_reasoning,
                pending: Vec::new(),
            };
            let outcome = agent::run_user_turn(
                session,
                provider.as_ref(),
                tools,
                config,
                &mut renderer,
                &signal,
            );
            renderer.finish(outcome)
        };

        let _ = self.terminal.show_cursor();

        match outcome {
            TurnOutcome::Done | TurnOutcome::MaxTurns => {
                if matches!(outcome, TurnOutcome::MaxTurns) {
                    self.push_note(
                        "── tool round-trip limit reached; submit an empty line to continue ──",
                    );
                }
            }
            TurnOutcome::Interrupted => {
                self.push_note("(interrupted)");
            }
            TurnOutcome::Error(message) => {
                self.push_line(StyledLine::styled(
                    message,
                    LineStyle {
                        error: true,
                        ..Default::default()
                    },
                ));
            }
        }

        if let Some(log) = &mut self.session_log {
            log.append(&self.session.items);
            log.user_turn(self.session.last_user_turn_ms);
            log.flush();
        }
    }

    /// Push a finished line into the scrollback and redraw the input area.
    fn push_line(&mut self, line: StyledLine) {
        let _ = self.terminal.push_lines(&[line]);
    }

    fn push_note(&mut self, text: &str) {
        self.push_line(StyledLine::styled(
            text,
            LineStyle {
                dim: true,
                ..Default::default()
            },
        ));
    }

    /// Render the idle input region: prompt line(s) plus footer.
    fn render_idle(&mut self) {
        let (width, height) = self.terminal.size();
        let (mut lines, (row, column)) = self.editor.view(width, height.saturating_sub(1));
        if height > 1 {
            lines.push(self.footer_line(width));
        }
        let _ = self
            .terminal
            .render_region_at(&lines, row as u16, column as u16);
    }

    fn footer_line(&self, width: usize) -> StyledLine {
        let model = self
            .session
            .model_label
            .clone()
            .or_else(|| self.session.model.clone())
            .unwrap_or_default();
        let effort = self
            .session
            .effort
            .as_deref()
            .map(|e| format!(" · {e}"))
            .unwrap_or_default();
        let totals = usage_totals(self.session.items.iter().chain(self.session.retired.iter()));
        let tokens = format_tokens(&totals);
        let left = format!("{} · {model}{effort}", self.session.provider_label);
        let right = if tokens.is_empty() {
            String::new()
        } else {
            format!("  {tokens}")
        };
        let hint = "  /help for commands";
        let mut text = format!("{left}{right}");
        let room = width.saturating_sub(turnip_core::text::str_width(&text) + hint.len());
        if room > 2 {
            text.push_str(&" ".repeat(room));
            text.push_str(hint);
        }
        StyledLine::styled(
            turnip_core::text::truncate_columns(
                &turnip_core::text::sanitize_str(&text).replace('\n', " "),
                width,
            ),
            LineStyle {
                dim: true,
                ..Default::default()
            },
        )
    }

    /// Interactive model resolution.
    fn pick_model(&mut self) -> Result<(), String> {
        let models = self
            .provider
            .list_models()
            .map_err(|error| format!("cannot list models: {error}"))?;
        if models.is_empty() {
            return Err("no models available".into());
        }
        let sort = !matches!(self.config.tristate_or("sort_models"), Some(TriState::Off));
        let mut models = models;
        if sort {
            models.sort_by(|a, b| turnip_core::model::compare_model_ids(&a.id, &b.id));
        }
        let items: Vec<picker::PickerItem> = models
            .iter()
            .map(|model| picker::PickerItem {
                id: model.id.clone(),
                label: model.id.clone(),
                detail: model
                    .description
                    .clone()
                    .map(|d| turnip_core::text::truncate_columns(&d, 48)),
            })
            .collect();
        let model = picker::pick(&mut self.terminal, "Choose a model", items, "")
            .ok()
            .flatten()
            .ok_or("no model selected")?;
        self.set_model(Some(model));
        Ok(())
    }

    /// Build and activate a provider, resetting provider-bound settings when
    /// the provider actually changes.
    fn switch_provider(&mut self, descriptor: &ProviderDescriptor) -> bool {
        let switched = self.session.provider_id != descriptor.id;
        let transport = turnip_core::provider::registry::transport_from_config(&self.config);
        let Some(built) =
            turnip_core::provider::registry::build(&self.config, descriptor, transport)
        else {
            return false;
        };
        self.config.set_run("provider", Some(&descriptor.id));
        if switched {
            self.config.set_run("effort", None);
        }
        self.provider = built;
        self.session
            .reconfigure(self.provider.as_ref(), &self.config);
        self.config.set_run("model", self.session.model.as_deref());
        self.config
            .set_run("effort", self.session.effort.as_deref());
        true
    }

    /// Apply a saved setting to live REPL state that caches derived values.
    fn apply_config_change(&mut self, key: &str) {
        match key {
            "markdown" => self.markdown = self.config.bool_or("markdown", true),
            "show_reasoning" => self.show_reasoning = self.config.bool_or("show_reasoning", true),
            "system_prompt" | "system_prompt_append" | "no_agents_md" | "sidecars" => {
                self.session.rebuild_system_prompt(&self.config, &self.cwd);
            }
            "tool_output_cap" | "bash.timeout" | "bash.timeout_max" | "bash.shell"
            | "bash.env_allow" | "path.allow" | "path.deny" => {
                self.tools = ToolRegistry::new(ToolEnv {
                    cwd: self.cwd.clone(),
                    config: self.config.clone(),
                });
            }
            "no_session" => {
                let enabled = recording_enabled(&self.config, self.provider.is_local());
                if enabled && self.session_log.is_none() {
                    if let Some(mut log) = SessionLog::open(
                        &self.session.provider_id,
                        self.session.model.as_deref(),
                        self.session.model_label.as_deref(),
                        self.session.effort.as_deref(),
                    ) {
                        log.begin();
                        log.append(&self.session.items);
                        log.flush();
                        self.session_log = Some(log);
                    }
                } else if !enabled {
                    if let Some(log) = &mut self.session_log {
                        log.flush();
                    }
                    self.session_log = None;
                }
            }
            "transcript" | "http.max_retries" | "http.retry_base" | "http.idle_timeout" => {
                self.refresh_provider();
            }
            other if other.starts_with("providers.") => {
                let prefix = format!("providers.{}.", self.session.provider_id);
                if other.starts_with(&prefix) {
                    self.refresh_provider();
                }
            }
            _ => {}
        }
    }

    /// Rebuild the active provider in place after provider-related settings
    /// change, preserving the conversation and selection.
    fn refresh_provider(&mut self) {
        let id = self.session.provider_id.clone();
        if let Some(descriptor) = turnip_core::provider::registry::find(&self.config, &id) {
            let _ = self.switch_provider(&descriptor);
        }
    }

    fn set_model(&mut self, model: Option<String>) {
        self.session
            .set_model(self.provider.as_ref(), &self.config, model.clone());
        if let Some(model) = &model {
            self.config.set_run("model", Some(model));
        }
        self.config
            .set_run("effort", self.session.effort.as_deref());
        let _ = self.config.persist_selection(
            &self.session.provider_id,
            model.as_deref(),
            self.session.effort.as_deref(),
        );
        if let Some(log) = &mut self.session_log {
            log.set_meta(
                Some(&self.session.provider_id),
                self.session.model.as_deref(),
                self.session.model_label.as_deref(),
                self.session.effort.as_deref(),
            );
        }
    }

    // ---- Slash commands -------------------------------------------------

    /// Dispatch a slash command; returns false when the REPL should exit.
    fn slash(&mut self, command: &str) -> bool {
        let (name, rest) = match command.split_once(' ') {
            Some((name, rest)) => (name, rest.trim()),
            None => (command, ""),
        };
        match name {
            "quit" | "exit" => return false,
            "help" => self.cmd_help(),
            "model" => self.cmd_model(rest),
            "provider" => self.cmd_provider(rest),
            "effort" => self.cmd_effort(rest),
            "new" => self.cmd_new(),
            "clear" => {
                let _ = self.terminal.clear();
                self.state.last_render = None;
            }
            "compact" => self.cmd_compact(rest),
            "undo" => self.cmd_undo(rest),
            "resume" => self.cmd_resume(rest),
            "fork" => self.cmd_fork(rest),
            "usage" => self.cmd_usage(),
            "config" => self.cmd_config(rest),
            "session" => self.cmd_session(),
            other => self.push_line(StyledLine::styled(
                format!("unknown command /{other} — try /help"),
                LineStyle {
                    error: true,
                    ..Default::default()
                },
            )),
        }
        !self.quit
    }

    fn cmd_help(&mut self) {
        let help = [
            ("/help", "show this help"),
            ("/model [id]", "pick or switch the model"),
            ("/provider [id]", "pick or switch the provider"),
            ("/effort [level]", "pick the reasoning effort (or off)"),
            ("/new", "start a fresh conversation"),
            ("/resume", "pick a recorded session for this directory"),
            (
                "/fork [turn]",
                "branch into a new session, optionally after turn N",
            ),
            ("/undo [n]", "revert the last n user turns (default 1)"),
            (
                "/compact [note]",
                "summarize the conversation to free context",
            ),
            ("/usage", "session token and cost totals"),
            ("/session", "show the session file and its resume command"),
            (
                "/config [edit|key [value]]",
                "edit settings, or show/set a configuration value",
            ),
            ("/clear", "clear the screen"),
            ("/quit", "exit"),
            ("", "submit an empty line to continue an interrupted turn"),
            (
                "Ctrl+C",
                "interrupt the running turn; clear a draft; quit on an empty prompt",
            ),
        ];
        self.push_note("commands:");
        for (name, description) in help {
            self.push_line(StyledLine::styled(
                format!("  {name:<24} {description}"),
                LineStyle {
                    dim: true,
                    ..Default::default()
                },
            ));
        }
    }

    fn cmd_model(&mut self, rest: &str) {
        if !rest.is_empty() {
            self.set_model(Some(rest.to_string()));
            let label = self
                .session
                .model_label
                .clone()
                .unwrap_or_else(|| rest.to_string());
            self.push_note(&format!("model: {label}"));
            return;
        }
        match self.pick_model() {
            Ok(()) => {
                let label = self
                    .session
                    .model_label
                    .clone()
                    .or_else(|| self.session.model.clone())
                    .unwrap_or_default();
                self.push_note(&format!("model: {label}"));
            }
            Err(error) => self.push_line(StyledLine::styled(
                error,
                LineStyle {
                    error: true,
                    ..Default::default()
                },
            )),
        }
    }

    fn cmd_provider(&mut self, rest: &str) {
        let transport = turnip_core::provider::registry::transport_from_config(&self.config);
        let descriptors = turnip_core::provider::registry::descriptors(&self.config);
        let descriptor: Option<ProviderDescriptor> = if rest.is_empty() {
            let mut items = Vec::new();
            for candidate in &descriptors {
                let status = turnip_core::provider::registry::availability(
                    &self.config,
                    candidate,
                    &transport,
                );
                items.push(picker::PickerItem {
                    id: candidate.id.clone(),
                    label: candidate.display_name.clone(),
                    detail: status.err(),
                });
            }
            if items.is_empty() {
                self.push_line(StyledLine::styled(
                    "no providers configured",
                    LineStyle {
                        error: true,
                        ..Default::default()
                    },
                ));
                return;
            }
            let active = self.session.provider_id.clone();
            picker::pick_selected(
                &mut self.terminal,
                "Choose a provider",
                items,
                "",
                Some(&active),
            )
            .ok()
            .flatten()
            .and_then(|id| descriptors.into_iter().find(|d| d.id == id))
        } else {
            match descriptors.into_iter().find(|d| d.id == rest) {
                Some(descriptor) => Some(descriptor),
                None => {
                    self.push_line(StyledLine::styled(
                        format!("unknown provider '{rest}' — try /provider"),
                        LineStyle {
                            error: true,
                            ..Default::default()
                        },
                    ));
                    return;
                }
            }
        };
        let Some(descriptor) = descriptor else {
            return;
        };
        if !self.switch_provider(&descriptor) {
            self.push_line(StyledLine::styled(
                format!("cannot construct provider '{}'", descriptor.id),
                LineStyle {
                    error: true,
                    ..Default::default()
                },
            ));
            return;
        }
        if self.session.model.is_none() {
            let _ = self.pick_model();
        }
        let _ = self.config.persist_selection(
            &self.session.provider_id,
            self.session.model.as_deref(),
            self.session.effort.as_deref(),
        );
        if let Some(log) = &mut self.session_log {
            log.set_meta(
                Some(&self.session.provider_id),
                self.session.model.as_deref(),
                self.session.model_label.as_deref(),
                self.session.effort.as_deref(),
            );
        }
        self.push_note(&format!(
            "provider: {} · model: {}",
            self.session.provider_label,
            self.session
                .model_label
                .clone()
                .or_else(|| self.session.model.clone())
                .unwrap_or_default()
        ));
    }

    fn cmd_effort(&mut self, rest: &str) {
        let model = self.session.model.clone().unwrap_or_default();
        let levels = self.provider.list_efforts(&model);
        if rest.is_empty() {
            if levels.is_empty() {
                self.push_note("this provider takes no reasoning effort");
                return;
            }
            let mut items: Vec<picker::PickerItem> = levels
                .iter()
                .map(|level| picker::PickerItem {
                    id: level.clone(),
                    label: level.clone(),
                    detail: None,
                })
                .collect();
            items.push(picker::PickerItem {
                id: "off".into(),
                label: "off".into(),
                detail: None,
            });
            let Some(choice) = picker::pick(&mut self.terminal, "Reasoning effort", items, "")
                .ok()
                .flatten()
            else {
                return;
            };
            self.set_effort(if choice == "off" { None } else { Some(choice) });
        } else if rest == "off" {
            self.set_effort(None);
        } else if levels.is_empty() {
            self.push_note("this provider takes no reasoning effort");
        } else if levels.iter().any(|level| level == rest) {
            self.set_effort(Some(rest.to_string()));
        } else {
            self.push_line(StyledLine::styled(
                format!("unknown effort '{rest}' — accepted: {}", levels.join(", ")),
                LineStyle {
                    error: true,
                    ..Default::default()
                },
            ));
        }
    }

    fn set_effort(&mut self, effort: Option<String>) {
        self.session.effort = effort;
        self.config
            .set_run("effort", self.session.effort.as_deref());
        let _ = self.config.persist_selection(
            &self.session.provider_id,
            self.session.model.as_deref(),
            self.session.effort.as_deref(),
        );
        if let Some(log) = &mut self.session_log {
            log.set_meta(
                Some(&self.session.provider_id),
                self.session.model.as_deref(),
                self.session.model_label.as_deref(),
                self.session.effort.as_deref(),
            );
        }
        match &self.session.effort {
            Some(level) => self.push_note(&format!("effort: {level}")),
            None => self.push_note("effort: off"),
        }
    }

    fn cmd_new(&mut self) {
        self.session.reset();
        if let Some(log) = &mut self.session_log {
            log.reset(
                Some(&self.session.provider_id),
                self.session.model.as_deref(),
                self.session.model_label.as_deref(),
                self.session.effort.as_deref(),
            );
            self.session.session_id = log.meta.id.clone();
        }
        self.push_note("started a new conversation");
    }

    fn cmd_compact(&mut self, note: &str) {
        self.state.reset_turn();
        let instructions = if note.is_empty() { None } else { Some(note) };
        let (markdown, show_reasoning) = (self.markdown, self.show_reasoning);
        let signal = AbortSignal::new();
        let result = {
            let Repl {
                provider,
                config,
                session,
                terminal,
                editor,
                state,
                queued_prompt,
                ..
            } = self;
            let mut renderer = TurnRenderer {
                terminal,
                editor,
                state,
                signal: &signal,
                queued_prompt,
                markdown,
                show_reasoning,
                pending: Vec::new(),
            };
            compact::run(
                session,
                provider.as_ref(),
                config,
                &mut renderer,
                &signal,
                instructions,
            )
        };
        match result {
            Ok(true) => {
                self.push_note("── compacted ──");
                if let Some(log) = &mut self.session_log {
                    log.append(&self.session.items);
                    log.flush();
                }
            }
            Ok(false) => self.push_note("nothing to compact"),
            Err(error) => self.push_line(StyledLine::styled(
                format!("compaction failed: {error}"),
                LineStyle {
                    error: true,
                    ..Default::default()
                },
            )),
        }
    }

    fn cmd_undo(&mut self, rest: &str) {
        let count = self.session.user_turn_count();
        let undo_count: usize = if rest.is_empty() {
            1
        } else {
            match rest.parse() {
                Ok(value) => value,
                Err(_) => {
                    self.push_line(StyledLine::styled(
                        format!("invalid turn count '{rest}'"),
                        LineStyle {
                            error: true,
                            ..Default::default()
                        },
                    ));
                    return;
                }
            }
        };
        if undo_count == 0 || undo_count > count {
            self.push_note(&format!("conversation has {count} user turn(s)"));
            return;
        }
        let keep = count - undo_count;
        let cut = self.session.user_turn_cut(keep);
        if cut >= self.session.items.len() {
            self.push_note("nothing to undo");
            return;
        }
        self.session.retire(cut);
        if let Some(log) = &mut self.session_log {
            let _ = log.undo(keep, cut);
            log.append(&self.session.items);
            log.flush();
        }
        self.push_note(&format!(
            "undid {undo_count} turn(s); {} remain",
            self.session.user_turn_count()
        ));
    }

    fn cmd_resume(&mut self, rest: &str) {
        let path = if rest.is_empty() {
            let mut entries = session::list(&self.cwd);
            for entry in &mut entries {
                session::label_read(entry, 60);
            }
            if entries.is_empty() {
                self.push_note("no recorded sessions for this directory");
                return;
            }
            let items: Vec<picker::PickerItem> = entries
                .iter()
                .map(|entry| picker::PickerItem {
                    id: entry.path.to_string_lossy().into_owned(),
                    label: entry
                        .label
                        .prompt
                        .clone()
                        .unwrap_or_else(|| "(no prompt recorded)".into()),
                    detail: Some(format!(
                        "{}  {}{}",
                        session::format_mtime(entry.mtime_secs),
                        entry.label.model.clone().unwrap_or_default(),
                        entry
                            .label
                            .provider
                            .clone()
                            .map(|p| format!(" · {p}"))
                            .unwrap_or_default()
                    )),
                })
                .collect();
            match picker::pick(&mut self.terminal, "Resume a session", items, "") {
                Ok(Some(path)) => std::path::PathBuf::from(path),
                _ => return,
            }
        } else {
            std::path::PathBuf::from(rest)
        };
        let loaded = match session::load_all(&path) {
            Ok(loaded) => loaded,
            Err(error) => {
                self.push_line(StyledLine::styled(
                    error.to_string(),
                    LineStyle {
                        error: true,
                        ..Default::default()
                    },
                ));
                return;
            }
        };
        self.session.items = loaded.items;
        self.session.retired = loaded.retired;
        self.session.worked_ms = loaded.worked_ms;
        self.session.last_user_turn_ms = loaded.last_user_turn_ms;
        let meta = loaded.meta.clone();
        if let Some(provider_id) = meta.provider.as_deref()
            && provider_id != self.session.provider_id
        {
            match turnip_core::provider::registry::find(&self.config, provider_id) {
                Some(descriptor) => {
                    if !self.switch_provider(&descriptor) {
                        self.push_line(StyledLine::styled(
                            format!("cannot construct provider '{provider_id}'"),
                            LineStyle {
                                error: true,
                                ..Default::default()
                            },
                        ));
                        return;
                    }
                }
                None => self.push_note(&format!(
                    "session provider '{provider_id}' is not configured; keeping {}",
                    self.session.provider_id
                )),
            }
        }
        if let Some(model) = meta.model.clone() {
            self.set_model(Some(model));
        }
        let model = self.session.model.clone().unwrap_or_default();
        let levels = self.provider.list_efforts(&model);
        self.session.effort = meta
            .effort
            .clone()
            .filter(|effort| levels.iter().any(|level| level == effort));
        self.config
            .set_run("effort", self.session.effort.as_deref());
        self.session.session_id = meta.id.clone();
        self.session_log = if recording_enabled(&self.config, self.provider.is_local()) {
            SessionLog::resume(
                &path,
                &self.session.provider_id,
                self.session.model.as_deref(),
                self.session.model_label.as_deref(),
                self.session.effort.as_deref(),
                self.session.items.len(),
            )
        } else {
            None
        };
        let _ = self.config.persist_selection(
            &self.session.provider_id,
            self.session.model.as_deref(),
            self.session.effort.as_deref(),
        );
        self.push_note(&format!(
            "resumed {} ({} user turn(s))",
            path.display(),
            self.session.user_turn_count()
        ));
    }

    fn cmd_fork(&mut self, rest: &str) {
        if self.session_log.is_none() {
            self.push_note("session recording is off; nothing to fork");
            return;
        }
        let count = self.session.user_turn_count();
        let keep = if rest.trim().is_empty() {
            if count == 0 {
                self.push_note("conversation has no user turns to fork");
                return;
            }
            let mut items = Vec::with_capacity(count);
            let mut turn = 0usize;
            for item in self.session.context_items() {
                if !item.is_typed_prompt() {
                    continue;
                }
                turn += 1;
                let text = match item {
                    Item::User { text, .. } => text.as_str(),
                    _ => "",
                };
                let summary = turnip_core::text::prompt_summary(text, 60);
                let label = if summary.is_empty() {
                    format!("Turn {turn}: (no text)")
                } else {
                    format!("Turn {turn}: {summary}")
                };
                let detail = if turn == count {
                    format!("keep {turn}/{count} · current tip")
                } else {
                    format!("keep {turn}/{count} turns")
                };
                items.push(picker::PickerItem {
                    id: turn.to_string(),
                    label,
                    detail: Some(detail),
                });
            }
            items.reverse();
            match picker::pick(&mut self.terminal, "Fork from a turn", items, "") {
                Ok(Some(id)) => match id.parse::<usize>() {
                    Ok(keep) => keep,
                    Err(_) => return,
                },
                _ => return,
            }
        } else {
            match rest.trim().parse::<usize>() {
                Ok(keep) if (1..=count).contains(&keep) => keep,
                Ok(_) => {
                    self.push_note(&format!("conversation has {count} user turn(s)"));
                    return;
                }
                Err(_) => {
                    self.push_line(StyledLine::styled(
                        format!("invalid turn number '{}'", rest.trim()),
                        LineStyle {
                            error: true,
                            ..Default::default()
                        },
                    ));
                    return;
                }
            }
        };
        self.fork_at(keep);
    }

    fn fork_at(&mut self, keep: usize) {
        let Some(log) = &self.session_log else {
            self.push_note("session recording is off; nothing to fork");
            return;
        };
        let source = log.path().to_path_buf();
        let count = self.session.user_turn_count();
        let cut = self.session.user_turn_cut(keep);
        let meta = turnip_core::session::SessionMeta {
            id: self.session.session_id.clone(),
            cwd: self.cwd.to_string_lossy().into_owned(),
            provider: Some(self.session.provider_id.clone()),
            model: self.session.model.clone(),
            model_label: self.session.model_label.clone(),
            effort: self.session.effort.clone(),
        };
        let mut retired = self.session.retired.clone();
        retired.extend(self.session.items[cut..].iter().cloned());
        match session::fork_file(
            &source,
            &self.session.items[..cut],
            &retired,
            self.session.worked_ms,
            &meta,
        ) {
            Ok(path) => {
                if let Some(log) = SessionLog::resume(
                    &path,
                    &self.session.provider_id,
                    self.session.model.as_deref(),
                    self.session.model_label.as_deref(),
                    self.session.effort.as_deref(),
                    cut,
                ) {
                    let dropped: Vec<Item> = self.session.items.split_off(cut);
                    self.session.retired.extend(dropped);
                    self.session.session_id = log.meta.id.clone();
                    self.session_log = Some(log);
                    let suffix = if keep < count {
                        format!(" (kept {keep} of {count} turns)")
                    } else {
                        String::new()
                    };
                    self.push_note(&format!("forked into {}{suffix}", path.display()));
                } else {
                    self.push_line(StyledLine::styled(
                        format!("cannot reopen forked session {}", path.display()),
                        LineStyle {
                            error: true,
                            ..Default::default()
                        },
                    ));
                }
            }
            Err(error) => self.push_line(StyledLine::styled(
                error.to_string(),
                LineStyle {
                    error: true,
                    ..Default::default()
                },
            )),
        }
    }

    fn cmd_usage(&mut self) {
        let totals = usage_totals(self.session.items.iter().chain(self.session.retired.iter()));
        let turns = self.session.user_turn_count();
        let worked = turnip_core::text::format_elapsed(self.session.worked_ms);
        let mut lines = vec![
            format!("user turns: {turns}"),
            format!(
                "tokens in: {}  out: {}",
                totals.input_tokens.unwrap_or(0),
                totals.output_tokens.unwrap_or(0)
            ),
        ];
        if let Some(cost) = totals.cost {
            lines.push(format!("cost: ${cost:.4} (provider-reported)"));
        }
        lines.push(format!("agent time: {worked}"));
        self.push_note("session:");
        for line in lines {
            self.push_line(StyledLine::styled(
                format!("  {line}"),
                LineStyle {
                    dim: true,
                    ..Default::default()
                },
            ));
        }
    }

    fn cmd_session(&mut self) {
        match &self.session_log {
            Some(log) if log.materialized() => self.push_note(&format!(
                "session: {}  (resume with `turnip --resume {}`)",
                log.path().display(),
                log.path().display()
            )),
            Some(_log) => self.push_note("session: will be recorded when the first turn completes"),
            None => self.push_note("session recording is disabled"),
        }
    }

    fn cmd_config(&mut self, rest: &str) {
        if rest.trim() == "edit" {
            match crate::settings_editor::run(&mut self.terminal, &mut self.config) {
                Ok(outcome) => {
                    for key in &outcome.changed {
                        self.apply_config_change(key);
                    }
                    if outcome.changed.is_empty() {
                        self.push_note("configuration unchanged");
                    } else {
                        self.push_note(&format!("saved: {}", outcome.changed.join(", ")));
                    }
                }
                Err(error) => self.push_line(StyledLine::styled(
                    error,
                    LineStyle {
                        error: true,
                        ..Default::default()
                    },
                )),
            }
            return;
        }
        let (key, value) = parse_config_args(rest);
        match (key, value) {
            (None, _) => {
                self.push_note(&format!(
                    "config: {}  state: {}",
                    self.config.file_path().display(),
                    self.config.state_path().display()
                ));
                for setting in turnip_core::config::SETTINGS {
                    let resolved = self
                        .config
                        .resolve(setting.key)
                        .map(|(value, source)| format!("{value}  ({})", source.as_str()))
                        .unwrap_or_else(|| "unset".into());
                    self.push_line(StyledLine::styled(
                        format!("  {:<24} {}", setting.key, resolved),
                        LineStyle {
                            dim: true,
                            ..Default::default()
                        },
                    ));
                }
            }
            (Some(key), None) => match self.config.resolve(key) {
                Some((value, source)) => {
                    self.push_note(&format!("{key} = {value} ({})", source.as_str()))
                }
                None => self.push_note(&format!("{key} is unset")),
            },
            (Some(key), Some(value)) => {
                if key == "provider" || key == "model" || key == "effort" {
                    self.push_note(
                        "provider/model/effort are saved per provider — use /provider, /model, /effort",
                    );
                    return;
                }
                match turnip_core::config::validate_setting(key, value) {
                    Ok(()) => {}
                    Err(error) => {
                        self.push_line(StyledLine::styled(
                            error.to_string(),
                            LineStyle {
                                error: true,
                                ..Default::default()
                            },
                        ));
                        return;
                    }
                }
                match self.config.persist(key, Some(value)) {
                    Ok(()) => {
                        self.config.set_run(key, None);
                        self.apply_config_change(key);
                        self.push_note(&format!("{key} = {value} (saved)"));
                    }
                    Err(error) => self.push_line(StyledLine::styled(
                        error.to_string(),
                        LineStyle {
                            error: true,
                            ..Default::default()
                        },
                    )),
                }
            }
        }
    }
}

/// The streaming renderer, wired to the agent loop for one turn.
struct TurnRenderer<'a> {
    terminal: &'a mut Terminal,
    editor: &'a mut LineEditor,
    state: &'a mut RenderState,
    signal: &'a AbortSignal,
    queued_prompt: &'a mut Option<String>,
    markdown: bool,
    show_reasoning: bool,
    /// Scrollback lines waiting to be committed atomically with the next frame.
    pending: Vec<StyledLine>,
}

impl<'a> TurnRenderer<'a> {
    /// Flush every complete markdown line of the assistant stream.
    fn flush_stream(&mut self) {
        let (tail_start, _) = markdown::split_for_flush(&self.state.stream_text);
        if tail_start > self.state.flushed_chars {
            let mut chunk =
                self.state.stream_text[self.state.flushed_chars..tail_start].to_string();
            // A blank line the chunk ends on is held in the tail: the next
            // chunk renders it as the break before it, and `finish` drops
            // it when the stream ends there. Committing it now would
            // leave a stray blank line at every flush boundary.
            let committed = chunk.len() - trailing_break_len(&chunk);
            chunk.truncate(committed);
            if !chunk.is_empty() {
                let lines = self.text_lines(&chunk);
                self.commit_block(Channel::Assistant, lines);
            }
            self.state.flushed_chars += committed;
        }
    }

    /// Commit the active reasoning block to the scrollback as one block.
    fn commit_reasoning(&mut self) {
        let text = std::mem::take(&mut self.state.reasoning_text);
        if !self.show_reasoning || text.trim().is_empty() {
            return;
        }
        let lines = reasoning_block_lines(&text, self.terminal_width());
        self.commit_block(Channel::Reasoning, lines);
    }

    /// Render a chunk of assistant text into lines for the scrollback.
    fn text_lines(&self, chunk: &str) -> Vec<StyledLine> {
        if self.markdown {
            markdown::render(chunk, self.terminal_width())
        } else {
            chunk.lines().map(StyledLine::plain).collect()
        }
    }

    /// Commit one block of stream output to the scrollback, keeping the
    /// separation between message kinds exact: blocks of a different
    /// channel open with one blank line, a paragraph break split across
    /// chunks lands as one line, never two, and a block never doubles one.
    fn commit_block(&mut self, channel: Channel, mut lines: Vec<StyledLine>) {
        let changed_channel = self.state.last_channel.is_some_and(|last| last != channel);
        if self.state.last_blank || changed_channel {
            // The break this block opens with is already on screen, or the
            // separator below supplies it; do not write it twice.
            let leading = lines.iter().take_while(|l| l.text.is_empty()).count();
            lines.drain(..leading);
        }
        if lines.is_empty() {
            return;
        }
        if changed_channel && !self.state.last_blank {
            lines.insert(0, StyledLine::plain(""));
        }
        self.state.last_channel = Some(channel);
        self.state.last_blank = lines.last().is_some_and(|l| l.text.is_empty());
        self.push_scrollback(lines);
    }

    /// Commit a finished tool block: the call line, then a preview of its
    /// result — the tail of what streamed live (process output, diff
    /// previews), or the head of the model-facing result when nothing
    /// streamed (file reads, errors).
    ///
    /// Results go in hax's tool box: gutter glyphs carry the rows — ┌
    /// opens, │ runs, └ closes (a lone row closes; hax's › marker is
    /// turnip's prompt glyph) — in plain dim, so the rows read as the
    /// call's output and never as a second accent line. The call header
    /// takes bold accent, which no result row shares, so the two never
    /// blur even where the terminal draws faint only subtly.
    fn commit_tool_view(&mut self, tool: &ToolView, summary: &str) {
        let width = self.terminal_width();
        let mut lines = vec![StyledLine::styled(
            format!("▸ {}({})", tool.name, tool.argument),
            LineStyle {
                accent: true,
                bold: true,
                ..Default::default()
            },
        )];
        let shown: Vec<&str> = if tool.output.trim().is_empty() {
            summary.lines().take(3).collect()
        } else {
            let mut tail: Vec<&str> = tool.output.lines().rev().take(15).collect();
            tail.reverse();
            tail
        };
        let dim = LineStyle {
            dim: true,
            ..Default::default()
        };
        let total = shown.len();
        for (index, line) in shown.into_iter().enumerate() {
            let gutter = if total == 1 {
                "└"
            } else if index == 0 {
                "┌"
            } else if index + 1 == total {
                "└"
            } else {
                "│"
            };
            lines.push(StyledLine::styled(
                format!(
                    "{gutter} {}",
                    turnip_core::text::truncate_columns(line, width.saturating_sub(4))
                ),
                dim,
            ));
        }
        self.commit_block(Channel::Tool, lines);
    }

    fn terminal_width(&self) -> usize {
        self.terminal.size().0
    }

    fn push_scrollback(&mut self, lines: Vec<StyledLine>) {
        if lines.is_empty() {
            return;
        }
        self.pending.extend(lines);
        self.state.dirty = true;
    }

    /// Compose the live region for the current state.
    fn compose_region(&mut self, width: usize, height: usize) -> Vec<StyledLine> {
        let mut lines = Vec::new();

        // Assistant tail (unflushed stream text).
        if self.state.flushed_chars < self.state.stream_text.len() {
            let tail = &self.state.stream_text[self.state.flushed_chars..];
            if self.markdown {
                lines.extend(markdown::render(tail, width));
            } else {
                for line in tail.split('\n') {
                    lines.push(StyledLine::plain(line));
                }
            }
        }
        // Active reasoning tail; committed reasoning uses the same aside
        // style.
        if self.show_reasoning {
            lines.extend(reasoning_preview_lines(&self.state.reasoning_text, width));
        }
        // Running tool view: the call header, then live output rows with
        // hax's gutter — │ for settled rows, ╵ for the newest, still-open
        // one. Committing swaps them into the closed ┌/│/└ box.
        if let Some(tool) = &self.state.tool {
            lines.push(StyledLine::styled(
                format!("▸ {}({})", tool.name, tool.argument),
                LineStyle {
                    accent: true,
                    bold: true,
                    ..Default::default()
                },
            ));
            let mut tail: Vec<&str> = tool.output.lines().rev().take(6).collect();
            tail.reverse();
            let total = tail.len();
            for (index, line) in tail.into_iter().enumerate() {
                let gutter = if index + 1 == total { "╵" } else { "│" };
                lines.push(StyledLine::styled(
                    format!(
                        "{gutter} {}",
                        turnip_core::text::truncate_columns(line, width.saturating_sub(4))
                    ),
                    LineStyle {
                        dim: true,
                        ..Default::default()
                    },
                ));
            }
        }
        // Status line.
        lines.push(self.status_line());
        // Input line(s).
        lines.extend(self.editor.view(width, height.saturating_sub(2)).0);
        if let Some(prompt) = &self.queued_prompt {
            lines.push(StyledLine::styled(
                format!("queued: {prompt}"),
                LineStyle {
                    dim: true,
                    ..Default::default()
                },
            ));
        }
        lines
    }

    fn draw_frame(&mut self, region: Vec<StyledLine>) {
        let committed = std::mem::take(&mut self.pending);
        let _ = self.terminal.draw(&committed, &region);
        self.state.dirty = false;
        self.state.last_render = Some(Instant::now());
    }

    fn paint(&mut self) {
        self.flush_stream();
        let width = self.terminal_width();
        let (_, height) = self.terminal.size();
        let region = self.compose_region(width, height);
        self.draw_frame(region);
    }

    fn paint_now(&mut self) {
        self.paint();
    }

    fn paint_if_due(&mut self) {
        if !self.state.dirty {
            return;
        }
        let due = self
            .state
            .last_render
            .is_none_or(|last| last.elapsed() >= STREAM_FRAME);
        if due {
            self.paint();
        }
    }

    fn status_line(&mut self) -> StyledLine {
        let millis = self.state.turn_started.elapsed().as_millis();
        let elapsed = turnip_core::text::format_elapsed(millis as i64);
        let frame_index = (millis / SPINNER_INTERVAL_MS) as usize % SPINNER.len();
        self.state.spinner = frame_index;
        let frame = SPINNER[frame_index];
        let mut text = format!("{frame} {elapsed}");
        if let Some(note) = &self.state.status_note {
            text.push_str(&format!(" · {note}"));
        }
        if let Some(usage) = &self.state.turn_usage {
            let tokens = format_tokens(usage);
            if !tokens.is_empty() {
                text.push_str(&format!(" · {tokens}"));
            }
        }
        StyledLine::styled(
            text,
            LineStyle {
                dim: true,
                ..Default::default()
            },
        )
    }

    /// Called by the turn loop after every stream; keep the interrupt flag
    /// and queued prompts in sync.
    fn pump(&mut self) -> bool {
        if self.signal.is_aborted() {
            return false;
        }
        // Type-ahead: keys typed while streaming land in the editor.
        let events = match self.terminal.pump() {
            Ok(events) => events,
            Err(_) => return false,
        };
        for event in events {
            match event {
                crate::term::TermEvent::Key(key) => {
                    if crate::term::is_interrupt(&key) {
                        self.state.interrupted = true;
                        self.signal.abort();
                        return false;
                    }
                    self.state.dirty = true;
                    if key.code == crossterm::event::KeyCode::Enter
                        && !key.modifiers.contains(crossterm::event::KeyModifiers::ALT)
                    {
                        let prompt = self.editor.take();
                        if !prompt.trim().is_empty() {
                            *self.queued_prompt = Some(prompt);
                        }
                        continue;
                    }
                    let _ = self.editor.handle_key(&key, self.terminal);
                }
                crate::term::TermEvent::Paste(text) => {
                    self.editor.insert_str(&text);
                    self.state.dirty = true;
                }
                crate::term::TermEvent::Resize => self.state.dirty = true,
            }
        }
        true
    }

    /// Flush everything and reset the live region; returns the outcome.
    fn finish(&mut self, outcome: TurnOutcome) -> TurnOutcome {
        self.flush_stream();
        // Anything still unflushed goes out now; a break the stream ended on
        // is dropped so the transcript never ends in a blank line.
        if self.state.flushed_chars < self.state.stream_text.len() {
            let remainder = self.state.stream_text[self.state.flushed_chars..].to_string();
            let mut lines = self.text_lines(&remainder);
            while lines.last().is_some_and(|l| l.text.is_empty()) {
                lines.pop();
            }
            self.commit_block(Channel::Assistant, lines);
            self.state.flushed_chars = self.state.stream_text.len();
        }
        self.commit_reasoning();
        // A tool still open (interrupted mid-run) closes its block too.
        if let Some(tool) = self.state.tool.take() {
            self.commit_tool_view(&tool, "");
        }
        self.draw_frame(Vec::new());
        outcome
    }
}

impl<'a> TurnHooks for TurnRenderer<'a> {
    fn on_event(&mut self, event: &StreamEvent) -> bool {
        match event {
            StreamEvent::TextDelta { text } => {
                if !text.is_empty() {
                    if !self.state.reasoning_text.is_empty() {
                        self.commit_reasoning();
                    }
                    self.state.stream_text.push_str(text);
                    self.state.dirty = true;
                }
            }
            StreamEvent::ReasoningDelta { text, .. } => {
                if self.show_reasoning {
                    self.state
                        .reasoning_text
                        .push_str(text.as_deref().unwrap_or("…"));
                    self.state.dirty = true;
                }
            }
            StreamEvent::Retry {
                attempt,
                max_attempts,
                delay_ms,
                http_status,
            } => {
                self.state.status_note = Some(format!(
                    "retrying {attempt}/{max_attempts} in {delay_ms} ms (HTTP {http_status})"
                ));
                self.state.dirty = true;
            }
            StreamEvent::Done { usage, .. } => {
                self.state.turn_usage = Some(*usage);
                self.state.status_note = None;
                self.state.dirty = true;
            }
            StreamEvent::Error { .. } | StreamEvent::ToolCallStart { .. } => {}
            StreamEvent::ToolCallDelta { .. } | StreamEvent::ToolCallEnd { .. } => {}
            StreamEvent::ReasoningItem { .. } | StreamEvent::Progress { .. } => {}
        }
        if !self.pump() {
            return false;
        }
        self.paint_if_due();
        true
    }

    fn on_tool_start(&mut self, call: &agent::PendingCallView) -> bool {
        // Finish the assistant stream and any active reasoning block before
        // the tool line appears below them.
        self.flush_stream();
        self.commit_reasoning();
        self.state.tool = Some(ToolView {
            name: call.name.clone(),
            argument: tool_argument_display(&call.name, &call.arguments),
            output: String::new(),
        });
        self.state.dirty = true;
        self.paint_now();
        self.pump()
    }

    fn on_tool_output(&mut self, bytes: &[u8]) {
        if let Some(tool) = &mut self.state.tool {
            tool.output.push_str(&String::from_utf8_lossy(bytes));
            let cap = 8000;
            if tool.output.len() > cap * 2 {
                let mut start = tool.output.len() - cap;
                while start < tool.output.len() && !tool.output.is_char_boundary(start) {
                    start += 1;
                }
                tool.output.drain(..start);
            }
            self.state.dirty = true;
        }
    }

    fn on_tool_note(&mut self, text: &str) {
        if let Some(tool) = &mut self.state.tool {
            tool.output.push_str(text);
            self.state.dirty = true;
        }
    }

    fn on_tool_end(&mut self, call: &agent::PendingCallView, output: &str) {
        if let Some(tool) = self.state.tool.take() {
            self.commit_tool_view(&tool, output);
        }
        self.state.dirty = true;
        // Commit the finished tool box and repaint the region in one frame.
        self.paint_now();
        let _ = call;
    }

    fn tick(&mut self) -> bool {
        if !self.pump() {
            return false;
        }
        // Animate at a human pace, not per poll.
        let millis = self.state.turn_started.elapsed().as_millis();
        let frame_index = (millis / SPINNER_INTERVAL_MS) as usize % SPINNER.len();
        if frame_index != self.state.spinner {
            self.state.dirty = true;
        }
        if self.state.dirty {
            let due = self
                .state
                .last_render
                .is_none_or(|last| last.elapsed() >= STREAM_FRAME);
            if due {
                self.paint();
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
        !self.signal.is_aborted()
    }

    fn on_compaction(&mut self, started: bool) {
        let note = if started {
            "── compacting conversation ──"
        } else {
            "── compacted ──"
        };
        self.push_scrollback(vec![StyledLine::styled(
            note,
            LineStyle {
                dim: true,
                ..Default::default()
            },
        )]);
        self.state.dirty = true;
        self.paint_now();
    }
}

/// Length of the trailing blank lines at the end of a flushed chunk. Each
/// is a bare `\n` (its line ending is the newline before it), so a chunk
/// ending on a paragraph break holds exactly its trailing newline run.
fn trailing_break_len(chunk: &str) -> usize {
    let bytes = chunk.as_bytes();
    let mut len = 0;
    while len < bytes.len() {
        let at = bytes.len() - len - 1;
        if bytes[at] == b'\n' && (at == 0 || bytes[at - 1] == b'\n') {
            len += 1;
        } else {
            break;
        }
    }
    len
}

/// A short single-argument display for the tool call line.
fn tool_argument_display(name: &str, arguments: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return turnip_core::text::truncate_columns(arguments, 48);
    };
    let candidate = match name {
        "bash" => value.get("command").and_then(serde_json::Value::as_str),
        "read" | "write" | "edit" => value.get("path").and_then(serde_json::Value::as_str),
        _ => None,
    };
    match candidate {
        Some(text) => turnip_core::text::truncate_columns(text, 48),
        None => turnip_core::text::truncate_columns(arguments, 48),
    }
}

/// Compact "in 1.2k · out 340" style token totals.
fn format_tokens(usage: &StreamUsage) -> String {
    let mut parts = Vec::new();
    if let Some(input) = usage.input_tokens {
        parts.push(format!("in {}", compact_count(input)));
    }
    if let Some(output) = usage.output_tokens {
        parts.push(format!("out {}", compact_count(output)));
    }
    if let Some(cost) = usage.cost {
        parts.push(format!("${cost:.4}"));
    }
    parts.join(" · ")
}

fn compact_count(value: i64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}m", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

/// Expand `@path` mentions that exist on disk into absolute paths.
fn expand_mentions(prompt: &str, cwd: &Path) -> String {
    let mut expanded = String::new();
    let mut rest = prompt;
    while let Some(at) = rest.find('@') {
        let (before, after) = rest.split_at(at);
        expanded.push_str(before);
        let mention: String = after[1..]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
            .collect();
        let home = turnip_core::tools::home_dir();
        let resolved = if mention == "~" {
            home
        } else if let Some(rest) = mention.strip_prefix("~/") {
            home.map(|home| home.join(rest))
        } else {
            Some(cwd.join(&mention))
        };
        if !mention.is_empty() && resolved.as_ref().is_some_and(|p| p.exists()) {
            expanded.push_str(&resolved.expect("checked").to_string_lossy());
        } else {
            expanded.push('@');
            expanded.push_str(&mention);
        }
        rest = &after[1 + mention.len()..];
    }
    expanded.push_str(rest);
    expanded
}

/// The startup banner.
fn print_banner(terminal: &mut Terminal, app: &App) {
    let provider = app
        .provider_descriptor
        .as_ref()
        .map(|d| d.display_name.clone())
        .unwrap_or_else(|| "no provider".into());
    let model = app.config.str("model").unwrap_or_default();
    let dim = LineStyle {
        dim: true,
        ..Default::default()
    };
    let mut lines = vec![
        StyledLine::styled(
            format!("turnip {} · {provider} · {model}", turnip_core::version()),
            LineStyle {
                bold: true,
                accent: true,
                ..Default::default()
            },
        ),
        StyledLine::styled(format!("cwd: {}", app.cwd.display()), dim),
    ];
    if let Some(meta) = &app.meta {
        lines.push(StyledLine::styled(
            format!("resumed session {}", meta.id),
            dim,
        ));
    }
    lines.push(StyledLine::styled(
        "/help for commands · Ctrl+C to interrupt",
        dim,
    ));
    let _ = terminal.push_lines(&lines);
}

/// Split `/config` arguments into a key and the remaining value, preserving
/// spaces inside the value.
fn parse_config_args(rest: &str) -> (Option<&str>, Option<&str>) {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    match trimmed.split_once(char::is_whitespace) {
        Some((key, value)) => (Some(key), Some(value.trim_start())),
        None => (Some(trimmed), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_args_preserve_spaces_in_values() {
        assert_eq!(parse_config_args(""), (None, None));
        assert_eq!(parse_config_args("markdown"), (Some("markdown"), None));
        assert_eq!(
            parse_config_args("markdown off"),
            (Some("markdown"), Some("off"))
        );
        assert_eq!(
            parse_config_args("system_prompt You are a helpful assistant"),
            (Some("system_prompt"), Some("You are a helpful assistant"))
        );
        assert_eq!(
            parse_config_args("path.deny src/**, secret"),
            (Some("path.deny"), Some("src/**, secret"))
        );
    }

    #[test]
    fn reasoning_trace_has_no_header_or_gutter() {
        let lines = reasoning_block_lines("step one\n\nstep two", 40);
        assert!(!lines.iter().any(|line| line.text.contains("Thinking")));
        assert!(lines.iter().all(|line| !line.text.starts_with('│')));
        assert!(lines.iter().all(|line| line.style.dim && line.style.italic));
        assert!(lines.iter().any(|line| line.text.is_empty()));
        assert!(lines.iter().any(|line| line.text.starts_with("step one")));
        assert!(lines.iter().any(|line| line.text.starts_with("step two")));
    }

    #[test]
    fn reasoning_preview_has_no_header_and_keeps_recent_lines() {
        let lines = reasoning_preview_lines("one\n\ntwo\nthree\nfour\nfive", 30);
        assert!(!lines.iter().any(|line| line.text.contains("Thinking")));
        assert!(
            lines
                .iter()
                .all(|line| !line.text.starts_with('│') && !line.text.starts_with(' '))
        );
        assert!(lines.iter().all(|line| line.style.dim && line.style.italic));
        assert!(!lines.iter().any(|line| line.text.contains("one")));
        assert!(lines.iter().any(|line| line.text.contains("five")));
        assert!(reasoning_preview_lines(" \n ", 30).is_empty());
    }

    #[test]
    fn trailing_breaks_hold_only_bare_blank_lines() {
        assert_eq!(trailing_break_len("para\n"), 0);
        // A chunk ending on a paragraph break holds exactly its blank line.
        assert_eq!(trailing_break_len("para\n\n"), 1);
        // A chunk of nothing but breaks holds all of it.
        assert_eq!(trailing_break_len("\n"), 1);
        assert_eq!(trailing_break_len("\n\n\n"), 3);
    }

    #[test]
    fn mention_expansion_resolves_existing_paths() {
        let dir = std::env::temp_dir().join(format!("turnip-mention-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "x").unwrap();
        let expanded = expand_mentions("look at @src/lib.rs and @missing.txt", &dir);
        assert!(expanded.contains(&dir.join("src/lib.rs").to_string_lossy().to_string()));
        assert!(expanded.contains("@missing.txt"));
    }

    #[test]
    fn token_formatting() {
        let usage = StreamUsage {
            input_tokens: Some(1234),
            output_tokens: Some(56),
            cost: Some(0.01234),
            ..Default::default()
        };
        assert_eq!(format_tokens(&usage), "in 1.2k · out 56 · $0.0123");
        assert_eq!(compact_count(999), "999");
        assert_eq!(compact_count(1_500_000), "1.5m");
    }

    #[test]
    fn tool_argument_display_extracts_primary_argument() {
        assert_eq!(
            tool_argument_display("bash", r#"{"command": "ls -la"}"#),
            "ls -la"
        );
        assert_eq!(
            tool_argument_display("edit", r#"{"path": "a/b.txt"}"#),
            "a/b.txt"
        );
    }
}
