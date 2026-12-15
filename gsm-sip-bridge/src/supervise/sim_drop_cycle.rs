//! The radio-cycle procedure for a modem that lost its SIM (specs/171).
//!
//! Runs on a line's agent thread, in the gap between an agent exit and the
//! next spawn, with the line's [`super::modem_lease::ModemLease`] held and its
//! usim-bridge stopped, so nothing else has the modem's AT port. It drives
//! the port through [`CycleIo`], whose production implementation opens it with
//! `AtCommander::open_with_timeout`. That open already runs the sentinel sync
//! before returning (#237), so a reply an earlier holder abandoned (the EC200U
//! keeps one across a close) can never be read as our first answer; every open
//! here, including the reopen after `CFUN=1`, goes through it.
//!
//! Sequence: open (synced) → `AT+CPIN?`. `READY` means the SIM is fine and
//! nothing is cycled ([`AttemptOutcome::SkippedSimReady`]). Otherwise: confirm
//! no call has started, `AT+CFUN=0`, wait `radio_off`, `AT+CFUN=1`, close,
//! reopen (the tty may re-enumerate), then poll `AT+CPIN?` for `READY` and
//! `AT+CEREG?` for a registered state until a deadline measured on the clock,
//! not on the sum of the sleeps (a poll that blocks still ends at the
//! deadline).

use super::runner::{ChildHandle, ChildPoll, ChildSpec, CommandRunner, Signal};
use super::sim_drop::{AttemptOutcome, FailReason};
use super::sim_recovery::CPIN_POLL_INTERVAL;
use crate::config::SimDropConfig;
use crate::error::{BridgeError, BridgeResult};
use crate::modules::at_commander::{AtCommander, AtResponse};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long to leave the port closed after `AT+CFUN=1` before reopening it:
/// the modem may re-enumerate its tty.
pub const REOPEN_DELAY: Duration = Duration::from_secs(2);
/// The per-command read bound for the recovery's port.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// One open, synced AT session.
pub trait AtLink {
    fn command(&mut self, cmd: &str) -> BridgeResult<AtResponse>;
}

impl AtLink for AtCommander {
    fn command(&mut self, cmd: &str) -> BridgeResult<AtResponse> {
        self.send_command(cmd)
    }
}

/// The recovery's only contact with the outside world: the port and the clock.
pub trait CycleIo {
    /// Opens the modem's AT port and proves it is in step before returning.
    fn open(&self) -> BridgeResult<Box<dyn AtLink>>;
    fn now(&self) -> Instant;
    fn sleep(&self, d: Duration);
}

/// Production [`CycleIo`]: the modem's port through `AtCommander`, real time
/// slept through the supervisor's runner.
pub struct RealCycleIo<'a> {
    pub runner: &'a dyn super::runner::CommandRunner,
    pub port: PathBuf,
}

impl CycleIo for RealCycleIo<'_> {
    fn open(&self) -> BridgeResult<Box<dyn AtLink>> {
        Ok(Box::new(AtCommander::open_with_timeout(
            &self.port,
            COMMAND_TIMEOUT,
        )?))
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, d: Duration) {
        self.runner.sleep(d);
    }
}

fn open_failure(e: &BridgeError) -> FailReason {
    match e {
        BridgeError::PortMissing(_) => FailReason::PortLost,
        BridgeError::PortBusy(_) | BridgeError::PortStranded(_) => FailReason::PortBusy,
        _ => FailReason::Timeout,
    }
}

/// Whether an `AT+CFUN` command was accepted. `send_command` returns the
/// modem's `ERROR` and `+CME ERROR` as `Ok`, so a refusal is not an `Err`.
fn cfun_accepted(r: &BridgeResult<AtResponse>) -> Result<(), FailReason> {
    match r {
        Ok(AtResponse::Ok(_)) => Ok(()),
        Ok(AtResponse::Error(_) | AtResponse::CmeError(..)) => Err(FailReason::RadioRefused),
        Err(e) => Err(open_failure(e)),
    }
}

/// Extra tries at `AT+CFUN=1` once the radio is off: leaving it off would take
/// the line down for good.
const RADIO_ON_RETRIES: u32 = 3;

