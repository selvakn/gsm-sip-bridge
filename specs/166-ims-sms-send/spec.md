# Feature Specification: Send SMS over IMS from a VoWiFi or VoLTE Line, Store It and Track Its Delivery

**Feature Branch**: `166-ims-sms-send`
**Created**: 2026-11-28 (written after the fact; the work landed in three commits: `c35afb5` sending, `c754d64` storing sent SMS, `0103d82` delivery reports)
**Status**: Implemented
**Input**: Let an operator send an SMS from a chosen VoWiFi or VoLTE line. The line's IMS agent submits it as SMS-over-IP (TS 24.341 §5.3.1) through the SMS service centre read from the SIM, keeps every part until the service centre confirms it, and resends what was not confirmed without ever delivering a text twice. The first way in is the management web UI. `[sms].enabled = false` switches sending off. Every sent message is stored as one row, shown in a new SMS Outbox section of the web UI, and its outcome is posted to the `[sms]` Discord webhook like a received text. With `[sms].request_status_reports` on (off by default) every part asks the service centre for a delivery report, and the message's delivery outcome is stored, shown and posted as well.

> This specification is retrospective. It records what the three commits of this branch do and why, from the commits and the conversations in which they were built and reviewed:
>
> - `c35afb5` `feat(sms): send SMS over IMS`: User Stories 1–6, FR-001–FR-025;
> - `c754d64` `feat(sms): store sent SMS in sms_outbox and report their outcome`: User Stories 7–9, FR-026–FR-041;
> - `0103d82` `feat(sms): track delivery reports for sent SMS`: User Stories 10–11, FR-042–FR-062.

## Background

Until this feature the bridge could only **receive** SMS: over IMS (relayed `MESSAGE`s, acknowledged with an RP-ACK delivery report) and from the modem's own storage. An IMS line had no way to send one, although the registration that could carry it was already up.

Sending over IMS is not one request. Each part is an SMS-SUBMIT inside an RP-DATA inside a SIP `MESSAGE` addressed to the service centre (SC). The SIP `202 Accepted` only says the request reached the network. The SC takes the short message only when its **RP-ACK** comes back, as a `MESSAGE` request of its own. Anything between the two can be lost.

A live VoWiFi test of the first version, on 2026-11-16, delivered one single-part SMS **twice**:

1. The part went out, and the network answered `202 Accepted` within half a second.
2. The agent waited 45 s (TR1M, TS 24.011 §10) for the RP-ACK, then scheduled a retry.
3. The RP-ACK arrived 52 s after the `202`. The part was already waiting for its retry, so the RP-ACK matched nothing (`ours=false`).
4. The retry went out 8 s later with TP-RD set and was confirmed at once.

TP-RD (reject duplicates, TS 23.040 §9.2.3.25) only stops a copy that the SC still **holds**. The first copy had already been delivered, so the retry was a new short message and reached the recipient a second time. The same version also resent, after a registration was replaced, parts that the network had already accepted, which can duplicate in the same way.

Sending alone left nothing behind. A message lived only in the agent's memory, so neither the operator nor a program reading the webhook could see what had been sent, whether it went out, or whether it arrived. The received-SMS path already had all three: a store table, a web UI section and a Discord notification with retries. Sent SMS needed the same, plus what only a sent message has: a delivery report from the service centre, one per part (TS 23.040 §9.2.2.3), arriving at any time and in any order.

## Clarifications

### Session 2026-11-16

- Q: How long should a part wait for its RP-ACK once the network has accepted it? → A: 3 min by default, and configurable. It is the `sms_rp_ack_timeout_sec` key in `[vowifi]` and `[volte]`, with `[volte]` inheriting `[vowifi]`. The 45 s TR1M stays a constant, bounding only the wait for the SIP answer itself.
- Q: Does the way a message is submitted change how it is sent? → A: No. The agent takes a message from any submitter, and the web UI is only the first one. Docs, comments and errors must describe sending as something the line does, not something the web UI does.
- Q: With several lines, how does a request say which line sends? → A: By the line's card id, which is also how the web UI route names it. The request to the agent carries it too, and an agent refuses a request for any line other than its own. A phone number is not used to pick the line.

### Session 2026-11-20

- Q: What does `[sms].enabled = false` mean for sending? → A: Sending is off as well. The web UI shows no send box, a direct HTTP request is refused with an error the user can read, and the agent refuses a send request from any submitter.

### Session 2026-11-29

- Q: Is the number of messages a line holds while sending them fixed? → A: No. It is `[sms].outbox_capacity`, 32 by default, accepted range `1..=1024`, read at start. It is a limit per line, since each line's IMS agent has its own outbox. A message beyond it is still refused, not queued. The 4 parts out at once stay a constant.

### Session 2026-11-16 (storing sent SMS, `c754d64`)

- Q: How is a sent SMS stored? → A: In a new `sms_outbox` table modelled on the received-SMS table, with the Discord forwarding columns of that table. One message is one row, however many parts it has. The row keeps the total number of parts and the number sent so far, updated as each part is confirmed. Resent parts are not visible: only the message's outcome is.
- Q: What id does the submitter get? → A: The row's autoincrement id, so the store write is synchronous and happens before the answer.
- Q: What is posted, and when? → A: The message's final outcome, once every part is sent or the message is given up, like a received text, under the same `[sms]` switches.
- Q: What does the web UI show? → A: `SMS` becomes `SMS Inbox`, and a new `SMS Outbox` copies it, adding the send status and, for a message of more than one part, parts sent of total. Its header follows the Inbox: no "To ", and an arrow instead of "from". The route `#/sms` becomes `#/sms-inbox`.
- Q: Refactoring the store at the same time? → A: The table `sms` is renamed `sms_inbox` and its indexes with it, and `recent_sms` lists the 200 latest SMS of both tables, with `timestamp` (received or queued) and `contact` (sender or recipient). All in the same v7 migration. No `recent_sms_outbox` view: `recent_sms` covers both.

### Session 2026-11-18

- Q: What happens to a message being sent when the bridge stops? → A: Its unconfirmed parts are lost with the agent's memory, so the row is marked `failed` with a reason. The bridge does it as soon as it starts, before any line runs, so a line that never comes back cannot leave a message unfinished for ever. An agent restarted on its own does it for its own line.

### Session 2026-11-22 (delivery reports, `0103d82`)

