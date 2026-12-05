# Tasks: A DID per VoWiFi/VoLTE Line

**Input**: `specs/168-line-did/` (spec.md, plan.md with Blast Radius, research.md D1–D9, data-model.md, contracts/pbx-interface.md, quickstart.md)

**Tests**: requested (constitution I). Each story has unit tests on the pure rules and round-trip tests on every serializer the DID crosses.

**Paths**: source is under `gsm-sip-bridge/src/...` and `pjsua-safe/src/...`; docs are at the repo root.

No mocks. **Never** put a real IMSI, IMEI or MSISDN in code, tests or docs: use `+91900000000x` or short values such as `901`.

**Commits** (each green under `make format`, `make lint`, `make test`):

1. `feat(ims): a DID per VoWiFi/VoLTE line, for inbound routing and dial-out line choice` (`1194727`). It was amended twice: with T018, and then with this directory, the `CLAUDE.md` and `.specify/feature.json` pointers and the release note's live-verification sentence.

## Phase 1: Foundational: the DID reaches the SIP side (blocks US1–US4)

**Purpose**: FR-001, FR-002, FR-012. A configured `did` arrives in `RuntimeLine.did` on both transports and survives an agent restart.

- [X] T001 Add `did: Option<String>` to `RawVowifiLine` and `RawVolteLine` (`config/raw.rs`) and to `VowifiLineOverride` and `VolteLineOverride` (`config/mod.rs`, `#[serde(default)]` on the VoWiFi one).
- [X] T002 Add `line_did(did, key)` in `config/build.rs`: optional `+`, then 1..=32 digits through the existing `digits()` helper, with the key in the error. Use it for `vowifi.line.did` and `volte.line.did`. Test `a_line_did_parses_and_must_be_digits`: accepts `+919000000001` on a VoWiFi line and `919000000002` on a VoLTE line; refuses `line1`, `+`, `""` and `91900*0001` with the key named.
- [X] T003 VoWiFi: `ResolvedLine.did`, set in `resolve_one_line` from the matched override (by `modem_serial` or `modem_port`) and in `resolve_one_pcsc_line`. `LineResolutionEntry.did` (`#[serde(default)]`), filled in `From<&ResolvedLine>`. `RuntimeLine.did`, filled in `runtime_lines_from_resolution`. Tests: extend `a_configured_lines_msisdn_reaches_the_resolution_entry` with a DID and a JSON round-trip; add `runtime_lines_carry_the_configured_did`.
- [X] T004 VoLTE: `ResolvedVolteLine.did`, `VolteLineManifestEntry.did: String` (`#[serde(default)]`, empty for none), written by `write_manifest`; `BridgeLine.did`, mapped to `RuntimeLine.did` by `to_runtime_line` (empty → `None`); both manifest readers in `commands/volte.rs`. The diagnostic single-line path sets `None`, with a comment. Tests: extend `override_fixes_cid_pcscf_and_iface_for_the_matched_modem` and `manifest_round_trips_through_json`.
- [X] T005 Add `did: None` / `did: String::new()` to every other struct literal the compiler names (plan Blast Radius, "Copies at construction").

**Checkpoint**: the DID is in `RuntimeLine`; nothing uses it yet.

## Phase 2: User Story 1: the PBX can tell which line an inbound call came in on (P1) 🎯 MVP

**Goal**: FR-003–FR-005. **Independent test**: two lines with different DIDs, a call on each, the Request-URI user checked.

- [X] T006 [US1] Add `line_did: &'a str` to `CallTarget::Pbx` (`sip/target.rs`) and put it first in `uri_for`: line DID → `sip_destination` → line number → caller; the leading `+` is removed as before.
- [X] T007 [US1] Test `a_line_did_wins_over_every_other_destination`, plus the `pbx_did(line_did, sip_destination, line_number)` helper; existing `CallTarget` tests keep passing with `line_did: ""` (FR-004).
- [X] T008 [US1] Thread the DID from `run_telephony_side` through `run_line_listener`, `handle_connection` and `bridge_call` into `telephony_dest_uri` (`vowifi/mod.rs`).
- [X] T009 [US1] Circuit-switched `compute_destination_uri` (`sip/mod.rs`) passes `line_did: ""`, with a comment (FR-013).

**Checkpoint**: MVP. Inbound calls reach the PBX on the line's DID.

## Phase 3: User Story 2: the PBX can choose the line of a dial-out (P1)

**Goal**: FR-006, FR-007, FR-010, FR-014.

