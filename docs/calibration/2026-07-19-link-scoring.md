# Link-scoring and full-system bench validation — 2026-07-19

## Verdict

**VERIFIED**

Commit `af4f746c281cd3c4e23f112b1c7da8d45d1a8dd1` passed the complete
Rust-host/Heltec-modem regression suite and the new bidirectional link-scoring
scenario. No firmware was flashed.

## Conditions and preflight

- modem A: `/dev/cu.usbserial-0001`
- modem B: `/dev/cu.usbserial-2`
- both reported firmware version 1, capabilities `0x1f`, and 255-byte RF frames
- 915.8 MHz, SF7, BW500, CR 4/5, private sync word, eight-symbol preamble
- -9 dBm transmit power under the default Part 15 bench profile
- two stationary Heltec WiFi LoRa 32 V3 boards with SX1262 radios

The harness refused reused artifact paths, verified both modem configurations
before transmitting, sent scoring beacons sequentially, and attempted
cancel-then-receive-disable cleanup on both modems on every post-open exit.

## Reliable-link regression

| Retry method | Scheduled-TX error | Lost-ACK retries | Duplicates | Partition attempts | Partition retries | Custody holds |
|---|---:|---:|---:|---:|---:|---:|
| fixed | 4 us | 1 | 1 | 5 | 4 | 2 |
| linear | 4 us | 1 | 1 | 4 | 3 | 1 |
| exponential | 4 us | 1 | 1 | 4 | 3 | 1 |

All methods passed normal delivery in both directions, exactly-once application
delivery after a lost ACK, a one-second receiver partition, configuration
rollback, CAD recovery, and phantom-receive rejection.

## Link-scoring result

The scoring run transmitted 16 small beacons in total, eight per direction.

| Direction | Baseline RSSI / SNR | Baseline scores | After one missed beacon | Expiry | Rediscovery |
|---|---|---|---|---|---|
| A to B | -45 dBm / 12.25 dB | signal 1000, delivery 1000, balanced 1000 | delivery 800, balanced 800 | removed after 6 s | ineligible after observations 1 and 2; eligible at 3 |
| B to A | -42 dBm / 10.75 dB | signal 1000, delivery 1000, balanced 1000 | delivery 800, balanced 800 | removed after 6 s | ineligible after observations 1 and 2; eligible at 3 |

The desk link saturated the configured signal score, as expected for two nearby
radios. The deliberately missed beacon changed received/expected accounting
from 3/3 to 4/5 in each direction. This validates the real modem metadata and
host/core scoring path; multi-candidate selection remains simulator evidence.

## Artifacts

- [`link-scoring-system-fixed.json`](artifacts/2026-07-19/link-scoring-system-fixed.json) — SHA-256 `2a52c78db61bbc523475e56bdfaf8e693cb575f5bdc3736e34392466b58d69e8`
- [`link-scoring-system-linear.json`](artifacts/2026-07-19/link-scoring-system-linear.json) — SHA-256 `22615b8fc8de5382efcd9a1a342c5ebb31ab67db26c0073159b8cd154eb164af`
- [`link-scoring-system-exponential.json`](artifacts/2026-07-19/link-scoring-system-exponential.json) — SHA-256 `8cd1df45229a938a736320f108a6c01793b050c245a7647cefdb4b607b8c9309`
- [`link-scoring-radio.json`](artifacts/2026-07-19/link-scoring-radio.json) — SHA-256 `8334517b6f75b80d0b057365fe57df5e964f34e7c2f5722e3a040d6d27c1c584`

Every artifact records `VERIFIED` and confirms that both modems finished with
reception disabled. The final scoring run also completed its cancel-before-idle
cleanup successfully.
