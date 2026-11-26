//! Saving this line's SMS counter to its SIM (EF_SMSS).
//!
//! TS 23.040 §9.2.3.6 numbers every SMS-SUBMIT with a TP-MR one above the
//! last one sent, and the SIM keeps the last one in EF_SMSS (TS 31.102
//! §4.2.28) so the numbering carries on across whatever sends with it. The
//! line reads it once, at its first registration, and the outbox
//! ([`super::sms_outbound`]) numbers its parts on from there; each new number
//! is handed to a [`TpMrWriter`], which saves it to the SIM in the
//! background, so a send never waits for the card.
//!
//! The SIM sits behind the modem's `AT+CSIM` (whose port charon's EAP and
//! the line's own registration open too) or a shared PC/SC reader, so a
//! write may find it out of reach. It is then tried again after
//! [`RETRY_INITIAL`], doubling to [`RETRY_MAX`], for as long as a number is
//! left unsaved. Whatever is written is the number current when the write
//! runs: several parts sent while the card was out of reach are saved by one
//! write of the last. A card that refuses the write (no EF_SMSS, no right to
//! update it) is not asked again until a new number comes.
//!
//! The agent stops without warning, so a number given out shortly before
//! may never reach the SIM; the next agent then continues from the last one
//! saved.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The wait before writing again after the card could not be reached.
pub(crate) const RETRY_INITIAL: Duration = Duration::from_secs(5);
/// The longest wait between attempts.
pub(crate) const RETRY_MAX: Duration = Duration::from_secs(300);

/// Why a write did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WriteError {
    /// The card could not be reached (modem port held or gone, `AT+CSIM` or
    /// PC/SC failing): tried again after a wait.
    Unreachable(String),
    /// The card refused the write: not tried again until a new number.
    Refused(String),
}

/// What the writer does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Write this number now.
    Write(u8),
    /// Wait for the retry time, or for a new number.
    WaitUntil(Instant),
    /// Nothing to write: wait for a new number.
    Idle,
}

/// When to write what. Kept apart from the thread so the policy is tested
/// with a made-up clock.
#[derive(Debug)]
struct Schedule {
    /// The last TP-MR given out.
    latest: Option<u8>,
    /// The last TP-MR the SIM is known to hold.
    written: Option<u8>,
    /// A number the card refused; not offered again.
    refused: Option<u8>,
    /// Writes that failed in a row for want of the card.
    failures: u32,
    retry_at: Option<Instant>,
    retry_initial: Duration,
    retry_max: Duration,
}

impl Schedule {
    fn new(on_sim: Option<u8>, retry_initial: Duration, retry_max: Duration) -> Self {
        Self {
            latest: on_sim,
            written: on_sim,
            refused: None,
            failures: 0,
            retry_at: None,
            retry_initial,
            retry_max,
        }
    }

    /// A new number was given out. A wait already running is kept: a busy
    /// line must not turn a failing card into a busy loop.
    fn note(&mut self, last_used: u8) {
        self.latest = Some(last_used);
        self.refused = None;
    }

    fn next(&self, now: Instant) -> Next {
        let Some(latest) = self.latest else {
            return Next::Idle;
        };
        if self.written == Some(latest) || self.refused == Some(latest) {
            return Next::Idle;
        }
        match self.retry_at {
            Some(at) if at > now => Next::WaitUntil(at),
            _ => Next::Write(latest),
        }
    }

    fn record(&mut self, value: u8, result: &Result<(), WriteError>, now: Instant) {
        match result {
            Ok(()) => {
                self.written = Some(value);
                self.failures = 0;
                self.retry_at = None;
            }
            Err(WriteError::Unreachable(_)) => {
                self.failures += 1;
                self.retry_at = Some(now + self.backoff());
            }
            Err(WriteError::Refused(_)) => {
                self.refused = Some(value);
                self.failures = 0;
                self.retry_at = None;
            }
        }
    }

