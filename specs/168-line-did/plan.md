# Implementation Plan: A DID per VoWiFi/VoLTE Line, for Inbound Routing and Dial-Out Line Choice

**Branch**: `168-line-did` | **Date**: 2026-12-05 | **Spec**: [spec.md](spec.md)
**Input**: Feature specification from `specs/168-line-did/spec.md`

## Summary

A new optional `did` key on `[[vowifi.line]]` and `[[volte.line]]` is validated at config build, carried through the line table (VoWiFi, `LineResolutionEntry`) or line manifest (VoLTE, `VolteLineManifestEntry`) into `RuntimeLine.did`, and used by the SIP side of the bridge (`vowifi-sip-agent`, also serving VoLTE) in two places:

- **Inbound**: `CallTarget::Pbx` gets a `line_did` field, and `CallTarget::uri_for` puts it first in the Request-URI priority: line DID → `[bridge].sip_destination` → line number → caller number.
- **Outbound**: `serve_dial_out` reads the caller ID from the dial-out's `From` user (`pjsua_safe::Call::remote_identity`, a new accessor sharing its code with `request_destination`), narrows the candidate lines with `lines_for_caller`, and runs the unchanged `choose_and_place` over them. All lines busy answers a PBX trunk `503` and a handset registered in SIP server mode `486` (`all_lines_busy_status`), whether or not a DID chose the lines.

The SIP agent also reports the DID it routes by to the control socket (`AgentDetails.did`), and the web UI shows it on the line's tile. Circuit-switched lines pass `line_did: ""`.

## Technical Context

**Language/Version**: Rust (workspace toolchain `rust-toolchain.toml`, 1.100.1)
**Primary Dependencies**: none new; PJSUA through `pjsua-safe` (`pjsua_call_info.remote_info`)
**Storage**: N/A (line table JSON in `/tmp/gsm-sip-bridge-lines.json`, VoLTE manifest in `/run/volte-lines.json`; both gain a defaulted field)
**Testing**: `cargo test` via `make test`; unit tests in `config`, `sip::target`, `vowifi`, `vowifi::discovery`, `volte::discovery`, `control::protocol`, `webui::lines`; integration test `tests/test_webui_overview.rs`
**Target Platform**: Linux (x86_64 and arm64 containers; bare-metal systemd on the test host)
**Project Type**: single Rust workspace (bridge daemon)
**Performance Goals**: N/A. One linear scan of the line list per dial-out.
**Constraints**: `#[serde(deny_unknown_fields)]` on config sections, so an older binary refuses a config with `did`; line table and manifest readers must accept files written without the field (`#[serde(default)]`)
**Scale/Scope**: ~500 lines over 30 files, half of it tests and docs; no new process, thread or socket

## Constitution Check

| Principle | Status |
|---|---|
| I. Integration-First Testing | Pass. Selection and URI rules are pure functions tested directly; the line table and manifest are tested through a real JSON round-trip; the web UI through `tests/test_webui_overview.rs` against the real control socket and HTTP server. No mocks. |
| II. Green-on-Commit | Pass. `make format`, `make lint`, `make test` before the commit and the amend. |
| III. Frequent Atomic Commits | Partial. The feature landed as one commit (`feat(ims): …`), later amended with the web UI follow-up. Recorded in tasks.md Deviations. |
| IV. Makefile-Driven Build | Pass. No new commands. |
| V. Simplicity & Refactorability | Pass. Line choice reuses `choose_and_place` unchanged; the Request-URI rule stays in the one `CallTarget::uri_for`. |

No violations needing justification; Complexity Tracking is empty.

## Learnings classes that apply (`docs/greptile-review-learnings.md` Part 1)

- **Every manifest/IPC serializer round-trips all fields its consumers reconstruct from**: `did` crosses two serializers (VoWiFi line table, VoLTE manifest) and one IPC message (`AgentDetails`). Each has a round-trip test, and each reader tolerates the field's absence.
- **Every override bypassing a derived value gets the same validation**: `did` is validated by the same `digits()` helper as other numeric keys, with the key named in the error.
- **A value read from TOML is actually used on every path**: every constructor of `ResolvedLine`, `LineResolutionEntry`, `RuntimeLine`, `ResolvedVolteLine`, `VolteLineManifestEntry` and `BridgeLine` is listed below with what it sets.
- **Metrics: distinct semantic outcomes get distinct label values**: considered. A busy trunk answered `503` keeps the `refused_all_lines_busy` outcome; the status code differs by mode, the cause (every candidate busy) does not, and it stays distinct from `refused_no_idle_line`. The log line says when a DID chose the lines.
- **Zero real subscriber identifiers**: every number in code, tests and docs is a `+91900000000x` placeholder or a short extension-like value (`901`).
- **Docs & release plumbing**: one bullet under `## Unreleased` (the repo rule in `.cursor/rules/release-notes.mdc` renames it at release time).

