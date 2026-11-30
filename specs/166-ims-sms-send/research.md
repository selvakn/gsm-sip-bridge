# Research: Send SMS over IMS, Store It and Track Its Delivery

Written after the fact from commits `c35afb5`, `c754d64` and `0103d82` and the review conversations that shaped them. F1–F9 and D1–D12 are the send path (`c35afb5`); F10–F17 and D13–D30 are storing (`c754d64`) and delivery reports (`0103d82`). "Live" means a real VoWiFi line on the maintainer's rig. No identifier from those lines appears here.

## Facts

- **F1. What confirms a submitted SMS.** TS 24.341 §5.3.1: the UE sends RP-DATA in a `MESSAGE`. The SIP `202 Accepted` only means the request was routed. The SC answers with RP-ACK or RP-ERROR in a `MESSAGE` *request* of its own, which the UE answers `200 OK`.
- **F2. TR1M.** TS 24.011 §10: the MS-side timer for an RP answer is 35–45 s.
- **F3. TP-RD and TP-MR.** TS 23.040 §9.2.3.25 and §9.2.3.6: a retransmission with the same TP-MR and TP-RD set lets the SC refuse a copy it *still holds* (TP-FCS `0xC5`). It says nothing about a copy the SC has already delivered.
- **F4. Live incident, 2026-11-16.**
  - A single-part SMS was answered `202` at once. The RP-ACK came 52 s later.
  - The first version had scheduled a retry at 45 s, and the late RP-ACK matched nothing.
  - The retry, with TP-RD set, was delivered as a second message.
  - From the agent log (`/tmp/ims-agent-0.out`): `rp_mr=246` sent at 12:20:54, `202` at 12:20:55, retry scheduled at 12:21:40, RP-ACK for `246` at 12:21:47 with `ours=false`, retry with `rp_mr=247` at 12:21:55, confirmed at once.
- **F5. Live: SMS blocked by the operator.** Every attempt was answered with RP-ERROR, RP-Cause 50 ("requested facility not subscribed"). The message was retried for about half an hour before giving up.
- **F6. EF_SMSP and EF_SMSS.** TS 31.102 §4.2.27 and §4.2.28. EF_SMSP record 1 carries the SC address a handset submits with. Byte 1 of EF_SMSS is the TP-MR of the last SMS-SUBMIT sent with the SIM.
- **F7. EF_SMSS over `AT+CSIM`.** Checked by hand on a live modem line: `6D` → `6E`, read back over `AT+CSIM` and `AT+CRSM`.
- **F8. Split sizes.** TS 23.038 and TS 23.040: one part holds 160 septets in GSM 7-bit or 70 UCS-2 units. With the 6-octet concatenation UDH a part holds 153 septets or 67 units. An extension character takes two septets.
- **F9. How the daemon reaches an agent.** Each agent already listens on a status port (`vowifi-status`, `volte-status`, the healthcheck). The daemon can find its address from the VoWiFi line resolution and the VoLTE manifest that supervision writes.

