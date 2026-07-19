# Open items

These do not block the simulator-first scaffold.

1. Confirm or rename the working project name, `tactical-mesh-radio`.
2. Physically confirm the Heltec PCB sub-revisions and label board A/B plus their antennas.
3. Record the two owned Raspberry Pi models before Linux shim work.
4. Add the callsign only after the amateur license is granted. Default all future configuration to `part15` until then.
5. Define the gateway's IP-side message contract before gateway code begins.
6. Choose durable node IDs and administrator key provisioning before frame-format freeze.
7. Validate current regulatory assumptions before licensed field operation; project notes are engineering constraints, not legal advice.

## Recently completed

- Deterministic signal, delivery, and balanced link-scoring methods consume
  directional neighbor observations without changing the beacon wire format.
- Both USB modems passed the bidirectional scoring scenario and full reliable-
  link regression at the -9 dBm Part 15 bench profile.
- Simulator collision history is bounded by maximum link delay plus maximum
  frame airtime. Channel occupancy is accumulated incrementally, so pruning
  live history does not change cumulative airtime totals.
- One-hop broadcast beacons and expiring RSSI/SNR neighbor tables are covered
  by deterministic four-node churn and long-running soak scenarios.
