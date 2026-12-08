# Research: DTMF Marker Bit

## R1. What RFC 4733 says about the marker bit

RFC 4733 §2.2.2 (Use of RTP Header Fields, Marker Bit): the marker bit marks the beginning of a new event. Packets that continue the same event (repeats while the key is held, the three end packets) leave it clear. A receiver can use it to detect a new event even when the timestamp alone is ambiguous, for example after loss.

**Decision**: mark the first packet the relay sends for each new source event, and nothing else.

## R2. Which relays build their own event packets

| Relay | What it does with an event packet | Marker bit |
|---|---|---|
| `ims::transcode::relay_direction` (transcoding) | Re-originates: new payload type, own SSRC, sequence and timestamp through `RtpSender` | Was always `0` (`rtp::build_packet` writes `M=0`). **Fixed here.** |
| `ims::agent::veth::relay_rtp` (pass-through PCMU) | Forwards the received bytes; `relabel_dtmf_payload_type` changes the low 7 bits of byte 1 only | Kept (`veth.rs:312`, pinned by the test at `veth.rs:740-741`) |
| `amr_forward::relay` (AMR pass-through forwarder) | Forwards, relabels payload type, repacks AMR | Kept (`relay.rs:556`, `564`, `576`) |

**Decision**: only the transcoding relay changes. The pass-through relays carry whatever marker bit the PBX sent.

## R3. Separate SSRC for the event stream

The transcoding relay sends events on their own SSRC and sequence numbers (`dtmf_sender`, separate from the audio `sender`). RFC 4733 allows this, but some media gateways expect events in the audio stream. Moving events onto the audio stream means sharing one sequence space and timestamp base between two `RtpSender`s and is a larger change.

The live capture of 2026-12-08 (`tasks.md` T007) adds two facts. Toward the carrier the event timestamps step a fixed 4000 (250 ms) per keypress while the PBX's step with real time (about 0.6 s), and the audio timestamps stop while the PBX sends events instead of audio, so over a 24 s call with four keypresses they fell about 0.9 s behind real time.

**Decision**: not in this feature. The IVR heard the digits with the marker bit set, and no failure is attributed to the separate stream yet. Revisit only when a carrier IVR is shown to accept digits only on the audio stream.

## R4. Where "new event" is decided

`new_keypress = dtmf_event_source_ts != Some(pkt.timestamp)` (`transcode.rs`, `relay_direction`) already decides when the output timestamp advances and when the `forwarding a DTMF keypress` log line is written. The marker bit uses the same flag, so the marker, the timestamp step and the log line always agree.

**Alternatives considered**: copying the PBX's own marker bit. Rejected: the relay re-originates the stream, and a PBX that does not mark its events (or whose first packet is lost) would still produce unmarked events.
