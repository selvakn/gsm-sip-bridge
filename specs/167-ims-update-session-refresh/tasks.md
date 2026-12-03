# Tasks: A Carrier's Session-Refresh UPDATE Is Served, Not Refused

**Input**: `specs/167-ims-update-session-refresh/` (spec.md, plan.md with Blast Radius, research.md R1–R8, data-model.md, contracts/update-responses.md, quickstart.md)

**Tests**: requested (constitution I; spec SC-004). Write each story's tests first and watch them fail for the right reason, which today is mostly `405`.

**Paths**: source is `gsm-sip-bridge/src/...`; docs are at the repo root. If another worktree shares the target dir, set `CARGO_TARGET_DIR` (memory: shared target-dir clobber).

**Test fixtures** (all in `gsm-sip-bridge/src/ims/agent/mod.rs` tests unless named):
- `udp_sink_pair()` / `recv_response()`: a real UDP peer that reads the answer.
- `test_active_call` (`call.rs:798`), `active_call_with_refresh(refresher)`, `call_with_established_media()`, `in_dialog_request(method, to_tag)`.
- `test_rig::Rig` (specs/166) for tests through `dispatch_request`.
- New helper `update_request(to_tag, session_expires: Option<&str>, supported_timer: bool, contact: Option<&str>, body: Option<&str>)`, shaped like the live Vodafone request in spec Background (documentation addresses, placeholder numbers).

No mocks. **Never** put a real IMSI, IMEI or MSISDN in code, tests or docs.

**Commits** (each green under `make format`, `make lint`, `make test`):
1. `refactor(ims)`: the shared helpers, with `answer_reinvite` switched to them and no behaviour change (Phase 2);
2. `fix(ims)`: serve a carrier's session-refresh UPDATE (#250) (US1–US3, with tests);
3. `docs`: comments, release note, live verification.

## Phase 1: Setup

- [X] T001 Confirm the branch is `167-ims-update-session-refresh` on `2eb906f` with no upstream (`git branch -vv`), and that the tree is clean except `specs/167-ims-update-session-refresh/`, `.specify/feature.json` and `CLAUDE.md`. Commit the spec docs as `docs(specs): 167 ims-update-session-refresh spec and plan`.

## Phase 2: Foundational: shared helpers (blocks US1–US3)

**Purpose**: R1, R4. Nothing an UPDATE gets changes yet; `answer_reinvite` produces byte-identical responses.

- [X] T002 In `gsm-sip-bridge/src/ims/agent/reinvite.rs`, add `pub(super) fn refresh_answer_headers<'a>(access_network_info: &'a str, timer_headers: &'a TimerHeaders) -> Vec<(&'a str, &'a str)>`, returning `inbound::uas_answer_headers(..)` followed by the timer headers in their current order. Switch `answer_reinvite` (`mod.rs:3836-3842`) to it.
- [X] T003 In `gsm-sip-bridge/src/ims/agent/reinvite.rs`, add `pub(super) fn build_422_too_small(req: &SipRequest, to_tag: &str, too_small: &SessionIntervalTooSmall) -> String` (`422 Session Interval Too Small`, `Min-SE`). Switch `answer_reinvite` (`mod.rs:3818-3833`) to it, keeping its log line.
- [X] T004 In `gsm-sip-bridge/src/ims/agent/call.rs`, add `DialogInfo::apply_target_refresh(&mut self, req: &SipRequest)`, which sets `remote_target` from `Contact` via `contact_uri` when present. Its doc comment carries research R4: a 2xx to our hold re-INVITE may overwrite it, `carrier_exchanges` is deliberately not bumped, and RFC 3311 does not order the two. Switch `answer_reinvite` (`mod.rs:3896-3902`) to it.
- [X] T005 In `gsm-sip-bridge/src/ims/agent/origination.rs`, add `pub(super) fn names(&self, req: &SipRequest) -> bool` on `PendingOrigination` (Call-ID equality), with a unit test `names_matches_only_its_own_call_id`.
- [X] T006 Run the existing re-INVITE tests (`cargo test --lib ims::agent:: reinvite`) and the whole suite unchanged; `make format && make lint && make test`. Commit 1.

**Checkpoint**: refactor green; no UPDATE behaviour change yet.

## Phase 3: User Story 1: the carrier can put an answered call on a session timer (P1) 🎯 MVP

