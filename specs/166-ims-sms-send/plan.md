# Implementation Plan: Send SMS over IMS, Store It and Track Its Delivery

**Branch**: `166-ims-sms-send` | **Date**: 2026-11-28 (retrospective) | **Spec**: [spec.md](spec.md)
**Input**: Feature specification from `specs/166-ims-sms-send/spec.md`; the implementation is commits `c35afb5` (sending), `c754d64` (storing) and `0103d82` (delivery reports).

## Summary

A line's IMS agent gains an **outbox**. The rest of the work wires submitters into it and the SIM's SMS settings out of the card. Decisions D1–D12 are in [research.md](research.md).

1. **Codec and encoder.**
   - `ims::sms_codec` takes the GSM 7-bit alphabet and packing, UCS-2, the concatenation UDH and address coding out of `sms_pdu`. The receive path now uses it too.
   - `ims::sms_submit` splits a text into parts and encodes each as an SMS-SUBMIT.
   - `sms_pdu::build_rp_data_submit` wraps it in an MO RP-DATA, and `decode_vnd_3gpp_sms` now returns RP-ACK and RP-ERROR (with RP-Cause and TP-FCS) as `DecodedRp` variants instead of decode failures.
2. **Outbox** (`ims::agent::sms_outbound`). It holds messages and parts, sends at most 4 parts at once, matches SIP answers by Call-ID and RP answers by RP-MR, and retries with TP-MR kept and TP-RD set.
   - It waits 45 s for a SIP answer and `sms_rp_ack_timeout_sec` (180 s) for the RP-ACK after a 2xx.
   - It holds at most `[sms].outbox_capacity` messages (default 32) and refuses one more.
   - It remembers every attempt's RP-MR, fails a message at once on a permanent RP-Cause, and gives a part up after 10 attempts.
   - The status listener accepts submissions into it, and the dispatch loop drives it (`drive_outbox`) and feeds it answers.
3. **SIM.**
   - Every registration reads EF_SMSP for the SC address.
   - The first registration also reads EF_SMSS for the TP-MR counter, unless SMS is off.
   - `ims::agent::sms_counter::TpMrWriter` saves each new TP-MR back to the SIM in the background, under the modem lock or in a PC/SC transaction (`ApduTransport::atomically`).
4. **Submitters.**
   - `ControlMessage::SendSms { line_id, destination, text }` with three answers: `SmsSubmitAccepted`, `SmsSubmitRejected` and `SmsSubmitWrongLine`.
   - The daemon's web UI finds the line's agent (`webui::sms_send`) and exposes `POST /api/lines/{id}/sms`, plus a send box on each IMS line card.
5. **Switch.** `[sms].enabled = false` hides the box (`bridge.sms_enabled` in the overview), makes the route answer `403 sms_disabled` first, and makes the agent refuse `SendSms`.
6. **Bounds.** The watchdog's derived worst cases count the new card reads: `Phase::Renewal` goes 540 → 560 s and `Phase::Startup` 600 → 630 s.

`c754d64`, storing (D13–D17):

7. **Store.** Schema v7: `sms_outbox`; `sms` → `sms_inbox` with its indexes; `recent_sms` over both. `store::sms_outbox` inserts, marks sending, records progress, finishes, fails interrupted messages, and serves the send notification's claims; `store::sms` gains `RetryTable` so the retry helpers serve both tables.
8. **Agent.** The status listener stores a submission synchronously before answering (`ims::agent::sms_outbox_record`), with the row id as the message id. The outbox emits `OutboxEvent`s (`Started`, `Progress`, `Finished`) that the recorder turns into store commands after the lock is released, and relays the outcome to Agent B (`SmsSendReport`). At start it fails its line's unfinished rows and relays what the bridge failed for it.
9. **Bridge.** `supervise::orchestrate` fails every unfinished row before starting any agent. Agent B posts `SMS to … sent/not sent`; the retry sweep (`sms::retry`) covers both tables. Metrics gain a `direction` label.
10. **Web UI.** `SMS Inbox` (`#/sms-inbox`) and `SMS Outbox` (`#/sms-outbox`, `GET /api/sms/outbox`), the forwarding badge hidden while unfinished, `abandoned` as a badge.

`0103d82`, delivery reports (D18–D30):

