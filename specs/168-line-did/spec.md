# Feature Specification: A DID per VoWiFi/VoLTE Line, for Inbound Routing and Dial-Out Line Choice

**Feature Branch**: `168-line-did`
**Created**: 2026-12-05
**Status**: Implemented (spec written after the implementation, see tasks.md Deviations)
**Input**: "Add a DID number to a line's parameters. It works in both directions. On an inbound call the number goes to the PBX as the DID, so FreePBX can tell the lines apart and route calls from different external lines to different internal destinations. On a dial-out, this number, not the IMSI, finds the external line to use. If no line has the number, line choice stays as it is. If several lines have it, the first one that is up and idle is used. If all of them are busy, the PBX gets `503 Service Unavailable`, so it can move on to another trunk if it has one. If neither the global destination nor the line's DID is set, inbound calls are routed as before: the line's own number first, and the caller's number when the line's is unknown."

## Background

A bridge with several VoWiFi or VoLTE lines registers to the PBX as one SIP trunk. Before this change:

- **Inbound**: every line's calls reached the PBX with the same Request-URI user whenever `[bridge].sip_destination` was set (on the test rig, `999`). The PBX could not tell which external line a call came in on, so it could not route the lines to different destinations. Without `sip_destination`, the Request-URI carried the line's own number (its configured `msisdn`), and without one the caller's number, which tells the PBX nothing about the line. The line's own number is the SIM's MSISDN, which an operator may not want as a routing key.
- **Outbound**: a dial-out went out on the first idle line. The PBX had no way to ask for a particular line.

FreePBX already has a natural place for a per-line key in both directions: the DID of an inbound route, and the outbound caller ID of an extension, route or trunk. One number per line, configured on the bridge, covers both.

## Clarifications

### Session 2026-12-05

- Q: Where does the PBX put the DID on a dial-out? → A: In the caller ID, the user part of the INVITE's `From`. FreePBX sets it from an extension's Outbound CID, an outbound route's Route CID or a trunk's Outbound CallerID. No new header and no dial prefix.
- Q: Which lines can have a DID? → A: VoWiFi and VoLTE lines only (`[[vowifi.line]]`, `[[volte.line]]`). Circuit-switched lines have no per-line configuration and are left as they are.
- Q: What does a line's DID take precedence over on inbound calls? → A: Over everything, `[bridge].sip_destination` included. A line without a DID is routed exactly as before.
- Q: Is the DID matched exactly? → A: Yes, apart from a leading `+`, which is ignored on both sides. A caller ID that only contains a DID, or is contained in one, does not match.
- Q (after the PR review): Should a dial-out with every line busy answer `503` only when a DID chose the lines? → A: No, by mode instead. A PBX trunk gets `503` whenever every line it may use is busy, with or without a DID: the called party is not busy, the bridge has no free channel (Q.850 cause 34, which RFC 3398 maps to `503`), and FreePBX then tries the route's next trunk. A handset registered in SIP server mode keeps `486 Busy Here` (specs/166 FR-014), since it has no other trunk and shows `486` as busy. "No line registered or reachable" stays `503` in both modes. This narrows specs/166 FR-014 to SIP server mode.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - The PBX can tell which line an inbound call came in on (Priority: P1)

An operator gives each line its own DID in the bridge's configuration. A call that arrives on a line reaches the PBX with that line's DID as the called number, so the PBX's inbound routes send each line's calls to their own destination.

**Why this priority**: without it, a multi-line bridge with a fixed destination is one undifferentiated trunk on the PBX side. This is the most common request for a multi-SIM setup.

**Independent Test**: give two lines different DIDs, call each line from an outside phone, and check the called number the PBX receives for each.

**Acceptance Scenarios**:

1. **Given** a line with `did = "901"` and `[bridge].sip_destination = "999"`, **When** a call arrives on that line, **Then** the PBX receives an INVITE whose Request-URI user is `901`.
2. **Given** a line with `did = "+919000000001"`, **When** a call arrives on it, **Then** the Request-URI user is `919000000001`, with the leading `+` removed, as for every other destination.
3. **Given** a line without a DID, **When** a call arrives on it, **Then** the Request-URI user is chosen as before: `[bridge].sip_destination` if set, else the line's own number, else the caller's number.
4. **Given** two lines with different DIDs, **When** calls arrive on both at once, **Then** each reaches the PBX with its own line's DID.

