# Contract: metric, event timeline, alert, log

## Metric
`gsm_sip_bridge_sim_drop_recovery_total{line, outcome}` (counter). `line` is the line's card id.

`outcome` ∈ `started`, `succeeded`, `failed_sim_not_ready`, `failed_not_attached`, `failed_timeout`, `failed_port`, `failed_radio_refused`, `skipped_sim_ready`, `skipped_busy`, `escalated_usb_absent`, `escalated_cap`. Every call site that changes a label set updates this list (learnings: label-set changes).

## Timeline and alert
Through `alerts::CriticalEvent`:
- category `ModuleLifecycle`, `unit_id = "<line_id>:sim-drop"`, `phone_number` as for the existing SIM alert (the configured number if any, else `unknown`).
- `Failure` on `failed_*` and `escalated_*`; `Recovered` when the line next registers.
- Description names the line and reason: `VoWiFi line modem SIM drop: recovery failed (SIM not ready after radio cycle)`, `... recovery stopped (3 attempts in 60 min); manual or hardware intervention needed`, `... modem USB device absent; hardware fault`.
- No subscriber identifiers (FR-018): ids and reasons only; any copied text passes `mask_subscriber_ids`.

## Log (supervisor stdout)
`[supervise] line N: SIM drop recovery: <started|succeeded in Ns|failed: reason|skipped: reason|escalated: reason>`.

## Timeline
Each finished attempt (success, failure or skip) is also a `sim_drop_recovery` timeline row for unit `<line_id>:sim-drop`, apart from the alert rows. The attempt counter is incremented in the supervise process, which serves no `/metrics`, so it is not scrapable (research D7).
