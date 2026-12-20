//! Tool definitions and execution. Tools run synchronously on the agent
//! thread and report progress through the callbacks in [`ToolIo`]; their
//! return value is the model-facing output (recoverable errors included).

pub mod bash;
pub mod edit;
pub mod image_sniff;
pub mod job;
pub mod read;
pub mod write;

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::provider::ToolDef;
use crate::config::Config;
use crate::item::ItemImage;

/// Everything a tool needs to run: the working directory to resolve paths
/// against, and the configuration (output caps, timeouts, shell).
#[derive(Debug, Clone)]
pub struct ToolEnv {
    pub cwd: PathBuf,
    pub config: Config,
}

/// Receives live tool output while it runs. Implemented by the frontend
/// (and by [`NullSink`] for tests and library consumers).
pub trait ToolSink {
    /// Live output bytes, for terminal display as they arrive.
    fn display(&mut self, bytes: &[u8]);
    /// Display-only note (e.g. a diff preview); never sent to the model.
    fn note(&mut self, text: &str);
    /// Pumped while the tool waits; returning false interrupts it.
    fn tick(&mut self) -> bool;
}

/// A sink that discards output and never interrupts.
pub struct NullSink;

impl ToolSink for NullSink {
    fn display(&mut self, _bytes: &[u8]) {}
    fn note(&mut self, _text: &str) {}
    fn tick(&mut self) -> bool {
        true
    }
}

/// Per-call channels between a running tool and the frontend.
pub struct ToolIo<'a> {
    pub sink: Option<&'a mut dyn ToolSink>,
    /// Resolved image-input capability for the active model.
    pub image_input: bool,
    /// Images the tool attached for the next request (base64 + metadata).
    pub images: Vec<ItemImage>,
    /// Length of a trailing model-only annotation in the returned output.
    pub hidden_tail: usize,
    /// The run was cut short by a user interrupt.
    pub interrupted: bool,
}

impl<'a> ToolIo<'a> {
    /// A disconnected io context: no display, no interruption.
    pub fn quiet() -> ToolIo<'a> {
        ToolIo {
            sink: None,
            image_input: false,
            images: Vec::new(),
            hidden_tail: 0,
            interrupted: false,
        }
    }

    fn display(&mut self, bytes: &[u8]) {
        if let Some(sink) = self.sink.as_mut() {
            sink.display(bytes);
        }
    }

    fn note(&mut self, text: &str) {
        if let Some(sink) = self.sink.as_mut() {
            sink.note(text);
        }
    }

    /// Pump the frontend once; false interrupts the tool.
    pub fn tick(&mut self) -> bool {
        match self.sink.as_mut() {
            Some(sink) => sink.tick(),
            None => true,
        }
    }
}

/// One executable agent tool.
pub trait Tool: Send + Sync {
    fn def(&self) -> ToolDef;
    /// Execute with parsed arguments; the return value is the model-facing
    /// output, including recoverable errors.
    fn run(&self, args: &Value, io: &mut ToolIo) -> String;
}

/// The tool set advertised to the model and dispatched by the agent loop.
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new(env: ToolEnv) -> ToolRegistry {
        let jobs = Arc::new(job::JobStore::new(env.cwd.clone()));
        ToolRegistry {
            tools: vec![
                Box::new(read::ReadTool { env: env.clone() }),
                Box::new(edit::EditTool { env: env.clone() }),
                Box::new(write::WriteTool { env: env.clone() }),
                Box::new(bash::BashTool::with_jobs(env.clone(), Arc::clone(&jobs))),
                Box::new(job::JobTool { env, jobs }),
            ],
        }
    }

    /// Definitions advertised to the model.
    pub fn defs(&self) -> Vec<ToolDef> {
        self.tools.iter().map(|tool| tool.def()).collect()
    }

    pub fn find(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .map(|tool| tool.as_ref())
            .find(|tool| tool.def().name == name)
    }

    /// Dispatch one call, answering unknown tools and malformed arguments
    /// with recoverable errors the model can act on.
    pub fn dispatch(&self, name: &str, arguments: &str, io: &mut ToolIo) -> String {
        let Some(tool) = self.find(name) else {
            return format!("error: unknown tool '{name}'");
        };
        let args: Value = match serde_json::from_str(arguments) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(_) => return "error: tool arguments must be a JSON object".to_string(),
            Err(error) => return format!("error: invalid arguments JSON: {error}"),
        };
        tool.run(&args, io)
    }
}

