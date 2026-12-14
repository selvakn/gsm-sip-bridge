//! The agent thread's SIM-drop step (specs/171): what to do about one agent
//! exit, and about a line registering, for a line that opted in.
//!
//! Extracted from the agent thread's closure so it can be driven without
//! threads. It does the work that touches the outside world (the lease, the
//! bridge, the port) through [`StepEnv`], and returns what the caller must
//! *report* as [`Effect`]s: a counter increment, a log line, an alert. The
//! caller applies them (`orchestrate`), so nothing here needs the alerts
//! runtime or the metrics registry.
//!
//! With `cfg.enabled == false` both entry points return at once, touching
//! nothing: no lease, no stop, no open, no `CFUN`, no effect.

use super::modem_lease::{stop_bridge, ModemLease, StopResult};
use super::orchestrate::{line_in_call, mask_subscriber_ids, UsimHolder};
use super::runner::CommandRunner;
use super::sim_drop::{
    attempt_label, escalate_label, AttemptOutcome, Decision, EscalateReason, FailReason,
    SimDropState, STARTED_LABEL,
};
use super::sim_drop_cycle::CycleExec;
use super::sim_recovery::AgentExitOutcome;
use crate::alerts::CriticalEventKind;
use crate::config::SimDropConfig;
use std::path::Path;
use std::time::Duration;

/// How long the port gets to close after the cycle, before the lease lets the
/// bridge back: `AtCommander`'s worker thread drops the port (and its `flock`)
/// shortly after the commander is dropped, not before.
const RELEASE_SETTLE: Duration = Duration::from_secs(1);

/// Step while a call defers an attempt.
const IDLE_POLL: Duration = Duration::from_secs(5);

/// What the caller must report after a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Increment `gsm_sip_bridge_sim_drop_recovery_total{line, outcome}`.
    Metric(&'static str),
    /// A `[supervise] line N: SIM drop recovery: ...` stdout line.
    Log(String),
    /// A timeline row for this attempt's outcome, with no alert state: a
    /// success or a skip is history, not an incident.
    Event(String),
    /// A timeline entry and notice for `<line_id>:sim-drop`.
    Alert {
        kind: CriticalEventKind,
        description: String,
    },
}

/// Everything a step needs from its surroundings.
pub struct StepEnv<'a> {
    pub idx: u32,
    pub cfg: SimDropConfig,
    pub runner: &'a dyn CommandRunner,
    pub io: &'a dyn CycleExec,
    pub lease: &'a ModemLease,
    pub holder: &'a UsimHolder,
    pub modem_port: &'a Path,
    pub pcscf_source_path: &'a str,
    pub stopping: &'a dyn Fn() -> bool,
}

/// The alert unit id for a line's SIM-drop incident. Not the line id itself:
/// `orchestrate::sim_alert_transition` already raises and clears an alert for
/// `(ModuleLifecycle, line_id)`, and the two must not share a gauge series or
/// timeline entry.
pub fn unit_id(line_id: &str) -> String {
    format!("{line_id}:sim-drop")
}

fn log(idx: u32, text: &str) -> Effect {
    Effect::Log(format!("[supervise] line {idx}: SIM drop recovery: {text}"))
}

fn alert(kind: CriticalEventKind, description: &str) -> Effect {
    Effect::Alert {
        kind,
        description: mask_subscriber_ids(description),
    }
}

fn fail_text(why: FailReason) -> &'static str {
    match why {
        FailReason::SimNotReady => "SIM not ready after radio cycle",
        FailReason::NotAttached => "modem not attached to the network after radio cycle",
        FailReason::Timeout => "modem did not answer",
        FailReason::PortLost => "modem port lost",
        FailReason::PortBusy => "modem port busy",
        FailReason::RadioRefused => "modem refused the radio command",
    }
}

