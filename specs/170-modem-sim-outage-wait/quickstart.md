# Quickstart: verifying specs/170

## Automated

```bash
make format && make lint && make test
```

The modem-line scenarios live in `gsm-sip-bridge/src/ims/agent/registration_tests.rs` (search `modem_`). They use `CardTiming::fast()` and an injected `open_card`, so they need no hardware and finish in milliseconds.

## Live replay of 2026-12-08 (SC-004)

The deployable binary is built only through `~/rebuild-gsm-sip-bridge.sh`, from the `my-fixes` branch with this branch merged in (memory: live tests on `my-fixes`).

1. Find line 0's next refresh: `grep -a 'refreshing the registration in place' /tmp/ims-agent-0.out | tail -1`. Refreshes are hourly; the next one is 3600 s minus the floor after the last.
2. About 20 s before it, unplug the line-0 modem (USB). Leave it out for about 90 s, then plug it back.
3. Expect in `/tmp/ims-agent-0.out` (`grep -a`):
   - `the network challenged the refresh; answering in the background`
   - `the SIM is out of reach; asking it the same challenge again attempt=…` with `failed to open serial …: No such file or directory`
   - `the SIM stayed out of reach; keeping the registration and waiting for the card`
   - after the re-plug: `the SIM is reachable again; refreshing the registration in place`, then `registration re-authenticated in place`
   - **not** `re-authentication failed; registering in full`, and no `[supervise] line 0: vowifi-ims-agent exited` in `journalctl -u gsm-sip-bridge`.
4. While waiting, place a call through line 0: it must connect.
5. `vowifi-status` during the wait shows `last_refresh: awaiting-card`.

If the stranded-AT-worker fault (defect 2) recurs after the re-plug, the wait ends at the margin and the agent exits after its budget as before. Record that, since it belongs to defect 2, not to this feature.
