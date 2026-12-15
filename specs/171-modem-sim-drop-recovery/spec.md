# Feature Specification: Modem SIM-Drop Auto-Recovery for VoWiFi Lines

**Feature Branch**: `171-modem-sim-drop-recovery`
**Created**: 2026-12-14
**Status**: Draft
**Input**: GitHub issue #272 — "VoWiFi line never recovers from a modem SIM drop; supervisor should cycle AT+CFUN itself". The feature is opt-in: it is behind a configuration option that is **off by default**.

## Background

When a VoWiFi line's modem loses its SIM subsystem (a "SIM card event" reported by the modem or ModemManager), the line never recovers by itself. The IMS agent restarts every 5 s forever with `AT command timeout: <modem_port> did not answer its sync within 5000 ms`, the container stays `unhealthy` (`IMS registration expired Ns ago`), and only an operator can fix it. It was seen twice in three days on the Jio Pi (EC25, release 8.27.0).

The AT timeout is a symptom, not a dead port. With the port free, the modem answers but reports the SIM as failed (`CPIN` error 13, SIM not initialised, not registered on any network). A manual radio cycle (`AT+CFUN=0`, short wait, `AT+CFUN=1`, wait for the SIM to become ready and the network to attach) restored the line in the second occurrence, with no power cycle and no USB re-enumeration. The first occurrence additionally lost the modem from the USB bus; that needs a hardware power cycle and stays out of scope for the soft recovery (it is escalated instead).

Today nothing recovers this: the scheduled restart belongs to the circuit-switched pool and does not run on VoWiFi-only lines; the supervisor restarts the agent but never touches the modem; the health check only reports.

## Clarifications

### Session 2026-12-14

- Q: Where is the opt-in switch scoped? → A: A global default (false) plus an optional per-line override, so a line can turn recovery on or off regardless of the global value.
- Q: Does recovery quiesce ModemManager during the cycle? → A: No. ModemManager keeps its own QMI access and is expected to reconnect after the cycle; a failure to reconnect is reported, not fixed.
- Q (added at planning): Does the option also gate the radio cycle that already exists for CSIM failures and stalls? → A: No. That recovery ships enabled and stays as it is; the option gates only the new sync-timeout trigger and the new safety features.
- Q: After the attempt cap is hit, when may recovery try again? → A: Automatically, once old attempts age out of the rolling window; the escalation alert stays raised until the line registers.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A line heals itself after a modem SIM drop (Priority: P1)

An operator runs a VoWiFi-only line unattended and has enabled SIM-drop recovery. The modem's SIM subsystem drops (for example during the nightly tunnel re-establishment). Instead of the agent restarting forever, the supervisor notices the pattern, cycles the modem's radio once, waits for the SIM and network to come back, restarts what it stopped, and the line re-registers on its own.

**Why this priority**: This is the whole point of the issue. Without it the operator must log into the device after every occurrence, and the line is down for hours (the captured occurrence was down for about 18 hours).

**Independent Test**: With the option on, put a (simulated or real) modem into the "SIM failed" state while the agent exits repeatedly with the AT-sync timeout. Verify one radio cycle is performed, the SIM returns to ready, the agent and SIM bridge are running again, and the line reports registered, with no operator action.

**Acceptance Scenarios**:

1. **Given** recovery is enabled and the modem USB device is present, **When** the agent exits N consecutive times with the AT-sync timeout, **Then** the supervisor stops the line's SIM bridge and anything else holding the modem AT port, cycles the radio, waits until the SIM is ready and the modem is attached to the network, restarts the SIM bridge and agent, and the line returns to registered.
2. **Given** recovery is enabled and the modem reports the SIM as not ready while the agent keeps failing, **When** the detection threshold is met, **Then** the same recovery runs even if the failure text was not the AT-sync timeout.
3. **Given** recovery is enabled and the modem reports the SIM ready, **When** the agent exits for any other reason (for example a carrier or network error), **Then** no radio cycle is performed.

---

### User Story 2 - Recovery is bounded and visible (Priority: P1)