/// Whether an `AT+CPIN?` reply says the SIM is ready.
fn cpin_ready(r: &BridgeResult<AtResponse>) -> bool {
    match r {
        Ok(AtResponse::Ok(lines)) => lines
            .iter()
            .any(|l| l.starts_with("+CPIN:") && l.contains("READY")),
        _ => false,
    }
}

/// Whether an `AT+CEREG?` reply says the modem is registered (home or roaming).
fn cereg_attached(r: &BridgeResult<AtResponse>) -> bool {
    let Ok(AtResponse::Ok(lines)) = r else {
        return false;
    };
    lines.iter().any(|l| {
        l.strip_prefix("+CEREG:")
            .and_then(|rest| rest.split(',').nth(1))
            .is_some_and(|stat| matches!(stat.trim(), "1" | "5"))
    })
}

/// How often a long wait looks at the stop flag.
const STOP_POLL: Duration = Duration::from_secs(1);

/// Sleeps `total`, in slices, and returns early once `stopping` is true.
fn sleep_until_stopped(io: &dyn CycleIo, total: Duration, stopping: &dyn Fn() -> bool) {
    let mut left = total;
    while !left.is_zero() && !stopping() {
        let slice = left.min(STOP_POLL);
        io.sleep(slice);
        left -= slice;
    }
}

/// Runs one attempt. `stopping` is the shutdown flag; `busy` says a call is in
/// progress and is checked immediately before the radio goes off.
pub fn run_cycle(
    io: &dyn CycleIo,
    cfg: &SimDropConfig,
    stopping: &dyn Fn() -> bool,
    busy: &dyn Fn() -> bool,
) -> AttemptOutcome {
    let mut link = match io.open() {
        Ok(l) => l,
        Err(e) => return AttemptOutcome::Failed(open_failure(&e)),
    };
    let first = link.command("AT+CPIN?");
    if first.is_err() {
        return AttemptOutcome::Failed(FailReason::Timeout);
    }
    if cpin_ready(&first) {
        return AttemptOutcome::SkippedSimReady;
    }
    if stopping() {
        return AttemptOutcome::Interrupted;
    }
    if busy() {
        return AttemptOutcome::SkippedBusy;
    }
    // A refused radio-off leaves the radio on: nothing to restore.
    if let Err(why) = cfun_accepted(&link.command("AT+CFUN=0")) {
        return AttemptOutcome::Failed(why);
    }
    // Cut short by a stop, never skipped: the radio is off now, and the code
    // below turns it back on whatever ended the wait.
    sleep_until_stopped(io, Duration::from_secs(cfg.radio_off_sec), stopping);
    // A bounded effort to turn the radio back on, whatever the modem says,
    // before any failure is reported.
    let mut radio_on = cfun_accepted(&link.command("AT+CFUN=1"));
    for _ in 0..RADIO_ON_RETRIES {
        if radio_on.is_ok() {
            break;
        }
        io.sleep(CPIN_POLL_INTERVAL);
        radio_on = cfun_accepted(&link.command("AT+CFUN=1"));
    }
    let deadline = io.now() + Duration::from_secs(cfg.ready_timeout_sec);
    drop(link);
    if let Err(why) = radio_on {
        return AttemptOutcome::Failed(why);
    }
    io.sleep(REOPEN_DELAY);

    let mut link: Option<Box<dyn AtLink>> = None;
    let mut sim_ready = false;
    let mut last_open_error: Option<FailReason> = None;
    loop {
        if stopping() {
            return AttemptOutcome::Interrupted;
        }
        if io.now() >= deadline {
            return AttemptOutcome::Failed(if sim_ready {
                FailReason::NotAttached
            } else if let Some(why) = last_open_error.filter(|_| link.is_none()) {
                why
            } else {
                FailReason::SimNotReady
            });
        }
        if link.is_none() {
            match io.open() {
                Ok(l) => link = Some(l),
                Err(e) => last_open_error = Some(open_failure(&e)),
            }
        }
        if let Some(l) = link.as_mut() {
            if !sim_ready {
                sim_ready = cpin_ready(&l.command("AT+CPIN?"));
            }
            if sim_ready {
                let reply = l.command("AT+CEREG?");
                if cereg_attached(&reply) {
                    return AttemptOutcome::Succeeded;
                }
                if reply.is_err() {
                    link = None;
                }
            }
        }
        io.sleep(CPIN_POLL_INTERVAL);
    }
}

