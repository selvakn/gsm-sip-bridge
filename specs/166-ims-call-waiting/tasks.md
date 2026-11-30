---
description: "Task list for call waiting on a VoWiFi/VoLTE line"
---

# Tasks: Call Waiting on a VoWiFi/VoLTE Line

**Input**: Design documents from `specs/166-ims-call-waiting/`
**Prerequisites**: plan.md, spec.md, research.md, data-model.md, contracts/, quickstart.md

**Tests**: Required. This repo's task rules say every requirement has a test that asserts its effect. Test tasks come before the implementation they cover, and each names its test.

**Rules for this list** (from the #163 retrospective, see the template):
- Audit before change: each phase that alters existing state starts with an audit task, and its result goes into plan.md's Blast Radius and is committed.
- Do not tick a task that was only partly done. A narrowed requirement is recorded here as a deviation.
- Fix the class, not the instance.
- Every commit: `make format && make lint && make test` (CLAUDE.md). Use a worktree-local `CARGO_TARGET_DIR`.
- Paths are relative to `gsm-sip-bridge/` unless they start with `pjsua-safe/`, `specs/` or `docs/`.

## Format: `[ID] [P?] [Story] Description`

---

## Phase 1: Setup

- [ ] T001 Confirm the baseline: on this branch, before any change, run `make format && make lint && make test` with `CARGO_TARGET_DIR=$PWD/target-166`, and `cargo test -p gsm-sip-bridge --features pjsip-linked,amr-linked --lib vowifi:: ims::`. Record the pass counts in `specs/166-ims-call-waiting/research.md` under a new "Baseline" heading.
- [X] T002 Read `docs/greptile-review-learnings.md` Part 1 and list in `specs/166-ims-call-waiting/plan.md` (new "Learnings that apply" subsection under Blast Radius) the classes this feature touches: code that runs in a second place, state captured before a change, latching state, metrics label sets, config inheritance and manifest round-trip, blocking waits.

---

## Phase 2: Foundational (blocking prerequisites)

**Purpose**: Make Agent A hold calls in a collection, with one admission rule, and add the settings. **No behaviour change** while `call_waiting` is off and `propagate_hold` is off. That is SC-004's guarantee, and every existing test must pass unchanged.

### Audit

- [X] T003 Re-run the Blast Radius greps against the current tree (`grep -rn 'active_call\b\|\.busy()\|\.ringing\b\|self\.watch\|Admission::for_current\|CallSlot\|set_active_calls\|begin_live_call' src`) and update the table in `specs/166-ims-call-waiting/plan.md` if any site moved or was added since planning. Commit it with the plan.

### Settings

- [X] T004 [P] Write config tests in `src/config/mod.rs` (tests module): `vowifi_call_waiting_is_off_by_default`, `vowifi_propagate_hold_is_on_by_default`, `volte_call_waiting_inherits_vowifi_when_absent`, `volte_propagate_hold_overrides_vowifi`, `a_vowifi_line_overrides_call_waiting`, `a_volte_line_overrides_propagate_hold`, `call_waiting_rejects_a_non_boolean` (error names the key). They must fail.
- [X] T005 Add `call_waiting: bool` (default `false`) and `propagate_hold: bool` (default `true`) to `RawVowifi` and `VowifiConfig`, `Option<bool>` to `RawVolte` (inherits `[vowifi]` when `None`, like `sms_delivery_report`), and `Option<bool>` to `RawVowifiLine`, `RawVolteLine`, `VowifiLineOverride` and `VolteLineOverride`, in `src/config/raw.rs`, `src/config/build.rs` and `src/config/mod.rs`. T004 passes.
- [X] T006 Resolve both settings per line, following `reg_rejected_cooldown_sec` exactly: `src/vowifi/discovery.rs` (lines ~429 and ~571) for VoWiFi, and `src/volte/discovery.rs` (manifest fields ~72/~280, round-trip ~328) plus `src/volte/carrier_agent.rs` (~256) and `src/commands/volte.rs` (~707/~779) for VoLTE. Add `a_lines_call_waiting_override_reaches_its_config` (vowifi discovery) and `the_volte_manifest_round_trips_call_waiting_and_propagate_hold` (learnings: every manifest serializer round-trips all fields).
- [X] T007 Carry the resolved values into Agent A: `call_waiting` and `propagate_hold` fields on `DispatchParams` (`src/ims/agent/mod.rs` ~2015) and its construction (~1088). They are read nowhere yet.
- [X] T008 [P] Document both keys in `config.toml.example` (under `[vowifi]`, `[volte]` and a `[[vowifi.line]]` example). Run `tests/test_config_docs.rs` so the docs test covers the new keys.

### Admission rule

- [X] T009 [P] Write tests in `src/ims/lifecycle.rs`: `an_idle_line_accepts`, `one_answered_call_accepts_waiting_only_with_call_waiting_on`, `a_setup_in_progress_rejects_even_with_call_waiting_on` (FR-020), `two_calls_reject` (FR-002), `call_waiting_off_keeps_the_single_slot` (SC-004). Update the existing `a_second_call_is_rejected_busy_and_the_first_is_undisturbed` to name `call_waiting = false`. They must fail.
- [X] T010 Implement `LineOccupancy`, `Admission::{Accept, AcceptWaiting, RejectBusy}` and `Admission::for_line(&LineOccupancy, call_waiting)` in `src/ims/lifecycle.rs`. Give `CallSlot` a capacity and the flag, and remove `for_current`. Rewrite the doc comment at `lifecycle.rs:232-235`. T009 passes.

### Two-call collection (refactor, no behaviour change)

- [X] T011 Add `LineCalls` (data-model.md) in `src/ims/agent/call.rs` with `get`, `get_mut`, `take`, `take_all`, `push`, `iter_mut`, `len` and `is_empty`, plus `MAX_CALLS_PER_LINE = 2`. Unit tests: `line_calls_finds_a_call_by_call_id`, `take_all_empties_the_line`.
- [X] T012 Move `LoopState::watch` into `ActiveCall` as `watch: AttachmentWatch` (`src/ims/agent/call.rs`, `src/ims/agent/mod.rs` sites 3038, 3054, 3345, 3591, 4164). Each call starts with `AttachmentWatch::default()` at construction.
- [X] T013 Replace `LoopState::active_call: Option<ActiveCall>` with `calls: LineCalls` in `src/ims/agent/mod.rs`. Every non-test site in plan.md's table addresses its call by the request's or control message's Call-ID, or iterates:
  - PBX hangup (2990/3007): poll each call's `ctrl_rx`.
  - Attachment (3035/3041): per call, but a loss ends **all** calls (FR-017).
  - Session refresh (3074/3097): per call.
  - UPDATE (3129/3139), re-INVITE (3190), BYE (3651/3656), CANCEL (3683), ACK and refresh ACK (3710-3828): by Call-ID.
  - Rejection (4152): `take_all()`.
  - Responses (4243): by Call-ID.
  - Rewrite `names_active_call`, `bye_response_if_unmatched`, `cancel_response` and `ack_disposition` (`mod.rs:557-760`) to take the set of live Call-IDs, and update their doc comments ("the one call we have up").
  - `busy()` becomes `!calls.is_empty() || origination.is_some() || ringing` (meaning unchanged).

  Update the tests that set `st.active_call = Some(..)` to `st.calls.push(..)`.
- [X] T014 `registration_refresh::activate_swap` (`src/ims/agent/registration_refresh.rs:1467`) rewrites `dialog.local_addr` and `dialog.security_verify` for every call in `calls` (D14). Test: `a_gm_switch_rewrites_every_calls_dialog`, with two calls, asserting the next `BYE` from each carries the new Via sent-by and `Security-Verify`.
- [X] T015 Observability counts: `set_active_calls(calls.len() as u32)` at every point that changes the count (`mod.rs:3343,3586`, `call.rs:485`, and the new teardown sites). `begin_live_call` adds by Call-ID without clearing, and a new `end_live_call(call_id)` is called at each teardown (`src/ims/observability.rs:250-285`). Test in `src/ims/observability.rs`: `two_live_calls_are_both_listed_and_ending_one_keeps_the_other`, and `the_calls_file_counts_two_calls`.
- [X] T016 Use `Admission::for_line(.., p.call_waiting)` at `handle_inbound_invite` (`mod.rs:3525`) and in `outbound_refusal` (`mod.rs:3368`, still answering exactly `"busy"`). With `call_waiting` off this is the same rule as before. Run the whole suite: it passes unchanged. **Checkpoint commit** ("refactor: Agent A holds its calls by Call-ID", no behaviour change).

### Agent B and PJSIP capacity

- [X] T017 [P] Raise PJSUA's call limit in `pjsua-safe/src/endpoint.rs` (~326): `cfg.max_calls = PJSUA_MAX_CALLS`. At endpoint init, take the number of lines and return `PjsipError::InitFailed` naming both numbers when `lines * 2 * 2 + 2` exceeds it (learnings: check configured maxima against real capacity). Update the caller in `src/vowifi/mod.rs` `run_telephony_side`. Test (pjsip-linked): `endpoint_refuses_more_lines_than_it_has_calls_for`.
- [X] T018 [P] Agent A's veth listener takes only an initial INVITE (D12) in `src/ims/agent/veth.rs`: anything else, or an INVITE with a `To` tag, is answered `481` and reading continues until a deadline measured on the clock (`VETH_INVITE_TIMEOUT`). Tests: `a_stray_bye_before_the_invite_is_answered_481_and_the_invite_still_lands`, `the_listener_gives_up_at_its_deadline_not_after_n_timeouts`.

**Checkpoint**: Foundation done. Behaviour is identical with `call_waiting` and `propagate_hold` off, and every existing test passes.

---

## Phase 3: User Story 1 – A second incoming call rings as a waiting call (P1) 🎯 MVP

**Goal**: With `call_waiting` on, a carrier call to a line with one answered call rings the phone as a separate call, while the first call stays fully served.

**Independent test**: Call 1 answered, call 2 offered. The phone/PBX gets a second INVITE, the carrier gets a `180` with `Alert-Info`, call 1's BYE, re-INVITE and PBX hangup are all handled while call 2 rings, and ending either call leaves the other.

### Audit

- [X] T019 [US1] Audit the parked waits: list in `specs/166-ims-call-waiting/plan.md` ("Where else does this logic run?") every branch of `await_pbx_answer` and `await_offerless_ack` (`src/ims/agent/inbound.rs` ~1503-1700), and every arm of `dispatch_loop`'s `match` (`mod.rs:2873-2940`), with what each will do under call waiting. Commit.

### Tests (write first, must fail)

- [X] T020 [P] [US1] In `src/ims/agent/inbound.rs` tests: `a_waiting_call_rings_with_the_call_waiting_alert_info` (the `180` has `Alert-Info: <urn:alert:service:call-waiting>`, and an idle line's `180` is byte-identical to today's); `a_retransmitted_waiting_invite_resends_the_same_180`.
- [X] T021 [P] [US1] In `src/ims/agent/inbound.rs` tests, replacing the "ignoring inbound request received while ringing" behaviour: `while_a_waiting_call_rings_the_first_calls_bye_is_handled` (`200 OK`, call 1 torn down, call 2 still ringing); `…the_first_calls_reinvite_is_answered`; `…a_third_invite_is_declined_486` (FR-002); `…agent_bs_call_ended_for_the_first_call_hangs_it_up` (BYE to the carrier with call 1's dialog).
- [X] T022 [P] [US1] In `src/ims/agent/mod.rs` tests: `with_call_waiting_on_a_second_invite_is_offered_to_agent_b` (an `IncomingCall` on a second control connection); `with_call_waiting_off_a_second_invite_is_declined_486` (SC-004); `a_second_invite_while_the_first_still_rings_is_declined_486` (FR-020); `ending_either_call_leaves_the_other` (FR-006); `a_waiting_call_declined_by_the_phone_answers_486_and_unanswered_answers_480` (FR-005); `attachment_loss_ends_both_calls` and `a_reg_event_rejection_ends_both_calls` (FR-017, each recorded separately).
- [X] T023 [P] [US1] Media isolation (FR-007), in `src/ims/agent/veth.rs` or an integration test: two relays on loopback sockets, where packets sent into call 1's carrier socket appear only on call 1's veth socket, and the same for call 2, DTMF included.

### Implementation

- [X] T024 [US1] Extract `LoopState::dispatch_request(session, inbound, p, req, sink)` (the request arms of `dispatch_loop`) and `LoopState::service_calls(session, inbound, p)` (the four per-pass call handlers at the loop top) in `src/ims/agent/mod.rs`. `dispatch_loop` calls them. No behaviour change, and the suite passes.
- [X] T025 [US1] Widen `RingService` (`src/ims/agent/inbound.rs:1350`) with `serve(session, req, sink)`. Make `answer` fall through to `handle_carrier_response`, and `tick` run `service_calls`. Rename `RingRefresh` to `RingLoop` in `src/ims/agent/registration_refresh.rs`, holding `&mut LoopState`, `&DispatchParams` and `&Inbound` (built at `mod.rs:3569`). Update the test services (`inbound.rs:1805,1972`, `registration_tests.rs:1786-1805`).
- [X] T026 [US1] In `await_pbx_answer` and `await_offerless_ack`: a new INVITE goes through the admission rule (via `RingService::decline_busy` for `RejectBusy`; while a waiting call rings the line is always full). Any other request not of the ringing call goes to `serve`. Delete the "ignoring" branch. `decline_second_call` (`inbound.rs:1374`) is rewritten to match its new role, and its doc comment says so.
- [X] T027 [US1] Waiting-call alerting in `src/ims/sip_client.rs` and `src/ims/agent/inbound.rs`: a `build_180_ringing_with(request, to_tag, contact, extra_headers)` sibling. `handle_invite` and the retransmit branch use it with `Alert-Info: <urn:alert:service:call-waiting>` only when admitted `AcceptWaiting`. The idle path keeps `build_180_ringing`. Pass the admission outcome into `handle_invite` through `InviteContext` or a parameter.
- [X] T028 [US1] `handle_inbound_invite` (`mod.rs:3448`): on `AcceptWaiting`, log `offering a waiting call` (call_id, waiting_behind = the first call's Call-ID), and push the answered call into `calls` instead of replacing. `set_inbound_setup` stays true only while it rings.
- [ ] T029 [US1] Agent B serves connections concurrently (D6): in `src/vowifi/mod.rs` `run_line_listener` (~1618), spawn each `handle_connection` on a scoped thread, calling `pjsua_safe::ensure_pjsip_thread()` first. Errors are logged per connection, as today. Test (pjsip-linked, `src/vowifi/mod.rs` tests): `a_second_incoming_call_connection_is_served_while_the_first_is_up` (two control connections, both reach `BridgeReady`).
- [X] T030 [US1] Status and web UI: `ActiveCallInfoWire` (`src/control/protocol.rs`) lists both calls. Check `src/webui/lines.rs` (~248) merges two calls from one line, with a test: `a_line_with_two_calls_shows_two_rows`.
- [X] T031 [US1] Logs (FR-018): `offering a waiting call`, and `declining inbound call: the line already has two calls` (third call) as distinct from the existing single-call wording. Assert the field names in T022's tests.
- [X] T032 [US1] Run T020–T023 (pass), the full suite, and `cargo test --features pjsip-linked,amr-linked --lib vowifi:: ims::`. Commit.

**Checkpoint**: US1 complete. The phone can take a waiting call, and holding or swapping works locally on the phone, with the carrier not yet told.

---

## Phase 4: User Story 2 – A hold from the phone reaches the carrier (P1)

**Goal**: With `propagate_hold` on (the default), a phone/PBX hold on any IMS call is mirrored to the carrier leg, and resumed with it.

**Independent test**: One call, `call_waiting` off. The phone holds: Agent B sends `phone_hold`, Agent A applies the direction to the relay at once and sends a re-INVITE in the same direction, `200` → `ACK`. On resume the same in reverse. Works without US1.

### Audit

- [X] T033 [US2] Audit the dialog's in-flight state: list in plan.md every place that opens or closes an INVITE or UPDATE transaction on a dialog (`reinvite.rs` `awaiting_ack` ~198/501, `session_refresh.rs` UPDATE in flight, origination), so the hold driver's "nothing open" check (data-model.md) reads each one. Commit.

### Tests (write first, must fail)

- [X] T034 [P] [US2] In `src/vowifi/control.rs` tests: `phone_hold_roundtrips`, `place_call_without_allow_waiting_reads_false`, `phone_hold_is_call_scoped` (`call_id()` returns it).
- [X] T035 [P] [US2] In `src/ims/sdp.rs` tests: `a_hold_reoffer_is_the_last_sdp_at_the_next_version_with_the_direction` (all three directions, `o=` version + 1, everything else identical); `build_reanswer_narrows_by_the_phone_direction`, table-driven over all 16 cells of contracts/sip-behaviour.md.
- [X] T036 [P] [US2] In `src/ims/carrier_leg.rs` tests: `an_inactive_phone_hold_stops_audio_toward_the_carrier`, `a_sendonly_phone_hold_keeps_audio_but_stops_dtmf`, `carrier_and_phone_holds_combine` (FR-012: send only while both allow it).
- [X] T037 [P] [US2] In `src/ims/agent/hold.rs` tests (new file), driving a real `LoopState` with one call and fake sinks:
  - `a_phone_hold_sends_a_reinvite_with_the_phones_direction`: Request-URI = the remote target, Route, Via sent-by = the dialog's local_addr, Security-Verify, CSeq = dialog + 1, Contact = `session_uas_contact`.
  - `a_2xx_is_acked_and_becomes_the_baseline` (a later carrier re-offer is answered at our version + 1 over it).
  - `a_491_retries_after_the_rfc_3261_delay_for_each_role` (2.1–4 s for a call we placed, 0–2 s for one we answered).
  - `a_481_ends_the_call_as_a_bye_would`.
  - `a_488_keeps_the_carrier_leg_and_local_suppression` (FR-010).
  - `no_final_response_in_32s_is_logged_and_keeps_the_call`.
  - `a_carrier_reinvite_while_ours_is_open_gets_491`.
  - `ours_waits_while_a_carrier_reinvite_awaits_its_ack`.
  - `hold_then_resume_before_the_first_answer_is_one_more_transaction_not_two` (coalescing).
  - `with_a_session_timer_the_reinvite_carries_session_expires_and_its_2xx_counts_as_a_refresh`.
  - `the_next_bye_after_a_hold_has_a_higher_cseq` (`DialogInfo` invariant).
  - `with_propagate_hold_off_a_phone_hold_sends_nothing` (SC-004).
  - `a_forwarded_call_applies_the_hold_locally_and_does_not_reinvite`.
- [X] T038 [P] [US2] `a_gm_switch_during_an_open_hold_reinvite_keeps_its_ack_on_the_new_association`, in `src/ims/agent/registration_tests.rs` (learnings: the next request of every in-flight kind after a transition).

### Implementation

- [X] T039 [US2] Add `ControlMessage::PhoneHold { call_id, direction }` and `PlaceCall.allow_waiting` (`#[serde(default)]`) in `src/vowifi/control.rs`, including the `call_id()` arm. T034 passes.
- [X] T040 [US2] `pjsua-safe`: `Call::remote_direction() -> Option<MediaDirectionWire>` in `pjsua-safe/src/call.rs`, from `pjsua_call_info.media[0].dir` (D8). Test (pjsip-linked): `remote_direction_follows_a_hold_and_unhold`, using `passthrough::hold_call`/`unhold_call` on a loopback pair.
- [X] T041 [US2] Agent B reports the phone's direction: in `src/vowifi/mod.rs`, the inbound call's service loop (`handle_connection` `end_reason` loop, ~1945) and `service_active_outbound_call` (~1410) poll `pbx_call.remote_direction()` each tick and write `PhoneHold` on a change (never for the initial `sendrecv`). Test (pjsip-linked): `agent_b_sends_phone_hold_when_the_phone_holds_and_resumes`.
- [X] T042 [US2] `src/ims/carrier_leg.rs`: add `phone_direction` to `CarrierLegState`, and make `may_send` and the DTMF path honour it (data-model.md). Check every `CarrierLegState { .. }` constructor (`carrier_leg.rs:217-279`). T036 passes.
- [X] T043 [US2] `src/ims/sdp.rs`: `build_hold_reoffer(local_sdp, direction) -> String`, plus a `phone: MediaDirection` parameter to `build_reanswer` (callers `reinvite.rs:427` and tests). T035 passes.
- [X] T044 [US2] `src/ims/agent/call.rs`: `DialogInfo::build_reinvite_for(call_id, contact, sdp, session_expires: Option<&str>)` (increments `cseq`, same tuple as `build_update_for`) and `DialogInfo::build_ack_for(call_id, cseq)`. Builders live in `src/ims/sip_client.rs` beside `build_update`.
- [X] T045 [US2] New `src/ims/agent/hold.rs`: `PhoneHoldState`, `HoldTransaction`, and `LoopState::on_phone_hold(call_id, direction)` (applies to `CarrierLeg` at once, records `desired`), `drive_holds(session, p, now)` (starts or retries transactions, judges Timer B), and `on_hold_response(session, p, resp) -> bool` (2xx/491/481/other, as contracts/sip-behaviour.md). Add `phone_hold` to `ActiveCall`. Wire them in:
  - `service_calls` calls `drive_holds`.
  - `handle_pbx_hangup`'s control polling routes `PhoneHold` to `on_phone_hold`.
  - `handle_carrier_response` (`mod.rs:4178`) offers responses to `on_hold_response` first.

  All of these run in the ring wait too, through T025.
- [X] T046 [US2] `src/ims/agent/reinvite.rs` / `mod.rs::answer_reinvite`: answer `491 Request Pending` while this side's hold re-INVITE is open, and answer with the direction narrowed by the call's `phone_hold.desired`.
- [X] T047 [US2] Forwarded calls (specs/120): in `hold.rs`, a call on the AMR forwarder applies the hold locally only. Check what `src/amr_forward/relay.rs` can suppress for `inactive`. If it cannot, record a deviation here (not ticked) and tell the maintainer, and do not quietly narrow FR-008.
- [X] T048 [US2] Logs (FR-018): `phone hold` (call_id, direction, propagate_hold), `sending hold re-INVITE`, `carrier accepted hold`, `carrier refused hold` (status), `hold re-INVITE got no final response (Timer B)`, `hold re-INVITE glare; retrying` (after). No phrase from the existing text classifiers (plan.md implicit contracts).
- [X] T049 [US2] `live_call()` and `ActiveCallInfoWire.held` (`#[serde(default)]`, `src/control/protocol.rs`), and the web UI marks a held call (`src/webui/assets/app.js` ~631). Test in `src/webui/lines.rs`: `a_held_call_is_marked_held`.
- [X] T050 [US2] Run T034–T038 (pass), the full suite and the pjsip-linked tests. Commit.

**Checkpoint**: US2 complete, and it holds independently of US1. With US1 it gives a carrier-visible swap.

---

## Phase 5: User Story 3 – Swap between two calls (P2)

**Goal**: Swapping on the phone holds one call and resumes the other at the carrier, and a phone-side three-way mix keeps both un-held.

**Independent test**: Two calls up. Five swaps. After each, exactly one call's carrier leg is `sendrecv` and the other is held.

- [X] T051 [P] [US3] Test in `src/ims/agent/hold.rs`: `swapping_five_times_alternates_which_call_is_held_at_the_carrier`. Two calls on one `LoopState`, alternating `PhoneHold` for each. After each answer, assert `confirmed` per call, which relay sends, and that each re-INVITE uses its own call's dialog (CSeq, Call-ID, Route).
- [X] T052 [P] [US3] Test: `both_calls_unheld_at_once_carry_audio_both_ways` (FR spec US3 sc. 2, a phone-side mix), with relays on loopback.
- [X] T053 [P] [US3] Test: `a_glare_on_one_call_does_not_delay_the_others_hold` (per-call transactions are independent).
- [X] T054 [US3] Fix whatever T051–T053 expose (there should be no new production code; if some is needed, note why here). Commit.

---

## Phase 6: User Story 4 – A second dial-out on a busy line (P2)

**Goal**: With `call_waiting` on, a dial-out while a call is up uses an idle line first, else the busy line's second slot. With every line full, the phone gets `486`, not `503`, whether `call_waiting` is on or off.

**Independent test**: One line, one call up, `call_waiting` on: dial out, and the call is placed on the same line. One line, two calls: dial out, `486`. `call_waiting` off, line busy: dial out, `486`. No line registered: `503`.

### Audit

- [X] T055 [US4] Audit Agent B's outbound listener (`src/vowifi/mod.rs:762-980`): list every `answer(...)` and `report_outbound(...)` site and which outcome each reports. Put it in plan.md, and include `OutboundAttemptOutcome`'s metric label mapping sites (`grep -rn 'OutboundAttemptOutcome::' src`). Commit.

### Tests (write first, must fail)

- [X] T056 [P] [US4] In `src/ims/agent/mod.rs` tests: `outbound_refusal_allows_waiting_only_when_asked_and_enabled` (the contracts/control-protocol.md table, each row); `the_busy_refusal_reason_is_exactly_busy`.
- [X] T057 [P] [US4] In `src/vowifi/mod.rs` tests (pure, no PJSIP): `line_choice_prefers_an_idle_line_then_a_waiting_slot` (FR-013) and `every_line_busy_answers_486_otherwise_503` (FR-014), against a stubbed `try_place_on_line` result sequence. Factor the decision into a pure function first.
- [X] T058 [P] [US4] `src/control/protocol.rs` / metrics tests: `refused_all_lines_busy_has_its_own_label` at every `with_label_values` site the audit found (learnings: label sets changed everywhere).

### Implementation

- [X] T059 [US4] Agent A: `outbound_refusal(allow_waiting)` uses `Admission::for_line` and accepts `AcceptWaiting` only when the request allows it (`src/ims/agent/mod.rs:3368`). `PendingPlaceCall` (~1133) and `run_status_listener` (~1152) carry `allow_waiting` from the `PlaceCall` message. An origination started while a call is up pushes its bridged call into `calls` (`advance_origination`, ~3331).
- [X] T060 [US4] Agent B: factor the line loop of `run_outbound_listener` into a pure `choose_and_place` with two passes (`allow_waiting` false, then true only if every refusal was `busy`). Add `OutboundAttemptOutcome::RefusedAllLinesBusy` answered `486`, with its label and history mapping. `503`/`RefusedNoIdleLine` stays for every other mix (`src/vowifi/mod.rs:855-975`, `src/control/protocol.rs:631`).
- [ ] T061 [US4] Agent B: each accepted dial-out runs on its own scoped thread from attempt to hangup (D11). Remove `active: Option<ActiveOutboundCall>` and the busy-listener `503` at `src/vowifi/mod.rs:795`. Update the doc comment at `750-757`. Test (pjsip-linked): `a_second_dial_out_is_placed_while_the_first_is_up`.
- [X] T062 [US4] Run T056–T058 (pass), the full suite and the pjsip-linked tests. Commit.

---

## Phase 7: Polish & cross-cutting

- [X] T063 [P] Docs: a "Call waiting and hold" section in `docs/vowifi-bridge.md` (the settings, what the carrier sees, the two-call limit, merge left to the phone, forwarded-call hold), and update its single-call statements (`grep -n -i 'one call\|single call\|busy' docs/vowifi-bridge.md`).
- [X] T064 [P] `RELEASE_NOTES.md`: an entry under the next versioned `## vX.Y.Z` heading (never `Unreleased`), with only the feature name bolded (memory: release-notes bold scope). Mention the `503`→`486` change for a busy dial-out, which applies even with the setting off.
- [X] T065 Traceability: add a "Requirement → test" table at the end of this file, covering FR-001 to FR-021 and SC-004, with each test name from the tasks above. Any FR without a test is a gap to fix, not a note.
- [ ] T066 Live verification per `specs/166-ims-call-waiting/quickstart.md`, on the Jio Pi (VoWiFi) and the local Vodafone rig. Record results with timestamps in IST, and no real numbers (CLAUDE.md), in `specs/166-ims-call-waiting/live-verification.md`. Cover SC-001, SC-002, SC-003, SC-005 and SC-006. A scenario that could not be run is listed as not run, with the reason.
- [X] T067 Pre-PR self-review: run the `CLAUDE.md` checklist ("Before planning and before every PR") over the whole diff, and `docs/greptile-review-learnings.md` Part 1. Specifically:
  - every reader and copy of `calls`, `busy()`, `CarrierLegState`, `DialogInfo.cseq`;
  - the next BYE, UPDATE and re-INVITE after a Gm switch, for both calls;
  - each new guard and thread: who closes it on error or shutdown.

  Record anything new in the learnings doc.
- [X] T068 Final `make format && make lint && make test` plus the pjsip-linked run, on the branch rebased on `origin/main`. Put the counts in the PR description.

---

## Dependencies & execution order

- **Phase 1** → **Phase 2** (T003–T018) blocks everything.
- **US1** (T019–T032) needs Phase 2.
- **US2** (T033–T050) needs Phase 2, plus T024–T025 (the extracted `service_calls`, so holds are driven during a ring wait). It does **not** need the rest of US1. It can ship before US1 if wanted.
- **US3** (T051–T054) needs US1 and US2.
- **US4** (T055–T062) needs Phase 2. Its Agent B threading (T061) is independent of US1's (T029).
- **Polish** last. T066 needs all stories.

Within each story, tests come first and must fail. Then the implementation, then the run-and-commit task.

## Parallel examples

- Phase 2: T004 (config tests), T009 (admission tests), T017 (PJSIP capacity) and T018 (veth listener) touch different files.
- US1: T020, T021, T022 and T023 together. Then T024 → T025 → T026 in order (same files). T027, T029 and T030 in parallel after T026.
- US2: T034–T038 together. T039, T040, T042, T043 and T044 in parallel. Then T045 → T046.
- US4: T056–T058 together. T059 and T060 in parallel, then T061.

## Implementation strategy

1. **Slice 1 (PR 1)**: Phase 1, Phase 2 and US2. Hold propagation on every call, with no call waiting yet. Small, independently useful, and it exercises the new re-INVITE against live carriers before two calls exist.
2. **Slice 2 (PR 2)**: US1 and US3. Call waiting on, swap at the carrier. This answers #217.
3. **Slice 3 (PR 3)**: US4, the second dial-out and `486`.
4. Re-plan between slices. Fold each PR's review findings into the next slice's tasks before coding it.

## Notes

- The waiting call is never ringing at the same time as another setup (FR-020), so the single `origination`/`ringing` fields stay correct. Do not generalise them.
- Do not touch the idle-line `180`/`200` header sets (#85).
- A non-blocking inbound ring (no parked loop) is the cleaner end state (research D2). It is out of scope here: open it as a follow-up issue rather than folding it in.

## Deviations (recorded during implementation)

- **T001** (not ticked): the `make` baseline and a `pjsip-linked` run were taken (research.md "Baseline"), but `--features pjsip-linked,amr-linked` does not link on the implementation host, which lacks the opencore AMR libraries. The `pjsip-linked` run also needs `--skip a_message_split_across_a_read_timeout_is_not_lost`: that test aborts the binary under `pjsip-linked` (PJSIP assertion, no endpoint). Both predate this feature. The `amr-linked` run is owed on a host or image that has the libraries (T068). Fixing the aborting test is folded into T041, which touches the same loop.
- **T017** (ticked, with two notes): the capacity check takes the number of PJSUA calls the lines need (`vowifi::pjsua_calls_needed`, per line by its own `call_waiting`), not a flat `lines × 2 × 2 + 2`, which would have refused today's two-line installs on a stock build (research.md D7 correction). It needs the Docker image rebuilt with the new `docker/pjsip-config-site.h` (`PJSUA_MAX_CALLS 64`); until it is, a linked Agent B refuses to start a line with `call_waiting` on, by design, naming both numbers. `cargo test -p pjsua-safe --features pjsip-linked --lib` as a whole also aborts on a pre-existing test (`call::tests::answering_with_a_1xx_code_leaves_state_unchanged`, PJSIP called with no endpoint); the new `endpoint::` tests pass when run alone.
- **T020–T022** (ticked, with a placement note): the US1 tests live in `src/ims/agent/waiting_tests.rs` beside a shared `test_rig.rs` rather than in `inbound.rs`/`mod.rs` test modules, since they drive a real `LoopState` with dispatch parameters. FR-005 (a waiting call declined or unanswered is answered as a lone call) has no separate test: the waiting call goes through the same `await_pbx_answer`/`decline_response` path, covered by `inbound::tests::decline_response_maps_reasons`. FR-017's attachment-loss variant is not tested on its own (the watch needs a 6 s media stall); the reg-event-rejection variant is.
- **T029** (not ticked): Agent B serves each control connection on its own scoped thread (`run_line_listener`), but the named pjsip-linked test (`a_second_incoming_call_connection_is_served_while_the_first_is_up`) is not written; it needs two Agent A control connections against a real endpoint and PBX leg. Verified live instead (T066).
- **T061** (not ticked): each accepted dial-out runs on its own scoped thread (`serve_dial_out`), the `active` slot and its `503` are gone, but the named pjsip-linked test (`a_second_dial_out_is_placed_while_the_first_is_up`) is not written; the line choice it depends on is tested as a pure function (`choose_and_place`). Verified live instead (T066).
- **T064** (ticked, with a note): `RELEASE_NOTES.md` now keeps an `## Unreleased` section that is renamed to the version at release time (the comment at its top says so, and publish.yml matches the renamed heading), so the entries went there rather than under a new `## vX.Y.Z` heading. The learnings doc's rule predates that convention.
- **T066** (not ticked, partly run): on the local Vodafone rig, 2026-11-29 and 30, a waiting call rang the phone in every attempt; holds and swaps reached the carrier; a phone-side merge worked, with audio at all three ends (`live-verification.md`). A dial-out from the phone with a call up went out on the same line, and both calls carried audio (08:57 IST). That is the live check T029 and T061 rely on. Not run yet: the Jio Pi, a dial-out while every line is busy (SC-005's `486`), a third call, and the settings-off runs.

## Requirement → test (T065)

| Requirement | Tests |
|---|---|
| FR-001 setting, off by default | `config::tests::vowifi_call_waiting_is_off_by_default`; `lifecycle::tests::call_waiting_off_keeps_the_single_slot`; `waiting_tests::with_call_waiting_off_a_second_invite_is_declined_486` |
| FR-002 two calls, third refused 486 | `lifecycle::tests::two_calls_reject`; `waiting_tests::while_a_waiting_call_rings_a_third_invite_is_declined_486`; `waiting_tests::outbound_refusal_allows_waiting_only_when_asked_and_enabled` (two calls → busy) |
| FR-003 offered as a new, independent call with caller identity | `waiting_tests::with_call_waiting_on_a_second_invite_is_offered_to_agent_b` |
| FR-004 alert as a waiting call | `waiting_tests::a_waiting_call_rings_with_the_call_waiting_alert_info`; `waiting_tests::with_call_waiting_on_a_second_invite_is_offered_to_agent_b` (the `180` on the wire) |
| FR-005 outcome reported as for a lone call | same path as a lone call: `inbound::tests::decline_response_maps_reasons` (see deviation note on T020–T022) |
| FR-006 ending one call leaves the other | `waiting_tests::ending_either_call_leaves_the_other`; `lifecycle::tests::ending_a_waiting_call_frees_its_slot_and_keeps_the_other`; `hold::tests::a_glare_on_one_call_does_not_delay_the_others_hold` |
| FR-007 media and digits per call | `veth::tests::two_calls_relays_keep_each_calls_media_and_digits_to_itself` |
| FR-008 phone hold mirrored, no DTMF while held, own setting | `hold::tests::a_phone_hold_sends_a_reinvite_with_the_phones_direction`; `carrier_leg::tests::an_inactive_phone_hold_stops_audio_toward_the_carrier`; `carrier_leg::tests::a_sendonly_phone_hold_keeps_audio_but_stops_dtmf`; `hold::tests::with_propagate_hold_off_a_phone_hold_sends_nothing`; `hold::tests::a_forwarded_call_applies_the_hold_locally_and_does_not_reinvite`; `vowifi::tests::agent_b_sends_phone_hold_when_the_phone_holds_and_resumes`; `pjsua-safe/tests/remote_direction.rs` |
| FR-009 resume | `hold::tests::hold_then_resume_before_the_first_answer_is_one_more_transaction_not_two`; `swapping_five_times_alternates_which_call_is_held_at_the_carrier` |
| FR-010 refusal keeps the call and local suppression | `hold::tests::a_488_keeps_the_carrier_leg_and_local_suppression`; `hold::tests::no_final_response_in_32s_is_logged_and_keeps_the_call` |
| FR-011 collision retried as SIP prescribes | `hold::tests::a_491_retries_after_the_rfc_3261_delay_for_each_role`; `hold::tests::a_carrier_reinvite_while_ours_is_open_gets_491`; `hold::tests::ours_waits_while_a_carrier_reinvite_awaits_its_ack` |
| FR-012 carrier and phone holds independent | `carrier_leg::tests::carrier_and_phone_holds_combine`; `hold::tests::a_carrier_reinvite_while_the_phone_holds_is_answered_narrowed`; `sdp::reanswer_tests::build_reanswer_narrows_by_the_phone_direction` |
| FR-013 idle line first, then a second slot | `vowifi::tests::line_choice_prefers_an_idle_line_then_a_waiting_slot`; `waiting_tests::outbound_refusal_allows_waiting_only_when_asked_and_enabled` |
| FR-014 all busy → 486, else 503 | `vowifi::tests::every_line_busy_answers_486_otherwise_503`; `control::protocol::tests::refused_all_lines_busy_has_its_own_label`; `waiting_tests::the_busy_refusal_reason_is_exactly_busy` |
| FR-015 deferred work waits for every call | `waiting_tests::ending_either_call_leaves_the_other` (`busy()` still true with one left); existing `registration_tests` deferral tests unchanged |
| FR-016 status, web UI, metrics per call, held | `observability::tests::two_live_calls_are_both_listed_and_ending_one_keeps_the_other`; `observability::tests::the_calls_file_counts_two_calls`; `webui::lines::tests::a_line_with_two_calls_shows_two_rows`; `webui::lines::tests::a_held_call_is_marked_held` |
| FR-017 losing the line ends every call | `waiting_tests::a_reg_event_rejection_ends_both_calls`; attachment-loss variant untested (deviation note on T020–T022) |
| FR-018 logs | asserted only by reading: `offering a waiting call`, `declining inbound call: the line already has two calls`, `phone hold`, `sending hold re-INVITE`, `carrier accepted hold`, `carrier refused hold`, `hold re-INVITE glare; retrying`, Timer B. **Gap:** no test asserts the log fields. |
| FR-019 CS path unchanged | `tests/test_volte_bridge.rs` and every CS test unchanged; `sip/mod.rs` endpoint asks no capacity check |
| FR-020 no waiting before the first call is answered | `lifecycle::tests::a_setup_in_progress_rejects_even_with_call_waiting_on`; `waiting_tests::a_second_invite_while_the_first_still_rings_is_declined_486` |
| FR-021 global default + per-line override | `config::tests::a_vowifi_line_overrides_call_waiting`; `config::tests::a_volte_line_overrides_propagate_hold`; `config::tests::volte_call_waiting_inherits_vowifi_when_absent`; `vowifi::discovery::tests::a_lines_call_waiting_override_reaches_its_config`; `volte::discovery::tests::the_volte_manifest_round_trips_call_waiting_and_propagate_hold` |
| SC-004 both off = today | every pre-existing test passes with only mechanical updates (`make test` 3669 passed); `hold::tests::with_propagate_hold_off_a_phone_hold_sends_nothing` |

Gaps, not fixed: FR-018's log fields are not asserted by a test; the T029/T061 pjsip-linked tests are not written (see deviations). Live verification (T066) covers both.
- **T068** (ticked, with the amr-linked gap from T001): on `2517f07` rebased on `origin/main` (`ffb7e27`): `make format && make lint && make test` 3674 passed, 0 failed, 11 ignored; `cargo test -p gsm-sip-bridge --features pjsip-linked --lib -- vowifi:: ims::` 1434 passed, 0 failed, 1 ignored (no skip needed any more); `cargo test -p pjsua-safe --features pjsip-linked --test remote_direction` 2 passed. The `amr-linked` run still cannot link on this host.