An operator wants to know that recovery fired and whether it worked, and does not want a genuinely dead SIM to be reset in a loop.

**Why this priority**: An unbounded radio-cycle loop is worse than the problem; invisible recovery erodes trust and hides real faults.

**Independent Test**: Make the modem fail to come back after the radio cycle. Verify attempts are spaced by a growing wait, stop at the per-window cap, and an alert is raised; verify each attempt and its outcome appear as a metric, a timeline event and an alert.

**Acceptance Scenarios**:

1. **Given** a recovery attempt has just failed, **When** the condition persists, **Then** the next attempt waits longer than the previous one (backoff), and no more than the configured maximum attempts are made in the configured time window.
2. **Given** the attempt cap for the window has been reached, **When** the line is still failing, **Then** the supervisor stops cycling the radio, raises an escalation alert saying manual or hardware intervention is needed, and keeps the existing agent-restart behaviour unchanged.
3. **Given** any attempt starts, succeeds, or fails, **Then** a counter metric, an event-timeline entry and an alert (for failure and escalation) record it, naming the line and the outcome.
4. **Given** the modem's USB device is absent, **When** the agent keeps failing, **Then** no soft recovery is attempted and the condition is escalated as a hardware problem.

---

### User Story 3 - Recovery never disturbs live traffic or other restarts (Priority: P2)

An operator must be sure the radio is never cycled while a call is active or a registration refresh is in flight, and that it does not collide with other restart mechanisms.

**Why this priority**: Cycling the radio mid-call would drop a call that could otherwise have survived; collisions with other restarts could leave the line half-stopped.

**Independent Test**: Trigger the detection while a call is active and while a refresh is in flight; verify the cycle is deferred until the line is idle. Trigger a scheduled restart concurrently; verify only one of the two acts on the modem at a time.

**Acceptance Scenarios**:

1. **Given** detection has fired, **When** a call is active or a refresh is in flight on that line, **Then** the radio cycle waits until the line is idle (or a bounded deferral expires and the attempt is skipped and recorded).
2. **Given** a scheduled restart is running on the same modem, **When** detection fires, **Then** the recovery does not start a second concurrent modem operation.
3. **Given** a multi-line deployment, **When** one line's modem drops its SIM, **Then** only that line is stopped and cycled; other lines are unaffected.

---

### User Story 4 - Default deployments behave exactly as before (Priority: P1)

An operator who upgrades without touching configuration must see no change in behaviour.

**Why this priority**: Cycling a modem's radio is intrusive and needs a live check per modem model; it must not ship active for everyone.

**Independent Test**: Run with the default configuration and with the option explicitly false; reproduce the SIM-drop symptom; verify no radio command is ever sent, no recovery metric/event/alert is emitted, and the supervisor behaves as in the previous release.

**Acceptance Scenarios**:

1. **Given** the configuration does not mention the option, **When** the agent exits repeatedly with the AT-sync timeout, **Then** the supervisor only restarts the agent as before and never stops the SIM bridge or runs the new recovery (the existing CSIM/stall recovery is unchanged).
2. **Given** the option is set to false explicitly, **Then** behaviour is identical to the omitted case.
3. **Given** the option is enabled (globally or for a line), **Then** the other recovery settings (threshold, wait times, attempt cap, window) take documented defaults and an invalid value is rejected at configuration load with a clear message.

---

### Edge Cases

