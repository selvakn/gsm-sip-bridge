# Tasks: Send SMS over IMS, Store It and Track Its Delivery

**Input**: `specs/166-ims-sms-send/` (spec.md, plan.md, research.md F1–F17 and D1–D30, data-model.md, contracts/operator-surface.md, quickstart.md)

**Retrospective**: this list was written after the work landed in commits `c35afb5` (Phases 1–8), `c754d64` (Phase 9) and `0103d82` (Phase 10). Each task names what was done and where. It also records the review rounds that changed the commits, the deviations, and what is still open.

**Tests**: written with the code. Paths: source is `gsm-sip-bridge/src/...`, and docs are at the repo root.

**Never** put a real number, IMSI, IMEI or ICCID in code, tests, docs or commit messages. Tests use `+919000000000`, `+919000000001`, and `+919000000009` for the SC.

## Phase 1: Foundation: one codec, and the SIM's SMS settings

- [X] T001 Move GSM 7-bit packing and alphabet (with the extension table), UCS-2, the concatenation UDH and address coding out of `ims/sms_pdu.rs` into a new `ims/sms_codec.rs` (`PhoneNumber`, `smsc_from_smsp_record`). The receive path uses it unchanged. Tests: `septet_packing_round_trips_at_every_fill_offset`, `every_default_alphabet_character_round_trips`, `extension_characters_take_two_septets_and_round_trip`, `concatenation_udh_round_trips_for_both_reference_widths`, `phone_numbers_parse_and_encode`, `reads_the_service_centre_from_an_smsp_record`, and others (D12).
- [X] T002 `modules/usim.rs`:
  - `read_smsp_record` (EF_SMSP record 1);
  - `read_last_tp_mr` and `write_last_tp_mr` (EF_SMSS byte 1) with `CardWrite::{Written, Refused}`;
  - `ApduTransport::atomically` with a default and the `AsApduTransport` blanket impl.

  `modules/pcsc_card.rs`: `PcscTransport::atomically` as a card transaction, and `aid()`. Tests: `the_last_tp_mr_is_byte_one_of_ef_smss`, `a_reader_that_wants_another_le_still_reads_ef_smss`, `a_card_without_ef_smss_has_no_counter`, `an_unreachable_card_is_an_error_not_a_missing_counter`, `writing_the_counter_updates_byte_one_only`, `a_refused_update_is_reported_as_the_card_refusing`, `atomically_runs_the_sequence_on_the_transport_itself`.
- [X] T003 `ims/mod.rs`:
  - every registration reads EF_SMSP (`read_smsc`);
  - the first registration also reads EF_SMSS (`read_sms_counter`), through `register_session_with(.., read_sms_counter)` and `session::register_checked_with`;
  - new `RegisteredSession` fields `smsc`, `usim_aid` and `sms_counter` (`SimSmsCounter`);
  - `write_sms_counter`, which opens the card as a registration does.

  A failed read only costs the line sending (D10, D11).
