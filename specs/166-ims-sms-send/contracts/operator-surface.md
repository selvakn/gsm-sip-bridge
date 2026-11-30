# Operator Surface: Send SMS over IMS, the SMS Outbox and Delivery Reports

What the three commits add that an operator, a client or the logs can see. The send path (`c35afb5`) changes no metric, alert or CLI flag; `c754d64` adds the outbox's metrics and store tables, and `0103d82` the delivery reports. Sections marked with a commit belong to it.

## HTTP: `POST /api/lines/{id}/sms`

`{id}` is the line's card id, the same as on its card in `GET /api/overview`. A session cookie is required.

Request: `Content-Type: application/json`

```json
{ "to": "+919000000001", "text": "Hello" }
```

| Status | Body | When |
|---|---|---|
| `202` | `{"id": <u64>, "parts": <u32>}` | The agent queued it. `id` is the agent's message id; from `c754d64` it is the `sms_outbox` row id, the `SMS ID` of its notifications |
| `400` | `{"error": "bad_request", "detail": "to is required" \| "text is required" \| "text is too long"}` | Empty number or text, or more than 40 000 characters |
| `401` | - | No session |
| `403` | `{"error": "sms_disabled", "detail": "SMS is switched off on this bridge ([sms].enabled = false)"}` | `[sms].enabled = false`. Checked first, before the body |
| `404` | `{"error": "not_an_ims_line", "detail": "SMS can only be sent from a VoWiFi or VoLTE line"}` | Unknown id, or a circuit-switched line |
| `405` | - | Any method other than `POST` |
| `415` | - | Body not `application/json` |
| `422` | `{"error": "rejected", "detail": <agent's reason>}` | The agent refused it: a bad number, an oversized text, no SC address on the SIM, a full outbox (`[sms].outbox_capacity` messages already held on the line), or (`c754d64`) `the SMS could not be recorded in the message store (…), so it was not sent` |
| `502` | `{"error": "agent_unreachable", "detail": …}` | The agent did not accept the connection within 2 s or answer within 5 s |
| `502` | `{"error": "wrong_line_agent", "detail": "the IMS agent at <addr> serves line <x>, not <y>; nothing was sent"}` | A stale line table led to another line's agent |

## HTTP: `GET /api/overview`

New field `bridge.sms_enabled` (boolean). The UI draws a send box on VoWiFi and VoLTE line cards only when it is `true`.

## Control protocol (agent status port)

The same port and framing as `StatusQuery`, one request per connection.

```json
{"event": "send_sms", "line_id": "<card id>", "destination": "+919000000001", "text": "Hello"}
{"event": "sms_submit_accepted", "id": 1, "parts": 1}
{"event": "sms_submit_rejected", "reason": "…"}
{"event": "sms_submit_wrong_line", "serves": "<card id>"}
```

The agent checks the line first, then `[sms].enabled` (answering `sms_submit_rejected` with `SMS is switched off on this bridge ([sms].enabled = false)`), then the message.

## Configuration

```toml
[sms]
# outbox_capacity = 32           # 1..=1024; messages each line holds at once

[vowifi]
# sms_rp_ack_timeout_sec = 180   # 30..=3600

[volte]
# sms_rp_ack_timeout_sec = 180   # inherits [vowifi] when unset
```

`[sms].enabled = false` now also switches sending off: no send box, `403` from the route, the agent refuses, and EF_SMSS is neither read nor written.

## Log lines (agent)

| Level | Message | When |
|---|---|---|
| info | `accepted an SMS to send; it is held in memory until every part is confirmed` (`sms_id`, `destination`, `parts`) | Submission queued |
| info | `refused an SMS submission` (`reason`) | Validation failed |
| info | `refused an SMS submission: SMS is switched off ([sms].enabled = false)` | SMS off |
| warn | `refused an SMS submission addressed to another line; the submitter reached the wrong agent` (`requested`, `serves`) | Wrong line |
| info | `sent an SMS part to the service centre` (`sms_id`, `part`, `attempt`, `rp_mr`, `tp_mr`, `reject_duplicates`, `submit_call_id`) | Each attempt |
| debug | `the network took the SMS MESSAGE; waiting for the service centre's RP-ACK` | 2xx |
| info | `received an RP-ACK for a submitted SMS` (`rp_mr`, `ours`) / warn `received an RP-ERROR for a submitted SMS` (`cause`, `tp_fcs`) | RP answer from the SC |
| info | `the service centre confirmed an SMS part` / `… confirmed an earlier attempt at an SMS part; not sending it again` / `… already holds this SMS part from an earlier attempt; counting it as confirmed` | Confirmation |
| info | `an RP-ERROR to an earlier attempt at an SMS part; its retry stands` | Stale RP-ERROR |
| warn | `an SMS part was not confirmed; sending it again` (`reason`, `retry_in_secs`) | Retry scheduled |
| info | `every part of the SMS is confirmed; removed it from memory` | Done |
| error | `gave up sending an SMS; removed it from memory` (`reason`, `confirmed`) | Out of attempts, or a permanent RP-Cause (named in `reason`) |

