#!/bin/sh
set -eu

cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
c++ -std=c++17 -Itargets/esp32/modem/include \
  targets/esp32/modem/test/native/test_monotonic_clock.cpp \
  -o /tmp/tmr-test-monotonic-clock
/tmp/tmr-test-monotonic-clock

for method in fixed linear exponential; do
  cargo run -q -p tmr-sim -- --method "$method"
done
