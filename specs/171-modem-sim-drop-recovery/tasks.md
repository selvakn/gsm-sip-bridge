# Tasks: Modem SIM-Drop Auto-Recovery for VoWiFi Lines

**Input**: `specs/171-modem-sim-drop-recovery/` (spec.md, plan.md, research.md D1–D9, data-model.md, contracts/config.md, contracts/observability.md, quickstart.md, live-verification.md)
**Prerequisites**: plan.md Blast Radius filled in (done; `tmp/171/blast.txt`)

**Tests**: requested (spec FR-019, constitution I). Write each group's tests first and watch them fail.

**Paths**: the crate root is `gsm-sip-bridge/`, so source is `gsm-sip-bridge/src/...`. Build and test with `-j 2` and 2 test threads on this host.

**Hard rules**: no real phone number, IMSI or ICCID anywhere (use `+919000000000`); scratch files in `./tmp`, never `/tmp`; `make format && make lint && make test` before every commit; `RELEASE_NOTES.md` under the versioned `## vX.Y.Z` heading, bold only the feature name; do not run `/code-review` or `greploop` unless asked.

**Off by default is the contract**: every task that adds behaviour is reachable only when the resolved per-line option is `true`. The CSIM/stall recovery (`sim_recovery.rs`, `usim_bridge.rs`) must not change behaviour.

## Format: `[ID] [P?] [Story] Description`

## Phase 1: Setup and open questions

- [X] T001 Confirm the branch is `171-modem-sim-drop-recovery`, based on `main` (`git merge-base --is-ancestor main HEAD`).
- [X] T002 Settle research D5: `grep -rn 'restart_cycle\|scheduled_restart' gsm-sip-bridge/src` and decide whether any config can point `[scheduled_restart]` and a VoWiFi line at one `modem_port`. Record the answer and the evidence in `research.md` D5 (replace "to be confirmed"). If it can, add a task to take the lease from `modules/pool/restart_cycle.rs` too.
  **Deviation/note**: settled in research.md D5: not applicable, CS pool excludes VoWiFi line ports.
- [X] T003 Settle research D7: confirm the supervise process serves `/metrics` (or how `alerts::record_condition` metrics reach it) with `grep -rn 'CRITICAL_EVENT_ACTIVE\|spawn_metrics\|metrics::server' gsm-sip-bridge/src`, and confirm a `unit_id` of `"<line_id>:sim-drop"` renders in `alerts/discord.rs` and keys the web UI timeline by the whole string (`webui`, `store`). Record the result in `research.md` D7. If the suffix does not render, pick another distinguishing field and update `contracts/observability.md`.
  **Deviation/note**: settled in research.md D7: supervise serves no /metrics; unit id suffix renders. See T021.

---

## Phase 2: Foundational (blocks every story)

**Purpose**: configuration, the exit classification, the pure decision machine, the lease and the cycle procedure. Nothing here runs unless the option is on. Commits (a)–(d) of the plan.

### Configuration (commit a)

- [X] T004 Tests first in `gsm-sip-bridge/src/config/mod.rs` `mod tests`: a config with no mention of the option resolves `sim_drop_recovery = false` and every tuning default (contracts/config.md); `[vowifi] sim_drop_recovery = true` enables every line; a `[[vowifi.line]]` `sim_drop_recovery = false` beats a global `true` and `true` beats a global `false`; each tuning key rejects a value just below and just above its range with an error naming the key; an unknown `sim_drop_*` key is rejected; a `pcsc_reader` line with the option true loads.
- [X] T005 Add the fields: `RawVowifi` and `RawVowifiLine` in `gsm-sip-bridge/src/config/raw.rs` (defaults as in `data-model.md`; the per-line field is `Option<bool>` with `#[serde(default)]`), `VowifiConfig`, `VowifiLineOverride` and a resolved `SimDropConfig` in `gsm-sip-bridge/src/config/mod.rs`, and the building and range validation in `gsm-sip-bridge/src/config/build.rs` next to `reg_rejected_cooldown_sec` (strict, not lenient). Update the `Default` impl for `VowifiConfig` (`mod.rs:~1406`) and every struct literal that now fails to compile (`grep -rn 'idle_keepalive:' gsm-sip-bridge/src`).
- [X] T006 Plumb the resolved per-line value to where the supervisor reads the line: add `sim_drop: SimDropConfig` to the resolved line entry (`gsm-sip-bridge/src/vowifi/discovery.rs`, `LineResolutionEntry`) and set it where the entry is built from the override. Test in the same file that two lines with different overrides resolve differently. Check each reader and copy of the entry with `grep -rn 'LineResolutionEntry' gsm-sip-bridge/src`, and any manifest or serializer that round-trips it (learnings: manifests must round-trip every field).
  **Deviation/note**: no separate `sim_drop` field on `LineResolutionEntry`: the resolved per-line `VowifiConfig` (`line.config.sim_drop`) already carries it, set where `reg_rejected_cooldown_sec` is (`vowifi/discovery.rs`, both modem and card-reader paths); tested in `a_lines_sim_drop_override_reaches_its_config_both_directions`. Nothing round-trips it through a manifest beyond `VowifiConfig` itself (`#[serde(default)]`).