**Goal**: FR-001–FR-004, FR-003a, FR-011. **Independent test**: a body-less `UPDATE` with `Session-Expires: 7200;refresher=uac` on a call with no timer is answered `200 OK` with `Session-Expires`, `Require: timer`, `Contact` and `Supported`, and leaves the call on the carrier's timer with the `UPDATE`'s `Contact` as target.

### Tests (write first)

- [X] T007 [US1] `an_update_starts_a_session_timer_on_a_call_without_one` (FR-001, FR-003, FR-003a): a call from `call_with_established_media()` with `session_refresh: None`, then the live-shaped `UPDATE` (`7200;refresher=uac`, `Supported: timer`, `Contact: <sip:pcgw@198.51.100.7:6000>`). Assert:
  - the response starts `SIP/2.0 200 OK` and contains `\r\nSession-Expires: 7200;refresher=uac\r\n`, `\r\nRequire: timer\r\n`, `\r\nContact: ` (the passed contact), `\r\nAllow: INVITE, ACK, CANCEL, BYE, OPTIONS, UPDATE, MESSAGE, NOTIFY\r\n` and `Supported: timer, 100rel`;
  - the call's `refresher()` is `Uas`, `peer_deadline()` is about now + 7168 s, and `dialog.remote_target == "sip:pcgw@198.51.100.7:6000"`.
- [X] T008 [US1] `an_update_naming_this_bridge_makes_it_the_refresher` (acceptance 1.2, two cases: `refresher=uas`; and no `timer` in `Supported`): `200 OK` with `Session-Expires: 7200;refresher=uas` and no `Require:`, `refresher()` is `Uac`, and `verdict(now + 3601 s)` is `SendNow`.
- [X] T009 [US1] `an_update_below_the_minimum_interval_gets_422_and_changes_nothing` (FR-004): `Session-Expires: 60`, on a call with no timer and on one with a timer. Assert `422 Session Interval Too Small` with `\r\nMin-SE: 90\r\n`, and that `session_refresh` and `remote_target` are unchanged (compare `peer_deadline`/`refresher` and the target string).
- [X] T010 [US1] `update_and_reinvite_answer_the_same_session_timer_terms` (FR-002, acceptance 1.4): for each of `[None, "600", "600;refresher=uac", "600;refresher=uas", "7200;refresher=uac"]` × `supported_timer ∈ {true, false}`, answer the same headers once as an UPDATE (handler) and once as an offerless refresh re-INVITE (`answer_reinvite`) on two fresh calls. Assert that the `Session-Expires`, `Require`, `Allow`, `Supported` and `Contact` lines are identical, and that the resulting `session_refresh` agree on `is_some()`, `refresher()` and interval.
- [X] T011 [US1] `the_loop_answers_the_live_vodafone_update` (through the dispatch entry point): with `test_rig::Rig`, deliver the live-shaped UPDATE through `dispatch_request` and assert the carrier socket receives `200 OK` with `Require: timer`. If `Rig` cannot hand a request to `dispatch_request` without new plumbing, add a `Rig::deliver_request(raw)` helper in `gsm-sip-bridge/src/ims/agent/test_rig.rs`.

### Implementation

- [X] T012 [US1] In `gsm-sip-bridge/src/ims/agent/mod.rs`, change the dispatch arm (`mod.rs:3447`) to `"UPDATE" => self.handle_carrier_update(req, sink, &inbound::session_uas_contact(session), &format_sip_addr(session.contact_addr), &p.reg_cfg.access_network_info)`.
- [X] T013 [US1] Rewrite `LoopState::handle_carrier_update(&mut self, req, sink, contact, agent, access_network_info)` in `gsm-sip-bridge/src/ims/agent/mod.rs` in research R3's order:
  1. `call_in_dialog`;
  2. no match → T023's branch (stub it to `481` for now);
  3. body → T024 (stub it to `488`);
  4. `reinvite::refresh_terms` → `Err` → `build_422_too_small`;
  5. `Ok` → `build_uas_response_with_headers(200, "OK", req, Some(&call.to_tag), Some(contact), None, &refresh_answer_headers(..))`;
  6. only on `Ok(())` from `sink.send`: set `call.session_refresh = terms.state` and `call.dialog.apply_target_refresh(req)`.

  On a send error, log a `warn` and change nothing. Rewrite its doc comment to describe the new behaviour (remove "the only case `UPDATE` is served at all today").
