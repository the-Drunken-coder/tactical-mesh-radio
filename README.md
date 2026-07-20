# Tactical Mesh Radio

A custom, infrastructure-independent LoRa mesh stack for 5–20 mobile nodes. The protocol is built around routed unicast, scheduled access, custody-based eventual delivery, and explicit airtime accounting.

This repository is intentionally simulator-first. Safe Rust owns the protocol,
simulator, and host tools. The current Heltec boards run only a small,
policy-free C++/RadioLib USB modem; production Pi nodes will drive the SX1262
directly over SPI.

## Current status

The reliable-link and one-hop neighbor-discovery slices are running:

- safe Rust protocol core
- deterministic event loop and virtual point-to-point PHY
- LoRa airtime calculator and counters
- native simulator and host bench harness
- versioned KISS-style host/modem protocol with timestamped TX
- live inventory of the two connected Heltec V3 boards
- bidirectional hardware validation of core LoRa airtime calculations
- versioned unicast data/ACK frames and duplicate suppression
- retained one-hop custody with configurable fixed, linear, or exponential retries
- deterministic partition/lost-ACK experiments
- the Rust link engine validated through both connected USB radio modems
- versioned one-hop broadcast beacons at a 2-second default interval
- expiring neighbor tables with last-seen RSSI/SNR observations
- deterministic signal, delivery, and balanced link scoring
- wrap-aware beacon delivery accounting with stable best-neighbor selection
- deterministic four-node topology churn and collision coverage
- bounded simulator PHY history with incremental channel-airtime accounting

No radios were flashed or asked to transmit during bootstrap. A later bounded
bench calibration reflashed both boards with the repository's measurement
firmware and validated 50/50 packets at -9 dBm; see
[`docs/calibration/2026-07-19-airtime.md`](docs/calibration/2026-07-19-airtime.md).
The historical MCU-hosted mesh-lab run and current Rust-hosted modem run both
validated normal delivery, lost-ACK recovery, and partition healing for all
three methods; see
[`docs/calibration/2026-07-19-mesh-link.md`](docs/calibration/2026-07-19-mesh-link.md)
and
[`docs/calibration/2026-07-19-rust-modem.md`](docs/calibration/2026-07-19-rust-modem.md).
The link-scoring slice and the complete reliable-link bench regression were
then verified on the same radios without reflashing; see
[`docs/calibration/2026-07-19-link-scoring.md`](docs/calibration/2026-07-19-link-scoring.md).

This is not routed multi-hop mesh yet. Gradient uplink and source-routed
downlink are the next protocol slices. Durable identity, authentication, time
synchronization, and scheduled MAC behavior also remain ahead.

## Build and test

Requirements: Rust 1.87 or newer.

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -q -p tmr-sim -- --method fixed
cargo run -q -p tmr-sim -- --scenario neighbors
cargo run -q -p tmr-sim -- --scenario link-scoring --score-method balanced
```

Or run the same sequence with:

```sh
./scripts/check.sh
```

## Repository map

```text
crates/tmr-core/            safe Rust frames, reliability, neighbors, and airtime
crates/tmr-sim/             deterministic event loop and virtual PHY
crates/tmr-modem-protocol/  framed host/modem wire protocol
crates/tmr-host/            serial client and two-radio bench harness
targets/esp32/modem/        frozen C++/RadioLib USB modem
targets/linux/              future direct-SPI Pi adapter
docs/                       architecture, decisions, and bench notes
```

Start with [`CONTEXT.md`](CONTEXT.md), then [`docs/architecture.md`](docs/architecture.md),
[`docs/experimentation.md`](docs/experimentation.md), and
[`docs/hardware-inventory.md`](docs/hardware-inventory.md).

## Deliberate limits

There is no Meshtastic or MeshCore protocol compatibility. There is no data flooding, general IP inside the mesh, encryption, audio, or video. Hardware range claims are out of scope until the production RF path exists and field measurements are captured.
