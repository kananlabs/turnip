//! Process-wide configuration.
//!
//! Settings resolve in this order (first tier that defines a key wins):
//!
//! ```text
//! run override -> resumed conversation -> environment -> state.json -> config.json -> default
//! ```
//!
//! `config.json` holds user preferences; `state.json` holds machine-local
//! state (last selection, session bookkeeping) that a settings sync should not
//! clobber. Files live under the platform directories (`~/.config/turnip`,
//! `~/.local/state/turnip` on Linux; `%APPDATA%\turnip`, `%LOCALAPPDATA%\turnip`
//! on Windows). Nested keys are dotted paths (`bash.timeout`); the
//! `providers.<id>.*` namespace holds known provider leaves read by the registry.
//!
//! This module has no global state: a [`Config`] is an owned value the
//! application threads through, which keeps library embedding (e.g. Python
//! bindings) straightforward.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::{CoreError, Result};

/// Where a resolved value came from, for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Run,
    Conversation,
    Env,
    State,
    File,
    Default,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Run => "run",
            Source::Conversation => "conversation",
            Source::Env => "env",
            Source::State => "state",
            Source::File => "config",
            Source::Default => "default",
        }
    }
}

/// The kind of a setting, which selects its value grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    String,
    Int,
    /// Bytes; binary k/m suffixes (k = 1024).
    Size,
    /// Token counts; decimal k/m suffixes (k = 1000).
    Tokens,
    /// Milliseconds; accepts ms/s/m/h suffixes (bare numbers mean seconds).
    Duration,
    /// on|off.
    Bool,
    /// auto|on|off.
    Tristate,
}

/// One registry row describing a setting.
#[derive(Debug)]
pub struct Setting {
    /// Canonical dotted key.
    pub key: &'static str,
    /// Environment variable (derived from the key with the TURNIP_ prefix).
    pub env: &'static str,
    pub default: Option<&'static str>,
    pub description: &'static str,
    /// '|'-separated choices for string-kind settings.
    pub choices: Option<&'static str>,
    pub kind: Kind,
    /// An empty string is meaningful.
    pub keep_empty: bool,
}

const fn setting(
    key: &'static str,
    env: &'static str,
    default: Option<&'static str>,
    description: &'static str,
    kind: Kind,
) -> Setting {
    Setting {
        key,
        env,
        default,
        description,
        choices: None,
        kind,
        keep_empty: false,
    }
}

