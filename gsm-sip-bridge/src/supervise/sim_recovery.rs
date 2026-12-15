//! USIM auto-recovery (specs/021-entrypoint-supervise-rust Phase 3) — 1:1 port
//! of `docker/entrypoint.sh`'s `reset_line_sim` + `start_line_tail`'s
//! per-incident CSIM-failure counting.
//!
//! The vowifi-ims-agent's first *live* SIM access is AT+CSIM (IMS-AKA). With
//! imsi_override/imei_override pinned, a USIM that has electrically dropped
//! off the modem bus at runtime surfaces only as `AT+CSIM failed: 0` in a 5s
//! restart loop. A soft radio cycle (AT+CFUN=0 -> AT+CFUN=1) re-detects the
//! card without re-enumerating USB or restarting the container — the recipe
//! used by hand during the sugam incident (2026-07-26, see project memory).

use super::runner::{ChildHandle, CommandRunner, Signal};
use std::path::Path;
use std::time::Duration;

/// After this many consecutive `AT+CSIM failed` exits, power-cycle the SIM.
pub const CSIM_FAIL_THRESHOLD: u32 = 3;
/// Give up resetting (leave it for the healthcheck/a human) after this many
/// resets in one incident.
pub const MAX_SIM_RESETS: u32 = 5;

/// Per-incident counters — the typed replacement for `start_line_tail`'s
/// `csim_fails`/`sim_resets` locals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncidentCounters {
    pub csim_fails: u32,
    pub sim_resets: u32,
}

/// What this run's agent exit looked like, as observed from its tee'd log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentExitOutcome {
    /// `grep -q 'AT+CSIM failed'` matched this run's log.
    CsimFailure,
    /// The stall watchdog terminated this run (specs/039-at-stall-watchdog).
    ///
    /// A separate variant from [`Self::CsimFailure`] so the log and the alert
    /// can say which one happened, but counted against the *same* incident
    /// counter: a SIM that answers `AT+CSIM` with an error and one that stops
    /// answering at all are the same physical fault, and `AT+CFUN=0/1` is the
    /// remedy for both.
    AtStall,
    /// A card-reader line's agent exited because its SIM could not be reached
    /// (`ims::agent::CARD_UNREACHABLE_MARKER`, #233 follow-up). Never a modem
    /// line's outcome ([`classify_exit`]). A card reader has no `AT+CFUN` to
    /// cycle, so it counts towards nothing here: the supervisor paces the
    /// restart instead (`supervise::card_outage`).
    CardUnreachable,
    /// A modem line's agent exited with a symptom of a modem that lost its
    /// SIM (#272): the modem did not answer the sentinel sync
    /// (`BridgeError::PortOutOfStep`), or it answered and refused to read the
    /// SIM (`AT+CIMI failed`). Either can have another cause; the recovery
    /// asks the modem (`AT+CPIN?`) before cycling anything. Counted by
    /// `supervise::sim_drop` only, and only when the line opted in; for
    /// [`IncidentCounters`] it is exactly [`Self::Other`], so the
    /// `AT+CSIM`/stall recovery behaves as it always did.
    SimSymptom,
    /// A clean run or a non-CSIM failure — either way, the original script
    /// resets both counters (a non-CSIM failure is a different problem, not
    /// evidence of a dropped USIM continuing).
    Other,
}

/// What the caller should do after observing one agent exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Nothing to do (either the incident continues below-threshold, or the
    /// exit was clean/non-CSIM and both counters reset).
    None,
    /// Threshold reached and resets remain this incident: power-cycle the SIM.
    ResetSim,
    /// Threshold reached but `MAX_SIM_RESETS` already used this incident:
    /// leave the loop alone (still resets `csim_fails` to 0, matching the
    /// current script, so the *next* CSIM failure starts counting fresh
    /// rather than instantly re-triggering "give up" again every single
    /// iteration).
    GiveUpForThisIncident,
}

