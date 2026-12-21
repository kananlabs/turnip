use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::Result;
use crate::config::ServerConfig;

const PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_STDERR_BYTES: usize = 8 * 1024;
const MAX_PAGES: usize = 100;

pub struct StdioClient {
    name: String,
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Result<Value>>,
    stderr: Arc<Mutex<String>>,
    timeout: Duration,
    next_id: u64,
}

impl StdioClient {
    pub fn connect(name: &str, config: &ServerConfig, timeout: Duration) -> Result<StdioClient> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn().map_err(|error| {
            format!(
                "cannot start MCP server '{name}' ({}): {error}",
                config.command
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("MCP server '{name}' has no stdin pipe"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("MCP server '{name}' has no stdout pipe"))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| format!("MCP server '{name}' has no stderr pipe"))?;

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let line = match line {
                    Ok(line) => line,
                    Err(error) => {
                        let _ = tx.send(Err(format!("cannot read MCP stdout: {error}")));
                        return;
                    }
                };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(&line) {
                    Ok(value) => {
                        if tx.send(Ok(value)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        let preview: String = line.chars().take(200).collect();
                        let _ = tx.send(Err(format!(
                            "MCP server returned invalid JSON ({error}): {preview}"
                        )));
                        return;
                    }
                }
            }
        });

        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_writer = Arc::clone(&stderr);
        thread::spawn(move || {
            let reader = BufReader::new(stderr_pipe);
            for line in reader.lines().map_while(std::result::Result::ok) {
                let mut buffer = stderr_writer.lock().unwrap_or_else(|e| e.into_inner());
                buffer.push_str(&line);
                buffer.push('\n');
                if buffer.len() > MAX_STDERR_BYTES {
                    let cut = buffer.len() - MAX_STDERR_BYTES;
                    let cut = buffer
                        .char_indices()
                        .map(|(index, _)| index)
                        .find(|index| *index >= cut)
                        .unwrap_or(buffer.len());
                    buffer.drain(..cut);
                }
            }
        });

        let mut client = StdioClient {
            name: name.to_string(),
            child,
            stdin,
            rx,
            stderr,
            timeout,
            next_id: 1,
        };
        client.initialize()?;
        Ok(client)
    }

    fn initialize(&mut self) -> Result<()> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "turnip-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
        .map_err(|error| self.context(error))?;
        self.notify("notifications/initialized", None)
            .map_err(|error| self.context(error))
    }

    pub fn list_tools(&mut self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self
                .request("tools/list", params)
                .map_err(|error| self.context(error))?;
            let page = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| self.context("tools/list result has no tools array".into()))?;
            tools.extend(page.iter().cloned());
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(String::from);
            if cursor.is_none() {
                return Ok(tools);
            }
        }
        Err(self.context(format!(
            "tools/list exceeded {MAX_PAGES} pages without finishing"
        )))
    }

    pub fn call_tool(&mut self, tool: &str, arguments: Value) -> Result<Value> {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
            .map_err(|error| self.context(error))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.send(&message)?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let message = self.receive(deadline)?;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    return Err(format!("MCP error {}: {}", method, format_rpc_error(error)));
                }
                return message
                    .get("result")
                    .cloned()
                    .ok_or_else(|| format!("MCP response to '{method}' has no result"));
            }
            if let Some(server_method) = message.get("method").and_then(Value::as_str)
                && let Some(request_id) = message.get("id").cloned()
            {
                self.answer_server_request(server_method, request_id)?;
            }
        }
    }

    fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        self.send(&message)
    }

    fn answer_server_request(&mut self, method: &str, id: Value) -> Result<()> {
        let response = if method == "ping" {
            json!({"jsonrpc": "2.0", "id": id, "result": {}})
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("method not found: {method}")}
            })
        };
        self.send(&response)
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let mut line = serde_json::to_string(message)
            .map_err(|error| format!("cannot encode JSON: {error}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|error| format!("cannot write to MCP server: {error}"))
    }

    fn receive(&self, deadline: Instant) -> Result<Value> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "timed out after {}s waiting for MCP response",
                self.timeout.as_secs()
            ));
        }
        match self.rx.recv_timeout(remaining) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "timed out after {}s waiting for MCP response",
                self.timeout.as_secs()
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("MCP server closed stdout before responding".into())
            }
        }
    }

    fn context(&self, message: String) -> String {
        let stderr = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        let stderr = stderr.trim();
        if stderr.is_empty() {
            format!("MCP server '{}': {message}", self.name)
        } else {
            format!(
                "MCP server '{}': {message}\nserver stderr:\n{stderr}",
                self.name
            )
        }
    }
}

fn format_rpc_error(error: &Value) -> String {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    let code = error
        .get("code")
        .and_then(Value::as_i64)
        .map(|code| format!(" (code {code})"))
        .unwrap_or_default();
    match error.get("data") {
        Some(data) => format!("{message}{code}: {data}"),
        None => format!("{message}{code}"),
    }
}

impl Drop for StdioClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