/// The known settings, ordered for display. Unlisted dotted keys still
/// resolve (as strings) through every tier; the registry drives defaults,
/// validation, and `/help` output.
pub const SETTINGS: &[Setting] = &[
    setting(
        "provider",
        "TURNIP_PROVIDER",
        None,
        "Provider id to use; the default is auto-selected from configured providers.",
        Kind::String,
    ),
    setting(
        "model",
        "TURNIP_MODEL",
        None,
        "Model id; defaults to the provider's default model when it has one.",
        Kind::String,
    ),
    setting(
        "effort",
        "TURNIP_EFFORT",
        None,
        "Reasoning effort, when the model accepts one (e.g. low, medium, high).",
        Kind::String,
    ),
    Setting {
        key: "system_prompt",
        env: "TURNIP_SYSTEM_PROMPT",
        default: None,
        description: "Base system prompt; a leading '@' names a file to read it from.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "system_prompt_append",
        env: "TURNIP_SYSTEM_PROMPT_APPEND",
        default: None,
        description: "Text appended after the built-in system prompt.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    setting(
        "no_agents_md",
        "TURNIP_NO_AGENTS_MD",
        Some("off"),
        "Skip reading AGENTS.md into the system prompt (on|off).",
        Kind::Bool,
    ),
    setting(
        "sidecars_setup_done",
        "TURNIP_SIDECARS_SETUP_DONE",
        None,
        "Whether first-run sidecar setup has completed (on|off).",
        Kind::Bool,
    ),
    setting(
        "markdown",
        "TURNIP_MARKDOWN",
        Some("on"),
        "Render assistant messages as Markdown in the terminal (on|off).",
        Kind::Bool,
    ),
    setting(
        "show_reasoning",
        "TURNIP_SHOW_REASONING",
        Some("on"),
        "Show model reasoning while it streams (on|off).",
        Kind::Bool,
    ),
    setting(
        "sort_models",
        "TURNIP_SORT_MODELS",
        Some("auto"),
        "Version-aware model sort in the picker (auto|on|off).",
        Kind::Tristate,
    ),
    setting(
        "context_limit",
        "TURNIP_CONTEXT_LIMIT",
        None,
        "Override the model's context window, in tokens (e.g. 128000).",
        Kind::Tokens,
    ),
    setting(
        "max_turns",
        "TURNIP_MAX_TURNS",
        Some("0"),
        "Stop after this many tool round-trips in one user turn; 0 means unlimited.",
        Kind::Int,
    ),
    setting(
        "compact.auto",
        "TURNIP_COMPACT_AUTO",
        Some("on"),
        "Summarize the conversation automatically when it nears the context window (on|off).",
        Kind::Bool,
    ),
    setting(
        "compact.threshold",
        "TURNIP_COMPACT_THRESHOLD",
        Some("85"),
        "Auto-compaction trigger, as a percentage of the context window (1-100).",
        Kind::Int,
    ),
    setting(
        "compact.keep_recent",
        "TURNIP_COMPACT_KEEP_RECENT",
        Some("20000"),
        "Recent tokens kept verbatim when compacting; 0 summarizes the whole context.",
        Kind::Tokens,
    ),
    setting(
        "no_session",
        "TURNIP_NO_SESSION",
        Some("auto"),
        "Disable session recording (on|off|auto — auto disables it only for local providers).",
        Kind::Tristate,
    ),
    setting(
        "session_retention_days",
        "TURNIP_SESSION_RETENTION_DAYS",
        Some("30"),
        "Delete session files for a working directory after this many days; 0 disables pruning.",
        Kind::Int,
    ),
    Setting {
        key: "transcript",
        env: "TURNIP_TRANSCRIPT",
        default: None,
        description: "Append a JSONL transcript of every record sent and received to this file.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    setting(
        "tool_output_cap",
        "TURNIP_TOOL_OUTPUT_CAP",
        Some("50k"),
        "Maximum tool output kept for the model, in bytes (head+tail truncation).",
        Kind::Size,
    ),
    setting(
        "bash.timeout",
        "TURNIP_BASH_TIMEOUT",
        Some("2m"),
        "Default bash tool timeout; the model may override per call.",
        Kind::Duration,
    ),
    setting(
        "bash.timeout_max",
        "TURNIP_BASH_TIMEOUT_MAX",
        Some("30m"),
        "Maximum bash tool timeout the model may request.",
        Kind::Duration,
    ),
    setting(
        "bash.shell",
        "TURNIP_BASH_SHELL",
        None,
        "Shell used by the bash tool (default: bash on Unix; on Windows bash if available, else PowerShell).",
        Kind::String,
    ),
    setting(
        "bash.env_allow",
        "TURNIP_BASH_ENV_ALLOW",
        None,
        "Comma-separated environment variable globs allowed through to bash beyond the safe baseline.",
        Kind::String,
    ),
    setting(
        "path.allow",
        "TURNIP_PATH_ALLOW",
        None,
        "Comma-separated path globs the file tools (read/edit/write) may access; empty allows all paths. Bash is unrestricted; this is not a sandbox.",
        Kind::String,
    ),
    setting(
        "path.deny",
        "TURNIP_PATH_DENY",
        None,
        "Comma-separated path globs the file tools (read/edit/write) must not access. Bash is unrestricted; this is not a sandbox.",
        Kind::String,
    ),
    Setting {
        key: "providers.openai-compatible.base_url",
        env: "TURNIP_OPENAI_BASE_URL",
        default: None,
        description: "Base URL for the openai-compatible provider.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.openai-compatible.api_key",
        env: "TURNIP_OPENAI_API_KEY",
        default: None,
        description: "API key for the openai-compatible provider.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.anthropic-compatible.base_url",
        env: "TURNIP_ANTHROPIC_BASE_URL",
        default: None,
        description: "Base URL for the anthropic-compatible provider.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.anthropic-compatible.api_key",
        env: "TURNIP_ANTHROPIC_API_KEY",
        default: None,
        description: "API key for the anthropic-compatible provider.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.github-copilot.base_url",
        env: "TURNIP_COPILOT_BASE_URL",
        default: None,
        description: "Base URL override for GitHub Copilot (defaults to the endpoint in the Copilot token).",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.github-copilot.api_key",
        env: "TURNIP_COPILOT_GITHUB_TOKEN",
        default: None,
        description: "Copilot token for github-copilot (or run `turnip login github-copilot`).",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.llamacpp.base_url",
        env: "TURNIP_LLAMACPP_BASE_URL",
        default: None,
        description: "Base URL for llama.cpp's server.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.ollama.base_url",
        env: "TURNIP_OLLAMA_BASE_URL",
        default: None,
        description: "Base URL for ollama's OpenAI-compatible endpoint.",
        choices: None,
        kind: Kind::String,
        keep_empty: true,
    },
    setting(
        "http.max_retries",
        "TURNIP_HTTP_MAX_RETRIES",
        Some("4"),
        "Retries per request for transient failures (429/5xx/network).",
        Kind::Int,
    ),
    setting(
        "http.retry_base",
        "TURNIP_HTTP_RETRY_BASE",
        Some("1s"),
        "Base for exponential retry backoff.",
        Kind::Duration,
    ),
    setting(
        "http.idle_timeout",
        "TURNIP_HTTP_IDLE_TIMEOUT",
        Some("10m"),
        "Give up a stream when no bytes arrive for this long.",
        Kind::Duration,
    ),
];

