# turnip

turnip is a terminal coding assistant and a Rust port of hax.
It reads and edits files, runs shell commands, and prints replies and tool
output to your terminal's scrollback without taking over the screen.

## Quick start

```sh
export TURNIP_OPENAI_API_KEY=...
cargo run -p turnip-app -- --provider openai
cargo run -p turnip-app -- -p "Explain this repository"
```

Use `--provider ollama` or `--provider llamacpp` with a local server. turnip also
supports Anthropic, OpenRouter, OpenCode Zen and Go, DeepSeek, and custom OpenAI
Chat Completions or Anthropic Messages endpoints.

Use `turnip login [provider]` and `turnip logout [provider]` to manage saved
subscription credentials.

Type `/help` for commands, `/provider` or `/model` to switch, and Ctrl+C to stop
a running turn. With `-p`, stdout contains only the reply unless you add `--json`
for JSONL output.

## Config and sessions

turnip is opinionated: behavior is fixed and the source is meant to be forked.
Configuration is limited to provider connection details, model selection,
the file-tool path policy, and sidecar ids. On Linux those live in
`~/.config/turnip/config.json` and state lives in `~/.local/state/turnip/`.
See [config.rs](crates/turnip-core/src/config.rs) for the settings and
`TURNIP_*` environment variables.

Sessions are saved as JSONL. Use `--continue` to resume the latest session for
this directory, `--resume PATH` to pick one, or `--fork PATH` to start a copy.
In the REPL, `/fork` lets you pick a past turn to branch from; `/fork N` forks
after turn N.

`path.allow` and `path.deny` constrain the file tools (`read`, `edit`, `write`)
after following symlinks. The `bash` tool is unrestricted by this policy and
can access anything your user can; the file policy is not a sandbox.

## Sidecar tools

`turnip-mcp` is a standalone stdio MCP client that turnip can invoke through
its existing `bash` tool. Sidecars are first-party binaries installed next to
the `turnip` executable; turnip never scans `PATH`. On first interactive start
turnip opens the settings editor, which includes installed first-party
sidecars. Reopen it with `turnip config` or `/config edit` in the REPL.
Selections live as explicit ids in `~/.config/turnip/config.json`:

```json
{
  "sidecars": ["mcp"]
}
```

Configure MCP servers in `~/.config/turnip/mcp.json` (or pass `--config` /
set `TURNIP_MCP_CONFIG`):

```json
{
  "servers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
      "env": {}
    }
  }
}
```

```sh
turnip-mcp list
turnip-mcp describe filesystem read_file
turnip-mcp call filesystem read_file --args '{"path":"/tmp/example.txt"}'
```

Commands print JSON on stdout; diagnostics go to stderr. A tool result with
`isError: true` exits non-zero while still printing the result JSON.

## Development

[`turnip-core`](crates/turnip-core/) handles providers, tools, and sessions.
[`turnip-app`](crates/turnip-app/) contains the CLI and terminal UI.
[`turnip-mcp`](crates/turnip-mcp/) is the standalone stdio MCP sidecar.

```sh
cargo test
python3 scripts/test_tui.py  # terminal tests on Linux
```

[MIT License](LICENSE)