- [X] T014 [US1] FR-011: one `info` line per outcome with `call_id`, `session_expires` and `outcome ∈ {started, re-armed, refresher-to-carrier, refresher-to-bridge, timer-dropped, no-timer}` (derived from the before/after `refresher()`), plus `info` for `422`, `488` and `481`. Text: `accepted the carrier's session-refresh UPDATE` / `declining UPDATE: <reason>`.
- [X] T015 [US1] Make T007–T011 pass.

**Checkpoint**: MVP. Vodafone's `UPDATE` is answered `200 OK`.

## Phase 4: User Story 2: later refreshes, moving the duty, dropping the timer (P1)

**Goal**: FR-005, FR-010, FR-012, data-model transitions. **Independent test**: a call runs through start → re-arm → duty moves both ways → drop, with the answer and the timer checked at each step. Most of this is already implemented by T013; these tests pin it.

### Tests

- [X] T016 [US2] `a_later_update_re_arms_the_carriers_timer` (acceptance 2.1): start with `600;refresher=uac`, call `handle_carrier_update` again at a later `Instant` (use a state whose deadline is close), and assert that `peer_deadline` moved out to about a full interval again and the answer is `200`. Replaces `handle_carrier_update_accepts_a_matching_body_less_refresh_when_carrier_is_the_refresher`.
- [X] T017 [US2] `an_update_moves_the_refresher_both_ways` (acceptance 2.2, 2.3): call with `Uac` + carrier `UPDATE` `refresher=uac` → `200` with `Require: timer`, `refresher()==Uas`, and `verdict` never `SendNow` before the deadline. Then `refresher=uas` → `200` without `Require`, `refresher()==Uac`. Replaces `handle_carrier_update_declines_when_this_bridge_holds_the_refresher_role`.
- [X] T018 [US2] `an_update_without_session_expires_drops_or_keeps_no_timer` (FR-005, acceptance 2.4, 2.5): on a call with a timer, `200` without `Session-Expires` and `session_refresh.is_none()`. On a call without one, `200` and still `None`.
- [X] T019 [US2] `a_carriers_update_supersedes_a_refresh_of_ours_in_flight` (research R5, spec edge case): a `Uac` timer put into `AwaitingResponse` via `on_sent(cseq)`, then a carrier `UPDATE` `refresher=uac`. Then a late `200` and, in a second case, a late `408` for our `cseq`, through the loop's response path (`Rig::respond` or the response handler at `mod.rs:4899`). Assert that the state is still the carrier's `WaitingForPeer` and the call was not ended.
- [X] T020 [US2] `the_carriers_missing_refresh_ends_a_call_whose_timer_an_update_started` (FR-012, SC-002): start the timer with an `UPDATE` (`90;refresher=uac`), then drive `handle_session_refresh` (via `Rig::drive_at(now + 91 s)`) and assert the call is gone with `EndedBy::SessionTimerExpired` and a `BYE` was sent.
- [X] T021 [US2] `an_update_touches_only_the_call_it_names` (FR-010): two calls (call waiting, `c1` and `c2` with different tags), an `UPDATE` for `c2`. `c1`'s `session_refresh` and `remote_target` are unchanged.

### Implementation

- [X] T022 [US2] Remove `SessionRefreshState::on_peer_refresh` and its test `on_peer_refresh_re_arms_the_waiting_for_peer_deadline` from `gsm-sip-bridge/src/ims/agent/session_refresh.rs` if nothing else calls them (research R7; `grep -rn on_peer_refresh src/`). Otherwise record why they stay.

## Phase 5: User Story 3: every refusal agrees with `Allow` (P2)

**Goal**: FR-006–FR-008, FR-013, contract rows 1–3.

### Tests

- [X] T023 [US3] `an_update_naming_no_answered_call_gets_481` (FR-007, three cases: another Call-ID; this Call-ID with the wrong To tag; no call up): the response starts `SIP/2.0 481 Call/Transaction Does Not Exist`. For the wrong-tag case, the call's `peer_deadline` and `remote_target` are unchanged (keeps the #74 assertion). Replaces `handle_carrier_update_declines_a_different_call_id`, `…_a_matching_call_id_with_the_wrong_dialog_tags` and `…_with_no_active_call`.
- [X] T024 [US3] `an_update_with_a_body_gets_488_and_changes_nothing` (FR-006, Clarifications Q4): two bodies, the existing m=audio offer and an SDP equal to the call's established answer. Assert `488 Not Acceptable Here` on the call's own To tag with a `Warning`, and that `session_refresh`, `remote_target`, `phone_hold` and the established media's local SDP are unchanged. Replaces `handle_carrier_update_declines_a_body_carrying_update`.
- [X] T025 [US3] `an_update_on_the_outbound_call_being_set_up_keeps_405` (FR-013): a `LoopState` with `origination = Some(..)` (reuse the origination test constructor) and an `UPDATE` with its Call-ID. Assert `405` with `Allow` without `UPDATE`, as today.
- [X] T026 [US3] `no_update_on_an_answered_call_is_answered_405` (FR-008, SC-005): run every UPDATE shape from T007–T024 through the handler and assert none of them starts `SIP/2.0 405`.