/// A three-way setting value (`auto`, `on`, `off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriState {
    Auto,
    On,
    Off,
}

impl TriState {
    /// True for `On`, false for `Off`, None for `Auto`.
    pub fn as_bool(self) -> Option<bool> {
        match self {
            TriState::On => Some(true),
            TriState::Off => Some(false),
            TriState::Auto => None,
        }
    }
}

/// Find a registry row by key.
pub fn setting_find(key: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.key == key)
}

/// Validate a configuration key/value pair. Known settings parse for their
/// kind; `providers.<id>.<leaf>` values parse for the provider leaf they name.
pub fn validate_setting(key: &str, value: &str) -> Result<()> {
    if key.starts_with("providers.") {
        return validate_provider_setting(key, value);
    }
    let Some(setting) = setting_find(key) else {
        return Err(CoreError::message(format!(
            "unknown setting '{key}' — /config lists the valid keys"
        )));
    };
    let invalid = || CoreError::message(format!("'{value}' is not a valid value for '{key}'"));
    match setting.kind {
        Kind::String => {}
        Kind::Int => {
            let Ok(parsed) = value.trim().parse::<i64>() else {
                return Err(invalid());
            };
            let in_range = match key {
                "compact.threshold" => (1..=100).contains(&parsed),
                "max_turns" | "session_retention_days" | "http.max_retries" => parsed >= 0,
                _ => true,
            };
            if !in_range {
                return Err(invalid());
            }
        }
        Kind::Bool => {
            if parse_bool(value).is_none() {
                return Err(invalid());
            }
        }
        Kind::Tristate => {
            if parse_tristate(value).is_none() {
                return Err(invalid());
            }
        }
        Kind::Size => {
            if parse_size(value) == 0 {
                return Err(invalid());
            }
        }
        Kind::Tokens => {
            let parsed = parse_count_checked(value, 1000);
            let valid = match parsed {
                Some(0) if key == "compact.keep_recent" => true,
                Some(tokens) if tokens > 0 => true,
                _ => false,
            };
            if !valid {
                return Err(invalid());
            }
        }
        Kind::Duration => {
            if parse_duration_ms(value) < 0 {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn validate_provider_setting(key: &str, value: &str) -> Result<()> {
    let rest = key.strip_prefix("providers.").unwrap_or_default();
    let Some((id, leaf)) = rest.split_once('.') else {
        return Err(CoreError::message(format!(
            "unknown provider setting '{key}'"
        )));
    };
    if id.is_empty() || leaf.is_empty() || leaf.contains('.') {
        return Err(CoreError::message(format!(
            "unknown provider setting '{key}'"
        )));
    }
    let invalid = || CoreError::message(format!("'{value}' is not a valid value for '{key}'"));
    match leaf {
        "base_url" | "api_key" | "model" | "display_name" | "reasoning_roundtrip" => Ok(()),
        "api" => {
            if matches!(
                value,
                "chat"
                    | "completions"
                    | "openai-completions"
                    | "messages"
                    | "anthropic-messages"
                    | "responses"
                    | "openai-responses"
            ) {
                Ok(())
            } else {
                Err(invalid())
            }
        }
        "metadata_api" => {
            if matches!(value, "openai" | "anthropic") {
                Ok(())
            } else {
                Err(invalid())
            }
        }
        "port" => {
            let port = value.trim().parse::<u16>().ok().filter(|port| *port > 0);
            if port.is_some() {
                Ok(())
            } else {
                Err(invalid())
            }
        }
        "max_tokens" => {
            let tokens = value
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|tokens| *tokens > 0);
            if tokens.is_some() {
                Ok(())
            } else {
                Err(invalid())
            }
        }
        "strict_signatures" | "reasoning_required" => {
            if parse_bool(value).is_some() {
                Ok(())
            } else {
                Err(invalid())
            }
        }
        "extra_headers" => match serde_json::from_str::<Value>(value) {
            Ok(Value::Object(map)) if map.values().all(Value::is_string) => Ok(()),
            _ => Err(invalid()),
        },
        "extra_body" => match serde_json::from_str::<Value>(value) {
            Ok(Value::Object(_)) => Ok(()),
            _ => Err(invalid()),
        },
        _ => Err(CoreError::message(format!(
            "unknown provider setting '{key}'"
        ))),
    }
}

fn validate_map_values(map: &Map<String, Value>, source: &str, warnings: &mut Vec<String>) {
    fn walk(map: &Map<String, Value>, prefix: &str, source: &str, warnings: &mut Vec<String>) {
        for (name, value) in map {
            let key = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            if key == "sidecars" {
                validate_sidecar_list(value, &key, source, warnings);
                continue;
            }
            match value {
                Value::Null => {}
                Value::Object(child) if key == "providers" || key.starts_with("providers.") => {
                    walk(child, &key, source, warnings);
                }
                Value::Object(child) => {
                    if setting_find(&key).is_some() {
                        warnings.push(format!("{source}: '{key}' must be a scalar value"));
                    } else {
                        walk(child, &key, source, warnings);
                    }
                }
                other => match scalar_string(other) {
                    Some(text) => {
                        if let Err(error) = validate_setting(&key, &text) {
                            warnings.push(format!("{source}: {error}"));
                        }
                    }
                    None => warnings.push(format!("{source}: '{key}' must be a scalar value")),
                },
            }
        }
    }
    walk(map, "", source, warnings);
}

fn validate_sidecar_list(value: &Value, key: &str, source: &str, warnings: &mut Vec<String>) {
    let Value::Array(items) = value else {
        warnings.push(format!("{source}: '{key}' must be an array of sidecar ids"));
        return;
    };
    let mut seen: Vec<&str> = Vec::new();
    for item in items {
        let Some(id) = item.as_str() else {
            warnings.push(format!(
                "{source}: '{key}' entries must be sidecar id strings"
            ));
            continue;
        };
        if !crate::sidecar::is_known(id) {
            warnings.push(format!(
                "{source}: unknown sidecar '{id}' — available: {}",
                crate::sidecar::catalog_ids().join(", ")
            ));
        } else if seen.contains(&id) {
            warnings.push(format!("{source}: duplicate sidecar '{id}'"));
        } else {
            seen.push(id);
        }
    }
}

fn validate_env_values(warnings: &mut Vec<String>) {
    for setting in SETTINGS {
        if let Ok(value) = std::env::var(setting.env)
            && !value.is_empty()
            && let Err(error) = validate_setting(setting.key, &value)
        {
            warnings.push(format!("{}: {error}", setting.env));
        }
    }
}

/// Parse positive byte counts with case-insensitive binary k/m suffixes
/// (k = 1024, m = 1024*1024); invalid input yields 0.
pub fn parse_size(input: &str) -> u64 {
    parse_count(input, 1024)
}

/// Parse positive token counts with decimal suffixes (k = 1000, m = 1000000).
pub fn parse_token_count(input: &str) -> i64 {
    parse_count(input, 1000) as i64
}

fn parse_count(input: &str, scale: u64) -> u64 {
    parse_count_checked(input, scale).unwrap_or(0)
}

fn parse_count_checked(input: &str, scale: u64) -> Option<u64> {
    let lower = input.trim().to_ascii_lowercase();
    let (number, multiplier) = if let Some(n) = lower.strip_suffix("kb") {
        (n, scale)
    } else if let Some(n) = lower.strip_suffix("mb") {
        (n, scale * scale)
    } else if let Some(n) = lower.strip_suffix('k') {
        (n, scale)
    } else if let Some(n) = lower.strip_suffix('m') {
        (n, scale * scale)
    } else {
        (lower.as_str(), 1)
    };
    number
        .parse::<u64>()
        .ok()
        .map(|n| n.saturating_mul(multiplier))
}

/// Parse a non-negative duration with an optional ms/s/m/h suffix and return
/// milliseconds. A missing suffix means seconds. Returns -1 for invalid input.
pub fn parse_duration_ms(input: &str) -> i64 {
    let input = input.trim();
    let (number, unit) = match input.as_bytes().last() {
        Some(b'm' | b'h' | b's') if input.len() > 1 => {
            let cut = if input.ends_with("ms") { 2 } else { 1 };
            input.split_at(input.len() - cut)
        }
        Some(b'0'..=b'9') => (input, ""),
        _ => return -1,
    };
    let value: i64 = match number.parse() {
        Ok(v) => v,
        Err(_) => return -1,
    };
    match unit {
        "" => value * 1000,
        "ms" => value,
        "s" => value * 1000,
        "m" => value * 60_000,
        "h" => value * 3_600_000,
        _ => -1,
    }
}

/// Parse a boolean setting value.
pub fn parse_bool(input: &str) -> Option<bool> {
    match input.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Some(true),
        "off" | "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Parse a tristate setting value.
pub fn parse_tristate(input: &str) -> Option<TriState> {
    match input.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(TriState::Auto),
        "on" | "true" | "1" | "yes" => Some(TriState::On),
        "off" | "false" | "0" | "no" => Some(TriState::Off),
        _ => None,
    }
}

/// Directory holding turnip's user configuration files.
pub fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("turnip"))
}

/// Directory holding turnip's machine-local state (sessions, last selection).
pub fn state_dir() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|d| d.join("turnip"))
}

