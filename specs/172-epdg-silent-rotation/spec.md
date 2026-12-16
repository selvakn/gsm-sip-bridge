# Feature Specification: Move a VoWiFi line off an ePDG that stopped answering

**Feature Branch**: `172-epdg-silent-rotation`
**Created**: 2026-12-16
**Status**: Implemented, startup path live-verified 2026-12-16
**Input**: GitHub #278, "VoWiFi line stays down forever when the pinned ePDG stops answering IKE"

## Background

On 2026-12-15 (IST) a Jio container came up at 11:27 with the ePDG name
resolving to one address, which never answered `IKE_SA_INIT`. charon
retransmitted to it for 7.5 hours. A manual restart at 19:00 resolved the
name to a different address and the line came up at once.

Three things kept it down:

1. The address was resolved once at line start and baked into the line's
   swanctl connection (`remote_addrs`). Nothing resolved it again.
2. The half-open check (`specs/100` R6) counted charon's own `generating` and
   `retransmit` lines as IKE activity. charon writes those every time it
   resends, so an ePDG that never answered never looked stuck.
3. Even a rebuild would have gone to the same address.

Spec 100 had put "re-resolving or re-selecting the ePDG" out of scope; this
feature takes it on.

## User Scenarios & Testing

### User Story 1 — A line whose ePDG never answers comes up on another one (P1)

A line starts, or rebuilds, on an ePDG address that does not answer IKE. The
supervisor notices within about 200s of silence, resolves the ePDG name again,
and moves the line to another address the name gives.

**Acceptance Scenarios**

1. **Given** a half-open IKE_SA that has received nothing from the ePDG for
   more than 200s, while charon keeps retransmitting, **When** the next probe
   runs, **Then** the IKE_SA is terminated and re-initiated, as a stuck
   negotiation.
2. **Given** that rebuild, and the ePDG name now gives a different address,
   **Then** the line's connection file names the new address and is reloaded
   before the re-initiate.
3. **Given** a name with several addresses, **When** each in turn goes silent,
   **Then** the line tries each one never tried before, in resolver order,
   then the one that went silent longest ago; it never re-picks the address
   that has just gone silent while another exists.
4. **Given** a half-open IKE_SA the ePDG keeps answering (an EAP-AKA exchange
   in progress), **Then** it is left to charon however long it takes.

### User Story 2 — Configured and single-address ePDGs are unchanged (P2)

1. **Given** `[vowifi].epdg_ip` is set, **Then** the line never moves; the
   stuck rebuild retries the same address, and says so.
2. **Given** a name that gives only the silent address, **Then** the rebuild
   retries it and says the name gave no other.
3. **Given** the re-resolution fails, **Then** the addresses from the previous
   lookup are rotated over.

### Edge Cases

- A move whose file cannot be written, or that charon does not load, is undone:
  the line stays on, and the file names, the address charon runs to.
- In steady state the underlay guard (specs/100) still holds the rebuild while
  the ePDG is silent, for at most its 15-minute bound; the move happens on the
  pass after the hold.
- A no-route hold that ends re-initiates without moving: the address was not
  at fault.
- Sibling lines on the same ePDG move independently, each on its own silence.

## Requirements

- **FR-001**: Only IKE messages received from the ePDG (`parsed` lines) count
  as activity for the half-open check. charon's own sends and retransmits do
  not.
- **FR-002**: When a half-open IKE_SA is declared stuck, in the establish loop
  or in steady state, the line resolves its ePDG name again and moves to another
  address (US1 AS3) between the terminate and the re-initiate.
- **FR-003**: The move rewrites the line's connection file and reloads charon's
  connections, and is undone if either fails.
- **FR-004**: A configured `[vowifi].epdg_ip` is never moved.
- **FR-005**: Everything that reads the line's ePDG address (the underlay route
  check, the sibling-evidence map, the hold log line) reads the current one,
  and steady state starts on the address the establish loop ended on.
- **FR-006**: Each move is logged with the old address, the new one and the
  name.

## Success Criteria

- **SC-001**: A line started on an ePDG address that never answers, whose name
  gives another address that works, registers within about 5 minutes, with no
  restart (was: never, until a manual restart).
- **SC-002**: No change for a line whose ePDG answers.

## Out of scope

- A new alert while the ePDG stays silent (#278 lists it as optional). The
  existing `tunnel_failure` alert still fires for the line.
- Bypassing the underlay hold in steady state to move sooner.