## Blast Radius

### State and invariants inventory

Commands run from `gsm-sip-bridge/` on `0d73313`.

**The new `did` field**, every reader and writer outside tests:

`grep -rn '\.did\b\|\bdid:' src/` (test modules and doc comments omitted):

```
src/config/raw.rs:592:        pub did: Option<String>,                          (RawVowifiLine)
src/config/raw.rs:690:        pub did: Option<String>,                          (RawVolteLine)
src/config/build.rs:872:            did: line_did(l.did, "vowifi.line.did")?,
src/config/build.rs:1092:            did: line_did(l.did, "volte.line.did")?,
src/config/mod.rs:1358:    pub did: Option<String>,                              (VowifiLineOverride)
src/config/mod.rs:1577:    pub did: Option<String>,                              (VolteLineOverride)
src/vowifi/discovery.rs:201:    pub did: Option<String>,                          (ResolvedLine)
src/vowifi/discovery.rs:465:        did: over.and_then(|o| o.did.clone()),        (resolve_one_line: modem)
src/vowifi/discovery.rs:615:        did: over.did.clone(),                        (resolve_one_pcsc_line)
src/vowifi/discovery.rs:798:    pub did: Option<String>,                          (LineResolutionEntry, serde default)
src/vowifi/discovery.rs:821:            did: line.did.clone(),                    (From<&ResolvedLine>)
src/vowifi/mod.rs:163:    pub did: Option<String>,                            (RuntimeLine)
src/vowifi/mod.rs:231:            did: l.did.clone(),                           (runtime_lines_from_resolution)
src/vowifi/mod.rs:650:            let line_did = line.did.clone();              (run_telephony_side → listener)
src/vowifi/mod.rs:1106:                .filter(|l| l.did.as_deref().is_some_and(..))   (lines_for_caller)
src/vowifi/mod.rs:1816:            did: Some(did.clone()),                       (details provider)
src/volte/discovery.rs:71:    pub did: Option<String>,                          (ResolvedVolteLine)
src/volte/discovery.rs:178:    let did = over.and_then(|o| o.did.clone());
src/volte/discovery.rs:292:    pub did: String,                                  (VolteLineManifestEntry, serde default)
src/volte/discovery.rs:363:                did: l.did.clone().unwrap_or_default(),   (write_manifest)
src/volte/bridge.rs:110:    pub did: Option<String>,                            (BridgeLine)
src/volte/bridge.rs:443:            did: self.did.clone().filter(|d| !d.is_empty()),   (to_runtime_line)
src/volte/bridge.rs:478:                did: l.did.clone().unwrap_or_default(),   (BridgeLine manifest write)
src/commands/volte.rs:707:        did: None,                                    (diagnostic single-line path)
src/commands/volte.rs:782:            did: Some(entry.did.clone()).filter(|d| !d.is_empty()),   (manifest → BridgeLine)
src/commands/volte.rs:1000:        did: Some(entry.did.clone()).filter(|d| !d.is_empty()),   (manifest → BridgeLine)
src/control/protocol.rs:153:    pub did: Option<String>,                          (AgentDetails, skip if none)
src/metrics/ingest.rs:691:        if d.did.is_some() {                          (merge of details)
src/webui/lines.rs:110:    pub did: Option<String>,                            (LineView)
src/webui/lines.rs:316:            did: group.iter().find_map(|a| a.details.did.clone()),
src/webui/assets/app.js:519:    if (line.did) {
```