- Q: Should delivery reports be supported? → A: Yes, behind a config option, in a new commit. Reports come per part, so each part's TP-MR is kept in a parts table.
- Q: What is the message's outcome? → A: `Delivered` when every part is reported delivered; `Undelivered` when none is; `Partially delivered n/N` otherwise (`n` delivered of `N` parts). If no report arrives within a configurable time (default 7 days), `Unknown`; if only some did, `Partially delivered`. The part rows are deleted in every case.
- Q: What between sending and the outcome? → A: `In delivery` from the first report. An interim report restarts its part's wait from now.
- Q: Does switching the option off stop reports? → A: No. It only stops new messages asking. A report whose part is in the parts table is handled, because that message was sent with the request.
- Q: What decides whether the delivery outcome is posted? → A: The same as every SMS notification: `[sms].enabled` and a webhook. Not the request option.
- Q: What does the web UI show before the first report, and while a long message is still being sent? → A: `Sending`, then `Sent`, until the first report. Reports on the first parts must not replace `Sending` while later parts are still going out. The delivery status is a field of its own, apart from the send status, and the backend chooses which one to show when the outbox is read.
- Q: Can a program match a report to the message it sent? → A: It must. Both notifications carry the `sms_outbox` id (`SMS ID`, a plain number with no `#`), a machine-readable `Status`, and a `Category` (`sms_received`, `sms_send`, `sms_delivery`), named like the critical alerts' own, so one handler can sort every SMS notification.
- Q: Why was `Phone` always `unknown`? → A: It came only from `msisdn`, unset on a card-reader line. It now falls back to the number the line learned at registration, stored with the sent SMS (`line_phone`).
- Q: Who posts the delivery outcome? → A: Agent B, at once, as for the send outcome (a supervisor pass every minute delayed it by up to 60 s live). The supervisor keeps only timeouts, outcomes settled while the bridge restarted, and what Agent B could not post.

### Session 2026-11-23

- Q: Why so many new columns? → A: Columns that were only written, or that duplicated another, were dropped: `delivery_notice_at`, `delivery_notice_error`, `delivery_notice_since` (= `delivery_settled_at`) and `delivery_requested_at` (= `created_at`).
- Q: A report can arrive before its part's RP-ACK. → A: A part's row is written when the part is first sent, and the RP-ACK or a report marks it taken. `waiting_since` holds the first send until then. A part never taken holds nothing up.
- Q: Why no foreign key from the parts table? → A: Add it. It is not enforced here, but the project declares its relations, and a declared structure documents the store's meaning.
- Q: Messages wait behind each other's parts (4 in flight per line). → A: Add a send status `queued`: a row is created `queued` and becomes `sending` when its first part goes out.
- Q: How is TP-MR chosen? (sending, `c35afb5`) → A: Continue the SIM's counter (EF_SMSS), read once when the line starts and written back asynchronously with retries, writing the value current at the time of the write. Not read or written while SMS is off.

### Session 2026-11-24

- Q: The SMS Outbox shows "Forwarding" while a message is still being sent. → A: The send notification is posted only when the message is finished. Hide its badge until then.
- Q: Does the delivery notification's status show anywhere? → A: Add a badge of its own beside the send notification's, once the message has settled.
- Q: When is a notification `abandoned`? → A: `retry_max_age_sec` after it became due (a received text: receipt; a sent SMS: end of sending; a delivery outcome: settling), and only while `retry_enabled`. With retries off a failed post stays `failed`, for every kind. The `abandoned` label is shown as a badge ("Forward abandoned"), not raw text, in both sections.

### Session 2026-11-25

- Q: What do the badges show with no webhook? → A: Nothing misleading: the delivery notification is `skipped` in the write that settles the message, not `pending` for up to a minute.
- Q: Should delivery reports be on by default? → A: Yes. The release note says an upgraded bridge changes behaviour. (Reversed 2026-11-30.)

### Session 2026-11-26

- Q: `Parts sent` and `Parts delivered` are "n/N" strings. → A: Split them into whole numbers, present on every message: `Parts sent` and `Parts total` in the send notification, `Parts delivered` and `Parts total` in the delivery one.

### Session 2026-11-28

- Q: After an interrupted send, does the outcome wait for parts that never went out or were never taken? → A: No. Only a part the service centre took (its RP-ACK or a report) is waited for. The outcome settles as soon as every taken part has its final report: at once for an agent restart, within a minute for a bridge restart.
- Q: A report on a part in flight when the bridge or the agent stopped can arrive after the message has settled, and is then lost. Wait for such parts? → A: No, leave it. The window is a restart within seconds of a part's `MESSAGE`, at most 4 parts, and the error only undercounts.
- Q: A message the service centre took no part of settles `Undelivered`, which hides `Not sent` and adds a second notification. → A: Give it no delivery outcome: once sending ends its delivery status goes back to `NULL`, as for a message sent without the request, so it keeps showing `Not sent` and only the send notification is posted. A message with at least one taken part keeps the usual outcome (e.g. `Partially delivered 1/3`).

### Session 2026-11-29 (delivery reports)

- Q: When does a delivery report get its RP-ACK? → A: Only once it is processed, its store record included. The `MESSAGE`'s SIP `200 OK` goes at once; the RP-ACK, with `In-Reply-To` naming that `MESSAGE`, goes once the store has recorded the report, matched or not. A report the store could not record gets no RP-ACK, so the service centre sends it again.

### Session 2026-11-30

- Q: Should delivery reports stay on by default? → A: No. `[sms].request_status_reports` defaults to `false`, so an upgraded bridge asks for no report and posts no second notification until the operator turns it on. This replaces the 2026-11-25 answer.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Send an SMS from a chosen IMS line (Priority: P1)

An operator opens the web UI, picks a VoWiFi or VoLTE line's card, types a number and a text, and sends it. The answer comes at once: queued, with the number of parts, or refused with a reason. The line then delivers the message on its own.

**Why this priority**: it is the feature.

**Independent Test**: submit a message to an agent running against a loopback SIP peer. A `MESSAGE` to the SC with an RP-DATA leaves, the `202` keeps the message held, and only the SC's RP-ACK releases it. Through HTTP: each refusal case returns its status and reason.

**Acceptance Scenarios**:

1. **Given** a registered IMS line whose SIM has an SC address, **When** a message is submitted for it, **Then** the submitter is told at once that it was queued and in how many parts, and the line sends each part to the SC.
2. **Given** a text longer than one SMS, **When** it is submitted, **Then** it goes as a concatenated message: GSM 7-bit when every character allows it, UCS-2 otherwise. No extension character and no surrogate pair (emoji) is split across two parts.
3. **Given** a bad number, an empty or oversized text, a SIM without an SC address, or a full queue, **When** a message is submitted, **Then** it is refused with a reason a person can read, and nothing is queued.
4. **Given** a circuit-switched line or an unknown line id, **When** a message is submitted through the web UI, **Then** the answer is `404`, because SMS can only be sent over IMS.
5. **Given** a line whose agent cannot be reached, **When** a message is submitted, **Then** the answer is `502`, and nothing is sent.

---

### User Story 2 - A part is delivered once, even when the SC confirms slowly (Priority: P1)

