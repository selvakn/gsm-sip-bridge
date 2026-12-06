//! Pins the sample systemd unit (`etc/systemd/gsm-sip-bridge.service`) to
//! what the supervisor's shutdown plan relies on, the way
//! `test_shutdown_stop_grace_period` pins `docker-compose.yml`:
//!
//! - `KillMode=mixed`, so only the supervisor gets the `SIGTERM` and it stops
//!   its children in order (#256). systemd's default, `control-group`, signals
//!   charon and the IMS agents together with it, and the agents' tunnels are
//!   gone before they can de-register.
//! - `TimeoutStopSec` strictly above `STOP_UPPER_BOUND` (the waits not
//!   charged to the allowance plus `STOP_ALLOWANCE`), or systemd can kill a
//!   teardown that is still inside its own budget.
//! - The supervisor as the entry point, as in `docker/entrypoint.sh`.

use gsm_sip_bridge::supervise::shutdown::STOP_UPPER_BOUND;
use std::path::Path;

fn unit() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../etc/systemd/gsm-sip-bridge.service");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()))
}

/// The value of `key=` in the unit's `[Service]` section, ignoring comments.
fn service_value(key: &str) -> Option<String> {
    let unit = unit();
    let mut in_service = false;
    let mut found = None;
    for line in unit.lines().map(str::trim) {
        if line.starts_with('[') {
            in_service = line == "[Service]";
            continue;
        }
        if !in_service || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                // The last assignment wins, as in systemd.
                found = Some(v.trim().to_string());
            }
        }
    }
    found
}

#[test]
fn the_sample_unit_signals_only_the_supervisor() {
    assert_eq!(
        service_value("KillMode").as_deref(),
        Some("mixed"),
        "etc/systemd/gsm-sip-bridge.service must set KillMode=mixed: with the default \
         control-group, systemd signals charon and the IMS agents at once and the \
         shutdown plan cannot stop them in order"
    );
}

#[test]
fn the_sample_units_stop_timeout_is_above_the_teardown_budget() {
    let raw = service_value("TimeoutStopSec")
        .expect("the sample unit must set TimeoutStopSec; systemd's 90 s default is not pinned");
    let secs: u64 = raw.parse().unwrap_or_else(|_| {
        panic!("TimeoutStopSec={raw:?}: write it as plain seconds so this test can read it")
    });
    assert!(
        secs > STOP_UPPER_BOUND.as_secs(),
        "TimeoutStopSec ({secs}s) must be strictly greater than \
         supervise::shutdown::STOP_UPPER_BOUND ({}s), the longest a stop can take",
        STOP_UPPER_BOUND.as_secs()
    );
}

#[test]
fn the_sample_unit_runs_the_supervisor() {
    let exec = service_value("ExecStart").expect("the sample unit must set ExecStart");
    assert!(
        exec.split_whitespace().last() == Some("supervise"),
        "ExecStart must run `gsm-sip-bridge ... supervise`: {exec}"
    );
}
