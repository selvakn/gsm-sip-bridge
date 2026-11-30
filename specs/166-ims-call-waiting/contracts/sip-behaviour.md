# Contract: SIP behaviour toward the carrier and the phone/PBX

## Toward the carrier (Agent A)

### A second INVITE for a new call

| Line state | `call_waiting` off | `call_waiting` on |
|---|---|---|
| idle | rings as today | rings as today |
| one answered call, no setup in progress | `486 Busy Here` (today) | `100 Trying`, then `180 Ringing` with `Alert-Info: <urn:alert:service:call-waiting>`, then the normal outcome |
| one call ringing or being placed | `486` | `486` (FR-020) |
| two calls | `486` | `486` (FR-002) |

The waiting call's final responses are the ones a lone call gets for the same outcome: `200 OK` with the shared `uas_answer_headers`, `486` for a phone decline, `480` for no answer or failure, `487` after `CANCEL`. A retransmitted INVITE of the waiting call gets its `180` resent with the same `Alert-Info`.

### Hold and resume re-INVITE from this side (`propagate_hold` on)

```text
INVITE <remote target> SIP/2.0
Via: SIP/2.0/<transport> <dialog local_addr>;branch=z9hG4bK…
Route: <dialog route set>
From: <dialog from>          (our tag)
To: <dialog to>              (their tag)
Call-ID: <the call's>
CSeq: <dialog cseq + 1> INVITE
Contact: <session_uas_contact — the same one the 200 OK carried>
Security-Verify: <dialog security_verify, if any>
Supported: timer             (only with a session timer running)
Session-Expires: <current interval>;refresher=<current>   (same)
Content-Type: application/sdp

<this side's last SDP, o= version + 1, a=sendonly | a=inactive | a=sendrecv>
```

| Carrier's answer | Action |
|---|---|
| `1xx` | none |
| `2xx` acceptable (same session, running codec present, relabel followable) | `ACK`. The answer becomes the baseline. `confirmed` = offered direction. Counts as a session refresh when a timer runs. |
| `2xx` not acceptable | `ACK` (mandatory). Baseline and `confirmed` unchanged. Logged. |
| `491` | Retry after 2.1–4 s (a call we placed) or 0–2 s (one we answered), RFC 3261 §14.1 |
| `481` | The call ends as on a carrier `BYE` |
| other `3xx`–`6xx`, or no final response in 32 s | Carrier leg unchanged. Logged. Local suppression stays. |

### A carrier re-INVITE while ours is open

`491 Request Pending` (RFC 3261 §14.2), on the same sink the loop answers re-INVITEs on today.

### A carrier re-INVITE while the phone holds the call

Answered as #222 answers it, with the direction narrowed by the phone's:

| Carrier offer \ phone | `sendrecv` | `sendonly` | `inactive` |
|---|---|---|---|
| `sendrecv` | `sendrecv` | `sendonly` | `inactive` |
| `sendonly` | `recvonly` | `inactive` | `inactive` |
| `recvonly` | `sendonly` | `sendonly` | `inactive` |
| `inactive` | `inactive` | `inactive` | `inactive` |

## Toward the phone/PBX (Agent B)

- A waiting call is a new, independent INVITE to the destination a lone call on that line would ring, with the same caller identity and CNAP name. No new headers are added.
- A phone/PBX hold re-INVITE is answered by PJSIP itself, as today.
- A second dial-out on a busy line gets `486 Busy Here` when every line refused `busy`. `503` stays for every other refusal (no line registered or reachable, or a network failure).

## Configuration keys

```toml
[vowifi]
call_waiting = false     # global default for every VoWiFi line
propagate_hold = true

[volte]
# call_waiting / propagate_hold: absent = inherit [vowifi]

[[vowifi.line]]
modem_serial = "abc123def456"
call_waiting = true      # this line only

[[volte.line]]
modem_serial = "abc123def456"
propagate_hold = false
```

Non-boolean values are rejected at config load, naming the key, as for `amr_passthrough`.