/// What the supervisor runs an attempt through: [`InProcess`] in tests,
/// [`ChildCycle`] in production.
pub trait CycleExec {
    fn run(
        &self,
        cfg: &SimDropConfig,
        stopping: &dyn Fn() -> bool,
        busy: &dyn Fn() -> bool,
    ) -> AttemptOutcome;
    fn now(&self) -> Instant;
    fn sleep(&self, d: Duration);
}

/// Runs the procedure in this process over a [`CycleIo`].
pub struct InProcess<'a>(pub &'a dyn CycleIo);

impl CycleExec for InProcess<'_> {
    fn run(
        &self,
        cfg: &SimDropConfig,
        stopping: &dyn Fn() -> bool,
        busy: &dyn Fn() -> bool,
    ) -> AttemptOutcome {
        run_cycle(self.0, cfg, stopping, busy)
    }
    fn now(&self) -> Instant {
        self.0.now()
    }
    fn sleep(&self, d: Duration) {
        self.0.sleep(d);
    }
}

/// Slack on top of the procedure's own bounds before the child is killed.
const CHILD_GRACE_SECS: u64 = 60;

/// How long a child told to stop gets to put the radio back on and exit
/// before it is killed: a refused `AT+CFUN=1` is retried after a command
/// timeout, and the radio must not be left off by a routine container stop.
const CHILD_STOP_GRACE: Duration = Duration::from_secs(15);
const CHILD_STOP_POLL: Duration = Duration::from_millis(250);

/// Runs the procedure in a `vowifi-sim-cycle` child process.
///
/// The AT worker that opens the modem's port can be stranded in `read(2)` and
/// then holds the port's `flock` until its process exits (see
/// `modules::at_worker`). In the long-lived supervisor that would lock the
/// modem against the restarted bridge for good; in a child, killing it frees
/// the port.
pub struct ChildCycle<'a> {
    pub runner: &'a dyn CommandRunner,
    pub bin: &'a str,
    pub config_path: &'a str,
    pub port: &'a Path,
    /// The line's call-count file, which the child re-reads before `AT+CFUN=0`.
    pub calls_file: &'a Path,
}

impl ChildCycle<'_> {
    /// `SIGTERM`, a bounded wait for the child to restore the radio and
    /// leave, then `SIGKILL`. Killing it outright (what `reap` does after 5 s)
    /// would leave the radio off if the child was between `CFUN=0` and
    /// `CFUN=1`.
    fn stop(&self, handle: &ChildHandle) {
        self.runner.signal(handle, Signal::Term);
        let polls = CHILD_STOP_GRACE.as_millis() / CHILD_STOP_POLL.as_millis();
        for _ in 0..polls {
            if !self.runner.is_alive(handle) {
                return;
            }
            self.runner.sleep(CHILD_STOP_POLL);
        }
        self.runner.reap(handle);
    }
}

