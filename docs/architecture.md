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

The simulator retains only transmission and reception records that can still
overlap a future decision. The retention horizon is the maximum modeled link
delay plus the measured maximum-frame airtime. Aggregate channel airtime is a
cumulative counter maintained by incrementally merging chronological transmit
intervals; pruning live collision history never changes that total.

## Neighbor discovery boundary

`NeighborDiscovery` is an independent safe-Rust state machine beside the
reliable link. It emits a versioned one-hop beacon, records the receiver's
RSSI/SNR observation, and expires stale entries. Beacons are the protocol's
only broadcast frames: they receive no ACK, retry, custody, or forwarding.

The current beacon payload carries only its schema version. The frame header's
provisional `u16` source identifies the neighbor until durable node identity,
administrator key provisioning, callsign handling, and authentication are
designed together before the on-air format is frozen.

## Link-scoring boundary

Link scoring consumes only the local receiver's neighbor observations. Signal
quality normalizes RSSI and SNR, delivery quality uses wrap-aware beacon
sequence gaps, and the balanced method takes the lower component. Scores are
deterministic integers from 0 through 1000; thresholds and the minimum expected
beacon-opportunity count are explicit configuration rather than hidden
radio-driver policy.

Duplicate and reordered beacons do not refresh a neighbor or improve its
delivery estimate. Expiry removes the estimate, so rediscovery must establish
the configured minimum expected beacon-opportunity count again. A stable
node-ID tie-break makes selection reproducible, but a score is directional: an
inbound observation is not evidence that the reverse link is equally good.

The scoring seam does not forward traffic or advertise routes. Gradient and
source-route behavior remain separate protocol slices.

## Reliable-delivery tradeoff

Per-destination sequencing and the 63-frame selective-repeat span protect an
old custody frame from falling behind the receiver's duplicate window. The
intentional cost is head-of-line blocking: if the oldest frame to one peer
remains unacknowledged, only the next 62 sequences may be transmitted and all
later accepted traffic to that peer stays queued in custody. Per-peer isolation
contains the stall, but multi-hop custody and scheduling must treat it as an
expected consequence of ordered eventual delivery rather than a mysterious
link failure.

## Radio rule

Only one-hop neighbor beacons use broadcast. Payload frames are unicast. Discovery, repair, testing convenience, and bootstrapping are not exceptions.

## Second-radio readiness

The eventual 433 MHz management plane should be another radio instance and schedule domain behind the same interface. It must not require new routing or transport abstractions now.
