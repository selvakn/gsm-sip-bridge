# Feature Specification: A Carrier's Session-Refresh UPDATE Is Served, Not Refused

**Feature Branch**: `167-ims-update-session-refresh`
**Created**: 2026-12-03
**Status**: Draft
**Input**: #250. A body-less carrier `UPDATE` with `Session-Expires` on an answered IMS call is answered `405` though our `200 OK` claims `UPDATE` in `Allow`. Serve a body-less in-dialog `UPDATE` as an RFC 4028 session refresh on the same terms as the re-INVITE path: start, re-arm, switch the refresher or drop the timer; `422` with `Min-SE` below the minimum; `200 OK` with `Session-Expires`, `Require: timer` and `Supported: timer`. An `UPDATE` carrying an SDP body is declined `488`, not `405`. An `UPDATE` naming no active dialog is answered `481`. `UAS_INVITE_ALLOW` and `UAS_ALLOW` are unchanged.

## Background

On the local Vodafone VoWiFi rig (2026-11-30), the carrier's Nokia/Lucent P-CSCF sent a body-less `UPDATE` about 55 s after an inbound call was answered, on two of four calls:

```
UPDATE sip:<contact> SIP/2.0
CSeq: 2 UPDATE
Min-SE: 90
Session-Expires: 7200;refresher=uac
Supported: timer
Content-Length: 0
```

The bridge answered:

```
SIP/2.0 405 Method Not Allowed
Allow: INVITE, ACK, CANCEL, BYE, OPTIONS, MESSAGE, NOTIFY
```

The `200 OK` that answered the same dialog's INVITE had listed `UPDATE` in `Allow` and `timer` in `Supported`. So the bridge first claims the method and then refuses it, and the two `Allow` lists contradict each other (RFC 3261 §20.5). Both calls carried on, so no call has failed because of this yet. Nobody knows whether the carrier would end a long call it could not put on a session timer: no call lasted long enough to show it.

The two calls that got no `UPDATE` had both had a re-INVITE before the 55 s mark, and on that path the bridge already takes on the carrier's session timer (specs/049, #208/#209). The working guess from four calls is that the carrier sends the `UPDATE` only when nothing has put the dialog on a session timer yet.