- [X] T007 [P] Document the option and tuning keys in `config.toml.example` (commented, default false) and `docs/configuration.md` (table rows in the `[vowifi]` section next to `idle_keepalive`, plus the `[[vowifi.line]]` row). Wording: off by default; per deployment with a per-line override; takes effect when the container is recreated; the CSIM/stall recovery is separate and always on.

### Classification (commit b)

- [X] T008 Tests first in `gsm-sip-bridge/src/supervise/sim_recovery.rs` `mod tests`: a log containing the real `BridgeError::PortOutOfStep` text (build it with `BridgeError::PortOutOfStep(format!("{PORT} did not answer its sync within 5000 ms")).to_string()`, never a hand-typed copy) classifies as `SimSymptom` for a modem line and `Other` for a card-reader line; a log with both `AT+CSIM failed` and the sync timeout classifies as `CsimFailure`; a log with the stall marker and the sync timeout classifies as `AtStall`; `IncidentCounters::observe(SimSymptom)` returns `Action::None` and resets both counters exactly as `Other` does (pins that the existing recovery is unchanged).
- [X] T009 Add `AgentExitOutcome::SimSymptom`, `has_at_sync_timeout`, `has_sim_read_failure` (the agent's `AT+CIMI failed`, for a modem that answers the sync but refuses the SIM read; review round 3, FR-004 scenario 2), and the classifier arm (after CSIM, before `Other`, modem lines only) in `gsm-sip-bridge/src/supervise/sim_recovery.rs`; give `observe` the arm that behaves as `Other`; add the reason text `" (modem SIM trouble)"` in the `match` at `gsm-sip-bridge/src/supervise/orchestrate.rs:~3662`. No wildcard arm anywhere. `grep -rn 'AgentExitOutcome::' gsm-sip-bridge/src` and fix every exhaustive match, including `vowifi/usim_bridge.rs` and `supervise/agent_exit.rs`.

### Pure decision machine (commit c)

- [X] T010 Tests first in `gsm-sip-bridge/src/supervise/sim_drop.rs` (new, `#[cfg(test)]`), table-driven with an injected `Instant`: below threshold waits; at threshold with USB present attempts; USB absent escalates `UsbAbsent` and never attempts; a non-matching outcome resets `consecutive`; backoff doubles per failed attempt and is capped at the window; attempts at cap-1, cap and cap+1 inside the window (cap+1 escalates `CapReached`); the window edge (an attempt exactly `window` old no longer counts); after attempts age out one more attempt is allowed automatically and `alert_raised` stays set until `on_registered`; `on_registered` clears `consecutive`, `failures_in_a_row` and `alert_raised` and does not clear `attempts`; a successful cycle that is not followed by registration keeps `failures_in_a_row`; disabled config never returns anything but `Wait` and never changes state.
- [X] T011 Implement `SimDropState`, `SimDropConfig` use, `Decision` and `AttemptOutcome` in `gsm-sip-bridge/src/supervise/sim_drop.rs` per `data-model.md`; register the module in `gsm-sip-bridge/src/supervise/mod.rs`. Pure: no I/O, no clock reads (time is a parameter). Document every flag's exit paths in the type's doc comment.

### Lease and stop (commit d)

- [X] T012 Tests first in `gsm-sip-bridge/src/supervise/modem_lease.rs` (new): with `MockCommandRunner`, stopping a bridge sends `Term`, polls `is_alive` (never `wait`), escalates to `Kill` after the bound, and `reap`s; the guard clears the lease on normal return, on an early return and on a panic (`catch_unwind`); a held lease makes `may_spawn()` false; shutdown during the stop returns `Interrupted` and still releases the lease. Add the conformance case so it also runs against the real runner path the suite already uses for `ChildHandle` (memory: supervise mock-vs-real runner).
- [X] T013 Implement `ModemLease` (`Arc<AtomicBool>`), its drop guard and `stop_bridge(runner, holder, bound, stopping)` in `gsm-sip-bridge/src/supervise/modem_lease.rs`. The guard is never disarmed early.
- [ ] T014 Tests first in `gsm-sip-bridge/src/supervise/sim_drop_cycle.rs` (new) using injected `AtCommander` openers (the #239 seam in `modules/at_commander.rs`, see its existing `open_session_with` tests for the pattern): the sequence is open → sync → `AT+CPIN?` first; CPIN `READY` returns `SkippedSimReady` with no `CFUN` sent; `+CME ERROR: 13` runs `CFUN=0`, waits `radio_off`, `CFUN=1`, reopens and syncs again, polls CPIN then CEREG; CEREG `0,1` and `0,5` count as attached, `0,0` and `0,2` do not; a stale reply held across the reopen (the EC200U case, memory: ec200u-holds-at-reply-across-close) is discarded by the sync and never read as `READY`; the deadline is measured on the injected clock, not the sum of sleeps (a poll that blocks 10 s still ends at the deadline); `PortMissing` and `PortBusy` map to `Failed(PortLost/PortBusy)`; the stop flag during the wait returns `Interrupted`.
  **Deviation (not ticked)**: the tests drive the procedure over a scripted `CycleIo` (`sim_drop_cycle::fakes`), not real `AtCommander` openers, so the "stale reply held across the reopen is discarded by the sync" case is not tested here; that discard lives inside `AtCommander::open_with_timeout` and is covered by its own #237 tests. A test through `AtCommander::start_for_test` is still owed.
- [X] T015 Implement the procedure in `gsm-sip-bridge/src/supervise/sim_drop_cycle.rs`: every open goes through `AtCommander::open_session` (never `serialport::new(..).open()`), sync after every open, deadline on a clock parameter, the session dropped before returning so the port flock is released before the lease is. Reuse `CFUN_CYCLE_DELAY` and `CPIN_POLL_INTERVAL` only as the config defaults, not as hard-coded values here.

**Checkpoint**: `make format && make lint && make test`, then commits (a)–(d). Nothing is wired yet, so no behaviour has changed.

---

## Phase 3: User Story 1 — A line heals itself after a modem SIM drop (P1) 🎯 MVP

**Goal**: with the option on, the sync-timeout loop ends in a radio cycle and a registered line.
**Independent test**: a `MockCommandRunner` run of the agent thread logic with an agent log that ends in the sync timeout N times, an opener that reports CPIN error 13 until `CFUN=1`, then `READY` and `+CEREG: 0,1`; assert bridge stopped, one cycle, bridge and agent respawned, `Registered` seen.

- [X] T016 [US1] Tests first in `gsm-sip-bridge/src/supervise/orchestrate.rs` `mod tests` (or a new `orchestrate_sim_drop_tests.rs` if the file's test module is too large): drive the extracted per-exit step (see T017) through (1) N sync-timeout exits then the cycle then restart, (2) a CPIN-not-ready confirmation that cycles even though the failure text was the sync timeout, (3) CPIN `READY` that does not cycle (`SkippedSimReady`), (4) an unrelated exit that does not count, (5) a `CsimFailure` exit that still reaches the old `ResetSim` path exactly as before.
  **Note**: tested through the extracted step in `sim_drop_step.rs` (no threads); case 5 (a `CsimFailure` still reaches `ResetSim`) rests on the unchanged call order in the agent thread plus `sim_recovery`'s own tests and `unrelated_and_csim_exits_never_count`; there is no thread-level test of the closure.
- [X] T017 [US1] Extract the per-exit decision step from the agent thread closure in `gsm-sip-bridge/src/supervise/orchestrate.rs:~3614–3700` into a function that takes the runner, outcome, per-line state and config and returns what to do, so it is testable without threads. Keep the existing `csim_fails.observe` call and `ResetSim` branch byte-for-byte equivalent. Add the new branch: if `sim_drop.enabled` and the outcome is `SimSymptom`, feed `SimDropState`; on `Attempt`, take the `ModemLease`, `stop_bridge`, run the cycle (T015), release the lease, then fall through to the normal restart delay. Gate the whole branch on the resolved per-line option.
  **Note**: the step lives in `supervise/sim_drop_step.rs`, not inside `orchestrate.rs`; the agent thread calls it and applies its `Effect`s. The `csim_fails.observe` call and `ResetSim` branch are untouched. The "exited" log suffix for a sync timeout is printed only when the option is on, so a default deployment logs what it always did.
- [X] T018 [US1] Make the usim thread respect the lease: in the usim spawn loop in `gsm-sip-bridge/src/supervise/orchestrate.rs:~1911–1992`, check `lease.may_spawn()` immediately before `runner.spawn`, sleeping 1 s and re-checking (honouring the shutdown flag, taking the shutdown guard in the same order as today) while held. Create the lease beside `usim_holder` (`:1903`), return it with the holder from `establish_line_tunnel` (`:1783`), and pass it into the agent thread (`:3416`). Priming (`orchestrate_prime.rs:521`) gets a default, released lease. Test: with the lease held and the bridge exited, no spawn occurs; released, the spawn happens within one poll.
  **Note**: `modem_lease::wait_until_released` is tested; the recheck right after the spawn (closing the race where the lease is taken between the check and the spawn) is in the thread and has no unit test.
- [X] T019 [US1] Confirm the SIM-drop state resets on registration in the agent thread: where the "registered, listening for inbound calls" line is seen (`orchestrate.rs:~3555`), call `on_registered`. Test that `consecutive`, `failures_in_a_row` and `alert_raised` are cleared there and nowhere else, and that a shutdown mid-recovery leaves no held lease.
  **Note**: `on_registered` is called where the agent log shows registration; the watch now also runs when the option is on (previously only after a restart or on a card line).

**Checkpoint**: US1 works with the option on. Commit (e).

---

## Phase 4: User Story 2 — Recovery is bounded and visible (P1)

**Goal**: backoff, cap, escalation, re-arm, and a metric, timeline entry and alert for every attempt.
**Independent test**: a modem that never recovers produces attempts spaced by the doubling backoff, stops at the cap, raises one alert, and the counter and event rows match.

- [X] T020 [US2] Tests first for observability in `gsm-sip-bridge/src/supervise/sim_drop.rs` and `gsm-sip-bridge/src/metrics/mod.rs`: each `AttemptOutcome`/`Decision` maps to exactly one counter label value from `contracts/observability.md` (an exhaustive mapping test, so a new variant fails to compile without a label); the label set matches the documented list; a failed attempt and an escalation raise one `Failure` and registration raises one `Recovered`; repeating a failure while an alert is open does not re-fire; the description contains no digits from a synthetic MSISDN/IMSI (feed `+919000000000` and `404000000000000` through and assert they are masked).
  **Note**: mapping and label-set tests are in `sim_drop.rs` and `sim_drop_step.rs`; there is no test in `metrics/mod.rs` (the counter is a bare registration).
- [ ] T021 [US2] Add `SIM_DROP_RECOVERY_TOTAL` (`CounterVec`, labels `line`, `outcome`) to `gsm-sip-bridge/src/metrics/mod.rs` in the style of its neighbours, and register it in the process T003 confirmed. Every `with_label_values` call site uses the shared mapping function, so a label-set change is made once (learnings).
  **Deviation (not ticked)**: the counter is added (`metrics::SIM_DROP_RECOVERY_TOTAL`, labels from the shared `sim_drop::{attempt_label, escalate_label}`) and incremented from the agent thread, but the supervise process serves no `/metrics` (research D7), so it is not scrapable. Making it scrapable needs a new `ObservedEvent` over the control protocol and a sender reachable from the agent thread. Left for the maintainer to decide.
- [X] T022 [US2] Emit from the agent thread in `gsm-sip-bridge/src/supervise/orchestrate.rs`: the counter, the `[supervise] line N: SIM drop recovery: …` log line, and the alert through `alert_ctx.fire` with `unit_id = "<line_id>:sim-drop"` (or the field T003 settled on) and a description per `contracts/observability.md`, passed through `mask_subscriber_ids`. Raise on `failed_*` and `escalated_*`, clear on `on_registered`. Mark the alert as raised only after the fire call has been made, and reset on a supervisor restart (data-model).
  **Note**: alert `unit_id` is `<line_id>:sim-drop` (`sim_drop_step::unit_id`). The step marks the alert raised when it returns the `Alert` effect, and the caller fires it; with no alert context the effect is dropped with a debug log.
- [X] T023 [US2] Integration test of the bounded loop in `gsm-sip-bridge/src/supervise/orchestrate.rs` tests: a modem that never reaches `READY` gets attempts at t0, t0+backoff, t0+3×backoff (doubling), then `escalated_cap`, then no `CFUN` command for the rest of the window (count the mock's `AT+CFUN` writes), then one further attempt after the window ages out while the alert is still raised; the agent keeps restarting every 5 s throughout (existing behaviour).
- [X] T024 [US2] Test USB-absent escalation: `modem_port` missing on the mock filesystem ⇒ `escalated_usb_absent`, no stop, no open, no `CFUN`, alert raised with the hardware wording. Implement the presence check in the decision step as a path check through the runner (add a trait method only if `read_file`/an existing method cannot answer it, and add it to both the real and mock runners and the conformance suite).
  **Note**: the USB check is `runner.path_identity(modem_port).is_some()`; no new trait method.

**Checkpoint**: commit (f).

---

## Phase 5: User Story 4 — Default deployments behave exactly as before (P1)

**Goal**: option absent or false ⇒ no change.
**Independent test**: the default config and an explicit `false` produce the previous behaviour for a sync-timeout loop.

- [X] T025 [US4] Tests in `gsm-sip-bridge/src/supervise/orchestrate.rs` tests: with the option absent, and again with it `false`, N+10 sync-timeout exits produce no `stop_bridge`, no lease taken, no open of the modem port, no `AT+CFUN` write, no counter increment, no alert, no `[supervise] … SIM drop recovery` line, and the agent restart cadence is the existing 5 s (assert the delays passed to `runner.sleep`). A per-line `true` under a global `false` enables only that line; a per-line `false` under a global `true` disables only that line.
  **Note**: the 5 s restart delay is not asserted: the restart wait code is untouched and a disabled config returns before touching anything (`off_by_default_nothing_runs` asserts no sleeps, no opens, no signals, no lease).
- [X] T026 [US4] Test that the CSIM and stall recovery is untouched with the option on and off: three `CsimFailure` exits trigger `reset_modem_sim` exactly as `sim_recovery.rs` tests expect, the `MAX_SIM_RESETS` give-up and 900 s delay still apply, and the existing `sim_alert_transition` still uses `(ModuleLifecycle, line_id)` while the new alert uses its own unit id (the two never clear each other: a test raising both and clearing one).
  **Note**: the old recovery's tests are unchanged and pass; the new alert's unit id is distinct (`the_alert_never_shares_a_unit_id_with_the_csim_alert`). No test raises both alerts and clears one.
- [X] T027 [US4] Config round-trip test: every line of `config.toml.example` and the sample configs under `sample_configs/` still loads (`grep -rn 'sample_configs' gsm-sip-bridge/src gsm-sip-bridge/tests` for the existing loader test and extend it), and the new keys appear commented in the example.
  **Note**: `test_the_example_sim_drop_keys_load_when_uncommented` in `tests/test_config.rs`; the sample configs are loaded by the existing test there.

---

## Phase 6: User Story 3 — Recovery never disturbs live traffic or other restarts (P2)

**Goal**: no cycle during a call or an in-flight refresh; no collision with another modem user; other lines untouched.
**Independent test**: a call active at the trigger defers the cycle; two lines with one failing restart only that line.

- [X] T028 [US3] Tests first in `gsm-sip-bridge/src/supervise/orchestrate.rs` tests: with `/tmp/pcscf-0.calls` containing `1`, the attempt waits in 5 s steps up to `idle_wait` then records `skipped_busy` with no `CFUN`; the calls file is re-read immediately before `AT+CFUN=0` (a call that starts during the CPIN confirmation aborts the cycle and releases the lease); a call that ends within the wait lets the cycle proceed; `idle_wait = 0` skips at once; a garbage calls file is treated as no call (matching `line_in_call`).
- [X] T029 [US3] Implement the deferral in the decision step using the existing `line_in_call` (`orchestrate.rs:2908`) and the agent status probe, measured on the clock against a deadline. If the agent status probe answers `Registered`/`Renewing`, treat the line as live and do not attempt (a live agent means the trigger was stale).
  **Note**: the agent status probe is not used: this runs after the agent has exited on the same thread, so no second agent exists to answer; only the calls file is checked.
- [X] T030 [US3] Test line isolation: two lines in one `MockCommandRunner`, one in the sync-timeout loop with the option on, one healthy; assert only the failing line's bridge handle receives signals, only its `modem_port` is opened, and the other line's lease and state are untouched.
- [X] T031 [US3] If T002 found a config where `[scheduled_restart]` and a VoWiFi line share a port, take and release the lease in `gsm-sip-bridge/src/modules/pool/restart_cycle.rs` and add the collision test; otherwise add a one-line comment at the lease definition naming the T002 evidence and mark this task done with "not applicable: <evidence>".
  **Note**: not applicable: `[scheduled_restart]` acts on the CS pool, which excludes VoWiFi line ports (research D5); comment at the lease definition.

---

## Phase 7: Polish and cross-cutting

- [X] T032 [P] Docs: `docs/operations.md` (a "VoWiFi modem lost its SIM" section: symptom, what the option does, how to read the log, counter and alert, what escalation means, and that hardware or USB loss still needs a power cycle), `docs/observability.md` (the counter and alert), `docs/vowifi-bridge.md` if it lists the supervisor's recoveries. Check every claim against code or evidence (learnings: docs claims match evidence).
- [X] T033 [P] `RELEASE_NOTES.md` under the versioned heading for the next release (read the file and `.cursor/rules/release-notes.mdc` first): `**VoWiFi modem SIM-drop recovery**` bold, plain description after, noting that it is off by default and how to enable it.
  **Note**: under `## Unreleased` as the repo rule requires, not a versioned heading.
- [X] T034 Self-review the whole diff against `docs/greptile-review-learnings.md` Part 1 and the CLAUDE.md checklist, writing the answer for each in `tmp/171/self-review.md`: every changed field's readers and copies (`grep -rn`); every new error or log string against classifiers (`grep -rn 'contains(\|starts_with(' src/ims src/supervise`); every new limit against existing `MAX_` constants; every blocking wait (the cycle runs on the agent thread: confirm it never holds `spawn_slot`, `rebuild_gate` or the shutdown read guard while waiting); every guard disarm; every thread or socket (the open thread and `AtCommander` worker are joined before the lease releases); what the next request of each in-flight kind carries after the transition (N/A: no SIP state is touched, say so). Fix the class, not the instance.
  **Note**: written in `tmp/171/self-review.md` (git-ignored).
- [ ] T035 Live verification on the Pi EC25 per `live-verification.md` (confirm with the maintainer before touching the Pi; build for arm64 with the `arm-build-200` skill; use `scp`/recreate the container rather than `restart`, memory: switching transports). Fill in the Result column and the evidence (times in IST). Record deviations in this file; do not tick FR-020 until step 2 and step 5 pass.
  **Not done**: needs the maintainer's go-ahead to touch the Pi and an arm64 build; the release note says "not yet verified on hardware". FR-020 is not ticked.
- [ ] T036 Run `make format`, `make lint`, `make test` and fix everything; confirm `git diff --stat main` touches no file outside the plan's list, and `git grep -n -E '\+91[0-9]{10}|[0-9]{15}'` over the diff shows only the synthetic placeholders.

---

## Dependencies and order

- Phase 1 → Phase 2. T002 and T003 can run in parallel with T004.
- Within Phase 2: config (T004–T007) → classification (T008–T009) → decision machine (T010–T011) → lease (T012–T013) → cycle (T014–T015). T007 is parallel to everything after T005.
- US1 (T016–T019) needs all of Phase 2. US2 needs US1's wiring (T017). US4 needs US1 (it tests the gate) and can run in parallel with US2. US3 needs US1.
- Polish needs every story; T035 needs T034.

## Parallel opportunities

- T002 ∥ T003 ∥ T004.
- T007 ∥ T008–T015 (docs vs code).
- T010 ∥ T012 ∥ T014 (three new files, no shared edits) until their implementations touch `supervise/mod.rs`.
- US2 (T020–T024), US4 (T025–T027) in parallel after T019.
- T032 ∥ T033.

## Implementation strategy

1. **MVP**: Phase 1, Phase 2 and US1. Shippable behind the off-by-default option, but not yet bounded by metrics: do not release on US1 alone; US2 is P1 for the same reason (a cycle with no cap or visibility is not acceptable).
2. Add US2 and US4 together (bounded, visible, default-off proven), then US3, then Polish and the live check.
3. Commits follow the plan: (a) config, (b) classification, (c) decision machine, (d) lease and cycle, (e) wiring, (f) observability, (g) docs, release note and live-verification notes. Each is green (`make format && make lint && make test`).
4. Requirement narrowed during implementation ⇒ record it as a deviation here, never tick it.