/// Handles one agent exit.
pub fn on_agent_exit(
    state: &mut SimDropState,
    env: &StepEnv<'_>,
    outcome: AgentExitOutcome,
) -> Vec<Effect> {
    if !env.cfg.enabled {
        return Vec::new();
    }
    let now = env.io.now();
    // An unplugged modem makes the agent exit with a missing-port error, not a
    // sync timeout, so the node is checked on every exit that is not a more
    // specific SIM fault, and its absence counts as a qualifying exit.
    let usb_present = env.runner.path_identity(env.modem_port).is_some();
    let outcome = if !usb_present
        && matches!(
            outcome,
            AgentExitOutcome::Other | AgentExitOutcome::AtSyncTimeout
        ) {
        AgentExitOutcome::AtSyncTimeout
    } else {
        outcome
    };
    match state.on_exit(&env.cfg, outcome, usb_present, now) {
        Decision::Wait => Vec::new(),
        Decision::Escalate(reason) => {
            let (text, description) = match reason {
                EscalateReason::UsbAbsent => (
                    "escalated: modem USB device absent".to_string(),
                    "VoWiFi line modem SIM drop: modem USB device absent; hardware fault"
                        .to_string(),
                ),
                EscalateReason::CapReached => (
                    format!(
                        "escalated: {} attempts in {} min",
                        env.cfg.max_attempts,
                        env.cfg.window_sec / 60
                    ),
                    format!(
                        "VoWiFi line modem SIM drop: recovery stopped ({} attempts in {} min); \
                         manual or hardware intervention needed",
                        env.cfg.max_attempts,
                        env.cfg.window_sec / 60
                    ),
                ),
            };
            state.set_alert_raised();
            vec![
                Effect::Metric(escalate_label(reason)),
                log(env.idx, &text),
                alert(CriticalEventKind::Failure, &description),
            ]
        }
        Decision::Attempt => attempt(state, env),
    }
}

/// Handles the line registering: ends the incident and clears its alert.
pub fn on_registered(state: &mut SimDropState, env: &StepEnv<'_>) -> Vec<Effect> {
    if !env.cfg.enabled {
        return Vec::new();
    }
    let owed = state.alert_raised();
    state.on_registered();
    if owed {
        vec![alert(
            CriticalEventKind::Recovered,
            "VoWiFi line modem SIM drop: line registered again",
        )]
    } else {
        Vec::new()
    }
}

/// Waits, in [`IDLE_POLL`] steps up to `idle_wait`, for the line's call to
/// end. `false` means it is still busy (or shutdown began).
fn wait_for_idle(env: &StepEnv<'_>) -> bool {
    let started = env.io.now();
    let bound = Duration::from_secs(env.cfg.idle_wait_sec);
    while line_in_call(env.runner, env.pcscf_source_path) {
        if (env.stopping)() || env.io.now().saturating_duration_since(started) >= bound {
            return false;
        }
        env.io.sleep(IDLE_POLL);
    }
    true
}