### Implementation

- [X] T027 [US3] Fill T013's no-match branch: `self.origination.as_ref().is_some_and(|o| o.names(req))` → `unserved_method_response(req, &random_hex(4))`; otherwise the `481` (as `bye_response_if_unmatched` builds it; reuse that function rather than duplicating the builder).
- [X] T028 [US3] Fill T013's body branch: `build_488_not_acceptable(req, &call.to_tag, agent)`.
- [X] T029 [US3] Make T023–T026 pass; `make format && make lint && make test`. Commit 2.

## Phase 6: Polish & Cross-Cutting Concerns

- [X] T030 [P] Fix comments that are now false (plan Blast Radius):
  - the `UAS_INVITE_ALLOW` doc in `gsm-sip-bridge/src/ims/mod.rs:132-135` ("Jio never actually sends…; one arriving anyway still draws the honest 405") now says Vodafone does send one and that it is served (specs/167);
  - `handle_session_refresh`'s doc in `gsm-sip-bridge/src/ims/agent/mod.rs:3616-3618` ("an inbound-answered call) is untouched — the common case today");
  - the module doc in `gsm-sip-bridge/src/ims/agent/session_refresh.rs:10-15` now mentions the carrier's `UPDATE`;
  - `terms_for_peer_refresh`'s doc ("re-INVITE from the carrier") now says re-INVITE or UPDATE;
  - `PeerRefreshTerms`' doc;
  - re-read the `ALLOW` doc at `mod.rs:484-498`, which must still hold.
