# Tasks: DTMF Keypresses Sent to the Carrier Start With the RTP Marker Bit

**Input**: `specs/169-dtmf-marker-bit/` (spec.md, plan.md with Blast Radius, research.md R1–R4, quickstart.md)

**Tests**: requested (constitution I; spec SC-001).

**Paths**: source is `gsm-sip-bridge/src/...`; docs are at the repo root.

No mocks. **Never** put a real IMSI, IMEI or MSISDN in code, tests or docs.

**Commit**: one `fix(ims)` commit with the fix, its test, this spec and the release note, green under `make format`, `make lint`, `make test`.

## Phase 1: User Story 1 — a code typed into a carrier IVR arrives as typed (P1)

- [X] T001 [US1] In `dtmf_events_are_forwarded_to_the_far_legs_own_event_payload_type` (`gsm-sip-bridge/src/ims/transcode.rs`), assert `M=1` on the first forwarded packet, `M=0` on the repeat with the same source timestamp, and `M=1` on the next keypress (acceptance 1–3).
- [X] T002 [US1] Add `RtpSender::send_marked(socket, payload, samples, marker)`; make `send` call it with `false` (FR-003).
- [X] T003 [US1] In `relay_direction`, send DTMF with `send_marked(.., new_keypress)` (FR-001, FR-002, research R4).
- [X] T004 [US1] Check every relay that forwards `telephone-event` for the marker bit (research R2): the pass-through relays keep it; no change (FR-004).

## Phase 2: Polish

- [X] T005 Add an `## Unreleased` release-note bullet that says what the live check showed (the marker bit on the wire) and what it did not (the IVR accepting the code).
- [X] T006 `make format && make lint && make test`; commit.
- [X] T007 Live check per `quickstart.md`, 2026-12-08 19:52 UTC, call `out-2` to `608` on line 2 (VoWiFi, AMR-WB, transcoded), with the build from `my-fixes` containing this commit. Captured with `tcpdump` in the `ims1` namespace on `tun23-1` (carrier leg, inside IPsec) and `veth-ims1` (PBX leg):
  - **On the wire: verified.** All four keypresses `1 2 5 5` reached the carrier leg complete, each 12 packets: the first with `M=1`, the rest `M=0`, duration rising to 3200 (200 ms at 16 kHz), three end packets with `E=1`, payload type 105. The PBX leg carried the same events with the same marking and durations (payload type 121).
  - **IVR acceptance: not shown.** The IVR heard the digits and answered that the number is wrong, as on the calls before the fix. The user thinks the code itself is no longer valid and has no way to check it, so SC-002 is recorded as a deviation below, not as met.
  - Seen in the capture, not changed here: toward the carrier the events use their own SSRC and sequence numbers and a timestamp base unrelated to the audio, and their timestamps step 4000 (250 ms) per keypress where the PBX's step with real time (9280 to 10560). The audio timestamps also stop while the PBX sends events instead of audio: over the 24 s call they advanced 23.08 s for 1155 packets. Both belong to research R3.

## Deviations

- **SC-002 not met as written.** The fix is verified on the wire (T007), but whether the IVR accepts the code could not be decided: the IVR rejects it after the fix too, and the code may simply no longer be valid. Kept as an open question, not a pass.
