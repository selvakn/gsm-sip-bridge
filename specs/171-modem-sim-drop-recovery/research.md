# Research: Modem SIM-Drop Auto-Recovery

Findings are from the tree at 2026-12-14 (`tmp/171/blast.txt`) and issue #272.

## D1 — Why nothing recovers today, and where the new trigger goes

**Decision**: add `AgentExitOutcome::AtSyncTimeout`, classified from the agent's log, and feed a new opt-in decision machine. Leave the CSIM/stall path alone.

**Rationale**: `classify_exit` knows three modem outcomes (`AtStall`, `CsimFailure`, `Other`). #272's exit is `discovery error: AT command timeout: <port> did not answer its sync within 5000 ms` (`BridgeError::PortOutOfStep`, `at_commander.rs:634`), so it is `Other`, and `observe(Other)` zeroes the CSIM counters. The existing reset is therefore correct but unreachable for this signature.

**Alternatives**: (a) count it as `CsimFailure`: changes behaviour for every deployment, contradicting the off-by-default rule, and inherits `MAX_SIM_RESETS`-per-incident with no backoff. (b) Detect from the modem (`AT+CPIN?`) with no log match: needs the port, which the bridge holds, so it cannot run before the lease; used only as the confirmation step (D3).

## D2 — The option is a global default plus a per-line override (spec Q1)

**Decision**: `[vowifi].sim_drop_recovery` (bool, default `false`) and `[[vowifi.line]].sim_drop_recovery` (`Option<bool>`, wins either way). Tuning keys are global only: `sim_drop_fail_threshold` (3), `sim_drop_radio_off_sec` (4), `sim_drop_ready_timeout_sec` (60), `sim_drop_max_attempts` (3), `sim_drop_window_sec` (3600), `sim_drop_backoff_sec` (60, doubling), `sim_drop_idle_wait_sec` (120).

**Rationale**: precedent is `reg_rejected_cooldown_sec` (raw global + per-line `Option`, `raw.rs:502/593`). Per-line tuning is not requested; adding it multiplies plumbing. The VoWiFi override must reach the supervisor through the resolved line entry; the VoLTE structs are not touched.

**Validation**: strict (like `[vowifi]`, not lenient like `[scheduled_restart]`): out-of-range values fail at load naming the key. Ranges: threshold 1–20, radio-off 1–30, ready-timeout 10–300, max-attempts 1–10, window 60–86400, backoff 5–3600, idle-wait 0–1800. An unknown key already fails (strict parsing).

## D3 — Detection: N exits, then confirm with the port

**Decision**: count consecutive `AtSyncTimeout` exits (reset by any other outcome, or by the line registering). At N, take the lease and stop the bridge (D4), open the port, `sync`, and ask `AT+CPIN?`. If `READY`, **no cycle**: the cause is not the SIM (record `skipped: sim_ready`). If not `READY` (including `+CME ERROR`), cycle. If the node `modem_port` is missing, record `escalated: usb_absent`, no cycle (FR-006).

**Rationale**: #272 shows the sync timeout is a symptom (CPIN error 13 with the port free). Confirming costs one command on a port we already hold and keeps a wedged-but-ready modem from being cycled. USB presence is a path check on `modem_port` (the issue saw the node present). Stale port names after re-enumeration are the missing-node case.

**Alternatives**: cycle on count alone (rejected: cycles a healthy SIM for any sync fault).

## D4 — Stop, not freeze, and hold the respawn

**Decision**: stop the usim-bridge with `Term`, poll `is_alive` to a bound, `Kill` if needed, `reap`; a `ModemLease` flag keeps the usim thread from respawning it until recovery ends.

**Rationale**: learnings: a SIGSTOPped holder keeps its fds and `TIOCEXCL`; "only one process holds a serial port, including during teardown"; poll `is_alive`, never `wait`; reap before respawn. The usim thread (`orchestrate.rs:~1990`) respawns 5 s after any exit, so without a lease the new bridge would grab the port mid-cycle. The bridge's open AT session would also be stale after `CFUN=0/1`, so a fresh process is the right restart (the issue's verified recipe).

"Anything else holding `modem_port`" (FR-007): on a VoWiFi line the holders are the bridge and the (already exited) agent; the SMS sweep and signal poll run inside the agent. No third holder is known; the cycle's open is `open_session`, so a surprise holder shows as `PortBusy`, recorded as a failed attempt.

## D5 — `[scheduled_restart]` and other modem users

**Decision**: serialise through the lease only for the bridge. No cross-subsystem lock is added.

**Settled (T002, 2026-12-14)**: `restart_cycle.rs` is `CardPool`'s `[scheduled_restart]` half (`modules/pool`), which acts on circuit-switched pool modems only. `modules/discovery/claims.rs` excludes every port a VoWiFi line owns from the pool (`excluded_ports_from_lines_file`, the `circuit_switched_excluded_ports` of the lines file), so no config makes the two address one `modem_port`. Not applicable; no lock added (T031).

**Rationale**: `restart_cycle.rs` iterates circuit-switched pool modules (`[cs]`); issue #272 states it "does not run on a VoWiFi-only line". T001 confirms with `grep -rn 'restart_cycle' src` and records the answer here; the plan does not invent a lock for a config that cannot occur.