- [X] T004 `ims/agent/watchdog.rs`: count the EF_SMSP read in `derived_renewal_worst_case` and the EF_SMSS read in the startup derivation. `Phase::Renewal` goes 540 → 560 s (465 s worst case) and `Phase::Startup` 600 → 630 s (517 s worst case). Startup is 630 s rather than 620 s because the bounded modem port open from main `540d851` (#241) adds 7 s to every counted open, which would leave 620 s only 19.9% margin (FR-025).

## Phase 2: User Story 1 - Send an SMS from a chosen IMS line (P1) 🎯 MVP

- [X] T005 [US1] `ims/sms_submit.rs`: `split_text` (160/153 septets, 70/67 units, at most 255 parts, references from the caller) and `encode_sms_submit` (TP-MR, TP-RD, DCS, UDH). Tests: `exactly_160_gsm7_septets_still_fit_one_part`, `a_long_gsm7_text_splits_into_153_septet_parts`, `an_extension_character_is_never_split_across_parts`, `a_long_ucs2_text_splits_into_67_unit_parts`, `a_surrogate_pair_is_never_split_across_parts`, `a_retransmission_sets_reject_duplicates_and_keeps_its_reference`, `empty_and_oversized_texts_are_refused`.
- [X] T006 [US1] `ims/sms_pdu.rs`:
  - `build_rp_data_submit` (MO RP-DATA);
  - `decode_vnd_3gpp_sms` returns `DecodedRp::{Ack, Error}` with RP-Cause and TP-FCS, and refuses to decode an MO RP-DATA as network-originated;
  - `TP_FCS_DUPLICATE_SM`.

  Tests: `builds_an_mo_rp_data_around_a_tpdu`, `an_rp_error_exposes_the_submit_reports_failure_cause`.
- [X] T007 [US1] `ims/session.rs`: `send_sms_submit`, a `MESSAGE` to `tel:<SC>` with `application/vnd.3gpp.sms`, `Request-Disposition: no-fork` and `P-Access-Network-Info`, built from the session as it is now. `ims/sip_client.rs`: `extra_headers` on a binary-body request (FR-008, FR-010).
- [X] T008 [US1] `ims/agent/sms_outbound.rs`: `Outbox` with `submit`, `service`, `on_sip_response`, `on_rp_answer`, `set_smsc`, capacity (`[sms].outbox_capacity`, default 32, T051) and 4 in flight (FR-001, FR-004, FR-011, FR-017). Tests: `a_message_leaves_memory_only_when_every_part_is_confirmed`, `the_rp_data_round_trips_to_a_submit_the_decoder_classifies`, `at_most_max_parts_in_flight_are_outstanding`, `submissions_are_refused_without_an_smsc_or_beyond_capacity`.
- [X] T009 [US1] `ims/agent/mod.rs`:
  - the status listener answers `SendSms`;
  - `drive_outbox` runs each pass while `st.held` is empty;
  - `handle_message` hands RP-ACK/RP-ERROR to the outbox and still answers `200 OK`;
  - `handle_carrier_response` hands `MESSAGE` responses to it by Call-ID.

  Test: `a_submitted_sms_is_sent_to_the_smsc_and_released_only_by_its_rp_ack` (production handlers, loopback peer).
- [X] T010 [US1] `vowifi/control.rs`: `SendSms`, `SmsSubmitAccepted` and `SmsSubmitRejected`. Test: `sms_submission_messages_roundtrip`.
- [X] T011 [US1] `webui/sms_send.rs`: `find_agent` from the VoWiFi line resolution and the VoLTE manifest, and `submit` with 2 s connect and 5 s reply bounds. `webui/api.rs`: `POST /api/lines/{id}/sms`, JSON only. `webui/assets/app.js` and `style.css`: a send box on each IMS line card, kept across redraws, with a live part estimate. Tests: `vowifi_and_volte_lines_are_found_by_id`, `the_agents_verdict_is_passed_through`, `a_missing_agent_is_unreachable_not_rejected`, and in `tests/test_webui_send_sms.rs`: `sending_requires_a_session`, `only_a_json_body_is_accepted`, `an_empty_number_or_text_is_a_bad_request`, `a_line_that_is_not_an_ims_line_is_not_found`, `reading_the_route_is_not_allowed` (FR-022, FR-023).

## Phase 3: User Story 3 - Retry, and give up when it cannot help (P1)

- [X] T012 [US3] Retries: SIP non-2xx, an unwritable request, no SIP answer within 45 s, or an RP-ERROR each lead to a retry with the same TP-MR, TP-RD set, a new RP-MR and a new transaction. Backoff 15 → 300 s, 10 attempts. A `0xC5` refusal confirms only when TP-RD was set (FR-011 to FR-013). Tests: `an_unanswered_part_is_resent_with_its_tp_mr_and_tp_rd_set`, `an_rp_error_or_a_sip_failure_resends_the_part`, `a_duplicate_refusal_of_a_retransmission_confirms_the_part`, `a_part_that_never_gets_through_is_given_up_after_the_attempt_limit`, `backoff_doubles_up_to_its_cap`.
- [X] T013 [US3] `PERMANENT_RP_CAUSES` fail the message at once, naming the cause (FR-016, D6). Added after the live RP-Cause 50 case (research F5). Tests: `a_permanent_rp_cause_fails_the_message_without_a_retry`, `a_temporary_or_absent_rp_cause_is_retried`, `a_permanent_rp_error_to_an_earlier_attempt_fails_a_waiting_part_only`.

## Phase 4: User Story 2 - Delivered once despite a slow RP-ACK (P1)

Added after the live duplicate of 2026-11-16 (research F4).

- [X] T014 [US2] Split the single 45 s wait: `SIP_ANSWER_TIMEOUT` (45 s) until the SIP answer, then the line's `rp_ack_timeout` after a 2xx (FR-012, D3). Test: `an_accepted_part_waits_past_tr1m_for_its_rp_ack_and_is_not_resent`.
- [X] T015 [US2] `Part.rp_mrs`: every attempt's RP-MR is remembered, and `next_free` avoids remembered and in-flight values with no panic path. An RP-ACK to any of them confirms the part, and an RP-ERROR to an earlier one leaves the retry alone (FR-014, D4). Tests: `an_rp_ack_arriving_during_the_backoff_cancels_the_retry`, `an_rp_error_to_an_earlier_attempt_leaves_the_retry_alone`, `an_earlier_attempts_rp_mr_is_not_reused_while_its_part_is_unconfirmed`. The late-RP-ACK assertion in `an_unanswered_part_is_resent_with_its_tp_mr_and_tp_rd_set` was reversed: a late RP-ACK now confirms the part.
- [X] T016 [US2] `on_registration_replaced` resends only parts with `sip_accepted: false` (FR-015, D5). The renewal comment in `ims/agent/mod.rs` was updated to match. Test: `a_replaced_registration_resends_only_what_the_network_never_answered`.
- [X] T017 [US2] `sms_rp_ack_timeout_sec` in `[vowifi]` and `[volte]`: default 180, `30..=3600`, `[volte]` inheriting. It goes `config/{raw,mod,build}.rs` → `InboundParams.sms_rp_ack_timeout` (VoWiFi `ims/agent/mod.rs`, VoLTE `volte/carrier_agent.rs`) → `Outbox::new` (FR-018, clarification 2026-11-16). Tests: `sms_rp_ack_timeout_defaults_to_three_minutes_and_volte_inherits_it`, `an_out_of_range_sms_rp_ack_timeout_is_rejected_naming_the_key`.

- [X] T051 [US2] `[sms].outbox_capacity` (2026-11-29, maintainer): the outbox's capacity, the constant `OUTBOX_CAPACITY` (32) until then, is read from the config: default 32, `1..=1024`, per line since each agent has its own outbox. `config/{raw,mod,build}.rs` (`DEFAULT_SMS_OUTBOX_CAPACITY`, `SMS_OUTBOX_CAPACITY_RANGE`) → `serve_inbound` → `Outbox::new(rp_ack_timeout, capacity)`. Amended into the send commit; the two later commits were replayed, adding the key to their `SmsConfig` literals. Docs: `docs/configuration.md`, `config.toml.example`, the send commit's release note and message (FR-004, FR-018a, clarification 2026-11-29). Tests: `a_configured_capacity_is_the_limit`, `submissions_are_refused_without_an_smsc_or_beyond_capacity`, `test_sms_outbox_capacity_defaults_to_32_and_is_range_checked`. Checks on each of the three commits: `make format`, `make lint`, `make test` (3677, 3706 and 3757 passed, 0 failed).

## Phase 5: User Story 4 - Never from the wrong line (P2)

- [X] T018 [US4] `SendSms.line_id` and `SmsSubmitWrongLine { serves }`. `answer_send_sms` checks the line first. The daemon maps that answer to `502 wrong_line_agent` (FR-002, D8, clarification 2026-11-16). Tests: `an_sms_submission_for_another_line_is_refused_and_not_queued`, `an_agent_serving_another_line_is_reported_as_such`.

## Phase 6: User Story 5 - Switching SMS off switches sending off (P2)

- [X] T019 [US5] The overview reports `bridge.sms_enabled`, and `app.js` draws the box only when it is true. The route takes `Result<Json<_>, JsonRejection>` and answers `403 sms_disabled` first. `SmsIntake { line, enabled, outbox }` feeds the listener, and `answer_send_sms` refuses with `SMS_DISABLED_REASON` after the line check. `tests/common/mod.rs` gains `Fixture::start_with_sms` (FR-003, FR-024, D9, clarification 2026-11-20). Tests: `an_sms_submission_is_refused_and_not_queued_when_sms_is_switched_off`, `sending_is_refused_while_sms_is_switched_off` (a JSON body and a form body), `the_overview_says_whether_sms_can_be_sent`.

## Phase 7: User Story 6 - The SIM's numbering carries on (P3)

- [X] T020 [US6] The outbox gives a TP-MR when a part is first sent, continuing the SIM's counter (`continue_sim_counter`) and wrapping after `FF`. Tests: `parts_continue_the_sims_counter_and_wrap_after_ff`, `a_part_queued_before_the_counter_is_read_still_continues_it`, `a_line_without_the_sims_counter_keeps_its_own_numbering`, `every_number_given_out_goes_to_the_sim_writer_once`.
- [X] T021 [US6] `ims/agent/sms_counter.rs`: the `Schedule` policy, the `TpMrWriter` thread, and retries from 5 s to 5 min. `sim_sms_counter` in the agent takes the modem lock on a modem line and uses `atomically` on a reader line, and is skipped when SMS is off (FR-019 to FR-021, D11). Tests: the seven `sms_counter` tests and `the_sims_sms_counter_is_continued_and_saved_only_when_the_card_has_one`.

## Phase 8: Docs and polish

- [X] T022 `RELEASE_NOTES.md` (one bullet under `## Unreleased`), `docs/configuration.md` (`[sms].enabled`, `sms_rp_ack_timeout_sec` in both sections, the `[webui]` paragraph), `docs/features.md`, `README.md` and `config.toml.example`.
- [X] T023 Wording is independent of the entry point (clarification 2026-11-16). Docs, comments and errors describe sending as the line's. The web UI is described as the first submitter, and `Outbox::submit`'s errors are worded for "whoever submitted it".
- [X] T024 Checks, 2026-11-29, after T052, on main `ffb7e27`: on the branch head `make format`, `make lint` and `make test` (3759 passed, 0 failed; 3768 with the review fixes, T053–T057); on the send and storing commits `make lint` and `tests/test_sms_retry_sweep.rs` (18 passed each).

## Phase 9: User Stories 7–9 - Store sent SMS and report their outcome (`c754d64`)

- [X] T026 [US7] `store/schema.rs` v7: `sms_outbox` with its four indexes; `sms` → `sms_inbox` and `idx_sms_*` → `idx_sms_inbox_*` (legacy alter mode); `recent_sms` over both tables (`direction`, `contact`, `timestamp`, 200 rows); the v1 base schema no longer re-applied to a v7 store; no `recent_sms_outbox` view (FR-032, D17). Every `sms` reader renamed, including metrics and the Grafana dashboard. Tests: `test_fresh_schema_is_v7`, `test_v1_to_v7_migration`, `test_v6_to_v7_adds_sms_outbox_and_keeps_rows`, `test_restarting_on_a_v7_store_does_not_bring_back_sms`, `test_recent_sms_lists_both_tables_newest_first`.
- [X] T027 [US7] `store/sms_outbox.rs`: `insert`, `mark_sending`, `record_progress`, `finish`, `report`. `ims/agent/sms_outbox_record.rs`: the synchronous insert before the answer, with the row id as the message id; a store failure refuses the submission; events applied through the store writer (FR-026–FR-030, D13). Tests: `ids_are_the_autoincrement_and_one_row_per_message`, `progress_only_rises_and_stops_at_the_outcome`, `a_submission_the_store_cannot_record_is_refused`, `an_sms_submission_is_refused_and_not_stored_when_sms_is_switched_off`.
- [X] T028 [US7] `ims/agent/sms_outbound.rs`: `OutboxEvent::{Started, Progress, Finished}`, collected under the lock and applied after it; a late RP-ACK to an earlier attempt counts (FR-028, FR-029). Tests: `each_confirmed_part_and_the_outcome_are_reported_once`, `a_late_rp_ack_to_an_earlier_attempt_is_reported_as_progress_and_outcome`, `a_resent_part_is_counted_once_and_a_given_up_message_reports_its_progress`.
- [X] T029 [US7] The `queued` send status: rows inserted `queued`, `sending` at `OutboxEvent::Started` (FR-028, D14, clarification 2026-11-23). Tests: `a_queued_message_is_sending_from_its_first_part_on`, `a_message_given_up_while_still_queued_is_failed`, `a_message_behind_a_full_window_starts_only_when_its_first_part_goes_out`.
- [X] T030 [US9] Restart: `fail_unfinished` in `supervise/orchestrate.rs` before any agent starts; `fail_interrupted` and `claim_unreported` when an agent starts (FR-031, D16, clarification 2026-11-18). Tests: `a_restart_fails_only_this_lines_unfinished_messages`, `a_bridge_restart_fails_every_unfinished_message_unclaimed`, `a_bridge_restart_without_a_webhook_skips_the_notification`, `a_returning_agent_claims_its_lines_unreported_outcomes_once`, `a_restarted_agent_fails_what_its_predecessor_left_sending`, `a_starting_agent_relays_what_the_bridge_failed_at_its_start`, and in `tests/test_sms_outbox_forward.rs` `a_message_left_by_a_line_that_never_returns_is_posted_by_the_sweep`.
- [X] T031 [US8] The send notification: `ControlMessage::SmsSendReport` to Agent B, `DiscordClient::forward_sms_report`, the first-attempt lease, `RetryTable` in `store/sms.rs` and `sms/retry.rs` for both tables, `first_seen_at` and `retry_eligible` set at finish, `skipped` at insert without a webhook (FR-033, FR-035, D15). Tests: `a_finished_message_becomes_deliverable_under_a_first_attempt_lease`, `a_first_attempt_recorded_before_the_outcome_is_kept`, `without_a_webhook_the_notification_is_skipped`, and in `tests/test_sms_outbox_forward.rs` `a_sent_message_is_posted_once_and_recorded`, `a_failed_post_is_retried_by_the_sweep_as_late`, `without_a_client_the_notification_is_skipped_not_left_pending`.
- [X] T032 [US8] `Parts sent` and `Parts total` as separate whole numbers on every message, replacing a `Parts sent: n/N` field shown only for multipart messages (FR-034, clarification 2026-11-26).
- [X] T033 [US8] Metrics and status: `sms-status`, `sms_undelivered`, `sms_abandoned`, the oldest-undelivered age and `sms_forwarded_total` include outbound; `direction` label (FR-036). Tests: `test_sms_forwarded_carries_its_direction`, `tests/test_sms_status_metrics.rs`, `tests/test_metric_renames.rs`, `tests/test_metrics_endpoint.rs`.
- [X] T034 [US8] `alerts/discord.rs`: `truncate_description` cuts on a character boundary (FR-037). Test: `a_long_non_latin_description_is_cut_on_a_character_boundary`.
- [X] T035 [US7] Web UI: `SMS Inbox` at `#/sms-inbox`, `SMS Outbox` at `#/sms-outbox` with `GET /api/sms/outbox` (`webui/api.rs`, `webui/queries.rs`), a header like the Inbox's (no "To ", an arrow), `n/N` for multipart (FR-038, FR-039). Tests: `the_outbox_lists_one_row_per_message_with_its_status_and_parts`, `an_unreadable_store_fails_the_outbox_too`.
- [X] T036 [US8] The forwarding badge hidden while `queued`/`sending` and `pending`; `abandoned` added to the shared `FORWARD` map as "Forward abandoned", fixing raw text in the Inbox too (FR-040, FR-041, clarification 2026-11-24).
- [X] T037 Docs: `RELEASE_NOTES.md` (bullet "Sent SMS are stored, shown and reported", with the store change and the upgrade note), `docs/configuration.md` (Sent SMS paragraph; `retry_max_age_sec` covering sent-SMS outcomes from the end of sending), `docs/features.md`, `docs/observability.md`, `docs/operations.md`.

## Phase 10: User Stories 10–11 - Delivery reports (`0103d82`)

- [X] T038 [US10] Config: `[sms].request_status_reports` (default `false` since 2026-11-30) and `status_report_timeout_sec` (604 800, `3600..=2592000`) in `config/{raw,mod,build}.rs` and `config.toml.example` (FR-042, FR-049, D24). Test: `test_sms_delivery_report_defaults`.
- [X] T039 [US10] Protocol: TP-SRR in `ims/sms_submit.rs`; SMS-STATUS-REPORT decode in `ims/sms_pdu.rs`; the agent answers every report `200 OK` and sends it to the store (`RecordStatusReport`); its RP-ACK goes once the store has recorded it (T052) (FR-043). Tests: `a_status_report_is_requested_by_tp_srr_alone`, `a_status_report_is_decoded_with_what_matches_it_to_its_part`, `a_status_report_cut_short_stays_unsupported_and_is_still_acknowledged`, `a_service_centre_timestamp_west_of_utc_or_invalid`, `a_delivery_report_is_acknowledged_and_settles_the_sent_sms`.
- [X] T040 [US10] Schema v8 and `store/sms_delivery.rs`: delivery columns, `sms_outbox_parts` with a declared foreign key, `record_submitted_part`, `record_accepted_part`, `record_report`, `settle`, `conclude`, `expire` (FR-044–FR-052, D18–D20, D27). Tests: `test_fresh_schema_is_current`, `test_v1_migrates_to_current`, `test_v7_to_v8_adds_delivery_tracking_and_keeps_rows`, `every_part_delivered_settles_delivered_and_drops_the_parts`, `every_part_failed_settles_undelivered`, `mixed_reports_settle_partially_delivered_with_the_count`, `an_interim_report_leaves_the_part_awaiting_its_final_one`, `a_message_still_sending_settles_only_when_it_finishes`, `a_part_never_taken_counts_as_not_delivered`, `no_report_in_time_settles_unknown`, `some_reports_in_time_settle_partially_delivered`, `an_interim_report_restarts_only_its_parts_wait`, `an_interim_report_alone_settles_unknown_when_time_runs_out`, `a_message_queued_without_the_request_awaits_no_report`, `a_report_matches_only_its_line_and_recipient`, `a_reused_tp_mr_goes_to_the_part_taken_closest_to_the_report`, `the_sweep_settles_a_message_the_bridge_failed_at_its_start`, `the_sweep_drops_part_rows_left_by_a_settled_message`.
- [X] T041 [US10] Part rows from the first send: `OutboxEvent::PartSubmitted`, `accepted_at` nullable, `waiting_since` from the first send (FR-044, D19, clarification 2026-11-23). Tests: `a_report_that_overtakes_the_rp_ack_is_matched_to_the_submitted_part`, `the_rp_ack_starts_the_wait_of_a_submitted_part`, `a_part_never_taken_holds_nothing_up_but_still_takes_a_late_report`, `a_message_whose_parts_were_never_taken_settles_when_sending_ends`, `a_part_never_taken_does_not_hold_up_the_timeout`, `a_message_asking_for_reports_names_each_confirmed_part_by_its_tp_mr`, `a_resent_part_is_recorded_for_its_report_once`.
- [X] T042 [US10] Read-time status: `webui::queries::outbox_status`, and `status`, `delivery_status`, `parts_delivered`, `delivery_notice_status` in `GET /api/sms/outbox`; one status badge in the SMS Outbox (FR-053, D18). Tests: `the_outbox_shows_sending_then_the_send_outcome_then_the_delivery`, the extended `tests/test_webui_sms.rs`.
- [X] T043 [US11] Posting: `Notice::{Claim, Queue, Skip}`; the store writer claims what it settles and the recorder relays `SmsDeliveryReport` to Agent B (`send_to_agent_b`); `sms/delivery.rs` is the supervisor's 60 s pass (FR-055–FR-057, D21). Tests: `a_settled_outcome_is_queued_for_its_notification_once`, `a_claim_agent_b_never_used_runs_out_for_the_supervisor`, `a_timeout_settles_unclaimed_for_the_supervisor`, `a_settled_outcome_is_posted_once`, `an_outcome_handed_to_agent_b_waits_for_its_claim_to_run_out`, `a_rate_limit_stops_the_pass`, `notifications_follow_sms_and_the_webhook_not_the_request_option`, and in `tests/test_sms_outbox_forward.rs` `a_delivery_outcome_is_posted_with_its_parts_and_late_when_retried`, `agent_b_posts_a_handed_delivery_outcome_and_releases_its_claim`.
- [X] T044 [US11] Retry, abandon, skip: retried as `[Late]` after `retry_interval_sec`; `abandon_notices` only while `retry_enabled`; `skipped` in the settling write without SMS or a webhook (FR-058, FR-059, D22, D23). Tests: `a_failed_notification_is_retried_after_the_interval_only_with_retry_on`, `a_failed_post_is_retried_late_after_the_interval`, `a_failed_post_is_abandoned_after_the_max_age_only_while_retries_are_on`, `notifications_nobody_will_post_are_skipped`, `without_a_webhook_an_outcome_is_skipped_in_the_write_that_settles_it`, `without_notifications_the_outcome_is_settled_and_skipped`.
- [X] T045 [US11] Notification fields: `Category` on every SMS notification, `SMS ID` (bare number) and `Status` on send and delivery, `Parts delivered` and `Parts total` as whole numbers on every message (FR-060, FR-061, D25). Test: `tests/test_alerts_discord.rs`, `tests/test_sms_outbox_forward.rs`.
- [X] T046 [US11] `Phone` fallback: `line_phone` stored with each sent SMS, sent with `SmsReceived`, remembered by Agent B (FR-062, D26). Tests: `the_phone_is_the_configured_one_else_the_one_recorded_with_the_message`, `a_line_without_a_number_now_gets_the_one_it_gave_last`, `a_configured_number_is_the_starting_point`, `sms_received_without_a_line_phone_still_reads`.
- [X] T047 [US11] Web UI: the delivery-notification badge (`REPORT_FORWARD`), shown once settled and hidden when both notifications were skipped (FR-054, clarifications 2026-11-24, 2026-11-25).
- [X] T048 Docs: `RELEASE_NOTES.md` (bullet "Delivery reports for sent SMS", with the store change; the on-by-default upgrade note was removed on 2026-11-30), `docs/configuration.md` (both keys; the delivery section; the badges; `retry_max_age_sec` from settling), `docs/features.md`, `docs/observability.md` (`delivery_notice_status`), `docs/operations.md`.
- [X] T050 [US10] A message the service centre took no part of gets no delivery outcome: `settle` clears `delivery_status` to `NULL` and deletes its rows (`any_part_taken`, `forgo`) (FR-048a, D28, clarification 2026-11-28). Docs: `docs/configuration.md`, `docs/observability.md` and the commit message. Test: `a_message_the_service_centre_took_no_part_of_has_no_delivery_outcome`; three store notification tests and the seven `sms::delivery` pass tests used such a message to get an outcome; they now use a part reported undelivered (`reported_undelivered`, `settled_message`).
- [X] T052 [US10] RP-ACK to a delivery report only once it is recorded (2026-11-29, maintainer): the `MESSAGE` is answered `200 OK` at once; `StoreCommand::RecordStatusReport` carries `sms_delivery::ReportAck` (RP-MR, IP-SM-GW, and the `Call-ID` for `In-Reply-To`), which the store writer hands back on the agent's `ReportAcks` channel only after `record_report` succeeds (`hand_back_report_ack`); `send_recorded_report_acks` sends it from the dispatch loop every pass. A report that fails to record, or arrives with no store, gets no RP-ACK. A report on an SMS-COMMAND, or one cut short, is still acknowledged at once (FR-043, FR-043a, D30). Docs: `docs/configuration.md` and the commit message. Tests: `a_delivery_report_is_acknowledged_and_settles_the_sent_sms` (now asserts `200 OK` alone first, and the store already settled when the RP-ACK goes), `a_delivery_report_the_store_cannot_record_is_not_acknowledged` (a trigger makes the write fail; a later report that matches nothing is still acknowledged), `a_delivery_report_without_a_store_is_not_acknowledged`. The store-failure test fails when the writer hands the RP-ACK back regardless of the write. Checked live on 2026-11-29 (quickstart): an 8-part SMS's reports were each recorded before their RP-ACK went out, and it settled `Delivered` 8/8.

## Phase 11: Review fixes (2026-11-29), one commit on top

- [X] T053 [US2] A `MESSAGE` that reaches an inbound call's ring or ACK wait goes to the dispatch loop's handler: `RingService::serve_request`, `RingDispatch` (wrapping `RingRefresh`, now inherent methods) and `serve_outside_call` in `ims/agent/mod.rs`; `await_offerless_ack` takes the session `&mut`. The ring wait's `tick` also sends the RP-ACKs owed for recorded reports (FR-012a). Tests: `a_message_that_arrives_while_a_call_is_set_up_goes_to_the_loop`, `an_rp_ack_that_reaches_a_ring_wait_confirms_the_part`. **Superseded at the merge with `main` (2026-11-30):** #248 (specs/166-ims-call-waiting) added `RingService::serve` and `RingLoop`, which hand every request outside the ringing call's dialog to `LoopState::dispatch_request`. `serve_request`, `RingDispatch`, `RingRefresh` and `serve_outside_call` were dropped; `RingLoop::tick` sends the owed RP-ACKs (test `a_ring_wait_sends_the_rp_acks_owed_for_recorded_reports`). Other requests, `OPTIONS` and `NOTIFY` among them, are now served too.
- [X] T054 [US10] A repeated report after a TP-MR wrap. Schema v9: `sms_report_fingerprints` and `sms_outbox_parts.sent_at` (written by `record_submitted_part`). `record_report` takes a report matching a final report's fingerprint (line, TP-MR, recipient, TP-SCTS) for a repeat and matches it to nothing; each final report leaves one; `expire` forgets them after `status_report_timeout_sec`. For a first report long after its message settled, a part first sent more than `REPORT_CLOCK_SLACK_SECS` (2 h) after the report's TP-SCTS is not a candidate. The first version had only the 2 h rule; the maintainer pointed out that a busy line wraps its TP-MR within 2 h, so fingerprints were added, in the same v9 (FR-045a, FR-045b, FR-052a, research D20). Tests: `a_repeated_report_is_not_matched_to_a_newer_part_however_soon_the_tp_mr_wraps`, `a_final_report_after_an_interim_one_is_not_a_repeat`, `report_fingerprints_are_kept_for_the_report_timeout`, `a_report_long_after_its_message_settled_is_not_matched_to_a_newer_part`, `a_part_whose_first_send_is_not_known_is_not_judged_by_it`, `test_v8_to_v9_adds_sent_at_and_report_fingerprints`. Two tests that reused a byte-identical report for a second message now give it its own TP-SCTS (`some_reports_in_time_settle_partially_delivered`; the agent tests' `status_report_rp_data` stamps the current time, as its fixed 2026-11-22 date fell days before the part's first send). The current-version asserts in `tests/test_store_restart.rs` and `tests/test_sms_retry_store.rs` move to 9.
- [X] T055 Docs: `docs/configuration.md` no longer lists `sms_rp_ack_timeout_sec` under `[[vowifi.line]]` (no such field; the line would fail to start) and lists it under `[volte]`, where it was missing. Every other per-line row was checked against `RawVowifiLine` and `RawVolteLine`.
- [X] T056 [US1] Web UI part count: `smsSplit` fills parts with whole characters, as `gsm7_chunks`/`ucs2_chunks` do (FR-022). Test: `the_part_count_follows_whole_characters` (Rust side).
- [X] T058 [US2] A queued RP-ACK is served before the outbox times out or resends its part: `message_waiting`, `begin_pass`, `drive_queued_timers`. Tests: `a_queued_rp_ack_is_served_before_a_due_resend_goes_out`, `looking_for_a_waiting_message_takes_no_more_than_one`, `a_busy_queue_puts_the_timers_off_only_so_long`.
- [X] T059 [US11] With retries off the supervisor makes the first post of a send outcome nobody else will (D31): `store::sms_outbox::unposted`, `claim_unposted`, `sms::delivery::post_unposted_outcomes`. Tests: `with_retries_off_an_interrupted_message_is_still_posted_once`, `with_retries_off_a_failed_first_post_is_not_tried_again`, `with_retries_off_a_lost_relay_of_a_finished_send_is_posted`, `unposted_outcomes_leave_claimed_and_retried_rows_alone`. Neither T058 nor T059 has been run live.
- [X] T060 [US11] The supervisor's send-outcome posts are counted in `sms_forwarded_total` (FR-036, D31): `sms::delivery::count_send_outcome`, `REPORTER_ID`. Test: `a_send_outcome_posted_here_is_counted_for_its_line`. Not run live.
- [X] T057 Docs for T053–T056: `RELEASE_NOTES.md` (schema v9), `docs/observability.md` (`sent_at`, `sms_report_fingerprints`), `docs/greptile-review-learnings.md` (two lessons), and this spec-kit.

## Review history (amends to the same commit)

1. **Duplicate on a slow RP-ACK** (live, 2026-11-16) → T014–T016. The release note and `features.md` had claimed TP-RD drops a copy the SC "already took". Corrected.
2. **Configurable RP-ACK wait** (maintainer) → T017.
3. **Entry-point-neutral wording** (maintainer) → T023.
4. **No line id in the agent request** (maintainer) → T018.
5. **`[sms].enabled = false` did not stop sending** (maintainer, 2026-11-20). Before this, the box was shown and the route sent → T019. Folded into the send commit, not the later storage commit, at the maintainer's request.

### `c754d64` (storing)

1. **Initial request** (2026-11-16): one row per message, synchronous insert, row id as the answer's id, parts sent and total, the outcome posted like a received text, SMS Inbox / SMS Outbox → T026–T035.
2. **Store refactor** (2026-11-16): `sms` → `sms_inbox`, indexes, `recent_sms` over both, no `recent_sms_outbox` → T026.
3. **Outbox header** like the Inbox's, and `#/sms` → `#/sms-inbox` (2026-11-16) → T035.
4. **Restart mid-send** (2026-11-18): a line that never returns left a message `sending` → `fail_unfinished` at the bridge's start (T030).
5. **`queued` status** (2026-11-23) → T029.
6. **"Forwarding" badge while sending** (2026-11-24) → T036; **`abandoned` shown as raw text** (2026-11-24) → T036.
7. **`retry_max_age_sec` docs** named only received texts (2026-11-24) → T037.
8. **Part counts as numbers** (2026-11-26) → T032.

### `0103d82` (delivery reports)

1. **Design** (2026-11-22): per-part rows, outcomes, 7-day timeout, `In delivery`, interim reports restart the wait, reports handled after the option is switched off, notifications follow `[sms].enabled` and the webhook → T038–T044.
2. **Statuses kept apart** (2026-11-22): `delivery_status` stopped being held back for the display; the backend chooses (`outbox_status`); "Awaiting delivery report" dropped → T042.
3. **`SMS ID`** without `#`, **`Phone`** falling back to `line_phone`, **`Status`** and **`Category`** for programs (2026-11-22) → T045, T046.
4. **Agent B posts report-settled outcomes**, the supervisor only the rest, after a live 44–49 s delay (2026-11-22, research F13) → T043.
5. **Fewer columns** (2026-11-23): four dropped (data-model) → T040.
6. **Report before RP-ACK** (2026-11-23): part rows from the first send, `accepted_at` nullable; **foreign key** declared → T041, T040.
7. **Delivery-notification badge** and **`abandon_notices` under `retry_enabled`** (2026-11-24) → T047, T044.
8. **`skipped` in the settling write** (2026-11-25) → T044.
9. **On by default** (2026-11-25), with the commit message and release note updated → T038. Reversed on 2026-11-30: off by default again, with the docs and release note updated → T038, T048.
10. **Part counts as numbers** (2026-11-26) → T045.
11. **No delivery outcome without a taken part** (2026-11-28) → T050.
12. **A report on a part in flight at a restart** (2026-11-28): left as is, by decision (Deviations, research D29).
13. **Outbox capacity in the config** (2026-11-29) → T051.
14. **RP-ACK to a report only after it is recorded** (2026-11-29): the RP-ACK went in the same pass as the report was queued for the store, before the write → T052.

### Review fixes (2026-11-29, one commit on top)

1. **RP-ACK and RP-ERROR lost while a call rings** → T053.
2. **A repeated report settles a newer message after a TP-MR wrap** → T054. Then the maintainer: 2 h is too long for a busy line → fingerprints (T054).
3. **`sms_rp_ack_timeout_sec` documented per line** → T055.
4. **The web UI's part count divides the total** → T056.

## Deviations

- **One commit instead of one per layer** (constitution III). The work was built and corrected by amending at the maintainer's request (plan, Complexity Tracking).
- **No per-line `sms_rp_ack_timeout_sec`.** It was offered and not requested. Recorded in the spec's Out of Scope.
- **A report on a part in flight at a restart can be lost: accepted as a limitation** (maintainer, 2026-11-28). If the bridge or the agent stops between a part's `MESSAGE` and its RP-ACK, the part is not taken; when the message settles (at once, or within a minute) its row goes, and a report that arrives later matches nothing, so the outcome undercounts (e.g. `Partially delivered 1/3` for 2/3, or `Not sent`). It needs a restart inside a window of seconds and at most 4 parts. A grace window for untaken parts was offered and declined (research D29).
- **No JS tests for the SMS Outbox badges** (T036, T047). The badge rules were checked by reading `app.js`, not by a test or a browser run here.
- **A draft v7 and v8 ran on the maintainer's live store** before the final schema. It was brought to the final shape by hand (`schema_version` set back to 6 for v7; a rebuild script for v8 that keeps every row). The release note covers only an upgrade from a released schema, which needs nothing; the `c754d64` commit message records the draft-v7 step.

## Open items

- **The operator's 400 to our RP-ACK to its reports** (research F11). Not ours; reported to the operator. It slows reports of long messages.
- **Live gaps for storing and delivery:** a VoLTE line; a report the store could not record (T052); the send notification's `[Late]` retry; settling `Unknown` by timeout; a modem line's own EF_SMSS write by the bridge. The `queued` state and settling `Partially delivered` by timeout were checked live on 2026-11-29 (quickstart).
- **Review fixes not run live** (T053–T056): an RP-ACK arriving while a call rings, a repeated report after a TP-MR wrap, and the web UI's new part count in a browser. They are covered by the tests named in the tasks only.
- **Live gaps** (quickstart): a late RP-ACK has not recurred live, and the bridge's own EF_SMSS read and write on a modem line, and a VoLTE line, have not been run live.
- **Observed flake, unrelated code:** `amr_forward::relay::tests::counters_are_kept_per_direction` failed once in a full run (`(0, 3)` vs `(1, 3)`). It passed 10 of 10 on its own, and the next full run passed. It asserts before the relay counts.