Registration and SIM:

| Level | Message |
|---|---|
| info | `read the SMS service centre from the SIM` (`smsc`) |
| warn | `the SIM has no EF_SMSP record; this line cannot send SMS` / `could not read EF_SMSP from the SIM; this line cannot send SMS` / `could not reach the SIM to read its SMS settings; this line cannot send SMS` |
| info | `read the SMS counter (last TP-MR) from the SIM` |
| warn | `the SIM has no EF_SMSS; this line numbers its SMS from a random TP-MR and saves none` / `could not read the SMS counter (EF_SMSS) from the SIM; this line numbers its SMS from a random TP-MR` |
| debug | `saved the SMS counter to the SIM` |
| warn | `could not reach the SIM to save the SMS counter; trying again` / `still could not reach the SIM to save the SMS counter` / `the SIM refused the SMS counter; not trying again until the next SMS` |
| info | `saved the SMS counter to the SIM after it was out of reach` |

Daemon: info `web UI SMS submission` (`line`, `outcome`).

## HTTP: `GET /api/sms/outbox` (`c754d64`, delivery fields `0103d82`)

Session required. Query: `line`, `q` (substring of the destination or the text), and the same paging as `GET /api/sms`. Newest first.

```json
{"items": [{
  "id": 7, "module_id": "<card id>", "destination": "+919000000001", "body": "Hello",
  "created_at": "2026-11-22T19:16:49Z", "completed_at": "2026-11-22T19:17:30Z", "transport": "vowifi",
  "status": "delivered",
  "send_status": "sent", "send_error": null, "parts_total": 3, "parts_sent": 3,
  "forwarding_status": "sent", "forwarded_at": "…",
  "delivery_status": "delivered", "parts_delivered": 3, "delivery_notice_status": "sent"
}], "page": 1, "per_page": 50, "total": 1}
```

- `status` is chosen on read: `queued`/`sending` while unfinished; `sent`/`failed` while no report has arrived (`delivery_status` `null` or `pending`); then the delivery status (`in_delivery`, `delivered`, `partially_delivered`, `undelivered`, `unknown`).
- `delivery_status` is `null` for a message sent without the request, and for one the service centre took no part of once sending ends (it shows `failed`, Not sent); `delivery_notice_status` is `null` until the message settles.

The web UI routes become `#/sms-inbox` (was `#/sms`) and `#/sms-outbox`. `GET /api/sms` (the Inbox) is unchanged.

SMS Outbox badges:

| Badge | Source | Labels |
|---|---|---|
| Status | `status` | Queued, Sending, Sent, Not sent, In delivery, Delivered, Partially delivered n/N, Undelivered, Unknown |
| Send notification | `forwarding_status`, hidden while `queued`/`sending` and `pending` | Forwarding, Forwarded, Forward failed, Not forwarded, Forward abandoned (also in the Inbox) |
| Delivery notification (`0103d82`) | `delivery_notice_status`, once settled; hidden when it and the send notification are both `skipped` | Forwarding report, Report forwarded, Report forward failed, Report not forwarded, Report forward abandoned |

## Discord (`[sms]` webhook)

Received text (existing; `0103d82` adds the first field and the `Phone` fallback):

| Field | Value |
|---|---|
| `Category` | `sms_received` |
| `Module`, `Sender`, `Phone` | as before; `Phone` = `msisdn`, else the line's learned number |
| `Originally received` | on a `[Late]` retry |

Send outcome (`c754d64`; `SMS ID`, `Category`, `Status` from `0103d82`). Title `SMS to <to> sent` or `SMS to <to> not sent`, `[Late] ` prefixed on a retry; green or red.

| Field | Value |
|---|---|
| `SMS ID` | the `sms_outbox` id, e.g. `7` |
| `Category` | `sms_send` |
| `Status` | `sent` or `failed` |
| `Module`, `To`, `Phone` | line card id, destination, the line's number |
| `Parts sent`, `Parts total` | whole numbers, on every message |
| `Error` | the reason, when it failed |
| `Originally finished` | on a `[Late]` retry |

Delivery outcome (`0103d82`). Title `SMS to <to> delivered`, `partially delivered (n/N)`, `undelivered` or `delivery unknown`; green, orange, red or grey. `In delivery` is never posted.