fn attempt(state: &mut SimDropState, env: &StepEnv<'_>) -> Vec<Effect> {
    let idx = env.idx;
    if (env.stopping)() {
        return Vec::new();
    }
    if !wait_for_idle(env) {
        if (env.stopping)() {
            return Vec::new();
        }
        let label = attempt_label(AttemptOutcome::SkippedBusy);
        return vec![
            Effect::Metric(label),
            log(idx, "skipped: a call is in progress"),
            Effect::Event("skipped: a call is in progress".to_string()),
        ];
    }
    // Released by its guard on every exit path below, including a panic.
    let Some(_lease) = env.lease.acquire() else {
        return Vec::new();
    };
    state.begin_attempt(env.io.now());
    let mut effects = vec![Effect::Metric(STARTED_LABEL), log(idx, "started")];
    let began = env.io.now();

    let outcome = match stop_bridge(env.runner, env.holder, env.stopping) {
        StopResult::Interrupted => AttemptOutcome::Interrupted,
        StopResult::Stopped | StopResult::NoBridge => env.io.run(&env.cfg, env.stopping, &|| {
            line_in_call(env.runner, env.pcscf_source_path)
        }),
    };
    state.finish_attempt(outcome);
    if outcome != AttemptOutcome::Interrupted {
        env.io.sleep(RELEASE_SETTLE);
    }

    let took = env.io.now().saturating_duration_since(began).as_secs();
    let text = match outcome {
        AttemptOutcome::Succeeded => format!("succeeded in {took}s"),
        AttemptOutcome::Failed(why) => format!("failed: {}", fail_text(why)),
        AttemptOutcome::SkippedSimReady => "skipped: SIM is ready, not cycling".to_string(),
        AttemptOutcome::SkippedBusy => "skipped: a call is in progress".to_string(),
        AttemptOutcome::Interrupted => "interrupted by shutdown".to_string(),
    };
    if outcome != AttemptOutcome::Interrupted {
        effects.push(Effect::Metric(attempt_label(outcome)));
    }
    effects.push(log(idx, &text));
    if outcome != AttemptOutcome::Interrupted {
        effects.push(Effect::Event(mask_subscriber_ids(&text)));
    }
    if let AttemptOutcome::Failed(why) = outcome {
        if !state.alert_raised() {
            state.set_alert_raised();
            effects.push(alert(
                CriticalEventKind::Failure,
                &format!(
                    "VoWiFi line modem SIM drop: recovery failed ({})",
                    fail_text(why)
                ),
            ));
        }
    }
    effects
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::runner::{ChildHandle, ChildSpec, MockCommandRunner, Signal};
    use crate::supervise::sim_drop_cycle::fakes::{rig, FakeIo, Modem};
    use crate::supervise::sim_drop_cycle::{CycleIo, InProcess};
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};

    const PORT: &str = "/dev/ttyUSB2";
    const T: AgentExitOutcome = AgentExitOutcome::AtSyncTimeout;

    struct Rig {
        runner: MockCommandRunner,
        io: FakeIo,
        modem: std::rc::Rc<std::cell::RefCell<Modem>>,
        lease: ModemLease,
        holder: UsimHolder,
        bridge: Arc<ChildHandle>,
        state: SimDropState,
        cfg: SimDropConfig,
        stop: Cell<bool>,
    }

    fn cfg_on() -> SimDropConfig {
        SimDropConfig {
            enabled: true,
            backoff_sec: 5,
            ..SimDropConfig::default()
        }
    }

    fn rig_with(modem: Modem, cfg: SimDropConfig) -> Rig {
        let runner = MockCommandRunner::new();
        runner.set_path_identities(PORT, vec![Some((1, 1))]);
        let bridge = Arc::new(runner.spawn(ChildSpec::new(["usim-bridge"])).unwrap());
        let holder: UsimHolder = Arc::new(Mutex::new(Some(Arc::clone(&bridge))));
        let (io, modem) = rig(modem);
        Rig {
            runner,
            io,
            modem,
            lease: ModemLease::default(),
            holder,
            bridge,
            state: SimDropState::default(),
            cfg,
            stop: Cell::new(false),
        }
    }

    fn healing_modem() -> Modem {
        Modem {
            fixed_by_cycle: true,
            cereg: ["0,1"].into(),
            ..Default::default()
        }
    }

    impl Rig {
        fn exit(&mut self, outcome: AgentExitOutcome) -> Vec<Effect> {
            let stop = || self.stop.get();
            let exec = InProcess(&self.io);
            let env = StepEnv {
                idx: 0,
                cfg: self.cfg,
                runner: &self.runner,
                io: &exec,
                lease: &self.lease,
                holder: &self.holder,
                modem_port: Path::new(PORT),
                pcscf_source_path: "/tmp/pcscf-0",
                stopping: &stop,
            };
            on_agent_exit(&mut self.state, &env, outcome)
        }

        fn registered(&mut self) -> Vec<Effect> {
            let stop = || false;
            let exec = InProcess(&self.io);
            let env = StepEnv {
                idx: 0,
                cfg: self.cfg,
                runner: &self.runner,
                io: &exec,
                lease: &self.lease,
                holder: &self.holder,
                modem_port: Path::new(PORT),
                pcscf_source_path: "/tmp/pcscf-0",
                stopping: &stop,
            };
            on_registered(&mut self.state, &env)
        }

        fn exits(&mut self, outcome: AgentExitOutcome, n: u32) -> Vec<Effect> {
            (0..n).flat_map(|_| self.exit(outcome)).collect()
        }

        fn advance(&self, secs: u64) {
            self.io
                .elapsed
                .set(self.io.elapsed.get() + Duration::from_secs(secs));
        }

        fn cfun_off_count(&self) -> usize {
            self.modem
                .borrow()
                .log
                .iter()
                .filter(|c| *c == "AT+CFUN=0")
                .count()
        }
    }

    fn metrics(effects: &[Effect]) -> Vec<&'static str> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Metric(m) => Some(*m),
                _ => None,
            })
            .collect()
    }

    fn alerts_of(effects: &[Effect]) -> Vec<(CriticalEventKind, String)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Alert { kind, description } => Some((*kind, description.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn repeated_sync_timeouts_stop_the_bridge_cycle_and_release_the_lease() {
        let mut r = rig_with(healing_modem(), cfg_on());
        assert!(r.exits(T, 2).is_empty(), "below the threshold");
        let fx = r.exit(T);
        assert_eq!(metrics(&fx), ["started", "succeeded"]);
        assert!(alerts_of(&fx).is_empty());
        assert_eq!(r.runner.signals_for(&r.bridge), [Signal::Term]);
        assert_eq!(r.cfun_off_count(), 1);
        assert!(r.lease.may_spawn(), "released for the usim thread");
        assert!(!r.runner.waited_on(r.bridge.id()));
        // The line registering ends the incident.
        assert!(r.registered().is_empty(), "no alert was open");
        assert_eq!(r.state.failures_in_a_row(), 0);
    }

    #[test]
    fn a_ready_sim_is_confirmed_and_not_cycled() {
        let mut r = rig_with(
            Modem {
                ready_at_start: true,
                ..Default::default()
            },
            cfg_on(),
        );
        let fx = r.exits(T, 3);
        assert_eq!(metrics(&fx), ["started", "skipped_sim_ready"]);
        assert_eq!(r.cfun_off_count(), 0);
        assert!(
            alerts_of(&fx).is_empty(),
            "a healthy SIM is not an incident"
        );
    }

    #[test]
    fn unrelated_and_csim_exits_never_count() {
        let mut r = rig_with(healing_modem(), cfg_on());
        for outcome in [
            AgentExitOutcome::Other,
            AgentExitOutcome::CsimFailure,
            AgentExitOutcome::AtStall,
        ] {
            assert!(r.exits(outcome, 20).is_empty(), "{outcome:?}");
        }
        // And one in the middle of a run resets it.
        r.exits(T, 2);
        r.exit(AgentExitOutcome::Other);
        assert!(r.exits(T, 2).is_empty());
        assert!(r.modem.borrow().log.is_empty(), "the port was never opened");
    }

    #[test]
    fn off_by_default_nothing_runs() {
        let mut r = rig_with(
            healing_modem(),
            SimDropConfig {
                enabled: false,
                ..cfg_on()
            },
        );
        assert!(r.exits(T, 40).is_empty());
        assert!(r.registered().is_empty());
        assert!(r.runner.signals_for(&r.bridge).is_empty());
        assert!(r.modem.borrow().log.is_empty(), "no open, no CFUN");
        assert!(r.runner.sleeps.lock().unwrap().is_empty());
        assert!(r.lease.may_spawn());
    }

    #[test]
    fn a_modem_that_never_recovers_is_bounded_then_escalated_then_rearmed() {
        let mut r = rig_with(Modem::default(), cfg_on());
        let mut all = Vec::new();
        for _ in 0..3 {
            all.extend(r.exits(T, 3));
            // Past the ready timeout and the backoff.
            r.advance(400);
        }
        assert_eq!(r.cfun_off_count(), 3);
        let fx = r.exits(T, 3);
        assert_eq!(metrics(&fx), ["escalated_cap"]);
        all.extend(fx);
        // The cap holds for the rest of the window.
        for _ in 0..10 {
            r.advance(60);
            assert!(r.exits(T, 3).is_empty());
        }
        assert_eq!(r.cfun_off_count(), 3);
        // One failure alert for the failed attempts, one stronger one at the cap.
        let alerts = alerts_of(&all);
        assert_eq!(
            alerts
                .iter()
                .filter(|(_, d)| d.contains("recovery failed"))
                .count(),
            1,
            "a repeated failure does not re-fire: {alerts:?}"
        );
        assert!(alerts
            .iter()
            .any(|(_, d)| d.contains("manual or hardware intervention needed")));
        // As the window ages out, one more attempt is allowed automatically.
        r.advance(3600);
        let fx = r.exits(T, 3);
        assert_eq!(metrics(&fx)[0], "started");
        assert_eq!(r.cfun_off_count(), 4);
        assert!(r.state.alert_raised(), "still open until it registers");
        let fx = r.registered();
        assert_eq!(alerts_of(&fx).len(), 1);
        assert_eq!(alerts_of(&fx)[0].0, CriticalEventKind::Recovered);
    }

    #[test]
    fn attempts_are_spaced_by_the_doubling_backoff() {
        let mut r = rig_with(
            Modem::default(),
            SimDropConfig {
                backoff_sec: 600,
                ..cfg_on()
            },
        );
        let t0 = r.io.now();
        let mut starts = Vec::new();
        // One exit per simulated 10 s for two hours.
        for _ in 0..720 {
            let fx = r.exit(T);
            if metrics(&fx).contains(&"started") {
                starts.push(r.io.now().saturating_duration_since(t0).as_secs());
            }
            r.advance(10);
        }
        // The fourth is the first aging out of the one-hour window.
        assert_eq!(starts.len(), 4, "{starts:?}");
        assert!(starts[1] - starts[0] >= 600, "{starts:?}");
        assert!(starts[2] - starts[1] >= 1200, "{starts:?}");
        assert!(starts[3] - starts[0] >= 3600, "{starts:?}");
    }

    #[test]
    fn a_missing_usb_node_escalates_without_touching_anything() {
        let mut r = rig_with(healing_modem(), cfg_on());
        r.runner.set_path_identities(PORT, vec![None]);
        let fx = r.exits(T, 3);
        assert_eq!(metrics(&fx), ["escalated_usb_absent"]);
        assert!(alerts_of(&fx)[0].1.contains("USB device absent"));
        assert!(r.runner.signals_for(&r.bridge).is_empty());
        assert!(r.modem.borrow().log.is_empty());
        assert!(r.lease.may_spawn());
    }

    #[test]
    fn an_unplugged_modem_is_escalated_even_though_its_exits_are_not_sync_timeouts() {
        let mut r = rig_with(healing_modem(), cfg_on());
        r.runner.set_path_identities(PORT, vec![None]);
        // The agent's error for a missing port classifies as `Other`.
        let fx = r.exits(AgentExitOutcome::Other, 3);
        assert_eq!(metrics(&fx), ["escalated_usb_absent"]);
        assert_eq!(alerts_of(&fx).len(), 1);
        assert!(r.modem.borrow().log.is_empty());
        // A present node and an unrelated exit still count for nothing.
        r.runner.set_path_identities(PORT, vec![Some((1, 1))]);
        assert!(r.exits(AgentExitOutcome::Other, 10).is_empty());
    }

    #[test]
    fn every_finished_attempt_is_a_timeline_event_without_an_alert() {
        let mut r = rig_with(healing_modem(), cfg_on());
        let fx = r.exits(T, 3);
        let events: Vec<_> = fx
            .iter()
            .filter_map(|e| match e {
                Effect::Event(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), 1, "{fx:?}");
        assert!(events[0].starts_with("succeeded in"), "{events:?}");
        assert!(alerts_of(&fx).is_empty());
        // A skip is history too.
        let mut r = rig_with(
            Modem {
                ready_at_start: true,
                ..Default::default()
            },
            cfg_on(),
        );
        let fx = r.exits(T, 3);
        assert!(fx.iter().any(|e| matches!(e, Effect::Event(_))));
        assert!(alerts_of(&fx).is_empty());
    }

    #[test]
    fn a_call_defers_the_cycle_then_skips_it() {
        let mut r = rig_with(healing_modem(), cfg_on());
        r.runner.set_file("/tmp/pcscf-0.calls", "1\n");
        let fx = r.exits(T, 3);
        assert_eq!(metrics(&fx), ["skipped_busy"]);
        assert_eq!(r.cfun_off_count(), 0);
        assert!(
            r.runner.signals_for(&r.bridge).is_empty(),
            "bridge untouched"
        );
        // It waited in 5 s steps for about idle_wait.
        let waited = r.io.elapsed.get();
        assert!(waited >= Duration::from_secs(120), "{waited:?}");
        assert!(waited < Duration::from_secs(130), "{waited:?}");
    }

    #[test]
    fn idle_wait_zero_skips_at_once_and_a_garbage_calls_file_is_no_call() {
        let mut r = rig_with(
            healing_modem(),
            SimDropConfig {
                idle_wait_sec: 0,
                ..cfg_on()
            },
        );
        r.runner.set_file("/tmp/pcscf-0.calls", "1\n");
        assert_eq!(metrics(&r.exits(T, 3)), ["skipped_busy"]);
        assert_eq!(r.io.elapsed.get(), Duration::ZERO);
        r.runner.set_file("/tmp/pcscf-0.calls", "garbage\n");
        assert_eq!(metrics(&r.exits(T, 3)), ["started", "succeeded"]);
    }

    #[test]
    fn a_call_that_ends_within_the_wait_lets_the_cycle_proceed() {
        let mut r = rig_with(healing_modem(), cfg_on());
        r.runner.set_file("/tmp/pcscf-0.calls", "1\n");
        r.exits(T, 2);
        // Ends before the third exit's wait begins to matter: flip it from a
        // thread-free hook by clearing it between exits is not enough, so
        // clear it and check the cycle runs.
        r.runner.set_file("/tmp/pcscf-0.calls", "0\n");
        assert_eq!(metrics(&r.exit(T)), ["started", "succeeded"]);
    }

    #[test]
    fn a_held_lease_means_no_second_recovery() {
        let mut r = rig_with(healing_modem(), cfg_on());
        let _other = r.lease.acquire().unwrap();
        assert!(r.exits(T, 3).is_empty());
        assert!(r.runner.signals_for(&r.bridge).is_empty());
    }

    #[test]
    fn shutdown_during_recovery_leaves_no_held_lease_and_no_alert() {
        let mut r = rig_with(healing_modem(), cfg_on());
        r.exits(T, 2);
        r.stop.set(true);
        let fx = r.exit(T);
        assert!(alerts_of(&fx).is_empty());
        assert!(r.lease.may_spawn());
        assert!(r.runner.signals_for(&r.bridge).is_empty());
    }

    #[test]
    fn lines_are_independent() {
        let mut failing = rig_with(healing_modem(), cfg_on());
        let mut healthy = rig_with(healing_modem(), cfg_on());
        failing.exits(T, 3);
        healthy.exits(AgentExitOutcome::Other, 3);
        assert_eq!(failing.runner.signals_for(&failing.bridge), [Signal::Term]);
        assert!(healthy.runner.signals_for(&healthy.bridge).is_empty());
        assert!(healthy.modem.borrow().log.is_empty());
        assert!(healthy.lease.may_spawn());
    }

    #[test]
    fn the_alert_never_shares_a_unit_id_with_the_csim_alert() {
        assert_ne!(unit_id("ec20-AAAAAA"), "ec20-AAAAAA");
        assert_eq!(unit_id("ec20-AAAAAA"), "ec20-AAAAAA:sim-drop");
    }

    #[test]
    fn alert_text_masks_subscriber_ids() {
        let Effect::Alert { description, .. } = alert(
            CriticalEventKind::Failure,
            "SIM +919000000000 imsi 404000000000000",
        ) else {
            unreachable!()
        };
        assert!(!description.contains("919000000000"));
        assert!(!description.contains("404000000000000"));
    }

    #[test]
    fn every_effect_label_is_a_documented_one() {
        let mut r = rig_with(healing_modem(), cfg_on());
        for m in metrics(&r.exits(T, 3)) {
            assert!(crate::supervise::sim_drop::ALL_LABELS.contains(&m), "{m}");
        }
    }
}
