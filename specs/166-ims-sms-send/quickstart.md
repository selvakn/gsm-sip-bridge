# Quickstart: Verifying SMS Sending over IMS, the SMS Outbox and Delivery Reports

## 1. Build and test

```bash
make format && make lint && make test
```

On this host, the memory notes say a test build needs debuginfo off, limited parallelism, and pjproject's static-only `libsrtp`/`libresample` reachable by the linker. During this feature that meant a `CARGO_TARGET_DIR` on tmpfs and a `-L native=` directory with `libsrtp.a`/`libresample.a` symlinks to the `-x86_64-pc-linux-gnu` archives.

Tests that matter most:

- `ims::agent::sms_outbound`:
  - `an_accepted_part_waits_past_tr1m_for_its_rp_ack_and_is_not_resent`, the live 52 s case;
  - `an_rp_ack_arriving_during_the_backoff_cancels_the_retry`;
  - `a_replaced_registration_resends_only_what_the_network_never_answered`;
  - `a_permanent_rp_cause_fails_the_message_without_a_retry`, `a_temporary_or_absent_rp_cause_is_retried`;
  - `an_earlier_attempts_rp_mr_is_not_reused_while_its_part_is_unconfirmed`;
  - the numbering tests (`parts_continue_the_sims_counter_and_wrap_after_ff`, …).
- `ims::agent::sms_tests`:
  - `a_submitted_sms_is_sent_to_the_smsc_and_released_only_by_its_rp_ack` (production handlers);
  - `an_sms_submission_for_another_line_is_refused_and_not_queued`;
  - `an_sms_submission_is_refused_and_not_queued_when_sms_is_switched_off`;
  - `the_sims_sms_counter_is_continued_and_saved_only_when_the_card_has_one`.
- `ims::agent::sms_counter`: the writer's schedule and thread.
- `ims::sms_codec`, `ims::sms_submit`, `ims::sms_pdu`: codec round trips, split sizes, extension characters and surrogate pairs, MO RP-DATA, RP-ERROR decoding.
- `modules::usim`: EF_SMSS read and write, including a wrong-`Le` retry and refusals.
- `webui::sms_send` and `tests/test_webui_send_sms.rs`: line lookup, the agent's verdicts, wrong line, unreachable, and every HTTP status including `403 sms_disabled` and `bridge.sms_enabled`.
- `config::tests`: `sms_rp_ack_timeout_sec` default, inheritance and range; `tests/test_config.rs`: `[sms].outbox_capacity` default and range.
- `ims::agent::sms_outbound`: `a_configured_capacity_is_the_limit`.

Storing (`c754d64`):

- `store::sms_outbox`: one row per message, `queued` → `sending`, progress, finish, restart failing and claims (`a_bridge_restart_fails_every_unfinished_message_unclaimed`, `a_returning_agent_claims_its_lines_unreported_outcomes_once`, …).
- `store::schema`: `test_v6_to_v7_adds_sms_outbox_and_keeps_rows`, `test_restarting_on_a_v7_store_does_not_bring_back_sms`, `test_recent_sms_lists_both_tables_newest_first`.
- `ims::agent::sms_tests`: `a_submission_the_store_cannot_record_is_refused`, `a_restarted_agent_fails_what_its_predecessor_left_sending`, `a_starting_agent_relays_what_the_bridge_failed_at_its_start`.
- `tests/test_sms_outbox_forward.rs`: the send notification posted once, retried as `[Late]`, posted for a line that never returns, skipped without a client.
- `tests/test_webui_sms.rs`, `tests/test_sms_status_metrics.rs`: the outbox API and the outbound metrics.

Delivery reports (`0103d82`):