    /// The wait after the `failures`-th failure in a row.
    fn backoff(&self) -> Duration {
        let doublings = self.failures.saturating_sub(1).min(16);
        self.retry_initial
            .saturating_mul(1 << doublings)
            .min(self.retry_max)
    }
}

struct Shared {
    schedule: Mutex<Schedule>,
    changed: Condvar,
}

/// Saves the line's last TP-MR to its SIM from a thread of its own. Cheap to
/// clone; every clone feeds the same thread, which lives as long as the
/// agent.
#[derive(Clone)]
pub(crate) struct TpMrWriter {
    shared: Arc<Shared>,
}

impl TpMrWriter {
    /// Starts the writer. `on_sim` is the last TP-MR the SIM holds, when
    /// known; `write` saves one to the card.
    pub(crate) fn spawn(
        on_sim: Option<u8>,
        write: impl FnMut(u8) -> Result<(), WriteError> + Send + 'static,
    ) -> Self {
        Self::spawn_with(on_sim, write, RETRY_INITIAL, RETRY_MAX)
    }

    fn spawn_with(
        on_sim: Option<u8>,
        write: impl FnMut(u8) -> Result<(), WriteError> + Send + 'static,
        retry_initial: Duration,
        retry_max: Duration,
    ) -> Self {
        let shared = Arc::new(Shared {
            schedule: Mutex::new(Schedule::new(on_sim, retry_initial, retry_max)),
            changed: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        if let Err(e) = std::thread::Builder::new()
            .name("sms-counter".into())
            .spawn(move || run(&worker, write))
        {
            tracing::error!(error = %e, "could not start the SMS counter writer; the SIM's counter will not be saved");
        }
        Self { shared }
    }

    /// `last_used` is the TP-MR just given out; never blocks on the card.
    pub(crate) fn note(&self, last_used: u8) {
        self.shared
            .schedule
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note(last_used);
        self.shared.changed.notify_one();
    }
}

fn run(shared: &Shared, mut write: impl FnMut(u8) -> Result<(), WriteError>) {
    let mut schedule = shared.schedule.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match schedule.next(Instant::now()) {
            Next::Idle => {
                schedule = shared
                    .changed
                    .wait(schedule)
                    .unwrap_or_else(|e| e.into_inner());
            }
            Next::WaitUntil(at) => {
                let wait = at.saturating_duration_since(Instant::now());
                schedule = shared
                    .changed
                    .wait_timeout(schedule, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            Next::Write(value) => {
                let failures = schedule.failures;
                // The card may take seconds (or wait out another holder of
                // the modem's port): numbers given out meanwhile only
                // update `latest`, written by the next pass.
                drop(schedule);
                let result = write(value);
                log_result(value, &result, failures);
                schedule = shared.schedule.lock().unwrap_or_else(|e| e.into_inner());
                schedule.record(value, &result, Instant::now());
            }
        }
    }
}

fn log_result(value: u8, result: &Result<(), WriteError>, failures_before: u32) {
    match result {
        Ok(()) if failures_before > 0 => tracing::info!(
            last_tp_mr = value,
            failed_attempts = failures_before,
            "saved the SMS counter to the SIM after it was out of reach"
        ),
        Ok(()) => tracing::debug!(last_tp_mr = value, "saved the SMS counter to the SIM"),
        Err(WriteError::Unreachable(e)) if failures_before == 0 => tracing::warn!(
            last_tp_mr = value,
            error = %e,
            "could not reach the SIM to save the SMS counter; trying again"
        ),
        Err(WriteError::Unreachable(e)) => tracing::debug!(
            last_tp_mr = value,
            error = %e,
            attempt = failures_before + 1,
            "still could not reach the SIM to save the SMS counter"
        ),
        Err(WriteError::Refused(e)) => tracing::error!(
            last_tp_mr = value,
            error = %e,
            "the SIM refused the SMS counter; not trying again until the next SMS"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn schedule(on_sim: Option<u8>) -> Schedule {
        Schedule::new(on_sim, RETRY_INITIAL, RETRY_MAX)
    }

    fn unreachable() -> Result<(), WriteError> {
        Err(WriteError::Unreachable("port busy".into()))
    }

    #[test]
    fn nothing_is_written_until_a_number_is_given_out() {
        let now = Instant::now();
        assert_eq!(schedule(Some(0x6D)).next(now), Next::Idle);
        assert_eq!(schedule(None).next(now), Next::Idle);
        let mut s = schedule(Some(0x6D));
        s.note(0x6D);
        assert_eq!(s.next(now), Next::Idle, "the SIM already holds it");
    }

    #[test]
    fn a_new_number_is_written_at_once() {
        let now = Instant::now();
        let mut s = schedule(Some(0x6D));
        s.note(0x6E);
        assert_eq!(s.next(now), Next::Write(0x6E));
        s.record(0x6E, &Ok(()), now);
        assert_eq!(s.next(now), Next::Idle);
    }

    #[test]
    fn an_unknown_sim_value_is_overwritten_by_the_first_number() {
        let now = Instant::now();
        let mut s = schedule(None);
        s.note(0x10);
        assert_eq!(s.next(now), Next::Write(0x10));
    }

    #[test]
    fn an_unreachable_card_is_retried_with_a_doubling_wait_up_to_five_minutes() {
        let mut now = Instant::now();
        let mut s = schedule(Some(0));
        s.note(1);
        let mut waits = Vec::new();
        for _ in 0..9 {
            let Next::Write(v) = s.next(now) else {
                panic!("expected a write");
            };
            s.record(v, &unreachable(), now);
            let Next::WaitUntil(at) = s.next(now) else {
                panic!("expected a wait");
            };
            waits.push((at - now).as_secs());
            now = at;
        }
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
    }

    #[test]
    fn numbers_given_out_while_unreachable_are_saved_as_the_latest_one() {
        let mut now = Instant::now();
        let mut s = schedule(Some(0xFE));
        s.note(0xFF);
        s.record(0xFF, &unreachable(), now);
        for v in [0x00, 0x01, 0x02] {
            s.note(v);
            assert!(
                matches!(s.next(now), Next::WaitUntil(_)),
                "a new number does not cut the wait short"
            );
        }
        now += RETRY_INITIAL;
        assert_eq!(
            s.next(now),
            Next::Write(0x02),
            "the current one, past the wrap"
        );
        s.record(0x02, &Ok(()), now);
        assert_eq!(s.next(now), Next::Idle);
        // The wait starts over after a success.
        s.note(0x03);
        s.record(0x03, &unreachable(), now);
        assert_eq!(s.next(now), Next::WaitUntil(now + RETRY_INITIAL));
    }

    #[test]
    fn a_refused_write_waits_for_the_next_number() {
        let now = Instant::now();
        let mut s = schedule(Some(0));
        s.note(1);
        s.record(1, &Err(WriteError::Refused("SW=6982".into())), now);
        assert_eq!(s.next(now + RETRY_MAX * 10), Next::Idle);
        s.note(2);
        assert_eq!(s.next(now), Next::Write(2));
    }

    #[test]
    fn the_thread_saves_the_current_number_once_the_card_is_back() {
        let (tx, rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let mut first = true;
        let writer = TpMrWriter::spawn_with(
            Some(9),
            move |v| {
                if first {
                    first = false;
                    // Held while the test gives out more numbers.
                    let _ = release_rx.recv();
                    let _ = tx.send(Err(v));
                    return unreachable();
                }
                let _ = tx.send(Ok(v));
                Ok(())
            },
            Duration::from_millis(20),
            Duration::from_millis(50),
        );
        writer.note(10);
        writer.note(11);
        writer.note(12);
        release_tx.send(()).unwrap();
        let wait = Duration::from_secs(5);
        assert!(
            matches!(rx.recv_timeout(wait).unwrap(), Err(10..=12)),
            "the first write fails"
        );
        assert_eq!(
            rx.recv_timeout(wait).unwrap(),
            Ok(12),
            "the retry writes the current number, once"
        );
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }
}
