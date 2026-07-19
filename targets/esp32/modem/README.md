# Heltec V3 USB radio modem

This deliberately small C++/RadioLib firmware exposes raw SX1262 operations to
the Rust host over the versioned framed protocol in
[`docs/modem-protocol.md`](../../../docs/modem-protocol.md).

It contains no mesh frames, node IDs, ACKs, retry logic, custody, routing, or
application payload handling. It boots idle and never transmits without a valid
host command. Frequency is restricted to 902–928 MHz and power to at most 2 dBm;
the safe bench default is -9 dBm.

Build with:

```sh
PLATFORMIO_CORE_DIR=../../../.cache/platformio-core \
  ../../../.cache/platformio-venv/bin/pio run
```

The portable 32-to-64-bit clock extension regression can be run without the
ESP32 toolchain:

```sh
test_binary="$(mktemp "${TMPDIR:-/tmp}/tmr-clock-test.XXXXXX")"
trap 'rm -f "$test_binary"' EXIT
c++ -std=c++17 -Iinclude test/native/test_monotonic_clock.cpp -o "$test_binary"
"$test_binary"
```