| Reader / writer | Effect | Decision |
|---|---|---|
| Config build (`build.rs:872`, `:1092`) | Validates and copies the raw value. | `line_did()`: optional `+`, 1..=32 digits, via the existing `digits()` helper. |
| VoWiFi resolution (`discovery.rs:465`, `:615`) | Modem lines get the DID of the override `override_for` matched (by `modem_serial` **or** `modem_port`); PC/SC lines from their own entry; auto-discovered modems with no entry get `None`. | Intended. A `modem_port`-only entry carries the DID, unlike `msisdn`'s web UI override. Verified live (live-verification.md). |
| Line table JSON (`discovery.rs:798`, `:821`) | Written by `discover`/`supervise`, read by `vowifi-sip-agent` and `healthcheck`. | `#[serde(default)]`, so a table written by an older binary still loads. Round-trip test. |
| `RuntimeLine` (`mod.rs:163`, `:231`) | The SIP side's view of each line. | Copied once at startup; lines are re-read on agent restart. |
| Inbound path (`mod.rs:650` → listener → `bridge_call` → `telephony_dest_uri` → `CallTarget::Pbx`) | Request-URI user. | Line DID first (FR-003). |
| Outbound path (`mod.rs:950`, `:1106`) | Candidate lines. | `lines_for_caller`; empty match → all lines (FR-007). In SIP server mode `line_choosing_caller_id` yields no caller ID, so every line stays a candidate (FR-013; review P1). |
| Details provider (`mod.rs:1816`) | One provider per listener, always installed. It reports `reported_did()`: the DID, or `""` when the line has none or in SIP server mode. `""` replaces an earlier run's DID in the daemon's merge, and `LineView` shows it as none (review P2: an agent restarted without a DID used to send nothing, and the old DID stayed on the tile). | The SIP reporter had no details provider before this change. `grep -rn set_details_provider src/` → this site and `ims/observability.rs:216`, the IMS agent's own `Reporter` in another process, which keeps its details. |
| `metrics/ingest.rs:691` | Merges details from successive reports. | `did` kept when a later report omits it, like the other optional details. |
| VoLTE (`volte/discovery.rs:178`, `:363`; `bridge.rs:443`, `:478`; `commands/volte.rs:782`, `:1000`) | Override → manifest → `BridgeLine` → `RuntimeLine`. Empty string means none in the manifest. | `#[serde(default)]` on the manifest field; round-trip test. |
| `commands/volte.rs:707` | The diagnostic `volte-bridge` single-line path, configured from CLI args. | `None`: there is no `[[volte.line]]` entry to read. Commented in place. |
| Copies at construction | Test literals in `healthcheck.rs`, `orchestrate.rs` (2), `orchestrate_prime.rs`, `vowifi/discovery.rs`, `vowifi/mod.rs`, `volte/bridge.rs`, `tests/test_volte_line_netns.rs`, `tests/test_shell_env_contracts.rs`, `tests/test_observability_reporter.rs`. | `did: None` / `did: String::new()`; behaviour unchanged. |

**`CallTarget::Pbx`**, every constructor:

`grep -rn 'CallTarget::Pbx' src/`:

```
src/sip/target.rs:48:            CallTarget::Pbx {          (uri_for match arm)
src/sip/target.rs:99:        CallTarget::Pbx {          (test helper)
src/sip/mod.rs:388:            None => target::CallTarget::Pbx {    (circuit-switched compute_destination_uri)
src/vowifi/mod.rs:2789:        None => crate::sip::target::CallTarget::Pbx {    (telephony_dest_uri)
```

| Site | Decision |
|---|---|
| `sip/mod.rs:388` (circuit-switched) | `line_did: ""`. CS lines have no per-line configuration (FR-013). |
| `vowifi/mod.rs:2789` (VoWiFi/VoLTE) | The line's DID. |
| SIP server mode (the `Some(bindings)` arm beside both) | Unchanged: routes to the registered phone by `P-Called-Party-ID` and the line's own number (FR-013). |

**Refusal status of a dial-out**: `grep -n 'call.answer(4\|call.answer(5\|all_lines_busy_status(' src/vowifi/mod.rs`:

```
824:            let _ = call.answer(503);          (no thread for the dial-out)
911:        let _ = call.answer(403);              ([outbound] disabled / unregistered phone)
924:        let _ = call.answer(400);              (no destination)
937:        let _ = call.answer(484);              (invalid destination)
1009:                    let _ = call.answer(503);  (veth leg failed after the carrier leg)
1054:            let code = all_lines_busy_status(by_did);   (AllBusy)
1080:            let _ = call.answer(503);          (NoIdleLine)
```

Only the `AllBusy` arm changes: `all_lines_busy_status(bindings.is_some())`. The `403`, `400` and `484` refusals come before line choice; the two other `503`s are failures that are not about which lines were chosen.

**Implicit contracts**