- **F10. A delivery report is per part.** TS 23.040 §9.2.2.3 and §9.2.3.5: TP-SRR is set per SMS-SUBMIT, and the network treats each part of a concatenated message as a short message of its own. A report names its part only by TP-MR and the recipient (TP-RA), with the service centre's timestamp (TP-SCTS); it carries no UDH. Reports arrive in any order, and a part can get interim reports (TP-Status `0x20`–`0x3F`) before its final one.
- **F11. Live: the operator refuses the RP-ACK to its reports** (2026-11-22). Every RP-ACK the bridge sends to a delivery report gets `400 Bad Request`, "SMS: Failed to find user scb list", about 6.5 s later, from the same ATS that sent the report. It is the same 400 already recorded for received SMS (#206). An experiment varying the identity (`sip:`, `;user=phone`, `tel:`) and `P-Access-Network-Info` changed nothing. Untried: the request URI, an RP-ACK without RP-User-Data, and one without `In-Reply-To`. Reported to the operator.
- **F12. Live: consequences of F11.** For an 8-part SMS (SMS 20, 2026-11-22), all parts were confirmed within 41 s, but reports came one about every 12 s; reports the service centre took as unacknowledged came again about 1.5–2 min later (matched nothing, ignored), and the last two parts' first reports queued behind those repeats. The message settled `delivered 8/8` about 3 min 20 s after sending ended, and its notification was posted in the same second.
- **F13. Live: notification delay from a polling supervisor** (2026-11-22). With the delivery outcome posted by the supervisor's 60 s pass, posts came 49 s and 44 s after the outcome was written (SMS 14, 15). That led to D21.
- **F14. Live: a report can overtake its part's RP-ACK.** In the first version a part's row was written on its RP-ACK. On 2026-11-23, SMS 25 (3 parts) got reports for parts 3 and 2, and a third report about 9 s before part 1's RP-ACK, which matched nothing and was dropped; part 1 stayed waiting. The agent logs were gone by the time it was examined (2026-11-25), so this rests on the timing of the operator's 400s, not on a log line. The build that sent it predated D19, which had been decided the same evening from reading the code; SMS 25 is the live instance found afterwards. It settles on 2026-11-30 as `partially_delivered` 2/3 by timeout.
- **F15. Live checks** (2026-11-22 to 2026-11-24): on a VoWiFi line with a card-reader SIM, single-part SMS 27 (2026-11-24) went out with TP-MR = the SIM's counter + 1, was saved to the SIM in about 4 s in the background, and its report matched by that TP-MR (`delivered` 1/1). Messages of 1, 3 and 8 parts settled `Delivered` from the operator's reports, every part reported, and each outcome was accepted by the webhook. On 2026-11-29 (maintainer), SMS 25 (3 parts, part 1 never reported final; F14) settled `Partially delivered 2/3` by timeout, with the wait set to 6 days for the test, and its outcome was posted; a single-part SMS sent while an 8-part one was going out showed `Queued` until its turn.
- **F16. A line can hold 4 parts in flight** (`MAX_PARTS_IN_FLIGHT`), shared by all its messages; a slot frees only on an RP answer, an error or a timeout. So a message can wait for minutes behind others when the service centre's RP-ACK is slow (52 s seen, F4).
- **F17. Restart loses the outbox.** Parts live only in the agent's memory (D1). A row left `sending` by a stop has `parts_sent` = parts confirmed so far; a part sent but not confirmed may still reach the recipient.

## Decisions

### D1. The agent owns sending; submitters only hand it a message

The registration lives in the line's IMS agent, and the dispatch loop is its sole owner. So the agent takes a message over its status port (`ControlMessage::SendSms`), answers at once from memory, and sends on its own. The web UI is the first submitter. Nothing in the send path knows or cares which submitter it was (clarification 2026-11-16).

### D2. A part is confirmed only by RP-ACK (F1)

The `202` only marks the attempt as accepted. A message leaves memory when every part has been confirmed. A duplicate refusal (`0xC5`) confirms a part only when that attempt carried TP-RD (F3), because the same refusal of a first copy means another sender used the TP-MR.

### D3. Two waits instead of one (F2, F4)

- With no SIP answer, it is unknown whether the network has the part, so the wait is TR1M's 45 s.
- After a 2xx the SC has the part. Resending it risks a duplicate (F3), so the wait is `sms_rp_ack_timeout_sec`, 180 s by default and configurable (clarification 2026-11-16).
- Range `30..=3600`. The floor keeps a value typed as if in minutes from bringing the duplicate back.
- No per-line override. It was offered and not asked for.

### D4. Remember every attempt's RP-MR until the part is confirmed (F4)

An RP-ACK is matched by RP-MR alone. If the RP-MR of a timed-out attempt is forgotten, its late RP-ACK confirms nothing. Keeping all of them, and not reusing any for another attempt meanwhile, lets a late RP-ACK confirm the part and cancel a retry that is still waiting.
- `next_free` skips values in flight and values remembered.
- Only if all 256 are remembered does it reuse a remembered one, never one in flight.
- There is no panic path.

### D5. A replaced registration resends only unanswered parts

The SIP answer to an unanswered `MESSAGE` was due on a connection that is gone, so that part goes again at once. An accepted part's RP-ACK is a request to the line's public identity, which reaches the new binding. Resending it is the duplicate of F4 by another route.

### D6. Permanent RP-Causes fail the message at once (F5)

The causes are 1, 8, 10, 21, 29, 30, 50, 69, 95, 96, 97 and 99 (TS 24.011 Annex E).
- Left out, and so retried: temporary network states (38, 41, 42, 47), 28 (a registration problem a renewal can fix), 81 (each attempt has a new RP-MR), 98, 111, 127, and anything unlisted.
- An RP-ERROR to an *earlier* attempt fails the message only while the part is waiting. While a newer attempt is in flight, that attempt's answer decides.

### D7. Bounded retries and bounded holding

- The backoff is 15 s doubling to 300 s, and a part is given up after 10 attempts, about half an hour.
- At most `[sms].outbox_capacity` messages are held per line (default 32, `1..=1024`), and a submission beyond that is refused, not queued. It was a constant until the maintainer asked for it in the config (2026-11-29).
- At most 4 parts are in flight, which paces long messages and keeps the RP-MRs in use well below 256.

### D8. The line is named by card id, and the agent checks it (clarification 2026-11-16)

The web UI route already names the line by card id, and the daemon finds the agent from it. The request to the agent carries the id too. An agent that serves another line answers `SmsSubmitWrongLine { serves }` and queues nothing. That reply is separate from `SmsSubmitRejected`, so a routing fault is not shown as a verdict on the message. The phone number is not used: it is a property of a line, not its identity.

### D9. `[sms].enabled = false` switches sending off at every layer (clarification 2026-11-20)

- The overview reports `bridge.sms_enabled`, and the UI draws no send box without it.
- The route checks the switch before parsing the body (it takes `Result<Json<_>, JsonRejection>`), so the user sees `403 sms_disabled` rather than `415`.
- The agent refuses `SendSms` too, so a future submitter cannot get around it.
- EF_SMSS is not read or written.
- The listener's SMS inputs became one `SmsIntake` struct, because an eighth argument to `run_status_listener` failed `clippy::too_many_arguments`.

### D10. The SC address from EF_SMSP, at every registration (F6)

The address is read in the registration's own card session, right after the USIM select. On a reader line that happens in the same PC/SC transaction. A failure only costs the line sending, and is logged, while registration goes on. The SC is addressed as a `tel:` URI. TS 24.341 prefers a PSI, but the bridge has none.

### D11. Continue the SIM's TP-MR counter, saving in the background (F6, F7)

- The counter is read once, at the line's first registration, so the line never reads back its own writes.
- Writes go through `TpMrWriter`: its policy (`Schedule`) is tested on a fake clock, and a thread applies it.
- An unreachable card is retried after 5 s, doubling to 5 min, with the latest number. A refusal waits for the next number.
- On a modem the write takes `modem_lock`, like the registration and the SMS sweep. On a reader it runs through `ApduTransport::atomically`, a PC/SC transaction, because charon's `eap-sim-pcsc` shares the reader.

### D12. One codec for receiving and sending (F8)

GSM 7-bit packing (every fill offset), the alphabet and extension table, UCS-2, the concatenation UDH (8- and 16-bit references) and address coding moved to `ims::sms_codec`. The receive path's tests pass unchanged through it. Splitting never breaks an extension character or a surrogate pair.

### D13. One row per message, synchronous before the answer (`c754d64`, clarification 2026-11-16)

The submitter's id must name something durable, so the agent writes the row before it answers and uses the autoincrement id. A store that cannot write refuses the submission rather than sending something nobody can find. Every later write (start, progress, outcome) goes through the line's store writer, after the outbox lock is released.

### D14. `queued` before `sending` (clarification 2026-11-23, F16)

A row is created `queued` and becomes `sending` only when the agent hands its first part to the network (`OutboxEvent::Started`). Without it a message waiting behind other parts looked as if it were being sent.

### D15. The send notification is the received-SMS notification's machinery (`c754d64`)

`sms_outbox` copies `sms`'s forwarding and retry columns, and the retry sweep serves both tables through `RetryTable`. The first attempt is Agent B's (the agent hands it `SmsSendReport`), under the same first-attempt lease. `first_seen_at` is set when the message finishes, so retries and `abandoned` count from the end of sending; `retry_eligible` is snapshotted then. Nothing is claimable while the message is unfinished, and the web UI hides the badge then (clarification 2026-11-24).

### D16. A restart fails what it interrupted, at the earliest safe point (clarification 2026-11-18, F17)

The supervisor fails every unfinished row before any agent starts, so no agent can still be sending one and a line that never returns cannot leave one. It leaves the notification unclaimed: it has no Discord client of its own. The returning agent claims and relays its line's (`claim_unreported`); otherwise the retry sweep posts it. An agent restarted alone fails its own line's rows. The status is pessimistic by design (F17).

### D17. `sms` → `sms_inbox`, and one `recent_sms` (clarification 2026-11-16)

Two tables named by direction, and one view for both. The rename is part of v7.

### D18. Delivery status in its own column; what to show is decided on read (clarification 2026-11-22)

Each column records only its own facts: `send_status` how sending went, `delivery_status` what the reports said, `in_delivery` from the first report even while later parts are still going out. `webui::queries::outbox_status` picks what to show. An earlier attempt that held `in_delivery` back while sending was dropped, and so was a separate "Awaiting delivery report" badge. A delivery outcome is never set while the message is being sent: an untaken part could still be delivered.

### D19. A part's row is written when it is first sent (clarification 2026-11-23, F14)

A report cannot precede the part's submission, and the TP-MR is fixed before the first send, so the row can exist before the RP-ACK. `accepted_at` stays `NULL` until the RP-ACK or a report proves the part taken, and `waiting_since` holds the first send until then. No `submitted_at` column: `waiting_since` already carries it. A part never taken holds nothing up; if no RP-ACK ever comes, the row lives until its message settles and is deleted with it, still matching a late report meanwhile.

### D20. Match by TP-MR, line and recipient digits; nearest TP-SCTS breaks a tie (F10)

TP-MR is one octet and wraps within the 7-day wait on a busy line, so it alone is not enough: only parts of the same line and transport still awaiting a report are candidates, the recipient is compared by digits (the service centre may report an international form for a national one), and among several the part taken closest to the report's TP-SCTS wins. `record_report` runs in `BEGIN IMMEDIATE` against the supervisor's pass.

Review 2026-11-29: settling deletes a message's part rows, so a repeat of the report that settled it (our RP-ACK late or lost) found only a newer part that reused the TP-MR for the same recipient, whatever the timestamp gap, and gave it the older outcome. The first fix compared the report's TP-SCTS with the part's first send (`sent_at`, schema v9), allowing 2 h for clock difference. The maintainer pointed out that a line sending many SMS wraps its 256 TP-MRs well within 2 h, and repeats are routine here (the operator's `400`, F11), so a time window cannot be the guard. Now every final report leaves a fingerprint (`sms_report_fingerprints`: line, TP-MR, recipient as reported, TP-SCTS), kept for `status_report_timeout_sec`, and a report matching one is a repeat. That is exact: a report on the newer message carries the time the service centre took that one. TP-SCTS is the same in every report on one part, so only final reports leave one, and the delivery status is not part of it. Stored in SQLite beside the part rows, since matching happens in the store and must outlive an agent restart; a separate table keeps the part rows' lifecycle as it was. The 2 h rule stays for what no fingerprint knows: a first report long after its message settled by timeout. Rejected: a shorter or configurable window (no window is safe against a fast wrap); keeping settled part rows instead of a table (it changes counts, sweeps and docs that rely on the rows going); folding into v8, which already ran on the maintainer's live store.

