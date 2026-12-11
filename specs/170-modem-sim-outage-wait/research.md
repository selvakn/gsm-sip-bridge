# Research: A Modem Line Rides Out a Brief Modem Outage (specs/170)

All facts below were read from the tree on 2026-12-08 (branch `170-modem-sim-outage-wait`, base `09c5077`) and from the live logs of the same day.

## D1. Where the modem line leaves the #233 path

**Finding**: the #233 machinery (`Reauthentication::spawn_retrying`, `LoopState::await_card`, `LoopState::drive_awaiting_card`, `CardCheck`) is line-agnostic. Three `pcsc_reader` gates in `gsm-sip-bridge/src/ims/agent/registration_refresh.rs` keep modem lines out:

| Line | Gate | Modem line today |
|---|---|---|
| ~1314 `begin_challenge` | `if p.reg_cfg.pcsc_reader { spawn_retrying } else { spawn }` | one attempt, `WORK_TIMEOUT` (600 s) |
| ~1356 `drive_challenge`, overdue | `if p.reg_cfg.pcsc_reader { await_card }` | `fall_back_to_full` |
| ~1374 `drive_challenge`, error | `p.reg_cfg.pcsc_reader && e.is_card_unreachable()` | `fall_back_to_full` |

Two further sites test `is_card_unreachable()` but are only reachable through the gates: the retry loop in `registration_auth.rs` (~266) and the check result in `drive_awaiting_card` (~1682).

**Decision**: remove the three gates and switch the five sites to one line-level predicate, `BridgeError::is_sim_out_of_reach()`. On a card-reader line it is true for exactly the errors `is_card_unreachable()` is true for, because a card-reader line's SIM access never produces a modem error (`open_card`'s `pcsc_reader` branch touches no serial port).