impl CycleExec for ChildCycle<'_> {
    fn run(
        &self,
        cfg: &SimDropConfig,
        stopping: &dyn Fn() -> bool,
        _busy: &dyn Fn() -> bool,
    ) -> AttemptOutcome {
        let spec = ChildSpec::new([
            self.bin.to_string(),
            "--config".to_string(),
            self.config_path.to_string(),
            "vowifi-sim-cycle".to_string(),
            "--modem".to_string(),
            self.port.display().to_string(),
            "--radio-off-sec".to_string(),
            cfg.radio_off_sec.to_string(),
            "--ready-timeout-sec".to_string(),
            cfg.ready_timeout_sec.to_string(),
            "--calls-file".to_string(),
            self.calls_file.display().to_string(),
        ]);
        let Ok(handle) = self.runner.spawn(spec) else {
            return AttemptOutcome::Failed(FailReason::Timeout);
        };
        // Polled, never `wait`ed on while it runs, so it stays signalable;
        // `poll` rather than `is_alive` + `wait`, because the runner drops an
        // exited child's status at `is_alive` (it then read as a timeout).
        let polls = cfg.radio_off_sec + cfg.ready_timeout_sec + CHILD_GRACE_SECS;
        for _ in 0..polls {
            if let ChildPoll::Exited(code) = self.runner.poll(&handle) {
                return AttemptOutcome::from_exit_code(code);
            }
            if stopping() {
                self.stop(&handle);
                return AttemptOutcome::Interrupted;
            }
            self.runner.sleep(Duration::from_secs(1));
        }
        self.stop(&handle);
        AttemptOutcome::Failed(FailReason::Timeout)
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, d: Duration) {
        self.runner.sleep(d);
    }
}

/// Set by the child's signal thread on `SIGTERM`/`SIGINT`.
static CHILD_STOP: AtomicBool = AtomicBool::new(false);

/// Turns `SIGTERM`/`SIGINT` into [`CHILD_STOP`], on a runtime of its own as
/// the IMS agent's stop does (`ims::agent::stop`). Without it the default
/// action kills the child at once, mid radio-off. The handlers are installed
/// before this returns, so a signal sent right after cannot beat them.
fn watch_for_stop() {
    use tokio::signal::unix::{signal, SignalKind};
    let installed = (|| -> std::io::Result<_> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (term, int) = runtime.block_on(async {
            Ok::<_, std::io::Error>((
                signal(SignalKind::terminate())?,
                signal(SignalKind::interrupt())?,
            ))
        })?;
        Ok((runtime, term, int))
    })();
    let (runtime, mut term, mut int) = match installed {
        Ok(parts) => parts,
        Err(e) => {
            tracing::warn!(error = %e, "no stop-signal handler; a SIGTERM will kill the SIM cycle mid radio-off");
            return;
        }
    };
    let spawned = std::thread::Builder::new()
        .name("sim-cycle-signals".into())
        .spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
                CHILD_STOP.store(true, Ordering::SeqCst);
            });
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "no stop-signal thread; a SIGTERM is now ignored by the SIM cycle");
    }
}

/// The `vowifi-sim-cycle` subcommand: one attempt, reported by exit status
/// ([`AttemptOutcome::exit_code`]).
pub fn run_child(
    modem: &Path,
    radio_off_sec: u64,
    ready_timeout_sec: u64,
    calls_file: Option<&Path>,
) -> ExitCode {
    watch_for_stop();
    let runner = super::runner::RealCommandRunner::new();
    let io = RealCycleIo {
        runner: &runner,
        port: modem.to_path_buf(),
    };
    let cfg = SimDropConfig {
        enabled: true,
        radio_off_sec,
        ready_timeout_sec,
        ..SimDropConfig::default()
    };
    let busy = || {
        calls_file
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|c| crate::ims::pcscf_files::parse_active_calls(&c))
            .is_some_and(|n| n > 0)
    };
    ExitCode::from(run_cycle(&io, &cfg, &|| CHILD_STOP.load(Ordering::SeqCst), &busy).exit_code())
}

/// A scripted modem and a clock that only moves when told, for this
/// module's tests and for the supervisor step's.
#[cfg(test)]
pub(super) mod fakes {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    #[derive(Default)]
    pub struct Modem {
        pub log: Vec<String>,
        /// The SIM comes back once `AT+CFUN=1` has been sent.
        pub fixed_by_cycle: bool,
        pub cycled: bool,
        /// `AT+CPIN?` says READY from the start.
        pub ready_at_start: bool,
        pub cereg: VecDeque<&'static str>,
        /// Open results, in order; once empty every open succeeds.
        pub opens: VecDeque<BridgeResult<()>>,
        pub opened: u32,
        /// How long every command takes on the fake clock.
        pub cmd_cost: Duration,
        /// `AT+CFUN=0` is answered `+CME ERROR`.
        pub cfun0_refused: bool,
        /// The next this many `AT+CFUN=1` are answered `ERROR`.
        pub cfun1_refusals: u32,
    }