/// Resolve a tool path argument against the tool environment's cwd.
pub(crate) fn resolve_path(env: &ToolEnv, path: &str) -> PathBuf {
    let expanded = shellexpand_home(env, path);
    let path = PathBuf::from(expanded);
    let path = if path.is_absolute() {
        path
    } else {
        env.cwd.join(path)
    };
    normalize_path(&path)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Split a comma or newline separated configuration pattern list.
pub(crate) fn config_patterns(value: &str) -> Vec<&str> {
    value
        .split([',', '\n'])
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .collect()
}

/// Match `pattern` against `text`: `**` matches across `/`, `*` stays within
/// one path component, and `?` matches one non-separator character.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    fn matches(pattern: &[char], text: &[char]) -> bool {
        let Some((&first, rest)) = pattern.split_first() else {
            return text.is_empty();
        };
        match first {
            '*' => {
                if rest.first() == Some(&'*') {
                    let mut rest = rest;
                    while rest.first() == Some(&'*') {
                        rest = &rest[1..];
                    }
                    if rest.first() == Some(&'/') {
                        let rest = &rest[1..];
                        return matches(rest, text)
                            || (0..text.len()).any(|index| {
                                text[index] == '/' && matches(rest, &text[index + 1..])
                            });
                    }
                    (0..=text.len()).any(|index| matches(rest, &text[index..]))
                } else {
                    for index in 0..=text.len() {
                        if matches(rest, &text[index..]) {
                            return true;
                        }
                        if index == text.len() || text[index] == '/' {
                            break;
                        }
                    }
                    false
                }
            }
            '?' => {
                !text.is_empty()
                    && text[0] != '/'
                    && matches(rest, &text[1..])
            }
            literal => {
                !text.is_empty()
                    && text[0] == literal
                    && matches(rest, &text[1..])
            }
        }
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    matches(&pattern, &text)
}