- [X] T010 [US2] `pjsua_safe::Call::remote_identity()`: the user part of `pjsua_call_info.remote_info`. Share the URI-user extraction with `request_destination()` in one private `info_uri_user(field)` (`pjsua-safe/src/call.rs`).
- [X] T011 [US2] `lines_for_caller(lines, caller_id) -> (Vec<&RuntimeLine>, bool)` in `vowifi/mod.rs`: exact match with a leading `+` ignored on both sides; no match → every line, `false`.
- [X] T012 [US2] In `serve_dial_out`, read the caller ID, narrow the candidates with `lines_for_caller`, log at `info` when `by_did`, and run the unchanged `choose_and_place` over the candidates.
- [X] T013 [US2] Tests: `a_caller_id_matching_a_did_picks_only_the_lines_with_it` (several lines sharing a DID kept in order; `+` on either side), `an_unknown_or_missing_caller_id_keeps_every_line` (unknown, `anonymous`, none), `a_did_is_not_matched_by_part_of_a_caller_id` (prefix and suffix).

## Phase 4: User Story 3: fall back to another trunk when the chosen lines are busy (P2)

**Goal**: FR-008, FR-009.

- [X] T014 [US3] `all_lines_busy_status(by_did) -> u32`: `503` for lines chosen by DID, `486` otherwise. Use it in the `AllBusy` arm. Make the log lines in `AllBusy` and `NoIdleLine` say when the lines were chosen by DID. `NoIdleLine` stays `503`. Call waiting's second slot is still tried first, because `choose_and_place` is unchanged.
- [X] T015 [US3] Test `busy_lines_chosen_by_did_answer_503`. Update `RefusedAllLinesBusy`'s doc comment (`control/protocol.rs`) and `docs/observability.md`.

## Phase 5: User Story 4: the operator can see each line's DID (P3)

**Goal**: FR-011.

- [X] T016 [US4] Add `AgentDetails.did` (`control/protocol.rs`, omitted when `None`; extend `details_round_trip`). `run_line_listener` sets a details provider reporting it when the line has one. `metrics/ingest.rs` keeps it across reports.
- [X] T017 [US4] `LineView.did` (`webui/lines.rs`): from the IMS line's agent reports, `None` for circuit-switched lines. Test `an_ims_line_shows_the_did_its_sip_agent_reported`. In `tests/test_webui_overview.rs`, the SIP agent's report carries a DID and `/api` returns it (`a_vowifi_line_matches_what_its_agents_reported`). In `app.js`, add a **DID** row after **Number**.
- [X] T018 [US4] Show the DID in full, as plain text in the same style as the rows below it, without the show/hide toggle (maintainer's request after the first live run; amended into the feature commit).

## Phase 6: Polish & Cross-Cutting Concerns

- [X] T019 [P] Docs:
  - `docs/configuration.md`: the `did` rows for both kinds of line, and `sip_destination`'s precedence;
  - `docs/operations.md`: "Choosing the line by DID", with the FreePBX fields, plus troubleshooting and the list of outcomes;
  - `docs/architecture.md`: the dial-out path, the sequence diagram and the inbound Request-URI rule;
  - `docs/features.md`, `docs/observability.md`, `docs/vowifi-bridge.md`;
  - `config.toml.example`: `did` examples.
- [X] T020 [P] Add one bullet under `## Unreleased` in `RELEASE_NOTES.md`, following `.cursor/rules/release-notes.mdc` (only the name in bold). After T022, update it with what was verified live.
- [X] T021 Pre-commit self-review (`CLAUDE.md`, learnings Part 1). Check:
  - every `did` reader and writer, and every struct that copies it;
  - every `CallTarget::Pbx` constructor;
  - every dial-out refusal;
  - no real identifiers in the diff.

  Then run `make format && make lint && make test`. The run showed 3901 tests in 91 suites passing.
- [X] T022 Live check per `quickstart.md`, written up in `live-verification.md`.

## Phase 7: Review follow-up (PR review, three findings)

- [X] T023 [P1] Stub build: `pjsua-safe`'s `info_uri_user` named `pjsua_sys::pjsua_call_info` and `pj_str_t` in its signature, which do not exist when `pjsua-sys` falls back to empty bindings (no libpjproject). Pick the URI with a plain `InfoUri` enum instead of a closure over native types. Verified with `cargo clippy -p pjsua-safe --lib -- -D warnings` against an empty `PKG_CONFIG_PATH` (it failed with `E0425` before the fix).
- [X] T024 [P1] SIP server mode: `line_choosing_caller_id(sip_server_mode, ..)` yields no caller ID when `bindings` is present, so a registered handset whose account name equals a line's DID keeps the old line choice and `486`. Test `sip_server_mode_never_chooses_lines_by_did`. Docs: `docs/configuration.md`, `docs/operations.md`, release note.
- [X] T025 [P2] A removed DID stayed on the tile: the SIP agent now always installs its details provider and reports `reported_did()`, which is `""` for a line without a DID and in SIP server mode. Ingest replaces the stored value with it, and `LineView` shows an empty DID as none. Tests: `the_reported_did_is_the_one_in_effect`, `an_empty_did_replaces_an_earlier_one_and_an_omitted_one_keeps_it` (`tests/test_observability_ingest.rs`), and the empty case in `an_ims_line_shows_the_did_its_sip_agent_reported`.

## Phase 8: Busy status by mode (maintainer's decision after review)

- [X] T026 `all_lines_busy_status(sip_server_mode)`: every candidate line busy answers `503` on a PBX trunk, with or without a DID, and `486` to a handset registered in SIP server mode. This narrows specs/166 FR-014 to SIP server mode (research D2). Tests: `every_line_busy_answers_a_trunk_503_and_a_registered_phone_486`, and `sip_server_mode_never_chooses_lines_by_did` now checks `486`. The specs/166 test is renamed `every_line_busy_is_all_busy_otherwise_no_idle_line`, because it checks the `LineChoice`, not the status. Docs: `architecture.md`, `observability.md`, `operations.md`, `RefusedAllLinesBusy`'s doc comment, and both release-note bullets (DID, and specs/166's busy dial-out, still unreleased).

