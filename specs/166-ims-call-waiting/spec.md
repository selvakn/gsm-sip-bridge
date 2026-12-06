# Feature Specification: Call Waiting on a VoWiFi/VoLTE Line

**Feature Branch**: `166-ims-call-waiting`  
**Created**: 2026-11-29  
**Status**: Draft  
**Input**: GitHub issue #217. A user on a call through a bridged VoWiFi line gets a second call. Answering it fails with "service not available". They expect the first call to go on hold, the two calls to be swappable, and a merge to be possible. #222 (PR for #221) made the bridge follow a hold the *carrier* sends; it does not cover a hold from the phone side, or a second call at all.

## Background

Each VoWiFi/VoLTE line is joined to the phone or PBX by two agents: Agent A holds the carrier's IMS registration and the carrier leg of a call, Agent B places the matching call to the phone/PBX. Today the whole path allows **one call per line**, by design (specs/017 FR-006: a second call is "refused as busy rather than queued"):

- A second call from the carrier, while a call is up or still ringing, is declined `486 Busy Here`. The phone never sees it. The second caller gets whatever the carrier does with a busy line (busy tone, a "not reachable" announcement, voicemail).
- A second dial-out from the phone/PBX while a call is up is refused `503 Service Unavailable`. Many phones show this as "service not available", which matches the report.
- A hold from the phone/PBX on a bridged call is accepted locally by Agent B, but the carrier is never told. The carrier leg keeps running as if nothing happened.

A handset on the same SIM would ring the second call as a waiting call (3GPP TS 24.615 Communication Waiting), hold the first, and let the user swap between them. The bridge should let the phone or PBX behind it do the same.

## Clarifications

### Session 2026-11-29

- Q: Which transports? → A: IMS only (VoWiFi and VoLTE). The circuit-switched (GSM modem) path stays at one call per line.
- Q: How many calls per line? → A: Two: one active and one waiting or held. A third is refused `486 Busy Here`.
- Q: Which directions? → A: Both. A second call from the carrier rings the phone, and a second dial-out from the phone is placed.
- Q: Is a hold from the phone/PBX passed to the carrier? → A: Yes. The carrier leg is put on hold and resumed with the phone's leg, and nothing is sent toward the carrier while it is held.
- Q: Merge / conference? → A: Out of scope for the bridge. The phone or PBX mixes the two calls itself. The bridge guarantees only that both calls can be up and not held at the same time.
- Q: How does the waiting call reach the phone? → A: As a new, independent call to the same destination a lone call would ring. The phone's own call-waiting handling deals with it.
- Q: Does call waiting apply before the first call is answered? → A: No. A second call while the first is still ringing or being placed is refused `486`, as today (FR-020).
- Q: Is hold propagation tied to the call-waiting setting? → A: No. It applies to every IMS call, with its own setting, on by default, so a single call's hold works too and a carrier that mishandles it can be opted out (FR-008).
- Q: On by default? → A: No. A configuration setting, off by default. With it off, behaviour is as today, except that a second dial-out refused because the line is busy gets `486 Busy Here` instead of `503`.
- Q: Where do the call-waiting and hold-propagation settings live? → A: Each has a global default for all IMS lines and a per-line override, so one carrier's line can be opted out alone (FR-021).
- Q: Which line does a second dial-out use on a multi-line install? → A: A fully idle line first, as today; a busy line's second slot only when no line is idle. This keeps second slots free for incoming waiting calls; the consult call may then show a different caller ID (FR-013).
- Refinement from planning (research.md D9): a `sendonly` hold means the holder still sends. That is how a PBX's hold music reaches the far party. So the bridge mirrors the phone/PBX's hold direction toward the carrier rather than sending nothing: `sendonly` keeps the PBX's audio flowing toward the carrier and stops the far party's; `inactive` stops both. US2 scenarios 1 and 4, FR-008, FR-010 and the hold-state entity were reworded to match.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A second incoming call rings as a waiting call (Priority: P1)

A user is on an answered call through a bridged VoWiFi or VoLTE line. Someone else calls the same number. Instead of the second caller getting a busy line, the user's phone rings with a second call while the first carries on. The second caller hears ringing. The user answers it (their phone holds the first call), talks, hangs up, and returns to the first call.

**Why this priority**: This is the reported failure, and the rest of the feature builds on a line carrying two calls at once.