    pub struct FakeIo {
        pub modem: Rc<RefCell<Modem>>,
        pub base: Instant,
        pub elapsed: Rc<Cell<Duration>>,
        pub sleeps: RefCell<Vec<Duration>>,
    }

    pub struct FakeLink {
        modem: Rc<RefCell<Modem>>,
        elapsed: Rc<Cell<Duration>>,
    }

    impl AtLink for FakeLink {
        fn command(&mut self, cmd: &str) -> BridgeResult<AtResponse> {
            let mut m = self.modem.borrow_mut();
            m.log.push(cmd.to_string());
            self.elapsed.set(self.elapsed.get() + m.cmd_cost);
            Ok(match cmd {
                "AT+CFUN=0" if m.cfun0_refused => AtResponse::CmeError(3, "not allowed".into()),
                "AT+CFUN=0" => AtResponse::Ok(vec![]),
                "AT+CFUN=1" if m.cfun1_refusals > 0 => {
                    m.cfun1_refusals -= 1;
                    AtResponse::Error("ERROR".into())
                }
                "AT+CFUN=1" => {
                    m.cycled = true;
                    AtResponse::Ok(vec![])
                }
                "AT+CPIN?" => {
                    if m.ready_at_start || (m.fixed_by_cycle && m.cycled) {
                        AtResponse::Ok(vec!["+CPIN: READY".into()])
                    } else {
                        AtResponse::CmeError(13, "SIM failure".into())
                    }
                }
                "AT+CEREG?" => {
                    let stat = m.cereg.pop_front().unwrap_or("0,0");
                    AtResponse::Ok(vec![format!("+CEREG: {stat}")])
                }
                other => panic!("unexpected command {other}"),
            })
        }
    }

    impl CycleIo for FakeIo {
        fn open(&self) -> BridgeResult<Box<dyn AtLink>> {
            let mut m = self.modem.borrow_mut();
            m.log.push("open".into());
            m.opened += 1;
            match m.opens.pop_front() {
                Some(Err(e)) => Err(e),
                _ => Ok(Box::new(FakeLink {
                    modem: self.modem.clone(),
                    elapsed: self.elapsed.clone(),
                })),
            }
        }
        fn now(&self) -> Instant {
            self.base + self.elapsed.get()
        }
        fn sleep(&self, d: Duration) {
            self.sleeps.borrow_mut().push(d);
            self.elapsed.set(self.elapsed.get() + d);
        }
    }

