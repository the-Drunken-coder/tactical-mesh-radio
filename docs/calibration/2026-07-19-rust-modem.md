# Rust host and Heltec modem bench validation — 2026-07-19

## Verdict

**VERIFIED**

The reliable-link engine ran in safe Rust on the development Mac while both
Heltec boards ran `tmr-modem-v1`, a policy-free C++/RadioLib firmware. All three
retry methods passed timestamped transmit, normal delivery in both directions,
lost-ACK recovery with exactly-once application delivery, and recovery from a
one-second receiver outage.

## Conditions

- two stationary Heltec WiFi LoRa 32 V3 boards, ESP32-S3 + SX1262
- 915.8 MHz, SF7, BW500, CR 4/5, -9 dBm
- RadioLib 7.6.0, Espressif32 PlatformIO 6.11.0
- Rust core, simulator, serial protocol, and host harness
- no broadcast data and no flooding
- both modems returned to receive-disabled idle after each successful run

## Results

| Retry method | TX call deadline error | Setup to radio armed | Radio TX | Partition attempts | Partition retries | Custody holds |
|---|---:|---:|---:|---:|---:|---:|
| fixed | 8 us | 6,312 us | 11,835 us | 5 | 4 | 1 |
| linear | 12 us | 6,308 us | 11,843 us | 4 | 3 | 1 |
| exponential | 10 us | 6,304 us | 11,837 us | 4 | 3 | 1 |

Every lost-ACK case produced one sender retry, one receiver duplicate, and one
application delivery. The partition results validate retained custody and the
method experiment seam; they do not establish a generally best policy.

The timestamp deadline is the modem-clock instant at which firmware calls
RadioLib `startTransmit`. The separate setup measurement shows why this
boundary must not be confused with first RF energy when designing slot guards.

## Integration findings

ESP32 boot-ROM text shares the USB serial stream, so the Rust decoder now waits
for the first valid KISS boundary and ignores malformed startup packets. The
bench harness also correlates received events with the exact expected RF frame;
this prevents an unrelated queued event from being mistaken for the current
exchange.

## Raw artifacts

- [`rust-modem-fixed.json`](artifacts/2026-07-19/rust-modem-fixed.json) — SHA-256
  `b04170cd9e7507c351e346b17da8cba08a859f1f5826ca9173c1722b522de720`
- [`rust-modem-linear.json`](artifacts/2026-07-19/rust-modem-linear.json) — SHA-256
  `e8665c470a138256aa5d01e77f9fa191ee2d97bc967a2facd26ffc04ee78cf89`
- [`rust-modem-exponential.json`](artifacts/2026-07-19/rust-modem-exponential.json) —
  SHA-256 `c4f59d9ed851eb6a9873fd5b0afc84f0bd2646b434e2232fc98569f7b3c8df71`

The flashed modem firmware binary had SHA-256
`3091a8d4cf78cf8a8631b3883fec008cf9772a03ff48e1fb5b74c6e8bb95e9ce`
and is reproducible from `targets/esp32/modem/`.

## Current state

Both boards are flashed with `tmr-modem-v1`, configured by the harness for the
safe -9 dBm bench setting, and receive-disabled. The MeshCore restoration
images, board identities, hashes, and instructions remain recorded in
[`2026-07-19-airtime.md`](2026-07-19-airtime.md).
