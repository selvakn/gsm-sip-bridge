# Data Model: Call Waiting on a VoWiFi/VoLTE Line

All state is in memory, in Agent A's dispatch loop or Agent B's per-call threads. Nothing new is persisted, except the call-history rows that are written today.

## Agent A (`ims/agent`)

### `LineCalls` (replaces `LoopState::active_call: Option<ActiveCall>`)

| Field | Type | Notes |
|---|---|---|
| `calls` | `Vec<ActiveCall>` | At most `MAX_CALLS_PER_LINE` = 2. Order is answer order; nothing may rely on it. |

Operations: `get(call_id)`, `get_mut(call_id)`, `take(call_id) -> Option<ActiveCall>`, `iter_mut()`, `push(call)` (panics in debug builds past capacity; admission guarantees it), `len()`, `is_empty()`, `take_all()` (for FR-017 teardowns).

Invariant: `calls.len() + (origination.is_some() || ringing) as usize <= MAX_CALLS_PER_LINE`. A setup in progress always counts as a call (FR-020).

### `ActiveCall` (existing, extended)

| New field | Type | Notes |
|---|---|---|
| `watch` | `AttachmentWatch` | Moved from `LoopState::watch`. Each call keeps its own media baseline. |
| `phone_hold` | `PhoneHoldState` | See below. `Default` = not held. |

Changed: `live_call()` reports `held` from `phone_hold` and the carrier-side direction.

### `PhoneHoldState` (new, `ims/agent/hold.rs`)

| Field | Type | Notes |
|---|---|---|
| `desired` | `MediaDirection` | The phone/PBX's direction, from the latest `PhoneHold`. `SendRecv` until one arrives. |
| `confirmed` | `MediaDirection` | The direction the carrier last accepted from this side. |
| `in_flight` | `Option<HoldTransaction>` | Our open re-INVITE. |
| `retry_at` | `Option<Instant>` | Set by a `491`, per the RFC 3261 §14.1 delay. |

State transitions:

```text
            PhoneHold(d), d != confirmed, nothing open
idle ────────────────────────────────────────────────▶ in_flight(d)
 ▲                                                        │
 │  2xx (answer acceptable): confirmed = d, ACK            │
 │  2xx (answer unacceptable): ACK, confirmed unchanged    │
 │  4xx-6xx except 491/481, Timer B: confirmed unchanged   │
 ◀────────────────────────────────────────────────────────┤
 │                                                        │ 491
 │            retry_at reached, desired != confirmed      ▼
 ◀──────────────────────────────────────────────────── waiting(retry_at)
                                                          
 481 at any point ─▶ the call ends as on a carrier BYE
 after any return to idle: desired != confirmed ⇒ start again
```

A new transaction never starts while a carrier INVITE on the same dialog is unanswered or awaiting its ACK, or while this call's session-refresh `UPDATE` is open.

### `HoldTransaction` (new)

| Field | Type | Notes |
|---|---|---|
| `cseq` | `u32` | From `DialogInfo::cseq`, incremented when sent, so a later `BYE` or `UPDATE` is higher. |
| `branch` | `String` | |
| `offered` | `MediaDirection` | |
| `offer_sdp` | `String` | Our offer, at `o=` version + 1. It becomes the baseline local SDP only on an acceptable `2xx`. |
| `sent_at` | `Instant` | For Timer B (32 s). |

### `CarrierLeg` (existing, `ims/carrier_leg.rs`)

| New field | Type | Notes |
|---|---|---|
| `CarrierLegState::phone_direction` | `MediaDirection` | Beside the existing `sending` (the carrier side's, from #222). `may_send` toward the carrier is true only while `sending` **and** the phone direction sends (`sendrecv`/`sendonly`) (FR-012). DTMF toward the carrier stops whenever the phone direction is not `sendrecv` (FR-008). |

Set when `PhoneHold` arrives, not when the carrier answers (FR-010).

### `LineOccupancy` and `Admission` (`ims/lifecycle.rs`)

| Item | Shape |
|---|---|
| `LineOccupancy` | `{ connected: usize, setup_in_progress: bool }` |
| `Admission` | `Accept` \| `AcceptWaiting` \| `RejectBusy` |
| Rule | idle → `Accept`; `connected == 1 && !setup_in_progress && call_waiting` → `AcceptWaiting`; otherwise `RejectBusy` |

`CallSlot` (the pure model) gains a capacity and the `call_waiting` flag, and uses the same rule.

### Settings (resolved per line)

| Field | On | Default |
|---|---|---|
| `call_waiting: bool` | `DispatchParams`, from the resolved line config | `false` |
| `propagate_hold: bool` | `DispatchParams` | `true` |

## Control protocol (`vowifi/control.rs`)

| Message | Change |
|---|---|
| `PhoneHold { call_id, direction }` | New. Agent B → Agent A. `direction` is `"sendonly"`, `"inactive"` or `"sendrecv"` (the phone/PBX's view). |
| `PlaceCall { call_id, destination, allow_waiting }` | `allow_waiting` new, `#[serde(default)]` = `false`. |

Exact wire shapes: `contracts/control-protocol.md`.

## Agent B (`vowifi`)

| Item | Change |
|---|---|
| Per-line listener | One thread per accepted control connection (research D6). |
| Outbound listener | One thread per accepted dial-out (D11). `active: Option<ActiveOutboundCall>` goes away. |
| Per-call service loops | Remember the last reported phone direction and send `PhoneHold` on a change (D8). |
| `OutboundAttemptOutcome` | New `RefusedAllLinesBusy`, answered `486`. |

## Observability

| Item | Change |
|---|---|
| `ActiveCallInfoWire.held` | New, `#[serde(default)]`. |
| `AgentObservability::begin_live_call` / new `end_live_call(call_id)` | Add or remove one call. No longer clear the list. |
| `set_active_calls(n)` | Called with `calls.len()`. |