The SC accepts a part (`202`) but sends its RP-ACK late, after TR1M. Today's behaviour (the incident in Background) resends the part and the recipient gets the text twice. Instead, the line waits much longer for the RP-ACK of a part the network has accepted. It also takes a late RP-ACK to any earlier attempt as confirming the part, even while a retry is waiting.

**Why this priority**: a duplicate SMS is visible to the recipient and cannot be taken back. It was seen on the first live test.

**Independent Test**: the outbox, driven by a test clock. A part answered `202` and then RP-ACKed 52 s later is sent once. An RP-ACK arriving during a retry's backoff cancels the retry.

**Acceptance Scenarios**:

1. **Given** a part the network answered 2xx, **When** no RP-ACK has arrived 45 s, 52 s or 90 s later, **Then** the part is not sent again, and an RP-ACK at 52 s confirms it.
2. **Given** a part whose RP-ACK wait ran out, so a retry is waiting out its backoff, **When** the RP-ACK to the first attempt arrives, **Then** the part is confirmed and the retry is never sent.
3. **Given** a part sent twice, **When** an RP-ACK to either attempt arrives, **Then** the part is confirmed, and the answer to the other attempt matches nothing.
4. **Given** a registration replaced while parts are in flight, **When** the new registration is up, **Then** only parts whose `MESSAGE` was never answered are sent again. Parts the network already accepted keep waiting, because their RP-ACK is routed to the line's public identity and so reaches the new binding.

---

### User Story 3 - A part the SC did not take is sent again, and a hopeless one is given up (Priority: P1)

A part can be lost or refused: the SIP request fails, the SC answers RP-ERROR, or nothing comes back. The line sends it again after a growing wait, with the same TP-MR and TP-RD set, so an SC that still holds an earlier copy refuses the new one instead of delivering it twice. A part refused for a reason that resending cannot change fails its message at once. Every part is given up after a bounded number of attempts.

**Why this priority**: without retries an SMS is lost to any transient failure. Without a bound, a refused message holds a queue slot for good. A live line whose operator blocked SMS answered every attempt with RP-Cause 50, and the message sat unsent through half an hour of retries until the cause list was added.

**Independent Test**: the outbox with a test clock and scripted answers.

**Acceptance Scenarios**:

1. **Given** a part whose `MESSAGE` got a final non-2xx answer, could not be written, or got no SIP answer within 45 s, **When** its backoff has passed, **Then** it is sent again as a new SIP transaction with a new RP-MR, the same TP-MR and TP-RD set.
2. **Given** an RP-ERROR with a temporary RP-Cause or none, **When** it arrives, **Then** the part is retried as above.
3. **Given** an RP-ERROR whose RP-Cause is one resending cannot change (FR-016), **When** it arrives, **Then** the whole message fails at once and the log names the cause.
4. **Given** a retransmission (TP-RD set), **When** the SC refuses it as a duplicate (TP-FCS `0xC5`), **Then** the part counts as confirmed. The same refusal of a first copy, without TP-RD, does not.
5. **Given** a part that never gets through, **When** it has used its 10 attempts, **Then** the message is dropped from memory and logged as failed.
6. **Given** a long message, **When** it is sent, **Then** at most 4 parts are awaiting an answer at once, across all messages.

---

### User Story 4 - A message never leaves from the wrong line (Priority: P2)

On a host with several lines, a request names the line. The submitter finds that line's agent from what supervision wrote at startup. If that table went stale and the submitter reached another line's agent, the agent refuses rather than sending from its own number.

**Why this priority**: sending from the wrong number is silent and cannot be undone. It cannot happen while the line table is current, but nothing used to stop it when the table went stale.

**Independent Test**: an agent asked to send for another line answers "wrong line" and queues nothing. A submitter that gets that answer reports it as a routing fault, not as a refused message.

**Acceptance Scenarios**:

1. **Given** an agent serving line A, **When** a request names line B, **Then** it is refused with the line the agent does serve, and nothing is queued.
2. **Given** that refusal reaching the web UI, **When** the HTTP answer is built, **Then** it is `502 wrong_line_agent`, naming both lines.

---

### User Story 5 - Switching SMS off switches sending off (Priority: P2)

An operator who sets `[sms].enabled = false` expects SMS to be off. The web UI shows no send box, a request sent directly to the HTTP route gets an error explaining why, and the agent itself refuses a send request, so no later submitter can get around the setting.

**Why this priority**: the setting already turned off SMS monitoring and forwarding. Leaving sending on behind it would surprise the operator.

**Independent Test**: with `[sms].enabled = false`, the overview reports SMS off, the route answers `403 sms_disabled` even for a malformed body, and the agent refuses `SendSms` and queues nothing.

**Acceptance Scenarios**:

1. **Given** `[sms].enabled = false`, **When** the overview is drawn, **Then** no line card has a send box.
2. **Given** `[sms].enabled = false`, **When** `POST /api/lines/{id}/sms` is called, **Then** it answers `403` with `error: sms_disabled` and a detail naming `[sms].enabled`, before looking at the body or the line.
3. **Given** `[sms].enabled = false`, **When** an agent gets a send request for its own line, **Then** it refuses it with the same reason and queues nothing.

---

### User Story 6 - The SIM's SMS numbering carries on (Priority: P3)

A handset numbers each SMS-SUBMIT one above the last (TP-MR, TS 23.040 §9.2.3.6) and keeps the last number on the SIM (EF_SMSS). The line continues that numbering and saves each new number back to the SIM, so numbering carries on across agent restarts and across whatever else sends with the SIM.

**Why this priority**: an SC detects duplicates by TP-MR and sender. A random start after each restart may collide with a recent number. It is hardening, not a precondition for sending.

**Independent Test**: a scripted card. Parts continue the SIM's counter and wrap after `FF`. A card without EF_SMSS keeps the line's own numbering. A write that cannot reach the card is retried with a doubling wait, and saves the latest number once the card is back.

**Acceptance Scenarios**:

1. **Given** a SIM whose EF_SMSS holds `6D`, **When** the line sends its next part, **Then** the part's TP-MR is `6E`, and `6E` is written back to the SIM in the background.
2. **Given** a write that cannot reach the card (the modem's port held, the reader gone), **When** it fails, **Then** it is tried again after 5 s, doubling to 5 min, with whatever number is latest then.
3. **Given** a card that refuses the write, **When** it does, **Then** it is not asked again until a new number is given out.
4. **Given** a SIM without EF_SMSS, or one that could not be read at start, **When** parts are sent, **Then** numbering starts at random, as before. An unread counter is still overwritten by the line's numbers.
5. **Given** `[sms].enabled = false`, **When** the line registers, **Then** the counter is neither read nor written.

---

### User Story 7 - Every sent SMS is stored and shown (Priority: P1)

An operator who sends a message, from the web UI or any other submitter, finds it afterwards in an SMS Outbox section beside the SMS Inbox: when it was queued, to whom, from which line, its text, where its sending stands, and for a long message how many parts went out. The id the submitter got is that row's id.

**Why this priority**: without it a sent message leaves no trace once the agent forgets it, and a submitter cannot refer to it later.

**Independent Test**: submit through the agent against a loopback peer with a real store. One row appears before the answer, with the answer's id, and moves `queued` → `sending` → `sent`. `GET /api/sms/outbox` lists it with the same filters as the inbox.

**Acceptance Scenarios**:

1. **Given** an accepted submission, **When** the answer is sent, **Then** the message is already stored as one row, and the answer's id is the row's id.
2. **Given** a store that cannot record the submission, **When** it is submitted, **Then** it is refused and nothing is sent.
3. **Given** a request for another line, or SMS switched off, **When** it is submitted, **Then** nothing is stored.
4. **Given** a message waiting behind other messages' parts (4 in flight per line), **When** it is listed, **Then** it is `queued`, and it becomes `sending` when its first part goes out.
5. **Given** a multipart message, **When** each part is confirmed, **Then** its parts-sent count rises, never past the total and never down, and a resent part counts once.
6. **Given** the web UI, **When** the operator opens SMS Outbox, **Then** each message has one card like an Inbox card, with its status, `n/N` parts for a message of more than one part, and its forwarding badge once the message is finished.

---

### User Story 8 - The send outcome reaches the webhook (Priority: P2)

A program or person reading the `[sms]` Discord webhook learns how each sent message ended, `SMS to … sent` or `not sent`, under the same switches and retries as received texts, and can tell which message it was and how many parts went out without parsing text.

**Why this priority**: the webhook is how the bridge reports SMS to the outside. A sent message that ends unseen there is the gap this closes.

**Independent Test**: a Discord stub. A finished message is posted once, a failed post is retried by the sweep as `[Late]`, and nothing is posted while the message is still queued or being sent.

**Acceptance Scenarios**:

1. **Given** a message whose every part is confirmed, **When** it finishes, **Then** one `SMS to … sent` is posted with `SMS ID`, `Category` = `sms_send`, `Status` = `sent`, `Parts sent` and `Parts total`.
2. **Given** a message given up, **When** it finishes, **Then** `SMS to … not sent` is posted with `Status` = `failed` and the reason.
3. **Given** a failed post, **When** the retry sweep runs after `retry_interval_sec`, **Then** it is posted again as `[Late]`, with `Originally finished`, and given up `retry_max_age_sec` after the message finished only while `retry_enabled`.
4. **Given** no webhook, **When** the message is stored, **Then** its notification is `skipped` from the start.
5. **Given** a message still being sent, **When** the SMS Outbox is drawn, **Then** it shows no forwarding badge yet.

---

### User Story 9 - A restart leaves no message unfinished (Priority: P2)

The bridge or a line's agent stops while a message is being sent. The parts it held are gone, so the message ends `failed`, with a reason saying so, and its outcome is still posted, even if that line never comes back.

**Why this priority**: otherwise a message would show `sending` for ever, and its notification would never be posted.

**Independent Test**: seed unfinished rows, then start the bridge's supervisor or a line's agent against the store.

**Acceptance Scenarios**:

1. **Given** unfinished messages on several lines, **When** the bridge starts, **Then** every one is `failed` with `the bridge or the line's IMS agent restarted before every part was confirmed`, before any line's agent runs, keeping its parts-sent count.
2. **Given** such a message, **When** its line's agent starts, **Then** the agent claims its notification once and relays it. **When** the line never starts, **Then** the retry sweep posts it.
3. **Given** an agent restarted on its own, **When** it starts, **Then** it fails its own line's unfinished messages and relays their outcomes.

---

### User Story 10 - Delivery reports show whether a sent SMS arrived (Priority: P2)

With `[sms].request_status_reports` on (it is off by default), every part asks the service centre for a delivery report. The operator sees each message move from its send outcome to `In delivery` and then to `Delivered`, `Undelivered`, `Partially delivered n/N` or `Unknown`.

**Why this priority**: `sent` only says the service centre took the message. Whether the recipient got it is what the operator wants to know.

**Independent Test**: store tests on a fixed clock for every report order, interim report and timeout. Loopback tests where the agent answers an SMS-STATUS-REPORT `200 OK` at once and RP-ACK only once the store has recorded it, settling the message, and where a report the store cannot record, or one received with no store, gets no RP-ACK. The outbox status chosen at read time for every combination.

**Acceptance Scenarios**:

1. **Given** a message sent with the request, **When** its first report arrives, **Then** it shows `In delivery`, unless parts are still being sent, in which case it keeps showing `Sending`.
2. **Given** every part the service centre took reported delivered, **When** the message is no longer being sent, **Then** it settles `Delivered`. All reported undelivered: `Undelivered`. Some of each: `Partially delivered n/N`.
3. **Given** an interim report on a part, **When** it arrives, **Then** that part's wait restarts from now, and no outcome is set.
4. **Given** a part with no final report `status_report_timeout_sec` after it was taken or last reported on, **When** every part still waiting is past its wait, **Then** the message settles `Unknown` if no final report came, or `Partially delivered n/N` if some did.
5. **Given** a report that arrives before its part's RP-ACK, **When** it is matched, **Then** it is recorded against that part, and the part counts as taken.
6. **Given** a part never sent or never taken (no RP-ACK, no report), **When** the message settles, **Then** that part holds nothing up and counts as not delivered.
7. **Given** a message the service centre took no part of (given up, or interrupted while `queued`), **When** sending ends, **Then** it gets no delivery outcome: it keeps showing `Not sent`, and no delivery notification is posted.
8. **Given** a message sent with the request and the option switched off afterwards, **When** its reports arrive, **Then** they are still handled.
9. **Given** a report for another line, another recipient, or a message already settled, **When** it arrives, **Then** it matches nothing, is still acknowledged, and changes nothing.
10. **Given** a report, **When** it arrives, **Then** its `MESSAGE` is answered `200 OK` at once, and its RP-ACK goes only once the store has recorded the report.
11. **Given** a report the store cannot record (a store error, or no store this run), **When** it arrives, **Then** it is answered `200 OK` but gets no RP-ACK, so the service centre sends it again.

---

### User Story 11 - The delivery outcome reaches the webhook (Priority: P3)

Each settled delivery outcome is posted to the `[sms]` webhook as a second notification after the send one, with the same `SMS ID`, so a program can match the two. A report-settled outcome is posted at once; one settled by timeout or while the bridge restarted is posted by the supervisor.

**Why this priority**: it completes the report for a program reading the webhook. The web UI already shows the outcome.

**Independent Test**: store and supervisor-pass tests with a Discord stub: posted once, claims honoured, retried as `[Late]`, abandoned only while retries are on, skipped without a webhook.

**Acceptance Scenarios**:

1. **Given** an outcome settled by a report, **When** it is written, **Then** it is claimed in the same write and handed to Agent B, which posts `SMS to … delivered` (or `partially delivered (n/N)`, `undelivered`, `delivery unknown`) with `SMS ID`, `Category` = `sms_delivery`, `Status`, `Parts delivered` and `Parts total`.
2. **Given** a claim Agent B did not use, **When** it runs out (2 min), **Then** the supervisor posts the outcome. Both claim before posting, so it is posted once.
3. **Given** an outcome settled by timeout or after a bridge restart, **When** the supervisor's pass runs (every minute), **Then** it settles and posts it.
4. **Given** a failed post, **When** `retry_interval_sec` has passed and `retry_enabled` is on, **Then** it is posted again as `[Late]` with `Originally settled`, and `abandoned` after `retry_max_age_sec` from settling. With retries off it stays `failed`.
5. **Given** SMS or the webhook off, **When** the outcome settles, **Then** its notification is `skipped` in the same write. `In delivery` is never posted.
6. **Given** the SMS Outbox, **When** a message has settled, **Then** a second badge shows how its delivery notification went (`Forwarding report`, `Report forwarded`, `Report forward failed`, `Report forward abandoned`, `Report not forwarded`), and none when both notifications were skipped.

---

### Edge Cases

- **An RP-ACK or RP-ERROR while an inbound call rings** (review 2026-11-29). The ring and ACK waits park the dispatch loop, and used to drop every `MESSAGE`; the part then timed out and was sent again after it was delivered. They now hand it to the loop's `MESSAGE` handler (FR-012a).
- **A late RP-ACK after the message left memory.** It matches nothing and is answered `200 OK` as received, with nothing else done.
- **An RP-ERROR to an earlier attempt while a retry is in flight.** The retry stands, and no extra retry is scheduled. A *permanent* RP-ERROR to an earlier attempt fails the message only while the part is waiting, not while a newer attempt is in flight.
- **The SC address changes at a full registration.** Every registration reads EF_SMSP again, and the outbox follows it before each pass.
- **A renewal between attempts.** Each attempt is built from the registration as it is at that moment, so a retry after a renewal carries the new association's `Via` and `Security-Verify`.
- **The agent restarts.** Unconfirmed messages are lost. That is logged when the message is accepted. A TP-MR given out just before the stop may not have reached the SIM, and the next agent then repeats it.
- **An RP-MR is still remembered for an unconfirmed part.** It is not reused for another attempt. Only if all 256 values are remembered does one of them go out again, never one in flight.
- **All of `MAX_CONCAT_PARTS` (255) used.** A longer text is refused by the agent's own splitter, with its wording. The web UI's 40 000-character cap only stops an absurd request from reaching the agent.
- **A modem line's counter write meets other users of the AT port.** It takes the line's modem lock first, like the registration and the SMS sweep. A lock not granted in time counts as the card being out of reach.
- **A message that waits its turn.** Up to 4 parts of a line's messages are in flight at once, so a message can stay `queued` while earlier ones are sent. Parts of later messages can overtake a part waiting out its backoff; the recipient joins a long message by its UDH, not by arrival order.
- **A part sent but not confirmed when the agent stops.** It is not counted in `parts_sent`, though the recipient may get it. If its report arrives before the message settles, it is still matched and counts as taken; after the message has settled it matches nothing, and the outcome undercounts that part. Accepted as a limitation (clarification 2026-11-28).
- **Reports on the first parts while later parts are still being sent.** They are recorded and the message becomes `in_delivery` in the store, but the outbox still shows `sending`, and no outcome is set until sending ends.
- **The last report and the end of sending in either order.** Both run `settle`, which recounts the part rows, so the outcome is set once, by whichever comes second. The supervisor's pass writes only where no outcome is set yet.
- **A TP-MR reused within the wait.** 256 values wrap within 7 days on a busy line. Among parts of the same line and recipient still awaiting a report, the one taken closest to the report's TP-SCTS wins.
- **A report repeated after its message settled, once a newer part to the same recipient reused the TP-MR** (review 2026-11-29). Settling deleted the older message's part rows, so the repeat would match the newer part and give it the older outcome. The service centre resends reports routinely (the operator's `400`), and a busy line wraps its TP-MR in minutes. Every final report now leaves a fingerprint (line, TP-MR, recipient, TP-SCTS), and a report matching one is a repeat: it matches nothing and is acknowledged (FR-045a).
- **A first report long after its message settled** (by timeout). No fingerprint knows it. A report whose TP-SCTS is more than 2 h before a part's first send is not about that part (FR-045b).
- **A network that refuses our RP-ACK to its report.** Seen live: the operator answers `400` ("SMS: Failed to find user scb list") and the service centre resends the report about 1.5–2 min later. The repeat matches nothing (its part already has its outcome) and is ignored. Reports of a long message then arrive about every 12 s.
- **The store cannot record a report** (an SQLite error, or no store this run). The report gets `200 OK` and no RP-ACK, and the service centre sends it again.
- **A report recorded but not yet acknowledged.** Its RP-ACK goes on the dispatch loop's next pass. The ring wait of an inbound call sends it too (FR-012a). If the agent stops first, the service centre sends the report again; the repeat matches nothing new and is acknowledged.
- **No webhook, or the webhook removed after an outcome settled.** The notification is `skipped` in the settling write; one already `pending` is skipped by the supervisor's next pass.
- **A message that no part of was taken** (given up at once, e.g. RP-Cause 50, or interrupted while `queued`). Its delivery status is set back to `NULL` once sending ends: it shows `Not sent`, gets no delivery notification, and a late report on it matches nothing.
- **Part rows left behind.** The supervisor's pass deletes any whose message no longer awaits reports.