    pub fn rig(modem: Modem) -> (FakeIo, Rc<RefCell<Modem>>) {
        let modem = Rc::new(RefCell::new(modem));
        (
            FakeIo {
                modem: modem.clone(),
                base: Instant::now(),
                elapsed: Rc::new(Cell::new(Duration::ZERO)),
                sleeps: RefCell::default(),
            },
            modem,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::*;
    use super::*;
    use std::cell::Cell;

    fn cfg() -> SimDropConfig {
        SimDropConfig {
            enabled: true,
            ..SimDropConfig::default()
        }
    }

    fn run(io: &FakeIo) -> AttemptOutcome {
        run_cycle(io, &cfg(), &|| false, &|| false)
    }

    #[test]
    fn cpin_error_runs_the_full_cycle_and_succeeds() {
        let (io, m) = rig(Modem {
            fixed_by_cycle: true,
            cereg: ["0,2", "0,5"].into(),
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Succeeded);
        let log = m.borrow().log.clone();
        assert_eq!(
            log,
            [
                "open",
                "AT+CPIN?",
                "AT+CFUN=0",
                "AT+CFUN=1",
                "open",
                "AT+CPIN?",
                "AT+CEREG?",
                "AT+CEREG?"
            ]
        );
        let waited: Duration = io.sleeps.borrow().iter().take(4).sum();
        assert_eq!(waited, Duration::from_secs(4), "radio_off, in slices");
    }

    #[test]
    fn a_ready_sim_is_left_alone() {
        let (io, m) = rig(Modem {
            ready_at_start: true,
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::SkippedSimReady);
        assert_eq!(m.borrow().log, ["open", "AT+CPIN?"], "no CFUN sent");
    }

    #[test]
    fn cereg_states_one_and_five_attach_and_zero_and_two_do_not() {
        for (stat, attached) in [("0,1", true), ("0,5", true), ("0,0", false), ("0,2", false)] {
            let (io, _) = rig(Modem {
                fixed_by_cycle: true,
                cereg: std::iter::repeat_n(stat, 500).collect(),
                ..Default::default()
            });
            let got = run(&io);
            if attached {
                assert_eq!(got, AttemptOutcome::Succeeded, "{stat}");
            } else {
                assert_eq!(
                    got,
                    AttemptOutcome::Failed(FailReason::NotAttached),
                    "{stat}"
                );
            }
        }
    }

    #[test]
    fn a_sim_that_never_comes_back_fails_sim_not_ready() {
        let (io, _) = rig(Modem::default());
        assert_eq!(run(&io), AttemptOutcome::Failed(FailReason::SimNotReady));
    }

    #[test]
    fn the_deadline_is_the_clock_not_the_sum_of_sleeps() {
        // Each command blocks 10 s; the 60 s budget must still end the wait
        // after a handful of polls rather than after 60 one-second sleeps.
        let (io, m) = rig(Modem {
            cmd_cost: Duration::from_secs(10),
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Failed(FailReason::SimNotReady));
        let polls = m.borrow().log.iter().filter(|c| *c == "AT+CPIN?").count();
        assert!(
            polls <= 8,
            "{polls} polls: the deadline was not on the clock"
        );
        assert!(io.elapsed.get() < Duration::from_secs(130));
    }

    #[test]
    fn a_missing_or_busy_port_is_a_failed_attempt_with_its_reason() {
        let (io, _) = rig(Modem {
            opens: [Err(BridgeError::PortMissing("gone".into()))].into(),
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Failed(FailReason::PortLost));
        let (io, _) = rig(Modem {
            opens: [Err(BridgeError::PortBusy("held".into()))].into(),
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Failed(FailReason::PortBusy));
    }

    #[test]
    fn a_reopen_that_fails_for_a_while_is_retried_until_the_deadline() {
        let (io, m) = rig(Modem {
            fixed_by_cycle: true,
            cereg: ["0,1"].into(),
            opens: [
                Ok(()),
                Err(BridgeError::PortMissing("re-enumerating".into())),
                Err(BridgeError::PortOutOfStep("not in step".into())),
            ]
            .into(),
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Succeeded);
        assert_eq!(m.borrow().opened, 4);
    }

    #[test]
    fn a_port_that_never_returns_after_the_cycle_reports_why() {
        let (io, _) = rig(Modem {
            opens: std::iter::once(Ok(()))
                .chain((0..500).map(|_| Err(BridgeError::PortMissing("gone".into()))))
                .collect(),
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Failed(FailReason::PortLost));
    }

    #[test]
    fn a_call_that_starts_before_the_radio_goes_off_aborts_the_cycle() {
        let (io, m) = rig(Modem::default());
        let got = run_cycle(&io, &cfg(), &|| false, &|| true);
        assert_eq!(got, AttemptOutcome::SkippedBusy);
        assert!(!m.borrow().log.iter().any(|c| c.starts_with("AT+CFUN")));
    }

    #[test]
    fn the_stop_flag_during_the_wait_returns_interrupted() {
        let (io, _) = rig(Modem::default());
        let polls = Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() > 3
        };
        let got = run_cycle(&io, &cfg(), &stop, &|| false);
        assert_eq!(got, AttemptOutcome::Interrupted);
    }

    #[test]
    fn a_stop_during_the_radio_off_wait_still_turns_the_radio_back_on() {
        let (io, m) = rig(Modem::default());
        let m2 = m.clone();
        let stop = move || m2.borrow().log.iter().any(|c| c == "AT+CFUN=0");
        let got = run_cycle(&io, &cfg(), &stop, &|| false);
        assert_eq!(got, AttemptOutcome::Interrupted);
        let log = m.borrow().log.clone();
        let off = log.iter().position(|c| c == "AT+CFUN=0").unwrap();
        let on = log.iter().position(|c| c == "AT+CFUN=1");
        assert!(on.is_some_and(|on| on > off), "radio restored: {log:?}");
        assert_eq!(
            *io.sleeps.borrow(),
            [REOPEN_DELAY],
            "the radio-off wait was skipped, only the reopen delay was slept"
        );
    }

    #[test]
    fn a_refused_radio_off_fails_without_waiting_or_turning_anything_on() {
        let (io, m) = rig(Modem {
            cfun0_refused: true,
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Failed(FailReason::RadioRefused));
        assert!(!m.borrow().log.iter().any(|c| c == "AT+CFUN=1"));
        assert!(io.sleeps.borrow().is_empty(), "no radio-off wait");
    }

    #[test]
    fn a_refused_radio_on_is_retried_and_the_cycle_then_succeeds() {
        let (io, m) = rig(Modem {
            fixed_by_cycle: true,
            cfun1_refusals: 2,
            cereg: ["0,1"].into(),
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Succeeded);
        let ons = m.borrow().log.iter().filter(|c| *c == "AT+CFUN=1").count();
        assert_eq!(ons, 3);
    }

    #[test]
    fn a_radio_on_that_stays_refused_is_a_bounded_failure() {
        let (io, m) = rig(Modem {
            cfun1_refusals: 100,
            ..Default::default()
        });
        assert_eq!(run(&io), AttemptOutcome::Failed(FailReason::RadioRefused));
        let ons = m.borrow().log.iter().filter(|c| *c == "AT+CFUN=1").count();
        assert_eq!(ons, 1 + RADIO_ON_RETRIES as usize);
    }

    #[test]
    fn a_sigterm_sets_the_stop_flag_instead_of_killing_the_child() {
        watch_for_stop();
        let pid = std::process::id().to_string();
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !CHILD_STOP.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(CHILD_STOP.load(Ordering::SeqCst), "SIGTERM was not seen");
    }

    mod child {
        use super::super::*;
        use crate::supervise::runner::MockCommandRunner;
        use std::path::Path;

        fn exec(runner: &MockCommandRunner) -> ChildCycle<'_> {
            ChildCycle {
                runner,
                bin: "/usr/bin/gsm-sip-bridge",
                config_path: "/etc/c.toml",
                port: Path::new("/dev/ttyUSB2"),
                calls_file: Path::new("/tmp/pcscf-0.calls"),
            }
        }

        fn cfg() -> SimDropConfig {
            SimDropConfig {
                enabled: true,
                ..SimDropConfig::default()
            }
        }

        #[test]
        fn the_childs_exit_status_is_the_outcome_and_its_argv_carries_the_budget() {
            let runner = MockCommandRunner::new();
            runner.set_born_dead_if_argv_contains("vowifi-sim-cycle");
            runner.set_born_dead_exit_code("vowifi-sim-cycle", 21);
            let got = exec(&runner).run(&cfg(), &|| false, &|| false);
            assert_eq!(got, AttemptOutcome::Failed(FailReason::NotAttached));
            let spec = &runner.spawn_specs.lock().unwrap()[0];
            let argv = spec.argv.join(" ");
            assert!(
                argv.contains("vowifi-sim-cycle --modem /dev/ttyUSB2"),
                "{argv}"
            );
            assert!(
                argv.contains("--radio-off-sec 4 --ready-timeout-sec 60"),
                "{argv}"
            );
            assert!(argv.contains("--calls-file /tmp/pcscf-0.calls"), "{argv}");
        }

        /// The production runner, against a real process standing in for the
        /// `vowifi-sim-cycle` child: what the mock cannot prove.
        mod real_process {
            use super::super::super::*;
            use crate::supervise::runner::RealCommandRunner;
            use std::os::unix::fs::PermissionsExt;
            use std::path::Path;

            fn script(dir: &Path, body: &str) -> String {
                let path = dir.join("cycle.sh");
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                path.display().to_string()
            }

            fn run_with(bin: &str, stopping: &dyn Fn() -> bool) -> AttemptOutcome {
                let runner = RealCommandRunner::new();
                ChildCycle {
                    runner: &runner,
                    bin,
                    config_path: "/dev/null",
                    port: Path::new("/dev/null"),
                    calls_file: Path::new("/dev/null"),
                }
                .run(
                    &SimDropConfig {
                        enabled: true,
                        ..SimDropConfig::default()
                    },
                    stopping,
                    &|| false,
                )
            }

            #[test]
            fn an_exit_status_survives_the_poll_that_noticed_the_exit() {
                let dir = tempfile::tempdir().unwrap();
                for want in [
                    AttemptOutcome::Succeeded,
                    AttemptOutcome::SkippedSimReady,
                    AttemptOutcome::SkippedBusy,
                    AttemptOutcome::Failed(FailReason::NotAttached),
                    AttemptOutcome::Failed(FailReason::RadioRefused),
                ] {
                    let bin = script(dir.path(), &format!("exit {}", want.exit_code()));
                    assert_eq!(run_with(&bin, &|| false), want);
                }
            }

            #[test]
            fn a_stop_gives_the_child_the_chance_to_restore_the_radio() {
                let dir = tempfile::tempdir().unwrap();
                let marker = dir.path().join("restored");
                // The stand-in does what `run_child` does on SIGTERM: puts
                // the radio back, then leaves.
                let bin = script(
                    dir.path(),
                    &format!(
                        "trap 'sleep 1; echo on > {}; exit 0' TERM\nwhile :; do sleep 0.1; done",
                        marker.display()
                    ),
                );
                let started = std::time::Instant::now();
                let got = run_with(&bin, &|| started.elapsed() > Duration::from_millis(500));
                assert_eq!(got, AttemptOutcome::Interrupted);
                assert!(marker.exists(), "killed before it could restore the radio");
            }
        }

        fn signals(runner: &MockCommandRunner) -> Vec<Signal> {
            runner.signals_for_id(runner.spawned_ids()[0])
        }

        #[test]
        fn a_child_that_never_finishes_is_told_to_stop_and_reported_as_a_timeout() {
            let runner = MockCommandRunner::new();
            let got = exec(&runner).run(&cfg(), &|| false, &|| false);
            assert_eq!(got, AttemptOutcome::Failed(FailReason::Timeout));
            assert_eq!(signals(&runner), vec![Signal::Term]);
            assert!(runner.child_ids().is_empty(), "no table entry left");
            let polls = usize::try_from(4 + 60 + CHILD_GRACE_SECS).unwrap();
            assert_eq!(runner.sleeps.lock().unwrap().len(), polls, "bounded");
        }

        #[test]
        fn shutdown_term_then_a_grace_for_the_radio_to_come_back_on() {
            // A child that needs a few polls after SIGTERM (to send CFUN=1)
            // is waited for and not killed.
            let runner = MockCommandRunner::new();
            runner.spawns_outlive_term_by(8);
            let got = exec(&runner).run(&cfg(), &|| true, &|| false);
            assert_eq!(got, AttemptOutcome::Interrupted);
            assert_eq!(signals(&runner), vec![Signal::Term], "never killed");
            assert!(runner.child_ids().is_empty());
        }

        #[test]
        fn a_child_that_ignores_term_is_killed_after_the_grace() {
            let runner = MockCommandRunner::new();
            runner.spawns_outlive_term_by(u32::MAX);
            let got = exec(&runner).run(&cfg(), &|| true, &|| false);
            assert_eq!(got, AttemptOutcome::Interrupted);
            let sigs = signals(&runner);
            assert_eq!(sigs.first(), Some(&Signal::Term));
            assert_eq!(sigs.last(), Some(&Signal::Kill));
            let grace_polls =
                usize::try_from(CHILD_STOP_GRACE.as_millis() / CHILD_STOP_POLL.as_millis())
                    .unwrap();
            assert!(
                runner.sleeps.lock().unwrap().len() >= grace_polls,
                "the whole grace was given before the kill"
            );
            assert!(runner.child_ids().is_empty());
        }
    }
}
