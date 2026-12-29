#!/usr/bin/env bash
# Formatting, lints and tests. CI runs this same script.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
