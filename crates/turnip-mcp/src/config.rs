use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::Result;

/// Top-level MCP config: named stdio servers.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub servers: BTreeMap<String, ServerConfig>,
}

/// One stdio MCP server launch definition.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
}

pub fn load(path: Option<&Path>) -> Result<Config> {
    let path = resolve_path(path)?;
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("cannot read MCP config {}: {error}", path.display()))?;
    let config: Config = serde_json::from_str(&text)
        .map_err(|error| format!("invalid MCP config {}: {error}", path.display()))?;
    validate(&config, &path)?;
    Ok(config)
}

fn resolve_path(path: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = path {
        return Ok(path.to_path_buf());
    }
    if let Ok(path) = std::env::var("TURNIP_MCP_CONFIG")
        && !path.is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    dirs::config_dir()
        .map(|dir| dir.join("turnip").join("mcp.json"))
        .ok_or_else(|| {
            "cannot determine the config directory; pass --config or set TURNIP_MCP_CONFIG".into()
        })
}

fn validate(config: &Config, path: &Path) -> Result<()> {
    for (name, server) in &config.servers {
        if name.trim().is_empty() {
            return Err(format!("{}: server names cannot be empty", path.display()));
        }
        if server.command.trim().is_empty() {
            return Err(format!(
                "{}: servers.{name}.command cannot be empty",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_fields_and_empty_commands() {
        let config: std::result::Result<Config, _> = serde_json::from_str(
            r#"{"servers":{"fs":{"command":"server","url":"http://example.test"}}}"#,
        );
        assert!(config.is_err());

        let config: Config = serde_json::from_str(
            r#"{"servers":{"fs":{"command":"server","args":["."],"env":{"A":"1"}}}}"#,
        )
        .unwrap();
        assert_eq!(config.servers["fs"].args, vec!["."]);
        assert_eq!(config.servers["fs"].env["A"], "1");
        assert!(validate(&config, Path::new("mcp.json")).is_ok());

        let empty: Config = serde_json::from_str(r#"{"servers":{"fs":{"command":" "}}}"#).unwrap();
        assert!(validate(&empty, Path::new("mcp.json")).is_err());
    }
}