- `store::sms_delivery`: every settle and timeout rule, the report-before-RP-ACK case (`a_report_that_overtakes_the_rp_ack_is_matched_to_the_submitted_part`), parts never taken, a message with no part taken (`a_message_the_service_centre_took_no_part_of_has_no_delivery_outcome`), matching by line, recipient and nearest TP-SCTS, notification claims and skips.
- `sms::delivery`: the supervisor's pass (`a_settled_outcome_is_posted_once`, `an_outcome_handed_to_agent_b_waits_for_its_claim_to_run_out`, `a_failed_post_is_abandoned_after_the_max_age_only_while_retries_are_on`, `without_notifications_the_outcome_is_settled_and_skipped`).
- `ims::sms_pdu`, `ims::sms_submit`: SMS-STATUS-REPORT decode and TP-SRR.
- `ims::agent::sms_tests` (production handlers): `a_delivery_report_is_acknowledged_and_settles_the_sent_sms` (`200 OK` at once, RP-ACK only once the report is recorded), `a_delivery_report_the_store_cannot_record_is_not_acknowledged`, `a_delivery_report_without_a_store_is_not_acknowledged`.
- `webui::queries::tests::the_outbox_shows_sending_then_the_send_outcome_then_the_delivery`.
- `tests/test_sms_outbox_forward.rs`: `a_delivery_outcome_is_posted_with_its_parts_and_late_when_retried`, `agent_b_posts_a_handed_delivery_outcome_and_releases_its_claim`.
- `tests/test_config.rs::test_sms_delivery_report_defaults`.

Review fixes (2026-11-29):

- `ims::agent::inbound`: `a_message_that_arrives_while_a_call_is_set_up_goes_to_the_loop` (both waits).
- `ims::agent::sms_tests`: `an_rp_ack_that_reaches_a_ring_wait_confirms_the_part` (through the production `MESSAGE` handler).
- `store::sms_delivery`: `a_repeated_report_is_not_matched_to_a_newer_part_however_soon_the_tp_mr_wraps` (a wrap 10 minutes later, the repeat and a late interim copy), `a_final_report_after_an_interim_one_is_not_a_repeat`, `report_fingerprints_are_kept_for_the_report_timeout`, `a_report_long_after_its_message_settled_is_not_matched_to_a_newer_part`, `a_part_whose_first_send_is_not_known_is_not_judged_by_it`; `store::schema::test_v8_to_v9_adds_sent_at_and_report_fingerprints`.
- `ims::sms_submit`: `the_part_count_follows_whole_characters`, the cases the web UI's count must show. `app.js` itself has no JS test here; its `smsSplit` was checked by a Python port on the same cases (`tmp/sms_estimate_port.py`, not committed).

## 2. Live: send from a VoWiFi line

1. Run the bridge with `[webui].enabled = true` and a registered VoWiFi line.
2. In the web UI, open the line's card, enter a number you control, and send a short text.
3. Expect:
   - the card says `Queued as 1 SMS`;
   - in `/tmp/ims-agent-N.out` (`grep -a`): `accepted an SMS to send`, then `sent an SMS part to the service centre`, then `received an RP-ACK for a submitted SMS … ours=true`, `the service centre confirmed an SMS part` and `every part of the SMS is confirmed`;
   - the phone receives the text **once**.
4. If the RP-ACK comes later than 45 s, expect no `sending it again` line before `sms_rp_ack_timeout_sec`, and still one delivery.

## 3. Live: SMS switched off

1. Set `[sms].enabled = false` and restart.
2. Expect no send box on any card.
3. Expect `curl` with a session cookie to `POST /api/lines/<id>/sms` to answer `403` with `sms_disabled`.

## 4. Live: the SIM's counter (modem line)

1. Read EF_SMSS by hand before a send (`AT+CRSM=176,28483,0,0,2`), send one SMS, and read it again.
2. Expect byte 1 to have gone up by one, and the agent log to show the part's `tp_mr` equal to the new value.

## 5. Live: the SMS Outbox and the send notification

1. With a webhook set, send a 3-part text from a VoWiFi line.
2. Expect in SMS Outbox (`#/sms-outbox`): `Queued` or `Sending`, no forwarding badge yet, `n/3` rising, then `Sent` and `Forwarded`.
3. Expect one Discord post `SMS to … sent` with `SMS ID` equal to the id the web UI answered, `Category` = `sms_send`, `Status` = `sent`, `Parts sent` = `3`, `Parts total` = `3`.
4. Restart the bridge while a long message is being sent. Expect it `Not sent` with the restart reason, `Parts sent` the parts confirmed so far, and one `not sent` post.