fn pattern_paths(env: &ToolEnv, value: &str) -> Vec<String> {
    config_patterns(value)
        .into_iter()
        .map(|pattern| {
            let expanded = shellexpand_home(env, pattern);
            let path = PathBuf::from(expanded);
            let path = if path.is_absolute() {
                path
            } else {
                env.cwd.join(path)
            };
            normalize_path(&path)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

fn path_matches(pattern: &str, path: &str) -> bool {
    if glob_match(pattern, path) {
        return true;
    }
    !pattern.contains(['*', '?'])
        && path
            .strip_prefix(pattern)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Resolve every existing symlink component of `path`, appending any missing
/// tail components so policy checks also cover files that do not exist yet.
fn canonical_target(path: &Path) -> PathBuf {
    fn resolve(path: &Path, depth: usize) -> PathBuf {
        if depth > 40 {
            return normalize_path(path);
        }
        if let Ok(canonical) = std::fs::canonicalize(path) {
            return canonical;
        }
        if let Ok(metadata) = std::fs::symlink_metadata(path) {
            if metadata.file_type().is_symlink() {
                if let Ok(target) = std::fs::read_link(path) {
                    let target = if target.is_absolute() {
                        target
                    } else {
                        path.parent().unwrap_or(Path::new("")).join(target)
                    };
                    return resolve(&target, depth + 1);
                }
            }
        }
        let mut missing = Vec::new();
        let mut probe = path.to_path_buf();
        loop {
            if let Ok(mut base) = std::fs::canonicalize(&probe) {
                for part in missing.iter().rev() {
                    base.push(part);
                }
                return base;
            }
            let Some(name) = probe.file_name().map(|name| name.to_os_string()) else {
                return normalize_path(path);
            };
            missing.push(name);
            let Some(parent) = probe.parent().map(Path::to_path_buf) else {
                return normalize_path(path);
            };
            if parent == probe {
                return normalize_path(path);
            }
            probe = parent;
        }
    }
    resolve(&normalize_path(path), 0)
}

/// Canonicalize the non-glob prefix of a policy pattern so patterns rooted at
/// symlinked directories describe the same target as the paths they govern.
fn canonical_pattern(pattern: &str) -> String {
    if let Some(cut) = pattern.find(['*', '?']) {
        let head = &pattern[..cut];
        if let Some(slash) = head.rfind('/') {
            let prefix = &head[..slash];
            if prefix.is_empty() {
                return pattern.to_string();
            }
            let mut canonical = canonical_target(Path::new(prefix))
                .to_string_lossy()
                .replace('\\', "/");
            canonical.push_str(&pattern[slash..]);
            return canonical;
        }
        return pattern.to_string();
    }
    canonical_target(Path::new(pattern))
        .to_string_lossy()
        .replace('\\', "/")
}

/// Enforce the configured `path.allow` / `path.deny` policy for a file tool.
pub(crate) fn check_path(
    env: &ToolEnv,
    resolved: &Path,
    display: &str,
) -> Result<(), String> {
    let normalized = normalize_path(resolved);
    let canonical = canonical_target(&normalized);
    let path = normalized.to_string_lossy().replace('\\', "/");
    let target = canonical.to_string_lossy().replace('\\', "/");
    if let Some(allow) = env.config.str("path.allow") {
        let patterns = pattern_paths(env, &allow);
        if !patterns.is_empty() {
            let canonical_patterns: Vec<String> =
                patterns.iter().map(|pattern| canonical_pattern(pattern)).collect();
            let allowed = patterns.iter().any(|pattern| path_matches(pattern, &path))
                && canonical_patterns
                    .iter()
                    .any(|pattern| path_matches(pattern, &target));
            if !allowed {
                return Err(format!(
                    "denied: {display} does not match any path.allow pattern"
                ));
            }
        }
    }
    if let Some(deny) = env.config.str("path.deny") {
        let patterns = pattern_paths(env, &deny);
        let check = |patterns: Vec<String>, path: &str| {
            patterns
                .into_iter()
                .find(|pattern| path_matches(pattern, path))
        };
        let canonical_patterns: Vec<String> =
            patterns.iter().map(|pattern| canonical_pattern(pattern)).collect();
        if let Some(pattern) = check(patterns, &path)
            .or_else(|| check(canonical_patterns, &target))
        {
            return Err(format!(
                "denied: {display} matches path.deny pattern '{pattern}'"
            ));
        }
    }
    Ok(())
}

/// The user's home directory, when the platform reports one.
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// `~` expands to the home directory in tool path arguments.
pub(crate) fn shellexpand_home(env: &ToolEnv, path: &str) -> String {
    if path == "~" {
        return home_dir()
            .unwrap_or_else(|| env.cwd.clone())
            .to_string_lossy()
            .into_owned();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

/// Display path relative to the tool cwd when inside it (compact tool lines).
pub(crate) fn display_path(env: &ToolEnv, path: &PathBuf) -> String {
    if let Ok(relative) = path.strip_prefix(&env.cwd) {
        let relative = relative.to_string_lossy().into_owned();
        if !relative.is_empty() {
            return relative;
        }
    }
    path.to_string_lossy().into_owned()
}

/// Head+tail truncation of a tool output to the configured cap, with a
/// model-facing elision note appended.
pub(crate) fn cap_output(env: &ToolEnv, output: &str) -> String {
    let cap = env.config.size_or("tool_output_cap", 50 * 1024) as usize;
    let bytes = output.as_bytes();
    if bytes.len() <= cap {
        return output.to_string();
    }
    let mut cut = crate::text::truncate_head_tail(bytes, cap);
    // Keep the string valid UTF-8.
    while let Err(_) = std::str::from_utf8(&cut) {
        cut.pop();
    }
    String::from_utf8(cut).expect("valid utf-8 after trimming")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn globs_match_paths_and_separators() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "src/provider/main.rs"));
        assert!(glob_match("src/**/main.rs", "src/main.rs"));
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/?.rs", "src/ab.rs"));
    }

    #[test]
    fn path_policy_allows_and_denies() {
        let cwd = std::env::temp_dir().join(format!(
            "turnip-test-policy-{}",
            uuid::Uuid::new_v4()
        ));
        let mut config = Config::default();
        config.set_run("path.deny", Some("secret, **/*.pem"));
        let env = ToolEnv {
            cwd: cwd.clone(),
            config,
        };
        let denied = resolve_path(&env, "secret/key");
        let display = display_path(&env, &denied);
        assert!(check_path(&env, &denied, &display).is_err());
        let pem = resolve_path(&env, "certs/server.pem");
        let display = display_path(&env, &pem);
        assert!(check_path(&env, &pem, &display).is_err());
        let allowed = resolve_path(&env, "src/main.rs");
        let display = display_path(&env, &allowed);
        assert!(check_path(&env, &allowed, &display).is_ok());

        let mut config = Config::default();
        config.set_run("path.allow", Some("src/**"));
        let env = ToolEnv { cwd, config };
        let allowed = resolve_path(&env, "src/main.rs");
        assert!(check_path(&env, &allowed, "src/main.rs").is_ok());
        let outside = resolve_path(&env, "README.md");
        assert!(check_path(&env, &outside, "README.md").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn path_policy_follows_direct_and_parent_symlinks() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "turnip-test-symlink-policy-{}",
            uuid::Uuid::new_v4()
        ));
        let cwd = root.join("workspace");
        let outside = root.join("outside");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        symlink(outside.join("secret.txt"), cwd.join("link.txt")).unwrap();
        symlink(&outside, cwd.join("linkdir")).unwrap();

        let mut config = Config::default();
        config.set_run(
            "path.allow",
            Some(&format!("{}/**", cwd.to_string_lossy())),
        );
        let env = ToolEnv {
            cwd: cwd.clone(),
            config,
        };
        for relative in ["link.txt", "linkdir/secret.txt", "linkdir/new.txt"] {
            let path = resolve_path(&env, relative);
            let display = display_path(&env, &path);
            assert!(
                check_path(&env, &path, &display).is_err(),
                "{relative} escaped path.allow"
            );
        }
        let inside = resolve_path(&env, "inside.txt");
        assert!(check_path(&env, &inside, "inside.txt").is_ok());

        let mut config = Config::default();
        config.set_run(
            "path.deny",
            Some(&format!("{}/**", outside.to_string_lossy())),
        );
        let env = ToolEnv {
            cwd: cwd.clone(),
            config,
        };
        for relative in ["link.txt", "linkdir/secret.txt", "linkdir/new.txt"] {
            let path = resolve_path(&env, relative);
            let display = display_path(&env, &path);
            assert!(
                check_path(&env, &path, &display).is_err(),
                "{relative} matched path.deny through a symlink"
            );
        }
        std::fs::remove_dir_all(&root).ok();
    }
}
