# Research: Call Waiting on a VoWiFi/VoLTE Line

Every decision below was taken from the code as it is on `main` at `98205d0`. Paths are relative to `gsm-sip-bridge/`.

## D1. How Agent A holds two calls

**Decision**: Replace `LoopState::active_call: Option<ActiveCall>` with a small owned collection, `calls: LineCalls`, holding at most two `ActiveCall`s, looked up by Call-ID. The per-call attachment baseline (`LoopState::watch`) moves into `ActiveCall`. `origination: Option<PendingOrigination>` and `ringing: bool` stay single: at most one call is ever in setup on a line (FR-020), so a second setup is refused before it starts.

**Rationale**: Every handler that touches the call already starts from one request or one control message, and each of those names a Call-ID. Addressing by Call-ID keeps each handler's body as it is. A fixed capacity of two matches the spec (FR-002) and keeps "which call" a lookup, never a scheduling question.

**Alternatives considered**: A `[Option<ActiveCall>; 2]` keeps indices stable but invites "slot 0 is the first call" assumptions in readers. A generic N-call map is YAGNI (Principle V): the spec fixes two.

## D2. Serving the first call while the second one rings

**Finding**: The inbound ring wait (`inbound::await_pbx_answer`, up to `RING_TIMEOUT` 50 s) and the offerless-ACK wait (`await_offerless_ack`) park the dispatch loop. During them only the ringing call's own requests, registration-refresh replies and timers (`RingService`), and a new INVITE (declined `486` by `decline_second_call`) are handled. Every other request is logged `ignoring inbound request received while ringing` and dropped. With one call per line nothing else can be in progress, so this was safe. With call waiting, call 1 is up while call 2 rings: its `BYE`, its re-INVITEs, Agent B's `CallEnded` on its control channel, its session-timer refresh and its attachment watch would all go unserved for up to 50 s.

**Decision**: Keep the blocking ring wait, and have it hand everything that is not its own call's to **the loop's own entry points**:

- Extract the request arms of `dispatch_loop`'s `match` into `LoopState::dispatch_request(session, inbound, p, req, sink)`, and the four per-pass call handlers at the loop top (`handle_pbx_hangup`, `handle_attachment_loss`, `handle_session_refresh`, `handle_refresh_ack_timeout`, plus the new hold driver from D9) into `LoopState::service_calls(session, inbound, p)`. `dispatch_loop` calls both, unchanged in behaviour.
- `RingService` grows from "registration refresh only" into the loop's service while it is parked. `RingRefresh` becomes `RingLoop`, holding `&mut LoopState`, `&DispatchParams` and `&Inbound`. `answer` tries the registration answer, then `handle_carrier_response`. `tick` runs `drive_registration_refresh` and `service_calls`. A new `serve(session, req, sink)` calls `dispatch_request`.
- `await_pbx_answer` and `await_offerless_ack` keep handling their own call's `CANCEL`, retransmitted INVITE and `ACK`. A new INVITE for another call is admitted through the same `Admission` rule (D3). On a line that is full, which it always is while a waiting call rings, that rule gives `486`. Anything else goes to `serve`.