fn lookup_nested<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    let mut current = map.get(key.split('.').next()?)?;
    for segment in key.split('.').skip(1) {
        match current {
            Value::Object(object) => current = object.get(segment)?,
            _ => return None,
        }
    }
    Some(current)
}

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Owned, threaded-through configuration state.
#[derive(Debug, Clone)]
pub struct Config {
    run: BTreeMap<String, String>,
    conversation: BTreeMap<String, String>,
    file: Map<String, Value>,
    state: Map<String, Value>,
    file_path: PathBuf,
    state_path: PathBuf,
    /// Whether config.json parsed (writes refuse to replace an unparseable file).
    file_ok: bool,
    /// Warnings produced while loading, surfaced once at startup.
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        let file_path = config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("config.json");
        let state_path = state_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("state.json");
        Config {
            run: BTreeMap::new(),
            conversation: BTreeMap::new(),
            file: Map::new(),
            state: Map::new(),
            file_path,
            state_path,
            file_ok: true,
            warnings: Vec::new(),
        }
    }
}

impl Config {
    /// Load config.json and state.json from their platform paths. Missing
    /// files are fine; unusable files or invalid values record warnings.
    pub fn load() -> Config {
        let mut config = Config::default();
        let file_path = config_dir().map(|d| d.join("config.json"));
        let state_path = state_dir().map(|d| d.join("state.json"));
        if let Some(path) = &file_path {
            config.file_path = path.clone();
            match read_json_object(path) {
                Ok(map) => {
                    validate_map_values(&map, &path.display().to_string(), &mut config.warnings);
                    config.file = map;
                }
                Err(warning) => {
                    config.file_ok = false;
                    config.warnings.push(warning);
                }
            }
        }
        if let Some(path) = &state_path {
            config.state_path = path.clone();
            match read_json_object(path) {
                Ok(map) => {
                    validate_map_values(&map, &path.display().to_string(), &mut config.warnings);
                    config.state = map;
                }
                Err(warning) => config.warnings.push(warning),
            }
        }
        validate_env_values(&mut config.warnings);
        config
    }

