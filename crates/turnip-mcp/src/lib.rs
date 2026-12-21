//! Standalone stdio MCP client CLI for turnip sidecar workflows.

pub mod cli;
mod client;
mod config;

use std::io::{self, Read, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::cli::{Cli, Command};
use crate::client::StdioClient;
use crate::config::{Config, ServerConfig};

pub type Result<T, E = String> = std::result::Result<T, E>;

pub fn run(cli: Cli) -> Result<u8> {
    if cli.timeout == 0 {
        return Err("--timeout must be at least 1 second".into());
    }
    let config = config::load(cli.config.as_deref())?;
    let timeout = std::time::Duration::from_secs(cli.timeout);
    let mut stdout = io::stdout().lock();
    let code = match cli.command {
        Command::List { server } => {
            let value = list_tools(&config, server.as_deref(), timeout)?;
            write_json(&mut stdout, &value, cli.pretty)?;
            0
        }
        Command::Describe { server, tool } => {
            let value = describe_tool(&config, &server, &tool, timeout)?;
            write_json(&mut stdout, &value, cli.pretty)?;
            0
        }
        Command::Call {
            server,
            tool,
            args,
            args_file,
        } => {
            let arguments = read_arguments(args, args_file.as_deref())?;
            let result = call_tool(&config, &server, &tool, arguments, timeout)?;
            write_json(&mut stdout, &result, cli.pretty)?;
            if result.get("isError").and_then(Value::as_bool) == Some(true) {
                1
            } else {
                0
            }
        }
    };
    Ok(code)
}

fn list_tools(
    config: &Config,
    server: Option<&str>,
    timeout: std::time::Duration,
) -> Result<Value> {
    let selected: Vec<(&str, &ServerConfig)> = match server {
        Some(name) => vec![(
            name,
            config
                .servers
                .get(name)
                .ok_or_else(|| format!("unknown MCP server '{name}'"))?,
        )],
        None => config
            .servers
            .iter()
            .map(|(name, server)| (name.as_str(), server))
            .collect(),
    };
    let mut servers = Vec::new();
    for (name, server) in selected {
        let tools = list_server_tools(name, server, timeout)?;
        servers.push(json!({"name": name, "tools": tools}));
    }
    Ok(json!({"servers": servers}))
}

fn describe_tool(
    config: &Config,
    server_name: &str,
    tool_name: &str,
    timeout: std::time::Duration,
) -> Result<Value> {
    let server = config
        .servers
        .get(server_name)
        .ok_or_else(|| format!("unknown MCP server '{server_name}'"))?;
    let tools = list_server_tools(server_name, server, timeout)?;
    if let Some(tool) = tools
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(tool_name))
    {
        return Ok(tool.clone());
    }
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    if names.is_empty() {
        Err(format!("MCP server '{server_name}' exposes no tools"))
    } else {
        Err(format!(
            "unknown tool '{tool_name}' on '{server_name}' — available: {}",
            names.join(", ")
        ))
    }
}

fn call_tool(
    config: &Config,
    server_name: &str,
    tool_name: &str,
    arguments: Value,
    timeout: std::time::Duration,
) -> Result<Value> {
    let server = config
        .servers
        .get(server_name)
        .ok_or_else(|| format!("unknown MCP server '{server_name}'"))?;
    let mut client = StdioClient::connect(server_name, server, timeout)?;
    client.call_tool(tool_name, arguments)
}

fn list_server_tools(
    server_name: &str,
    server: &ServerConfig,
    timeout: std::time::Duration,
) -> Result<Vec<Value>> {
    let mut client = StdioClient::connect(server_name, server, timeout)?;
    client.list_tools()
}

fn read_arguments(args: Option<String>, args_file: Option<&Path>) -> Result<Value> {
    let text = if let Some(file) = args_file {
        if file == Path::new("-") {
            let mut text = String::new();
            io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| format!("cannot read arguments from stdin: {error}"))?;
            text
        } else {
            std::fs::read_to_string(file)
                .map_err(|error| format!("cannot read {}: {error}", file.display()))?
        }
    } else {
        args.unwrap_or_else(|| "{}".into())
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("arguments are not valid JSON: {error}"))?;
    if !value.is_object() {
        return Err("arguments must be a JSON object".into());
    }
    Ok(value)
}

fn write_json(out: &mut impl Write, value: &Value, pretty: bool) -> Result<()> {
    let written = if pretty {
        serde_json::to_writer_pretty(&mut *out, value)
    } else {
        serde_json::to_writer(&mut *out, value)
    };
    written.map_err(|error| format!("cannot write output: {error}"))?;
    writeln!(out).map_err(|error| format!("cannot write output: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn arguments_must_be_a_json_object() {
        assert_eq!(
            read_arguments(Some(r#"{"path":"x"}"#.into()), None).unwrap(),
            json!({"path": "x"})
        );
        assert!(read_arguments(Some("[1,2]".into()), None).is_err());
        assert!(read_arguments(Some("nope".into()), None).is_err());
    }

    #[test]
    fn unknown_servers_are_reported() {
        let config = Config {
            servers: BTreeMap::new(),
        };
        let error =
            list_tools(&config, Some("missing"), std::time::Duration::from_secs(1)).unwrap_err();
        assert!(error.contains("unknown MCP server 'missing'"));
    }
}
