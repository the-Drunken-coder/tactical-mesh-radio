# Hardware inventory

Inventory captured on 2026-07-19 from the development Mac and updated after the
bounded bench validation.

## Connected boards

| Unit | Live device path | Live model response | MCU | Radio | Current firmware |
|---|---|---|---|---|---|
| A | `/dev/cu.usbserial-0001` | Heltec V3 | ESP32-S3 | SX1262 | repaired `tmr-modem-v1` (MeshCore state backed up) |
| B | `/dev/cu.usbserial-2` | Heltec V3 | ESP32-S3 | SX1262 | repaired `tmr-modem-v1` (MeshCore state backed up) |

At inventory time, both boards reported 915.8 MHz, BW500, SF5, CR5, repeat
disabled, and 22 dBm transmit power. That transmit power is recorded state, not
a safe desk-test default. Before any over-the-air bench test, reduce power to
the firmware/board minimum or use a cabled attenuated setup.

That paragraph records the MeshCore state found at inventory time. Before the
first custom flash, both radios were reduced to 2 dBm and their persistent
MeshCore state was backed up. The current modem firmware boots idle, caps power
at 2 dBm, and defaults to -9 dBm. The completed validation used -9 dBm and left
both modems idle.

The PR #1 repair build was validated on both boards before publication. Its
firmware and rollback hashes are recorded in
[`2026-07-19-pr1-repair.md`](calibration/2026-07-19-pr1-repair.md).

The Mac sees two Silicon Labs CP2102 USB-to-UART bridges (VID `0x10c4`, PID `0xea60`). Both bridges expose the serial string `0001`, so that string cannot uniquely identify a board. Device paths can change after reconnect; scripts must resolve and verify both live endpoints rather than hard-code them.

## Heltec WiFi LoRa 32 V3 radio wiring

| SX1262 signal | ESP32-S3 GPIO |
|---|---:|
| NSS / CS | 8 |
| SCK | 9 |
| MOSI | 10 |
| MISO | 11 |
| RESET | 12 |
| BUSY | 13 |
| DIO1 / IRQ | 14 |

Additional board behavior:

- SX1262 DIO2 controls the RF switch.
- SX1262 DIO3 supplies the 1.8 V TCXO control.
- GPIO36 is the active-low Vext control used by board peripherals.
- The exact PCB sub-revision and antenna SKU still require a physical label/photo check.

Pin-source cross-check: the Meshtastic Heltec V3 board variant and Heltec schematic-derived community examples agree on the mapping. Recheck the exact PCB revision before first custom-firmware flash.

## Existing RF acceptance evidence

These same two boards previously completed paired Meshtastic and MeshCore bandwidth runs in the local `Meshtastic bandwidth testing` workspace. The Meshtastic reports identified both as `HELTEC_V3` on firmware `2.7.15.567b8ea`; later MeshCore reports demonstrated bidirectional direct messages and ACKs. This satisfies the stock-firmware RF-path sanity check without reflashing solely to repeat it.

It does not establish production range. These are interim dev boards on a desk.

## Task 0 status

- [x] Board family identified
- [x] MCU identified
- [x] Radio family identified
- [x] Radio pin map recorded
- [x] Existing stock-firmware link evidence located
- [ ] PCB sub-revision visually confirmed
- [ ] Antennas labeled and associated with units
- [ ] Stable physical labels added to A and B
- [x] Low-power custom-firmware smoke test completed

## Sources

- Live USB inventory and read-only MeshCore `ver` / `infos` query, 2026-07-19
- Existing local Meshtastic and MeshCore benchmark reports
- Heltec WiFi LoRa 32 documentation: <https://docs.heltec.org/en/node/esp32/wifi_lora_32/index.html>
- Meshtastic Heltec V3 variant: <https://github.com/meshtastic/firmware/blob/master/variants/esp32s3/heltec_v3/variant.h>
