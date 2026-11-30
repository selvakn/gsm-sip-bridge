# Implementation Plan: Call Waiting on a VoWiFi/VoLTE Line

**Branch**: `166-ims-call-waiting` | **Date**: 2026-11-29 | **Spec**: [spec.md](spec.md)
**Input**: Feature specification from `specs/166-ims-call-waiting/spec.md` (issue #217)

## Summary

Let a VoWiFi/VoLTE line carry two calls, so a call that arrives, or is dialled out, while one is answered can ring, be answered, held and swapped. Also pass a hold from the phone/PBX on to the carrier.

Agent A's single `active_call` becomes a two-call collection addressed by Call-ID, under one admission rule shared by inbound, outbound and the parked waits. The inbound ring wait keeps parking the loop, but hands everything that is not its own call's to the loop's own entry points (`dispatch_request`, `service_calls`), so the first call stays fully served while the second rings.

Agent B serves each control connection and each dial-out on its own thread, raises PJSIP's call limit, and reports the phone leg's media direction (`phone_hold`). Agent A mirrors that direction to the carrier with an RFC 3264 hold re-INVITE (`hold.rs`), with `491`/`481`/Timer B handling. Both settings follow the existing global + `[volte]` + per-line override pattern: `call_waiting` off by default, `propagate_hold` on by default.

## Technical Context

**Language/Version**: Rust (workspace toolchain, `rust-toolchain.toml`)
**Primary Dependencies**: existing only: PJSIP via `pjsua-safe`/`pjsua-sys`, `serde`, `jiff`, `tracing`. No new crates.
**Storage**: N/A (call history rows as today)
**Testing**: `cargo test` via `make test`; `pjsip-linked`/`amr-linked` lib tests run separately (quickstart.md)
**Target Platform**: Linux container (x86_64 and arm64), Agent A in the `ims` netns, Agent B in the main namespace
**Project Type**: daemon / multi-process bridge
**Performance Goals**: a waiting call alerts within the same time a lone call does; swap restores audio within 2 s (SC-003); no gap over 500 ms on the first call while the second rings (SC-002)
**Constraints**: the dispatch loop must not block longer than it does today (one ring wait at a time); one admission rule; no interop change on an idle line's inbound `180`/`200`
**Scale/Scope**: up to 8 lines × 2 calls; about 15 files touched, mostly `ims/agent/*`, `vowifi/mod.rs`, `pjsua-safe/src/endpoint.rs`, config

## Constitution Check

| Principle | Status |
|---|---|
| I. Integration-first testing | New tests drive real `LoopState`, real SIP parsing and loopback sockets. No new mocks. PJSIP paths are tested under `pjsip-linked`. |
| II. Green-on-commit | Every task ends with `make format && make lint && make test`. |
| III. Atomic commits | Tasks are grouped so each commit is one concern (refactor to `LineCalls` with no behaviour change first, then admission, then each story). |
| IV. Makefile-driven | No new targets needed. The `pjsip-linked` run is documented in quickstart.md as #222 did. A `make` target for it would be a separate change. |
| V. Simplicity | Fixed capacity of 2, polling over callbacks (D8), reuse of `RingService` over a new state machine (D2). The one added abstraction, `hold.rs`, is a per-call state machine the spec needs. |

**Gate**: pass. No violations to justify.

## Blast Radius

Raw `grep` output is kept in `tmp/166/grep{1,2,3}.txt` in the repo root (scratch, not committed).

**Re-checked at implementation start (T003)**, after rebasing on `origin/main` at `ffb7e27`: `git diff 98205d0 origin/main -- src/ims src/vowifi` is empty, so every line number below still holds. The same grep (`tmp/166/t003-grep.txt`, 219 lines) adds no site: its other hits are the circuit-switched path's own `has_active_call` (`modules/`, `sip/`, `webui/lines.rs:201`, `control/protocol.rs:777`), which FR-019 leaves unchanged.

### Learnings that apply

From `docs/greptile-review-learnings.md` Part 1 (T002), the classes this feature touches, and where:

| Class | Where it applies here |
|---|---|
| Code that runs in a second place (#170) | The parked ring and ACK waits must call `dispatch_request`/`service_calls`, never a copy of a handler (D2, T024–T026). Agent B's per-connection and per-dial-out threads run the existing functions unchanged (D6, D11). |
| State captured before a change | `DialogInfo.local_addr`/`security_verify` per call, rewritten for **every** call at a Gm switch (D14, T014). The hold re-INVITE is built from the dialog when sent, never from a copy. `live_call()` snapshots go stale once `held` exists, so the live list is updated on each change. |
| Latching state | `ringing`, `set_inbound_setup`, `set_active_calls` must be released on every exit path, including a waiting call that fails. `PhoneHoldState.in_flight` must clear on every final response and on Timer B. |
| Metrics label sets / distinct outcomes | `OutboundAttemptOutcome::RefusedAllLinesBusy` gets its own label at every match site (T058). |
| Config inheritance and manifest round-trip | `[volte]` inherits `[vowifi]` when absent; both keys round-trip through the VoLTE line manifest and `BridgeLine` (T006). |
| Configured maximum vs real capacity | PJSUA `max_calls` checked against `lines × 2 × 2 + 2` at startup (T017). |
| Blocking waits / deadlines on the clock | The veth listener reads until a deadline, not N timeouts (T018). The ring wait stays ≤ 50 s and serves the other call meanwhile. |
| Text classifiers | New log and error strings avoid `"timed out waiting for a sip response"` and `"Timer F"` (Implicit contracts below). |
| Release notes | Versioned `## vX.Y.Z` heading, only the summary bolded (T064). |

### State and invariants inventory

| Changed item | Readers (`grep -rn`) | Copies made at construction | Invariant comments | Decision |
|---|---|---|---|---|
| `LoopState::active_call` → `calls: LineCalls` | 153 lines in `ims/agent/{mod,call,origination,registration_refresh}.rs` and tests. Non-test sites: `mod.rs:2301` (busy), `2990/3007` (PBX hangup), `3035/3041` (attachment), `3074/3097` (session refresh), `3129/3139` (UPDATE), `3190` (re-INVITE), `3346/3593` (set), `3467/3521` (inbound), `3651/3656` (BYE), `3683` (CANCEL), `3710/3731/3761/3775/3794/3828` (ACK, refresh ACK), `4152` (rejection), `4243` (responses); `registration_refresh.rs:1467` (swap) | `observability::LiveCall` via `live_call()` (`mod.rs:3344,3587`); `DialogInfo` (local_addr, security_verify) per call | `mod.rs:549,721,737` "the one call we have up"; `lifecycle.rs:232-235` "single call slot … refused as busy"; `agent/mod.rs:8` "a single call" | Each site addresses the call by Call-ID or iterates. The comments are rewritten. Refactor commit first, with no behaviour change (T005–T008). |
| `busy()` (`mod.rs:2300`) | 20 sites: `registration_refresh.rs:701,789,826,1019,1220,1561`; `mod.rs:2519,2843,2854,2956,3369,3926,4014,4120,4343,4397,7303,8040` | `RegistrationStatus.busy` (`mod.rs:2956`) | `watchdog.rs:76` DEFER_MARKER "while a call is in progress" | Meaning unchanged: any call or setup (FR-015). Only `3369` (`outbound_refusal`) moves to the admission rule. |
| `ringing` (`mod.rs:2301`, `registration_refresh.rs:609,623`) | `busy()`, tests `registration_tests.rs:1080-1121` | none | `mod.rs` field doc "the line is occupied from then on" | Kept. It now also means "a setup is in progress" for admission. |
| `Admission::for_current` / `CallSlot` (`lifecycle.rs:238-276`) | `mod.rs:3525`; `origination.rs:455` (comment); tests `lifecycle.rs:683,705,714` | none | `lifecycle.rs:232-235`; FR-006 of specs/017 | Replaced by `Admission::for_line(LineOccupancy, call_waiting)`. One rule at three sites (D3). |
| `LoopState::watch` | `mod.rs:3038,3054,3345,3591,4164` | none | field doc "reset per call" | Moved into `ActiveCall` (each call keeps its own baseline). |
| `obs.set_active_calls(1)` / `begin_live_call` | `mod.rs:3343-3344,3586-3587`, `call.rs:485` (`0`), `observability.rs:250,272` | `.calls` file (`observability.rs` `sync_calls_file`) read by `supervise/orchestrate.rs:2763` (`n > 0`) | `observability.rs:249` "show it as in progress until set_active_calls(0)" | Count = `calls.len()`. Live list keyed by Call-ID. `0` only when no call is left. |
| `DialogInfo.local_addr` / `security_verify` | per call; `registration_refresh.rs:1467-1470` rewrites them for the one call at a switch | `HoldTransaction` builds from the dialog when sent | `call.rs` `DialogInfo.security_verify` doc: "`activate_swap` … rewrites … at the switch; nothing else may assume they stay fixed" | The switch rewrites every call (D14). Hold re-INVITEs read the dialog at send time, never a copy. |
| `DialogInfo.cseq` | `build_bye_for`, `build_update_for` | — | `call.rs` "a later `build_bye_for` always picks a strictly higher CSeq" | `build_reinvite_for` increments it too, so the invariant holds. |
| `EstablishedMedia` local SDP / `o=` version | `reinvite.rs:427` (`build_reanswer`), `sdp.rs:1466` | — | `reinvite.rs:92` "the answer is the next version of the SDP this side last sent" | Our hold offer advances the same baseline, but only on an acceptable `2xx`, so a later carrier re-offer is answered at version + 1 over the latest. |
| `CarrierLegState::sending` | `carrier_leg.rs:69,170-173`; relays in `veth.rs` and `transcode` | relay threads read `state()` per packet | `carrier_leg.rs:11` "the codec itself never changes here" | Add `phone_direction`. `may_send` requires both. The codec is still never changed by a hold. |
| `RingService` / `RingRefresh` | `inbound.rs:245,575,898,987,1350-1401,1510,1572`; `registration_refresh.rs:601-655`; `mod.rs:3569`; tests `inbound.rs:1805,1972`, `registration_tests.rs:1786-1805` | — | `inbound.rs:1348` "so a registration refresh keeps its replies and timers while a call rings" | Widened to the loop's service (D2): `serve` + `tick` → `dispatch_request`/`service_calls`. `decline_second_call` (`inbound.rs:1374`, callers `1541`, `1635`) applies the admission rule. |
| Ring wait "ignoring inbound request received while ringing" (`inbound.rs` ~1655) | — | — | — | Replaced by `serve`. Its test is updated (T021). |
| Veth UAS first datagram (`veth.rs:69-99`) | `inbound.rs`, `origination.rs:85` (`spawn_fresh_veth_listener_or_hangup`) | — | `veth.rs:41` "a single UDP datagram is expected" | Initial INVITEs only; others answered `481`; deadline-measured (D12). |
| Agent B `run_line_listener` (`vowifi/mod.rs:1560-1650`) | — | — | — | A thread per connection (D6). |
| Agent B `run_outbound_listener` `active` (`vowifi/mod.rs:762-980`) | `answer(503)` at `795,891,965` | `ActiveOutboundCall` | `vowifi/mod.rs:750-757` "Handles at most one … at a time" | A thread per dial-out (D11). `795` goes away; `965` splits into `486`/`503` (D10); `891` (veth-leg failure) stays `503`. |
| PJSUA `max_calls` (default 4, `endpoint.rs:326`) | process-wide | — | — | Set to `PJSUA_MAX_CALLS`, validated against lines × 4 (D7). |
| `ControlMessage::call_id()` (`vowifi/control.rs:270-295`) | logging, routing | — | — | `PhoneHold` added to the call-scoped arm (exhaustive match, compile-checked). |
| `OutboundAttemptOutcome` (`control/protocol.rs:631-641`) | metrics label mapping, history | — | — | `RefusedAllLinesBusy` with its own label at every match site. |

**Implicit contracts**:

- Agent B treats a pre-`CallAttempting` refusal as "try the next line", and Agent A's refusal reason is exactly `busy` (`mod.rs:3360`). Kept verbatim. FR-014 matches `reason == "busy"`, never a substring of other text.
- `decline_busy` (`mod.rs:3634`) is the one way a busy line declines: it records the decline for its ACK and reports `BridgeSetupFailed`. Kept as the single path for the third call too.
- The inbound `200 OK` and `180` header sets (`uas_answer_headers`, `inbound.rs:140`) must not drift. The waiting call's `180` adds `Alert-Info` through a sibling builder and never edits the shared set (#85 lesson).
- Classifiers that match text (`grep -rn 'contains(\|starts_with(' src/ims src/vowifi`, non-test): `ims/mod.rs:257` (`"timed out waiting for a sip response"`, registration error mapping) and `registration_refresh.rs:826` (`"Timer F"`). The hold transaction's timeout is logged as `hold re-INVITE got no final response (Timer B)`, and it never becomes a `BridgeError` that reaches either classifier. Do not reuse either phrase.

### Concurrency and ownership map

| Resource | Owner | Clones | Released on success / error / cancel / shutdown |
|---|---|---|---|
| Second call's `ActiveCall` (control `TcpStream`, `ctrl_rx` reader thread, relay threads via `stop`) | `LineCalls` in `LoopState` | control reader thread holds a clone of the stream (as today) | the same teardown functions as today (`hangup_carrier`, `handle_bye`, `report_answered_call_ended`), called per call. FR-017 paths call `take_all()` and tear each down. |
| Hold transaction | its call's `PhoneHoldState` | none (built from the dialog when sent) | dropped with the call. A `2xx` arriving after the call ended is ACKed best-effort and logged (it matches no call). |
| Agent B per-connection thread | the scope in `run_line_listener` | `&Endpoint`, `&Account`, `&Mutex` borrows | ends when its call ends, exactly as `handle_connection` returns today. The scope never exits in normal operation (unchanged). |
| Agent B per-dial-out thread | the scope in `run_outbound_listener` | same | `unpair_call` + `hangup` on both legs, as `service_active_outbound_call` does today. |
| Veth listener socket for call 2 | the listener thread, as today | — | dropped after the INVITE or at the deadline. Never alive across both setups, because only one setup runs at a time (FR-020). |
| Guards: `RingLoop` (formerly `RingRefresh`) sets `ringing` and resets it on `Drop` | the ring wait | — | `Drop` runs on every exit path, including `?` (unchanged pattern). |

### Where else does this logic run?

- **Parked waits**: `await_pbx_answer`, `await_offerless_ack`. Both call `RingService::serve`/`tick`, the loop's own functions (D2). No copy of any handler.
- **Origination in flight**: non-blocking already. The admission rule refuses a second setup.
- **Registration switch** (`activate_swap`): iterates all calls (D14).
- **Rejection, deregistration and attachment loss**: `end_calls_on_rejection` (`mod.rs:4147`) and `handle_attachment_loss` end every call (FR-017).
- **Shutdown**: `dispatch_loop` returning `Err` leaves calls to the existing process-exit path. `session.unregister()` runs as today. No new thread outlives the process.
- **UDP and TCP Gm**: the re-INVITE uses the dialog's `use_tcp` exactly as `UPDATE`/`BYE` do.
- **Other lines**: each line has its own Agent A. Agent B's shared `call_placement_lock` keeps serialising `set_identity` + `Call::make` across all threads.
- **VoLTE host-side bridge** (`volte/carrier_agent.rs`): runs the same Agent A code. The new settings are resolved for it from `[volte]` and `[[volte.line]]`.

### The parked waits and the loop's arms (T019 audit)

While a waiting call rings, the loop is parked in `await_pbx_answer` (and, for an offerless INVITE, `await_offerless_ack`) and the first call must stay fully served (D2).

`await_pbx_answer` (`inbound.rs`):

| Branch | Today | Under call waiting |
|---|---|---|
| Response, `RingService::answer` takes it | registration refresh answers | unchanged; `answer` also falls through to `handle_carrier_response` (hold re-INVITE answers, session-timer `UPDATE` answers, SUBSCRIBE, keepalive) |
| Response not taken | held, put back on the queue when the wait ends | unchanged |
| `CANCEL` of the ringing call | `200` + `487`, `Abandoned` | unchanged |
| Retransmitted INVITE of the ringing call (same Call-ID and CSeq) | `180` resent | `180` resent **with** `Alert-Info` when the call was admitted `AcceptWaiting` |
| A new INVITE (other Call-ID) | `decline_second_call` → `486` | admission rule; the line is always full while a waiting call rings, so `486` through `RingService::decline_busy` |
| Any other request | logged `ignoring inbound request received while ringing`, dropped | `RingService::serve` → `dispatch_request`: the first call's `BYE`, re-INVITE, `UPDATE`, `ACK`, `CANCEL`, plus `NOTIFY`, `MESSAGE`, `OPTIONS` |
| `tick` | `drive_registration_refresh` | also `service_calls`: the first call's PBX hangup, `PhoneHold`, attachment watch, session timer, refresh-ACK bound, hold driver |
| Control: `CallAnswered` / `BridgeFailed` / `ForwardMedia` / `ForwardCancel` / other / timeout / disconnected | as today | unchanged (they are the ringing call's own connection) |
| Ring timeout | `480`, `Abandoned` | unchanged |

`await_offerless_ack` (`inbound.rs`):

| Branch | Today | Under call waiting |
|---|---|---|
| `ACK` of this dialog | answer taken | unchanged |
| `BYE` of this dialog before its `ACK` | `200`, `CallerBye` | unchanged |
| A new INVITE | `486` | admission rule, `486` |
| Any other request | ignored | `serve` → `dispatch_request` |
| Timeout | `TimedOut` | unchanged |

`dispatch_loop` arms (`mod.rs`): every request arm is now `dispatch_request` (T024), so the waits and the loop serve requests through the same function. The response arm (`handle_registration_answer`, then `handle_carrier_response`) is what `RingService::answer` calls too. The timeout arm (`on_idle_tick`) is not run by the waits: idle work (keepalive, renewal while idle) is deferred while any call or setup is in progress, as it already was while a lone call rang. A nested INVITE inside a wait never reaches `handle_inbound_invite`, so the waits never nest.

### Agent B's outbound answers (T055 audit)

Every status Agent B answers a dial-out with, and the outcome it reports (`vowifi::serve_dial_out`, formerly the body of `run_outbound_listener`):

| Site | Answer | `OutboundAttemptOutcome` |
|---|---|---|
| A dial-out arriving while a call is up (the old `active` check) | was `503` | was `RefusedNoIdleLine` — **removed** (D11): each dial-out has its own thread |
| Untrusted source | `403` | `RefusedInvalidDestination` (not recorded as a call) |
| No destination | `400` | `RefusedInvalidDestination` |
| Invalid destination | `484` | `RefusedInvalidDestination` |
| Placed, veth leg failed to bridge | `503` | `RefusedNetworkFailure` (kept) |
| Placed | (the call) | `Placed` |
| Caller abandoned mid-attempt | none | `CallerAbandoned` |
| Carrier refused after commitment | carrier's code | `outbound_outcome_for_committed_failure` |
| Every line refused exactly `busy`, both passes | `486` | **`RefusedAllLinesBusy`** (new) |
| No line for any other reason | `503` | `RefusedNoIdleLine` (now meaning none registered or reachable) |
| Thread could not be spawned | `503` | `RefusedNoIdleLine` |

Label mapping sites (`grep -rn 'OutboundAttemptOutcome::\|OutboundOutcome::' src`): `control::protocol::OutboundAttemptOutcome::as_str` and `history_status`, the CS mirror `sip::outbound::OutboundOutcome::as_label` (kept in lockstep), the metric ingest (through `as_str`), and the docs' outcome lists (`docs/observability.md`, `docs/operations.md`, `metrics::OUTBOUND_ATTEMPTS_TOTAL`'s doc comment). Each now has `refused_all_lines_busy`.

### Transactions open on a call's dialog (T033 audit)

Every place an INVITE or UPDATE transaction opens or closes on a connected call's dialog, which the hold driver's "nothing open" check (data-model.md) must read:

| Transaction | Opens | Closes | What the hold driver reads |
|---|---|---|---|
| Carrier re-INVITE (server) | `answer_reinvite` answers it synchronously, in the same pass (`mod.rs`), so an unanswered one never lasts across passes | — | nothing: it cannot be pending when the driver runs |
| Carrier re-INVITE's `ACK` | `EstablishedMedia::await_ack` (`reinvite.rs:493`), after a `200 OK` | `take_ack` (`reinvite.rs:511`, via `take_refresh_answer` from `handle_ack`), or `handle_refresh_ack_timeout` ending the call after `REFRESH_ACK_TIMEOUT` | `EstablishedMedia::awaiting_ack()` (new accessor): wait while it is set (RFC 3261 §14.1) |
| Carrier `UPDATE` (server) | `handle_carrier_update`, answered synchronously | — | nothing |
| Our session-timer `UPDATE` (client) | `SessionRefreshState::on_sent` (`session_refresh.rs:289`, from `handle_session_refresh`) | `on_response` (`:325`) on a final response; `Failed` on a send error; `Overdue` ends the call | `SessionRefreshState::is_awaiting_any()` (new): wait while an `UPDATE` is open |
| Outbound INVITE (origination) | `begin_origination` | `tick_pending_origination` / `on_carrier_response`, before the call joins `LineCalls` | nothing: a call in `LineCalls` has no origination transaction left |
| Our hold re-INVITE (new) | `hold::drive_holds` | `on_hold_response` (final response) or Timer B (32 s) | its own `in_flight` |

A carrier re-INVITE arriving while our hold re-INVITE is open is answered `491` (RFC 3261 §14.2) in `answer_reinvite`.

### Situations checklist

| Situation | Answer |
|---|---|
| idle | unchanged (`Accept`) |
| in a call | second INVITE → `AcceptWaiting` (setting on) or `486` |
| ringing (inbound setup) | any new INVITE → `486`; the answered call is fully served through `serve`/`tick` |
| origination pending | new INVITE → `486`; new `PlaceCall` → `busy` |
| UDP and TCP | unchanged transport rules; re-INVITE as for `UPDATE` |
| error and rollback | a failed hold leaves the carrier leg as it was, keeps local suppression, logs |
| cancel | waiting call `CANCEL` → `487`/`200` as for a lone call; first call untouched |
| shutdown | as today |
| limits | `MAX_CALLS_PER_LINE = 2`, checked in one rule at admission; `grep -rn 'MAX_' src/ims src/vowifi` shows no existing call limit to reuse |
| blocks the loop | only the ring wait, as today (≤ 50 s), now serving the other call meanwhile; hold re-INVITE is non-blocking |
| docs and release notes | `docs/vowifi-bridge.md` (call waiting, hold), `config.toml.example`, `RELEASE_NOTES.md` under the versioned heading with only the summary bolded |

## Project Structure

### Documentation (this feature)

```text
specs/166-ims-call-waiting/
├── plan.md
├── research.md
├── data-model.md
├── quickstart.md
├── contracts/
│   ├── control-protocol.md
│   └── sip-behaviour.md
├── checklists/requirements.md
└── tasks.md
```

### Source Code

```text
gsm-sip-bridge/src/
├── ims/
│   ├── lifecycle.rs              # Admission::for_line, LineOccupancy, CallSlot capacity
│   ├── carrier_leg.rs            # phone_direction in CarrierLegState, may_send
│   ├── observability.rs          # live-call list keyed by Call-ID, held flag
│   ├── sdp.rs                    # build_reanswer narrowed by phone direction; hold re-offer
│   ├── sip_client.rs             # 180 with extra headers; in-dialog re-INVITE and ACK builders
│   └── agent/
│       ├── mod.rs                # LineCalls, dispatch_request, service_calls, admission at sites
│       ├── call.rs               # ActiveCall.watch/phone_hold, DialogInfo::build_reinvite_for/build_ack_for
│       ├── inbound.rs            # RingService widened, waiting-call 180, admission in waits
│       ├── hold.rs               # NEW: PhoneHoldState, re-INVITE transaction
│       ├── reinvite.rs           # 491 while ours is open; narrowed answer
│       ├── registration_refresh.rs # RingLoop, swap rewrites every call
│       └── veth.rs               # initial-INVITE-only listener
├── vowifi/
│   ├── control.rs                # PhoneHold, PlaceCall.allow_waiting
│   └── mod.rs                    # threads per connection / dial-out, PhoneHold polling, 486 vs 503
├── control/protocol.rs           # RefusedAllLinesBusy, ActiveCallInfoWire.held
├── config/{raw,build,mod}.rs     # call_waiting, propagate_hold (+ volte inherit, per line)
├── vowifi/discovery.rs, volte/discovery.rs, volte/carrier_agent.rs  # per-line resolution, manifest
└── webui/assets/app.js           # show held
pjsua-safe/src/endpoint.rs        # max_calls; Call::remote_direction
```

**Structure Decision**: existing single workspace. No new crates or modules except `ims/agent/hold.rs`.

## Complexity Tracking

None. The Constitution Check passes without exceptions.