- The modem is power-cycled or re-enumerates on USB during recovery (port name changes): the attempt is recorded as failed and escalated; the supervisor does not keep a stale port.
- After the second command of the radio cycle the modem still holds an earlier reply (some models, e.g. the EC200U, hold an AT reply across a port close): the recovery synchronises on a known marker before trusting any reply, so a stale reply is never mistaken for "SIM ready".
- The SIM becomes ready but the network attach never happens within the bound: the attempt fails, is recorded, and counts toward the cap.
- ModemManager reads the same SIM concurrently and is deliberately left alone; if it does not reconnect after the cycle, the outcome reports it and the attempt counts as failed.
- The SIM bridge or agent fails to restart after a successful radio cycle: reported as a distinct failure; existing restart logic takes over.
- The detection threshold is reached because the SIM was removed deliberately (tray open, no SIM): the attempt cap bounds the effort; the escalation alert identifies "SIM not ready" so the operator can tell.
- A call ends or a refresh completes exactly as the cycle is about to start: the idle check is re-evaluated at the moment of the cycle, not only at detection time.
- Several consecutive failures separated by long healthy periods: the attempt cap counts only attempts inside the window, so occasional real drops are always recoverable.

## Requirements *(mandatory)*

### Functional Requirements

**Opt-in and defaults**

- **FR-001**: The feature MUST be controlled by a configuration option that defaults to **disabled**. When the option is absent or false, the system MUST NOT treat the AT-sync-timeout / SIM-not-ready exit as a SIM-drop trigger, MUST NOT stop the SIM bridge for recovery, MUST NOT run the new recovery procedure, and MUST NOT emit its recovery metrics, events or alerts. Behaviour that already exists in the previous release (the radio cycle after repeated `AT+CSIM failed` exits or watchdog stalls, `MAX_SIM_RESETS`, the slow retry once exhausted) is **out of the option's scope and MUST stay exactly as it is** (see plan.md, Existing recovery).
- **FR-002**: The option and its tuning settings (consecutive-failure threshold, wait after radio-off, readiness timeout, backoff, maximum attempts per window, window length, idle-deferral bound) MUST be documented in the sample configuration and the configuration reference, with their defaults, and MUST be validated at load with clear errors for out-of-range values.
- **FR-003**: The option MUST have a global default (false) and an optional per-line override; a line's explicit setting wins over the global value in either direction. Enabling it MUST NOT require changes to any other setting. A line with no override and a false global default behaves as in FR-001.

**Detection**

- **FR-004**: When enabled, the supervisor MUST detect a SIM-drop condition for a VoWiFi line: N consecutive agent exits whose reason is the AT-sync timeout (N configurable), or the modem reporting the SIM as not ready, while the modem's USB device is still present.
- **FR-005**: The consecutive count MUST reset when the agent runs healthily (the line registers) or exits for an unrelated reason.
- **FR-006**: If the modem's USB device is absent, the supervisor MUST NOT attempt soft recovery and MUST escalate as a hardware fault.

**Recovery procedure**

- **FR-007**: On detection, the supervisor MUST stop the line's SIM bridge and any other process holding the modem AT port, so the port is free.
- **FR-008**: The supervisor MUST then power the modem radio off, wait a configurable short interval, power it back on, resynchronise on a known marker (to discard stale held replies), and wait — bounded by a configurable timeout — until the SIM reports ready and the modem is attached to the network.
- **FR-009**: On success, the supervisor MUST restart the SIM bridge and the agent and let the existing tunnel and registration logic bring the line back; it MUST NOT itself re-register.
- **FR-010**: On failure (timeout, port error, unexpected reply), the supervisor MUST still restart the SIM bridge and agent so the line is no worse than before recovery, and MUST record the failure.

**Safety and bounds**

- **FR-011**: The supervisor MUST NOT cycle the radio while a call is active or a registration refresh is in flight on that line; the cycle MUST wait for idle, bounded by a configurable deferral limit, after which the attempt is skipped and recorded.
- **FR-012**: Recovery MUST NOT run concurrently with any other operation that holds or restarts the same modem (including the scheduled-restart mechanism); at most one modem operation per modem at a time.
- **FR-013**: Attempts MUST use backoff between tries and a cap on attempts per rolling time window; when the cap is reached the supervisor MUST stop cycling the radio and escalate. The radio-cycle command MUST never be issued in an unbounded loop. Once attempts age out of the window, one further attempt MUST be allowed automatically (still subject to backoff); the escalation alert MUST stay raised until the line registers.
- **FR-014**: Recovery for one line MUST NOT stop, restart or otherwise affect other lines.
- **FR-015**: The supervisor MUST NOT stop, restart or otherwise alter ModemManager during recovery. After a successful cycle, if the modem does not regain its network data connection within the readiness bound, that MUST be reported in the attempt outcome (not repaired). Live verification (FR-020) MUST confirm ModemManager reconnects by itself on the Pi EC25.

