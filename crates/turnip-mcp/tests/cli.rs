#![cfg(unix)]

use std::process::Command;

use serde_json::{Value, json};

const MOCK_SERVER: &str = r#"
read init
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"0"}}}'
read initialized
read request
case "$request" in
  *'"method":"tools/list"'*)
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]}}'
    ;;
  *'"method":"tools/call"'*'"text":"fail"'*)
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"boom"}],"isError":true}}'
    ;;
  *'"method":"tools/call"'*)
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}'
    ;;
  *)
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"unexpected request"}}'
    ;;
esac
"#;

fn fixture() -> (std::path::PathBuf, std::path::PathBuf) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("turnip-mcp-test-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("mcp.json");
    let body = json!({
        "servers": {
            "mock": {
                "command": "sh",
                "args": ["-c", MOCK_SERVER],
                "env": {}
            }
        }
    });
    std::fs::write(&config, serde_json::to_vec(&body).unwrap()).unwrap();
    (dir, config)
}

fn run(config: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_turnip-mcp"))
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn lists_describes_and_calls_stdio_tools() {
    let (dir, config) = fixture();

    let output = run(&config, &["list"]);
    assert!(output.status.success(), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["servers"][0]["name"], "mock");
    assert_eq!(body["servers"][0]["tools"][0]["name"], "echo");

    let output = run(&config, &["describe", "mock", "echo"]);
    assert!(output.status.success(), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["name"], "echo");
    assert_eq!(body["inputSchema"]["required"][0], "text");

    let output = run(
        &config,
        &["call", "mock", "echo", "--args", r#"{"text":"hello"}"#],
    );
    assert!(output.status.success(), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["content"][0]["text"], "ok");

    let output = run(
        &config,
        &["call", "mock", "echo", "--args", r#"{"text":"fail"}"#],
    );
    assert_eq!(output.status.code(), Some(1));
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["isError"], true);

    let output = run(&config, &["describe", "mock", "missing"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("available: echo"));

    std::fs::remove_dir_all(&dir).ok();
}
