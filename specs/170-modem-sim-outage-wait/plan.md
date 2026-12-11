# Implementation Plan: A Modem Line Rides Out a Brief Modem Outage During a Challenged Refresh

**Branch**: `170-modem-sim-outage-wait` | **Date**: 2026-12-08 | **Spec**: [spec.md](spec.md)
**Input**: Feature specification from `specs/170-modem-sim-outage-wait/spec.md`

## Summary

A modem line whose challenged refresh cannot reach its SIM gets the card-reader line's #233 behaviour: it retries the same challenge for 30 s, then keeps the registration and checks the modem locally until it is back, then refreshes in place. The machinery already exists and is line-agnostic. The work is:

1. **Type the modem conditions.** A missing node and a busy port are typed at the one real serial opener (`PortMissing`, `PortBusy`), and a SIM that is not ready yet is typed in a new background opener (`SimNotReady`). Each renders exactly the text it replaces.
2. **One line-level predicate** (`is_sim_out_of_reach`).
3. **Remove three `pcsc_reader` gates** in `registration_refresh.rs`.
4. **A background opener** (`open_card_for_reauth`) for the challenge retries and checks. It makes one bounded open and does not wait a missing node out for 30 s.

The renewal budget, the supervisor's classification, the initial registration and the stop path stay as they are. See [research.md](research.md) D1–D7.

## Technical Context

**Language/Version**: Rust (toolchain pinned in `rust-toolchain.toml`, 1.100.1)  
**Primary Dependencies**: `serialport` 4.10.1 (error kinds, D2), `thiserror`, `tracing`; existing `ims::registration_auth` workers  
**Storage**: N/A  
**Testing**: `cargo test` through `make test`, with 2 test threads and `-j 2` on this host (memory: test-build limits). Deterministic `CardTiming::fast()` rigs in `ims/agent/registration_tests.rs`, with no hardware.  
**Target Platform**: Linux host running `gsm-sip-bridge supervise`, Quectel EC20/EC25 modems over USB  
**Project Type**: single Rust workspace (`gsm-sip-bridge/` crate)  
**Performance Goals**: a returning modem is noticed within one retry interval (2 s) during the window, and within one check backoff step (≤ 60 s) afterwards  
**Constraints**: nothing new on the dispatch loop; zero `unsafe`; error texts byte-identical for every existing classifier  
**Scale/Scope**: 2–8 lines per host; about 6 files touched

## Constitution Check

| Principle | Status |
|---|---|
| I. Integration-first testing | Pass. Tests drive the real `LoopState` refresh state machine with an injected `open_card`, as the #233 tests do. The injection is the existing `ReauthEnv` seam, justified there: no modem in CI. The serial error typing is tested through the real `open_session_deciding` with injected openers, which is the existing #239 seam. |
| II. Green-on-commit | `make format`, `make lint` and `make test` before each commit (CLAUDE.md). |
| III. Atomic commits | Planned: (a) typed open failures and `is_sim_out_of_reach`; (b) `open_card_for_reauth`; (c) un-gate the refresh path and its tests; (d) docs and release notes. |
| IV. Makefile-driven | No new targets. |
| V. Simplicity | Reuses the #233 state machine, its timings and its log lines as they are. Three variants are added because the type is the contract (learnings: "by type, never by text"), not for structure. |

Gate: pass.

## Blast Radius

`grep` output from 2026-12-08, saved locally in `tmp/170/blast.txt` (git-ignored); the rows below quote it.

### State and invariants inventory