**Observability**

- **FR-016**: Each attempt (started, succeeded, failed, skipped, escalated) MUST increment a metric labelled by line and outcome and MUST add an entry to the line's event timeline.
- **FR-017**: A failed attempt and an escalation MUST raise an alert that names the line and the reason (SIM not ready, network not attached, USB device absent, cap reached), and the alert MUST clear when the line recovers.
- **FR-018**: Log lines and events MUST NOT contain subscriber identifiers (phone numbers, IMSI, ICCID).

**Verification**

- **FR-019**: Automated tests MUST cover: default-off equivalence (FR-001), detection and reset of the counter, the full procedure on success and on each failure path, backoff and cap, idle deferral, USB-absent escalation, and stale-reply resynchronisation.
- **FR-020**: A live verification on the Pi EC25 MUST be recorded before the feature is advertised as supported on that model; behaviour on other models (including the local EC200U rig) MUST be documented as untested or verified separately.

### Key Entities

- **SIM-drop condition**: A per-line state — consecutive qualifying agent failures, last failure reason, whether the modem USB device is present, whether the modem reports the SIM ready.
- **Recovery attempt**: One run of the procedure for a line — start time, trigger reason, outcome (succeeded, failed with reason, skipped, escalated), duration.
- **Recovery budget**: Per-line record of attempts inside the rolling window plus the current backoff, which decides whether another attempt is allowed.
- **Modem lock**: The exclusive right to operate on one modem's AT port, shared with the scheduled-restart mechanism.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: With the option on, a line whose modem has dropped its SIM returns to registered without operator action within 3 minutes of the detection threshold being reached, in at least 9 of 10 reproduced drops on the Pi EC25.
- **SC-002**: With the option off or absent, a reproduced SIM drop produces zero radio-cycle commands from the new trigger, zero SIM-bridge stops and zero new recovery metrics, events or alerts, and the supervisor behaves identically to the previous release (verified by an automated test of the default configuration).
- **SC-003**: With a modem that never recovers, the number of radio cycles in any window never exceeds the configured cap, and an escalation alert is raised within one backoff interval of the cap being reached.
- **SC-004**: No call and no in-flight refresh is interrupted by a radio cycle in any automated or live test (zero occurrences).
- **SC-005**: Every attempt and outcome is visible in the metric, the timeline and (for failures) an alert for 100% of attempts in tests; an operator can tell from the status output and alert alone whether a line was auto-recovered, is still recovering, or needs manual action.
- **SC-006**: A SIM drop on one line of a multi-line deployment causes zero restarts on the other lines.
- **SC-007**: The option, its defaults and every tuning setting appear in the sample configuration and the reference documentation, and an invalid value is rejected at startup with a message naming the setting.

## Assumptions

- The option is off by default because radio cycling is intrusive and was only verified on one modem model; operators opt in per deployment or per line.
- A "VoWiFi line" here is a line that uses the IMS agent with a modem-held SIM through the SIM bridge; circuit-switched pool lines keep their existing scheduled-restart mechanism and are out of scope.
- Power-cycling the modem through hardware (GPIO or USB re-enumeration), and recovering from the modem vanishing from the USB bus, are out of scope; they are escalated with an alert.
- Defaults chosen from the captured recovery: radio off about 3 s, readiness wait bounded to roughly 60 s, a small consecutive-failure threshold (a few exits, well under one minute of 5 s restarts), a small attempt cap (about 3) per window of about an hour, with exponential backoff. Exact numbers are settled in planning.
- The existing health check, status output and alert infrastructure are reused; no new external services are needed.
- Examples use synthetic data only; no real phone numbers, IMSIs or ICCIDs appear in this repository.