Today the bridge accepts an `UPDATE` only to re-arm a session timer that is already running with the carrier refreshing (#74). It never starts one from an `UPDATE`, and it never moves the refresh duty from one side to the other. Every other `UPDATE` gets the `405`, including one for a dialog that does not exist.

The `UPDATE` in the answer's `Allow` is a deliberate claim. Jio's border elements end an answered call when it is missing (bisected live, #85). It stays as it is.

## Clarifications

### Session 2026-12-03

- Q: Once the bridge has accepted a carrier `UPDATE` that leaves the carrier refreshing, does it end the call if the carrier's next refresh never arrives in time? → A: Yes, the same as after a re-INVITE carrying the same terms (specs/049 FR-008). The call ends with the session-timer reason when the interval runs out (for `7200`, about 7168 s in). This is new for inbound-answered calls that never had a re-INVITE.
- Q: How much live verification? → A: On the Vodafone rig, the carrier's first `UPDATE` (about 55 s in) is answered `200 OK` and the call carries on, plus one Jio inbound regression call. Re-arming, moving the duty and expiry are covered by unit tests. No hour-long live call.
- Q: Is a served `UPDATE` a target refresh, as a re-INVITE already is? → A: Yes, the same as a re-INVITE. The `200 OK` carries the bridge's `Contact` (RFC 3311 §5.2), and the `UPDATE`'s `Contact` becomes the dialog's remote target for later in-dialog requests (RFC 3261 §12.2). A refused `UPDATE` (`422`, `488`, `481`) changes neither.
- Q: Is an `UPDATE` with an SDP body that describes the unchanged session taken as a refresh, as a re-INVITE with such an offer is? → A: No. Every `UPDATE` with a body is declined `488`, whatever the SDP says (specs/049 FR-007). None has been seen live. Revisit if a carrier sends one.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - The carrier can put an answered call on a session timer (Priority: P1)

An inbound call is answered over IMS and nothing has put it on a session timer. The carrier sends a body-less `UPDATE` asking for one. The bridge agrees on the terms the carrier asks for and answers `200 OK`. From then on the call runs on that session timer, exactly as it would after a re-INVITE carrying the same terms.

**Why this priority**: this is the reported defect, seen live on Vodafone. The bridge advertises both the method and the extension, then refuses the request that uses them. A carrier that cannot put a call on a session timer may end it.

**Independent Test**: on the Vodafone rig, answer an inbound call and keep it up past 60 s without a hold. The carrier's `UPDATE` is answered `200 OK`, carrying `Session-Expires` and, when the carrier refreshes, `Require: timer`, and the call carries on.

**Acceptance Scenarios**:

1. **Given** an answered call with no session timer, **When** the carrier sends a body-less `UPDATE` on that dialog with `Session-Expires: 7200;refresher=uac` and `Supported: timer`, **Then** the bridge answers `200 OK` with `Session-Expires: 7200;refresher=uac`, `Require: timer`, `Supported: timer` and its `Contact`, the `UPDATE`'s `Contact` becomes the target of the call's later in-dialog requests, and the call now expects the carrier to refresh within that interval.
2. **Given** the same call, **When** the `UPDATE` names this bridge as refresher (`refresher=uas`), or the carrier does not list `timer` in `Supported`, **Then** the `200 OK` names this bridge as refresher, carries no `Require: timer`, and the bridge refreshes the session itself before half the interval has passed.
3. **Given** the same call, **When** the `UPDATE` asks for an interval below 90 s, **Then** the bridge answers `422` with `Min-SE: 90`, and the call is left exactly as it was.
4. **Given** the same `Session-Expires` and `Supported`, **When** they arrive once on a body-less `UPDATE` and once on a session-refresh re-INVITE, **Then** the bridge answers both with the same session-timer headers and leaves the call on the same session timer.

---

### User Story 2 - Later refreshes keep the call on its timer, and either side can take the duty over (Priority: P1)

Once a call is on a session timer, the carrier's later body-less `UPDATE`s re-arm it for another full interval. An `UPDATE` can also move the refresh duty to the other side, or end the session timer by leaving out `Session-Expires`.

**Why this priority**: accepting the first `UPDATE` only to end the call when the next one is refused would be worse than today. Today the bridge already refuses an `UPDATE` that moves the refresh duty from itself to the carrier (#250, "the same gap on the other side").

**Independent Test**: in unit tests, run a call through a starting `UPDATE`, a re-arming `UPDATE`, an `UPDATE` that moves the duty each way and an `UPDATE` without `Session-Expires`, checking the answer and the call's session timer after each. Live: a carrier refresh that comes before the interval runs out is accepted, and the call carries on.

**Acceptance Scenarios**:

1. **Given** a call on a session timer with the carrier refreshing, **When** the carrier sends another body-less `UPDATE` with `Session-Expires` before the interval runs out, **Then** the bridge answers `200 OK` and the timer starts a full new interval from that moment.
2. **Given** a call on a session timer with this bridge refreshing, **When** the carrier sends a body-less `UPDATE` naming itself as refresher, **Then** the bridge answers `200 OK` with `Require: timer`, stops sending refreshes of its own, and expects the carrier's.
3. **Given** a call on a session timer with the carrier refreshing, **When** the carrier sends a body-less `UPDATE` naming this bridge as refresher, **Then** the bridge answers `200 OK` without `Require: timer` and takes the refresh duty over.
4. **Given** a call on a session timer, **When** the carrier sends a body-less `UPDATE` without `Session-Expires`, **Then** the bridge answers `200 OK` without `Session-Expires`, and the call is no longer on a session timer (RFC 4028 §9).
5. **Given** an answered call with no session timer, **When** the carrier sends a body-less `UPDATE` without `Session-Expires`, **Then** the bridge answers `200 OK`, and the call stays without one.

---

### User Story 3 - Every refusal of an UPDATE is consistent with what the dialog was told (Priority: P2)

An `UPDATE` the bridge cannot serve is refused with a code that says why, and never with `405`. Once the method is claimed and partly served, a `405` contradicts the dialog's own `200 OK`.

**Why this priority**: none of these refusals has caused a failure. They are protocol correctness for requests that are rare or not yet seen live.

**Independent Test**: unit tests send an `UPDATE` with an SDP offer on the active dialog, an `UPDATE` naming another Call-ID, an `UPDATE` naming the right Call-ID with the wrong tags, and an `UPDATE` with no call up, and check each answer and that the call is untouched.

**Acceptance Scenarios**:

1. **Given** an answered call, **When** the carrier sends an `UPDATE` on that dialog carrying an SDP offer, **Then** the bridge answers `488 Not Acceptable Here`, and the call's media and session timer are untouched.
2. **Given** an answered call, **When** an `UPDATE` names a different Call-ID, or this call's Call-ID with tags that do not match the dialog, **Then** the bridge answers `481 Call/Transaction Does Not Exist`, and the call's session timer is untouched.
3. **Given** no call up, **When** an `UPDATE` arrives, **Then** the bridge answers `481`.
4. **Given** any of the above, **Then** no response to an `UPDATE` is `405`.

---

### Edge Cases

- **Two calls on the line (call waiting, specs/166)**: an `UPDATE` applies only to the dialog it names. The other call's session timer is untouched.
- **A call on hold, or with this bridge's own hold re-INVITE still open**: a body-less `UPDATE` carries no offer, so it cannot collide with an open offer (RFC 3311 §5.2). It is served as on any answered call, and the hold state is untouched.
- **A refresh of this bridge's own still waiting for its answer** when the carrier's `UPDATE` replaces the session timer: the carrier's terms win. The late answer to the bridge's own refresh then changes nothing, and in particular does not end the call.
- **A `refresher` parameter on an `UPDATE` from a carrier that does not list `timer` in `Supported`**: as on the re-INVITE path (RFC 4028 §9, Table 2), the duty falls to this bridge.
- **A `Session-Expires` that cannot be parsed**: treated as absent, as on the re-INVITE path.
- **An `UPDATE` on a call still being set up** (an inbound call still ringing, an outbound call not yet answered): out of scope, and answered as today. The ringing wait already handles requests on its own call's dialog.
- **The carrier's refresh never comes**: the call ends with the session-timer reason when the interval runs out, as it would after a re-INVITE carrying the same terms (specs/049 FR-008). For inbound-answered calls with no re-INVITE this is new behaviour (Clarifications, Q1).

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The bridge MUST answer a body-less `UPDATE` on the dialog of an answered call (matching Call-ID and both dialog tags) as an RFC 4028 session refresh, whether or not the call is on a session timer at the time.
- **FR-002**: The session-timer terms of that answer (the `Session-Expires` value, who refreshes, whether `Require: timer` is included, and the session timer the call carries afterwards) MUST be the ones the bridge uses for a session-refresh re-INVITE carrying the same `Session-Expires` and `Supported` (specs/049, #208/#209). The two paths MUST NOT be able to drift apart.
- **FR-003**: A `200 OK` to such an `UPDATE` MUST carry `Supported: timer` and the same `Contact` the bridge puts on its `200 OK` to a re-INVITE (RFC 3311 §5.2). It MUST carry `Session-Expires` when the `UPDATE` did, and `Require: timer` when the carrier is the refresher.
- **FR-003a**: A served `UPDATE` MUST be a target refresh: its `Contact`, when present, becomes the dialog's remote target, as a re-INVITE's does (RFC 3261 §12.2). An `UPDATE` answered `422`, `488` or `481` MUST NOT change the remote target.
- **FR-004**: An `UPDATE` asking for a session interval below 90 s MUST be answered `422 Session Interval Too Small` with `Min-SE: 90`, and the call MUST be left as it was.
- **FR-005**: A body-less in-dialog `UPDATE` without a usable `Session-Expires` MUST be answered `200 OK`, and the call MUST be left with no session timer afterwards.
- **FR-006**: An `UPDATE` on the dialog of an answered call that carries a body MUST be answered `488 Not Acceptable Here`, even when its SDP describes the unchanged session (unlike a re-INVITE with such an offer). The call's media, hold state and session timer MUST be untouched.
- **FR-007**: An `UPDATE` that names no answered call's dialog (another Call-ID, wrong dialog tags, or no call up) MUST be answered `481 Call/Transaction Does Not Exist` and MUST NOT change any call's session timer. The dialog-tag check from #74 MUST be kept.
- **FR-008**: No response the bridge sends to an `UPDATE` MUST be `405`, except the unchanged answer to an `UPDATE` on an outbound call still being set up (FR-013).
- **FR-009**: The `Allow` stated on the `200 OK` to an inbound INVITE (`UPDATE` included, for Jio) and the `Allow` stated on a `405` to other unserved methods and in REGISTER (`UPDATE` excluded) MUST be unchanged.
- **FR-010**: An `UPDATE` MUST affect only the call whose dialog it names.
- **FR-011**: Every served or refused `UPDATE` MUST be logged at `info`, with the call and the outcome (started, re-armed, duty moved, timer dropped, `422`, `488`, `481`), so a live capture can be matched to what the bridge decided.
- **FR-012**: When the carrier is the refresher and its refresh does not arrive within the agreed interval, the bridge MUST end the call with the session-timer reason, whether the timer was started by an `UPDATE` or by a re-INVITE (specs/049 FR-008).
- **FR-013**: The handling of `UPDATE` on a call still being set up MUST be unchanged.

### Key Entities

- **Session timer of a call**: the agreed interval, who refreshes (this bridge or the carrier) and when the next refresh is due or expected. A call has none or one. A carrier `UPDATE` or re-INVITE can start it, re-arm it, move the duty or drop it.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On the Vodafone rig, an inbound call kept up past 60 s without a hold has the carrier's `UPDATE` answered `200 OK` with `Session-Expires`, and the call carries on.
- **SC-002**: In tests, a call whose carrier refresh does not arrive within the agreed interval is ended with the session-timer reason, whether its session timer was started by an `UPDATE` or by a re-INVITE. The carrier's second refresh, about 60 min into a real call, is not verified live (Clarifications, Q2).
- **SC-003**: An inbound Jio call is still answered and carried, as before.
- **SC-004**: In tests, every one of User Stories 1–3's acceptance scenarios passes, including the one that checks the `UPDATE` path and the re-INVITE path give identical terms.
- **SC-005**: Across the tests and the live calls, no `UPDATE` on an answered call, or naming no call, is answered `405`.

## Assumptions

- The carrier's `UPDATE`s seen so far are body-less, so serving body-less `UPDATE`s covers the observed traffic. Renegotiating SDP over `UPDATE` stays out of scope (specs/049 FR-007).
- The `refresher` parameter on an `UPDATE` is relative to the `UPDATE`'s roles (the carrier is its UAC), as on a re-INVITE from the carrier. Both carry the same mapping.
- When this bridge refreshes, it does so with the `UPDATE` it already sends for a placed call's session timer (specs/049). Vodafone's own use of `UPDATE` shows it accepts the method.
- Changing the out-of-dialog answer from `405` to `481` is a deliberate change in behaviour, matching what a `BYE` naming an unknown dialog already gets (specs/042 MT-08).
- The two `Allow` constants and their Jio-specific comments stay. Only the comment's claim that an arriving `UPDATE` draws a `405` is corrected.