**Alternatives**: a `match line kind` at each site (rejected: five copies of one rule); widening `is_card_unreachable()` (rejected: it also drives the renewal-budget exemption, `agent/mod.rs:3151`, and the supervisor's card-reader exit marker, `agent/mod.rs:267` and `vowifi/plmn.rs:146`, both of which must stay card-reader only, FR-003/FR-011).

## D2. Typing "modem out of reach"

**Finding**: the live failure was `BridgeError::Discovery("failed to open serial /dev/ttyUSB0: No such file or directory")`, built at `at_commander.rs:590` from the opener's `String` (`type OpenResult = Result<Box<dyn AtPort>, String>`, `at_commander.rs:130`). The `serialport` 4.10.1 error kind is lost in the `to_string()` of the real opener (`at_commander.rs:485`). In `serialport`:

- `ENOENT` → `ErrorKind::Io(io::ErrorKind::NotFound)` (`posix/error.rs`).
- a `flock` held by another process → `ErrorKind::NoDevice`, "Unable to acquire exclusive lock on serial port" (`posix/flock.rs`); `EBUSY` from `TIOCEXCL` → `ErrorKind::NoDevice` too.

`PortOpenStalled` (#239) and `PortOutOfStep` (#237) are already typed.

**Decision**: the opener keeps the kind. `OpenResult`'s error becomes a small `OpenFailure { kind: Missing | Busy | Other, text }`, built from the `serialport::Error` in the one real opener; `From<&str>`/`From<String>` give `Other`, so the 19 test openers compile unchanged. `open_session_deciding` maps `Missing` → `BridgeError::PortMissing`, `Busy` → `BridgeError::PortBusy`, `Other` → `Discovery` as today. Both new variants render exactly the text the `Discovery` they replace rendered (`discovery error: failed to open serial <port>: <serialport text>`), so every text classifier is unaffected (see plan, Blast Radius).

**Alternatives**: matching the text (rejected: learnings Part 1 "test it by type, never by text", #233); making `Missing` a `PortOutOfStep` (rejected: `open_modem_waiting` deliberately waits out a missing node today and must keep doing so at registration, FR-013).

## D3. "SIM not ready" after the modem comes back

**Finding**: a USB modem re-enumerates its tty nodes before its SIM is initialised; `AT+CIMI` and `AT+CSIM` then answer `+CME ERROR` (10 not inserted, 14 busy), which today become `Discovery("AT+CIMI failed: …")` / `Ims("AT+CSIM failed: …")`. `AT+CSIM failed` is also the supervisor's SIM-fault signal (`supervise/sim_recovery.rs:130`), so its type and text must not change. No such reply was captured on 2026-12-08 (the port came back with an out-of-step channel instead), so this is a precaution for the local check, which is the first thing to touch a returning modem.

**Decision**: the background opener (D4) asks `AT+CPIN?` right after the port is in step. Anything other than `READY`, or an AT-level error reply to it, is `BridgeError::SimNotReady` (text `discovery error: the modem's SIM is not ready: <status>`). `AT+CSIM failed` keeps its type and meaning.

**Alternatives**: typing `+CME ERROR` codes inside `query_imsi` and `csim_within` (rejected: changes shared AT helpers and the supervisor's SIM-fault text path for every caller); not handling it (rejected: the first local check after a re-plug would then fall back to a full registration, defeating US2).

## D4. A background opener for re-authentication

**Finding**: `open_card` (`ims/mod.rs:1280`) opens a modem through `open_modem_waiting(MODEM_OPEN_MAX_WAIT = 30 s)`, which also waits out a *missing* node (its `retryable` is `!is_port_out_of_step()`). On 2026-12-08 that single wait consumed the whole 30 s retry window. `ReauthEnv.open_card` (`registration_refresh.rs:1180`) is used by the challenge retry, the local checks, and, through `ReauthEnv::default()` at `agent/mod.rs:1327`, by the de-registration on stop (`stop.rs:237`).

**Decision**: a new `ims::open_card_for_reauth`:
- card-reader line: exactly `open_card`;
- modem line: one bounded open (`AtCommander::open`, no waiting loop), then `AT+CPIN?` (D3), then the same IMSI/IMEI reads and USIM selection as `open_card`, through a helper both share.

The retry loop (every 2 s for 30 s) and the check backoff (5 s doubling to 60 s) already provide the waiting, and each attempt now ends within one open bound, so a returning modem is seen within one retry interval (FR-006). A lock held by `vowifi-usim-bridge` mid-EAP is retried by the same loop. `ReauthEnv::default()` uses it. The stop path gets `crate::ims::open_card` explicitly, so de-registration keeps today's open behaviour (FR-013).

**Alternatives**: a policy argument on `open_card` (rejected: every caller would have to pass one); keeping the 30 s wait (rejected: FR-006, and one attempt per window).

## D5. Timing

**Finding**: `CardTiming::default()`: window 30 s, interval 2 s, attempt bound 15 s, checks 5 s → 60 s. A healthy modem attempt is open + sync (≤ 7 s bound) plus 6–8 AT commands of ≤ 5 s each; on line 0's agent restart at 14:19:54 on 2026-12-08 the open, IMSI read and USIM selection took about 2.7 s together (`IMS transport ready` 14:19:54.92 → `selected USIM application` 14:19:57.66), well inside the 15 s bound.

**Correction (review)**: the paragraph above counts the open and the selection but not the AKA itself. A modem SIM may take up to `AKA_RESPONSE_BUDGET` (20 s) for AUTHENTICATE and again for GET RESPONSE (#237), each waited for `command_wait` (the budget plus `WORKER_GRACE`) by the AT layer. An attempt that starts near the end of the window has only about 17 s left before `window + attempt_bound`, so a slow but valid answer was thrown away. Decision: once an attempt on a modem line has reached the SIM, the challenge's deadline moves to at least that moment plus `modem_answer_bound` = 2 × `command_wait(AKA_RESPONSE_BUDGET.timeout)` = 44 s. A modem that is absent never reaches that point, so its wait stays `window + attempt_bound`. A card reader keeps the fixed deadline: its SIM answers in well under a second, and its behaviour does not change. Alternative rejected: a larger fixed `attempt_bound` for modem lines, which would hold every stuck attempt, including one stuck before the SIM, that much longer.

**Decision**: reuse `CardTiming` unchanged for both kinds of line (spec Assumptions). An attempt that overruns the bound is abandoned and its `finished_flag` gates the next one, as for a reader.

## D6. The SIM in the returning modem

**Finding**: `RegisteredSession` keeps no IMSI; a modem line without `imsi_override` registers as whatever SIM is in its modem (`open_card` reads `AT+CIMI`). An answer from another SIM produces a wrong RES, which the network rejects, and the existing rejection path falls back to a full registration.

**Decision**: no identity check of the modem's SIM in the local check. The spec's "different SIM" edge case is refined accordingly (recorded in spec Clarifications).

## D7. Wording

**Finding**: the #233 log lines speak of "the SIM" and "the card", never of a reader; `last_refresh: awaiting-card` is what `vowifi-status` prints.

**Decision**: keep every existing message and the `awaiting-card` value. A SIM card is a card on both kinds of line, and changing card-reader wording would only churn tests and operator greps. The retry and waiting lines already carry `error = …`, which names the modem condition.
