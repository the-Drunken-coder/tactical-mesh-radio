# ESP32 target

The current Heltec WiFi LoRa 32 V3 boards are USB radio modems for the Rust host.

The [`modem`](modem/) firmware may include Arduino, board pin, and RadioLib
headers. It may not contain mesh frames, ACKs, retries, custody, routing, or
other mesh policy.

Initial board facts and the required low-power bench guardrail are in
[`../../docs/hardware-inventory.md`](../../docs/hardware-inventory.md).

The modem exposes raw receive, immediate transmit, timestamped transmit, and
CAD through [`../../docs/modem-protocol.md`](../../docs/modem-protocol.md). The
Rust core and experiment methods remain host-native, so changing mesh behavior
does not require reflashing either board.