---

### User Story 2 - The PBX can choose the line of a dial-out (Priority: P1)

The PBX presents a line's DID as the caller ID of a dial-out. The bridge places the call only on the lines with that DID, the first one that is up and idle first. A dial-out whose caller ID is no line's DID is placed as before.

**Why this priority**: it is the other half of the same request: a PBX that routes inbound calls per line also needs to send each line's dial-outs out on it.

**Independent Test**: from the PBX, dial out once with each line's DID as caller ID and check which line carried each call; dial out once with a caller ID that is no line's DID and check that the usual line choice applies.

**Acceptance Scenarios**:

1. **Given** line A with DID `901` and line B with DID `902`, both idle, **When** a dial-out arrives with caller ID `902`, **Then** it is placed on line B.
2. **Given** the same lines, **When** a dial-out arrives with caller ID `+902` or `902` against a DID written `+902`, **Then** it matches; a leading `+` is ignored on both sides.
3. **Given** the same lines, **When** a dial-out arrives with a caller ID that is no line's DID (for example `9020`, `02` or an extension number), or with no caller ID, **Then** every line is a candidate, exactly as before this feature.
4. **Given** two lines that share DID `901` and the first is busy, **When** a dial-out arrives with caller ID `901`, **Then** it is placed on the second.
5. **Given** a dial-out placed on a line chosen by DID, **Then** the dialled number reaches the carrier unchanged, and the carrier presents the SIM's own number to the called party, as for any dial-out.

---

### User Story 3 - A PBX can fall back to another trunk when the chosen lines are all busy (Priority: P2)

When every line with the requested DID is busy or out of service, the bridge refuses the dial-out with `503 Service Unavailable` instead of placing it on some other line. The same holds for any dial-out from a PBX whose every line is busy. FreePBX treats `503` as "try the route's next trunk".

**Why this priority**: it matters only when the chosen lines are saturated, and only to a PBX with a second trunk on the route.

**Independent Test**: in unit tests, refuse a dial-out whose DID lines are all busy and check the status; live, occupy the line with a DID and dial out with that DID again.

**Acceptance Scenarios**:

1. **Given** the only line with DID `902` is busy with a call and has no free call-waiting slot, **When** a dial-out arrives with caller ID `902`, **Then** it is refused `503`, and no other line is tried.
2. **Given** the lines with the requested DID are all out of service (not registered), **When** the dial-out arrives, **Then** it is refused `503`, as an out-of-service refusal always was.
3. **Given** every line is busy and the dial-out's caller ID is no line's DID, **When** it comes from a PBX trunk, **Then** it is refused `503`; **When** it comes from a handset registered in SIP server mode, **Then** it is refused `486 Busy Here`, as specs/166 made it.
4. **Given** call waiting is on and the line with the requested DID has one answered call, **When** the dial-out arrives, **Then** it is placed on that line's second slot before any refusal, as it would be without a DID.

---

### User Story 4 - The operator can see each line's DID (Priority: P3)

The web UI shows each line's DID on its tile, so an operator can check which DID is in effect without reading the configuration.

**Why this priority**: convenience; routing works without it.

**Independent Test**: open the web UI and check each line's tile.

**Acceptance Scenarios**:

1. **Given** a VoWiFi or VoLTE line with a DID, **Then** its tile shows a **DID** row with the full value, in the same style as the rows below it.
2. **Given** a line without a DID, or a circuit-switched line, **Then** its tile has no DID row.
3. **Given** the DID shown, **Then** it is the value the line's SIP side actually routes by, not a separate reading of the configuration.

---

### Edge Cases

