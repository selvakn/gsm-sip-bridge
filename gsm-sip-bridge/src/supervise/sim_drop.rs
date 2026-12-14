//! SIM-drop auto-recovery decisions for a VoWiFi line (specs/171).
//!
//! A modem that has lost its SIM answers nothing the agent asks, so the agent
//! exits with `did not answer its sync` and is restarted forever
//! ([`AgentExitOutcome::AtSyncTimeout`]). This module is the pure part of the
//! remedy: given what each agent exit looked like, when to stop waiting and
//! cycle the modem's radio, and when to stop trying and ask for a human. It
//! reads no clock and does no I/O (time and USB presence are parameters), so
//! every rule is table-tested.
//!
//! Nothing here runs unless the line's `sim_drop.enabled` is true: a disabled
//! config makes every call a no-op that changes no state.
//!
//! This is separate from, and does not replace, the always-on
//! `AT+CSIM`/stall recovery in [`super::sim_recovery`]. Its budget (a rolling
//! window with doubling backoff) is deliberately not that one's per-incident
//! `MAX_SIM_RESETS`; the two have different semantics and must not be merged.
//!
//! # Exit paths of each flag
//!
//! * `consecutive`: reset by any non-matching exit, by a registration, and when
//!   an attempt begins; dropped with the thread on shutdown.
//! * `alert_raised`: set by the caller once the alert has been fired, cleared
//!   only by a registration (never by a timeout). A supervisor restart rebuilds
//!   it `false`, and the `CRITICAL_EVENT_ACTIVE` gauge starts at 0 with it.
//! * `escalated`: only de-duplicates a repeated `Escalate` for the same reason;
//!   cleared when an attempt begins or the line registers.
//! * `failures_in_a_row`: attempts since the line last registered. A cycle that
//!   "worked" but left the line down still backs the next attempt off, so it is
//!   cleared by a registration, never by a cycle returning.

use crate::config::SimDropConfig;
use crate::supervise::sim_recovery::AgentExitOutcome;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Why recovery stopped without cycling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalateReason {
    /// The modem's tty node is gone: a hardware or USB fault no radio cycle fixes.
    UsbAbsent,
    /// `max_attempts` attempts already ran inside the window.
    CapReached,
}

/// What the caller should do after one agent exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Below the threshold, backing off, or disabled: do nothing new.
    Wait,
    /// Take the lease and run the procedure.
    Attempt,
    /// Alert; do not cycle. Returned once per reason until an attempt or a
    /// registration.
    Escalate(EscalateReason),
}

/// Why a radio cycle did not leave the modem usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailReason {
    SimNotReady,
    NotAttached,
    Timeout,
    PortLost,
    PortBusy,
    /// The modem answered `ERROR` or `+CME ERROR` to an `AT+CFUN` command.
    RadioRefused,
}

/// How one attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// SIM ready and attached to the network.
    Succeeded,
    Failed(FailReason),
    /// `AT+CPIN?` said READY: the SIM is fine, so the radio was not cycled.
    SkippedSimReady,
    /// A call kept the line busy for the whole `idle_wait`.
    SkippedBusy,
    /// Shutdown during the attempt.
    Interrupted,
}

/// The `outcome` label of `gsm_sip_bridge_sim_drop_recovery_total` for an
/// attempt that ended. Exhaustive on purpose: a new variant must pick a label.
pub fn attempt_label(outcome: AttemptOutcome) -> &'static str {
    match outcome {
        AttemptOutcome::Succeeded => "succeeded",
        AttemptOutcome::Failed(FailReason::SimNotReady) => "failed_sim_not_ready",
        AttemptOutcome::Failed(FailReason::NotAttached) => "failed_not_attached",
        AttemptOutcome::Failed(FailReason::Timeout) => "failed_timeout",
        AttemptOutcome::Failed(FailReason::PortLost | FailReason::PortBusy) => "failed_port",
        AttemptOutcome::Failed(FailReason::RadioRefused) => "failed_radio_refused",
        AttemptOutcome::SkippedSimReady => "skipped_sim_ready",
        AttemptOutcome::SkippedBusy => "skipped_busy",
        // Not a result: shutdown is not counted.
        AttemptOutcome::Interrupted => "interrupted",
    }
}