    /// Resolve a key through every tier, skipping values an empty string does
    /// not make meaningful for. Returns the value and its source.
    pub fn resolve(&self, key: &str) -> Option<(String, Source)> {
        self.resolve_tiers(key, true)
    }

    fn resolve_tiers(&self, key: &str, include_run: bool) -> Option<(String, Source)> {
        let setting = setting_find(key);
        let keep_empty = setting.is_some_and(|s| s.keep_empty);
        let usable = |key: &str, value: &str| {
            (!value.is_empty() || keep_empty) && validate_setting(key, value).is_ok()
        };

        if include_run
            && let Some(value) = self.run.get(key)
            && usable(key, value)
        {
            return Some((value.clone(), Source::Run));
        }
        if let Some(value) = self.conversation.get(key)
            && usable(key, value)
        {
            return Some((value.clone(), Source::Conversation));
        }
        if let Some(env) = setting.map(|s| s.env)
            && let Ok(value) = std::env::var(env)
            && usable(key, &value)
        {
            return Some((value, Source::Env));
        }
        if let Some(value) = lookup_nested(&self.state, key).and_then(scalar_string)
            && usable(key, &value)
        {
            return Some((value, Source::State));
        }
        if let Some(value) = lookup_nested(&self.file, key).and_then(scalar_string)
            && usable(key, &value)
        {
            return Some((value, Source::File));
        }
        if let Some(default) = setting.and_then(|s| s.default) {
            return Some((default.to_string(), Source::Default));
        }
        None
    }

    /// Resolve a key, skipping empty values entirely.
    pub fn str(&self, key: &str) -> Option<String> {
        let (value, _) = self.resolve(key)?;
        if value.is_empty() {
            return None;
        }
        Some(value)
    }

    /// Which tier answered, or `None` when nothing resolves.
    pub fn source(&self, key: &str) -> Option<Source> {
        self.resolve(key).map(|(_, source)| source)
    }

    /// Resolve without the run-override tier (used to detect what a resumed
    /// conversation restores versus what the run overrides).
    pub fn str_below_run(&self, key: &str) -> Option<String> {
        self.resolve_tiers(key, false)
            .map(|(value, _)| value)
            .filter(|value| !value.is_empty())
    }