## Requirements *(mandatory)*

### Functional Requirements

**A. Submission**

- **FR-001**: A line's IMS agent MUST accept a send request (destination, text, line id) from any submitter over its status port, and answer at once, without waiting on the network: queued with a message id and part count, refused with a reason, or "wrong line".
- **FR-002**: The agent MUST refuse a request that names a line other than its own before anything else, queueing nothing (US4).
- **FR-003**: With `[sms].enabled = false` the agent MUST refuse every request next, queueing nothing (US5).
- **FR-004**: The agent MUST refuse a bad destination number, an empty text, a text needing more than 255 parts, a line whose SIM gave no SC address, and a submission beyond the line's `[sms].outbox_capacity` held messages (default 32). Each reason is worded for a person.

**B. Encoding**

- **FR-005**: A text MUST be encoded in GSM 7-bit (default alphabet plus extension table) when every character allows it, and UCS-2 otherwise.
- **FR-006**: A text MUST fit one part up to 160 septets (GSM 7-bit) or 70 UTF-16 units (UCS-2). Beyond that it MUST be split into parts of 153 septets or 67 units with a concatenation UDH. A two-septet extension character and a surrogate pair MUST never be split across parts.
- **FR-007**: The receive path and the send path MUST share one codec for GSM 7-bit, UCS-2, the concatenation UDH and address coding.

