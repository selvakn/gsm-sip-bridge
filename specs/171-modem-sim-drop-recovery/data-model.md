# Data Model: Modem SIM-Drop Auto-Recovery

All state lives in the supervisor process, per line, in memory. Nothing is persisted (a supervisor restart starts with an empty budget, which is the safe direction: the first attempt is allowed again).

## SimDropConfig (resolved per line)

| Field | Source | Default | Range |
|---|---|---|---|
| `enabled` | `[[vowifi.line]].sim_drop_recovery` else `[vowifi].sim_drop_recovery` | `false` | bool |
| `fail_threshold` | `sim_drop_fail_threshold` | 3 | 1–20 |
| `radio_off` | `sim_drop_radio_off_sec` | 4 s | 1–30 |
| `ready_timeout` | `sim_drop_ready_timeout_sec` | 60 s | 10–300 |
| `max_attempts` | `sim_drop_max_attempts` | 3 | 1–10 |
| `window` | `sim_drop_window_sec` | 3600 s | 60–86400 |
| `backoff` | `sim_drop_backoff_sec` | 60 s | 5–3600 |
| `idle_wait` | `sim_drop_idle_wait_sec` | 120 s | 0–1800 |

Rule: `max_attempts × backoff` need not fit in `window`; the backoff is capped at `window`.

## SimDropState (per line, owned by the agent thread)

| Field | Meaning | Set | Cleared |
|---|---|---|---|
| `consecutive` | Consecutive `AtSyncTimeout` exits | each such exit | any other outcome; the line registering |
| `attempts` | Timestamps of attempts inside `window` | at each attempt start | aged out on read |
| `failures_in_a_row` | Attempts since the line last registered | each failed attempt | the line registering (not the cycle returning) |
| `last_attempt` | Time of the newest attempt | at each attempt | never (aged with `attempts`) |
| `alert_raised` | Escalation/failure alert is open | on a failed or escalated attempt | the line registering |

Exit paths for every flag (learnings: latching state): `consecutive` is reset by (a) a non-matching exit, (b) registration seen, (c) shutdown drops the state with the thread. `alert_raised` is cleared by registration only and never by timeout; on a supervisor restart it is rebuilt false, and the CRITICAL_EVENT_ACTIVE gauge starts at 0, so no stale incident survives.

## Decision (output of the pure machine)

| Variant | Meaning |
|---|---|
| `Wait` | Below threshold or backing off; do nothing new |
| `Attempt` | Take the lease and run the procedure |
| `Escalate(reason)` | `UsbAbsent` or `CapReached`: alert, no cycle |

## AttemptOutcome

`Succeeded` (SIM ready and attached) · `Failed(SimNotReady | NotAttached | Timeout | PortLost | PortBusy)` · `SkippedSimReady` · `SkippedBusy` · `Interrupted`. Each maps to one counter label value (contracts/observability.md).

## ModemLease (per line)

`Arc<AtomicBool> held`, created beside `usim_holder`. States: `Released` (default) → `Held` (set by the agent thread before the stop) → `Released` (cleared by a drop guard on every exit path). The usim thread must not spawn while `Held`.

## State transitions

```text
Counting --(N exits, enabled, USB present)--> Deciding
Deciding --(budget ok)--> Attempting --> {Succeeded | Failed | Skipped} --> Counting
Deciding --(USB absent | cap reached)--> Escalated --(registered | window ages out)--> Counting
Succeeded/Failed --(line registers)--> failures_in_a_row = 0, alert cleared
```