    pub fn bool_or(&self, key: &str, default: bool) -> bool {
        self.str(key)
            .and_then(|v| parse_bool(&v))
            .unwrap_or(default)
    }

    pub fn tristate_or(&self, key: &str) -> Option<TriState> {
        self.str(key).and_then(|v| parse_tristate(&v))
    }

    pub fn int_or(&self, key: &str, default: i64) -> i64 {
        self.str(key)
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(default)
    }

    pub fn duration_ms_or(&self, key: &str, default_ms: i64) -> i64 {
        self.str(key)
            .and_then(|v| {
                let ms = parse_duration_ms(&v);
                (ms >= 0).then_some(ms)
            })
            .unwrap_or(default_ms)
    }

    pub fn size_or(&self, key: &str, default: u64) -> u64 {
        self.str(key).map(|v| parse_size(&v)).unwrap_or(default)
    }

    pub fn tokens_or(&self, key: &str, default: i64) -> i64 {
        self.str(key)
            .and_then(|value| parse_count_checked(&value, 1000))
            .map(|tokens| tokens as i64)
            .unwrap_or(default)
    }

    /// Read a JSON string array from config.json.
    pub fn list(&self, key: &str) -> Option<Vec<String>> {
        let Value::Array(items) = lookup_nested(&self.file, key)? else {
            return None;
        };
        Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
        )
    }

    /// Immediate member names at `key` across both file tiers.
    pub fn object_keys(&self, key: &str) -> Vec<String> {
        let mut keys = Vec::new();
        for map in [&self.state, &self.file] {
            if let Some(Value::Object(object)) = lookup_nested(map, key) {
                for member in object.keys() {
                    if !keys.contains(member) {
                        keys.push(member.clone());
                    }
                }
            }
        }
        keys
    }

    /// Set or clear a value in the run-override tier.
    pub fn set_run(&mut self, key: &str, value: Option<&str>) {
        set_tier(&mut self.run, key, value);
    }

    /// Set or clear a value in the conversation tier (restored from a session).
    pub fn set_conversation(&mut self, key: &str, value: Option<&str>) {
        set_tier(&mut self.conversation, key, value);
    }

    pub fn clear_conversation(&mut self) {
        self.conversation.clear();
    }

    /// Atomically persist a nested key in config.json (or remove it when
    /// `value` is `None`) and update the in-memory tier.
    pub fn persist(&mut self, key: &str, value: Option<&str>) -> Result<()> {
        if !self.file_ok {
            return Err(CoreError::message(
                "config.json could not be parsed; refusing to overwrite it",
            ));
        }
        set_nested(&mut self.file, key, value);
        write_json(&self.file_path, &Value::Object(self.file.clone()))?;
        Ok(())
    }

    /// Atomically persist a JSON string array in config.json.
    pub fn persist_list(&mut self, key: &str, values: &[String]) -> Result<()> {
        if !self.file_ok {
            return Err(CoreError::message(
                "config.json could not be parsed; refusing to overwrite it",
            ));
        }
        let array = Value::Array(
            values
                .iter()
                .cloned()
                .map(Value::String)
                .collect::<Vec<_>>(),
        );
        set_nested_value(&mut self.file, key, Some(array));
        write_json(&self.file_path, &Value::Object(self.file.clone()))?;
        Ok(())
    }

    /// Atomically persist a nested key in state.json and update the tier.
    pub fn persist_state(&mut self, key: &str, value: Option<&str>) -> Result<()> {
        set_nested(&mut self.state, key, value);
        write_json(&self.state_path, &Value::Object(self.state.clone()))?;
        Ok(())
    }

    /// Persist a provider-bound selection to state.json in one write, so the
    /// next run starts where the last left off. Missing model/effort clear
    /// the stored values.
    pub fn persist_selection(
        &mut self,
        provider: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        self.state
            .insert("provider".into(), Value::String(provider.to_string()));
        self.state.insert(
            "model".into(),
            model.map_or(Value::Null, |value| Value::String(value.to_string())),
        );
        self.state.insert(
            "effort".into(),
            effort.map_or(Value::Null, |value| Value::String(value.to_string())),
        );
        write_json(&self.state_path, &Value::Object(self.state.clone()))?;
        Ok(())
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub fn state_path(&self) -> &Path {
        &self.state_path
    }
}

fn set_tier(tier: &mut BTreeMap<String, String>, key: &str, value: Option<&str>) {
    match value {
        Some(value) => {
            tier.insert(key.to_string(), value.to_string());
        }
        None => {
            tier.remove(key);
        }
    }
}