**C. Transport**

- **FR-008**: Each part MUST go as an SMS-SUBMIT in an MO RP-DATA (TS 24.011) in a SIP `MESSAGE` (`application/vnd.3gpp.sms`) addressed to the SC's E.164 number as a `tel:` URI, with `Request-Disposition: no-fork` and the line's `P-Access-Network-Info`, through the same route set as the delivery report.
- **FR-009**: The SC address MUST be read from the SIM's EF_SMSP at every registration. A card without one, or a failed read, MUST only cost the line the ability to send, and is logged. Registration continues.
- **FR-010**: Each attempt MUST be built from the registration as it is when sent (`Via`, `CSeq`, `Security-Verify`).

**D. Confirmation and retry**

- **FR-011**: A part MUST count as delivered only on the SC's RP-ACK, or on a duplicate refusal (TP-FCS `0xC5`) of an attempt that carried TP-RD. A message MUST leave memory once every part is confirmed.
- **FR-012**: A part MUST be sent again after a SIP failure, no SIP answer within 45 s (TR1M), a non-permanent RP-ERROR, or no RP-ACK within `sms_rp_ack_timeout_sec` of the network's 2xx. A retry MUST keep the part's TP-MR, set TP-RD, and use a new RP-MR and SIP transaction.
- **FR-012a**: A `MESSAGE` (an RP-ACK or RP-ERROR, a delivery report, an incoming SMS) that arrives while the dispatch loop is parked in an inbound call's ring or ACK wait MUST be handled there by the loop's own `MESSAGE` handler, not dropped (review 2026-11-29).
- **FR-013**: The wait before a retry MUST be 15 s, doubling per attempt to at most 300 s. A part MUST be given up after 10 attempts, failing its message.
- **FR-014**: Every RP-MR a part was sent with MUST be remembered, and not given to another attempt, until the part is confirmed. An RP-ACK to any of them MUST confirm the part, including while a retry waits out its backoff.
- **FR-015**: When the registration is replaced, only parts whose `MESSAGE` was never answered MUST be sent again at once. Accepted parts MUST keep waiting for their RP-ACK.
- **FR-016**: An RP-ERROR with RP-Cause 1, 8, 10, 21, 29, 30, 50, 69, 95, 96, 97 or 99 (TS 24.011 Annex E) MUST fail the message at once, naming the cause. Other causes, and a missing one, MUST be retried.
- **FR-017**: At most 4 parts MUST be awaiting an answer at once, across all messages.
- **FR-018a**: `[sms].outbox_capacity` MUST set how many messages each line's agent holds at once, default 32, accepted range `1..=1024`. A value outside it MUST fail startup naming the key (clarification 2026-11-29).
- **FR-018**: `sms_rp_ack_timeout_sec` MUST be settable in `[vowifi]` and `[volte]`, default 180, accepted range `30..=3600`. A value outside it MUST fail startup naming the key. `[volte]` MUST inherit `[vowifi]`'s value when unset.

**E. Numbering**

- **FR-019**: Each part's TP-MR MUST be given when it is first sent, one above the last given, continuing the SIM's EF_SMSS read at the line's first registration. Without that counter, numbering MUST start at random.
- **FR-020**: Every number given out MUST be saved to EF_SMSS in the background, never delaying a send. An unreachable card MUST be retried after 5 s, doubling to 5 min, with the latest number. A refusal MUST wait for the next number. On a modem line the write MUST take the line's modem lock. On a reader line the SELECT and the READ or UPDATE MUST run in one card transaction.
- **FR-021**: With `[sms].enabled = false` the counter MUST be neither read nor written.

**F. Web UI**

- **FR-022**: Each VoWiFi and VoLTE line card MUST offer a send box (number, text, a running part count, a send button), unless SMS is off. The part count MUST follow FR-006, filling each part with whole characters (review 2026-11-29). A half-typed message and the last result MUST survive the overview's periodic redraws.
- **FR-023**: `POST /api/lines/{id}/sms` MUST require a session and a JSON body (`415` otherwise), find the line's agent by card id, and answer `202` with `{id, parts}`, `400` for an empty number or text, `404` for a line that is not an IMS line, `422` with the agent's reason, `502` when the agent is unreachable or serves another line, and `403 sms_disabled` when SMS is off. `GET` on the route MUST be `405`.
- **FR-024**: `GET /api/overview` MUST report `bridge.sms_enabled`.

**G. Bounds**

- **FR-025**: The stall watchdog's derived worst cases MUST count each registration's EF_SMSP read and the first registration's EF_SMSS read, keeping their margin.

**H. Storing sent SMS (`c754d64`)**

- **FR-026**: Each accepted submission MUST be stored as one `sms_outbox` row before the agent answers, and the answer's id MUST be the row's id. A submission the store cannot record MUST be refused. A request for another line, or one made while SMS is off, MUST store nothing.
- **FR-027**: A row MUST hold the line, transport, destination, text, when it was queued, the total parts, the parts confirmed so far, the send status, the error and when sending finished, plus the received-SMS table's forwarding and retry columns.
- **FR-028**: The send status MUST be `queued` when stored, `sending` from the moment the agent hands the message's first part to the network, then `sent` or `failed`. A resent part MUST NOT be visible as a state of its own.
- **FR-029**: The parts-sent count MUST rise as parts are confirmed (an RP-ACK to any attempt, or a duplicate refusal), never past the total, never down, and never after the outcome.
- **FR-030**: Store writes after the submission MUST go through the line's store writer, never holding the outbox lock across a write.
- **FR-031**: At start, before any line's agent runs, the bridge MUST mark every `queued` or `sending` row `failed` with `the bridge or the line's IMS agent restarted before every part was confirmed`, keeping its parts-sent count. A line's agent MUST do the same for its own line when it starts, and claim and relay the outcomes the bridge failed for that line.
- **FR-032**: Schema v7 MUST create `sms_outbox`, rename `sms` to `sms_inbox` and its `idx_sms_*` indexes to `idx_sms_inbox_*` with every row kept, and redefine `recent_sms` as the 200 latest SMS of both tables, with `direction`, `contact` (sender or recipient) and `timestamp` (received or queued). A v7 store MUST NOT get the v1 `sms` table back on restart.

**I. The send notification (`c754d64`, fields completed in `0103d82`)**

- **FR-033**: A finished message MUST be relayed to Agent B (`ControlMessage::SmsSendReport`) and posted to the `[sms]` webhook as `SMS to … sent` or `SMS to … not sent`, under `[sms]`'s switches, with the received-SMS table's first-attempt lease. Nothing MUST be posted while the message is `queued` or `sending`.
- **FR-034**: The send notification MUST carry `Parts sent` and `Parts total` as whole numbers on every message, and the error when it failed.
- **FR-035**: The retry sweep MUST serve both tables: a failed post is retried as `[Late]` with `Originally finished`, and `abandoned` `retry_max_age_sec` after the message finished, only while `retry_enabled` (snapshotted as `retry_eligible` when the message finished). Without a webhook the notification MUST be `skipped` from the start. With retries off the first post MUST still be made, once, including for a line that does not start again.
- **FR-036**: `sms-status`, `sms_undelivered`, `sms_abandoned`, the oldest-undelivered age and `sms_forwarded_total` MUST include sent-SMS outcomes. `sms_forwarded_total` and `sms_undelivered` MUST gain a `direction` label (`inbound`, `outbound`).
- **FR-037**: A Discord description MUST be cut on a character boundary, so a long non-Latin text cannot panic the post.

**J. Web UI for sent SMS (`c754d64`)**

- **FR-038**: `SMS` MUST become `SMS Inbox` at `#/sms-inbox`, and a new `SMS Outbox` at `#/sms-outbox` MUST list `GET /api/sms/outbox` with the Inbox's filters (line, and a text search over the recipient and the body) and paging. `GET /api/sms` keeps serving the Inbox.
- **FR-039**: An Outbox card MUST show the message like an Inbox card (recipient, an arrow to the line, time, text), its status, and `n/N` parts for a message of more than one part.
- **FR-040**: The forwarding badge MUST be hidden while the message is `queued` or `sending` and its notification `pending`.
- **FR-041**: `abandoned` MUST be shown as a badge ("Forward abandoned") in both sections.