**Rationale**: This is the fix the learnings doc prescribes for "Code that runs in a second place" (PR #170): call the same functions and do not write a second driver. The seam exists already: `RingService` was introduced for exactly this, and `RingRefresh` already holds `&mut LoopState`.

**Alternatives considered**: Make inbound ringing a non-blocking state polled by the loop, like `PendingOrigination` (specs/029). That is the cleaner end state and removes the parked loop altogether. But it rewrites the most interop-sensitive path in the bridge: the inbound `180`/`200` shapes. The Jio `Allow`/`Supported` outages (#85, `a38f725`) came from this code. That rewrite is better done as its own change. Recorded as a follow-up, not done here.

## D3. Admission

**Decision**: Replace `Admission::for_current(Option<&BridgedCall>)` with one rule, `Admission::for_line(&LineOccupancy, call_waiting: bool) -> Admission`. `LineOccupancy` holds the number of connected calls and whether a setup (ringing or originating) is in progress. The outcomes are `Accept` (idle line), `AcceptWaiting` (one answered call, no setup in progress, call waiting on) and `RejectBusy`. `CallSlot` (the pure model in `ims/lifecycle.rs`) keeps using the same rule, with a capacity, so its tests cover both settings. The rule is used at three sites: `handle_inbound_invite`, the ring and ACK waits' new-INVITE branch, and `outbound_refusal`. All three share it.

**Rationale**: specs/029 already made one rule serve inbound and outbound (`origination.rs:455`), and this keeps it one rule.

## D4. `busy()` and work deferred while a call is up

**Decision**: `busy()` keeps its meaning, "this line has any call or any setup": `!calls.is_empty() || origination.is_some() || ringing`. All 20 readers (Blast Radius) want exactly that (FR-015). Only `outbound_refusal` stops using `busy()` and uses the admission rule instead.

## D5. Alerting the carrier to a waiting call

**Decision**: While a waiting call rings, the `180 Ringing` (and its resend on a retransmitted INVITE) carries `Alert-Info: <urn:alert:service:call-waiting>`. This is the UE behaviour in 3GPP TS 24.615 §4.5.2 (Communication Waiting, the terminating UE's procedures). A call to an idle line stays exactly as today. Built by a sibling of `build_180_ringing` that takes extra headers, never by editing the existing builder's output.

**Rationale**: The network uses it to tell the caller "the person is on another call" where it supports that. A network that ignores it loses nothing.

**Not done**: The `181 Call Is Being Forwarded` or `182 Queued` variants. Nothing in TS 24.615 asks a UE for them.

## D6. Agent B: one connection at a time per line

**Finding**: `vowifi::run_line_listener` accepts Agent A's control connections in a sequential `for stream in listener.incoming()` loop. `handle_connection` for an `IncomingCall` returns only when the call ends. So a second `IncomingCall` would wait in the TCP backlog until call 1 hangs up. (So do `StatusQuery` and `SmsReceived` from Agent A during a call: an existing limitation that this fixes as a side effect.)

**Decision**: `run_line_listener` handles each accepted connection on its own thread, inside a `std::thread::scope` owned by the line's thread, so `&Endpoint`, `&Account` and the rest stay borrowed as they are today. Each thread calls `ensure_pjsip_thread` before its first PJSIP call. No count is enforced here: Agent A's admission (D3) is the one limit. Agent B serves what it is offered.

**Rationale**: The process already runs one thread per line on the same `Endpoint` (`std::thread::scope` at `vowifi/mod.rs:546`), and `call_placement_lock` already serialises `set_identity` + `Call::make` across threads. A second thread for one line is the same pattern, one level down.

## D7. PJSIP call capacity

**Finding**: `pjsua-safe/src/endpoint.rs:326` takes `pjsua_config_default`, whose `max_calls` is 4, and never raises it. Each bridged call holds two PJSUA calls (phone/PBX leg and veth leg). Two lines with one call each already use all four, and an outbound attempt at the same moment would fail inside PJSIP. This is a latent bug today, and with two calls per line it is certain.

**Decision**: Set `cfg.max_calls` to `PJSUA_MAX_CALLS`, the compile-time ceiling (32 in the stock build). It covers 8 lines × 2 calls × 2 legs. Validate it at startup against `lines × 2 × 2` and fail loudly if it falls short (learnings: "Every configured maximum is checked against the real runtime capacity").

**Correction found in implementation (T017)**: `PJSUA_MAX_CALLS` is **4**, not 32, both in stock pjproject (`pjsua.h`: `#ifndef PJSUA_MAX_CALLS / #define PJSUA_MAX_CALLS 4`) and in this project's Docker image, whose `docker/pjsip-config-site.h` did not set it. `cfg.max_calls` cannot exceed it, so the image has to be rebuilt with a larger value: `docker/pjsip-config-site.h` now sets `PJSUA_MAX_CALLS 64` and `PJ_IOQUEUE_MAX_HANDLES 256`. The need is counted per line, not as a flat `lines × 4 + 2`: two legs per call each line can carry (one call, or two with `call_waiting` on), plus two of slack only when some line has call waiting on (`vowifi::pjsua_calls_needed`). The flat formula would have refused today's two-line installs (call waiting off, exactly four calls) on a stock build. At most 8 × 4 + 2 = 34. Agent B checks the need against the compiled ceiling at start (`pjsua_safe::check_call_capacity`) and fails with a `Config` error naming both numbers.

## D8. Seeing the phone's hold in Agent B

**Decision**: The loops that already service a live call poll the phone/PBX leg's negotiated media direction on each tick (every 100 ms). These are the `end_reason` loop in `handle_connection` and `service_active_outbound_call`. On a change, they send `ControlMessage::PhoneHold { call_id, direction }` to Agent A, where `direction` is what the phone/PBX asked for: `sendonly`, `inactive` or `sendrecv`. `pjsua-safe` gains `Call::remote_direction()`, read from `pjsua_call_info.media[0].dir`. Our `DECODING` only means the phone sent `sendonly`, neither direction means `inactive`, and both mean `sendrecv`. PJSIP already answers the phone's re-INVITE by itself, and that stays as it is.

**Rationale**: Polling the state at a tick that already exists has fewer moving parts than a callback queue across the FFI boundary (Principle V). A 100 ms delay on a hold is not noticeable.

**Alternatives considered**: Have PJSIP re-INVITE the veth leg toward Agent A. But Agent A's veth UAS (`veth::accept_veth_invite`) takes one datagram and closes, so there is no in-dialog SIP server on the veth to receive it. Building one would be a second SIP stack.

## D9. Agent A: holding and resuming the carrier leg

**Decision**: A new module, `ims/agent/hold.rs`. It runs on the dispatch loop and gives each call a `PhoneHoldState`:

- `desired`: the direction the phone asked for, from `PhoneHold`. `confirmed`: what the carrier last accepted. `in_flight`: our re-INVITE (CSeq, branch, sent at, offered direction). `retry_at`: set after a `491`.
- **Applied locally at once, whatever the carrier does** (FR-010): the call's `CarrierLeg` gets a phone-side direction beside the carrier-side one it already holds (#222). It sends toward the carrier only when both allow it (FR-012).
- **Sent to the carrier as a re-INVITE** (RFC 3264 §8.4, TS 24.610 §4.5.2.1) when `desired != confirmed` and no INVITE transaction is open in either direction on the dialog (RFC 3261 §14.1). The offer is this side's last SDP (`EstablishedMedia`'s local description), at the next `o=` version, with the phone's direction. With a session timer running, it carries the current `Session-Expires` and refresher, and a `2xx` counts as a refresh (RFC 4028 §7.4) through `SessionRefreshState`'s existing success path.
- **Responses** reach it through `handle_carrier_response`, matched by Call-ID and CSeq:
  - `2xx`: `ACK` (built from `DialogInfo`, like the `UPDATE` and `BYE` builders). The answer is judged by the same rules a carrier re-offer is judged by: same session, the running codec still present, labels the relay can follow. If it passes, it becomes the new baseline. If it fails, the ACK is still sent (RFC 3261 requires it), the call stays as it was, and the outcome is logged.
  - `491`: retry after the RFC 3261 §14.1 delay: 2.1–4 s if this side owns the Call-ID (a call we placed), otherwise 0–2 s.
  - `481`: the dialog is gone at the carrier (RFC 3261 §12.2.1.2). The call ends as on a `BYE`.
  - Any other final response, or no final response within 32 s (Timer B): the carrier leg stays as it was, the refusal is logged (FR-018), and local suppression stays (FR-010).
- **A carrier re-INVITE while ours is open** is answered `491 Request Pending` (RFC 3261 §14.2). Today `answer_reinvite` has no such path, and it is added there.
- **A carrier re-INVITE while the phone holds the call** is answered with the RFC 3264 §6.1 answer to its offer, narrowed by the phone's direction. For example, a `sendrecv` offer answered while the phone holds with `sendonly` is answered `sendonly`. A `sendonly` offer answered while the phone holds is answered `inactive`. `build_reanswer` gains the phone-side direction as a parameter.
- **Coalescing**: hold then resume before the first transaction finishes is not two transactions. Once the transaction ends, `desired` is compared with `confirmed` again.
- **AMR pass-through (forwarded) calls** (specs/120): #222 declines every modification of a forwarded call, because the forwarder cannot follow a relabel. A phone hold on such a call is applied locally (the forwarder stops passing the phone's audio toward the carrier for `inactive`) and is not sent to the carrier. The log says why. This is the spec's "handled as for any re-offer it cannot carry today" edge case.
- **Setting off** (`propagate_hold = false`): `PhoneHold` is logged at debug level and ignored. The behaviour is exactly today's: PJSIP holds the phone leg, and the carrier leg carries whatever the PBX sends.

**Correction to the spec found here** (recorded in the spec's Clarifications): a hold sent as `sendonly` means the holder still sends. That is how the PBX's hold music reaches the far party. So "send nothing toward the carrier while held" holds only for an `inactive` hold. For `sendonly`, the bridge keeps passing on what the phone/PBX sends, and stops only the far party's audio. FR-008, FR-010 and US2 scenario 1 were reworded to mirror the phone's direction.

**Why re-INVITE, not UPDATE**: Both are allowed for hold in TS 24.610. Agent A sends `UPDATE` only for session refresh today, and it declines a carrier's `UPDATE` with SDP (#222). A re-INVITE is the form every SBC accepts for a mid-call offer, and its answer shape is the one #222 already parses.

## D10. Second dial-out and line choice (FR-013, FR-014)

**Decision**: `ControlMessage::PlaceCall` gains `allow_waiting: bool`, `#[serde(default)]`, so an older Agent B's request reads as `false`. Agent B's `run_outbound_listener` tries every line with `allow_waiting = false`. Only if every refusal was `busy`, it tries again with `allow_waiting = true`. Agent A's `outbound_refusal` refuses `busy` unless the admission rule says `Accept`, or says `AcceptWaiting` and the request allows waiting. If both passes end with every line refusing `busy`, Agent B answers the phone `486 Busy Here` with a new outcome, `RefusedAllLinesBusy`. Any other mix stays `503`, `RefusedNoIdleLine`, as today.

**Implicit contract kept**: Agent B decides "busy" by the refusal reason string `busy` (`agent/mod.rs:3360` documents it). The string stays exactly `busy`.

## D11. Agent B's outbound listener handles one call at a time

**Finding**: `run_outbound_listener` keeps `active: Option<ActiveOutboundCall>`. While it is set, every new dial-out is answered `503` (`vowifi/mod.rs:789-797`). Placing an attempt (`try_place_on_line`) also blocks for up to `CALL_ATTEMPT_TIMEOUT` (90 s), during which nothing else would be serviced.

**Decision**: Each accepted dial-out runs on its own scoped thread, which owns the call from attempt to hangup (the same functions `try_place_on_line` and `service_active_outbound_call`). The listener thread only polls for new INVITEs and spawns. The `503` for a busy listener goes away, and capacity is decided by Agent A (D3, D10).

## D12. Agent A's veth listener must not swallow another call's request

**Finding**: `veth::spawn_veth_uas_listener` binds the line's veth SIP port for one call's setup and takes the **first** datagram. If that is not an `INVITE`, the setup fails. While call 1 is up, its PJSIP veth leg can send in-dialog requests to that port (its `BYE` at hangup, for example). If one lands while call 2's listener is bound, call 2 fails.

**Decision**: `accept_veth_invite` takes only an initial `INVITE`, one without a `To` tag. It answers anything else `481 Call/Transaction Does Not Exist` and keeps reading until `VETH_INVITE_TIMEOUT` measured as a deadline (learnings: "a wait of N seconds is measured on the clock").

## D13. Status, web UI, metrics, history

**Decision**:

- `obs.set_active_calls(calls.len())` at every point that changes the count (today it is hard-coded to `1` at `mod.rs:3343,3586`).
- `begin_live_call` stops clearing the list. It adds by Call-ID, and a new `end_live_call(call_id)` removes it.
- `ActiveCallInfoWire` gains `held: bool` (`#[serde(default)]`), shown by the web UI's existing per-call rows (`webui/assets/app.js:631` already loops over a list).
- History and `CallCompleted` are per call, as today.
- The `.calls` file for the tunnel supervisor writes the count, and its reader already treats `n > 0` as a call (`supervise/orchestrate.rs:2763`).
- The new outbound outcome gets its own metric label value (learnings: distinct outcomes get distinct labels).

## D14. A registration switch during two calls

**Decision**: `registration_refresh::activate_swap` rewrites `dialog.local_addr` and `dialog.security_verify` for **every** call (`registration_refresh.rs:1467` does it for the one call today). A hold re-INVITE in flight at the switch is treated like a session-refresh `UPDATE` in flight: its answer arrives through the retired connection's reader into the same queue, and its retransmission or ACK is built from the dialog as it stands when sent.

## D15. Settings

**Decision**: Two keys, each following the existing `reg_rejected_cooldown_sec` pattern (global key, `[volte]` inheriting `[vowifi]` when absent, per-line override, line manifest round-trip):

| Key | Where | Default |
|---|---|---|
| `call_waiting` | `[vowifi]`, `[volte]` (`Option`, inherits `[vowifi]`), `[[vowifi.line]]`, `[[volte.line]]` | `false` |
| `propagate_hold` | same | `true` |

Both are resolved per line before Agent A starts. Agent B does not read them: it serves whatever Agent A admits, and always reports the phone's hold (D8).

## D16. Testing

- Most of the logic is in Agent A's `LoopState`, whose existing unit-test rigs (`registration_tests.rs`, the `test_active_call` helper, fake `SipSink`s) can hold two calls. New tests use real `LoopState`, real SIP parsing and real sockets on loopback, with no mocks (Principle I).
- Agent B's PJSIP side is covered by `pjsip-linked` tests, which `make test` does not build (#222 notes the same gap). They run with `cargo test -p gsm-sip-bridge --features pjsip-linked,amr-linked`, as #222 did, and the PR states it.
- Live: quickstart.md, on the Jio Pi (VoWiFi) and the local Vodafone rig, with a phone that has its own call waiting.

## Baseline (T001)

Taken on `166-ims-call-waiting` rebased onto `origin/main` at `ffb7e27`, before any code change, with `CARGO_TARGET_DIR=$PWD/target-166` (logs in `tmp/166/t001-*.log`, not committed).

- `make format && make lint && make test`: exit 0. **3598 passed, 0 failed, 11 ignored.** (Before the rebase, on `98205d0`, `test_sms_retry_sweep` failed once on timing; `#244` on main fixed that test, so the baseline was retaken after rebasing.)
- `cargo test -p gsm-sip-bridge --features pjsip-linked,amr-linked --lib -- vowifi:: ims::`: **does not link on this host**. Only `libvo-amrwbenc` is installed, not the opencore AMR-NB/WB libraries, so `amr-linked` cannot be built here. It needs the Docker build or a host with those libraries.
- `cargo test -p gsm-sip-bridge --features pjsip-linked --lib -- vowifi:: ims::` (PJSIP only): **aborts** (SIGABRT) in `vowifi::tests::a_message_split_across_a_read_timeout_is_not_lost`. The test builds `Call::from_id(0, …)` with no PJSUA endpoint created, and `service_active_outbound_call` → `poll_state` → `pjsua_call_get_info` fails PJSIP's assertion `call_id < pjsua_var.ua_cfg.max_calls`, which is `0` before `pjsua_create`. This predates this feature: the test was never safe under `pjsip-linked`. With that one test skipped (`--skip a_message_split_across_a_read_timeout_is_not_lost`): **1372 passed, 0 failed, 1 ignored.**

Every later `pjsip-linked` run in this feature uses the same skip until that test is fixed, and says so.