/// Insert or remove a dotted key inside a nested JSON document.
fn set_nested(map: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    set_nested_value(
        map,
        key,
        value.map(|value| Value::String(value.to_string())),
    );
}

fn set_nested_value(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    let mut segments: Vec<&str> = key.split('.').collect();
    let leaf = segments.pop().expect("key is nonempty");
    let mut node: &mut Map<String, Value> = map;
    for segment in &segments {
        let entry = node
            .entry(segment.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        node = entry.as_object_mut().expect("entry is object");
    }
    match value {
        Some(value) => {
            node.insert(leaf.to_string(), value);
        }
        None => {
            node.remove(leaf);
        }
    }
    // Prune objects the removal left empty, so a cleared subtree disappears.
    while let Some(last) = segments.pop() {
        let removed = if segments.is_empty() {
            let empty = map
                .get(last)
                .and_then(|v| v.as_object())
                .is_some_and(Map::is_empty);
            if empty {
                map.remove(last);
            }
            empty
        } else {
            let Some(object) = node_ref(map, &segments).and_then(|v| v.as_object_mut()) else {
                break;
            };
            let empty = object
                .get(last)
                .and_then(|v| v.as_object())
                .is_some_and(Map::is_empty);
            if empty {
                object.remove(last);
            }
            empty
        };
        if !removed {
            break;
        }
    }
}

fn node_ref<'a>(map: &'a mut Map<String, Value>, segments: &[&str]) -> Option<&'a mut Value> {
    let mut current = map.get_mut(segments[0])?;
    for segment in &segments[1..] {
        current = current.as_object_mut()?.get_mut(*segment)?;
    }
    Some(current)
}

fn read_json_object(path: &Path) -> std::result::Result<Map<String, Value>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        // Missing files are the normal first-run state, not a warning.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Map::new());
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(format!("{}: root is not an object", path.display())),
    }
}