- Classifiers over log text: `grep -rn 'contains(\|starts_with(' src/vowifi src/sip | grep -i 'busy\|idle\|did'` finds only test assertions. The new log lines are not matched anywhere.
- Metric outcomes: `OutboundAttemptOutcome::RefusedAllLinesBusy` keeps its label; its doc comment now says `503` to a PBX and `486` to a registered handset. `docs/observability.md` updated.
- `pjsua_call_info.remote_info` is the `From` header as PJSUA received it. `request_destination` already reads `local_info` the same way, so both go through one `info_uri_user` helper.
- Config compatibility: `deny_unknown_fields` means a config with `did` is refused by any older binary, including a restarted child of a running older supervisor. Documented as an edge case in spec.md; deploy the binary before the config.

### Concurrency and ownership map

No thread, socket, child process or kernel object is created. `lines_for_caller` runs on the dial-out's own handling thread over the immutable `RuntimeLine` slice. The details provider is a closure owned by the listener's `Reporter`, called on the reporter's own thread, and holds only a cloned `String`.

### Where else does this logic run?

- **Circuit-switched daemon**: same `CallTarget` rule with an empty DID.
- **VoLTE bridge**: the same SIP-side code (`run_telephony_side` / listener / `serve_dial_out`), reached through `BridgeLine::to_runtime_line`.
- **`healthcheck`**: reads the line table, ignores `did`.
- **Web UI**: shows only what the SIP agent reports.
- **siptest**: has its own SIP stack; out of scope.

### Situations checklist

| Situation | Behaviour |
|---|---|
| No `did` anywhere | Byte-identical routing and refusals to before (SC-004). |
| Inbound, line has DID | Request-URI user = DID without `+`. |
| Dial-out, caller ID = a DID | Only those lines, in order, first idle; call waiting's second slot before refusal. |
| SIP server mode | `did` inert both ways: inbound rings the registered phone, dial-outs use any line, the tile shows no DID. |
| SIP agent restarted after a DID was removed | Reports `""`; the tile drops the DID. |
| Dial-out, caller ID not a DID / absent | All lines, as before. |
| All DID lines busy | `503` (logged as such); `refused_all_lines_busy`. |
| All lines busy, no DID match | `503` on a PBX trunk, `486` in SIP server mode; `refused_all_lines_busy`. |
| All DID lines down | `503`; `refused_no_idle_line`. |
| PBX cancels mid-attempt | Unchanged abandon path; no other line tried. |
| Agent restart | DID re-read from the line table / manifest. |
| Older binary reads new config | Refused (`unknown config keys … vowifi.line.did`). |
| Blocks a loop | No. |
| Docs and repo rules | `docs/configuration.md` (keys), `docs/operations.md` ("Choosing the line by DID", troubleshooting), `docs/architecture.md`, `docs/features.md`, `docs/observability.md`, `docs/vowifi-bridge.md`, `config.toml.example`, `RELEASE_NOTES.md`. |

## Project Structure

### Documentation (this feature)

```text
specs/168-line-did/
├── spec.md
├── plan.md                 # this file
├── research.md             # decisions D1–D8
├── data-model.md           # config keys, the DID's path, priority rules
├── quickstart.md           # tests and live check recipe
├── contracts/
│   └── pbx-interface.md    # what the PBX sends and receives
├── checklists/requirements.md
├── live-verification.md    # 2026-12-05 run
└── tasks.md
```

### Source Code (repository root)

```text
pjsua-safe/src/call.rs                  # Call::remote_identity, shared info_uri_user
gsm-sip-bridge/src/
├── config/{raw,mod,build}.rs           # `did` key, validation, tests
├── vowifi/discovery.rs                 # ResolvedLine / LineResolutionEntry .did
├── vowifi/mod.rs                       # RuntimeLine.did, inbound wiring, lines_for_caller,
│                                       # all_lines_busy_status, details provider, tests
├── volte/{discovery,bridge}.rs         # ResolvedVolteLine / manifest / BridgeLine .did
├── commands/volte.rs                   # manifest → BridgeLine
├── sip/{target,mod}.rs                 # CallTarget::Pbx.line_did and its priority
├── control/protocol.rs                 # AgentDetails.did
├── metrics/ingest.rs                   # merge
└── webui/{lines.rs,assets/app.js}      # LineView.did, DID row
docs/, config.toml.example, RELEASE_NOTES.md
```

**Structure Decision**: the selection rule lives next to `serve_dial_out` in `vowifi/mod.rs`, the URI rule stays in `sip/target.rs`, so each rule has one home shared by every transport that uses it.

## Complexity Tracking

None.