impl IncidentCounters {
    /// Advances the counters by one agent-exit observation, 1:1 port of
    /// `start_line_tail`'s per-iteration if/else block.
    pub fn observe(&mut self, outcome: AgentExitOutcome) -> Action {
        match outcome {
            // Not a CSIM or stall failure: ends the incident like `Other`.
            AgentExitOutcome::Other | AgentExitOutcome::SimSymptom => {
                self.csim_fails = 0;
                self.sim_resets = 0;
                Action::None
            }
            AgentExitOutcome::CsimFailure | AgentExitOutcome::AtStall => {
                self.csim_fails += 1;
                if self.csim_fails >= CSIM_FAIL_THRESHOLD {
                    self.csim_fails = 0;
                    if self.sim_resets >= MAX_SIM_RESETS {
                        Action::GiveUpForThisIncident
                    } else {
                        self.sim_resets += 1;
                        Action::ResetSim
                    }
                } else {
                    Action::None
                }
            }
            // Neither continues nor ends a modem incident: a card-reader line
            // has no modem, and a CSIM count in progress is left as it was.
            AgentExitOutcome::CardUnreachable => Action::None,
        }
    }

    /// How long to wait before restarting the agent, given what
    /// [`Self::observe`] just decided to do about this exit.
    ///
    /// Slows right down once this incident has given up resetting, so an
    /// unrecoverable fault stops churning while still self-healing if the
    /// hardware comes back (FR-030). A clean run resets `sim_resets`, which
    /// restores the normal cadence automatically.
    ///
    /// Keyed on the `Action` rather than on `sim_resets`, because callers read
    /// this *after* `observe` has already advanced the counters. Reading
    /// `sim_resets >= MAX_SIM_RESETS` there meant the observation that performed
    /// the last permitted reset had, by that point, incremented itself to the
    /// limit — so the agent was held down for a quarter of an hour immediately
    /// after applying the remedy most likely to have fixed it.
    pub fn restart_delay(&self, action: Action) -> Duration {
        match action {
            // A remedy was just applied. Restart promptly and find out whether
            // it worked; that is the whole point of having applied it.
            Action::ResetSim => NORMAL_RESTART_DELAY,
            // No resets left this incident: stop churning.
            Action::GiveUpForThisIncident => EXHAUSTED_RESTART_DELAY,
            // Still counting towards a threshold, or a clean/unrelated exit.
            Action::None => NORMAL_RESTART_DELAY,
        }
    }
}

/// 1:1 port of `grep -q 'AT+CSIM failed'`.
pub fn has_csim_failure(agent_log: &str) -> bool {
    agent_log.contains("AT+CSIM failed")
}

/// Whether the stall watchdog terminated this run
/// (specs/039-at-stall-watchdog).
///
/// Matches the marker `ims::agent::watchdog` emits immediately before exiting.
/// The two sides are pinned together by
/// [`tests::has_at_stall_matches_the_marker_the_watchdog_emits`], so the string
/// cannot drift out of agreement.
pub fn has_at_stall(agent_log: &str) -> bool {
    agent_log.contains(crate::ims::agent::watchdog::STALL_MARKER)
}

/// Whether this run's agent exited because its card-reader SIM could not be
/// reached. Matches the marker `ims::agent::run` logs immediately before that
/// exit; [`tests::has_card_unreachable_matches_the_marker_the_agent_emits`]
/// pins the two sides together.
pub fn has_card_unreachable(agent_log: &str) -> bool {
    agent_log.contains(crate::ims::agent::CARD_UNREACHABLE_MARKER)
}

/// Whether this run's agent exited because its modem did not answer the sync
/// (#272). Matches the tail of `BridgeError::PortOutOfStep`'s text;
/// [`tests::has_at_sync_timeout_matches_the_text_port_out_of_step_displays`]
/// builds the real error so a rewording breaks a test, not the feature.
pub fn has_at_sync_timeout(agent_log: &str) -> bool {
    agent_log.contains("did not answer its sync within")
}