11. **Protocol.** `sms_submit` sets TP-SRR when asked; `sms_pdu` decodes SMS-STATUS-REPORT; the agent answers its `MESSAGE` `200 OK` and hands it to the store (`RecordStatusReport`) with the RP-ACK it owes, which the writer hands back once the report is recorded and the dispatch loop then sends (D30).
12. **Store.** Schema v8 (and v9, `sent_at` and `sms_report_fingerprints`, from the review fixes): delivery and notification columns and `line_phone` on `sms_outbox`, and `sms_outbox_parts`. `store::sms_delivery` writes part rows from the first send (`PartSubmitted`) and the RP-ACK (`PartAccepted`), matches reports, settles, expires, and serves the delivery notification's claims (`Notice::{Claim, Queue, Skip}`).
13. **Posting.** The store writer claims an outcome it settles and the recorder relays it to Agent B (`SmsDeliveryReport`). `sms::delivery` is the supervisor's 60 s pass: settle what is ready or overdue, post what is unclaimed, retry, abandon (only while `retry_enabled`), skip.
14. **Notifications.** `Category` on every SMS notification, `SMS ID` and `Status` on the send and delivery ones, part counts as separate numbers, and `Phone` falling back to `line_phone`.
15. **Config and UI.** `[sms].request_status_reports` (default off) and `status_report_timeout_sec`; `GET /api/sms/outbox` returns the read-time `status` and `delivery_notice_status`; the SMS Outbox shows one status badge and a second badge for the delivery notification.

Review fixes (2026-11-29), one commit on top of the four:

16. **Ring wait.** As merged with `main` (2026-11-30, after #248): `registration_refresh::RingLoop::serve` hands every request outside the ringing call's dialog to `LoopState::dispatch_request`, so a `MESSAGE` reaches `handle_message`, and the SIP answers to submitted parts reach `handle_carrier_response`. `RingLoop::tick` also sends the RP-ACKs owed for recorded reports. The outbox itself is not driven while a call rings. This replaces the branch's own `serve_request`/`RingDispatch`; the Blast Radius rows below that name them describe the branch before the merge.
Review fixes (2026-11-30), after the merge:

- **Queue before timers.** `begin_pass` and the outbox ask `message_waiting`, which takes at most the oldest queued message into `held`; it replaces the drain after an `INVITE` handler (`after_blocking_handler`). Only one, because a ring wait reads the queue itself and would miss a `CANCEL` moved off it. After `MAX_TIMER_DEFERRALS` (64) passes in a row the timers run anyway. Checked: the refresh and the outbox. `service_calls` (session timer, refresh `ACK`, hold Timer B) and `advance_origination` run earlier in the pass, as on `main`, and are unchanged.
- **First post with retries off** → D31.

17. **Report matching.** Schema v9 adds `sms_report_fingerprints` and `sms_outbox_parts.sent_at`. `record_report` takes a report matching the fingerprint of a final report already recorded (line, TP-MR, recipient, TP-SCTS) for a repeat and matches it to nothing; each final report leaves one, and `expire` forgets them after `status_report_timeout_sec`. For a first report long after its message settled, it also drops a candidate first sent more than `REPORT_CLOCK_SLACK_SECS` (2 h) after the report's TP-SCTS.
18. **Docs.** `sms_rp_ack_timeout_sec` documented under `[vowifi]` and `[volte]`, no longer in `[[vowifi.line]]`.
19. **Web UI.** The part count fills parts with whole characters (`smsSplit`).

## Technical Context

**Language/Version**: Rust 1.99.1 (`rust-toolchain.toml`), crate `gsm-sip-bridge`
**Primary Dependencies**: existing only (`axum` for the web UI route, `serde` for the control protocol, `rand` for the random starts). No new crates
**Storage**: the send path keeps messages in memory, per agent, and the SIM's EF_SMSS on the card. `c754d64` and `0103d82` add SQLite (`/data/store.db`, `rusqlite`) tables `sms_outbox` (v7) and `sms_outbox_parts` (v8), rename `sms` to `sms_inbox`, and redefine `recent_sms`
**Testing**: `cargo test` through `make test`. Outbox and counter policy run on a test clock. Store and delivery policy run on a real SQLite file with fixed Unix times (`store::sms_outbox`, `store::sms_delivery`, `sms::delivery`); notifications against a Discord stub (`tests/test_sms_outbox_forward.rs`); migrations from v1, v6 and v7 (`store::schema`); the outbox API through the real router (`tests/test_webui_sms.rs`). The agent path runs through the production handlers against a loopback SIP peer (`ims::agent::sms_tests`). The submitter runs against a fake agent socket (`webui::sms_send`). The HTTP route runs through the real router (`tests/test_webui_send_sms.rs`). Card reads and writes run against scripted `ApduTransport`s
**Target Platform**: Linux. The IMS agent (VoWiFi and VoLTE) and the daemon's web UI
**Project Type**: telecom bridge, a single binary with subcommands
**Performance Goals**: a send request is answered from memory, without touching the network or the card (web UI reply bound 5 s)
**Constraints**:
- a send never waits for the card (the TP-MR write is in the background);
- the dispatch loop stays the sole owner of the registration;
- no part is resent while the SC may already have delivered it;
- no real subscriber identifiers in code, tests or docs.

**Scale/Scope**: `c754d64` adds `store/sms_outbox.rs` and `ims/agent/sms_outbox_record.rs` and touches 45 files; `0103d82` adds `store/sms_delivery.rs` and `sms/delivery.rs` and touches 37. The send commit: four new modules (`ims/sms_codec.rs`, `ims/sms_submit.rs`, `ims/agent/sms_outbound.rs`, `ims/agent/sms_counter.rs`) and one in the web UI (`webui/sms_send.rs`). Edits in the agent, registration, session, USIM, PC/SC card, control protocol, config, watchdog and web UI, plus docs.

## Constitution Check

| Principle | Status |
|---|---|
| I. Integration-first testing | Pass. The agent path runs through the production `handle_message`/`drive_outbox` against a loopback peer. The HTTP route runs through the real router with a real session. The submitter talks to a real TCP socket. Scripted `ApduTransport`s stand in for the card, which CI does not have, as they do for AKA |
| II. Green on commit | Pass for the branch head: `make format`, `make lint` and `make test` (`tasks.md`, T024) |
| III. Atomic commits | Deviation, accepted. Three commits, one per layer the maintainer asked for (send, store, delivery); a change sits in the commit it belongs to (e.g. `queued` and the badge fix in `c754d64`, `Parts sent`/`Parts total` in `c754d64` and `Parts delivered` in `0103d82`) |
| IV. Makefile-driven | Pass. No new targets |
| V. Simplicity | Pass. One outbox per agent behind one mutex. The submitter is a thin client of the existing status port. The SIM's settings come through the existing `ApduTransport`. One new trait method (`atomically`) with a default |

## Blast Radius

Real `git grep` output at `c35afb5` for the send path, and at `0103d82` for storing and delivery (the second table below), paths relative to `gsm-sip-bridge/`.

### State and invariants inventory

| Changed item | Readers / writers (grep) | Copies at construction | Invariants and comments | Decision |
|---|---|---|---|---|
| `ControlMessage` (`SendSms`, `SmsSubmitAccepted`, `SmsSubmitRejected`, `SmsSubmitWrongLine`) | `git grep -n 'SendSms'`: `src/vowifi/control.rs:273` (variant), `:314` (`call_id`), `:431` (roundtrip test); `src/ims/agent/mod.rs:1340` (listener match); `src/webui/sms_send.rs:124` (builds it). `SmsSubmitWrongLine`: `control.rs:287`, `:317`; `ims/agent/mod.rs:1257`; `webui/sms_send.rs:137` | - | `call_id()` doc: "`None` for messages not scoped to one call" | New variants answer `None` from `call_id()`. There is no exhaustive match outside `control.rs` |
| `RegisteredSession` (new `smsc`, `usim_aid`, `sms_counter`) | `git grep -n 'fn smsc(\|\.smsc()'`: `src/ims/mod.rs:433` (accessor); `src/ims/agent/mod.rs:1095` (seed at start), `:2148` (`drive_outbox`, each pass); tests `sms_tests.rs:608`, `:674`, `:717` | Filled once per registration by `register_session_with` | "re-read from the SIM by every full registration" | The outbox copies the SC address each pass (`set_smsc`), so a renewal that reads a new one takes effect on the next pass. `sms_counter` is read once, at the line's first registration only (`register_checked_with(.., app_config.sms.enabled)` at `ims/agent/mod.rs:1026`; every other caller passes `false`: `ims/mod.rs:1386`, `ims/session.rs:366`) |
| `InboundParams` (new `sms_rp_ack_timeout`) | `git grep -n 'InboundParams {'`: `src/ims/agent/mod.rs:416` (VoWiFi), `:900` (destructure); `src/volte/carrier_agent.rs:234` (VoLTE) | - | "each caller supplies its own section's value" | VoWiFi passes `[vowifi]`'s, VoLTE `[volte]`'s (which inherits `[vowifi]`) |
| `Outbox::new(rp_ack_timeout, capacity)` | `git grep -n 'Outbox::new'`: `src/ims/agent/mod.rs:1089` (production, `app_config.sms.outbox_capacity` at `:1091`); tests `sms_outbound.rs:795`, `:1296`, `:1315` (capacity 2), `sms_tests.rs:58` | - | - | One outbox per agent. Tests use `DEFAULT_SMS_RP_ACK_TIMEOUT_SEC` and `DEFAULT_SMS_OUTBOX_CAPACITY` |
| `[sms].outbox_capacity` (config, 2026-11-29) | `git grep -n 'outbox_capacity'`: `src/config/raw.rs:152`, `:165` (default); `src/config/build.rs:362`–`:365` (`in_range`, `SMS_OUTBOX_CAPACITY_RANGE` at `:36`); `src/config/mod.rs:40` (`DEFAULT_SMS_OUTBOX_CAPACITY`), `:458`; read once at `src/ims/agent/mod.rs:1091`. `SmsConfig` literals in tests: `tests/test_sms_retry_sweep.rs:54`, later also `tests/test_sms_outbox_forward.rs`, `src/sms/delivery.rs`, `src/sms/retry.rs` | `SmsConfig`; the `Outbox`'s `capacity` (copied at agent start) | "`1..=1024`"; was `OUTBOX_CAPACITY` 32 | Range-checked at build; an out-of-range value fails startup naming the key. Per agent, so per line. RP-MRs do not depend on it: at most `MAX_PARTS_IN_FLIGHT` parts are out at once, and `next_free` never panics |
| `sms_rp_ack_timeout_sec` (config) | `src/config/build.rs:981` (`[vowifi]`, `in_range`), `:1125`–`:1129` (`[volte]`, inherits); `src/config/mod.rs:1075` (serde default), `:1348`, `:1466` | `VowifiConfig`, `VolteConfig` | "`30..=3600`" | Range-checked at build. An out-of-range value fails startup naming the key |
| `[sms].enabled` (new readers) | `git grep -n 'sms\.enabled'`: existing `src/commands/daemon.rs:54`, `src/config/build.rs:674`, `:684`, `src/vowifi/mod.rs:1655`; new `src/ims/agent/mod.rs:1026` (counter read), `:1105` (`SmsIntake`), `:1347`; `src/webui/api.rs:144` (overview), `:212` (route) | `SmsIntake.enabled` (copied at agent start) | `[sms].enabled` doc said "Disable SMS monitoring" | Now covers sending too. Docs updated. The value is read at start, so changing it needs a restart, like every other key |
| `ApduTransport` (new `atomically`, supertrait `AsApduTransport`) | `git grep -n 'impl.*ApduTransport for'`: `src/modules/usim.rs:94` (AtCommander), `src/modules/pcsc_card.rs:288` (`PcscTransport`, overrides with a card transaction), `:327` (`Transaction`), tests `registration_auth.rs:386`, `:612`, `:628`, `pcsc_list.rs:299`, `usim.rs:641`, `:665`, `vowifi/plmn.rs:282` | - | "A modem's `AT+CSIM` is already exclusive" | A default method plus a blanket `AsApduTransport`, so no implementation had to change. Only `PcscTransport` overrides it |
| `Phase::Renewal` / `Phase::Startup` budgets | `src/ims/agent/watchdog.rs:204` (Startup 630 s), `:211` (Renewal 560 s) | - | "keeping their 20% margin"; `derived_renewal_worst_case` | Renewal adds EF_SMSP's SELECT/READ (5 × `DEFAULT_TIMEOUT`), giving a 465 s worst case with the bounded modem port open from main `540d851` (#241). Startup also adds EF_SMSS's SELECT/READ (3 × AT) |

**New error strings vs. classifiers.** `git grep -n 'contains("\|starts_with("' c35afb5 -- src/ims src/webui` outside tests: the only production hit is the `contains("busy")` comment at `ims/agent/mod.rs:3586`, which is about `run_outbound_listener`. No classifier reads an SMS refusal, an RP-Cause name, `sms_disabled` or `wrong_line_agent`. The registration's new warnings (`could not read EF_SMSP …; this line cannot send SMS`) are log-only, and registration goes on.

**Limits and constants.**
- New: `DEFAULT_SMS_OUTBOX_CAPACITY` 32 (`[sms].outbox_capacity`, `1..=1024`; the constant `OUTBOX_CAPACITY` until 2026-11-29), `MAX_PARTS_IN_FLIGHT` 4, `SIP_ANSWER_TIMEOUT` 45 s, `RETRY_INITIAL_BACKOFF` 15 s, `RETRY_MAX_BACKOFF` 300 s, `MAX_SUBMIT_ATTEMPTS` 10, `MAX_CONCAT_PARTS` 255, `MAX_TEXT_CHARS` 40 000 (web UI), `sms_counter::RETRY_INITIAL` 5 s / `RETRY_MAX` 300 s, and `CONNECT_TIMEOUT` 2 s / `REPLY_TIMEOUT` 5 s for the submitter.
- None duplicates an existing limit. `MAX_TEXT_CHARS` sits deliberately above 255 × 153, so the agent's splitter is what refuses an oversized text, with its own wording.

### Storing and delivery (`c754d64`, `0103d82`), grep at `0103d82`

| Changed item | Readers / writers (grep) | Copies at construction | Invariants and comments | Decision |
|---|---|---|---|---|
| Table `sms` → `sms_inbox` | `git grep -ln 'sms_inbox' -- src`: `sms/mod.rs`, `sms/retry.rs`, `store/schema.rs`, `store/sms.rs`, `vowifi/mod.rs`, `webui/queries.rs`; SQL sites per file (`FROM`/`INTO`/`UPDATE` of either table): `store/sms_delivery.rs` 31, `store/schema.rs` 18, `store/sms_outbox.rs` 14, `store/sms.rs` 10, `webui/queries.rs` 4, `sms/delivery.rs` 2, tests `ims/agent/sms_tests.rs` 6. Also `docker/grafana/provisioning/dashboards/gsm-sip-bridge.json` | - | `recent_sms` (`store/schema.rs:66`, redefined at `:347`) | Every site renamed in v7. Tests that seeded `sms` updated (`test_store_sms.rs`, `test_sms_handler.rs`, `test_sms_retry_store.rs`, …) |
| `ControlMessage::SmsSendReport` | `vowifi/control.rs:300` (variant), `:341` (`call_id` `None`); built at `ims/agent/sms_outbox_record.rs:365`; handled at `vowifi/mod.rs:1780`; doc `sms/mod.rs:191` | `OutboxReport` copies the row at finish | Agent B's first-message match lists it (`vowifi/mod.rs:1815`) | Added to Agent B's accepted first messages and its error text |
| `ControlMessage::SmsDeliveryReport` | `vowifi/control.rs:308`, `:342`; built at `ims/agent/sms_outbox_record.rs:335`; handled at `vowifi/mod.rs:1798`; doc `sms/mod.rs:274`, `store/sms_delivery.rs:638` | `DeliveryNotice` copies the row at settle | As above | As above |
| `StoreCommand` (`MarkOutboxSending`, `UpdateOutboxProgress`, `FinishOutboxSms`, `RecordOutboxPartSubmitted`, `RecordOutboxPartAccepted`, `RecordStatusReport`, `UpdateDeliveryNotice`) | Sent from `ims/agent/sms_outbox_record.rs:217`, `:220`, `:228`, `:236`, `:245`, `:293`, `sms/mod.rs:298`; applied at `store/mod.rs:360`, `:365`, `:370`, `:401`, `:413`, `:425`, `:449` | - | One writer thread per process applies them in order | Event order (`Started` → `PartSubmitted` → `PartAccepted` → `Progress` → `Finished`) is the outbox's own; `settle` recounts rows, so order between a report and `Finished` does not matter. `RecordStatusReport` also carries the report's RP-ACK (`ack`, `acks`: `store/mod.rs:127`, `:128`), handed back only after `record_report` succeeds (`hand_back_report_ack`, `store/mod.rs:261`) |
| `forwarding_status` on `sms_outbox` | `webui/assets/app.js:636` (Inbox), `:724`, `:739` (Outbox badge, hidden while `queued`/`sending`), `:745` (delivery badge); `webui/queries.rs:357` | Copied by `OutboxRow` | `pending` means "due when finished" for a sent SMS | The badge reads it with `send_status` (D15) |
| `line_phone` | Set at `ims/agent/sms_outbox_record.rs:116`, `:144` (from `ims/agent/mod.rs:1531`); also sent with `SmsReceived` (`ims/agent/mod.rs:2006`, `:2122`); read by the `Phone` fallback in `sms/retry.rs`, `sms/delivery.rs`, `vowifi/mod.rs`, and stored by `store/sms_outbox.rs`, `store/sms_delivery.rs`, `store/schema.rs`; `volte/sms.rs:1221` only fills `line_phone: None` into an `SmsReceived` literal. `git grep -ln line_phone` also lists files where the name predates this branch for other values: `alerts/mod.rs:66` (`line_phone_map`, the `msisdn` map), `commands/daemon.rs`, `config/mod.rs`, `metrics/ingest.rs`, `modules/pool/mod.rs`, `webui/lines.rs` | Snapshotted at queue time | "configured `msisdn` first" | Deliberate snapshot: the outcome may be posted after the registration is gone (D26) |
| Retry sweep (`claim_for_retry_in`, `abandon_expired_in`) | `sms/retry.rs:318`, `:319`, `:430`, `:431`; `store/sms.rs:190`, `:194`, `:282`, `:286`; `store/sms_outbox.rs:443`, `:462` | - | `retry_eligible` gates `abandoned` | One sweep, both tables (`RetryTable`) |
| RP-ACK to a delivery report (`ReportAck`, `ReportAcks`, D30) | `git grep -nE 'report_acks\|ReportAcks\|ReportAck\b\|send_recorded_report_acks'` outside tests: `store/sms_delivery.rs:202` (`ReportAck`); `store/mod.rs:127`, `:128`, `:264`, `:265`; `ims/agent/sms_outbox_record.rs:38`, `:290`, `:291`; `ims/agent/mod.rs:1116` (created per agent), `:1159`, `:1761` (built from the report's `MESSAGE`), `:1779`, `:2279` (`ReportAcks`), `:2297`/`:2302` (`send_recorded_report_acks`), `:2425` (`DispatchParams`), `:3237` (every pass) | `ReportAck` copies the RP-MR, IP-SM-GW and `Call-ID` from the report's `MESSAGE` | "only once the report is recorded" | The dispatch loop is the only sender; it drains the channel without blocking, and builds each RP-ACK from the registration as it is then. A report that fails to record, or arrives with no store, gets none |
| `[sms]` keys | `request_status_reports`: `config/raw.rs:153`, `:168` (default `false`), `config/build.rs:367`, `config/mod.rs:463`; `status_report_timeout_sec`: `config/raw.rs:154`, `config/build.rs:368`–`:371` (`3_600..=2_592_000`), `config/mod.rs:466`, `:470` (default 604 800) | `Forwarding`/settings snapshots in the agent and the pass | - | Read at start like every key |

### Review fixes (2026-11-29), grep on the working tree before the commit

| Changed item | Readers / writers (grep) | Copies at construction | Invariants and comments | Decision |
|---|---|---|---|---|
| `inbound::RingService` (new `serve_request`) | `grep -rn 'RingService\|serve_request\|RingDispatch\|serve_outside_call' src` outside tests: `src/ims/agent/inbound.rs:245`, `:898` (`handle_invite`, `handle_offerless_invite` take it), `:1350`, `:1369` (trait), `:1525`, `:1560` (`await_offerless_ack`), `:1661` (`await_pbx_answer`); `src/ims/agent/mod.rs:2319`–`:2361` (`RingDispatch`, `serve_outside_call`), `:4032` (built in `handle_inbound_invite`) | `RingDispatch` borrows `DispatchParams` and, through `RingRefresh`, `LoopState.reports` | `HeldMessages` still re-queues responses only; the waits' "ignore" branches now come after `serve_request` | Only `MESSAGE` is served; the `NOTIFY`/`OPTIONS` drop is older than this feature and left as it was |
| `await_offerless_ack` (`session` now `&mut`) | `grep -rn 'await_offerless_ack(' src`: `src/ims/agent/inbound.rs:1034` (production), `:1518` (definition), tests `:2111`, `:2296`, `:2340` | - | - | Needed by `handle_message` |
| `RingRefresh` (trait impl → inherent methods, `reports()`) | `grep -rn 'RingRefresh' src`: `src/ims/agent/registration_refresh.rs:602`–`:628`, `src/ims/agent/mod.rs:2316`, `:2320`, `:2670` (doc), `:4033`; test `registration_tests.rs:1803` | - | `ringing` set and cleared as before (`new`/`Drop`) | Reached only through `RingDispatch` |
| `sms_outbox_parts.sent_at` (schema v9) | `grep -rn 'sms_outbox_parts' src` outside `schema.rs` and tests: inserts at `src/store/sms_delivery.rs:321` (`record_submitted_part`, sets it) and `:345` (`record_accepted_part`, leaves it `NULL`); read at `:398` (`record_report`); the updates at `:447`, `:458`, the reads at `:579`, `:590`, `:698` and the deletes at `:609`, `:647`, `:740` do not touch it | - | `waiting_since` keeps moving; `sent_at` never does | Backfilled from `waiting_since` only where it still is the first send |
| `REPORT_CLOCK_SLACK_SECS` (2 h) | `grep -rn 'SLACK\|SKEW\|CLOCK_' src`: only `src/store/sms_delivery.rs:130` | - | - | No existing clock allowance to reuse. Live TP-SCTS was within seconds of our clock. Only for a first report long after its message settled: a busy line wraps its TP-MR well within 2 h, so repeats are caught by fingerprint |
| `sms_report_fingerprints` (schema v9) | `grep -rn 'sms_report_fingerprints' src` outside tests: `src/store/schema.rs:435`, `:444` (v9 table and index); `src/store/sms_delivery.rs:482` (`is_repeat`, read; called at `:386`), `:503` (`record_fingerprint`, insert in `record_report`'s transaction, called at `:463`), `:746` (`expire`, delete) | - | Kept for `status_report_timeout_sec`, the existing wait, not a new limit | Only final reports, so a final after an interim on the same part is not a repeat |
| `smsEstimate` (web UI) | `grep -n 'smsEstimate\|smsSplit\|gsm7Widths\|ucs2Widths' src/webui/assets/app.js`: `:342`–`:399`, used at `:437` | - | Mirrors `sms_submit::gsm7_chunks`/`ucs2_chunks` | Pinned by `the_part_count_follows_whole_characters` on the Rust side |

New strings: one log line (`a delivery report from before this part was sent is not about it: …`); `grep -rn 'contains("\|starts_with("' src/ims src/store src/sms` finds no classifier that reads it.

**New error strings vs. classifiers.** `INTERRUPTED_ERROR` and the store-refusal reason are shown to people and stored; no `contains(`/`starts_with(` in `src/ims` or `src/sms` reads them.

**Limits and constants.** New: `NOTICE_LEASE_SECS` = `FIRST_ATTEMPT_LEASE_SECS` (120 s, reused, not a new value), `sms::delivery::PASS_INTERVAL` 60 s, `NOTICE_BATCH` 20, `DEFAULT_STATUS_REPORT_TIMEOUT_SEC` 604 800, `recent_sms`'s `LIMIT 200` (as before). The retry interval, max age and lease of the send notification are the received-SMS ones.

**Concurrency.** The agent's store writer and the supervisor's pass are the two writers: `record_report` and each settle in the pass run in `BEGIN IMMEDIATE`; `conclude` writes only `WHERE delivery_status IN ('pending','in_delivery')`; claims (`claimed_until`, `delivery_notice_claimed_until`) keep posts single across Agent B, the daemon's sweep and the pass. The outbox lock is never held across a store write.

### Concurrency and ownership map

- **Outbox.**
  - `Arc<Mutex<Outbox>>`, shared by the status-listener thread (`submit`) and the dispatch loop (`service`, `on_sip_response`, `on_rp_answer`, `on_registration_replaced`).
  - The mutex is held only for bookkeeping and the non-blocking writes of one pass.
  - The dispatch loop is the only one that sends.
  - `drive_outbox` runs only when no message is waiting, held or still queued (`LoopState::drive_queued_timers`, T058), so an RP-ACK that has arrived is handled before a timeout or a resend can act on its part.
- **Status listener.** The existing thread, which also takes `SmsIntake` (line, enabled, outbox). It answers `SendSms` inline and closes the connection.
- **`TpMrWriter`.**
  - One background thread per agent, created only when the counter was asked for. Its state is behind a `Condvar`.
  - The outbox hands it each new number (`note`) and never waits.
  - Each write opens the card the way a registration does: on a modem line it takes `modem_lock` first, and on a reader line it uses a PC/SC transaction.
  - The thread lives as long as the agent.
- **RP-ACKs to delivery reports.** The store writer thread sends each report's `ReportAck` on an unbounded channel once the report is recorded; the dispatch loop drains it every pass (`try_iter`, never waits) and sends the RP-ACKs. The channel is per agent; one left in it when the agent stops is not sent, and the service centre sends that report again.
- **Submitter (daemon).** It runs on `spawn_blocking`. Each request is one TCP connection to the agent's status port, with a 2 s connect and 5 s reply bound. No pooling.

### Where else does this logic run?

- **Receive path.** It now decodes through `sms_codec`, and RP-ACK/RP-ERROR requests go to the outbox instead of being treated as undecodable messages. They are still answered `200 OK`.
- **Every registration** (startup, renewal, rebuild) reads EF_SMSP. Only the line's first reads EF_SMSS.
- **Both transports.** VoWiFi (`ims/agent/mod.rs:416`) and VoLTE (`volte/carrier_agent.rs:234`) build the same `InboundParams` and run the same agent code.
- **Card readers.** EF_SMSP is now read in the same transaction as the USIM select, and EF_SMSS writes run in their own transaction.

### Situations checklist

| Situation | Behaviour |
|---|---|
| Idle line | Parts go on the next dispatch pass. Answers are matched as they arrive |
| In a call | The outbox is driven every pass, as the refresh is. SMS does not touch media |
| Registration renewed | Each attempt uses the new association's headers. Unanswered parts go again at once, and accepted ones keep waiting (FR-015) |
| Agent restart | Unconfirmed messages are lost, as logged at acceptance. The counter continues from EF_SMSS |
| SMS off | No send box, `403` from the route, the agent refuses, and EF_SMSS is not touched |
| Several lines | The card id picks the agent, and the agent checks that it is its own |
| Card unreachable for the counter | Retried 5 s → 5 min, and sends are unaffected |
| Bridge restart mid-send (`c754d64`) | Supervisor fails unfinished rows before agents start; the line's agent or the sweep posts the outcome; delivery settles in the next pass on what was taken (D16, D19) |
| Line removed or moved to another transport | Its unfinished rows are failed at the bridge's start; its outcomes posted by the sweep and the supervisor's pass, which run on every line |
| No webhook | Send notification `skipped` at insert; delivery notification `skipped` in the settling write (D22) |
| `request_status_reports` switched off | New messages ask for nothing; messages sent with it keep matching reports (FR-051) |
| Docs and repo rules | `RELEASE_NOTES.md` bullet under `## Unreleased`; `docs/configuration.md`, `docs/features.md`, `README.md`, `config.toml.example`. Synthetic numbers only (`+919000000000`, `+919000000001`, `+919000000009`) |

## Project Structure

### Documentation (this feature)

```text
specs/166-ims-sms-send/
├── spec.md
├── plan.md              # this file
├── research.md          # decisions D1–D12, with the incidents behind them
├── data-model.md        # outbox, part states, control messages, SIM counter
├── quickstart.md        # tests and the live checks done and still open
├── contracts/
│   └── operator-surface.md   # HTTP route, control messages, config key, log lines
├── checklists/requirements.md
└── tasks.md             # retrospective task list, with deviations
```

### Source Code (repository root)

```text
gsm-sip-bridge/src/
├── config/{mod.rs,raw.rs,build.rs}   # sms_rp_ack_timeout_sec; [sms] outbox_capacity; [sms] request_status_reports, status_report_timeout_sec (0103d82)
├── ims/
│   ├── sms_codec.rs                   # new: GSM 7-bit, UCS-2, UDH, addresses, EF_SMSP decode
│   ├── sms_submit.rs                  # new: split and encode SMS-SUBMIT
│   ├── sms_pdu.rs                     # MO RP-DATA, RP-ACK/RP-ERROR decode, codec moved out
│   ├── session.rs                     # send_sms_submit, register_checked_with
│   ├── mod.rs                         # read_smsc, read_sms_counter, write_sms_counter, RegisteredSession fields
│   ├── sip_client.rs                  # extra_headers on a binary-body request
│   ├── registration_auth.rs           # test literals gain the card's AID
│   └── agent/
│       ├── mod.rs                     # SmsIntake, answer_send_sms, drive_outbox, RP answers, sim_sms_counter
│       ├── sms_outbound.rs            # new: the outbox
│       ├── sms_counter.rs             # new: TpMrWriter
│       ├── sms_tests.rs               # agent-level tests
│       ├── origination.rs             # test session literal gains the new fields
│       └── watchdog.rs                # derived budgets
├── modules/{usim.rs,pcsc_card.rs}     # EF_SMSP/EF_SMSS, atomically
├── volte/carrier_agent.rs             # [volte] timeout
├── vowifi/control.rs                  # SendSms and its answers
└── webui/{api.rs,mod.rs,sms_send.rs,assets/app.js,assets/style.css}
gsm-sip-bridge/tests/{common/mod.rs,test_webui_send_sms.rs}
README.md, RELEASE_NOTES.md, config.toml.example, docs/{configuration.md,features.md}

# c754d64 (storing) and 0103d82 (delivery reports)
gsm-sip-bridge/src/
├── store/
│   ├── schema.rs              # v7 (sms_outbox, sms → sms_inbox, recent_sms), v8 (delivery columns, sms_outbox_parts), v9 (sms_outbox_parts.sent_at, sms_report_fingerprints)
│   ├── sms_outbox.rs          # new: rows, progress, finish, restart failing, send-notification claims
│   ├── sms_delivery.rs        # new (0103d82): part rows, report matching, settle, expire, delivery-notice claims
│   ├── sms.rs                 # RetryTable: retry helpers for both tables
│   └── mod.rs                 # StoreCommands for the outbox and reports
├── ims/
│   ├── sms_pdu.rs             # SMS-STATUS-REPORT decode (0103d82)
│   ├── sms_submit.rs          # TP-SRR (0103d82)
│   └── agent/
│       ├── sms_outbox_record.rs   # new: synchronous insert, events → store, relays to Agent B
│       ├── sms_outbound.rs        # OutboxEvent; per-part TP-MR events (0103d82)
│       └── mod.rs                 # stores before answering; records reports, RP-ACKs them once recorded; line_phone
├── sms/
│   ├── mod.rs                 # Agent B posts the send and delivery outcomes
│   ├── retry.rs               # sweep over both tables; Phone fallback
│   └── delivery.rs            # new (0103d82): the supervisor's 60 s pass
├── alerts/discord.rs          # send and delivery embeds; Category, SMS ID, Status; char-boundary cut
├── supervise/orchestrate.rs   # fail unfinished rows at start; start the delivery pass
├── vowifi/{control.rs,mod.rs} # SmsSendReport, SmsDeliveryReport, SmsReceived.line_phone; Agent B handlers
├── metrics/, commands/sms_status.rs, ims/observability.rs   # direction label, outbound counts
└── webui/{api.rs,queries.rs,assets/app.js,assets/style.css} # SMS Inbox/Outbox, read-time status, badges
gsm-sip-bridge/tests/{test_sms_outbox_forward.rs,test_webui_sms.rs,test_sms_status_metrics.rs,test_config.rs,…}
docs/{configuration.md,features.md,observability.md,operations.md}, config.toml.example, docker/grafana/…/gsm-sip-bridge.json
```

**Structure Decision**: existing single crate. The new modules sit beside the receive-path modules they share code with.

## Complexity Tracking

| Violation | Why needed | Simpler alternative rejected because |
|---|---|---|
| Three commits rather than one per layer (Principle III) | Each was reviewed live and corrected in place at the maintainer's request ("amend, do not add a commit") | Splitting after the fact would produce intermediate commits that were never built or tested on their own |
| Two writers settle a delivery outcome (agent store writer, supervisor pass) | The agent settles on reports at once; only the supervisor runs on every line, including lines no longer running, for timeouts | A single writer would either delay report-settled outcomes (F13) or leave a removed line's messages unsettled |
