//! Process-wide configuration.
//!
//! turnip is opinionated and meant to be forked: behavior is hardcoded and
//! configuration covers only what cannot be known ahead of time — provider
//! connection details, model/effort selection, the file-tool path policy,
//! and the first-run marker. Change anything else by forking.
//!
//! Settings resolve in this order (first tier that defines a key wins):
//!
//! ```text
//! run override -> resumed conversation -> environment -> state.json -> config.json
//! ```
//!
//! `config.json` holds user preferences; `state.json` holds machine-local
//! state (last selection, session bookkeeping) that a settings sync should not
//! clobber. Files live under the platform directories (`~/.config/turnip`,
//! `~/.local/state/turnip` on Linux; `%APPDATA%\turnip`, `%LOCALAPPDATA%\turnip`
//! on Windows), overridable with `TURNIP_CONFIG_DIR` and `TURNIP_STATE_DIR`.
//! Nested keys are dotted paths (`providers.openai.base_url`);
//! the `providers.<id>.*` namespace holds known provider leaves read by the
//! registry.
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
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Run => "run",
            Source::Conversation => "conversation",
            Source::Env => "env",
            Source::State => "state",
            Source::File => "config",
        }
    }
}

/// The kind of a setting, which selects its value grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    String,
    /// on|off.
    Bool,
}

/// One registry row describing a setting.
#[derive(Debug)]
pub struct Setting {
    /// Canonical dotted key.
    pub key: &'static str,
    /// Environment variable (derived from the key with the TURNIP_ prefix).
    pub env: &'static str,
    pub description: &'static str,
    pub kind: Kind,
    /// An empty string is meaningful.
    pub keep_empty: bool,
}

const fn setting(
    key: &'static str,
    env: &'static str,
    description: &'static str,
    kind: Kind,
) -> Setting {
    Setting {
        key,
        env,
        description,
        kind,
        keep_empty: false,
    }
}