**Independent Test**: With call waiting on, place call 1 to the line and answer it on the phone, then place call 2 to the line. The phone rings with call 2, call 1's audio is undisturbed while it rings, call 2 can be answered and carries two-way audio, and hanging up call 2 leaves call 1 up.

**Acceptance Scenarios**:

1. **Given** call waiting is on and a line has one answered call (not one still ringing, FR-020), **When** the carrier offers a second call to the line, **Then** the bridge rings the phone/PBX with it as a separate call, and tells the carrier it is alerting as a waiting call (TS 24.615).
2. **Given** a waiting call is ringing, **When** the phone answers it, **Then** the second call is connected end to end with two-way audio, and the first call stays up.
3. **Given** a waiting call is ringing, **When** the second caller hangs up first, **Then** the phone stops ringing and the first call is unaffected.
4. **Given** a waiting call is ringing, **When** the phone declines it, or does not answer before the usual no-answer time, **Then** the carrier is answered exactly as for a lone call declined or unanswered today, and the first call is unaffected.
5. **Given** two calls are up, **When** either party ends either call, **Then** only that call ends.
6. **Given** two calls are up or one is up and one ringing, **When** the carrier offers a third call, **Then** it is declined `486 Busy Here` and both calls are unaffected.
7. **Given** call waiting is off, **When** the carrier offers a second call, **Then** it is declined `486 Busy Here`, as today.

---

### User Story 2 - A hold from the phone reaches the carrier (Priority: P1)

The user's phone puts a bridged call on hold, because the user answered a waiting call, pressed hold, or swapped calls. The bridge puts the carrier leg on hold the same way, so the far party gets the PBX's hold music, or the carrier's own treatment, and never the user's live audio. When the phone resumes the call, the carrier leg is resumed and two-way audio returns.

**Why this priority**: Without it, swapping between two calls leaves the held party connected to a live upstream path, and the carrier sees a call that never holds. Swapping (User Story 3) depends on it.

**Independent Test**: With call waiting off and hold propagation on, on one answered bridged call, have the phone hold it and resume it. The carrier leg is held in the direction the phone asked for, no live audio from the phone's side reaches the far party while held (only hold music, if the PBX sends any), and two-way audio returns after resume.

**Acceptance Scenarios**:

