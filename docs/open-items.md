# Open items

These do not block the simulator-first scaffold.

1. Confirm or rename the working project name, `tactical-mesh-radio`.
2. Physically confirm the Heltec PCB sub-revisions and label board A/B plus their antennas.
3. Record the two owned Raspberry Pi models before Linux shim work.
4. Add the callsign only after the amateur license is granted. Default all future configuration to `part15` until then.
5. Define the gateway's IP-side message contract before gateway code begins.
6. Choose durable node IDs and administrator key provisioning before frame-format freeze.
7. Validate current regulatory assumptions before licensed field operation; project notes are engineering constraints, not legal advice.
8. Bound simulator history for soak runs. `transmissions`, `receptions`, and
   channel-airtime intervals currently retain the full run, while occupied
   airtime recomputation re-sorts the full interval history after every TX.
   Prune records ending before `now_us - maximum_link_delay_us` and maintain the
   airtime union incrementally before raising the event budget for long runs.
