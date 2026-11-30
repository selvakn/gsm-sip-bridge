# Data Model: Send SMS over IMS, Store It and Track Its Delivery

The send path (`c35afb5`) keeps everything except the SIM's counter in memory, in one line's IMS agent. `c754d64` stores every sent message as an `sms_outbox` row (schema v7), and `0103d82` adds delivery tracking to it and an `sms_outbox_parts` table (schema v8). The in-memory outbox stays the only thing that sends; the store records what it did.

## Outbox (`ims::agent::sms_outbound::Outbox`)

One per agent, behind `Arc<Mutex<_>>` (`SharedOutbox`).

| Field | Type | Meaning |
|---|---|---|
| `messages` | `VecDeque<Message>` | Messages held, oldest first. At most `capacity` |
| `smsc` | `Option<PhoneNumber>` | The SC address, copied from the registration on every pass (`set_smsc`) |
| `next_id` | `u64` | The next message id, starting at 1 for each agent |
| `next_tp_mr` | `u8` | The next TP-MR to give out. It continues the SIM's counter when known, and starts at random otherwise |
| `next_rp_mr` | `u8` | The next candidate RP-MR. It starts at random |
| `next_reference` | `u8` | The next concatenation reference. It starts at random and moves only for multipart messages |
| `rp_ack_timeout` | `Duration` | The line's `sms_rp_ack_timeout_sec` |
| `capacity` | `usize` | `[sms].outbox_capacity`, default 32 |
| `tp_mr_writer` | `Option<TpMrWriter>` | Gets each new TP-MR, when the SIM's counter is in use |

## Message

| Field | Type | Meaning |
|---|---|---|
| `id` | `u64` | Names the message in the agent's log and in `SmsSubmitAccepted` |
| `destination` | `PhoneNumber` | Validated at submission |
| `parts` | `Vec<Part>` | 1 to `MAX_CONCAT_PARTS` (255) |
| `failed` | `Option<String>` | Set when a part runs out of attempts or meets a permanent RP-Cause. The message is dropped at the end of the call that set it |

## Part

| Field | Type | Meaning |
|---|---|---|
| `body` | `SubmitPart` | The coding, user data and UDH from `split_text` |
| `tp_mr` | `Option<u8>` | Given when the part is first sent, and then fixed for every retransmission |
| `attempts` | `u32` | Counted per send, up to `MAX_SUBMIT_ATTEMPTS` (10) |
| `rp_mrs` | `Vec<u8>` | The RP-MR of every attempt written, oldest first. An RP-ACK to any of them confirms the part. A non-empty list also means the next copy sets TP-RD |
| `state` | `PartState` | See below |

### Part states

```text
                 submit
                   │
                   ▼
        ┌──────────────────────┐  due, < 4 in flight, SC known
        │ Waiting { due }      │──────────────────────────────┐
        └──────────────────────┘                              ▼
          ▲   ▲        ▲                  ┌──────────────────────────────────────────┐
          │   │        │ SIP non-2xx,     │ InFlight { call_id, rp_mr, deadline,      │
          │   │        │ SIP timeout 45 s,│            sip_accepted, reject_duplicates }│
          │   │        │ non-permanent    └──────────────────────────────────────────┘
          │   │        │ RP-ERROR,               │ 2xx: sip_accepted, deadline = now + rp_ack_timeout
          │   │        │ RP-ACK timeout          │ RP-ACK (any remembered rp_mr), or 0xC5 with TP-RD
          │   │        └─────────────────────────┤
          │   │ registration replaced            ▼
          │   │ while !sip_accepted       ┌────────────┐
          │   └──────────────────────────│ Confirmed  │
          │                               └────────────┘
          │ backoff 15 s → 300 s
          └── (attempts < 10; otherwise, or on a permanent RP-Cause, the message fails)
```

- An RP-ACK to an earlier attempt confirms a part that is `Waiting` or `InFlight`.
- An RP-ERROR to an earlier attempt leaves an `InFlight` part alone. A permanent one fails a `Waiting` part.

## Control messages (`vowifi::control::ControlMessage`)

