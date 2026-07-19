# Architecture boundary

The project has one durable seam:

```text
safe Rust protocol core
  framing | codec | authentication | replay window | scheduler
  routing | ARQ | custody | airtime accounting
                         |
                         v
Rust traits: clock | radio | storage | random | log
             /                    |                   \
        simulator        laptop USB adapter      production Pi
      virtual PHY       framed serial modem     direct SX1262 SPI
                                  |
                         frozen C++/RadioLib
                           Heltec firmware
```

## Dependency rule

Dependencies point inward. Rust simulator and hardware adapters depend on the
core; the core never depends on them.

The core is safe Rust. It may not depend on Arduino, RadioLib, serial ports,
Linux GPIO/SPI, async runtimes, or operating-system clocks. If a protocol
feature needs a platform capability, add the smallest Rust trait method and
implement it independently in each adapter. Unsafe hardware bindings remain
outside the core behind reviewed safety boundaries.

The ESP32 firmware is not a mesh node. Its serial contract exposes modem clock,
configuration, CAD, receive metadata, immediate transmit, and timestamped
transmit. It never interprets the bytes carried over RF.

## Simulator rule

Every protocol behavior must be expressible as a deterministic scenario with a
recorded seed, topology, link properties, and expected result. Directed link
properties make asymmetry natural, while one shared virtual channel models
half-duplex operation, overlap collisions, capture, and aggregate channel
occupancy. Scheduled topology changes model mobility and partitions without
wall-clock sleeps. Every run has explicit simulated-time and event limits.

## Radio rule

Only one-hop neighbor beacons use broadcast. Payload frames are unicast. Discovery, repair, testing convenience, and bootstrapping are not exceptions.

## Second-radio readiness

The eventual 433 MHz management plane should be another radio instance and schedule domain behind the same interface. It must not require new routing or transport abstractions now.
