#!/usr/bin/env bash
# Convenience: run cargo checks for the workspace (Linux/macOS; on Windows use make).
set -euo pipefail
cd "$(dirname "$0")/../environment/workspace"
cargo build --offline --locked
cargo test --offline --locked
cargo clippy --offline --locked -- -D warnings
cargo fmt --check
