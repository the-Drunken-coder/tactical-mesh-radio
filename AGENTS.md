# Agent guide

Read `CONTEXT.md` before making design or protocol changes. It is the project authority.

- Prefer simple, explicit solutions over clever abstractions.
- Keep protocol behavior in safe Rust workspace crates with no hardware or OS dependencies.
- Keep the Heltec C++/RadioLib firmware a narrow modem; never put mesh framing, ACKs, retries, custody, routing, or policy on the MCU.
- Add capabilities through narrow Rust traits and the versioned host-modem protocol.
- Never introduce flooding, even as a temporary discovery mechanism.
- Add deterministic simulator coverage with every protocol behavior.
- Treat airtime as a measured budget, not an estimate hidden in a driver.
- When pruning simulator PHY history, retain maximum link delay plus maximum frame airtime; delay alone can discard a still-overlapping reception.
- Parse flag-only CLI options such as `--help` before attempting to read a following value, and keep bench-radio cleanup on every post-open success and failure path.
- Treat a small beacon sequence seen after a normal beacon interval as a sender restart and reset its delivery estimator; otherwise a reboot can leave stale link state until expiry.
- Do not reflash or transmit from attached radios without an explicit, reversible test plan.
- Keep Part 15 as the default regulatory mode until the operator records a granted callsign.

If the project exposes a surprising behavior or trap, tell the developer and record it here for the next agent.

## General implementation principles

- Do not preserve backward compatibility.
- Choose the simplest implementation that fully meets the current requirements.
- Prefer established, well-maintained libraries over custom implementations.
