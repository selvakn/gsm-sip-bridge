# Quickstart: trying SIM-drop recovery

1. Enable it for one line and recreate the container:
   ```toml
   [[vowifi.line]]
   modem_serial = "..."
   sim_drop_recovery = true
   ```
   (`[vowifi] sim_drop_recovery = true` would enable every modem line.)
2. Watch `docker logs <container> | grep "SIM drop recovery"`.
3. Provoke it on a spare rig (see `live-verification.md`): put the modem in the SIM-failed state, then watch the log for `started`, then `succeeded` and `vowifi-status` returning to `Registered`. Each attempt is also a `sim_drop_recovery` row on the web UI timeline.
4. Disable by removing the key (or `false`) and recreating the container; the existing CSIM/stall recovery is unaffected either way.
