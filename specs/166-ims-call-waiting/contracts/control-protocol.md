# Contract: Agent A ↔ Agent B control messages

Newline-delimited JSON on the existing per-call control connections, tagged `event` (`vowifi/control.rs`, `#[serde(tag = "event", rename_all = "snake_case")]`). Both agents ship in the same image, but every added field has a `#[serde(default)]` so a message from the other side's previous version still parses.

## New: `phone_hold` (Agent B → Agent A)

Sent on the call's control connection whenever the phone/PBX leg's negotiated direction changes (research D8). It is never sent for the initial `sendrecv`.

```json
{"event":"phone_hold","call_id":"a84b4c76e66710@pcscf.example","direction":"sendonly"}
```

| Field | Values | Meaning |
|---|---|---|
| `call_id` | the carrier-side Call-ID, as for every other message | which call |
| `direction` | `sendonly` \| `inactive` \| `sendrecv` | what the phone/PBX offered: holding with music, holding silently, resumed |

Agent A's response: none on the wire. Agent A logs it, applies it to the relay at once, and, with `propagate_hold` on, drives the carrier leg (research D9). An unknown `direction` is logged and ignored. A `phone_hold` for a Call-ID Agent A no longer has is ignored.

`ControlMessage::call_id()` lists the new variant among those scoped to one call.

## Changed: `place_call` (Agent B → Agent A)

```json
{"event":"place_call","call_id":"out-17","destination":"+919000000001","allow_waiting":true}
```

| Field | Default when absent | Meaning |
|---|---|---|
| `allow_waiting` | `false` | Agent B accepts this line even if it already carries an answered call. |

Agent A's replies are unchanged: `call_failed` with `reason: "busy"` (exactly that string, which Agent B matches) or `call_attempting`, and so on.

| Line state | `allow_waiting: false` | `allow_waiting: true` |
|---|---|---|
| idle | attempt | attempt |
| one answered call, no setup, `call_waiting` on | `busy` | attempt |
| one answered call, `call_waiting` off | `busy` | `busy` |
| a setup in progress, or two calls | `busy` | `busy` |
| reg-event `rejected` cooldown | `registration_rejected` (unchanged) | same |

## Unchanged, relied on

- `incoming_call`, `bridge_ready`, `call_answered`, `bridge_failed`, `call_ended`, `hangup_ack`: one control connection per call, as today. Two concurrent calls on a line means two concurrent connections to Agent B's line listener, each served on its own thread (research D6).