## D6 — The cycle itself

**Decision** (`sim_drop_cycle.rs`, through `AtCommander`): `open_session` → `sync` (sentinel) → `AT+CFUN=0` → sleep `radio_off` → `AT+CFUN=1` → drop the session, wait 2 s, reopen and `sync` again (the modem may re-enumerate its tty) → poll `AT+CPIN?` for `READY`, then `AT+CEREG?` for stat 1 or 5, until a deadline measured on the clock (learnings: deadline, not the sum of sleeps). Result type carries the reason: `SimNotReady`, `NotAttached`, `PortLost`, `Timeout`, `Interrupted`.

**Rationale**: the issue measured about 3 s off, 8 s to CPIN ready. EC200U holds a reply across close (memory); `sync` after every open is mandatory (learnings #237). The existing `reset_modem_sim` reads a raw `cat` of the device and cannot read `CEREG`.

**ModemManager** (spec Q2): left alone. The cycle may make it log a modem state change; the issue showed it reconnecting by itself. After readiness the line waits for the agent's own registration, and a missing data connection shows up as a failed attempt only if registration still fails (the agent's existing failure path). Live-verify (live-verification.md step 5).

## D7 — Observability

**Decision**: (1) `gsm_sip_bridge_sim_drop_recovery_total{line,outcome}` counter; (2) a timeline entry and Discord notice through the existing `alerts` path: `ModuleLifecycle`, `unit_id = "<line_id>:sim-drop"`, raised on failure or escalation and cleared when the line next registers; (3) a `println!` line per attempt (`[supervise] line N: ...`) for `docker logs`.

**Rationale**: the alert context already feeds both timeline and gauge (`record_condition`). The gauge key is `(category, unit)`, and `sim_alert_transition` already uses `(ModuleLifecycle, line_id)`; a different unit id keeps the two incidents from clearing each other. T-observability verifies that `unit_id` with a suffix still renders and that the web UI keys by the whole string. Counter outcomes (distinct values per learnings): `started`, `succeeded`, `failed_sim_not_ready`, `failed_not_attached`, `failed_timeout`, `failed_port`, `skipped_sim_ready`, `skipped_busy`, `escalated_usb_absent`, `escalated_cap`.

**Process**: metrics must be registered in the process that serves `/metrics` (learnings). The supervisor already calls `alerts` (which writes `CRITICAL_EVENT_ACTIVE`); T-observability confirms the supervise process serves the registry, else the counter is emitted through the same ingest path that event uses.

**Settled (T003, 2026-12-14)**: the supervise process does **not** serve `/metrics` (`metrics::server::serve` is started only from `commands/daemon.rs`). Supervisor-side facts reach the daemon as `ObservedEvent`s over the control protocol (`TunnelRecovered`, `UplinkHold*`, ingested in `metrics/ingest.rs`), sent from the line's tunnel loop. `alerts::record_condition` writes the timeline row to the store and the gauge in the supervise process, as the existing `sim_alert_transition` alert already does. The unit id `"<line_id>:sim-drop"` is passed through `alerts/discord.rs` as the embed field value and into `store::events::record_alert` as an opaque string, so the suffix renders and keys the timeline whole. **Deviation**: the counter `SIM_DROP_RECOVERY_TOTAL` is incremented in the supervise process only and is not scrapable; routing it through a new `ObservedEvent` variant needs a protocol change and a sender in the agent thread and is left for the maintainer to decide (tasks.md T021).

**Privacy**: line ids and card ids only; text goes through `mask_subscriber_ids`.

## D8 — Budget, backoff, cap, re-arm (spec Q3)

**Decision**: per line, keep the timestamps of attempts in the last `window`. An attempt is allowed when fewer than `max_attempts` are in the window **and** `now ≥ last_attempt + backoff × 2^(failures_in_a_row)` (capped at the window). At the cap: `escalated_cap`, alert raised, cycling stops, the existing 5 s agent restart continues. As attempts age out, one more is allowed automatically. The alert stays raised until the line registers (the registered-seen branch already exists in the agent thread).

**Rationale**: a pure function of (timestamps, now, failures) is trivially table-tested and has no hidden state to latch (learnings: latching state). Success clears `failures_in_a_row` only when the line registers, not when the cycle returns (a cycle that "works" but leaves the line down must keep backing off).

## D9 — Deferral for calls and refresh

**Decision**: before the cycle, `line_in_call(pcscf_source_path)` (the agent's calls file) and the status probe are checked; if busy, wait in 5 s steps up to `sim_drop_idle_wait_sec`, then `skipped_busy`. The check is repeated immediately before `AT+CFUN=0`.

**Rationale**: the trigger itself implies no live agent, so this is defence in depth against a stale calls file or a second agent; it is cheap and matches FR-011. A stale file with a count > 0 would only delay recovery by the bounded wait, then skip and be recorded, never loop.

## Open items (resolved by tasks, not left as unknowns)

- T001: confirm `restart_cycle` scope; record in D5.
- Live check on the Pi EC25 (`live-verification.md`); EC200U is untested by design (FR-020).