- **A modem line matched by `modem_port` only** (no USB serial, for example over USB/IP): the DID still applies, unlike `msisdn`'s web UI override, which needs `modem_serial`.
- **A modem's card id changes** (it is derived from the USB path): the DID follows the configuration entry, not the card id.
- **A `modem_port` that changes after re-enumeration**: the entry matches no modem, and the line comes up through auto-discovery without a DID (and is reported by `[alerts.line_discovery_failed]` if enabled).
- **Several lines share a DID**: they form a group; a dial-out with that DID uses the first idle one, and inbound calls on any of them reach the PBX with the same DID.
- **The PBX cancels a dial-out before it is answered**: the attempt is abandoned on the chosen line, the carrier leg is cancelled, and no other line is tried.
- **A configuration with a DID read by a release that predates this feature**: refused as an unknown key, so the operator must upgrade before adding `did`.
- **SIP server mode (`[sip_server]`)**: `did` has no effect. The phone-facing registrar's routing (`P-Called-Party-ID`) is unchanged and still uses the line's own number. A registered handset's dial-out is never narrowed by DID, even when its account name equals a line's DID, and the web UI shows no DID.
- **A DID removed while the daemon keeps running**: when the line's SIP agent restarts without it, the tile stops showing it.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: An operator MUST be able to give each VoWiFi line (`[[vowifi.line]]`) and each VoLTE line (`[[volte.line]]`) an optional `did`.
- **FR-002**: A `did` MUST be an optional `+` followed by 1 to 32 digits. Any other value MUST be refused at startup with an error naming the key (`vowifi.line.did` or `volte.line.did`).
- **FR-003**: An inbound call on a line with a DID MUST reach the PBX with the DID, minus a leading `+`, as the Request-URI user, ahead of `[bridge].sip_destination`.
- **FR-004**: An inbound call on a line without a DID MUST be routed exactly as before: `[bridge].sip_destination`, then the line's own number, then the caller's number.
- **FR-005**: The caller's number MUST still reach the PBX in the same headers as before (`P-Asserted-Identity`, `X-GSM-Caller-ID`), whatever the Request-URI.
- **FR-006**: A dial-out whose caller ID (the user part of `From`) equals a line's DID, ignoring a leading `+` on either side, MUST be placed only on the lines with that DID, in line order, using the first that is up and idle.
- **FR-007**: A dial-out whose caller ID is no line's DID, or which has no caller ID, MUST be placed as before, on any line.
- **FR-008**: When every line a dial-out may use is busy, the dial-out MUST be refused `503 Service Unavailable` on a PBX trunk, whether or not a DID chose the lines, and `486 Busy Here` to a handset registered in SIP server mode. An out-of-service refusal (no idle line) MUST stay `503` in both modes.
- **FR-009**: Call waiting MUST apply to lines chosen by DID as to any line: a free second slot is used before the dial-out is refused.
- **FR-010**: The dialled number MUST reach the carrier unchanged.
- **FR-011**: The web UI MUST show a line's DID on its tile, in full, reported by the process that routes by it. A line whose SIP agent routes by no DID (none configured, or SIP server mode) MUST show none, including after a DID shown earlier was removed.
- **FR-012**: A DID MUST reach the SIP side through the line table (VoWiFi) or line manifest (VoLTE) on every path that rebuilds a line, so a restarted agent keeps it.
- **FR-013**: Circuit-switched lines and SIP server mode MUST be unchanged, in both directions: in SIP server mode a dial-out's `From` user MUST NOT choose its lines.
- **FR-014**: When a dial-out's lines were chosen by DID, the bridge MUST log it at `info` with the caller ID and the number of candidate lines.

### Key Entities

- **Line DID**: an optional number on a VoWiFi or VoLTE line's configuration entry. Several lines may share one. It is a routing label for the PBX, not the SIM's number, and it is never sent to the carrier.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: With two lines given different DIDs, an inbound call on each reaches the PBX with its own line's DID, while `[bridge].sip_destination` is still set.
- **SC-002**: A dial-out with each line's DID as caller ID is carried by that line, every time.
- **SC-003**: A dial-out from a PBX whose lines are all busy is refused `503`, with or without a DID; one from a handset registered in SIP server mode is refused `486` (unit tests).
- **SC-004**: A configuration without any `did` behaves exactly as before (existing tests unchanged and passing).
- **SC-005**: The web UI shows each configured DID on its line's tile.

## Assumptions

- The PBX sends the DID as the bare user part of `From`, as FreePBX does for a CID set on an extension, route or trunk. A DID carried only in `P-Asserted-Identity` is not looked at.
- `503` is what moves FreePBX to a route's next trunk; `486` stops the attempt. This is FreePBX/Asterisk's documented trunk failover behaviour.
- The carrier shows the SIM's own number to the called party whatever caller ID the PBX sent; the bridge does not try to present the DID to the carrier.
- No new metric label is needed: the refusals keep their existing outcomes (`refused_all_lines_busy`, `refused_no_idle_line`).