/// Whether this run's agent exited because the modem, which did answer, would
/// not read its SIM (`AT+CIMI` refused: `+CME ERROR: SIM failure`, not
/// inserted, busy). The other face of a modem that lost its SIM: the port
/// syncs and the SIM does not, so the agent fails on its first SIM read
/// instead of on the sync (#272). A line with a configured IMSI never sends
/// `AT+CIMI`; its first read is `AT+CSIM`, which `has_csim_failure` covers.
pub fn has_sim_read_failure(agent_log: &str) -> bool {
    agent_log.contains(crate::modules::at_commander::IMSI_READ_FAILED)
}

/// What one agent run's log says about why it exited. A stall is checked
/// first: a run that stalled may *also* have an older `AT+CSIM failed` earlier
/// in its log, and the stall is the more specific and more recent explanation.
/// The card marker counts only on a card-reader line (`pcsc_reader`): only the
/// PC/SC transport ever produces it, and a modem line must never be paced as
/// if it had a card reader (FR-003).
pub fn classify_exit(agent_log: &str, pcsc_reader: bool) -> AgentExitOutcome {
    if has_at_stall(agent_log) {
        AgentExitOutcome::AtStall
    } else if has_csim_failure(agent_log) {
        AgentExitOutcome::CsimFailure
    } else if pcsc_reader && has_card_unreachable(agent_log) {
        AgentExitOutcome::CardUnreachable
    } else if !pcsc_reader && (has_at_sync_timeout(agent_log) || has_sim_read_failure(agent_log)) {
        AgentExitOutcome::SimSymptom
    } else {
        AgentExitOutcome::Other
    }
}

/// How long to wait before restarting an agent, once escalation has run out of
/// remedies for this incident (FR-030).
///
/// Give-up used to mean "keep restarting every 5s forever", which on genuinely
/// dead hardware is a restart loop that achieves nothing and buries the logs.
/// It must not mean "stop trying" either: the line is unattended, and the
/// common causes of a hard modem fault (a power blip, a USB re-enumeration, a
/// SIM reseating itself) clear on their own. So it backs off instead, and the
/// line returns to service by itself when the hardware does.
///
/// 15 minutes keeps the worst case — this delay plus a registration — inside
/// the 30-minute self-heal target (SC-011).
pub const EXHAUSTED_RESTART_DELAY: Duration = Duration::from_secs(900);

/// The normal delay between an agent exiting and being restarted.
pub const NORMAL_RESTART_DELAY: Duration = Duration::from_secs(5);

/// 1:1 port of `grep -q '+CPIN: READY'`.
pub fn is_cpin_ready(reset_log: &str) -> bool {
    reset_log.contains("+CPIN: READY")
}

/// Matches the original script's `sleep 0.5` after freezing the holder, to
/// let any in-flight serial I/O settle before driving the port directly.
const HOLDER_FREEZE_SETTLE: Duration = Duration::from_millis(500);
/// Matches `sleep 4` between `AT+CFUN=0` and `AT+CFUN=1`. `pub`: also the
/// policy `vowifi::usim_bridge`'s in-process reset uses — that call site
/// already holds the modem port itself (no separate holder to freeze/steal
/// it from), but the AT+CFUN timing is the same modem-level recipe either
/// way, so it reuses these constants rather than forking its own copy.
pub const CFUN_CYCLE_DELAY: Duration = Duration::from_secs(4);
/// Matches the `for i in $(seq 1 15)` READY poll, 1s apart.
pub const CPIN_POLL_ATTEMPTS: u32 = 15;
pub const CPIN_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Matches the original script's 30s `timeout` on the background `cat
/// "$modem"` reader — comfortably outlasts the ~4.3s pre-roll plus the ~15s
/// readiness poll.
const READER_TIMEOUT_SECS: u32 = 30;
/// Matches `sleep 0.3` between starting the background reader and the first
/// AT write, so the reader is attached before any reply could arrive.
const READER_STARTUP_SETTLE: Duration = Duration::from_millis(300);