/// Best-effort atomic write: temp file in the same directory, then rename
/// (replacing the destination first on Windows, where rename refuses to).
fn write_json(path: &Path, value: &Value) -> Result<()> {
    let body =
        serde_json::to_string_pretty(value).map_err(|e| CoreError::Message(e.to_string()))?;
    if let Some(parent) = path.parent() {
        crate::private::ensure_private_dir(parent)?;
    }
    let temp = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut file = crate::private::create_private(&temp)?;
        file.write_all(body.as_bytes())?;
    }
    #[cfg(windows)]
    {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
    std::fs::rename(&temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_validation() {
        assert!(validate_setting("bogus_key", "foo").is_err());
        assert!(validate_setting("providers.custom.base_url", "x").is_ok());
        assert!(validate_setting("providers.custom.api", "messages").is_ok());
        assert!(validate_setting("providers.custom.api", "message").is_err());
        assert!(validate_setting("providers.custom.port", "8080").is_ok());
        assert!(validate_setting("providers.custom.port", "0").is_err());
        assert!(validate_setting("providers.custom.max_tokens", "4096").is_ok());
        assert!(validate_setting("providers.custom.max_tokens", "lots").is_err());
        assert!(validate_setting("providers.custom.extra_headers", r#"{"X-Test":"ok"}"#).is_ok());
        assert!(validate_setting("providers.custom.extra_headers", "nope").is_err());
        assert!(validate_setting("providers.custom.extra_body", r#"{"temperature":0}"#).is_ok());
        assert!(validate_setting("providers.custom.typo", "x").is_err());
        assert!(validate_setting("compact.threshold", "85").is_ok());
        assert!(validate_setting("compact.threshold", "banana").is_err());
        assert!(validate_setting("compact.threshold", "0").is_err());
        assert!(validate_setting("compact.threshold", "101").is_err());
        assert!(validate_setting("markdown", "on").is_ok());
        assert!(validate_setting("markdown", "maybe").is_err());
        assert!(validate_setting("sort_models", "auto").is_ok());
        assert!(validate_setting("tool_output_cap", "50k").is_ok());
        assert!(validate_setting("tool_output_cap", "0").is_err());
        assert!(validate_setting("compact.keep_recent", "0").is_ok());
        assert!(validate_setting("compact.keep_recent", "nope").is_err());
        assert!(validate_setting("bash.timeout", "2m").is_ok());
        assert!(validate_setting("bash.timeout", "soon").is_err());
        assert!(validate_setting("max_turns", "0").is_ok());
        assert!(validate_setting("max_turns", "-1").is_err());
    }

    #[test]
    fn sidecar_lists_are_validated() {
        let mut config = Config::default();
        config.file.insert(
            "sidecars".into(),
            serde_json::json!(["mcp"]),
        );
        let mut warnings = Vec::new();
        validate_map_values(&config.file, "config.json", &mut warnings);
        assert!(warnings.is_empty());
        assert_eq!(config.list("sidecars"), Some(vec!["mcp".to_string()]));

        config.file.insert(
            "sidecars".into(),
            serde_json::json!(["nope", "mcp", "mcp"]),
        );
        let mut warnings = Vec::new();
        validate_map_values(&config.file, "config.json", &mut warnings);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("unknown sidecar 'nope'"));
        assert!(warnings[1].contains("duplicate sidecar 'mcp'"));
    }

    #[test]
    fn invalid_map_values_warn_and_are_skipped() {
        let mut config = Config::default();
        set_nested(&mut config.file, "compact.threshold", Some("banana"));
        set_nested(&mut config.file, "providers.openai.api", Some("message"));
        config.file.insert("model".into(), Value::Null);
        let mut warnings = Vec::new();
        validate_map_values(&config.file, "config.json", &mut warnings);
        assert_eq!(warnings.len(), 2);
        assert_eq!(config.str("compact.threshold").as_deref(), Some("85"));
        assert_eq!(config.str("providers.openai.api"), None);
    }

    #[test]
    fn tristate_parsing_keeps_auto_distinct() {
        use crate::config::{TriState, parse_tristate};
        assert_eq!(parse_tristate("auto"), Some(TriState::Auto));
        assert_eq!(parse_tristate("on"), Some(TriState::On));
        assert_eq!(parse_tristate("off"), Some(TriState::Off));
        assert_eq!(parse_tristate("bogus"), None);
        assert_eq!(TriState::Auto.as_bool(), None);
        assert_eq!(TriState::On.as_bool(), Some(true));
    }

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_duration_ms("2m"), 120_000);
        assert_eq!(parse_duration_ms("500ms"), 500);
        assert_eq!(parse_duration_ms("10"), 10_000);
        assert_eq!(parse_duration_ms("24h"), 86_400_000);
        assert_eq!(parse_duration_ms("bogus"), -1);
    }

    #[test]
    fn size_parsing() {
        assert_eq!(parse_size("50k"), 51_200);
        assert_eq!(parse_size("1m"), 1_048_576);
        assert_eq!(parse_size("4096"), 4096);
        assert_eq!(parse_size("x"), 0);
    }

    #[test]
    fn token_parsing() {
        assert_eq!(parse_token_count("128k"), 128_000);
        assert_eq!(parse_token_count("1m"), 1_000_000);
    }

    #[test]
    fn tier_order_and_defaults() {
        let mut config = Config::default();
        config.set_run("effort", Some("high"));
        assert_eq!(config.str("effort").as_deref(), Some("high"));
        assert_eq!(config.source("effort"), Some(Source::Run));
        // Unset keys with a default resolve at the default tier.
        assert_eq!(config.str("compact.threshold").as_deref(), Some("85"));
        config.set_run("effort", None);
        assert_eq!(config.source("effort"), None);
    }

    #[test]
    fn tokens_or_honors_explicit_zero() {
        let mut config = Config::default();
        config.set_run("compact.keep_recent", Some("0"));
        assert_eq!(config.tokens_or("compact.keep_recent", 20_000), 0);
        config.set_run("compact.keep_recent", Some("invalid"));
        assert_eq!(config.source("compact.keep_recent"), Some(Source::Default));
        assert_eq!(config.tokens_or("compact.keep_recent", 20_000), 20_000);
    }

    #[test]
    fn persist_selection_overwrites_cleared_values() {
        let dir = std::env::temp_dir().join(format!("turnip-config-test-{}", uuid::Uuid::new_v4()));
        let mut config = Config {
            file_path: dir.join("config.json"),
            state_path: dir.join("state.json"),
            ..Config::default()
        };
        config
            .persist_selection("openai", Some("gpt-5"), Some("high"))
            .unwrap();
        assert_eq!(config.str("provider").as_deref(), Some("openai"));
        assert_eq!(config.str("model").as_deref(), Some("gpt-5"));
        assert_eq!(config.str("effort").as_deref(), Some("high"));
        config.persist_selection("openai", None, None).unwrap();
        assert_eq!(config.str("model"), None);
        assert_eq!(config.str("effort"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn nested_persist_and_read() {
        let mut config = Config::default();
        set_nested(&mut config.file, "bash.timeout", Some("5m"));
        assert_eq!(
            lookup_nested(&config.file, "bash.timeout").and_then(scalar_string),
            Some("5m".to_string())
        );
        set_nested(&mut config.file, "bash.timeout", None);
        assert!(lookup_nested(&config.file, "bash").is_none());
    }
}