| Variant | Direction | Fields |
|---|---|---|
| `SendSms` | submitter → agent | `line_id` (card id), `destination`, `text` |
| `SmsSubmitAccepted` | agent → submitter | `id`, `parts` |
| `SmsSubmitRejected` | agent → submitter | `reason` (worded for a person) |
| `SmsSubmitWrongLine` | agent → submitter | `serves` (the agent's own card id) |

All four answer `None` from `call_id()`.

## `SmsIntake` (status listener)

| Field | Meaning |
|---|---|
| `line` | This agent's card id |
| `enabled` | `[sms].enabled`, read at start |
| `outbox` | The shared outbox |

## Registration (`ims::RegisteredSession`, new fields)

| Field | Type | Meaning |
|---|---|---|
| `smsc` | `Option<PhoneNumber>` | The SC address from EF_SMSP, read at every registration |
| `usim_aid` | `Vec<u8>` | The USIM AID this registration selected, so a later write can select it again |
| `sms_counter` | `SimSmsCounter` | `NotRead` (not the line's first registration), `Last(u8)`, `Missing` (no EF_SMSS) or `Unreadable` |

## SIM SMS counter writer (`ims::agent::sms_counter`)

`Schedule` (the policy, tested on a fake clock):

| Field | Meaning |
|---|---|
| `latest` | The last TP-MR given out |
| `written` | The last TP-MR the SIM is known to hold |
| `refused` | A number the card refused, not offered again |
| `failures` | Unreachable writes in a row |
| `retry_at` | When to try again: 5 s doubling to 300 s |

`WriteError` is `Unreachable` (retried after a wait) or `Refused` (waits for the next number).

## Configuration

| Key | Section | Type | Default | Range |
|---|---|---|---|---|
| `sms_rp_ack_timeout_sec` | `[vowifi]` | integer | 180 | `30..=3600` |
| `sms_rp_ack_timeout_sec` | `[volte]` | integer | inherits `[vowifi]` | `30..=3600` |
| `enabled` (existing) | `[sms]` | boolean | `true` | `false` now also switches sending off |
| `outbox_capacity` | `[sms]` | integer | 32 | `1..=1024`; messages each line holds at once |

`[sms]` (`0103d82`):

| Key | Type | Default | Range | Meaning |
|---|---|---|---|---|
| `request_status_reports` | boolean | `false` | - | Set TP-SRR on every part of a message queued while on |
| `status_report_timeout_sec` | integer | 604800 (7 days) | `3600..=2592000` | Each taken part's wait for its final report |
| `retry_enabled`, `retry_interval_sec`, `retry_max_age_sec` (existing) | | | | Now govern the send and delivery notifications too: retry as `[Late]` every interval, `abandoned` after the max age, only while `retry_enabled` |

## In-memory events to the store (`ims::agent::sms_outbound::OutboxEvent`, `c754d64`, `0103d82`)

The outbox collects events under its lock; `ims::agent::sms_outbox_record` turns them into `StoreCommand`s on the line's store writer after the lock is released, in order.

| Event | When | Store command | Effect |
|---|---|---|---|
| `Started { id }` | The message's first part is handed to the network | `MarkOutboxSending` | `queued` → `sending` |
| `PartSubmitted { id, part, tp_mr }` (`0103d82`) | A part of a message awaiting reports is first sent | `RecordOutboxPartSubmitted` | Part row, not yet taken |
| `PartAccepted { id, part, tp_mr }` (`0103d82`) | A part's RP-ACK (or duplicate refusal) | `RecordOutboxPartAccepted` | Part row taken; its wait starts |
| `Progress { id, parts_sent }` | A part confirmed | `UpdateOutboxProgress` | `parts_sent` rises |
| `Finished(..)` | Every part confirmed, or the message given up | `FinishOutboxSms` | `sent`/`failed`, then the send notification and `settle` |

A received SMS-STATUS-REPORT becomes `RecordStatusReport` (`0103d82`), on the same writer. It carries the RP-ACK owed for the report (`sms_delivery::ReportAck`: `rp_mr`, `ipsmgw`, and `in_reply_to`, the report `MESSAGE`'s `Call-ID`), which the writer hands back to the agent's dispatch loop on a channel only once the report is recorded, matched or not; a report it fails to record is not acknowledged (research D30).

## `sms_outbox` (schema v7, `c754d64`; delivery columns v8, `0103d82`)

One row per sent message, however many parts it has. Inserted synchronously before the agent answers; the answer's id is `id`.

| Column | Type | Meaning |
|---|---|---|
| `id` | INTEGER PK AUTOINCREMENT | The message's id, in the submitter's answer, the web UI and `SMS ID` |
| `module_id`, `transport` | TEXT | The sending line (card id) and `vowifi`/`volte` |
| `destination`, `body` | TEXT | As submitted |
| `created_at` | TEXT (RFC 3339) | When it was queued |
| `parts_total` | INTEGER ≥ 1 | Parts after splitting |
| `parts_sent` | INTEGER ≥ 0 | Parts confirmed by the service centre. Never lowered, capped at `parts_total` |
| `send_status` | TEXT | `queued` → `sending` → `sent` \| `failed` |
| `send_error` | TEXT | Why it failed (the agent's reason, a permanent RP-Cause, or the restart reason) |
| `completed_at` | TEXT | When sending finished |
| `forwarding_status` | TEXT | Send notification: `pending` (also from insert while the message is unfinished), `sent`, `failed`, `skipped` (no webhook), `abandoned` |
| `forwarded_at`, `discord_status_code`, `attempt_count`, `last_attempt_at`, `last_error`, `claimed_until` | | As in `sms_inbox` |
| `first_seen_at` | INTEGER | When the notification became due: set by `finish`, so `retry_max_age_sec` counts from the end of sending |
| `retry_eligible` | INTEGER | `forward && retry_enabled`, snapshotted when the message finished |
| `delivery_status` (v8) | TEXT | `NULL` (no report asked, or set back once sending ends when the service centre took no part), `pending`, `in_delivery`, `delivered`, `partially_delivered`, `undelivered`, `unknown` |
| `parts_delivered` (v8) | INTEGER | Parts reported delivered, set when the message settles |
| `delivery_settled_at` (v8) | TEXT | When the delivery outcome settled; `retry_max_age_sec` for its notification counts from it |
| `delivery_notice_status` (v8) | TEXT | `NULL` until settled, then `pending`, `sent`, `failed`, `skipped`, `abandoned` |
| `delivery_notice_attempts`, `delivery_notice_last_attempt`, `delivery_notice_claimed_until` (v8) | INTEGER | Attempts (a later one is `[Late]`), the retry interval's start, the claim |
| `line_phone` (v8) | TEXT | The line's number from `P-Associated-URI` when queued, for `Phone` when `msisdn` is unset |

Indexes: `idx_sms_outbox_created_at`, `_module`, `_send`, `_retry` (v7); `idx_sms_outbox_delivery`, `idx_sms_outbox_delivery_notice` (v8).

Columns tried in review and dropped before v8 was released: `delivery_requested_at` (= `created_at`), `delivery_notice_since` (= `delivery_settled_at`), `delivery_notice_at` and `delivery_notice_error` (written, never read).

## `sms_outbox_parts` (schema v8, `0103d82`; `sent_at` v9, review fixes)

One row per part of a message awaiting reports, from the part's first send until the message settles.

| Column | Type | Meaning |
|---|---|---|
| `outbox_id` | INTEGER, `REFERENCES sms_outbox(id)` | The message. The key is declared though SQLite here does not enforce it |
| `part` | INTEGER ≥ 1 | 1-based |
| `tp_mr` | INTEGER 0–255 | What a report names the part by |
| `accepted_at` | INTEGER, nullable | When the service centre was known to take it: its RP-ACK or a report. `NULL` = not taken, not waited for |
| `waiting_since` | INTEGER | First send, then when taken, then the latest interim report; the timeout counts from it |
| `sent_at` | INTEGER, nullable | First send; never moves. A report whose TP-SCTS is more than `REPORT_CLOCK_SLACK_SECS` (2 h) before it is not about this part (a first report long after its message settled). `NULL` when not known: a row the RP-ACK made, or one taken before v9 |
| `status` | TEXT | `pending`, `delivered`, `undelivered` |
| `tp_status`, `reported_at` | INTEGER | The latest report's TP-Status and time |

Primary key `(outbox_id, part)`; index `idx_sms_outbox_parts_tp_mr (tp_mr, status)`.

## `sms_report_fingerprints` (schema v9, review fixes)

One row per final delivery report recorded, so a repeat of it is known after its message has settled and its part rows are gone. Written in `record_report`'s transaction; deleted by `expire` once `recorded_at` is `[sms].status_report_timeout_sec` old.

| Column | Type | Meaning |
|---|---|---|
| `module_id`, `transport` | TEXT | The line |
| `tp_mr` | INTEGER 0–255 | As the report named it |
| `recipient` | TEXT | As the report gave it; a repeat is byte-identical |
| `sc_timestamp` | INTEGER | TP-SCTS, Unix seconds. The same in every report on one part, so only final reports leave a row |
| `recorded_at` | INTEGER | When it was recorded |

Primary key `(module_id, transport, tp_mr, recipient, sc_timestamp)`; index `idx_sms_report_fingerprints_recorded_at`.

## Schema v7 also changes the received side (`c754d64`)

- `sms` → `sms_inbox`, `idx_sms_*` → `idx_sms_inbox_*`, every row kept. The rename runs in legacy alter mode so an unrelated stale view cannot block it, and the v1 base schema is not re-applied to a v7 store.
- `recent_sms`: the 200 latest SMS of both tables, newest first, with `direction`, `contact` (sender or destination) and `timestamp` (`received_at` or `created_at`).

## Delivery status and the status shown

```text
send_status:     queued ──► sending ──► sent | failed
delivery_status: NULL (no report asked)
                 pending ──first report──► in_delivery
                    │                          │
                    └──── not sending any more, every taken part has its final report ───►
                          delivered (n = N) | undelivered (n = 0) | partially_delivered (0 < n < N)
                    └──── every waiting part past status_report_timeout_sec ───►
                          unknown (no final report) | partially_delivered
```

`n` counts parts reported delivered; `N` is `parts_total`, so a part never sent or never taken counts as not delivered. A message with no part taken does not settle: when sending ends its `delivery_status` goes back to `NULL` (`forgo`), so it shows `failed` (Not sent) and has no delivery notification.

TP-Status: `0x00`–`0x1F` delivered; `0x40`–`0x7F` undelivered; `0x20`–`0x3F` and `0x80`+ not final (restarts the part's wait).

Shown status (`webui::queries::outbox_status`, computed on read):

| `send_status` | `delivery_status` | Shown |
|---|---|---|
| `queued`, `sending` | anything | the send status |
| `sent`, `failed` | `NULL` or `pending` | the send status |
| `sent`, `failed` | anything else | the delivery status |

## Notifications

| Notification | Columns | Posted by | When | Retry / give up |
|---|---|---|---|---|
| Send outcome (`c754d64`) | `forwarding_status` … | Agent B, handed `SmsSendReport` by the agent; after a bridge restart the returning agent (`claim_unreported`) or the retry sweep. A first post the sweep will not make (retries off) and nobody has recorded 2 min after sending ended: the supervisor's pass (`unposted`, D31) | Once the message is `sent` or `failed` | Sweep every `retry_interval_sec`, `[Late]`; `abandoned` after `retry_max_age_sec` from `first_seen_at`, only if `retry_eligible` |
| Delivery outcome (`0103d82`) | `delivery_notice_*` | Agent B, handed `SmsDeliveryReport` with the claim taken in the settling write (`Notice::Claim`); else the supervisor's pass (`Notice::Queue`, every 60 s) | Once settled | Pass, after `retry_interval_sec`, `[Late]`; `abandoned` after `retry_max_age_sec` from `delivery_settled_at`, only while `retry_enabled` |

`Notice::Skip` (no `[sms]` or no webhook) writes `skipped` in the settling write. Claims last 120 s (`FIRST_ATTEMPT_LEASE_SECS`, `NOTICE_LEASE_SECS`).

## Control messages added later (`vowifi::control::ControlMessage`)

| Variant | Commit | Direction | Fields |
|---|---|---|---|
| `SmsSendReport` | `c754d64` | Agent A → Agent B | `report`: the outbox row as its notification describes it |
| `SmsDeliveryReport` | `0103d82` | Agent A → Agent B | `notice`: the settled outcome, already claimed |
| `SmsReceived.line_phone` | `0103d82` | Agent A → Agent B | The line's learned number, for `Phone`; optional, so an older message still reads |