/// The `outcome` label for an escalation.
pub fn escalate_label(reason: EscalateReason) -> &'static str {
    match reason {
        EscalateReason::UsbAbsent => "escalated_usb_absent",
        EscalateReason::CapReached => "escalated_cap",
    }
}

/// The label emitted when an attempt starts.
pub const STARTED_LABEL: &str = "started";

/// Every `outcome` label value, for the documented list and its test.
pub const ALL_LABELS: [&str; 11] = [
    STARTED_LABEL,
    "succeeded",
    "failed_sim_not_ready",
    "failed_not_attached",
    "failed_timeout",
    "failed_port",
    "failed_radio_refused",
    "skipped_sim_ready",
    "skipped_busy",
    "escalated_usb_absent",
    "escalated_cap",
];

impl AttemptOutcome {
    /// The exit status `vowifi-sim-cycle` reports this outcome with.
    pub fn exit_code(self) -> u8 {
        match self {
            AttemptOutcome::Succeeded => 0,
            AttemptOutcome::SkippedSimReady => 10,
            AttemptOutcome::SkippedBusy => 11,
            AttemptOutcome::Interrupted => 12,
            AttemptOutcome::Failed(FailReason::SimNotReady) => 20,
            AttemptOutcome::Failed(FailReason::NotAttached) => 21,
            AttemptOutcome::Failed(FailReason::Timeout) => 22,
            AttemptOutcome::Failed(FailReason::PortLost) => 23,
            AttemptOutcome::Failed(FailReason::PortBusy) => 24,
            AttemptOutcome::Failed(FailReason::RadioRefused) => 25,
        }
    }

    /// The inverse of [`Self::exit_code`]. Anything else (a crash, a signal,
    /// a missing status) is a failure to answer.
    pub fn from_exit_code(code: Option<i32>) -> Self {
        match code {
            Some(0) => AttemptOutcome::Succeeded,
            Some(10) => AttemptOutcome::SkippedSimReady,
            Some(11) => AttemptOutcome::SkippedBusy,
            Some(12) => AttemptOutcome::Interrupted,
            Some(20) => AttemptOutcome::Failed(FailReason::SimNotReady),
            Some(21) => AttemptOutcome::Failed(FailReason::NotAttached),
            Some(23) => AttemptOutcome::Failed(FailReason::PortLost),
            Some(24) => AttemptOutcome::Failed(FailReason::PortBusy),
            Some(25) => AttemptOutcome::Failed(FailReason::RadioRefused),
            _ => AttemptOutcome::Failed(FailReason::Timeout),
        }
    }

    /// Whether the alert should be raised for this outcome (`failed_*`).
    pub fn is_failure(self) -> bool {
        matches!(self, AttemptOutcome::Failed(_))
    }
}

/// Per-line state, owned by the line's agent thread.
#[derive(Debug, Default, Clone)]
pub struct SimDropState {
    consecutive: u32,
    attempts: VecDeque<Instant>,
    failures_in_a_row: u32,
    last_attempt: Option<Instant>,
    alert_raised: bool,
    escalated: Option<EscalateReason>,
}

impl SimDropState {
    pub fn consecutive(&self) -> u32 {
        self.consecutive
    }

    pub fn failures_in_a_row(&self) -> u32 {
        self.failures_in_a_row
    }

    pub fn alert_raised(&self) -> bool {
        self.alert_raised
    }

    /// Attempts that still count against the cap at `now`.
    pub fn attempts_in_window(&mut self, cfg: &SimDropConfig, now: Instant) -> usize {
        self.prune(cfg, now);
        self.attempts.len()
    }

    /// The caller fired the alert (or decided not to): remember it so a
    /// repeat does not fire again until a registration.
    pub fn set_alert_raised(&mut self) {
        self.alert_raised = true;
    }

    fn prune(&mut self, cfg: &SimDropConfig, now: Instant) {
        let window = Duration::from_secs(cfg.window_sec);
        while let Some(&oldest) = self.attempts.front() {
            if now.saturating_duration_since(oldest) >= window {
                self.attempts.pop_front();
            } else {
                break;
            }
        }
    }

