# Tasks: A Modem Line Rides Out a Brief Modem Outage During a Challenged Refresh

**Input**: Design documents from `specs/170-modem-sim-outage-wait/` (spec.md, plan.md, research.md D1–D7, data-model.md, contracts/operator-surface.md, quickstart.md)
**Prerequisites**: plan.md with the Blast Radius filled in from grep output

**Tests**: requested. SC-006 asks for a deterministic test of every US1/US2 scenario on a modem line, and TDD is the constitution's default. Write each story's tests first and watch them fail.

**Paths**: the crate root is `gsm-sip-bridge/`, so source is `gsm-sip-bridge/src/...`. On this host, build and test with `-j 2` and 2 test threads (memory: test-build limits).

**Never** put a real IMSI or MSISDN in code, tests or docs. Tests use the synthetic identities already in the rig.

**Rig conventions** (`gsm-sip-bridge/src/ims/agent/registration_tests.rs`, the "#233" section): `reader_rig(opener)`, `challenge_the_refresh`, `drive_until`, `drive_for`, `reader_rig_waiting`, `card_until_flipped`, `set_expiry`. A modem line is the same rig with `rig.cfg.pcsc_reader = false` and an opener that fails with a modem error.

## Format: `[ID] [P?] [Story] Description`

## Phase 1: Setup

- [X] T001 Confirm the branch is `170-modem-sim-outage-wait`, based on `main` (`git merge-base --is-ancestor main HEAD`).

---

## Phase 2: Foundational (blocks US1–US2)

**Purpose**: typed modem failures and the line-level predicate (research D2, data-model). Commit 1.

- [X] T002 [P] Tests first in `gsm-sip-bridge/src/error.rs` `mod tests`:
  - `is_sim_out_of_reach()` is true for `CardUnreachable`, `PortMissing`, `PortBusy`, `PortOpenStalled`, `PortOutOfStep` and `SimNotReady`, and false for `Discovery`, `Ims("AT+CSIM failed: 0")` and `Ims("unexpected +CSIM reply: …")`.
  - `is_card_unreachable()` is false for every new variant.
  - `is_port_out_of_step()` is false for `PortMissing` and `PortBusy`.
  - `PortMissing`/`PortBusy` render `discovery error: <text>`.
- [X] T003 [P] Tests first in `gsm-sip-bridge/src/modules/at_commander.rs` `mod tests`, using the injected-opener seam `open_session_with`:
  - an opener failing with `OpenFailure::missing(…)` yields `PortMissing`, and one failing with `OpenFailure::busy(…)` yields `PortBusy`; both have the same `to_string()` as before (`discovery error: failed to open serial <path>: <text>`);
  - a `&str` error still yields `Discovery`;
  - a unit test maps `serialport::Error` kinds: `Io(NotFound)` → missing, `NoDevice` → busy, `Unknown` → other.
- [X] T004 Add `PortMissing(String)`, `PortBusy(String)` and `SimNotReady(String)`, all `#[error("discovery error: {0}")]`, with doc comments in the style of `PortOutOfStep` (built only by …, recognise by type, classifier texts kept). Add `is_sim_out_of_reach()` in `gsm-sip-bridge/src/error.rs`.
- [X] T005 In `gsm-sip-bridge/src/modules/at_commander.rs`:
  - replace `type OpenResult = Result<…, String>` with `Result<…, OpenFailure>`, where `OpenFailure { kind: OpenFailureKind, text: String }` has `From<&str>` and `From<String>` (`Other`) and `From<serialport::Error>`;
  - the real opener in `open_session` passes the `serialport::Error` through;
  - `open_session_deciding` maps `Missing` → `PortMissing`, `Busy` → `PortBusy` and `Other` → `Discovery`, each with the unchanged `failed to open serial {label}: {text}`;
  - update the `open_session_with` doc.
- [X] T006 Classifier pins in `gsm-sip-bridge/src/ims/session.rs` tests (`map_registration_error`): `PortMissing`, `PortBusy` and `SimNotReady` map exactly as a `Discovery` with the same text does, and `SimNotReady`'s text does not read as auth or timeout.

**Checkpoint**: `make format && make lint && make test` green → commit 1 `fix(ims): type a missing or busy modem port`.

---

## Phase 3: User Story 1 - A brief modem outage during a challenged refresh goes unnoticed (P1) 🎯 MVP

**Goal**: a modem line retries the same challenge while its modem is out of reach and completes the refresh in place.