| Changed item | Readers | Copies at construction | Invariant comments | Decision |
|---|---|---|---|---|
| Gate `if p.reg_cfg.pcsc_reader` → `spawn_retrying` (`registration_refresh.rs:1314`) | `begin_challenge` only | `Challenged { work, offers, carry }`, built once per challenge | doc of `drive_challenge` ("A modem line then registers in full", `:1340`) | Remove the gate; update the doc. `Reauthentication::spawn` stays for `stop.rs:326`. |
| Gate on overdue (`:1356`) | `drive_challenge` | `previous = finished_flag()` carried into `AwaitingCard` | "A card-reader line whose card could not be reached … keeps the registration" (`:1341`) | Remove the gate; doc now says every line. |
| `p.reg_cfg.pcsc_reader && e.is_card_unreachable()` (`:1374`) | `drive_challenge` | — | — | → `e.is_sim_out_of_reach()` |
| `e.is_card_unreachable()` in the retry loop (`registration_auth.rs:266`) | `spawn_retrying` | — | the doc of `spawn_retrying` speaks of "the card" and pcscd | → `is_sim_out_of_reach()`; the doc adds the modem case (each attempt reopens the port). |
| `e.is_card_unreachable()` in check result (`registration_refresh.rs:1682`) | `drive_awaiting_card` | — | `await_card` doc "A card-reader line's challenge…" (`:1584`) | → `is_sim_out_of_reach()`; the doc now says every line. |
| `ReauthEnv::default().open_card` (`:1193`) | challenge retry, `CardCheck`, **and stop** (`agent/mod.rs:1327` → `stop.rs:250,306,323`) | `Arc` cloned into each worker | `agent/mod.rs:1321` "opened the way a challenged refresh opens it" | Default → `open_card_for_reauth`. The stop call site passes `Arc::new(crate::ims::open_card)` so de-registration keeps today's open; reword the comment. |
| `OpenResult` error type `String` (`at_commander.rs:130`) | `Handoff::Delivered`, `deliver`, `open_session_deciding:590`; 19 test openers (`at_commander.rs:1783–2064`) | — | `open_session_with` doc (`:493–511`) | → `OpenFailure`, with `From<&str>`/`From<String>` = `Other`, so test openers are unchanged. |
| New `BridgeError::{PortMissing, PortBusy, SimNotReady}` | `is_sim_out_of_reach`; text readers below | — | `error.rs` doc of `CardUnreachable` ("never describes a modem line") stays true | New; documented like `PortOutOfStep`. |
| `is_card_unreachable()` | `agent/mod.rs:267` (card-reader exit marker), `:3151` (budget exemption, `pcsc_reader &&`), `vowifi/plmn.rs:146` (exit code), `registration_auth.rs:266`, `registration_refresh.rs:1374,1682` | — | — | **Must not change.** The first three keep it. The last three move to `is_sim_out_of_reach`, which equals it on a card-reader line (D1). |

**Implicit contracts (error text matched by classifiers)**: every new variant renders the same text as the `Discovery` it replaces, or a new text for `SimNotReady`:
- `supervise/agent_exit.rs:211–218` matches `failed to open serial`: the text is unchanged.
- `supervise/sim_recovery.rs:130` matches `AT+CSIM failed`: not produced by any new variant.
- `ims/session.rs:41–43` (`map_registration_error`) matches `auth`/`aka`/`challenge`, then `timeout`/`timed out`. The `SimNotReady` text (`the modem's SIM is not ready: …`) contains none of them; a unit test pins that.
- `ims/mod.rs:252–265` (`classify_register_failure`) matches network texts; none is present.

**Limits reused**: `CardTiming` (window 30 s, interval 2 s, attempt bound 15 s, checks 5→60 s), `REFRESH_FLOOR` as the margin, `MAX_RESYNCS`, `MAX_CONSECUTIVE_RENEWAL_FAILURES` (unchanged for modem lines), and `MODEM_OPEN_MAX_WAIT` (still used by `open_card` and `write_sms_counter`, and by the watchdog budget test at `watchdog.rs:682`; untouched).

### Concurrency and ownership map

