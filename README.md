# turnip

turnip is a terminal coding assistant inspired by
[hax](https://github.com/OleksandrChekhovskyi/hax) and
[jig](https://tangled.org/gpanders.com/jig). It is simple, explicit,
opinionated, and forkable. It is cross-platform and runs on Linux, macOS, and
Windows. It reads and edits files, runs shell commands, and prints replies and
tool output to terminal scrollback.

## Quick start

```sh
export TURNIP_OPENAI_API_KEY=...
cargo run -p turnip-app -- --provider openai
cargo run -p turnip-app -- -p "Explain this repository"
```

Also supports Anthropic, GitHub Copilot, OpenRouter, OpenCode Zen and Go,
DeepSeek, local servers (`ollama`, `llamacpp`), and custom OpenAI Chat
Completions or Anthropic Messages endpoints. `turnip login [provider]` and
`turnip logout [provider]` manage subscription credentials. In the REPL,
`/help` lists commands, `/provider` and `/model` switch provider and model,
and Ctrl+C stops a turn. With `-p`, stdout contains only the reply; `--json`
writes JSONL.

## Config and sessions

On Linux, config is `~/.config/turnip/config.json` and state is
`~/.local/state/turnip/`. Config covers provider connections, model selection,
file path policy, and sidecar ids; everything else is fixed in source. See
[config.rs](crates/turnip-core/src/config.rs) and `TURNIP_*` variables.

Sessions are JSONL. `--continue` resumes the latest session for this directory,
`--resume PATH` selects one, and `--fork PATH` starts a copy. In the REPL,
`/fork` selects a past turn and `/fork N` forks after turn N.

`path.allow` and `path.deny` apply to `read`, `edit`, and `write` after
following symlinks. `bash` is not restricted; the file path policy is not a
sandbox.

## Sidecars

`turnip-mcp` is a stdio MCP client called through the `bash` tool. Sidecar
binaries live next to `turnip`; `PATH` is not searched. Enable ids in
`config.json` (`{"sidecars": ["mcp"]}`) or with `turnip config` / `/config edit`.
MCP servers are configured in `~/.config/turnip/mcp.json` (overrides: `--config`,
`TURNIP_MCP_CONFIG`) as a `servers` object mapping names to
`{"command", "args", "env"}`.

```sh
turnip-mcp list
turnip-mcp describe filesystem read_file
turnip-mcp call filesystem read_file --args '{"path":"/tmp/example.txt"}'
```

Commands write JSON to stdout and diagnostics to stderr. A tool result with
`isError: true` exits non-zero and still prints the result JSON.

## Development

[`turnip-core`](crates/turnip-core/) contains providers, tools, and sessions.
[`turnip-app`](crates/turnip-app/) contains the CLI and terminal UI.
[`turnip-mcp`](crates/turnip-mcp/) contains the stdio MCP client.

```sh
cargo test
python3 scripts/test_tui.py  # terminal tests on Linux
```

[MIT License](LICENSE)