### D21. Agent B posts the delivery outcome; the supervisor covers the rest (clarification 2026-11-22, F13)

Polling every few seconds was the cheaper fix, but the maintainer chose one path for every SMS notification. The write that settles an outcome also claims its notification for 2 min (`Notice::Claim`) when the agent has a sink to Agent B; the supervisor's 60 s pass handles timeouts, outcomes settled while the bridge restarted, lines that no longer run, claims that ran out and failed posts. Both claim before posting.

### D22. Skipped is written where it is known (clarification 2026-11-25)

With SMS or the webhook off, the settling write itself stores `skipped` (`Notice::Skip`), so no "Forwarding report" badge shows for up to a minute. `skip_notices` stays for a webhook removed after settling. The no-webhook path settles and skips in one pass; it no longer copies and mutates the settings.

### D23. `abandoned` follows `retry_enabled` for every notification (clarification 2026-11-24)

`abandon_expired_in` (texts and send outcomes) honoured it through `retry_eligible`; `abandon_notices` (delivery outcomes) did not. Now the supervisor calls `abandon_notices` only while `retry_enabled`. With retries off a failed post stays `failed`. The docs' `retry_max_age_sec` row names all three starting points.

### D24. Reports off by default (clarification 2026-11-30)

First off by default (untested live, a second notification per SMS, new inbound traffic). Once checked live (F15), the maintainer turned it on (clarification 2026-11-25). Before the merge the maintainer turned it off again (2026-11-30): an operator opts in, and an upgraded bridge sends as before. The request is per message, and reports are handled whatever the option says now (clarification 2026-11-22).