| Field | Value |
|---|---|
| `SMS ID` | as in the send notification |
| `Category` | `sms_delivery` |
| `Status` | `delivered`, `partially_delivered`, `undelivered`, `unknown` |
| `Module`, `To`, `Phone` | as above |
| `Parts delivered`, `Parts total` | whole numbers, on every message |
| `Sent` | when the message was queued |
| `Originally settled` | on a `[Late]` retry |

## Control protocol additions (Agent A → Agent B)

```json
{"event": "sms_send_report", "report": { "id": 7, "…": "the outbox row" }}
{"event": "sms_delivery_report", "notice": { "id": 7, "status": "delivered", "parts_delivered": 3, "parts_total": 3, "…": "" }}
```

`SmsReceived` gains an optional `line_phone` (`0103d82`); a message without it still reads.

## Configuration (`0103d82`)

```toml
[sms]
# request_status_reports = false       # true asks for a delivery report on every part
# status_report_timeout_sec = 604800   # 3600..=2592000; each taken part's wait
```

`retry_enabled`, `retry_interval_sec` and `retry_max_age_sec` now also govern the send notification (from the end of sending) and the delivery notification (from settling). With `retry_enabled = false` a failed post stays `failed`.

## Store (`c754d64`, `0103d82`)

Schema v7, v8 then v9, applied on upgrade: `sms_outbox`, `sms_outbox_parts` (with `sent_at` from v9), `sms_report_fingerprints` (v9), `sms` renamed `sms_inbox` with its indexes, and `recent_sms` over both tables (`direction`, `contact`, `timestamp`). An external query on `sms` or on `recent_sms.sender`/`received_at` must use the new names. See `data-model.md`.

## Metrics (`c754d64`)

- `gsm_sip_bridge_sms_forwarded_total` and `gsm_sip_bridge_sms_undelivered` gain `direction` (`inbound`, `outbound`).
- `gsm_sip_bridge_sms_abandoned` and `gsm_sip_bridge_sms_oldest_undelivered_age_seconds` count both directions.
- `sms-status` reports sent-SMS outcomes too.

## Log lines (storing and delivery)

Agent (`/tmp/ims-agent-N.out`):

| Level | Message |
|---|---|
| warn | `could not store an SMS to send; refusing it` |
| warn | `an SMS was still queued or being sent when this line's agent last stopped; marked it failed` (`sms_id`, `destination`, `parts_sent`, `parts`) |
| info | `relaying the outcome of an SMS the bridge failed when it restarted` |
| warn | `could not hand a sent SMS's outcome to Agent B; the retry sweep posts it later` |
| info | `received a delivery report on a sent SMS` (`0103d82`) |
| warn | `not acknowledging a delivery report the store could not record; the service centre sends it again` |
| error | `could not hand a delivery report to the store; not acknowledging it, so the service centre sends it again` (no store this run, or its writer gone) |
| warn | `recorded a delivery report, but its line's agent is gone; the service centre sends it again` |
| info | `recorded a delivery report on a sent SMS part` / `every delivery report on a sent SMS is in` |
| info | `a delivery report matches no sent SMS part awaiting one; ignored` (a repeat after the operator's 400, or a message already settled) |
| info | `the service centre is still trying to deliver a sent SMS part` (interim report) |
| info | `a repeat of a delivery report already recorded; not matched again` (`tp_mr`; review 2026-11-29) |
| info | `a delivery report from before this part was sent is not about it: an older message used the same TP-MR` (`sms_id`, `part`, `tp_mr`; review 2026-11-29) |
| warn | `could not hand a sent SMS's delivery outcome to Agent B; the supervisor posts it later` |

Agent B: `sent SMS outcome forwarded to Discord` / `… Discord forwarding failed`; `sent SMS delivery outcome forwarded to Discord` / `… forwarding failed; the supervisor retries it`.

Supervisor (journal): `[supervise] sent SMS <id>: delivery <status> (<n>/<N> parts delivered)`, `[supervise] sent SMS <id>: delivery outcome posted to Discord`, `[supervise] sent SMS <id>: posting the delivery outcome to Discord failed (…)`, `[supervise] SMS delivery-report pass failed: …`.

## Must not change

- An RP-ACK or RP-ERROR that matches nothing is still answered `200 OK`.
- Received SMS decode, deduplication and the delivery report behave as before. The codec moved, and its tests pass unchanged.
- The received-SMS notification keeps every existing field (it gains `Category` first).
- Received texts survive the table rename with every row and their forwarding state.
- An SMS-STATUS-REPORT is acknowledged, matched or not, once it is recorded; one the store could not record is not acknowledged (research D30).