**Independent Test**: a modem-line rig whose opener fails with `PortMissing` twice and then answers completes the challenged refresh in place with 3 opens, with no full registration.

### Tests for User Story 1 (write first, watch them fail)

- [X] T007 [US1] In `gsm-sip-bridge/src/ims/registration_auth.rs` `mod gated`, add `sim_when(reachable, unreachable: fn() -> BridgeError, replies, delay)`. `card_when` calls it with `scripted::reset_error`. Add `modem_after(failures, error_fn, replies, delay)`.
- [X] T008 [US1] Replace `modem_line_unreachable_error_still_falls_back_at_once` in `gsm-sip-bridge/src/ims/agent/registration_tests.rs`. It pins the behaviour this feature removes; record it under Deviations below. Add `modem_rig(opener)` (= `reader_rig` with `pcsc_reader = false`) and, for a modem line:
  - `modem_line_challenge_survives_a_missing_port` (`PortMissing` ×2, then success, 3 opens, answered in place, a call untouched; US1-1, US1-5);
  - `modem_line_port_out_of_step_is_retried` (`PortOutOfStep` ×2; US1-2);
  - `modem_line_busy_port_and_unready_sim_are_retried` (`PortBusy`, then `SimNotReady`, then success);
  - `modem_line_retry_that_finds_the_sqn_moved_resynchronises` (US1-3);
  - `modem_line_sim_error_is_not_retried` (`6982` → full registration, 1 open; US1-4);
  - `modem_line_csim_failure_is_not_retried` (`Ims("AT+CSIM failed: 0")` from the opener → full registration, 1 open).

### Implementation for User Story 1

- [X] T009 [US1] In `gsm-sip-bridge/src/ims/agent/registration_refresh.rs` `begin_challenge`, always use `Reauthentication::spawn_retrying`. In `drive_challenge`, the error arm becomes `Err(e) if e.is_sim_out_of_reach()`. Update the docs of `drive_challenge` and `begin_challenge`.
- [X] T010 [US1] In `gsm-sip-bridge/src/ims/registration_auth.rs` `spawn_retrying`, the retry condition becomes `e.is_sim_out_of_reach()`. The doc covers the modem case: each attempt reopens the port.

---

## Phase 4: User Story 2 - A longer modem outage keeps the registration (P1)

**Goal**: past the retry window the modem line keeps its registration, checks the modem locally, and refreshes in place when it is back.

**Independent Test**: a modem-line rig whose modem stays out past the window keeps the registration, sends no REGISTER while out, and sends one in-place REGISTER when it is back.

### Tests for User Story 2 (write first, watch them fail)

- [X] T011 [US2] In `gsm-sip-bridge/src/ims/agent/registration_tests.rs`, for a modem line (`modem_rig_waiting`):
  - `modem_line_outage_past_the_window_keeps_the_registration` (US2-1, US2-2: no REGISTER, same association, `awaiting-card`);
  - `modem_line_modem_back_sends_one_in_place_refresh` (US2-3);
  - `modem_line_margin_or_lapse_when_idle_registers_in_full` and `modem_line_margin_during_a_call_keeps_waiting` (US2-4);
  - `modem_line_waiting_ends_on_every_takeover` (US2-5, the same four takeovers as the card-reader test);
  - `modem_line_stuck_attempt_ends_the_challenge_at_its_deadline` (overdue → waiting, not a full registration);
  - `modem_line_check_sim_error_falls_back`.

### Implementation for User Story 2

- [X] T012 [US2] In `gsm-sip-bridge/src/ims/agent/registration_refresh.rs`, the overdue branch of `drive_challenge` always calls `await_card`. `drive_awaiting_card`'s check arm becomes `Some(Err(e)) if e.is_sim_out_of_reach()`. Update the docs of `await_card` and `drive_awaiting_card` ("a card-reader line" → "a line").
- [X] T013 [US2] Tests first, then add `open_card_for_reauth` in `gsm-sip-bridge/src/ims/mod.rs` (research D3, D4):
  - card-reader line: `open_card`;
  - modem line: `AtCommander::open` once, then `AT+CPIN?` (`READY`, or `SimNotReady` for any other status or an AT error reply), then the IMSI/IMEI reads and USIM selection shared with `open_card` through one helper.
  
  Unit-test the helper's CPIN step over `AtCommander::start_for_test` with a scripted stream: `READY` passes; `SIM PIN`, `+CME ERROR: 14` and `+CME ERROR: 10` → `SimNotReady`; a command timeout keeps its own type.