- **Challenge worker** (`SimWorker`, one thread): owns the `OpenedCard` (an `AtCommander` with its `at-port-*` worker and the port's `flock`) for one attempt and drops it before the 2 s pause. The flock is released when the commander drops, or, if the AT worker wedged in `read(2)`, when the process exits (out of scope, defect 2). Cancel: `cancelled` flag; shutdown never joins it (unchanged).
- **Check worker** (`CardCheck`): opens and drops at once, bounded by `attempt_bound`. An overdue one sets `previous`, and no new check starts until it has finished (FR-010, unchanged).
- **Open thread** (`open_session_deciding`, #239): unchanged; a stalled open makes further opens of the port fail fast with `PortOpenStalled`, which is now "out of reach".
- **Contention with the SMS sweep and signal poll** on the same port: unchanged. Each opens, uses and drops; a busy port is `PortBusy` for the reauth worker (retried) and is still waited out by the sweep's own loop.

### Where else does this logic run?

- **Blocking waits** (ring wait, origination wait): they call the loop's own pass, which drives `drive_challenge` and `drive_awaiting_card` already for card-reader lines. No copy is needed.
- **Stop**: kept on `open_card` (see above). The waiting state is cleared at `agent/mod.rs:5327`, unchanged.
- **VoLTE lines** (`volte/carrier_agent.rs:155`, `pcsc_reader: false`, same `serve_inbound`): they get the behaviour. A modem outage also takes down their IMS bearer; the Gm-liveness path sets `force_renewal`, which ends the wait (`drive_awaiting_card` step 1).
- **Supervisor** (`line_supervisor`, `card_gate`): card-reader only, untouched. It does not react to a missing modem node in steady state (none logged on 2026-12-08).

### Situations checklist

| Situation | Behaviour |
|---|---|
| idle | as US1/US2 |
| in a call / ringing / origination pending | the challenge and checks run off the loop; `busy()` keeps the margin rule from forcing a full registration (unchanged) |
| UDP and TCP | transport-independent; the in-place refresh reuses the live association |
| error and rollback | a staged carry (reserved port, proposal) is dropped in `await_card`, as for a reader |
| cancel / shutdown | `challenged` and `awaiting_card` cleared at stop (`agent/mod.rs:5327`); workers are not joined |
| limits and off-by-one | the window check `now + interval < window_end` is unchanged; a modem attempt is ≤ 1 open bound, so the last attempt cannot overrun the window by more than one attempt bound (the existing `deadline = window + attempt_bound`), except that a modem attempt that has reached the SIM moves the deadline to that moment plus `modem_answer_bound` for its AKA commands (review follow-up, research correction) |
| blocks the dispatch loop | no new blocking; today's modem challenge already ran off-loop |
| docs, release notes, repo rules | `RELEASE_NOTES.md` under the next versioned heading (`.cursor/rules/release-notes.mdc`); `docs/live-verification.md` gets the live replay of SC-004 only after it has been run |

## Project Structure

### Documentation (this feature)

```text
specs/170-modem-sim-outage-wait/
├── spec.md
├── plan.md               # this file
├── research.md
├── data-model.md
├── quickstart.md
├── contracts/operator-surface.md
├── checklists/requirements.md
└── tasks.md              # /speckit-tasks
```

### Source Code (repository root)

```text
gsm-sip-bridge/src/
├── error.rs                         # PortMissing, PortBusy, SimNotReady; is_sim_out_of_reach
├── modules/at_commander.rs          # OpenFailure; typed mapping in open_session_deciding
├── ims/mod.rs                       # open_card_for_reauth; shared modem-open helper
├── ims/registration_auth.rs         # retry loop predicate + docs
├── ims/agent/registration_refresh.rs# three gates removed; predicate; ReauthEnv default; docs
├── ims/agent/mod.rs                 # stop path keeps open_card
└── ims/agent/registration_tests.rs  # modem-line scenarios (US1, US2)
RELEASE_NOTES.md
```

**Structure Decision**: existing single-crate layout; no new modules.

## Complexity Tracking

None.
