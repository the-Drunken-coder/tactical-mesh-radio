#!/bin/sh
set -eu

cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
test_dir=$(mktemp -d "${TMPDIR:-/tmp}/tmr-clock-test.XXXXXX")
test_binary="$test_dir/tmr-test-monotonic-clock"
cleanup() {
  rm -f "$test_binary"
  rmdir "$test_dir"
}
trap cleanup 0 1 2 3 15

c++ -std=c++17 -Itargets/esp32/modem/include \
  targets/esp32/modem/test/native/test_monotonic_clock.cpp \
  -o "$test_binary"
"$test_binary"

for method in fixed linear exponential; do
  cargo run -q -p tmr-sim -- --method "$method"
done

cargo run -q -p tmr-sim -- --scenario neighbors

for score_method in signal delivery balanced; do
  cargo run -q -p tmr-sim -- --scenario link-scoring --score-method "$score_method"
done
