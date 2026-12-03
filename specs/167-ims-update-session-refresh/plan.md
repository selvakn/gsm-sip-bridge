# Implementation Plan: A Carrier's Session-Refresh UPDATE Is Served, Not Refused

**Branch**: `167-ims-update-session-refresh` | **Date**: 2026-12-03 | **Spec**: [spec.md](spec.md)
**Input**: Feature specification from `specs/167-ims-update-session-refresh/spec.md` (#250)

## Summary

The IMS agent's `UPDATE` handler (`LoopState::handle_carrier_update`, `gsm-sip-bridge/src/ims/agent/mod.rs:3682`) serves only one case: re-arming a session timer that is already running with the carrier refreshing. Everything else gets `405` with an `Allow` that leaves `UPDATE` out, which contradicts the dialog's own `200 OK`. The handler is rewritten to serve a body-less in-dialog `UPDATE` on exactly the re-INVITE path's terms, through the same functions:

- `reinvite::refresh_terms` decides the terms: start, re-arm, move the duty, drop the timer, or `422`.
- The `200 OK` headers come from one helper that `answer_reinvite` also uses: `uas_answer_headers`, the timer headers and `Contact`.
- One helper builds the `422` for both paths.
- One helper applies the target refresh for both paths.

An `UPDATE` with a body gets `488`, one naming no answered call's dialog gets `481`, and one naming an outbound call still being set up keeps today's `405` (FR-013). `UAS_ALLOW` and `UAS_INVITE_ALLOW` do not change; only the `UAS_INVITE_ALLOW` comment's claim about the `405` is corrected.

## Technical Context

**Language/Version**: Rust (workspace toolchain `rust-toolchain.toml`, 1.100.1)
**Primary Dependencies**: none new; the in-tree SIP stack (`ims::sip_client`, `ims::agent`)
**Storage**: N/A
**Testing**: `cargo test` via `make test`; unit tests in `ims::agent` (`mod.rs` tests module, `session_refresh.rs`, `reinvite.rs`) and the `test_rig::Rig` loop harness (specs/166) for tests through the loop's own entry point
**Target Platform**: Linux (x86_64 and arm64 containers)
**Project Type**: single Rust workspace (bridge daemon)
**Performance Goals**: N/A. One request answered inline on the dispatch loop, as today.
**Constraints**: the Jio `Allow` claim must stay byte-identical (`UAS_INVITE_ALLOW`, #85); no new blocking on the dispatch loop
**Scale/Scope**: one handler rewritten, three small helpers shared with `answer_reinvite`, one accessor on `PendingOrigination`, about 15 tests, one comment fix, one release note

## Constitution Check

| Principle | Status |
|---|---|
| I. Integration-First Testing | Pass. Tests drive the real handler and response builders over a real UDP socket (`udp_sink_pair`), and the loop through `Rig` where a test needs the dispatch entry point. No mocks. |
| II. Green-on-Commit | Pass. `make format`, `make lint` and `make test` run before every commit (CLAUDE.md). |
| III. Frequent Atomic Commits | Pass. Commits: shared helpers (refactor, no behaviour change); the new handler and tests; docs, comments and release note. |
| IV. Makefile-Driven Build | Pass. No new commands. |
| V. Simplicity & Refactorability | Pass. The UPDATE path calls the re-INVITE path's functions; nothing is copied. |

No violations, so Complexity Tracking is empty.

## Learnings classes that apply (`docs/greptile-review-learnings.md` Part 1)

- **Code that runs in a second place**: a parked ring wait (call waiting) serves the connected call's requests through `dispatch_request` (`registration_refresh.rs:694-711`). The new handler is reached from there too, because it is reached only through `dispatch_request`.
- **A late answer changes state only if no exchange has completed since, the dialog's target included**: see the Blast Radius rows for `remote_target` and `session_refresh` (R4 and R5 in research.md).
- **A per-dialog counter has one meaning everywhere**: answering an `UPDATE` sends no request of ours and must not touch `dialog.cseq`.
- **Fix the class, not the instance**: every `405` an `UPDATE` can reach is listed below. Other methods keep `405` deliberately.

## Blast Radius

### State and invariants inventory

Commands run from `gsm-sip-bridge/` on `2eb906f`.

**`ActiveCall::session_refresh`**: written on a new path, and now possibly set from `None` on an answered inbound call.

`grep -rn '\.session_refresh\|session_refresh:' src/ims/agent/ | grep -v session_refresh.rs` (tests omitted):

```
src/ims/agent/call.rs:110:    pub(super) session_refresh: Option<SessionRefreshState>,
src/ims/agent/inbound.rs:844:                session_refresh: None,
src/ims/agent/inbound.rs:1230:        session_refresh: None,
src/ims/agent/origination.rs:235:    session_refresh: Option<session_refresh::SessionRefreshState>,
src/ims/agent/origination.rs:1044:        self.session_refresh = session_refresh::SessionRefreshState::from_2xx(
src/ims/agent/hold.rs:282:                    .session_refresh            (no hold re-INVITE while our UPDATE refresh is awaiting)
src/ims/agent/hold.rs:300:                .session_refresh            (Session-Expires on our hold re-INVITE)
src/ims/agent/hold.rs:460:                        if let Some(refresh) = &mut call.session_refresh {   (on_refreshed after a hold 2xx)
src/ims/agent/mod.rs:3628:            let Some(refresh) = &mut call.session_refresh else {   (handle_session_refresh: send / Overdue → end call)
src/ims/agent/mod.rs:3693/3703:  handle_carrier_update (being replaced)
src/ims/agent/mod.rs:3895:        call.session_refresh = terms.state;   (answer_reinvite)
src/ims/agent/mod.rs:4899:            if let (Some(refresh), Some(cseq)) = (&mut call.session_refresh, resp_cseq) {   (response to our own UPDATE refresh)
```

| Reader / writer | Effect of the new write | Decision |
|---|---|---|
| `handle_session_refresh` (`mod.rs:3619`) | A timer started by an `UPDATE` is now ticked. Bridge refreshing: it sends `build_update_for`. Carrier refreshing: it ends the call at the deadline with `SessionTimerExpired`. | Intended (FR-012, Clarifications Q1). No change. |
| Response matching (`mod.rs:4899`) | If the carrier's `UPDATE` replaces a state that was `AwaitingResponse` for our own refresh, the late answer fails `is_awaiting_response`, falls through to ping matching, which takes `OPTIONS` only, and is dropped. | Safe; a test covers it (spec edge case). |
| `hold.rs:280-286` (no hold re-INVITE while `is_awaiting_any`) | Replacing the state clears an awaiting refresh, so a pending hold may start on the next pass. | Correct: our refresh transaction is abandoned, and RFC 3261 §14.1 concerns INVITEs, which UPDATE does not block. No change. |
| `hold.rs:298-301` (Session-Expires on our hold re-INVITE) | Hold re-INVITEs on a call whose timer was started by an `UPDATE` now carry `Session-Expires`. | Same as a timer started by a re-INVITE today. No change. |
| `hold.rs:460` (`on_refreshed` after a hold 2xx) | Re-arms a timer started by an `UPDATE`. | Same as today. No change. |
| `answer_reinvite` (`mod.rs:3895`) | Shares terms and headers with the new path through the helpers. | Reuse the existing function (FR-002). |
| Copies at construction: `PendingOrigination::session_refresh` (`origination.rs:235`), carried into `ActiveCall` at `finish_origination` | The UPDATE path writes only `ActiveCall`s. A pending origination is never touched (FR-013). | Must not change. |
| Status / observability snapshots | `grep -rn session_refresh src/ \| grep -v ims/agent` → none. | N/A |
| Invariant comments: `grep -n -i 'inbound-answered\|untouched — the common case' src/ims/agent/mod.rs` → `mod.rs:3616-3618` ("an inbound-answered call) is untouched — the common case today"); `session_refresh.rs:10-15` (module doc: reacts to the carrier's 200 OK and re-INVITE) | Both become stale. | Update both comments. |

**`DialogInfo::remote_target`**: now written by a served `UPDATE` (Clarifications Q3).

`grep -rn 'remote_target' src/ims/agent/` (tests and `reg_subscription.rs`, a different dialog, omitted):

```
src/ims/agent/call.rs:268:    pub(super) remote_target: String,
src/ims/agent/call.rs:303/318:  set from the inbound INVITE's Contact (UAS dialog)
src/ims/agent/call.rs:350/366:  set from the 2xx's Contact (UAC dialog)
src/ims/agent/call.rs:381:            request_uri: &self.remote_target,   (build_bye_for)
src/ims/agent/call.rs:402:            request_uri: &self.remote_target,   (build_update_for)
src/ims/agent/call.rs:425:            request_uri: &self.remote_target,   (build_reinvite_for / ACK builders)
src/ims/agent/hold.rs:415:                    call.dialog.remote_target = target;   (2xx to our hold re-INVITE, when `applies`)
src/ims/agent/mod.rs:3901:            call.dialog.remote_target = target;   (answer_reinvite)
src/ims/agent/mod.rs:4691:                    remote_target: d.remote_target,   (BYE parts at hang-up)
```

| Reader / writer | Effect | Decision |
|---|---|---|
| BYE, UPDATE refresh, re-INVITE and ACK builders (`call.rs:381/402/425`), hang-up (`mod.rs:4691`) | Later requests go to the `UPDATE`'s `Contact`. The route set is unchanged (RFC 3261 §12.2), so they still leave through the P-CSCF transport. | Intended (FR-003a). |
| `hold.rs:415`: a 2xx to our hold re-INVITE overwrites the target when `applies` | If our hold re-INVITE is open and the carrier's `UPDATE` arrives before its 2xx, the 2xx's Contact wins. An `UPDATE` is not an offer/answer exchange, so `carrier_exchanges` is not bumped. | Accepted, and research R4 gives the reasoning. Both Contacts come from the same carrier on the same dialog, and RFC 3311 lets a target refresh `UPDATE` cross an INVITE transaction without ordering them. Bumping `carrier_exchanges` would wrongly reject the late 2xx's SDP. Documented in a code comment. |
| `answer_reinvite` (`mod.rs:3896-3902`) | Same logic. | Extracted to one helper used by both (`apply_target_refresh`). |

**`UPDATE` responses**: every site that can answer an `UPDATE`.

`grep -n '"UPDATE"\|unserved_method_response(' src/ims/agent/mod.rs`:

```
mod.rs:747:        None => unserved_method_response(req, fallback_to_tag),   (cancel_response: CANCEL only → 481)
mod.rs:3447:            "UPDATE" => self.handle_carrier_update(req, sink),
mod.rs:3464:                    &unserved_method_response(req, &random_hex(4)),   (default arm: other methods)
mod.rs:3720:        let _ = sink.send(&unserved_method_response(req, &random_hex(4)));   (handle_carrier_update: being replaced)
```

`mod.rs:741-749` is `cancel_response`, which only a `CANCEL` reaches, and its fallback is the `481` branch of `unserved_method_response`. `mod.rs:3464` is the default arm, which an `UPDATE` never reaches because the `"UPDATE"` arm comes first. The ring wait's own-dialog requests (`inbound.rs:1726`, "ignoring a request of the ringing call's own dialog") never reach the loop. So the new handler is the only place an `UPDATE` is answered, inside or outside a wait.

**Implicit contracts**

- `MIN_SESSION_INTERVAL` (90 s, `session_refresh.rs:29`) is checked only inside `terms_for_peer_refresh`. The UPDATE path reaches it through `refresh_terms`, at the same step.
- Classifiers over response text: `grep -rn 'contains(\|starts_with(' src/ims | grep -i 'update\|405\|481\|488\|422'` finds only test assertions. Tests that change: `mod.rs:6529-6655` (five tests asserting `405` for `UPDATE`) and `mod.rs:6471` (the list of unserved methods includes `"UPDATE"`; it calls `unserved_method_response` directly, which still returns `405` for any method, so it stays valid).
- `inbound.rs:2906-2914` (`the_update_claim_does_not_leak_into_the_honest_method_list`) pins `ALLOW` without `UPDATE`. It stays: FR-009.
- Log text: the old `debug` line "declining UPDATE: not a matching in-dialog session refresh" and the `info` line "accepted the carrier's own session-timer refresh" are not matched anywhere (`grep -rn` over `*.rs *.md *.sh` outside `target/`). They are replaced freely.
- Response codes on an existing dialog: `build_488_not_acceptable(req, to_tag, agent)` already exists for re-INVITE declines. The `481` is built as in `bye_response_if_unmatched` (random To-tag).

### Concurrency and ownership map

No thread, socket, kernel object or guard is created. The handler runs on the dispatch loop's thread, inline, as today, and answers on the `SipSink` the request arrived with, the same as `answer_reinvite`. A send failure leaves the call unchanged, as on the re-INVITE path: the timer and target are applied **after** a successful send.

### Where else does this logic run?

- **Ring wait (call waiting, specs/166)**: `RefreshGmLink::serve` (`registration_refresh.rs:694`) calls `LoopState::dispatch_request`, so an `UPDATE` on the connected call while a second call rings is served by the same handler. Requests on the ringing call's own dialog stay with the wait (`inbound.rs:1441-1453`) and are unchanged (FR-013).
- **Pending outbound origination**: it is ticked, not parked. An `UPDATE` naming its Call-ID reaches `dispatch_request`, and the handler keeps today's `405` for it through a new `PendingOrigination::names(req)` (Call-ID) accessor (FR-013).
- **UDP and TCP**: no transport-specific code. The response goes on the arriving sink.
- **Other lines**: each line has its own agent and `LoopState`.
- **siptest** (`siptest/src/sip/inbound.rs`) has its own UPDATE handling and is out of scope.

### Situations checklist

| Situation | Behaviour |
|---|---|
| Idle (no call) | `481`. Today: `405`. |
| In a call | Served per FR-001 to FR-006. |
| Two calls (call waiting) | `call_in_dialog` picks the dialog the `UPDATE` names. The other call is untouched (FR-010, test). |
| Ringing (inbound) | The ringing call's own dialog: handled by the wait, unchanged. The connected call during the ring: served (dispatch entry point). |
| Origination pending | Its Call-ID keeps the `405`. Any other `UPDATE` is handled as above. |
| Our hold re-INVITE open | Body-less `UPDATE` served (no offer, so no glare; RFC 3311 §5.2). No `491`. See R4 for the target. |
| Our refresh `UPDATE` awaiting its answer | Replaced by the carrier's terms; a late answer is dropped (test). |
| Re-INVITE awaiting its ACK (`awaiting_ack`) | Unaffected. The `UPDATE` touches neither `awaiting_ack` nor `carrier_exchanges`. |
| Error: send fails | Nothing applied. The carrier retries or ends the call itself. |
| Limits | 90 s minimum, the same constant at the same step. No new limit. |
| Blocks the dispatch loop | No. One send, as today. |
| Shutdown / cancel / rollback | No new state to unwind; a call's timer goes with the call. |
| Docs and repo rules | Release note (rule: `.cursor/rules/release-notes.mdc`, bold name only). Fix the `UAS_INVITE_ALLOW` comment (`ims/mod.rs:132-135`), the `handle_session_refresh` comment (`mod.rs:3616-3618`), the `session_refresh.rs` module doc, the `handle_carrier_update` doc and the `ALLOW` doc (`mod.rs:484-490`, which still holds: `UPDATE` is not in `ALLOW` and is never answered `405`). `live-verification.md` records only what was run. |

## Project Structure

### Documentation (this feature)

```text
specs/167-ims-update-session-refresh/
├── spec.md
├── plan.md                 # this file
├── research.md             # Phase 0
├── data-model.md           # Phase 1
├── quickstart.md           # Phase 1: unit test and live check recipe
├── contracts/
│   └── update-responses.md # Phase 1: the SIP answer per UPDATE shape
├── checklists/requirements.md
├── live-verification.md    # written during implementation
└── tasks.md                # /speckit-tasks
```

### Source Code (repository root)

```text
gsm-sip-bridge/src/ims/
├── mod.rs                      # UAS_INVITE_ALLOW doc comment only
└── agent/
    ├── mod.rs                  # handle_carrier_update rewritten; dispatch arm passes contact/agent/ANI;
    │                           # answer_reinvite uses the shared helpers; tests
    ├── reinvite.rs             # shared helpers next to refresh_terms:
    │                           #   refresh_answer_headers, build_422_too_small
    ├── call.rs                 # DialogInfo::apply_target_refresh(req)
    ├── origination.rs          # PendingOrigination::names(req)
    └── session_refresh.rs      # module doc; on_peer_refresh removed if unused
RELEASE_NOTES.md                # one Unreleased bullet
```

**Structure Decision**: everything stays in `ims::agent`, next to the re-INVITE code it shares.

## Complexity Tracking

None.