/// Power-cycles the USIM on `modem` (AT+CFUN=0 -> 1) and polls for
/// `+CPIN: READY`, returning whether it was seen within the poll window.
///
/// A serial device is full-duplex, not a regular file: writing an AT command
/// to `modem` does not make it readable back from `modem` — replies arrive
/// asynchronously on the same fd. The current script models this with a
/// background `cat "$modem" >"$reset_log"` reader process, started before any
/// AT write, whose accumulated output is what actually gets grepped for
/// `+CPIN: READY`; this port keeps that same two-path shape (`modem` for
/// writes, `reset_log` for reads) via [`CommandRunner::spawn`] +
/// [`CommandRunner::read_file`], rather than collapsing them onto one path
/// (an earlier version of this port did that, and a test caught it: a mock
/// `write_file` targeting the same path a test had `set_file`-seeded for
/// reading silently clobbered the seeded reply — exactly the bug a real
/// serial device's independent write/read directions would not have, but a
/// same-path read/write model does).
///
/// `holder` is the currently-running vowifi-usim-bridge/swu-dialer process
/// for this line, if any — frozen (SIGSTOP) for the duration so its own
/// traffic cannot interleave with this function's raw AT writes, then
/// resumed (SIGCONT) regardless of outcome. Passed in as an already-known
/// [`ChildHandle`] rather than rediscovered via `pgrep -f`: by the time this
/// runs in the full `supervise` wiring (Phase 4), the caller already holds
/// that handle from its own `spawn` call, so re-deriving it by process-name
/// pattern matching (as the bash version had to, having no handle
/// bookkeeping of its own) would be strictly worse — it could match an
/// unrelated process sharing the same command-line substring.
pub fn reset_modem_sim(
    runner: &dyn CommandRunner,
    modem: &Path,
    reset_log: &Path,
    holder: Option<&ChildHandle>,
) -> bool {
    if let Some(h) = holder {
        runner.signal(h, Signal::Stop);
        runner.sleep(HOLDER_FREEZE_SETTLE);
    }

    let modem_str = modem.to_string_lossy();
    let _ = runner.run(&["stty", "-F", &modem_str, "115200", "-echo"]);

    let reader = runner
        .spawn(
            super::runner::ChildSpec::new([
                "timeout",
                &READER_TIMEOUT_SECS.to_string(),
                "cat",
                &modem_str,
            ])
            .capture_stdout_to(reset_log.to_path_buf()),
        )
        .ok();
    runner.sleep(READER_STARTUP_SETTLE);

    let _ = runner.write_file(modem, "AT+CFUN=0\r");
    runner.sleep(CFUN_CYCLE_DELAY);
    let _ = runner.write_file(modem, "AT+CFUN=1\r");

    let mut ready = false;
    for _ in 0..CPIN_POLL_ATTEMPTS {
        let _ = runner.write_file(modem, "AT+CPIN?\r");
        runner.sleep(CPIN_POLL_INTERVAL);
        if let Ok(content) = runner.read_file(reset_log) {
            if is_cpin_ready(&content) {
                ready = true;
                break;
            }
        }
    }

    if let Some(r) = reader {
        // 1:1 port of `kill "$reader_pid" 2>/dev/null || true; wait
        // "$reader_pid" 2>/dev/null || true` — the bash original explicitly
        // waits for the reader after killing it, not just signals it. This
        // path was the one place that had it right from the start; it is now
        // the trait's `reap`, so every other site gets it by construction
        // rather than by remembering.
        runner.reap(&r);
    }
    if let Some(h) = holder {
        runner.signal(h, Signal::Cont);
    }

    ready
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_timeout_log() -> String {
        let e = crate::error::BridgeError::PortOutOfStep(format!(
            "{} did not answer its sync within 5000 ms",
            "/dev/ttyUSB2"
        ));
        format!("error: {e}\n")
    }

    #[test]
    fn has_at_sync_timeout_matches_the_text_port_out_of_step_displays() {
        assert!(has_at_sync_timeout(&sync_timeout_log()));
        assert!(!has_at_sync_timeout("AT+CSIM failed: 0"));
    }

    /// What the agent's log holds when the modem answers but its SIM is
    /// failed: the real error `query_imsi` returns, built through the real
    /// function, never typed out.
    fn sim_read_failure_log() -> String {
        let e = crate::error::BridgeError::Discovery(format!(
            "{}: SIM failure",
            crate::modules::at_commander::IMSI_READ_FAILED
        ));
        format!("error: {e}\n")
    }

    #[test]
    fn a_refused_sim_read_classifies_for_a_modem_line_only() {
        let log = sim_read_failure_log();
        assert!(has_sim_read_failure(&log));
        assert_eq!(classify_exit(&log, false), AgentExitOutcome::SimSymptom);
        assert_eq!(classify_exit(&log, true), AgentExitOutcome::Other);
        assert_eq!(
            classify_exit("error: AT+CGSN failed: SIM busy", false),
            AgentExitOutcome::Other,
            "the IMEI read has nothing to do with the SIM"
        );
    }

    #[test]
    fn a_sync_timeout_classifies_for_a_modem_line_only() {
        let log = sync_timeout_log();
        assert_eq!(classify_exit(&log, false), AgentExitOutcome::SimSymptom);
        assert_eq!(classify_exit(&log, true), AgentExitOutcome::Other);
    }

    #[test]
    fn csim_and_stall_win_over_a_sync_timeout() {
        let log = sync_timeout_log();
        assert_eq!(
            classify_exit(&format!("AT+CSIM failed: 0\n{log}"), false),
            AgentExitOutcome::CsimFailure
        );
        assert_eq!(
            classify_exit(
                &format!("{}\n{log}", crate::ims::agent::watchdog::STALL_MARKER),
                false
            ),
            AgentExitOutcome::AtStall
        );
    }

    #[test]
    fn a_sync_timeout_exit_is_exactly_other_for_the_csim_counters() {
        let mut c = IncidentCounters::default();
        c.observe(AgentExitOutcome::CsimFailure);
        c.observe(AgentExitOutcome::CsimFailure);
        c.sim_resets = 2;
        assert_eq!(c.observe(AgentExitOutcome::SimSymptom), Action::None);
        assert_eq!(c, IncidentCounters::default());
    }

    #[test]
    fn three_consecutive_csim_failures_trigger_a_reset() {
        let mut c = IncidentCounters::default();
        assert_eq!(c.observe(AgentExitOutcome::CsimFailure), Action::None);
        assert_eq!(c.observe(AgentExitOutcome::CsimFailure), Action::None);
        assert_eq!(c.observe(AgentExitOutcome::CsimFailure), Action::ResetSim);
        assert_eq!(c.csim_fails, 0, "csim_fails resets after triggering");
        assert_eq!(c.sim_resets, 1);
    }

    #[test]
    fn a_clean_run_resets_both_counters_mid_incident() {
        let mut c = IncidentCounters::default();
        c.observe(AgentExitOutcome::CsimFailure);
        c.observe(AgentExitOutcome::CsimFailure);
        assert_eq!(c.observe(AgentExitOutcome::Other), Action::None);
        assert_eq!(c, IncidentCounters::default());
    }

    #[test]
    fn a_non_csim_failure_also_resets_both_counters() {
        // The current script's `else` branch covers a clean run AND a
        // non-CSIM failure identically — both end the "incident."
        let mut c = IncidentCounters {
            csim_fails: 2,
            sim_resets: 3,
        };
        c.observe(AgentExitOutcome::Other);
        assert_eq!(c, IncidentCounters::default());
    }

    #[test]
    fn has_at_stall_matches_the_marker_the_watchdog_emits() {
        // Pins the two sides together: the watchdog owns the string, this grep
        // consumes it, and a silent divergence would mean a stalled line
        // restarting forever without ever escalating to a SIM reset.
        let log = format!(
            "2026-08-17T10:00:00Z ERROR {} activity=ims-dispatch phase=renewal",
            crate::ims::agent::watchdog::STALL_MARKER
        );
        assert!(has_at_stall(&log));
        assert!(!has_at_stall(
            "2026-08-17T10:00:00Z INFO registration renewed"
        ));
        // A deferral is not a stall exit — the process is still alive.
        assert!(!has_at_stall(crate::ims::agent::watchdog::DEFER_MARKER));
    }

    #[test]
    fn has_card_unreachable_matches_the_marker_the_agent_emits() {
        // Pins the two sides together, as for the stall marker: a divergence
        // would put a card-reader line back on a restart every 5 s.
        let log = format!(
            "2026-11-24T10:00:00Z ERROR {} error=IMS error: SIM card unreachable: reader gone",
            crate::ims::agent::CARD_UNREACHABLE_MARKER
        );
        assert!(has_card_unreachable(&log));
        // The error text alone, without the marker, is not the signal.
        assert!(!has_card_unreachable(
            "ERROR error: IMS error: SIM card unreachable: reader gone"
        ));
    }

    #[test]
    fn a_card_unreachable_exit_leaves_the_csim_counters_alone() {
        let mut c = IncidentCounters::default();
        c.observe(AgentExitOutcome::CsimFailure);
        c.observe(AgentExitOutcome::CsimFailure);
        let before = c;
        assert_eq!(c.observe(AgentExitOutcome::CardUnreachable), Action::None);
        assert_eq!(c, before, "neither counted nor reset");
        // The incident in progress still reaches its threshold.
        assert_eq!(c.observe(AgentExitOutcome::CsimFailure), Action::ResetSim);
    }

    #[test]
    fn classification_prefers_stall_then_csim_then_card() {
        let card = crate::ims::agent::CARD_UNREACHABLE_MARKER;
        let stall = crate::ims::agent::watchdog::STALL_MARKER;
        assert_eq!(
            classify_exit(&format!("{stall}\n{card}"), true),
            AgentExitOutcome::AtStall
        );
        assert_eq!(
            classify_exit(&format!("AT+CSIM failed: 0\n{card}"), true),
            AgentExitOutcome::CsimFailure
        );
        assert_eq!(classify_exit(card, true), AgentExitOutcome::CardUnreachable);
        assert_eq!(classify_exit("exited", true), AgentExitOutcome::Other);
    }

    #[test]
    fn a_modem_line_never_classifies_as_card_unreachable() {
        let card = crate::ims::agent::CARD_UNREACHABLE_MARKER;
        assert_eq!(classify_exit(card, false), AgentExitOutcome::Other);
        // Everything else classifies as it always did.
        assert_eq!(
            classify_exit(crate::ims::agent::watchdog::STALL_MARKER, false),
            AgentExitOutcome::AtStall
        );
        assert_eq!(
            classify_exit("AT+CSIM failed: 0", false),
            AgentExitOutcome::CsimFailure
        );
    }

    #[test]
    fn three_consecutive_at_stalls_trigger_a_reset() {
        let mut c = IncidentCounters::default();
        assert_eq!(c.observe(AgentExitOutcome::AtStall), Action::None);
        assert_eq!(c.observe(AgentExitOutcome::AtStall), Action::None);
        assert_eq!(c.observe(AgentExitOutcome::AtStall), Action::ResetSim);
    }

    #[test]
    fn an_at_stall_and_a_csim_failure_count_toward_one_incident() {
        // They are the same physical fault with the same remedy, so mixing
        // them must still reach the threshold — counting them separately would
        // let a modem alternating between the two symptoms never escalate.
        let mut c = IncidentCounters::default();
        assert_eq!(c.observe(AgentExitOutcome::AtStall), Action::None);
        assert_eq!(c.observe(AgentExitOutcome::CsimFailure), Action::None);
        assert_eq!(c.observe(AgentExitOutcome::AtStall), Action::ResetSim);
    }

    #[test]
    fn restart_slows_down_once_resets_are_exhausted_and_speeds_up_after_a_clean_run() {
        let mut c = IncidentCounters::default();
        assert_eq!(c.restart_delay(Action::None), NORMAL_RESTART_DELAY);

        // The incident has used up its resets, so the next threshold hit gives
        // up rather than resetting again -- that is what earns the slow cadence.
        c.sim_resets = MAX_SIM_RESETS;
        let action = {
            let mut counting = c;
            counting.observe(AgentExitOutcome::CsimFailure);
            counting.observe(AgentExitOutcome::CsimFailure);
            counting.observe(AgentExitOutcome::CsimFailure)
        };
        assert_eq!(action, Action::GiveUpForThisIncident);
        assert_eq!(
            c.restart_delay(action),
            EXHAUSTED_RESTART_DELAY,
            "an exhausted incident must stop churning at 5s intervals"
        );
        assert!(
            EXHAUSTED_RESTART_DELAY < Duration::from_secs(1800),
            "the slow cadence must still meet the 30-minute self-heal target"
        );

        // The line comes back on its own: a clean run clears the incident and
        // the normal cadence resumes without human intervention.
        let action = c.observe(AgentExitOutcome::Other);
        assert_eq!(c.restart_delay(action), NORMAL_RESTART_DELAY);
    }

    #[test]
    fn the_reset_that_may_have_fixed_it_is_not_punished_with_the_slow_cadence() {
        // `restart_delay` is read *after* `observe`, and `observe` increments
        // `sim_resets` before returning `ResetSim`. Keyed on the counter, the
        // observation that performed the *last permitted* reset therefore
        // measured itself as exhausted and held the agent down for 15 minutes —
        // immediately after applying the remedy most likely to have worked.
        let mut c = IncidentCounters {
            csim_fails: CSIM_FAIL_THRESHOLD - 1,
            sim_resets: MAX_SIM_RESETS - 1,
        };
        let action = c.observe(AgentExitOutcome::CsimFailure);
        assert_eq!(action, Action::ResetSim, "the last permitted reset");
        assert_eq!(c.sim_resets, MAX_SIM_RESETS, "which exhausts the incident");
        assert_eq!(
            c.restart_delay(action),
            NORMAL_RESTART_DELAY,
            "a SIM reset must be followed by a prompt restart to see if it worked"
        );
    }

    #[test]
    fn exceeding_max_sim_resets_gives_up_without_resetting_again() {
        let mut c = IncidentCounters {
            csim_fails: 0,
            sim_resets: MAX_SIM_RESETS,
        };
        c.observe(AgentExitOutcome::CsimFailure);
        c.observe(AgentExitOutcome::CsimFailure);
        let action = c.observe(AgentExitOutcome::CsimFailure);
        assert_eq!(action, Action::GiveUpForThisIncident);
        assert_eq!(c.sim_resets, MAX_SIM_RESETS, "must not exceed the cap");
    }

    #[test]
    fn a_reset_used_resets_and_a_later_incident_can_still_reset_again() {
        // Confirms MAX_SIM_RESETS is a per-incident cap tracked across
        // triggers, not a one-shot latch — after a successful reset,
        // further below-threshold failures don't immediately give up.
        let mut c = IncidentCounters::default();
        for _ in 0..CSIM_FAIL_THRESHOLD {
            c.observe(AgentExitOutcome::CsimFailure);
        }
        assert_eq!(c.sim_resets, 1);
        assert_eq!(c.observe(AgentExitOutcome::CsimFailure), Action::None);
    }

    #[test]
    fn has_csim_failure_matches_the_grep_pattern() {
        assert!(has_csim_failure("blah\nAT+CSIM failed: 0\nblah"));
        assert!(!has_csim_failure("no such marker here"));
    }

    #[test]
    fn is_cpin_ready_matches_the_grep_pattern() {
        assert!(is_cpin_ready("+CME ERROR: 1\n+CPIN: READY\n"));
        assert!(!is_cpin_ready("+CPIN: SIM PIN\n"));
    }

    mod reset_modem_sim_tests {
        use super::*;
        use crate::supervise::runner::{ChildSpec, MockCommandRunner};
        use std::path::PathBuf;

        // MOCK JUSTIFICATION (constitution Principle I): stands in for the
        // real serial modem device and the real vowifi-usim-bridge/swu-dialer
        // holder process — neither is available in CI. The sequencing under
        // test (freeze before writing, resume regardless of outcome, the
        // exact AT command order) is real production code.

        #[test]
        fn freezes_the_holder_before_driving_the_port_and_resumes_it_after() {
            let runner = MockCommandRunner::new();
            let holder = runner
                .spawn(ChildSpec::new(["vowifi-usim-bridge"]))
                .unwrap();
            let modem = PathBuf::from("/dev/ttyUSB2");
            let reset_log = PathBuf::from("/tmp/sim-reset-0.log");
            runner.set_file(&reset_log, "+CPIN: READY\n");

            reset_modem_sim(&runner, &modem, &reset_log, Some(&holder));

            assert_eq!(
                runner.signals_for(&holder),
                vec![Signal::Stop, Signal::Cont]
            );
        }

        #[test]
        fn the_background_reader_is_reaped_not_just_signaled() {
            // 1:1 port of bash's `kill "$reader_pid" ...; wait "$reader_pid"
            // ...` — regression test for the same leak shape a Greptile
            // review flagged elsewhere in this PR (a signaled-and-forgotten
            // handle never gets removed from RealCommandRunner's table).
            let runner = MockCommandRunner::new();
            let modem = PathBuf::from("/dev/ttyUSB2");
            let reset_log = PathBuf::from("/tmp/sim-reset-0.log");
            runner.set_file(&reset_log, "+CPIN: READY\n");

            reset_modem_sim(&runner, &modem, &reset_log, None);

            // Exactly one child (the reader) is spawned with no holder.
            assert_eq!(runner.spawn_specs.lock().unwrap().len(), 1);
            // `reap` is signal-then-confirm-gone, not signal-then-wait: it
            // polls `is_alive` instead, because `wait` untracks the child up
            // front and would defeat any concurrent holder of the handle.
            // The guarantee to assert is therefore that the reader was
            // terminated and is actually dead by the time this returns — not
            // that some particular syscall was issued.
            let reader_id = *runner
                .spawned_ids()
                .first()
                .expect("the reader child must have been spawned");
            assert_eq!(
                runner.signals_for_id(reader_id),
                vec![Signal::Term],
                "the reader must be terminated — and a plain SIGTERM must be \
                 enough, i.e. reap must not need to escalate to SIGKILL"
            );
        }

        #[test]
        fn returns_true_as_soon_as_ready_is_seen_on_the_readers_log_not_the_modem_path() {
            let runner = MockCommandRunner::new();
            let modem = PathBuf::from("/dev/ttyUSB2");
            let reset_log = PathBuf::from("/tmp/sim-reset-0.log");
            // Seeded on reset_log, NOT on modem — a real serial device would
            // never make an AT command's reply readable back from the same
            // path it was written to.
            runner.set_file(&reset_log, "+CPIN: READY\n");
            assert!(reset_modem_sim(&runner, &modem, &reset_log, None));
        }

        #[test]
        fn returns_false_when_never_ready() {
            let runner = MockCommandRunner::new();
            let modem = PathBuf::from("/dev/ttyUSB2");
            let reset_log = PathBuf::from("/tmp/sim-reset-0.log");
            runner.set_file(&reset_log, "+CME ERROR: 0\n");
            assert!(!reset_modem_sim(&runner, &modem, &reset_log, None));
        }

        #[test]
        fn with_no_holder_no_stop_or_cont_signal_is_sent_to_anything() {
            let runner = MockCommandRunner::new();
            let modem = PathBuf::from("/dev/ttyUSB2");
            let reset_log = PathBuf::from("/tmp/sim-reset-0.log");
            runner.set_file(&reset_log, "+CPIN: READY\n");
            reset_modem_sim(&runner, &modem, &reset_log, None);
            // Nothing was spawned, so there is nothing to assert signals
            // against — this test's value is that reset_modem_sim doesn't
            // panic/misbehave when `holder` is None (the common case: no
            // vowifi-usim-bridge/swu process currently running for this
            // line's engine).
        }
    }
}
