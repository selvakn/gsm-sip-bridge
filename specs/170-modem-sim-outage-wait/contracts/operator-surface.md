# Contract: what an operator sees (specs/170)

The modem line reuses the card-reader line's log lines and status value from specs/162. No new log message, status line, metric or alert is added.

## Log lines on a modem line (agent log `/tmp/ims-agent-N.out`)

| Transition | Level | Message (unchanged text) | Fields |
|---|---|---|---|
| challenge retried | INFO | `the SIM is out of reach; asking it the same challenge again` | `attempt`, `error` (e.g. `… failed to open serial /dev/ttyUSB0: No such file or directory`) |
| window over, registration kept | WARN | `the SIM stayed out of reach; keeping the registration and waiting for the card` | `window_secs`, `expires_in_secs`, `error` |
| modem back | INFO | `the SIM is reachable again; refreshing the registration in place` | `waited_secs` |
| margin or lapse | WARN | `the SIM is still out of reach and the registration is about to end; registering in full` | `reason` = `margin` / `lapsed` |
| full registration takes over | INFO | `stopped waiting for the SIM; a full registration takes over` | |

`re-authentication failed; registering in full` no longer appears on a modem line for a missing, busy, stalled or unsynchronised port, or for a SIM that is not ready.

## Status

`vowifi-status` → `last_refresh: awaiting-card <time>` while the line waits, on either kind of line.

## Unchanged on purpose

- Agent-exit text and the supervisor's classification (`supervise/agent_exit.rs`, `supervise/sim_recovery.rs`): a modem line's errors keep their exact text, and none carries the card-reader marker.
- The renewal budget and its exit message on modem lines.
