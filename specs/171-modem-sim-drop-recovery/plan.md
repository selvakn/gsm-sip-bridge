# Implementation Plan: Modem SIM-Drop Auto-Recovery for VoWiFi Lines

**Branch**: `171-modem-sim-drop-recovery` | **Date**: 2026-12-14 | **Spec**: [spec.md](spec.md)
**Input**: Feature specification from `specs/171-modem-sim-drop-recovery/spec.md` (GitHub #272)

## Summary

The supervisor already power-cycles a modem's radio after three `AT+CSIM failed` exits or watchdog stalls (`supervise/sim_recovery.rs`, shipped on, unchanged here). The #272 signature, an agent that exits with `discovery error: AT command timeout: <port> did not answer its sync within 5000 ms`, classifies as `Other`, which *resets* those counters, so nothing ever fires. This feature adds a second, opt-in recovery for that signature:

1. **Classify** the sync-timeout exit (`AgentExitOutcome::AtSyncTimeout`), and only count it when the line has the option on.
2. **Decide** in a pure, table-tested state machine (`supervise/sim_drop.rs`): threshold, USB presence, SIM-not-ready confirmation, backoff, per-window cap, escalation, automatic re-arm.
3. **Act** through a per-line modem lease: stop (not freeze) the usim-bridge and hold its respawn, cycle `CFUN` through `AtCommander` (sentinel sync, CPIN, CEREG), then release the lease so the existing loops respawn the bridge and agent.
4. **Report** via a counter, the `events` timeline and a `ModuleLifecycle` alert, reusing `alerts`.
5. **Configure**: `[vowifi].sim_drop_recovery = false` plus an optional `[[vowifi.line]]` override and five tuning keys.

See [research.md](research.md) D1–D9.

## Technical Context

**Language/Version**: Rust 1.100.1 (`rust-toolchain.toml`)
**Primary Dependencies**: existing `serialport`/`AtCommander`, `tracing`, `prometheus`, `alerts`; no new crates
**Storage**: N/A (timeline rows go through the existing `alerts::record_condition`)
**Testing**: `make test` (2 test threads, `-j 2`); `MockCommandRunner` conformance suite for the supervisor; injected openers for `AtCommander`
**Target Platform**: Linux container/host running `gsm-sip-bridge supervise`, Quectel EC25/EC200U over USB
**Project Type**: single Rust workspace (`gsm-sip-bridge/` crate)
**Performance Goals**: recovered line registered within 3 min of the threshold (SC-001); decision code has no I/O
**Constraints**: zero `unsafe`; nothing new on a dispatch loop (runs on the per-line agent thread, which is already blocked in its restart wait); default config byte-for-byte unchanged behaviour
**Scale/Scope**: 1–8 lines; about 8 files touched, 1 new module

## Constitution Check

| Principle | Status |
|---|---|
| I. Integration-first testing | Pass. The decision machine is pure and tested directly. The procedure runs against the real `AtCommander` with injected openers (the #239 seam) and the real `MockCommandRunner` conformance suite for process control. Mocks are justified at those two seams: no modem in CI. Live verification on the Pi EC25 (`live-verification.md`) covers the hardware. |
| II. Green-on-commit | `make format`, `make lint`, `make test` before each commit. |
| III. Atomic commits | (a) config + validation + docs; (b) classification; (c) decision machine; (d) lease + procedure; (e) orchestrate wiring; (f) observability; (g) live-verification notes and release note. |
| IV. Makefile-driven | No new targets. |
| V. Simplicity | Reuses the existing exit classifier, restart loop, alert context, event timeline and `AtCommander`. The one new concept is the per-line lease; it exists because the usim-bridge thread respawns its child after 5 s and would otherwise race the cycle (D4). |

Gate: pass (re-checked after Phase 1: unchanged).

## Existing recovery (what this feature does not touch)

| Existing | Where | Status here |
|---|---|---|
| Radio cycle after 3 `AT+CSIM failed`/stall exits, max 5 per incident, then 900 s slow retry | `sim_recovery.rs`, called at `orchestrate.rs:3677` | Unchanged, stays on by default |
| In-process cycle in the bridge after 3 CSIM failures | `vowifi/usim_bridge.rs:454` | Unchanged |
| Card-reader outage pacing | `card_outage.rs` | Unchanged; the new trigger never fires on `pcsc_reader` lines |
| `[scheduled_restart]` | `modules/pool/restart_cycle.rs` | Acts on circuit-switched pool modems; a VoWiFi line's modem is a different role (to be confirmed by grep in task T001, D5). The lease serialises the two if a config ever points both at one port. |

The new trigger is *additional*. When one exit's log matches both (`AT+CSIM failed` and the sync timeout), the CSIM/stall class wins, so the old counters see exactly what they saw before.

## Blast Radius

`grep` output from 2026-12-14 is in `tmp/171/blast.txt` (git-ignored); the rows quote it.

### State and invariants inventory

| Changed item | Readers | Copies at construction | Invariant comments | Decision |
|---|---|---|---|---|
| `AgentExitOutcome` gains `AtSyncTimeout` | `classify_exit`, the reason `match` (`orchestrate.rs:3662`), `keep_exited_run` (`agent_exit.rs:74`, compares to `AtStall` only), `IncidentCounters::observe` (exhaustive match), `usim_bridge.rs:449–454` | none (a value, not stored) | `observe` doc: "a non-CSIM failure ends the incident" (`sim_recovery.rs:~64`) | `observe` treats `AtSyncTimeout` like `Other` (resets CSIM counters) so existing behaviour is unchanged; the new machine reads the outcome separately. Every exhaustive `match` gets the arm; no wildcard. |
| `classify_exit(log, pcsc_reader)` | one production call (`orchestrate.rs:3614`), `agent_exit.rs:242` | — | its doc orders stall, CSIM, card | Add the sync-timeout test after CSIM and before `Other`, and only `!pcsc_reader`. Keep the signature; the option gate is applied by the caller, not by the classifier (classification is a fact about the log). |
| Reset of `csim_fails` on `Other` | `observe` | — | "a non-CSIM failure is a different problem" | A sync-timeout exit still resets the CSIM counters (unchanged). |
| `usim_holder: Arc<Mutex<Option<Arc<ChildHandle>>>>` | agent thread (`:3678`), usim thread (`:1948`) | cloned `Arc`s only | comment at `:1962` (SIGSTOP synchronisation, `is_alive` polling) | Unchanged. The lease is a **separate** object beside it; stopping uses the same handle, polled with `is_alive`, never `wait()`. |
| usim thread respawn after 5 s (`:1990`) | itself | — | "poll is_alive(), don't block on wait()" | Add one check of the lease **before the spawn**, under the same shutdown guard order. Without it the bridge respawns during the cycle and re-takes the port. |
| `RegisteredSession` / `LoopState` | not touched (all changes are in the supervisor process) | — | — | N/A: no agent-side state changes. |

**Implicit contracts**
- Error text: the classifier matches `did not answer its sync within` and `AT command timeout`. `grep -rn 'contains(\|starts_with(' src/ims src/supervise` (blast.txt) shows no other consumer of that text; the new classifier is pinned to `BridgeError::PortOutOfStep`'s `Display` by a test, so a rewording breaks a test rather than the feature.
- Limits: reuse `CFUN_CYCLE_DELAY` (4 s), `CPIN_POLL_*` as the *defaults* of the new keys; `NORMAL_RESTART_DELAY` (5 s) stays the agent cadence; the existing `MAX_SIM_RESETS`/`EXHAUSTED_RESTART_DELAY` are not reused for the new budget (different semantics: per incident vs rolling window) and are named in the doc comment so nobody merges them by accident.
- Alert identity: `AlertCategory::ModuleLifecycle` with `unit_id = line_id`, as `sim_alert_transition` does; a **distinct description prefix** so the two Failure/Recovered pairs do not clear each other. The shared `CRITICAL_EVENT_ACTIVE{category,unit}` gauge is keyed by category+unit, so both pairs would share one series: see D7 for how this is kept apart.

### Concurrency and ownership map

- **Agent thread (per line)** is the only actor. It runs recovery in the gap between an agent exit and the next spawn, so no agent child exists while it works, and the agent's `spawn_slot`/`rebuild_gate` are not held.
- **Lease** (`ModemLease`, an `Arc<AtomicBool>` the usim thread polls): the agent thread sets `held`, stops the bridge (`Term`, poll `is_alive` to a bound, then `Kill`, `reap`), runs the cycle, and clears `held` in a `Drop` guard so an early return, panic or shutdown always releases it. The usim thread, on seeing `held`, sleeps 1 s and re-checks, still honouring the shutdown flag. Disarm path: none (the guard is never `take()`n).
- **Serial port**: opened once by the recovery through `AtCommander::open_session` (bounded, #239), dropped (worker joined, flock released) before the lease is released. No second opener exists during the cycle.
- **Shutdown**: `stopping()` is checked before the stop, between steps, and inside the readiness wait; the procedure returns `Interrupted` and releases the lease. It never joins a thread the shutdown plan owns.
- **Threads or sockets cloned**: none new.

### Where else does this logic run?

- **Blocking waits / dispatch loops**: none touched; the agent thread is a dedicated supervision thread whose delay (5 s) the procedure replaces for that one iteration (it runs ≤ ~90 s, bounded by `sim_drop_ready_timeout_sec`).
- **Other transports / lines**: the trigger is read per line. Lines share no state; the budget is per line (FR-014).
- **VoLTE lines**: out of scope (host-side agent, no usim-bridge). The classifier arm is VoWiFi-only because it lives in the VoWiFi agent thread.
- **`usim_bridge`'s own CSIM reset**: unchanged, and it runs in the bridge process that the recovery stops; a stopped bridge cannot race it.
- **Priming** (`orchestrate_prime.rs:521`): receives and drops the holder; the lease defaults to released, so priming is unaffected.

### Situations checklist

| Situation | Behaviour |
|---|---|
| idle | normal path |
| in a call | `line_in_call` true → defer (bounded by `sim_drop_idle_wait_sec`), re-checked immediately before the cycle (FR-011) |
| ringing / origination pending | the agent is dead for a recovery to be reached; if the status probe still answers, the agent is alive and no trigger exists |
| refresh in flight | same: no agent, no refresh; a live agent never produces the trigger |
| UDP and TCP | transport-agnostic (modem side only) |
| error and rollback | every failure path releases the lease and lets the existing loops respawn bridge and agent (FR-010) |
| cancel / shutdown | `Interrupted`, lease released, no alert |
| limits and off-by-one | cap counted over `max_attempts` inside `window`; tests at cap-1, cap, cap+1 and at the window edge |
| blocks the dispatch loop | no (own thread) |
| docs, release notes, repo rules | `docs/configuration.md`, `config.toml.example`, `docs/operations.md`, `RELEASE_NOTES.md` under the versioned heading, `live-verification.md` |

## Project Structure

### Documentation (this feature)

```text
specs/171-modem-sim-drop-recovery/
├── plan.md
├── research.md
├── data-model.md
├── quickstart.md
├── live-verification.md
├── contracts/
│   ├── config.md
│   └── observability.md
├── checklists/requirements.md
└── tasks.md
```

### Source Code (repository root)

```text
gsm-sip-bridge/src/
├── config/{mod.rs,raw.rs,build.rs}     # option, override, tuning keys, validation
├── supervise/
│   ├── sim_recovery.rs                 # AtSyncTimeout outcome + classifier arm
│   ├── sim_drop.rs                     # NEW: pure decision machine + budget
│   ├── modem_lease.rs                  # NEW: lease + stop/hold/release of the bridge
│   ├── sim_drop_cycle.rs               # NEW: the CFUN procedure over AtCommander
│   ├── orchestrate.rs                  # agent thread wiring, usim thread lease check
│   └── agent_exit.rs                   # reason text
├── metrics/mod.rs                      # sim_drop_recovery_total
└── alerts/mod.rs                       # description helpers (no new category)
config.toml.example  docs/configuration.md  docs/operations.md  docs/observability.md  RELEASE_NOTES.md
```

**Structure Decision**: one new decision module (pure, no I/O), one lease module, one procedure module; wiring stays in the existing agent thread.

## Complexity Tracking

| Item | Why needed | Simpler alternative rejected because |
|---|---|---|
| New lease object | The usim thread respawns its child 5 s after any exit and would retake the port mid-cycle | Reusing SIGSTOP (`reset_modem_sim`) keeps the fd and `TIOCEXCL` (learnings, Process lifecycle) and leaves the bridge's stale AT session in place after `CFUN`; a stop plus restart is what the issue verified |
| Procedure over `AtCommander`, not `reset_modem_sim` | Must sync on a sentinel (EC200U holds replies) and read `CEREG`; `reset_modem_sim` only greps `+CPIN: READY` from a `cat` of the raw device | Extending the raw-device path would add a second way to open the port that skips `start_worker` (learnings: never) |