/// The known settings, ordered for display. The registry drives validation
/// and `/config` output; anything not listed is not a setting.
pub const SETTINGS: &[Setting] = &[
    setting(
        "provider",
        "TURNIP_PROVIDER",
        "Provider id to use; autoselected from configured providers when unset.",
        Kind::String,
    ),
    setting(
        "model",
        "TURNIP_MODEL",
        "Model id; defaults to the provider's default model when it has one.",
        Kind::String,
    ),
    setting(
        "effort",
        "TURNIP_EFFORT",
        "Reasoning effort, when the model accepts one (e.g. low, medium, high).",
        Kind::String,
    ),
    setting(
        "setup_done",
        "TURNIP_SETUP_DONE",
        "Whether first-run settings setup has completed (on|off).",
        Kind::Bool,
    ),
    Setting {
        key: "providers.openai-compatible.base_url",
        env: "TURNIP_OPENAI_BASE_URL",
        description: "Base URL for the openai-compatible provider.",
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.openai-compatible.api_key",
        env: "TURNIP_OPENAI_API_KEY",
        description: "API key for the openai-compatible provider.",
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.anthropic-compatible.base_url",
        env: "TURNIP_ANTHROPIC_BASE_URL",
        description: "Base URL for the anthropic-compatible provider.",
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.anthropic-compatible.api_key",
        env: "TURNIP_ANTHROPIC_API_KEY",
        description: "API key for the anthropic-compatible provider.",
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.github-copilot.base_url",
        env: "TURNIP_COPILOT_BASE_URL",
        description: "Base URL override for GitHub Copilot (defaults to the endpoint in the Copilot token).",
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.github-copilot.api_key",
        env: "TURNIP_COPILOT_GITHUB_TOKEN",
        description: "Copilot token for github-copilot (or run `turnip login github-copilot`).",
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.llamacpp.base_url",
        env: "TURNIP_LLAMACPP_BASE_URL",
        description: "Base URL for llama.cpp's server.",
        kind: Kind::String,
        keep_empty: true,
    },
    Setting {
        key: "providers.ollama.base_url",
        env: "TURNIP_OLLAMA_BASE_URL",
        description: "Base URL for ollama's OpenAI-compatible endpoint.",
        kind: Kind::String,
        keep_empty: true,
    },
    setting(
        "path.allow",
        "TURNIP_PATH_ALLOW",
        "Comma-separated path globs the file tools (read/edit/write) may access; empty allows all paths. Bash is unrestricted; this is not a sandbox.",
        Kind::String,
    ),
    setting(
        "path.deny",
        "TURNIP_PATH_DENY",
        "Comma-separated path globs the file tools (read/edit/write) must not access. Bash is unrestricted; this is not a sandbox.",
        Kind::String,
    ),
];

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
        Kind::Bool => {
            if parse_bool(value).is_none() {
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

/// Parse a boolean setting value.
pub fn parse_bool(input: &str) -> Option<bool> {
    match input.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Some(true),
        "off" | "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Directory holding turnip's user configuration files.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TURNIP_CONFIG_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    dirs::config_dir().map(|d| d.join("turnip"))
}

/// Directory holding turnip's machine-local state (sessions, last selection).
pub fn state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TURNIP_STATE_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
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
        let setting = setting_find(key);
        let keep_empty = setting.is_some_and(|s| s.keep_empty);
        let usable = |key: &str, value: &str| {
            (!value.is_empty() || keep_empty) && validate_setting(key, value).is_ok()
        };

        if let Some(value) = self.run.get(key)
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
        assert!(validate_setting("path.allow", "src/**").is_ok());
        assert!(validate_setting("setup_done", "on").is_ok());
        assert!(validate_setting("setup_done", "maybe").is_err());
        assert!(validate_setting("markdown", "on").is_err());
    }

    #[test]
    fn sidecar_lists_are_validated() {
        let mut config = Config::default();
        config
            .file
            .insert("sidecars".into(), serde_json::json!(["mcp"]));
        let mut warnings = Vec::new();
        validate_map_values(&config.file, "config.json", &mut warnings);
        assert!(warnings.is_empty());
        assert_eq!(config.list("sidecars"), Some(vec!["mcp".to_string()]));

        config
            .file
            .insert("sidecars".into(), serde_json::json!(["nope", "mcp", "mcp"]));
        let mut warnings = Vec::new();
        validate_map_values(&config.file, "config.json", &mut warnings);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("unknown sidecar 'nope'"));
        assert!(warnings[1].contains("duplicate sidecar 'mcp'"));
    }

    #[test]
    fn invalid_map_values_warn_and_are_skipped() {
        let mut config = Config::default();
        set_nested(&mut config.file, "setup_done", Some("banana"));
        set_nested(&mut config.file, "providers.openai.api", Some("message"));
        config.file.insert("model".into(), Value::Null);
        let mut warnings = Vec::new();
        validate_map_values(&config.file, "config.json", &mut warnings);
        assert_eq!(warnings.len(), 2);
        assert_eq!(config.str("setup_done"), None);
        assert_eq!(config.str("providers.openai.api"), None);
    }

    #[test]
    fn tier_order() {
        let mut config = Config::default();
        config.set_run("effort", Some("high"));
        assert_eq!(config.str("effort").as_deref(), Some("high"));
        assert_eq!(config.source("effort"), Some(Source::Run));
        config.set_run("effort", None);
        assert_eq!(config.source("effort"), None);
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
        set_nested(
            &mut config.file,
            "providers.openai.base_url",
            Some("https://x"),
        );
        assert_eq!(
            lookup_nested(&config.file, "providers.openai.base_url").and_then(scalar_string),
            Some("https://x".to_string())
        );
        set_nested(&mut config.file, "providers.openai.base_url", None);
        assert!(lookup_nested(&config.file, "providers.openai").is_none());
    }
}
