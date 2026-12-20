#!/bin/sh
# Release and CI checks for turnip. Run from anywhere in the repository.
set -eu
cd "$(dirname "$0")/.."

cargo test --workspace --all-targets
cargo build -p turnip-app
python3 scripts/test_tui.py
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo audit
cargo package --workspace --allow-dirty