- [X] T031 [P] Add one bullet under `## Unreleased` in `RELEASE_NOTES.md` (`.cursor/rules/release-notes.mdc`; bold the name only), e.g. `- **A carrier's session-refresh UPDATE is accepted** -- …`. Say:
  - what Vodafone sent and that it was refused with `405`;
  - that it is now answered `200 OK` on the same terms as a re-INVITE;
  - that a call the carrier then stops refreshing ends at the interval (about 2 h at Vodafone's 7200 s);
  - that `UPDATE`s with SDP get `488` and unknown dialogs `481`;
  - what was verified live and what only by tests (#250).
- [X] T032 Live check per `quickstart.md` (SC-001, SC-003): a Vodafone inbound call past 70 s without hold, then a Jio inbound call. Write `specs/167-ims-update-session-refresh/live-verification.md` with times in IST, the image tag and scrubbed exchanges. Record the not-verified-live items (Clarifications Q2). Do not tick it if only one carrier was run; record a deviation instead.
- [X] T033 Pre-PR self-review over the whole diff: the `CLAUDE.md` checklist ("Before planning and before every PR") and `docs/greptile-review-learnings.md` Part 1. Re-run the plan's Blast Radius greps against the final diff (`session_refresh`, `remote_target`, `"UPDATE"`, `unserved_method_response(`, `contains(\|starts_with(`) and confirm each row's decision still holds. Record anything new in the learnings doc.
- [X] T034 `make format && make lint && make test`; commit 3. Push only when asked (`git push -u origin 167-ims-update-session-refresh:167-ims-update-session-refresh`, explicit refspec; memory: worktree push trap).

## Deviations

- **T005**: `PendingOrigination::names` and its test landed in commit 2, not commit 1. Nothing calls it until the new handler does, and `make lint` (`-D warnings`) fails a commit with an unused method.
- **T011, T019, T020**: no `Rig::deliver_request` was needed. The tests call `dispatch_request` and `handle_carrier_response` through `Rig::with`, with `Inbound::detached()`, as `waiting_tests.rs` already does.
- **T020**: `Rig::drive_at` drives holds only, so `handle_session_refresh` now takes `now` (the loop passes `Instant::now()`), and the test calls it at now + 30 s and now + 91 s.
- **T026** also runs every shape on a call with and without a timer. **T014** is covered by `update_outcome_names_each_transition`; the log lines themselves are checked live in T032.
- **T030** also fixed two comments the plan did not list but that this change made false: `uas_answer_headers`' doc (`inbound.rs`, "`UPDATE` without an implementation", "`Supported: timer` without session-refresh") and a test doc in `sdp.rs` (an `a=conf:qos` "would invite an `UPDATE` this bridge answers `405`"). It also dropped a stale reference to `agent::method_not_allowed`, which no longer exists, from the `UAS_INVITE_ALLOW` doc.
- **T032**: both carriers were run (2026-12-03). SC-001 used Vodafone VoWiFi inbound, image `167-update-9d362f4`, 16:16–16:18 IST. SC-003 used Jio VoWiFi inbound on the Pi, image `167-update-652c190-arm64`, 16:53–16:54 IST. Vodafone's `UPDATE` carried the INVITE's own `Contact`, so the target refresh was exercised but not observably moved. See `live-verification.md`.
- **Review follow-up (PR #253, Greptile P1)**: not in the plan. A retransmitted or delayed older `UPDATE` (over UDP) was applied again, so it could restore an older `Contact` and timer terms. Re-INVITEs had the same gap, which predates this change. `DialogInfo` now keeps the carrier's remote sequence number (RFC 3261 §12.2.2). It also keeps the answer to each carrier transaction for as long as the carrier may retransmit it (64 × T1 = 128 s, at most 8 answers):
  - a retransmission gets its answer again;
  - an older request with no answer kept gets `500`;
  - neither changes the call.

  The answers are kept per transaction, and the retransmission check comes before the order check (Greptile's second P1). A body-less `UPDATE` may cross a re-INVITE that is still awaiting its `ACK`, and that re-INVITE's retransmission must still get its `200 OK`.

  Both the `UPDATE` and re-INVITE handlers go through this check. Carrier `BYE` and other in-dialog methods are not ordered, because none of them changes the dialog. Tests: `admit_peer_request_orders_the_carriers_requests_by_cseq`, `the_remote_sequence_number_starts_at_the_answered_invites`, `a_retransmitted_update_gets_the_same_answer_and_changes_nothing`, `an_older_update_arriving_late_gets_500_and_undoes_nothing`, `a_retransmitted_refused_update_gets_the_same_refusal`, `a_retransmitted_re_invite_gets_the_same_answer_and_changes_nothing`, `an_older_re_invite_gets_500_and_changes_nothing`, `an_update_crossing_a_re_invite_keeps_the_re_invites_answer`, `a_re_invite_retransmitted_after_a_crossing_update_still_gets_its_answer`, `a_dialog_keeps_a_bounded_number_of_answers`.

## Traceability

| Requirement | Test(s) |
|---|---|
| FR-001 | T007, T011 |
| FR-002 | T010 |
| FR-003 | T007, T008 |
| FR-003a | T007, T009 (unchanged on 422), T023, T024 (unchanged on refusal) |
| FR-004 | T009 |
| FR-005 | T018 |
| FR-006 | T024 |
| FR-007 | T023 |
| FR-008 | T026 |
| FR-009 | T007 (`Allow` line), existing `the_update_claim_does_not_leak_into_the_honest_method_list`, T025 |
| FR-010 | T021 |
| FR-011 | T014 (log lines; checked live in T032) |
| FR-012 | T020 |
| FR-013 | T025 |
| Edge: our refresh in flight | T019 |

## Dependencies & Execution Order

- Phase 1 → Phase 2 (commit 1) → US1 (T007–T015) → US2 and US3 (both build on T013's handler; US3's T027/T028 fill its stubs) → Polish.
- US2 tests need only T013. US3 can be done before US2.
- Inside each story: tests first (they should fail on `405` today), then the implementation.

## Parallel Opportunities

- T002, T003 (reinvite.rs), T004 (call.rs) and T005 (origination.rs) touch different files: [P] in principle, but T002 and T003 share a file.
- T030 and T031 are independent of each other.
- Tests within a story all live in `mod.rs`'s tests module, so they are written one after another.

## Implementation Strategy

- **MVP** = Phases 1–3: Vodafone's `UPDATE` gets `200 OK` with correct terms. It could ship alone, but US2's tests pin behaviour the MVP already has, and US3 removes the remaining `405`s. All three go in one PR (#250).
- Live verification (T032) comes after the PR's tests are green and before asking for review.
