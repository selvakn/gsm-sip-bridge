# Contract: configuration

```toml
[vowifi]
# Recover a VoWiFi line whose modem has lost its SIM (agent exits with
# "AT command timeout ... did not answer its sync") by cycling the modem's
# radio. Off by default. Per deployment; a [[vowifi.line]] can override.
sim_drop_recovery = false
sim_drop_fail_threshold = 3        # consecutive qualifying agent exits (1..=20)
sim_drop_radio_off_sec = 4         # AT+CFUN=0 hold (1..=30)
sim_drop_ready_timeout_sec = 60    # wait for SIM ready + network attach (10..=300)
sim_drop_max_attempts = 3          # per window (1..=10)
sim_drop_window_sec = 3600         # (60..=86400)
sim_drop_backoff_sec = 60          # first gap, doubles per failed attempt (5..=3600)
sim_drop_idle_wait_sec = 120       # wait for a call to end before skipping (0..=1800)

[[vowifi.line]]
modem_serial = "..."
sim_drop_recovery = true           # optional; wins over the global value either way
```

## Rules

1. Absent or `false` ⇒ the new trigger is never counted and nothing in this feature runs (FR-001).
2. A per-line value wins over the global value in both directions (FR-003).
3. Out-of-range or wrong-type values fail config load, naming the key (SC-007).
4. Tuning keys are read only when the option is on for some line, but are validated always, so a typo cannot hide until enabled.
5. A `pcsc_reader` line with the option true loads, logs `sim_drop_recovery has no effect on a card-reader line` once, and is otherwise ignored (no modem to cycle).
6. Documented in `config.toml.example` and `docs/configuration.md`; takes effect when the container is recreated.
