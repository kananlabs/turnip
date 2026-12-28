#!/bin/sh
# Release and CI checks for turnip. Run from anywhere in the repository.
set -eu
cd "$(dirname "$0")/.."

cargo test --workspace --all-targets
cargo build -p turnip-app
# The TUI regression tests drive a Unix PTY and only run on Linux.
case "$(uname -s)" in
Linux) python3 scripts/test_tui.py ;;
esac
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo audit
cargo package --workspace --allow-dirty
