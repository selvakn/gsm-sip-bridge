# Implementation Plan: DTMF Keypresses Sent to the Carrier Start With the RTP Marker Bit

**Branch**: `169-dtmf-marker-bit` | **Date**: 2026-12-08 | **Spec**: [spec.md](spec.md)
**Input**: Feature specification from `specs/169-dtmf-marker-bit/spec.md`

## Summary

`RtpSender` (`gsm-sip-bridge/src/ims/transcode.rs`) gains `send_marked`, which builds the packet as `send` does and sets the marker bit when asked. `send` becomes `send_marked(.., false)`, so audio is unchanged. The DTMF path in `relay_direction` calls `send_marked(.., new_keypress)`, reusing the flag that already advances the event timestamp and writes the `forwarding a DTMF keypress` log line (research R4). The existing relay DTMF test gains three marker-bit assertions.

## Technical Context

**Language/Version**: Rust (workspace toolchain `rust-toolchain.toml`)
**Primary Dependencies**: none new
**Storage**: N/A
**Testing**: `cargo test` via `make test`; the relay test `dtmf_events_are_forwarded_to_the_far_legs_own_event_payload_type` drives the real relay over UDP sockets
**Target Platform**: Linux (x86_64 and arm64 containers)
**Project Type**: single Rust workspace (bridge daemon)
**Performance Goals**: N/A (one OR on one byte per event packet)
**Constraints**: audio packets and the event stream's SSRC, sequence and timestamps unchanged (FR-003)
**Scale/Scope**: one function added, one call site changed, three test assertions, one release note

## Constitution Check

| Principle | Status |
|---|---|
| I. Integration-First Testing | Pass. The test runs the real relay threads over real UDP sockets. No mocks. |
| II. Green-on-Commit | Pass. `make format`, `make lint` and `make test` before the commit (CLAUDE.md). |
| III. Frequent Atomic Commits | Pass. One commit: the fix, its test, the spec and the release note. |
| IV. Makefile-Driven Build | Pass. No new commands. |
| V. Simplicity & Refactorability | Pass. `send` delegates to `send_marked`; nothing is copied. |

No violations, so Complexity Tracking is empty.

## Learnings classes that apply (`docs/greptile-review-learnings.md` Part 1)

- **Fix the class, not the instance**: every relay that forwards `telephone-event` was checked for the marker bit (research R2). Only the transcoding relay re-originates events; the two pass-through relays keep the sender's bit.
- **Docs match the evidence**: the release note says what the live check showed (the marker bit on the wire) and what it did not (the IVR accepting the code); SC-002 is a recorded deviation, not a pass.

Other classes (process lifecycle, latching state, SIP transactions, limits, blocking waits) do not apply: no state, thread, socket or SIP message changes.

## Blast Radius

### State and invariants inventory

Commands run from `gsm-sip-bridge/` on `09c5077` plus this change.

**`RtpSender` send paths** (who builds packets through it):

`grep -n 'sender\.send(\|dtmf_sender\.send\|\.send_marked(\|RtpSender::new' src/ims/transcode.rs` (tests omitted):

```
416:        self.send_marked(socket, payload, samples, false)
665:    let mut sender = RtpSender::new(dst_codec.payload_type);
671:    let mut dtmf_sender = dst_codec.dtmf_payload_type.map(RtpSender::new);
760:                            (None, Some(payload_type)) => Some(RtpSender::new(payload_type)),
894:                if let Err(e) = dtmf_sender.send_marked(&dst, &event, 0, new_keypress) {
959:                if let Err(e) = sender.send(&dst, &payload, frame_samples as u32) {
```

| Site | Effect | Decision |
|---|---|---|
| `send` (416), audio `sender.send` (959) | Delegates with `marker = false`: bytes identical to before | Intended (FR-003) |
| DTMF `send_marked` (894) | Marked when `new_keypress` | The fix (FR-001, FR-002) |
| `dtmf_sender` rebuilt on a payload-type change (760) | A new sender; marking follows `dtmf_event_source_ts`, which is not reset, so a keypress in progress is not marked again | Spec edge case; no change |
| Carrier downlink with source timing (`transcode.rs:935`, `output[1] \|= packet[1] & 0x80`) | Audio keeps the carrier's own marker bit, as before | Unchanged |

**Marker-bit handling in other relays**:

`grep -rn '& 0x80' src --include=*.rs` (tests and AMR/ulaw bit masks omitted):

```
src/ims/agent/veth.rs:312:        buf[1] = (buf[1] & 0x80) | (dst_dtmf_pt & 0x7f);
src/amr_forward/relay.rs:556:            buf[1] = (marker_and_pt & 0x80) | (dst_pt & 0x7f);
src/amr_forward/relay.rs:564:            buf[1] = (marker_and_pt & 0x80) | (self.dst.pt() & 0x7f);
src/amr_forward/relay.rs:576:        out.push((marker_and_pt & 0x80) | (self.dst.pt() & 0x7f));
```

All keep the received bit (FR-004). No change.

## Project Structure

```text
specs/169-dtmf-marker-bit/
├── spec.md
├── plan.md
├── research.md
├── quickstart.md
├── tasks.md
└── checklists/requirements.md

gsm-sip-bridge/src/ims/transcode.rs   # RtpSender::send_marked, DTMF call site, test
RELEASE_NOTES.md                      # Unreleased bullet
```
