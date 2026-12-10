# Feature Specification: DTMF Keypresses Sent to the Carrier Start With the RTP Marker Bit

**Feature Branch**: `169-dtmf-marker-bit`
**Created**: 2026-12-08
**Status**: Implemented; marker bit verified on the wire, IVR acceptance undecided (see `tasks.md` T007)
**Input**: An IMS IVR (service number `608`) answered "wrong number" to a 4-digit code that the bridge's own log shows was forwarded digit for digit. The transcoding relay re-originates each `telephone-event` toward the far leg on its own RTP stream and never sets the RTP marker bit. Set the marker bit on the first packet of every new event, as RFC 4733 §2.2.2 describes, and leave the repeats and end packets of that event unmarked.

## Background

On 2026-12-08 three outbound calls to `608` on a VoWiFi line (carrier MCC 250, MNC 20, AMR-WB with `telephone-event/16000` agreed as payload type 105) each carried the same four keypresses from the PBX. The agent log (`/tmp/ims-agent-1.out`) shows each one once:

```
13:42:08.614 forwarding a DTMF keypress direction="veth->carrier" event=1
13:42:09.275 forwarding a DTMF keypress direction="veth->carrier" event=2
13:42:09.914 forwarding a DTMF keypress direction="veth->carrier" event=5
13:42:10.374 forwarding a DTMF keypress direction="veth->carrier" event=5
```

No `dropping a DTMF keypress` warning and no send failure was logged. The IVR still said the number was wrong. The user reports that the same code was accepted before.

What reached the carrier is not in the log. Reading the transcoding relay (`gsm-sip-bridge/src/ims/transcode.rs`, `relay_direction`), every event packet toward the carrier is built by `RtpSender::send` through `rtp::build_packet`, which always writes `M=0`. RFC 4733 §2.2.2 uses the marker bit to show where a new event begins. A receiver that keys event starts on it can merge two keypresses of the same digit (the `5 5` above) or miss one.

The pass-through relays do not have this gap: `ims::agent::veth::relay_rtp` and `amr_forward::relay` forward the sender's own packets and keep its marker bit (research R2).

## Clarifications

### Session 2026-12-08

- Q: Does the pass-through (non-transcoding) mode need the same fix? → A: No. Both pass-through relays copy the marker bit from the packet they receive, so a PBX that marks its event starts reaches the carrier marked. Only the transcoding relay builds its own event packets (R2).
- Q: Does this fix also move DTMF onto the audio stream's SSRC? → A: No. The event stream keeps its own SSRC and sequence numbers. That is a separate change, to make only if the marker bit alone does not fix the IVR (R3).

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A code typed into a carrier IVR arrives as typed (Priority: P1)

A caller on a transcoded IMS call types a code into a carrier IVR. Every keypress reaches the carrier as a separate event whose first packet is marked, so the IVR counts each digit once, including repeated digits.

**Why this priority**: this is the reported defect. A code that cannot be typed makes the carrier's self-service unusable through the bridge.

**Independent Test**: unit test through the real relay over UDP sockets: send two events and a repeat of the first, and read the marker bit on what the relay sends.

**Acceptance Scenarios**:

1. **Given** a transcoding relay with a `telephone-event` payload type on both legs, **When** the first packet of a new event arrives, **Then** the packet the relay sends for it has the marker bit set.
2. **Given** the same relay, **When** a repeat or the end packet of that event arrives (same source timestamp), **Then** the packet the relay sends has the marker bit clear.
3. **Given** the same relay, **When** the next keypress arrives with a new source timestamp, even for the same digit, **Then** its first packet is marked again.
4. **Given** the same relay, **When** audio is forwarded in either direction, **Then** its packets are built exactly as before, marker bit included.

### Edge Cases

- The first packet of an event is lost and the next one arrives: the relay has not seen that source timestamp, so the packet it sends is the first of the event and is marked.
- A keypress longer than the 16-bit duration field allows (about 4 s at 16 kHz) is split by the sender into segments with new timestamps. The relay already treats each segment as a new keypress and gives it a new timestamp. It now marks each one as well, so the far end sees one event per segment, as it did before.
- A held leg or a leg with no `telephone-event` drops the event before any packet is built, as today (specs/166 FR-008); nothing is marked.
- The far leg's `telephone-event` payload type changes in mid-call and the event sender is rebuilt: marking follows the source keypress, not the sender, so a keypress already in progress is not marked again.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The transcoding relay MUST set the RTP marker bit on the packet it sends for the first packet it forwards of each new `telephone-event` event (a new source timestamp).
- **FR-002**: It MUST NOT set the marker bit on packets for an event it has already started (repeats, updates and end packets with the same source timestamp).
- **FR-003**: Audio packets, their sequence numbers, timestamps and SSRCs, and the event stream's own SSRC, sequence numbers and timestamps MUST be unchanged.
- **FR-004**: The pass-through relays MUST stay as they are; they already keep the sender's marker bit.

### Key Entities

None new. `RtpSender` gains a way to send one packet with the marker bit set.

## Success Criteria *(mandatory)*

- **SC-001**: The relay's DTMF unit test asserts the marker bit on a first packet, its absence on a repeat, and its presence on the next keypress; it passes with the fix and fails without it.
- **SC-002**: A live call to `608` through a transcoded VoWiFi line accepts the code it rejected on 2026-12-08. Not decided: on 2026-12-08 the marker bit was seen on the wire but the IVR still rejected the code, which may no longer be valid (`tasks.md` T007 and Deviations).

## Assumptions

- The IVR's rejection is caused by how events arrive, not by a change in the code it expects. The live check did not confirm this: the events now arrive marked and complete, and the IVR still rejects the code (`tasks.md` T007).
- The PBX already sends one event per keypress with RFC 4733 timestamps; the relay's keypress detection (`dtmf_event_source_ts`) depends on that and is unchanged.
