# Research: A DID per VoWiFi/VoLTE Line

## D1. Where the PBX's line choice is read: the `From` user

**Decision**: the caller ID of a dial-out is the user part of the INVITE's `From` URI, read through PJSUA's `pjsua_call_info.remote_info` (`pjsua_safe::Call::remote_identity`).

**Rationale**: FreePBX writes the outbound caller ID (an extension's Outbound CID, an outbound route's Route CID, a trunk's Outbound CallerID) into the `From` user of the trunk INVITE. All three are standard GUI fields, so an operator needs no custom dial plan. `request_destination` already reads `local_info` the same way, so both accessors share one helper.

**Alternatives considered**:
- `P-Asserted-Identity`: FreePBX sends it only with "Send Connected Line"/trust settings, and PJSUA does not surface it in `pjsua_call_info`. Rejected.
- A dial prefix naming the line, such as `**<IMSI>*`: puts a subscriber identifier into the PBX's dial plan, needs prefix stripping before the carrier, and is unrelated to the inbound side. Rejected by the maintainer in favour of one DID for both directions.
- A custom header (`X-Line`): needs a custom FreePBX dial plan. Rejected.

## D2. Every line busy: `503` to a PBX, `486` to a registered handset

**Decision**: when every line a dial-out may use is busy with calls, answer a PBX trunk `503 Service Unavailable` and a handset registered in SIP server mode `486 Busy Here`. Whether a DID chose the lines does not matter. "No line registered or reachable" stays `503` in both modes.

**Rationale**:
- `486` means the called party's end system is busy (RFC 3261 §21.4.24). When the bridge's lines are all busy, the called party is not: the bridge has no free channel. That is Q.850 cause 34, "no circuit/channel available", which RFC 3398 maps to `503`; cause 17, "user busy", is the one that maps to `486`.
- FreePBX's outbound trunk macro (`macro-dialout-trunk`) moves on to the route's next trunk when the dial status is `CHANUNAVAIL` or `CONGESTION`, which a `503` produces. It stops on `BUSY`, which a `486` produces. So on a trunk, `503` lets a route with a second trunk complete the call.
- A handset registered in SIP server mode has no other trunk, and shows `486` as "busy" but `503` as "service not available". specs/166 FR-014 chose `486` for this, written and verified from a handset's point of view; it is kept for SIP server mode only.

**History**: the first version answered `503` only when a DID chose the lines and kept `486` otherwise. The maintainer chose the rule by mode after review, since a busy trunk is the same condition with or without a DID.

**Alternative considered**: fall back to any other idle line when the DID's lines are busy. Rejected by the requirement: a dial-out that names a line must not go out with another SIM's number.

## D3. Exact match, `+` ignored

**Decision**: a caller ID matches a DID when they are equal after removing one leading `+` from each.

**Rationale**: PBXs and operators write E.164 numbers with and without `+`. Prefix or suffix matching would make `901` match `9010` or `+919000000901`, so a CID meant for nothing would pin a line. Test `a_did_is_not_matched_by_part_of_a_caller_id`.

## D4. No match: every line, as before

**Decision**: a caller ID that is no line's DID, or no caller ID, leaves line choice unchanged.

**Rationale**: the requirement says so, and it keeps every existing PBX that sends an extension number or the subscriber's own number as caller ID working without change.

## D5. Inbound precedence: line DID, then the old rule

**Decision**: `CallTarget::uri_for` uses `line_did` if non-empty, else `[bridge].sip_destination`, else the line's number, else the caller's number. The leading `+` is removed from whichever is used, as before.

**Rationale**: `sip_destination` is a single global value and cannot distinguish lines, so a line's DID must win over it, or a deployment with a global fixed destination could never use DIDs. A line without a DID keeps exactly the old behaviour, so lines can be migrated one at a time.

## D6. Validation: optional `+`, 1 to 32 digits

**Decision**: `line_did()` in `config/build.rs` uses the existing `digits()` helper on the value without its leading `+`, with a length of 1..=32, and names the key in the error.

**Rationale**: FreePBX inbound route DIDs and caller IDs used for routing are digit strings; short internal values (`901`) and full E.164 numbers both have to fit. Digits only keeps the exact match unambiguous (no `*`, `#` or letters that a PBX might rewrite). 32 is a generous bound, not a protocol limit.

## D7. Web UI: shown from the SIP agent's report, in full

**Decision**: the SIP agent reports its DID through the control socket (`AgentDetails.did`), and the web UI shows it as plain text.

**Rationale**:
- The SIP agent is the process that routes by the DID, so the tile shows what is in effect, even when the configuration file was changed and the agent not yet restarted.
- The DID is a routing label for the PBX, not the SIM's number, so it is not masked like the line's number. The first version masked it; the maintainer asked for it to be shown in full in the same style as the other rows (tasks.md T018).

## D8. Scope: VoWiFi/VoLTE only; SIP server mode unchanged

**Decision**: circuit-switched lines pass an empty DID. In SIP server mode `did` is inert in both directions: inbound calls keep ringing the registered phone by `P-Called-Party-ID`, a dial-out's `From` user never chooses its lines, and the line reports no DID to the web UI.

**Rationale**: circuit-switched lines have no per-line configuration section to put a `did` in (maintainer's answer, Clarifications). SIP server mode has no PBX: there are no inbound routes to feed, and a dial-out's `From` user is the handset's account name on this bridge's registrar, not a caller ID a PBX chose to name a line. Taking it as a DID would pin a handset whose account name happens to equal a line's DID to that line, and answer `503` while another line was idle (PR review P1).

## D9. Compatibility of the line table and manifest

**Decision**: `LineResolutionEntry.did` and `VolteLineManifestEntry.did` are `#[serde(default)]`.

**Rationale**: the line table and manifest are written by one process and read by others, possibly from a different build during an upgrade. A missing field means "no DID", which is the old behaviour. The config side is the opposite: `deny_unknown_fields` makes an older binary refuse a config with `did`, which is the intended loud failure for a setting it cannot honour.
