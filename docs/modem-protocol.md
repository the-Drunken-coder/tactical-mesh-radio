# Host-modem protocol v1

The Heltec firmware is a radio modem, not a mesh node. This protocol carries raw
radio operations between it and a Rust host. It is not used over RF.

## Framing

Packets use KISS-style framing:

- `0xc0` starts/ends a packet
- payload `0xc0` becomes `0xdb 0xdc`
- payload `0xdb` becomes `0xdb 0xdd`

The unescaped packet is:

```text
version:u8 | kind:u8 | request_id:u16be | body... | crc16_ccitt:u16be
```

Version is `1`. CRC-16/CCITT-FALSE starts at `0xffff`, polynomial `0x1021`,
and covers every unescaped byte before the CRC. Bodies are at most 512 bytes.
Request ID zero is reserved for unsolicited modem events.

## Commands and responses

| Value | Name | Body |
|---:|---|---|
| `01` | Ping | empty |
| `02` | GetInfo | empty |
| `03` | GetClock | empty |
| `04` | Configure | frequency Hz `u32`, bandwidth Hz `u32`, SF `u8`, CR denominator `u8`, power dBm `i8`, preamble `u16` |
| `05` | SetReceive | enabled `u8` |
| `06` | TransmitNow | length `u16`, raw RF bytes |
| `07` | TransmitAt | modem-clock deadline `u64`, length `u16`, raw RF bytes |
| `08` | CancelTransmit | empty |
| `09` | CAD | empty |
| `81` | Pong | modem clock `u64` |
| `82` | Info | firmware version `u16`, capabilities `u32`, max RF bytes `u16`, then current Configure body |
| `83` | ClockReport | modem clock `u64` |
| `84` | ConfigureResult | RadioLib status `i16` |
| `85` | ReceiveState | RadioLib status `i16`, enabled `u8` |
| `86` | TransmitResult | requested deadline `u64`, `startTransmit` call `u64`, radio armed `u64`, TxDone IRQ `u64`, cleanup finished `u64`, RadioLib status `i16`, length `u16` |
| `87` | ReceivedFrame | RxDone handling time `u64`, RSSI centi-dBm `i16`, SNR centi-dB `i16`, frequency error Hz `i32`, length `u16`, raw RF bytes |
| `88` | CadResult | start `u64`, finish `u64`, RadioLib status `i16` |
| `89` | TransmitQueued | requested deadline `u64` |
| `8a` | CancelResult | status `i16` (`0` canceled, negative if no pending TX) |
| `ff` | Error | protocol error code `i16` |

All multibyte integers are big-endian. Signed values use two's complement.

Capability bits are receive `1<<0`, immediate TX `1<<1`, timestamped TX
`1<<2`, CAD `1<<3`, and 64-bit modem clock `1<<4`.

## Timestamp semantics

`TransmitAt` names the modem's monotonic microsecond clock. The firmware calls
RadioLib `startTransmit` when that clock reaches the requested value and reports
the actual call time. Hosts must first sample `GetClock`, provide adequate lead
time, and use the reported error when choosing TDMA guard time. A queued
transmission is one deep in v1; a second request is rejected.

The modem reserves the final 60 ms before a queued deadline. During that guard
it defers receive and serial processing. Before the guard, only `Ping`,
`GetInfo`, `GetClock`, and `CancelTransmit` are accepted while a timestamped
transmission is pending; radio-changing commands are rejected. Cancellation is
therefore best-effort and must arrive before the guard begins.

The timestamp is the RadioLib `startTransmit` call boundary, not first RF
energy. Bench validation shows approximately 6.3 ms of local RadioLib/SPI
setup before the SX1262 is armed; scheduler experiments must measure and
compensate that setup separately from RF airtime.
