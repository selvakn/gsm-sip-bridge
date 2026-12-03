# Research: A Carrier's Session-Refresh UPDATE Is Served, Not Refused

The Technical Context left nothing to clarify. These are the design decisions, with the evidence behind each.

## R1. One source of terms for UPDATE and re-INVITE

- **Decision**: the UPDATE path calls `reinvite::refresh_terms(req, now)`, the same function `answer_reinvite` calls. It parses `Supported: timer` and calls `session_refresh::terms_for_peer_refresh`. The `200 OK` header list is built by one new helper, `reinvite::refresh_answer_headers(access_network_info, &timer_headers)`, which returns `uas_answer_headers` plus `Session-Expires` and `Require: timer`. `answer_reinvite` is switched to it in the same change. The `422` is built by one helper, `reinvite::build_422_too_small(req, to_tag, &too_small)`, which both paths use.
- **Rationale**: FR-002 says the two paths "MUST NOT be able to drift apart". Sharing the functions makes that structural, and a test checks it by answering the same `Session-Expires`/`Supported` both ways and comparing the session-timer headers and the resulting `SessionRefreshState` (refresher, interval).
- **Alternatives considered**: copying the 15 lines into the UPDATE handler was rejected, because "code that runs in a second place calls the same functions" (learnings Part 4). Moving the whole re-INVITE answer into a generic "refresh answer" function was also rejected, because a re-INVITE also carries SDP, the ACK wait, `491` and hold, and none of that applies to an `UPDATE`.

## R2. Headers on the 200 OK

- **Decision**: the `200 OK` to an `UPDATE` carries `uas_answer_headers` (`Allow: UAS_INVITE_ALLOW`, `Supported: timer, 100rel, replaces, path, gruu`, `P-Access-Network-Info`), the timer headers and `Contact: session_uas_contact(session)`, exactly as the re-INVITE's `200 OK` does.
- **Rationale**: `Supported` already lists `timer`, so FR-003's `Supported: timer` is met without a second `Supported` header. `Allow` with `UPDATE` now matches behaviour, and it is the same constant the Jio fix depends on, so it cannot drift either. `Contact` is required on a 2xx to UPDATE (RFC 3311 §5.2) and was chosen in Clarifications Q3.
- **Alternatives considered**: keeping today's bare `Supported: timer` only was rejected, because it would differ from the re-INVITE answer and miss `Contact`.

## R3. Order of decisions in the handler

1. **Find the dialog**: `call_in_dialog(req, self.calls.iter())`, which checks Call-ID and both tags and keeps the #74 review's check.
2. **No match**:
   - The Call-ID names the pending origination (`PendingOrigination::names`): `unserved_method_response` (`405`, unchanged, FR-013).
   - Otherwise `481`, built as in `bye_response_if_unmatched`.
3. **A body** (`!req.body.trim().is_empty()`): `build_488_not_acceptable(req, &call.to_tag, agent)`. This keeps today's emptiness test from `de603a0`, so whitespace-only counts as body-less.
4. **`refresh_terms`**:
   - `Err` → `422`.
   - `Ok` → send the `200 OK`. **Only if the send succeeds**, set `call.session_refresh = terms.state` and apply the target refresh.
5. Log one `info` line per outcome (FR-011): `started`, `re-armed`, `refresher moved to the carrier`, `refresher moved to this bridge`, `timer dropped`, or `no timer` when there was none before and none after. The outcome is derived by comparing the old and new `refresher()`.

- **Rationale**: this mirrors `answer_reinvite`'s order (dialog, then body, then terms, then send, then apply). The body check comes before the terms, so a `488` never reports `422` reasons.
- **Alternatives considered**: answering `501` for a body was rejected. The method is implemented and only the offer is refused, so `488` is the code the re-INVITE path already uses (spec FR-006).

## R4. Target refresh against a crossing hold re-INVITE

- **Decision**: a served `UPDATE` sets `dialog.remote_target` from its `Contact` (shared helper `DialogInfo::apply_target_refresh`, also used by `answer_reinvite`). It does **not** bump `EstablishedMedia::carrier_exchanges`.
- **Rationale**:
  - `carrier_exchanges` counts completed offer/answer exchanges, and `hold.rs:401-408` uses it to decide whether a late 2xx's **SDP** is stale. A body-less `UPDATE` exchanges no SDP, so counting it would make the bridge reject a valid late answer to its hold and leave the relay's direction wrong.
  - The 2xx-to-hold path does overwrite the target when it applies (`hold.rs:410-416`). That happens only if our hold re-INVITE was open or unanswered when the `UPDATE` arrived, and both Contacts are the carrier's own for the same dialog. The live Vodafone `UPDATE` (`pcgw-stdn…:6000`) and its re-INVITEs come from the same element.
  - RFC 3311 lets an `UPDATE` cross an INVITE transaction and gives no ordering between their targets, so either is a valid target.
  - A code comment at the helper records this.
- **Alternatives considered**:
  - A separate "target generation" counter was rejected: it adds state for a case with no observed impact.
  - Refusing the `UPDATE` with `491` while our re-INVITE is open was rejected, because RFC 3311 §5.2 gives `491` only for a crossing offer, and a body-less `UPDATE` carries none.

## R5. A carrier UPDATE replacing a refresh of ours in flight

- **Decision**: the state is replaced. The late answer is ignored by the existing `is_awaiting_response` check (`mod.rs:4899-4903`) and dropped.
- **Rationale**: the carrier's request is newer than our refresh, and its terms are what both sides now agree on. Ending the call over the abandoned refresh would be wrong. A test covers it: the late `200`, and separately a late `408`, change nothing and do not end the call.
- **Alternatives considered**: answering `491` was rejected. It applies to offers, and our refresh `UPDATE` carries none either.

## R6. Out-of-dialog `481` vs today's `405`

- **Decision**: `481`, with a random To-tag, as `bye_response_if_unmatched` builds it.
- **Rationale**: RFC 3261 §12.2.2 gives `481` for an in-dialog request that matches no dialog. The same rule already applies to `BYE` (specs/042 MT-08). With `405` gone for `UPDATE`, every refusal agrees with the claimed `Allow` (FR-008).
- **Alternatives considered**: keeping `405` was rejected, because it contradicts `Allow` on a dialog that, for a stale `UPDATE`, may well have had the claim.

## R7. `on_peer_refresh`

- **Decision**: re-arming goes through `terms.state` (`SessionRefreshState::starting(interval, Uas, now)`), which sets the same `WaitingForPeer { deadline: now + peer_deadline_margin(interval) }` as `on_peer_refresh`. That makes `on_peer_refresh` dead apart from its own test, so both are removed, and `make lint` (`-D warnings`) would flag them otherwise.
- **Rationale**: one way to arm a timer; the re-arm now also takes the interval and refresher the `UPDATE` names, instead of keeping the old ones.

## R8. Pending origination check

- **Decision**: add `PendingOrigination::names(&self, req) -> bool` (Call-ID equality; `call_id` is private).
- **Rationale**: FR-013 keeps an `UPDATE` on a call being set up as today (`405`). A Call-ID match is what today's code effectively answered `405` for.
- **Alternatives considered**: answering it `481` was rejected, because the early dialog exists and `481` would be false. Serving it was rejected as out of scope.