**K. Delivery reports (`0103d82`)**

- **FR-042**: `[sms].request_status_reports` (boolean, default `false`) MUST set TP-SRR on every part of a message queued while it is on. The choice MUST be made per message when it is queued.
- **FR-043**: An SMS-STATUS-REPORT in an RP-DATA MUST be decoded (TP-MR, TP-RA, TP-SCTS, TP-Status) and acknowledged with an RP-ACK, whether or not it matches anything, once it is recorded (FR-043a). A report cut short, or one on an SMS-COMMAND, has nothing to record and MUST be acknowledged at once.
- **FR-043a**: The RP-ACK for a report on a sent SMS MUST go only after the store has recorded the report, and MUST name the report's `MESSAGE` in `In-Reply-To`; the `MESSAGE`'s SIP `200 OK` MUST NOT wait for it. A report the store could not record, or one received with no store, MUST NOT be acknowledged, so the service centre sends it again.
- **FR-044**: Each part of a message awaiting reports MUST get a part row with its TP-MR when it is first sent. Its RP-ACK, or a report on it, MUST mark it taken, and only a taken part MUST be waited for.
- **FR-045**: A report MUST be matched to a part of the same line and transport, still awaiting a final report, with its TP-MR and with a recipient equal by digits (leading zeros dropped; 7 or more digits also matching the end of a longer number). Among several, the part taken closest to the report's TP-SCTS MUST win.
- **FR-045a**: Each final report recorded MUST leave a fingerprint (line and transport, TP-MR, recipient as reported, TP-SCTS), kept for `[sms].status_report_timeout_sec`. A report matching a fingerprint MUST match no part, whatever its TP-Status. Only final reports MUST leave one, since every report on a part carries the same TP-SCTS (review 2026-11-29, maintainer).
- **FR-045b**: A part MUST NOT match a report whose TP-SCTS is more than 2 h before the part was first sent (`sent_at`). A part whose first send is not known, or a report without a readable TP-SCTS, MUST be matched as by FR-045 (review 2026-11-29).
- **FR-046**: TP-Status `0x00`–`0x1F` MUST count as delivered, `0x40`–`0x7F` as undelivered, and anything else as not final, restarting that part's wait.
- **FR-047**: The delivery status MUST be stored apart from the send status: `NULL` (no report asked, or nothing to report on: FR-048a), `pending` until the first report, `in_delivery` from it (even while parts are still being sent), then `delivered`, `partially_delivered`, `undelivered` or `unknown`.
- **FR-048**: A message MUST settle only when it is no longer being sent and every taken part has its final report: `delivered` when every part was delivered, `undelivered` when none was, `partially_delivered` (with the count) otherwise, where the total counts every part of the message.
- **FR-048a**: A message the service centre took no part of MUST get no delivery outcome: once it is no longer being sent, its delivery status MUST go back to `NULL` and its part rows MUST be deleted, so it shows its send outcome and no delivery notification is posted.
- **FR-049**: Each taken part MUST wait `[sms].status_report_timeout_sec` (default 604800, range `3600..=2592000`) for its final report, counted from when it was taken or its latest interim report. A message whose waiting parts are all past their wait MUST settle `unknown` (no final report) or `partially_delivered`. A message still being sent MUST be overdue only once that time has passed since it was queued too.
- **FR-050**: A message's part rows MUST be deleted when it settles. Rows whose message no longer awaits reports MUST be deleted by the supervisor's pass.
- **FR-051**: Reports MUST be handled whatever `request_status_reports` says now.
- **FR-052**: Schema v8 MUST add `delivery_status`, `parts_delivered`, `delivery_settled_at`, `delivery_notice_status`, `delivery_notice_attempts`, `delivery_notice_last_attempt`, `delivery_notice_claimed_until` and `line_phone` to `sms_outbox`, and the `sms_outbox_parts` table with a declared foreign key to `sms_outbox`.
- **FR-052a**: Schema v9 MUST add `sent_at` (first send, Unix seconds) to `sms_outbox_parts`, copied from `waiting_since` for a part not yet taken and `NULL` otherwise, and the `sms_report_fingerprints` table (review 2026-11-29).

**L. Showing the delivery (`0103d82`)**

- **FR-053**: `GET /api/sms/outbox` MUST return a `status` chosen at read time: the send status while `queued` or `sending`, then `sent` or `failed` while no report has arrived, then the delivery status. It MUST also return `delivery_status`, `parts_delivered` and `delivery_notice_status`.
- **FR-054**: The SMS Outbox MUST show that one status badge, and, once the message has settled, a badge for its delivery notification, unless both notifications were skipped.

**M. The delivery notification (`0103d82`)**