### D25. Machine-readable notifications (clarifications 2026-11-22 and 2026-11-26)

A program reading the webhook should not parse titles or "n/N": `SMS ID` (the bare row id), `Category` on every SMS notification (named like the critical alerts' field), `Status`, and `Parts sent`/`Parts delivered` with `Parts total` as whole numbers on every message. The received-SMS notification gains only `Category`.

### D26. `Phone` falls back to the learned number (clarification 2026-11-22)

A card-reader line has no `msisdn`, so `Phone` was `unknown`. The agent stores its `P-Associated-URI` number with each sent SMS (`line_phone`), because the delivery outcome may be posted days later by a process that never saw the registration, and sends it with each received SMS.

### D27. Fewer columns (clarification 2026-11-23)

The delivery notification first copied all seven forwarding columns. Columns that were only written or duplicated another were dropped (data-model). The foreign key on `sms_outbox_parts` is declared although not enforced, following the project's practice and documenting the relation.

### D28. No delivery outcome without a taken part (clarification 2026-11-28)

A message the service centre took no part of used to settle `undelivered` at once: true but misleading, since the SMS Outbox then showed `Undelivered` instead of `Not sent` and Discord got a second post after "not sent". There is nothing to report on, so `settle` clears `delivery_status` to `NULL` instead (`forgo`), as for a message sent without the request, and deletes its part rows. Chosen over a new `not_sent` delivery value (a `CHECK` change on a live v8 store, same meaning) and over a display-only rule (the second notification would still go out). A message with at least one taken part keeps the usual outcome.

### D29. A report on a part in flight at a restart is not waited for (clarification 2026-11-28)

A part whose `MESSAGE` was out but not RP-ACKed when the bridge or the agent stopped is not taken, so it holds nothing up, and its row goes when the message settles. If the service centre had it and reports it later, the report matches nothing and the outcome undercounts. Options considered: a grace window (an untaken part holds the outcome for some minutes after its first send), revising a settled outcome on a late report (with a corrected notification), or persisting the send state across restarts. The maintainer chose to leave it: it takes a restart inside a window of seconds, affects at most 4 parts, errs low, and the message already says it was interrupted.

### D31. The supervisor makes a first post nobody else will (review, 2026-11-30)

With `retry_enabled` off no retry sweep runs, so a message failed by a bridge restart was posted only if its line's agent started again, against US "its outcome is still posted, even if that line never comes back". The same held for a finished send whose relay to Agent B was lost. `sms::delivery`'s pass, which already runs for every line whatever `retry_enabled` says, now makes that first post (`post_unposted_outcomes`): rows still `pending` 2 min after sending ended (`FIRST_ATTEMPT_LEASE_SECS`, the line's chance), under no live claim, and not the sweep's (`retry_eligible = 0`, or retries off now). It claims each row, so a returning agent does not post it too. A failed post stays `failed`. With retries off, `finish` takes no lease, so a first post that took over 2 min to record could be posted twice; the Discord client times out well within that. Received texts (`sms_inbox`, specs/121) are not changed. Each such post is counted in `sms_forwarded_total` (FR-036): the supervisor serves no `/metrics`, so it reports to the daemon under `REPORTER_ID`, not a line's ID, where a second reporter would disturb the line's supervisor record. Delivery-outcome posts are not counted by either poster, as before.

### D30. RP-ACK to a report only once it is recorded (clarification 2026-11-29)

The first version handed a report to the store writer's queue and sent the RP-ACK in the same pass, before the write. A store error, a stop in between, or a run with no store lost the report while the service centre took it as delivered and did not send it again. Now the `MESSAGE` is answered `200 OK` at once, which ends the SIP transaction, and `StoreCommand::RecordStatusReport` carries what the RP-ACK needs (`ReportAck`: the RP-MR, the IP-SM-GW from `P-Asserted-Identity` or `From`, and the `MESSAGE`'s `Call-ID` for `In-Reply-To`). The writer hands it back on a channel only once `record_report` has succeeded, a no-match included, and the dispatch loop sends it on its next pass (`send_recorded_report_acks`), built from the registration as it is then. A report that fails to record gets no RP-ACK and is sent again. A repeat of a report that was recorded matches nothing new and is acknowledged. Checked live on 2026-11-29 on the normal path (quickstart, "What was verified live"); a failed write is covered by tests only.

Rejected: writing the report on the dispatch thread (it could wait up to the 5 s busy timeout on SQLite, and the loop must not). The RP-ACK now waits for the write and at most one pass (1 s idle, 100 ms during a call); while a blocking handler holds the loop, such as a ringing call, it waits longer.

Also rejected: answering a failed write with an RP-ERROR. TS 24.011 expects an RP-DATA to be answered with an RP-ACK or an RP-ERROR, but the goal on a failed write is to get the report again, and no RP-ERROR asks for that without harm:

- RP-Cause 22 ("Memory capacity exceeded", §8.2.5.4) is the only cause in the network-to-MS direction that means "not now". It makes the network mark the subscriber's memory full and hold back every mobile-terminated SMS to the line, received texts included, until the MS sends RP-SMMA (memory available). The bridge does not send RP-SMMA, so one SQLite error could stop the line receiving SMS.
- The other causes (81, 95–99, 111) report a protocol error in the message itself. A service centre may take that as final and not send the report again, which loses it, the outcome this decision exists to prevent. What a given service centre does with each cause is its own; nothing in the standard promises a retry.
- An SMS-DELIVER-REPORT in the RP-ERROR does not change that: its TP-FCS values (e.g. `0xD2` "Error in MS", `0xFF` "unspecified") have no "temporary, retry" meaning for this case either.

No answer at all is taken by the network as a delivery that did not complete, and it is retried. That is seen live: when the operator refuses our RP-ACK with `400`, so the RP-ACK in effect never arrives, it sends the report again about 1.5–2 min later (F11, F12). The `200 OK` still goes, as it only closes the SIP transaction; the repeat comes in a new `MESSAGE`. Received SMS already work this way: a text that cannot be handed on for recording gets neither the `200 OK` nor the RP-ACK (specs/017 FR-026), and an RP-ERROR (cause 111) is kept for an SMS-DELIVER that cannot be decoded, where a repeat would not help.

## Rejected

- **Waiting TR1M for the RP-ACK too.** That is the first version, and it caused F4.
- **Relying on TP-RD alone to stop duplicates.** It does not cover a copy that was already delivered (F3).
- **Choosing the line by its MSISDN.** See D8.
- **Checking `[sms].enabled` only in the web UI.** The setting would then not hold for another submitter (D9).
- **Writing EF_SMSS before each send.** A send would then wait on the card, which may be held by charon or the registration.
- **Storing each attempt or each part's send history.** The operator asked for the message's outcome only; part rows exist only while delivery is tracked.
- **Holding `delivery_status` back to suit the display** (D18). It made the stored value lie.
- **Buffering an unmatched report for a part sent later.** The operator resends reports anyway (F12), and writing the row at the first send removes the gap (D19).
- **A separate `submitted_at` column** (D19).
- **Posting the delivery outcome only from the supervisor, or polling every 5 s** (D21).
- **Reports on by default** (D24).
- **A grace window, or revising a settled outcome, for parts in flight at a restart** (D29).

## Learnings classes checked

- **Fields copied at construction.** The outbox copies the SC address every pass, and `SmsIntake` copies `[sms].enabled` at start, deliberately, since config is read once.
- **New error strings vs. classifiers.** No classifier reads them (plan, Blast Radius).
- **Limits.** Each is new, and none shadows an existing one (plan).
- **Blocking waits.** The send path adds none. The card write runs on its own thread. But the existing ring and ACK waits of an inbound call park the dispatch loop, and they dropped every `MESSAGE`, the RP-ACK included; found in review (2026-11-29) and fixed by handing it to the loop's handler. Since the merge with `main` (#248) that is `RingService::serve`, which passes it to `LoopState::dispatch_request`.
- **Threads and sockets.** One `TpMrWriter` thread per agent, and one short TCP connection per submission.
- **After a transition.** Each attempt takes `Via`, `CSeq` and `Security-Verify` from the registration as it is then. D5 covers parts in flight.
- **Docs vs. evidence.** The send commit's message says what was run live and what was not (quickstart, "What was verified live"). The release note is one sentence per the repo's rule (`.cursor/rules/release-notes.mdc`) and makes no live claim.

### For `c754d64` and `0103d82`

- **Fields copied at construction.** `retry_eligible` and `first_seen_at` are snapshotted when a message finishes; `line_phone` when it is queued, deliberately, since the outcome may be posted after the registration is gone. The forwarding badge reads `forwarding_status` together with `send_status`, because `pending` means two things for a sent SMS (D15).
- **Every reader of a renamed table.** `sms` → `sms_inbox`: every `FROM`/`INTO` in `src/sms`, `src/store`, `src/vowifi` and `src/webui`, the metrics queries and the Grafana dashboard (plan, Blast Radius).
- **Two writers.** The line's store writer and the supervisor's pass both settle; `conclude` writes only where no outcome is set yet, `record_report` and each settle in the pass run in `BEGIN IMMEDIATE`, and claims keep the posts single.
- **Races between the last two parts** (asked 2026-11-24). None: the outbox is driven by one thread and drops a message when every part is confirmed; the store applies events in order; `settle` recounts the part rows rather than counting down, and runs both on the last report and at the end of sending.
- **Docs vs. evidence.** The live lines in the commit messages say what was run (F15) and what was not (VoLTE; the send notification's `[Late]` retry; a report the store could not record).
- **Blocking waits.** The RP-ACK to a report is not waited for: the writer hands it back on a channel, and the dispatch loop drains it every pass without blocking (D30).
