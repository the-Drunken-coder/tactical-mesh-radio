# Experimenting with mesh behavior

The project should make uncertain decisions cheap to test. It should not hide
them behind a framework.

## Working rule

A behavior begins as an explicit core configuration value. The same portable
core must then run in both places:

1. a deterministic simulator scenario with controlled faults
2. the serial-controlled two-radio bench lab

An experiment records its configuration, fault script, delivery result,
duplicates, retries, custody holds, and airtime. A behavior becomes a default
only after evidence supports it. Until then, the default is merely a baseline.

## Current experiment surface

The first real protocol slice is reliable one-hop delivery:

- versioned unicast data and ACK frames
- one sequence number space per sender-destination pair
- a 64-frame duplicate window per neighbor
- a 63-frame selective-repeat send window per destination; later accepted
  messages remain queued in custody until the oldest unacknowledged sequence
  advances
- per-hop ACK removal from sender custody
- one fast retry cycle followed by retained custody retries with exponential
  backoff capped at 60 seconds
- fixed, linear, or exponential retry timing
- ACK timeouts start after the platform-reported transmission duration, so a
  long frame cannot retry while its first transmission is still on air
- counters for every attempt, ACK, retry, duplicate, delivery, malformed frame,
  custody hold, and local radio failure

Custody is in memory in this first slice. Durable storage across reboot, HMAC
authentication, fragmentation, and routing have not landed yet.

The neighbor-discovery slice adds:

- a versioned broadcast beacon every 2 seconds by default
- receiver-observed RSSI and SNR in an expiring neighbor table
- a 6-second default neighbor timeout
- explicit first-beacon phases so a future slot scheduler owns timing policy
- no ACK, retry, custody, or forwarding for beacon traffic

The link-scoring experiment consumes those observations without changing the
beacon wire format. Three explicit methods are available:

- `signal`: normalized RSSI/SNR quality
- `delivery`: received versus expected beacons inferred from sequence gaps
- `balanced`: the lower of signal and delivery quality

Scores range from 0 through 1000 and require three expected beacon opportunities
by default; sequence gaps therefore count toward eligibility while lowering the
delivery score. Scores describe the observed inbound direction only. Simulator
comparisons use a strong-but-lossy link, a weaker stable link, asymmetric
reception, expiry, and rediscovery; no method is yet declared the production
routing default.

The retry timing methods are intentionally small alternatives in Rust's
`RetryConfig`; none is declared best. New behavior should be introduced at the
narrowest point that distinguishes it. Add a new enum/config value before
adding an abstract policy hierarchy.

## Native experiment loop

Compare each method under the same deterministic faults:

```sh
cargo run -q -p tmr-sim -- --method fixed
cargo run -q -p tmr-sim -- --method linear
cargo run -q -p tmr-sim -- --method exponential
cargo run -q -p tmr-sim -- --scenario neighbors
cargo run -q -p tmr-sim -- --scenario link-scoring --score-method signal
cargo run -q -p tmr-sim -- --scenario link-scoring --score-method delivery
cargo run -q -p tmr-sim -- --scenario link-scoring --score-method balanced
```

Each command emits one JSON record. The default scenario partitions the data
link for 1.5 seconds and drops the first ACK. Useful controls are:

```text
--partition-ms N
--drop-first-acks N
```

Protocol regressions belong beside the Rust code as deterministic unit tests.
The simulator CLI is for comparing ideas, not replacing assertions.
Every simulator run also has an explicit simulated-time deadline and event
budget, so a permanent partition returns a visible limit error instead of
spinning indefinitely.

The virtual PHY is one deterministic shared channel. Directed links still
describe asymmetric received power, delay, and scripted loss, while the
channel adds half-duplex radios, overlap collisions, capture threshold, and
occupied-airtime accounting. A transmission is audible at every node with an
available directed link from its sender, even when that node is not the frame's
logical destination.

The neighbor scenario staggers four nodes along a chain, removes both
directions of the middle link, waits for expiry, restores the link, and verifies
rediscovery. Its JSON result includes convergence checkpoints, beacon counts,
airtime, and the maximum live PHY-history size. Long-running beacon tests use
the same `advance_to` path to verify that collision history stays bounded while
cumulative airtime remains exact.

## Two-radio experiment loop

The Rust core stays on the host. `targets/esp32/modem/` exposes raw receive,
immediate transmit, timestamped transmit, and CAD over the framed serial
protocol. It contains no mesh behavior. The Rust host harness runs normal
bidirectional delivery, lost-ACK recovery, and partition healing:

```sh
cargo run -q -p tmr-host -- \
  --port-a /dev/cu.usbserial-0001 \
  --port-b /dev/cu.usbserial-2 \
  --method fixed \
  --output result.json
```

Resolve live ports and board identities before every run. Device paths are not
durable identities.

Every candidate behavior must run unchanged in the deterministic simulator and
Rust host harness; only raw radio operations cross the serial boundary.

The scoring bench scenario sends at most 16 small beacons sequentially across
the two radios. It validates baseline scoring, one deliberately missed beacon,
six-second expiry, and three-sample rediscovery in both directions:

```sh
cargo run -q -p tmr-host -- \
  --scenario link-scoring \
  --port-a /dev/cu.usbserial-0001 \
  --port-b /dev/cu.usbserial-2 \
  --output result.json
```

Resolve live ports, confirm antennas, and verify modem information before each
run. The harness configures the existing -9 dBm Part 15 profile and reports a
verified artifact only after both modems return to receive-disabled idle.

## What comes next

Gradient uplink is the next protocol slice after the scoring evidence is
recorded. Source-routed downlink follows separately; there is still no
exception to the no-flooding rule.
