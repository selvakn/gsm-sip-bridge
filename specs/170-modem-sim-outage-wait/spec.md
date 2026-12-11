# Feature Specification: A Modem Line Rides Out a Brief Modem Outage During a Challenged Refresh

**Feature Branch**: `170-modem-sim-outage-wait`  
**Created**: 2026-12-08  
**Status**: Draft  
**Input**: Live incident of 2026-12-08 (issue draft `tmp/issue-modem-line-sim-outage.md`, defect 1). The card-reader half of this behaviour is #233 (`specs/162-pcsc-card-unreachable`, `specs/163-pcsc-outage-backoff`).

## Background

A modem line reaches its SIM through the modem's serial port (`AT+CSIM`). Its IMS registration is refreshed in place on the live connection. When the network challenges a refresh, the SIM answers in the background while calls carry on.

A card-reader line already handles a SIM it cannot reach at that moment (#233). It puts the same challenge to the card again for a short window. If the card stays out of reach, it keeps the still-valid registration, checks the card locally until the card is back, and then refreshes in place. It re-registers in full only when the registration is about to lapse.

A modem line has none of this. Any failure to get the answer sends it straight to a full registration. On 2026-12-08 the modem and the reader were both unplugged for about 1.5 minutes across the hourly refresh, and the network challenged both refreshes:

- The **card-reader line** kept its registration, placed a call while the card was away, and re-authenticated in place 80 s later.
- The **modem line** found its serial device missing, abandoned a registration that was still valid for about ten more minutes, and started a full registration. That full registration needed the modem too, so it failed. While it waited for the port, the line refused a call. The old binding could not be de-registered. Other faults then kept the line down for about six minutes (see Out of scope).

A modem that briefly disappears (USB re-enumeration, a hub reset, a USB/IP link drop) or stops answering is the modem counterpart of a card that is out of reach. A full registration cannot help while it lasts, and it throws away a working registration and its connection.

## Clarifications

### Session 2026-12-08

- Refinement from planning (research.md D6): a modem line has no configured identity to compare against (it registers as whichever SIM its modem holds), so the local check does not compare IMSIs. A swapped SIM is caught by the network's rejection of the in-place refresh, which already leads to a full registration. FR-009 and the "different SIM" edge case were reworded to match.
- Refinement from planning (research.md D3, D4): "SIM not ready" is detected by asking the modem for its SIM status (`AT+CPIN?`) in the background opener only. `AT+CSIM failed` keeps its meaning as the supervisor's SIM-fault signal and is not "out of reach".
- Refinement from planning (research.md D7): the existing card-reader log lines and the `awaiting-card` status value are reused on modem lines as they are; they speak of "the SIM" and "the card", never of a reader. US3 scenario 1 is met without new wording.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A brief modem outage during a challenged refresh goes unnoticed (Priority: P1)

An operator runs a modem line. The network challenges an ordinary registration refresh. While the SIM is being asked for the answer, the modem is briefly out of reach: its serial device has disappeared, or the port opens but does not answer. The line asks the SIM again with the same challenge, gets the answer once the modem is back, and completes the refresh in place. The registration, the connection and calls are untouched.

**Why this priority**: This is the incident of 2026-12-08 in its most common, shortest form.

**Independent Test**: With a stand-in modem whose port is missing for the first two attempts and then answers, a challenged refresh on a modem line completes in place, with no full registration and no new connection.

**Acceptance Scenarios**:

1. **Given** a modem line whose refresh has been challenged, **When** the modem's serial device is missing on the first attempt and present on the next, **Then** the challenge is answered and the refresh completes in place.
2. **Given** the same, **When** the modem port opens but does not come into step on several attempts, then answers within the retry window, **Then** the refresh completes in place, with no full registration.
3. **Given** the SIM did answer before the modem dropped, so the retried challenge produces a sequence mismatch, **When** the retry completes, **Then** the existing resynchronisation path handles it as for any sequence mismatch.
4. **Given** the SIM answers with an error of its own (authentication failure, an error status word), **When** that answer arrives, **Then** it is handled exactly as today, with no retry.
5. **Given** a call is in progress, **When** any of the above happens, **Then** the call carries on undisturbed.

---

### User Story 2 - A longer modem outage keeps the registration (Priority: P1)

The modem stays out of reach past the retry window, for example while it is re-plugged or its USB link is restored. The line gives up that challenge but keeps its registration, which is still valid, and keeps serving calls on it. It checks the modem locally, with no network traffic, until the modem and its SIM answer. Then it sends a fresh refresh in place, which brings a fresh challenge. It re-registers in full only when the registration is about to lapse, or has lapsed.

**Why this priority**: This is the incident of 2026-12-08 as it happened: an outage of about 1.5 minutes, longer than any retry window, with ten minutes of registration left.

**Independent Test**: With a stand-in modem that is out of reach past the retry window and then comes back, the modem line keeps its registration (no full registration), sends no REGISTER while the modem is out, and sends one fresh in-place REGISTER when it is back.

**Acceptance Scenarios**:

1. **Given** a challenged refresh on a modem line whose modem stays out of reach past the retry window, **When** the window ends with the registration still valid, **Then** the challenge is abandoned, the registration is kept, and no full registration is scheduled.
2. **Given** the line is waiting for the modem, **When** the scheduled "refresh due" check runs, **Then** no new refresh is sent while the modem is out.
3. **Given** the line is waiting for the modem, **When** a local check finds the modem answering with this line's SIM, **Then** one fresh in-place refresh is sent.
4. **Given** no call is in progress, **When** the remaining registration lifetime is under the safety margin or the registration has lapsed, **Then** the line stops waiting and re-registers in full. During a call it keeps waiting, and refreshes in place once the modem is back.
5. **Given** the line is waiting for the modem, **When** anything else ends the registration or forces a full one (P-CSCF failover, the Gm connection declared dead, the network deregistering the line, a zero-lifetime grant, agent shutdown), **Then** the waiting state ends and does not survive into the new registration.
6. **Given** the line is waiting for the modem, **When** calls arrive or are placed, **Then** they are served as usual on the still-valid registration.

---

### User Story 3 - The operator can tell a modem outage from a failed SIM (Priority: P3)

The operator reads the logs and status of a modem line. Each step is visible, as it already is on a card-reader line: the challenge being retried because the modem is out of reach, the line giving up the challenge and waiting, the modem back, and a full registration started because of the margin or a lapse. The last refresh outcome says the line is waiting for its SIM, not a generic "error".

**Why this priority**: It does not change behaviour, but without it an operator cannot tell this feature working from a stuck line.

**Independent Test**: Run the scenarios of User Stories 1 and 2 on a modem line and check that each transition produces its log line and that status shows the waiting state distinctly.

**Acceptance Scenarios**:

1. **Given** each transition above on a modem line, **When** it happens, **Then** one log line names it, worded so that it fits a modem (not "reader"), with no identifiers beyond what existing registration logs carry.
2. **Given** the line is waiting for the modem, **When** status is read, **Then** the last refresh outcome reads as waiting for the SIM, the same value a card-reader line shows.

### Edge Cases

- **The port is locked by another program** (`vowifi-usim-bridge` mid-EAP): the existing bounded wait for a conflicting holder still applies inside each attempt. A lock that outlasts that wait counts as "out of reach" for this feature.
- **The modem comes back with a different SIM** (another IMSI): the local check does not compare identities, because a modem line registers as whichever SIM its modem holds. The in-place refresh is then answered by the new SIM, the network rejects the answer, and the existing rejection path registers in full, as it would today.
- **The modem is back but its channel is out of step** (a reply that belongs to another command, as seen at 14:15:02 on 2026-12-08): this is not "out of reach" and follows today's handling (full registration). Whether a desynchronised channel after re-attach should be retried is left to a follow-up.
- **The modem is back but reports its SIM not ready yet** (busy or still initialising after re-attach): counts as "out of reach", like a card that is present but not yet answering.
- **A hung modem command**: the attempt cannot be cut short. It is abandoned after its bound, and its late answer is discarded. No new attempt or check starts while an abandoned one is still outstanding.
- **The fresh in-place refresh after the modem is back is not challenged**: it completes as an ordinary refresh, and the waiting state ends.
- **The fresh in-place refresh is challenged and the modem drops out again**: User Stories 1 and 2 apply again from the start.
- **The registration lapses, or falls under the margin, while the line waits with a call in progress**: the line keeps waiting, as on a card-reader line.
- **A full registration that fails because the modem is out of reach**: it counts toward the renewal budget exactly as today, so the supervisor's modem recovery (power-cycling the module) still gets its chance.
- **Card-reader lines**: their behaviour is unchanged.

## Requirements *(mandatory)*

### Functional Requirements

**"Modem out of reach"**

- **FR-001**: A modem line's SIM access MUST report a distinct "out of reach" failure for these conditions: the modem's serial device does not exist; the device open did not return in time; the port opened but did not come into step; the port stayed held by another program past the existing wait; the modem reports its SIM as not inserted, busy or not ready.
- **FR-002**: A response from the SIM itself (authentication failure, error status word, sequence mismatch), and an out-of-step reply on an open channel, MUST NOT be reported as "out of reach". They keep today's handling.
- **FR-003**: The "out of reach" failure MUST be recognisable by its type, not its wording. Every existing failure message that existing classifiers depend on (the supervisor's agent-exit classification among them) MUST keep being classified as before. The new failure MUST NOT be taken for a card-reader line's "card unreachable" by anything that is specific to card-reader lines.

**Retrying the challenge (modem lines)**

- **FR-004**: When answering a challenge to a refresh on a modem line meets "out of reach", the line MUST reopen the modem and put the same challenge to the SIM again, repeatedly, within the same bounded retry window as a card-reader line (default 30 s), with an interval between attempts.
- **FR-005**: The retry MUST run off the dispatch loop, so calls, notifications and other signalling keep being served throughout.
- **FR-006**: The deadline by which an unanswered challenge is given up on a modem line MUST be the retry window plus one attempt's bound, not today's ten-minute limit. A single attempt MUST NOT wait for a missing device for longer than the retry interval. An attempt that has reached the SIM (port open and in step, SIM ready, USIM selected) MUST then get the time its AKA commands are allowed (AUTHENTICATE and its GET RESPONSE, each under the AKA budget of #237), even past that deadline, so that a valid answer from a modem back late in the window is not thrown away (review follow-up).
- **FR-007**: A sequence mismatch produced by a retried challenge MUST be handled by the existing resynchronisation path and its existing limit.

**Keeping the registration while the modem is out (modem lines)**

- **FR-008**: When the retry window ends with "out of reach" and the registration is still valid, the modem line MUST abandon the challenge, undo anything staged for it, keep the registration and its connection, and MUST NOT schedule a full registration.
- **FR-009**: While waiting, the line MUST check the modem locally, with no network traffic and no authentication, on the same backoff as a card-reader line (default 5 s, doubling, capped at 60 s). A check succeeds when the modem's port opens, comes into step and reports its SIM ready. Each check MUST be bounded and MUST run off the dispatch loop.
- **FR-010**: Everything else about the waiting state MUST be the card-reader line's, unchanged: no refresh or full registration while waiting except on the margin or a lapse with no call in progress; one in-place refresh when the check succeeds; the state ends on every path that ends or replaces the registration; at most one attempt or check outstanding at a time; shutdown never waits for one.

**Unchanged**

- **FR-011**: A modem line's renewal budget MUST stay as it is: a full registration that fails because the modem is out of reach counts toward it and is classified for P-CSCF failover exactly as today, and the agent still exits after the budget so the supervisor can recover the module.
- **FR-012**: Card-reader lines MUST behave exactly as before.
- **FR-013**: The initial registration at agent start, the SMS sweep, the signal poll and the SMS counter write MUST keep their current open behaviour.

**Observability**

- **FR-014**: Each transition on a modem line MUST log one line: retrying the challenge (with attempt count and the reason), giving up the challenge and waiting, the modem back, and a full registration because of the margin or a lapse. Logs MUST carry no subscriber identifiers beyond what existing registration logs carry.
- **FR-015**: The last-refresh outcome in status (`last_refresh:` in `vowifi-status`) MUST show the waiting state as it does on a card-reader line. No new status line, metric or alert is added.

### Key Entities

- **Modem-out-of-reach failure**: a failure of a modem line's SIM access meaning "the modem or its SIM could not be reached", as opposed to "the SIM answered with an error" or "the channel is out of step". Recognised by type.
- **SIM out of reach (line-level)**: "card unreachable" on a card-reader line, "modem out of reach" on a modem line. The retry window and the waiting state act on it the same way for both.
- **Challenge retry window, waiting state, safety margin**: as defined in `specs/162-pcsc-card-unreachable`, now applied to modem lines too.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A challenged refresh during which a modem line's modem is missing for 2 s completes in place, with zero full registrations and zero new Gm connections.
- **SC-002**: A modem outage of any length shorter than the registration's remaining lifetime minus the safety margin ends with the original registration and connection still in use, and zero full registrations.
- **SC-003**: While the modem is out and the registration is still valid, zero REGISTER requests are sent, and calls on the line are served. After the modem is back, exactly one in-place REGISTER is sent.
- **SC-004**: Replaying the 2026-12-08 incident live (modem unplugged for about 1.5 min across a challenged hourly refresh) ends with the modem line re-authenticated in place, with no full registration and no agent restart.
- **SC-005**: Every existing automated test of card-reader lines, of modem renewal-budget behaviour and of failure classification passes without changing its expectations.
- **SC-006**: Each scenario under User Stories 1 and 2 on a modem line is covered by a deterministic automated test that finishes in under a second, without hardware.

## Assumptions

- **The carrier challenges hourly refreshes on the reference setup.** Both lines were challenged on 2026-12-08, so SC-004 can be verified live by unplugging the modem just before a refresh.
- **Reopening the modem and putting the same challenge again is safe**, for the reason it is on a card-reader line: if the SIM did answer before the modem dropped, its sequence number has moved on, and the retry produces a sequence mismatch, which the network resolves with a fresh challenge.
- **A local check of a modem line is opening its port, bringing it into step and confirming that the SIM in it has this line's IMSI.** It needs no authentication and does not change the SIM's state.
- **The retry window, interval, check backoff and safety margin are the card-reader defaults.** One set of values for both kinds of line keeps the behaviour and tests uniform.
- **VoLTE lines share the refresh path and get the same behaviour.** They are modem lines too. On a VoLTE line the modem also carries the IMS connection, so an outage long enough to matter takes the connection down as well; the existing Gm-liveness path then forces a full registration, which ends the waiting state (FR-010). Waiting therefore costs a VoLTE line nothing it would not lose anyway.
- **The renewal budget stays for modem lines**, because power-cycling the module is a real remedy for a modem that is attached but wedged. That differs from #233, where the remedy did nothing for a reader.
- **Out of scope**:
  - A stranded AT worker that keeps the port's lock for the life of the agent (defect 2 of the issue draft).
  - A full registration's port wait blocking the dispatch loop (defect 3).
  - A modem that is missing when the agent starts.
  - Operator configuration of the windows and backoffs.