## 6. Live: delivery reports

1. With `[sms].request_status_reports` on (the default), send to a phone you control.
2. Expect in the agent log (`grep -a`): an SMS-STATUS-REPORT per part, matched (`sms_id`, `part`), the RP-ACK sent back (the operator may answer it `400 … scb list`, research F11), then the outcome.
3. Expect in SMS Outbox: `Sent`, `In delivery`, then `Delivered`, and a second badge `Report forwarded`.
4. Expect a second Discord post `SMS to … delivered` with the same `SMS ID`, `Category` = `sms_delivery`, `Status` = `delivered`, `Parts delivered` = `Parts total`.
5. Read-only check of the store: `python3 -I` with `sqlite3` in `mode=ro` on `/data/store.db`; `sms_outbox_parts` has no rows for a settled message.

## What was verified live, and what was not

| Check | Status |
|---|---|
| Single-part send on VoWiFi, first version | Done 2026-11-16: delivered **twice** (research F4). That led to D3–D5 |
| Single-part sends on VoWiFi after the duplicate fix | Done: delivered once each. No late RP-ACK has recurred, so the late-RP-ACK path is covered by unit tests only |
| Permanent RP-Cause | Seen live as RP-Cause 50 before D6. Fail-at-once behaviour is unit-tested |
| EF_SMSS write over `AT+CSIM` | Checked by hand (`6D` → `6E`, read back over `AT+CSIM` and `AT+CRSM`). The bridge's own read and write: done on a card-reader line (SMS 27, below), not run on a modem line |
| Reader (PC/SC) line | Done: the live checks from 2026-11-22 on ran on a card-reader line (rows below) |
| VoLTE line | Not run live |
| Multipart, GSM 7-bit and UCS-2 | Sent live on VoWiFi with the fix in place |
| `[sms].enabled = false` (section 3) | Done, checked by the maintainer: no send box on the line cards, and sending refused. Also covered by the HTTP tests |
| SMS Outbox rows, single and multipart, GSM 7-bit and UCS-2 (`c754d64`) | Done 2026-11-16 on VoWiFi: shown as expected, laid out like the Inbox |
| Send notification posted by Agent B | Seen in live runs on 2026-11-22 (e.g. SMS 14, 15) |
| `queued` state | Done 2026-11-29 on VoWiFi, checked by the maintainer: a single-part SMS sent while an 8-part one was going out (SMS 34 behind SMS 33) showed `Queued` and went out after it |
| Send notification `[Late]` retry | Not run live. Tests only |
| Restart mid-send | Not run live. Tests only |
| Delivery reports, 1, 3 and 8 parts (`0103d82`) | Done 2026-11-22 on VoWiFi with a card-reader SIM: `Delivered` from the operator's reports, every part reported, each outcome accepted by the webhook |
| Report-settled outcome posted at once (after D21) | Done 2026-11-22: the 8-part SMS's outcome posted the second its last report arrived |
| TP-MR continuing the SIM's counter and the report matched by it | Done 2026-11-24 on the card-reader line (SMS 27: TP-MR 3, saved to the SIM in about 4 s, delivered 1/1) |
| RP-ACK to a report only once it is recorded (D30) | Done 2026-11-29 on VoWiFi with a card-reader SIM, checked by the maintainer and in the agent log: SMS 35 (8 parts), each report answered `200 OK` at once, recorded, and RP-ACKed 0.2–1 s later, after the write; it settled `Delivered` 8/8. The operator still answered `400` to each RP-ACK (F11). A report the store could not record: tests only |
| Report before RP-ACK | Not run live with the fix. SMS 25 (2026-11-23) is the live case before it (research F14) |
| Timeout settling (`Unknown`, `Partially delivered`) | `Partially delivered` done 2026-11-29, checked by the maintainer: SMS 25 (3 parts; parts 2 and 3 delivered, part 1 with no final report) settled `Partially delivered 2/3` in the supervisor's first pass after a restart, with `status_report_timeout_sec` set to 6 days for the test, and its outcome was posted (`delivery_notice_status` `sent`). `Unknown` (no final report at all) is covered by tests only |
| VoLTE line | Not run live |
