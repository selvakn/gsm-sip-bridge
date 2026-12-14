# Quickstart: trying SIM-drop recovery

1. Enable it for one line and recreate the container:
   ```toml
   [vowifi]
   sim_drop_recovery = true
   ```
   Check the start-up log for `sim_drop_recovery on for line N`.
2. Watch `docker logs <container> | grep "SIM drop recovery"`.
3. Provoke it on a spare rig (see `live-verification.md`): put the modem in the SIM-failed state, then watch the log for `started`, then `succeeded` and `vowifi-status` returning to `Registered`.
4. Metrics: `curl -s :<port>/metrics | grep sim_drop_recovery`.
5. Disable by removing the key (or `false`) and recreating the container; the existing CSIM/stall recovery is unaffected either way.