## Deviations

- **Order of work**: the feature was implemented and committed first, from the maintainer's request and three answers to clarifying questions. spec.md, plan.md and this file were written afterwards to describe what was built, and their claims were re-checked against the code (`0d73313`) and the live logs. Two drafting errors were caught that way and corrected before this directory was committed:
  - the inbound "line number" is the configured `msisdn`, not the number learned from `P-Associated-URI`;
  - the refusals before line choice are `403`, `400` and `484`.
- **Commits**: the feature is one commit, not one per story (constitution III, "Partial" in plan.md). T018 and the spec docs were amended into it at the maintainer's request.
- **T022, only partly live**: SC-001, SC-002, FR-004 and FR-007 were verified on 2026-12-05 on two t2 VoWiFi lines. The following were not run live, and each is covered by the unit tests named in `live-verification.md`:
  - `503` with every DID line busy (FR-008, SC-003), and FreePBX moving on to the next trunk;
  - a DID written with `+`;
  - VoLTE lines.

  The final web UI form (T018) was deployed at 18:56 UTC but not checked from the logs.
- **T002**: the 32-digit upper bound is a generous limit, not one taken from a protocol (research D6).
- **T014/T015**: the first rule (`503` only when a DID chose the lines, `486` otherwise) was replaced by T026's rule by mode.
- **Review follow-up (T023–T025)**: not in the original plan; one commit for all three, at the maintainer's request.
  - The stub build of `pjsua-safe`'s **test targets** (`--all-targets`) still fails on `pjsip_event_id_e_*` constants in `endpoint.rs` tests. That file is unchanged from `main`, so the failure predates this branch and is left as it is. The library itself builds and passes clippy.
  - In SIP server mode, `did` is now inert in both directions and on the tile. Before the fix, only the inbound direction was unchanged.
  - The live verification predates these fixes: it ran a PBX deployment, not SIP server mode, and none of the three findings changes the PBX path it exercised.

## Traceability

| Requirement | Task(s) / test(s) |
|---|---|
| FR-001 | T001 |
| FR-002 | T002 `a_line_did_parses_and_must_be_digits` |
| FR-003 | T006, T007 `a_line_did_wins_over_every_other_destination`; live SC-001 |
| FR-004 | T007 (existing `CallTarget` tests with `line_did: ""`); live, a line without a DID reached `sip_destination` |
| FR-005 | unchanged headers; T008 touches only the Request-URI |
| FR-006 | T011–T013 `a_caller_id_matching_a_did_picks_only_the_lines_with_it`; live SC-002 |
| FR-007 | T013 `an_unknown_or_missing_caller_id_keeps_every_line`, `a_did_is_not_matched_by_part_of_a_caller_id`; live, a dial-out to `611` |
| FR-008 | T014, T015, T026 `every_line_busy_answers_a_trunk_503_and_a_registered_phone_486` |
| FR-009 | T014 (`choose_and_place` unchanged) |
| FR-010 | T012 (the destination is untouched) |
| FR-011 | T016, T017 `an_ims_line_shows_the_did_its_sip_agent_reported`, `a_vowifi_line_matches_what_its_agents_reported`, T018, T025 `the_reported_did_is_the_one_in_effect`, `an_empty_did_replaces_an_earlier_one_and_an_omitted_one_keeps_it` |
| FR-012 | T003 `runtime_lines_carry_the_configured_did`, the resolution entry round-trip; T004 `manifest_round_trips_through_json` |
| FR-013 | T009; SIP server mode arms untouched; T024 `sip_server_mode_never_chooses_lines_by_did` |
| FR-014 | T012 (log line; seen live) |

## Dependencies & Execution Order

- Phase 1 → US1, US2 (independent of each other) → US3 (needs US2's `by_did`) → US4 (needs Phase 1 only) → Polish.
- T010 (pjsua-safe) is independent of Phase 1 and could run in parallel.

## Implementation Strategy

- **MVP** = Phases 1–2: inbound routing by DID. US2 and US3 complete the outbound half and shipped in the same commit. US4 is presentation only.