- [X] T014 [US2] Make `ReauthEnv::default().open_card` `open_card_for_reauth` in `gsm-sip-bridge/src/ims/agent/registration_refresh.rs`. In `gsm-sip-bridge/src/ims/agent/mod.rs` the stop path passes `Arc::new(crate::ims::open_card)` explicitly; reword its comment.

**Checkpoint**: format, lint and test green → commit 2 `fix(ims): a modem line keeps its registration while its modem is out of reach`.

---

## Phase 5: User Story 3 - The operator can tell a modem outage from a failed SIM (P3)

- [X] T015 [US3] Check that every log line in `contracts/operator-surface.md` is emitted on the modem path, using the existing log texts (research D7). No new message. `last_refresh` reads `awaiting-card` (covered by T011).

---

## Phase 6: Polish & Cross-Cutting Concerns

- [X] T016 [P] `RELEASE_NOTES.md`: add a `Fixed` entry under the next versioned heading, following `.cursor/rules/release-notes.mdc`.
- [X] T017 Self-review against CLAUDE.md's list and learnings Part 1:
  - re-grep `is_card_unreachable`, `pcsc_reader` (refresh path), `OpenResult` and `failed to open serial`;
  - confirm no `contains(` classifier changed result;
  - confirm the renewal-budget tests (`card_reader_*_budget*`, and the modem budget tests in `agent/mod.rs`) pass unchanged.
- [X] T018 Run `make format`, `make lint` and `make test`.
- [X] T019 Live replay (quickstart.md) after a build from `my-fixes` with this branch merged. Only after it has been run, record the result in `docs/live-verification.md`.

---

## Review follow-up

- [X] T020 A modem back near the end of the retry window could have a valid answer thrown away, because the fixed deadline (`window + attempt_bound`) left its AKA less than the 20 s budget of #237. In `gsm-sip-bridge/src/ims/registration_auth.rs`, an attempt on a modem line that has reached the SIM moves the challenge's deadline to that moment plus `CardTiming::modem_answer_bound` (2 × `at_commander::command_wait(AKA_RESPONSE_BUDGET.timeout)`). Tests:
  - `a_modem_reached_late_in_the_window_gets_its_aka_time`;
  - `only_a_modem_that_was_reached_extends_the_deadline` (a card reader and an absent modem keep the fixed deadline);
  - `the_modem_answer_bound_covers_both_aka_commands_as_the_at_layer_waits`;
  - `modem_line_answer_from_a_modem_back_late_in_the_window_is_used`.

## Dependencies & Execution Order

- T002–T006 (foundational) → US1 (T007–T010) → US2 (T011–T014) → US3 → Polish.
- T002 and T003 can be written in parallel (different files). Everything in `registration_refresh.rs` and `registration_tests.rs` is sequential.

## Implementation Strategy

- MVP = Phase 2 plus US1: short outages ride through.
- US2 is needed for the 2026-12-08 incident itself (an outage of about 90 s, longer than the window), so both P1 stories ship in one PR.

## Deviations

- **T006**: the classifier pins live in `gsm-sip-bridge/src/error.rs` tests (`modem_out_of_reach_reads_as_before_to_every_classifier`), beside the existing `PortOutOfStep` pins, not in `ims/session.rs`. Same assertions; nothing narrowed.
- **T008**: `modem_line_unreachable_error_still_falls_back_at_once` was removed. It pinned the behaviour this feature changes on purpose (a modem line falling back at once on an unreachable SIM).
- **T013**: `open_card_for_reauth`'s modem branch is not driven end to end in a test, because it opens a real serial path. Its parts are tested: the typed open (`at_commander`), and the `AT+CPIN?` check (`ims::tests::a_sim_that_is_not_ready_is_out_of_reach`). The shared body `open_card_with` is `open_card`'s former body moved unchanged; it had no automated test before either, since it needs a modem. The live replay (T019) covers the whole.
- **T019**: run on 2026-12-09 at the 10:32 challenged refresh, with the modem and the card reader detached for about 3 min 54 s. The result is recorded in `specs/170-modem-sim-outage-wait/live-verification.md`, the repository's place for per-feature live checks, because `docs/live-verification.md` does not exist. Step 5 of the replay (`vowifi-status` showing `awaiting-card`) was not read live.
