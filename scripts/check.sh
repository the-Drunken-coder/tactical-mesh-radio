#!/bin/sh
set -eu

cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -q -p tmr-sim -- --method fixed