    /// The gap required after the newest attempt.
    fn gap(&self, cfg: &SimDropConfig) -> Duration {
        let window = Duration::from_secs(cfg.window_sec);
        if self.failures_in_a_row == 0 {
            return Duration::ZERO;
        }
        let exp = (self.failures_in_a_row - 1).min(20);
        Duration::from_secs(cfg.backoff_sec.saturating_mul(1u64 << exp)).min(window)
    }

    /// Feeds one agent exit. `usb_present` is whether the modem's tty node
    /// exists; it only matters once the threshold is reached.
    pub fn on_exit(
        &mut self,
        cfg: &SimDropConfig,
        outcome: AgentExitOutcome,
        usb_present: bool,
        now: Instant,
    ) -> Decision {
        if !cfg.enabled {
            return Decision::Wait;
        }
        if outcome != AgentExitOutcome::AtSyncTimeout {
            self.consecutive = 0;
            return Decision::Wait;
        }
        self.consecutive = self.consecutive.saturating_add(1);
        if self.consecutive < cfg.fail_threshold {
            return Decision::Wait;
        }
        if !usb_present {
            return self.escalate(EscalateReason::UsbAbsent);
        }
        self.prune(cfg, now);
        if self.attempts.len() >= cfg.max_attempts as usize {
            return self.escalate(EscalateReason::CapReached);
        }
        if let Some(last) = self.last_attempt {
            if now.saturating_duration_since(last) < self.gap(cfg) {
                return Decision::Wait;
            }
        }
        Decision::Attempt
    }

    fn escalate(&mut self, reason: EscalateReason) -> Decision {
        if self.escalated == Some(reason) {
            Decision::Wait
        } else {
            self.escalated = Some(reason);
            Decision::Escalate(reason)
        }
    }

    /// An attempt starts: it counts against the cap from here.
    pub fn begin_attempt(&mut self, now: Instant) {
        self.attempts.push_back(now);
        self.last_attempt = Some(now);
        self.consecutive = 0;
        self.escalated = None;
    }

    /// An attempt ended. Anything but a shutdown backs the next one off until
    /// the line registers.
    pub fn finish_attempt(&mut self, outcome: AttemptOutcome) {
        if outcome != AttemptOutcome::Interrupted {
            self.failures_in_a_row = self.failures_in_a_row.saturating_add(1);
        }
    }

