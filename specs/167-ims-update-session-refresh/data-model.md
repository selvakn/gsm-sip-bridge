# Data Model: A Carrier's Session-Refresh UPDATE Is Served, Not Refused

No new types or fields. Two existing pieces of per-call state gain a writer.

## ActiveCall::session_refresh: `Option<SessionRefreshState>`

| Field | Meaning |
|---|---|
| `interval` | agreed session interval (≥ 90 s when set from a request) |
| `refresher` | `Uac` = this bridge, `Uas` = the carrier (named from the outbound INVITE's roles, `session_refresh.rs:50-63`) |
| `phase` | `WaitingToSend` / `AwaitingResponse` / `Failed` (bridge refreshes); `WaitingForPeer` (carrier refreshes) |

### Transitions on a carrier UPDATE (new)

`R` is the `refresher` parameter on the `UPDATE`, in the UPDATE's roles, and `T` is whether the `UPDATE` lists `timer` in `Supported`.

| Before | UPDATE | After | Answer |
|---|---|---|---|
| any | body present | unchanged | `488` |
| any | `Session-Expires` < 90 | unchanged | `422`, `Min-SE: 90` |
| any | no usable `Session-Expires` | `None` | `200` (no `Session-Expires`) |
| any | SE ≥ 90, T, R = `uac` or none | `Some(starting(SE, Uas))`: carrier refreshes, deadline = now + SE − min(SE/3, 32 s) | `200`, `Session-Expires: SE;refresher=uac`, `Require: timer` |
| any | SE ≥ 90, R = `uas`, or not T | `Some(starting(SE, Uac))`: bridge sends an `UPDATE` at now + SE/2 | `200`, `Session-Expires: SE;refresher=uas` |
| any | no dialog match | unchanged | `481` (`405` if it names the pending origination) |

"any" includes `None`, which is the new case, and every phase. Any `AwaitingResponse` in flight is abandoned (research R5). These are exactly the transitions `answer_reinvite` applies (`terms_for_peer_refresh`).

## DialogInfo::remote_target: `String`

| Event | New value |
|---|---|
| inbound INVITE / outbound 2xx | its `Contact` (unchanged) |
| carrier re-INVITE answered `200` | its `Contact` (unchanged, now through the shared helper) |
| **carrier UPDATE answered `200`** | its `Contact`, when present (new) |
| 2xx to our hold re-INVITE that applies | its `Contact` (unchanged; see research R4) |
| any refused request | unchanged |