- **FR-055**: A settled outcome MUST be posted to the `[sms]` webhook whenever `[sms].enabled` is on and a webhook is set, whatever `request_status_reports` says now. `in_delivery` MUST NOT be posted.
- **FR-056**: An outcome settled by a report or at the end of sending MUST be claimed for 2 min in the write that settles it and relayed to Agent B (`ControlMessage::SmsDeliveryReport`), which posts it at once and records the result.
- **FR-057**: The supervisor MUST, every minute on every line including lines no longer running: settle messages whose reports are all in, settle overdue ones, and post outcomes that are unclaimed or whose claim ran out. Both sides MUST claim before posting.
- **FR-058**: A failed post MUST be retried as `[Late]` with `Originally settled` after `retry_interval_sec`, and `abandoned` `retry_max_age_sec` after the outcome settled, only while `retry_enabled`. With retries off it MUST stay `failed`.
- **FR-059**: With SMS or the webhook off, the notification MUST be `skipped` in the write that settles the message. One left `pending` when the webhook is later removed MUST be skipped by the next pass.
- **FR-060**: The delivery notification MUST carry `SMS ID`, `Category` = `sms_delivery`, `Status` (`delivered`, `partially_delivered`, `undelivered`, `unknown`), `Module`, `To`, `Phone`, `Parts delivered` and `Parts total` as whole numbers on every message, and `Sent`.
- **FR-061**: Every SMS notification MUST carry a `Category` (`sms_received`, `sms_send`, `sms_delivery`). The send notification MUST also carry `SMS ID` and `Status` (`sent`, `failed`). `SMS ID` MUST be the bare number.
- **FR-062**: An SMS notification's `Phone` MUST be the line's configured `msisdn`, else the number the line learned at registration: stored with a sent SMS (`line_phone`), sent with a received one, or the number the line last gave Agent B.

### Key Entities

- **Message**: one text for one destination, held by the line's agent until every part is confirmed or the message fails. It has an id, the destination and its parts.
- **Part**: one SMS-SUBMIT. It has a TP-MR that is fixed for its life, an attempt count, the RP-MRs of every attempt so far, and a state: waiting until a time, in flight (with Call-ID, RP-MR, deadline and whether the SIP request was accepted), or confirmed.
- **Send request**: line id, destination and text, from any submitter to one line's agent. The answer is accepted (id, parts), rejected (reason) or wrong line (the line the agent serves).
- **SIM SMS counter**: byte 1 of EF_SMSS, the TP-MR of the last SMS-SUBMIT sent with the SIM.
- **Outbox row** (`sms_outbox`, `c754d64`): one sent message: line, transport, destination, text, `created_at`, parts total and sent, send status and error, `completed_at`, the forwarding and retry columns of the send notification, and (`0103d82`) the delivery status, parts delivered, `delivery_settled_at`, the delivery notification's columns and `line_phone`.
- **Part row** (`sms_outbox_parts`, `0103d82`): one part of a message awaiting reports: part number, TP-MR, `accepted_at` (when taken; `NULL` until then), `waiting_since`, `sent_at` (first send, v9), its own outcome and the TP-Status of its latest report. Exists only until its message settles.
- **Delivery notice**: the delivery outcome's Discord notification, kept in the outbox row: status, attempts, last attempt, claim.
- **Display status**: the one status the SMS Outbox shows, chosen from the send and delivery statuses when the outbox is read.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A part whose RP-ACK arrives up to `sms_rp_ack_timeout_sec` after the network's 2xx is delivered exactly once. The 52 s case from the live incident is reproduced by a test and sends one copy.
- **SC-002**: A send request is answered within the web UI's 5 s reply bound on a healthy agent, whatever the network is doing.
- **SC-003**: A message refused with a permanent RP-Cause fails at its first refusal, not after 10 attempts (about half an hour).
- **SC-004**: No request can queue a message on an agent for a line other than its own, or while `[sms].enabled = false`.
- **SC-005**: Live, on a VoWiFi line, sends after the duplicate fix arrive once.
- **SC-006**: Every existing receive-path test passes unchanged after the codec is shared.
- **SC-007**: Every accepted submission has exactly one `sms_outbox` row before its answer, and no message is left `queued` or `sending` after the bridge has started.
- **SC-008**: Each finished message and each settled delivery outcome is posted once, whichever process posts it; a later attempt after a failed post is marked `[Late]`.
- **SC-009**: A report-settled delivery outcome is posted in the same second it settles (live: the 8-part SMS's outcome was posted the second its last report arrived), not up to a minute later.
- **SC-010**: Live, on a VoWiFi line with a card-reader SIM, messages of 1, 3 and 8 parts settle `Delivered` from the operator's reports, every part reported, and each outcome is accepted by the webhook.
- **SC-011**: No outcome waits on a part the service centre never took: after an interrupted send the outcome settles as soon as every taken part has its final report.

## Assumptions

- The SC is reached by its E.164 number from EF_SMSP as a `tel:` URI. TS 24.341 prefers the SC's PSI where the UE has one, and allows this alternative. No line here exposes a PSI.
- 3 min for the RP-ACK wait: the live SC answered 52 s after its `202`. The value is configurable because other SCs may be slower.
- Holding messages in memory is acceptable for a first version. A restart loses unconfirmed messages and logs that it may.
- A line's card id is stable for the life of the supervision files the daemon reads, so it can address an agent.
- `[sms].enabled` is one bridge-wide switch for SMS, covering sending as well as monitoring and forwarding.
- One row per message, not per part: a resent part is a detail of sending, and the operator cares about the message.
- The bridge's own `parts_sent` is pessimistic: a part sent but not confirmed before a restart is not counted, though the recipient may get it. Only the service centre's answer could say otherwise, and nobody is waiting for it.
- The service centre may report a part delivered before its RP-ACK reaches the bridge; it never reports a part it was not sent.
- Some operators send no reports over IMS for some destinations. No report is `Unknown`, never `Undelivered`.
- 7 days as the default report wait is the maintainer's choice, long enough for a recipient whose phone is off for days, and settable from 1 hour to 30 days.
- Agent B can post at once because the agent already hands it every other SMS notification. The supervisor is needed only for what outlives a line: timeouts, restarts, removed lines.

## Out of Scope

- Resending, or recovering, the parts of a message interrupted by a restart. The message fails, and its outcome says why.
- Matching a report on a part that was in flight at a restart once its message has settled. The delivery outcome of such a message may undercount (clarification 2026-11-28).
- A separate "awaiting delivery report" state in the web UI. It was tried and dropped: before the first report the message shows its send outcome.
- Posting interim delivery states (`In delivery`, a part's report) to Discord. Only the settled outcome is posted.
- Fixing the operator's `400` to the bridge's RP-ACK to a delivery report. It is the operator's ("SMS: Failed to find user scb list"), already known from received SMS, and reported to it. Reports and texts still arrive, more slowly.
- Buffering a report that matches nothing for a part sent later. A part row is written when the part is first sent, so a report cannot precede its row.
- Changing the received-SMS notification's existing fields. It only gains `Category` (and the `Phone` fallback).
- A per-line override of `sms_rp_ack_timeout_sec` (`[[vowifi.line]]`, `[[volte.line]]`). This was offered and not asked for.
- Choosing the sending line by its phone number. The card id identifies a line, and the number is only a property of it.
- Sending from a circuit-switched line (the modem's own `AT+CMGS`).
- Addressing the SC by a PSI.
- Surviving an agent restart with unconfirmed messages.