    /// The line registered. Does not clear `attempts`: the cap is a rolling
    /// window, so a line that keeps dropping is still bounded.
    pub fn on_registered(&mut self) {
        self.consecutive = 0;
        self.failures_in_a_row = 0;
        self.alert_raised = false;
        self.escalated = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> SimDropConfig {
        SimDropConfig {
            enabled: true,
            fail_threshold: 3,
            radio_off_sec: 4,
            ready_timeout_sec: 60,
            max_attempts: 3,
            window_sec: 3600,
            backoff_sec: 60,
            idle_wait_sec: 120,
        }
    }

    const T: AgentExitOutcome = AgentExitOutcome::AtSyncTimeout;

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    fn exits(s: &mut SimDropState, c: &SimDropConfig, n: u32, now: Instant) -> Decision {
        let mut d = Decision::Wait;
        for _ in 0..n {
            d = s.on_exit(c, T, true, now);
        }
        d
    }

    #[test]
    fn below_threshold_waits_and_at_threshold_attempts() {
        let (c, now) = (cfg(), Instant::now());
        let mut s = SimDropState::default();
        assert_eq!(s.on_exit(&c, T, true, now), Decision::Wait);
        assert_eq!(s.on_exit(&c, T, true, now), Decision::Wait);
        assert_eq!(s.on_exit(&c, T, true, now), Decision::Attempt);
    }

    #[test]
    fn usb_absent_escalates_once_and_never_attempts() {
        let (c, now) = (cfg(), Instant::now());
        let mut s = SimDropState::default();
        s.on_exit(&c, T, false, now);
        s.on_exit(&c, T, false, now);
        assert_eq!(
            s.on_exit(&c, T, false, now),
            Decision::Escalate(EscalateReason::UsbAbsent)
        );
        assert_eq!(s.on_exit(&c, T, false, now), Decision::Wait);
        assert_eq!(s.attempts_in_window(&c, now), 0);
        // The node comes back: it attempts.
        assert_eq!(s.on_exit(&c, T, true, now), Decision::Attempt);
    }

    #[test]
    fn a_non_matching_exit_resets_the_count() {
        let (c, now) = (cfg(), Instant::now());
        let mut s = SimDropState::default();
        exits(&mut s, &c, 2, now);
        assert_eq!(s.consecutive(), 2);
        assert_eq!(
            s.on_exit(&c, AgentExitOutcome::Other, true, now),
            Decision::Wait
        );
        assert_eq!(s.consecutive(), 0);
        assert_eq!(exits(&mut s, &c, 2, now), Decision::Wait);
    }

    #[test]
    fn backoff_doubles_per_failed_attempt() {
        let (c, t0) = (cfg(), Instant::now());
        let mut s = SimDropState::default();
        assert_eq!(exits(&mut s, &c, 3, t0), Decision::Attempt);
        s.begin_attempt(t0);
        s.finish_attempt(AttemptOutcome::Failed(FailReason::SimNotReady));
        // Gap after the first failure is `backoff` (60 s).
        assert_eq!(exits(&mut s, &c, 3, at(t0, 59)), Decision::Wait);
        assert_eq!(s.on_exit(&c, T, true, at(t0, 60)), Decision::Attempt);
        s.begin_attempt(at(t0, 60));
        s.finish_attempt(AttemptOutcome::Failed(FailReason::SimNotReady));
        // Then twice that: 120 s after the second attempt.
        assert_eq!(exits(&mut s, &c, 3, at(t0, 60 + 119)), Decision::Wait);
        assert_eq!(s.on_exit(&c, T, true, at(t0, 60 + 120)), Decision::Attempt);
    }

    #[test]
    fn the_cap_is_checked_at_cap_minus_one_cap_and_cap_plus_one() {
        let c = SimDropConfig {
            backoff_sec: 5,
            ..cfg()
        };
        let t0 = Instant::now();
        let mut s = SimDropState::default();
        let mut now = t0;
        for i in 0..3 {
            assert_eq!(exits(&mut s, &c, 3, now), Decision::Attempt, "attempt {i}");
            s.begin_attempt(now);
            s.finish_attempt(AttemptOutcome::Failed(FailReason::Timeout));
            now += Duration::from_secs(5 * (1 << i));
        }
        assert_eq!(s.attempts_in_window(&c, now), 3);
        assert_eq!(
            exits(&mut s, &c, 3, now),
            Decision::Escalate(EscalateReason::CapReached)
        );
        // Further exits do not re-escalate.
        assert_eq!(exits(&mut s, &c, 3, now), Decision::Wait);
    }

    #[test]
    fn the_window_edge_and_automatic_rearm() {
        let c = SimDropConfig {
            max_attempts: 1,
            backoff_sec: 5,
            window_sec: 100,
            ..cfg()
        };
        let t0 = Instant::now();
        let mut s = SimDropState::default();
        assert_eq!(exits(&mut s, &c, 3, t0), Decision::Attempt);
        s.begin_attempt(t0);
        s.finish_attempt(AttemptOutcome::Failed(FailReason::Timeout));
        assert_eq!(
            exits(&mut s, &c, 3, at(t0, 99)),
            Decision::Escalate(EscalateReason::CapReached)
        );
        s.set_alert_raised();
        // Exactly `window` old no longer counts: one more attempt, automatically.
        assert_eq!(exits(&mut s, &c, 3, at(t0, 100)), Decision::Attempt);
        assert!(s.alert_raised(), "alert stays raised until registration");
    }

    #[test]
    fn registration_clears_everything_but_the_attempt_window() {
        let (c, t0) = (cfg(), Instant::now());
        let mut s = SimDropState::default();
        exits(&mut s, &c, 3, t0);
        s.begin_attempt(t0);
        s.finish_attempt(AttemptOutcome::Failed(FailReason::NotAttached));
        s.set_alert_raised();
        s.on_exit(&c, T, true, t0);
        s.on_registered();
        assert_eq!(s.consecutive(), 0);
        assert_eq!(s.failures_in_a_row(), 0);
        assert!(!s.alert_raised());
        assert_eq!(s.attempts_in_window(&c, t0), 1);
    }

    #[test]
    fn a_cycle_that_succeeds_but_leaves_the_line_down_keeps_backing_off() {
        let (c, t0) = (cfg(), Instant::now());
        let mut s = SimDropState::default();
        exits(&mut s, &c, 3, t0);
        s.begin_attempt(t0);
        s.finish_attempt(AttemptOutcome::Succeeded);
        assert_eq!(s.failures_in_a_row(), 1);
        assert_eq!(exits(&mut s, &c, 3, at(t0, 10)), Decision::Wait);
    }

    #[test]
    fn an_interrupted_attempt_does_not_back_off() {
        let (c, t0) = (cfg(), Instant::now());
        let mut s = SimDropState::default();
        s.begin_attempt(t0);
        s.finish_attempt(AttemptOutcome::Interrupted);
        assert_eq!(s.failures_in_a_row(), 0);
        assert_eq!(exits(&mut s, &c, 3, at(t0, 1)), Decision::Attempt);
    }

    #[test]
    fn disabled_never_acts_and_never_changes_state() {
        let c = SimDropConfig {
            enabled: false,
            ..cfg()
        };
        let now = Instant::now();
        let mut s = SimDropState::default();
        for _ in 0..50 {
            assert_eq!(s.on_exit(&c, T, false, now), Decision::Wait);
        }
        assert_eq!(s.consecutive(), 0);
        assert_eq!(s.attempts_in_window(&c, now), 0);
    }

    #[test]
    fn backoff_is_capped_at_the_window() {
        let c = SimDropConfig {
            backoff_sec: 3600,
            window_sec: 60,
            max_attempts: 10,
            ..cfg()
        };
        let s = SimDropState {
            failures_in_a_row: 12,
            ..Default::default()
        };
        assert_eq!(s.gap(&c), Duration::from_secs(60));
    }

    #[test]
    fn exit_codes_round_trip_and_unknowns_are_a_timeout() {
        for o in [
            AttemptOutcome::Succeeded,
            AttemptOutcome::SkippedSimReady,
            AttemptOutcome::SkippedBusy,
            AttemptOutcome::Interrupted,
            AttemptOutcome::Failed(FailReason::SimNotReady),
            AttemptOutcome::Failed(FailReason::NotAttached),
            AttemptOutcome::Failed(FailReason::Timeout),
            AttemptOutcome::Failed(FailReason::PortLost),
            AttemptOutcome::Failed(FailReason::PortBusy),
            AttemptOutcome::Failed(FailReason::RadioRefused),
        ] {
            assert_eq!(
                AttemptOutcome::from_exit_code(Some(i32::from(o.exit_code()))),
                o
            );
        }
        let timeout = AttemptOutcome::Failed(FailReason::Timeout);
        assert_eq!(AttemptOutcome::from_exit_code(None), timeout);
        assert_eq!(AttemptOutcome::from_exit_code(Some(137)), timeout);
        assert_eq!(AttemptOutcome::from_exit_code(Some(1)), timeout);
    }

    /// Every label is distinct and the documented list is complete.
    #[test]
    fn labels_are_distinct_and_cover_every_outcome() {
        let mut seen = vec![STARTED_LABEL];
        for o in [
            AttemptOutcome::Succeeded,
            AttemptOutcome::Failed(FailReason::SimNotReady),
            AttemptOutcome::Failed(FailReason::NotAttached),
            AttemptOutcome::Failed(FailReason::Timeout),
            AttemptOutcome::Failed(FailReason::PortLost),
            AttemptOutcome::Failed(FailReason::RadioRefused),
            AttemptOutcome::SkippedSimReady,
            AttemptOutcome::SkippedBusy,
        ] {
            seen.push(attempt_label(o));
        }
        seen.push(escalate_label(EscalateReason::UsbAbsent));
        seen.push(escalate_label(EscalateReason::CapReached));
        seen.sort_unstable();
        seen.dedup();
        let mut all = ALL_LABELS.to_vec();
        all.sort_unstable();
        assert_eq!(seen, all);
        assert_eq!(
            attempt_label(AttemptOutcome::Failed(FailReason::PortBusy)),
            "failed_port"
        );
    }
}