1. **Given** hold propagation is on (the default) and an answered bridged call, **When** the phone/PBX holds it, **Then** the bridge holds the carrier leg in the same direction: a `sendonly` hold keeps passing on what the phone/PBX sends (its hold music) and stops the far party's audio; an `inactive` hold stops both.
2. **Given** a held call, **When** the phone/PBX sends hold treatment (music on hold), **Then** the far party hears it, if the carrier passes it.
3. **Given** a held call, **When** the phone/PBX resumes it, **Then** the bridge resumes the carrier leg and two-way audio returns within 2 seconds.
4. **Given** the carrier refuses the hold, **When** the refusal arrives, **Then** the call stays up, the phone's leg stays held, and the bridge still sends toward the carrier only what the phone's hold direction allows. The refusal is logged.
5. **Given** the bridge and the carrier change the session at the same moment (a collision), **When** this is detected, **Then** the bridge retries as SIP prescribes, and the call ends up in the state the phone last asked for.
6. **Given** the carrier holds and resumes a call itself (#222), **When** the phone also holds it, **Then** each side's hold is kept independently. The call carries audio only while neither side holds it.

---

### User Story 3 - Swap between two calls (Priority: P2)

With two calls up on one line, the user swaps between them from the phone. Each swap holds one call and resumes the other, so the user always talks to exactly the call they picked, and the other party is on hold.

**Why this priority**: It is what call waiting is for once both calls are up, but it needs only Stories 1 and 2 to work. No new bridge behaviour is added beyond them.

**Independent Test**: With two calls up on one line, swap five times. After each swap, only the selected call has two-way audio, and the other is held at the carrier.

**Acceptance Scenarios**:

1. **Given** two calls are up, one held, **When** the phone swaps, **Then** the held call resumes and the other is held, at the carrier as well as at the phone.
2. **Given** two calls are up, **When** the phone or PBX takes both off hold and mixes them itself (a local three-way call), **Then** both calls carry two-way audio at the same time.

---

### User Story 4 - A second dial-out on a busy line (Priority: P2)

The user is on a call through a line and dials a second number from the phone, for example to consult someone before swapping back. With call waiting on, the bridge places the second call through the same line, and the phone holds the first.

**Why this priority**: It is the outbound half of the same handset behaviour, and needed for a phone-side merge or consult. Less common than an incoming waiting call.

**Independent Test**: With call waiting on and one call up on a line with no other line idle, dial a second number from the phone. It is placed through that line, connects with two-way audio, and the first call stays up.

**Acceptance Scenarios**:

1. **Given** call waiting is on, one call up on a line, and no other eligible line idle, **When** the phone dials out, **Then** the second call is placed through the line with one call.
2. **Given** call waiting is on and another eligible line is fully idle, **When** the phone dials out, **Then** the idle line is used, as today.
3. **Given** a line already carries two calls, **When** the phone dials out and no other line can take it, **Then** the dial-out is refused `486 Busy Here`.
4. **Given** call waiting is off, **When** the phone dials out while every eligible line is busy with a call, **Then** the dial-out is refused `486 Busy Here` (not `503`). When no line is registered or reachable, the refusal stays `503`, as today.

---

### Edge Cases

- **Second call while the first is still ringing or still being placed:** declined `486 Busy Here` (FR-020), as today, so a line never rings the phone twice at once.
- **The phone rejects the waiting call** because its own call waiting is off: the carrier gets the same answer a phone rejection gets today for a lone call. The first call is unaffected.
- **The phone hangs up the active call while the other is held:** the held call stays held until the phone resumes it or either party hangs up. The bridge does not resume it on its own.
- **The carrier's tunnel or registration is lost, or the line is rebuilt, during two calls:** both calls end, each recorded as it would be alone.
- **A registration refresh, SMS, or other work deferred "while a call is up"** is deferred while either call is up, and runs once the line has no call.
- **One call is on the AMR pass-through (forwarded) media path:** each call follows the same media-path rules a lone call would. A hold that the forwarded path cannot carry is handled as for any re-offer it cannot carry today.
- **DTMF:** digits pressed during a call reach only that call's far party, never the other call's.
- **Status, web UI and call history** show both calls, each with its own state (ringing, active, held), and record each as a separate call.
- **The carrier does not offer a second call at all**, because network call waiting is deactivated for the subscription: the bridge sees nothing to act on. Turning network call waiting on is out of scope.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The bridge MUST provide a call-waiting setting for VoWiFi/VoLTE lines, off by default. With it off, the number of calls per line and their handling MUST be unchanged, except as FR-014 states. Hold propagation (FR-008 to FR-012) has its own setting and does not depend on this one.
- **FR-002**: With call waiting on, a line MUST be able to carry two calls at once, in any combination of incoming and outgoing. A third call offered by either side MUST be refused `486 Busy Here` without disturbing the two in progress.
- **FR-003**: With call waiting on, a call the carrier offers to a line that has one answered call MUST be offered to the phone/PBX as a new, independent call, to the destination a lone incoming call on that line would ring, with the same caller identity and caller name.
- **FR-004**: While the phone/PBX is alerted for a waiting call, the bridge MUST tell the carrier it is alerting as a waiting call, as TS 24.615 describes for a UE.
- **FR-005**: The outcome of a waiting call (answered, declined, unanswered, cancelled by the caller) MUST be reported to the carrier and recorded exactly as it is for a lone call with the same outcome.
- **FR-006**: Ending, holding or resuming one call MUST NOT change the audio, signalling or state of the other call on the same line.
- **FR-007**: Each call's audio and digits MUST go only between that call's phone/PBX leg and that call's carrier leg.
- **FR-008**: When the phone/PBX holds a bridged call, the bridge MUST hold the carrier leg in the direction the phone/PBX asked for, and until it resumes MUST send toward the carrier only what that direction allows: what the phone/PBX sends for a `sendonly` hold (its hold music), nothing for an `inactive` one. Digits are never sent toward a held carrier leg. This applies to every IMS call, whether or not call waiting is on, and is governed by its own hold-propagation setting, on by default. With that setting off, a phone/PBX hold stays local, as today.
- **FR-009**: When the phone/PBX resumes a held call, the bridge MUST resume the carrier leg, and two-way audio MUST return.
- **FR-010**: If the carrier refuses a hold or resume, the call MUST stay up, the refusal MUST be logged, and the bridge MUST still apply the phone/PBX's hold direction to what it sends toward the carrier.
- **FR-011**: A session-change collision with the carrier MUST be resolved by retrying as SIP prescribes, ending in the state the phone/PBX last asked for.
- **FR-012**: A hold the carrier sends (#222) and a hold the phone/PBX sends MUST be tracked independently. Audio MUST flow in a direction only when neither side's hold stops it.
- **FR-013**: With call waiting on, a dial-out from the phone/PBX MUST prefer a fully idle eligible line, as today, and MUST use a line carrying one call only when no eligible line is fully idle. It MUST NOT prefer the line of the phone's current call; a consult call on a multi-line install may therefore leave from a different line, with that line's caller identity.
- **FR-014**: With call waiting on or off, a dial-out refused because every eligible line is busy with calls MUST be refused `486 Busy Here`. A dial-out refused because no line is registered or reachable MUST stay `503`, as today.
  - *Narrowed by specs/168-line-did (2026-12-05)*: `486` applies only to a handset registered in SIP server mode. A PBX trunk gets `503` when every line is busy, so it can try its next trunk (specs/168-line-did research D2).
- **FR-015**: Work deferred today while a line has a call (registration refresh rules, SMS handling, line rebuilds, P-CSCF and tunnel recovery decisions) MUST treat a line with any call in progress as having a call, and MUST resume only when no call is left.
- **FR-016**: Status output, the web UI, metrics and call history MUST show each call on a line separately, with its own state, including whether it is held.
- **FR-017**: Losing the carrier connection, registration or tunnel, or rebuilding the line, MUST end every call on the line, each recorded as it would be alone.
- **FR-018**: Logs MUST say when a call is offered as a waiting call, when it is refused because the line is full, and each hold and resume sent to or refused by the carrier, with which call it concerns.
- **FR-019**: The circuit-switched (GSM modem) path MUST be unchanged.
- **FR-020**: Call waiting MUST apply only once a line's call is answered. A call offered by either side while the line's only call is still ringing or still being placed MUST be refused `486 Busy Here`, as today.
- **FR-021**: The call-waiting setting (FR-001) and the hold-propagation setting (FR-008) MUST each have a global default covering every VoWiFi/VoLTE line and an optional per-line override. A line's override, when present, MUST win over the global default; a line without one MUST follow it.

### Key Entities

- **Line call slots**: the calls a VoWiFi/VoLTE line currently carries, at most two with call waiting on, one otherwise. Each has its own carrier leg, phone/PBX leg, media path, and state.
- **Call hold state**: per call, the direction the phone/PBX side asked for and the direction the carrier side asked for, kept separately, together deciding which audio directions flow.
- **Waiting call**: a call offered to a line that already has an answered call; differs from a lone call only in how it is alerted toward the carrier.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: With call waiting on, a second call to a line with an answered call rings the phone in 100% of attempts on each tested carrier (Jio, Vodafone; VoWiFi, and VoLTE where the rig supports it), instead of being refused.
- **SC-002**: While a waiting call rings, is answered, and is ended, the first call has no audible gap longer than 500 ms.
- **SC-003**: In five consecutive swaps between two calls, after every swap only the selected call has two-way audio and the other is held at the carrier, with audio back within 2 seconds of the swap.
- **SC-004**: With call waiting and hold propagation both off, every existing call-handling test passes unchanged except the `503`→`486` change of FR-014.
- **SC-005**: A user who dials a second number from the phone while a call is up and every line is busy sees "busy", not "service not available".
- **SC-006**: Live-verified on at least one carrier with a phone that has its own call-waiting and swap support: incoming waiting call, swap, phone-side hold and resume, second dial-out, and a phone-side three-way mix.

## Assumptions

- The carrier offers a second call to a registered line when its network call waiting is active for the subscription, the default on Indian carriers. Activating network call waiting (for example by supplementary-service code) is out of scope.
- The phone or PBX behind the bridge has its own call-waiting, hold and swap handling, and holds a call by re-offering it as held, the normal SIP way. A PBX that plays hold music without signalling a hold is supported, but the carrier leg is then not held.
- Merging calls into a conference is done by the phone or PBX. Carrier-hosted conferencing (TS 24.147) is out of scope.
- The two calls on a line are on the same registration and the same tunnel, so they share its failures (FR-017).
- The "no-answer time" and decline mapping for a waiting call are the ones in force today for a lone call (`486` for a human decline, `480` otherwise).
- The VoLTE host-side bridge and the VoWiFi bridge share Agent A/B, so both transports get the feature together. Live VoLTE testing depends on a rig that can run host-side VoLTE (see the Vodafone 403 caveat).
- Specs/017 FR-006 ("a second concurrent call is refused as busy") stays in force with call waiting off, and is superseded on a line with call waiting on.
