//! Rekeying an IKE_SA whose ePDG restarted its own message IDs
//! (`[vowifi].epdg_msgid_reset_rekey`, off by default).
//!
//! On a live IKE_SA, some ePDGs start numbering their INFORMATIONAL requests
//! from 0 again. charon ignores every one of them (`received message ID 0,
//! expected N, ignored`), so the ePDG's dead-peer detection hears nothing and
//! some 40 seconds after its first such request it drops the SA without
//! sending a DELETE. It answers charon's next request with an unencrypted
//! `INVALID_IKE_SPI` notify, which charon rejects (`integrity check failed`),
//! so charon retransmits for 165 seconds before it gives up, and the line is
//! down for about 4 minutes in all.
//!
//! Until it drops the SA the ePDG still answers the requests charon sends.
//! An IKE rekey (`swanctl --rekey --ike-id N`) made in that window replaces
//! the IKE_SA with one whose message IDs start at 0 on both sides, and moves
//! the CHILD_SAs over unchanged: the tunnel, its address and the registration
//! survive, if the ePDG accepts the rekey. Whether it does is what the setting
//! is there to find out, so the outcome is logged either way, and the ordinary
//! recovery still follows a rekey that did not happen.
//!
//! The ePDG repeats its request 3 seconds apart for about 15 seconds and
//! drops the SA some 40 seconds after the first, so the log is followed
//! every [`WATCH_SLICE`] while the line's
//! supervisor sleeps between steady-state ticks, not once per 30-second tick.
//!
//! charon numbers IKE_SAs from 1 again each time it starts, so what the watch
//! remembers about an IKE_SA is forgotten whenever charon is seen starting
//! over: the supervisor began a new log (its generation changed), the log
//! shrank, or it logged `Starting IKE charon daemon`.
//!
//! The log is only read between ticks, so a tick that runs long (a slow
//! control interface, a tunnel being rebuilt) leaves lines to be read late.
//! A reset read [`STALE_RESET_AFTER`] or more after the ePDG's first request
//! numbered 0 is too late to rekey: the ePDG has dropped the SA or is about
//! to. It is logged and left to the ordinary recovery, instead of a rekey whose
//! failure would be logged as if it had just happened (#280). How late is
//! measured on the log's own clock: from that request's timestamp to the
//! newest one read with it. A timestamp in the hour repeated when clocks go
//! back names no single instant, so lateness that depends on one is unknown
//! and the reset is rekeyed as before.

use std::time::{Duration, Instant};

use jiff::civil::DateTime;
use jiff::tz::TimeZone;

/// How often the charon log is read while the supervisor sleeps.
pub const WATCH_SLICE: Duration = Duration::from_secs(2);

/// How long after a rekey is asked for its completion is looked for in the
/// log. Long past an IKE rekey's round trip; short of the minutes the
/// ordinary recovery takes, so its outcome is logged before that starts.
pub const REKEY_OUTCOME_WAIT: Duration = Duration::from_secs(30);

/// How long after the ePDG's first request numbered 0 a rekey is still asked
/// for. The ePDG dropped the SA 37 to 39 seconds after that request every
/// time it was seen, and a rekey needs a round trip before then.
pub const STALE_RESET_AFTER: Duration = Duration::from_secs(30);

/// charon's `time_format` in the rendered `strongswan.conf`, which starts
/// every line of its log.
const LOG_TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// What the watch looks for in one line's part of the charon log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogEvent {
    /// `<conn|ID> received message ID 0, expected N, ignored`: the ePDG sent a
    /// request numbered 0 on the IKE_SA charon knows as `ID`, at `logged_at`
    /// when the line starts with charon's timestamp.
    MsgIdReset {
        ike_id: u32,
        expected: u64,
        logged_at: Option<DateTime>,
    },
    /// `<conn|OLD> IKE_SA conn[NEW] rekeyed between ...`: the IKE_SA `OLD` was
    /// replaced by `NEW`.
    IkeRekeyed { old_id: u32, new_id: u32 },
    /// `[DMN] Starting IKE charon daemon`: charon (re)started, and numbers its
    /// IKE_SAs from 1 again. Not tied to a connection.
    DaemonStarted,
}

/// What charon logs first when it starts.
const DAEMON_STARTED: &str = "[DMN] Starting IKE charon daemon";

/// The [`LogEvent`]s in `chunk` that belong to `conn`, in log order, with
/// every [`LogEvent::DaemonStarted`].
///
/// Matched on `<conn|`, so `ims1` never takes `ims10`'s lines.
pub fn scan(chunk: &str, conn: &str) -> Vec<LogEvent> {
    let needle = format!("<{conn}|");
    let rekeyed_prefix = format!("IKE_SA {conn}[");
    chunk
        .lines()
        .filter_map(|line| {
            if line.contains(DAEMON_STARTED) {
                return Some(LogEvent::DaemonStarted);
            }
            let rest = &line[line.find(&needle)? + needle.len()..];
            let (id, rest) = rest.split_once("> ")?;
            let ike_id: u32 = id.parse().ok()?;
            if let Some(tail) = rest.strip_prefix("received message ID 0, expected ") {
                let (expected, tail) = tail.split_once(',')?;
                if tail.trim() != "ignored" {
                    return None;
                }
                return Some(LogEvent::MsgIdReset {
                    ike_id,
                    expected: expected.parse().ok()?,
                    logged_at: logged_at(line),
                });
            }
            let tail = rest.strip_prefix(rekeyed_prefix.as_str())?;
            let (new_id, tail) = tail.split_once(']')?;
            tail.starts_with(" rekeyed between").then_some(())?;
            Some(LogEvent::IkeRekeyed {
                old_id: ike_id,
                new_id: new_id.parse().ok()?,
            })
        })
        .collect()
}

/// The timestamp charon starts `line` with, if it does.
fn logged_at(line: &str) -> Option<DateTime> {
    DateTime::strptime(LOG_TIME_FORMAT, line.get(..19)?).ok()
}

/// The newest timestamp among the lines of `chunk`, whichever connection
/// they belong to.
fn newest_logged_at(chunk: &str) -> Option<DateTime> {
    chunk.lines().filter_map(logged_at).max()
}

/// How long before `newest` the ePDG's request logged at `first` was, in
/// this host's time zone, which charon's log is written in. A time that does
/// not convert, or a `newest` before `first`, counts as no time at all: the
/// reset is then acted on, as it was before the age was checked.
///
/// So does a time that names no single instant. When clocks go back, an hour
/// of local times happens twice, and charon's log does not say which time a
/// line is from: picking one would age a 15-second-old reset by an hour and
/// skip the rekey it needs. A time skipped when clocks go forward is refused
/// too, as charon never writes one. The newest time of a read, taken as the
/// latest local time, is only wrong when it falls in the repeated hour, so
/// refusing ambiguous times covers that as well.
fn reset_age(first: DateTime, newest: DateTime, tz: &TimeZone) -> Duration {
    let (Ok(first), Ok(newest)) = (
        tz.to_ambiguous_timestamp(first).unambiguous(),
        tz.to_ambiguous_timestamp(newest).unambiguous(),
    ) else {
        return Duration::ZERO;
    };
    let secs = newest.as_second() - first.as_second();
    Duration::from_secs(u64::try_from(secs).unwrap_or(0))
}

/// A rekey asked for and not yet seen to complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pending {
    ike_id: u32,
    since: Instant,
}

/// Follows the charon log for one line and rekeys an IKE_SA once when its
/// ePDG is seen restarting its message IDs.
#[derive(Debug)]
pub struct MsgIdResetWatch {
    /// Where the next read starts; `None` until the end of the log has been
    /// read once, so what was logged before the watch began is never acted
    /// on.
    offset: Option<u64>,
    /// The supervisor's charon-log generation the offset belongs to.
    generation: u64,
    /// The end of the last read when it fell inside a line, kept until the
    /// rest of the line arrives.
    partial: String,
    /// The last IKE_SA whose reset was acted on: rekeyed, or found too late
    /// to rekey. Each is acted on once: the ePDG sends several requests
    /// numbered 0, and a rekeyed SA has a new ID. Forgotten when charon
    /// starts over and reuses the IDs.
    asked: Option<u32>,
    pending: Option<Pending>,
    /// The time zone charon's log timestamps are in, to tell how late a reset
    /// was read across a daylight-saving change.
    tz: TimeZone,
}

impl Default for MsgIdResetWatch {
    fn default() -> Self {
        Self::with_time_zone(TimeZone::system())
    }
}

impl MsgIdResetWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// A watch that reads charon's log timestamps in `tz`.
    pub fn with_time_zone(tz: TimeZone) -> Self {
        Self {
            offset: None,
            generation: 0,
            partial: String::new(),
            asked: None,
            pending: None,
            tz,
        }
    }

    /// Reads what the log gained since the last call and acts on it; returns
    /// the lines to print.
    ///
    /// `generation` is the supervisor's charon-log generation, which it bumps
    /// when it empties the log to start charon again. `read(offset)` is
    /// [`crate::supervise::runner::CommandRunner::read_file_from`] over the
    /// charon log: the text from `offset` on and where it ends, or `None` when
    /// the log cannot be read (the next call tries again from the same place).
    /// `rekey(id)` asks charon to rekey IKE_SA `id` and says whether the
    /// request was accepted.
    pub fn poll(
        &mut self,
        conn: &str,
        idx: u32,
        generation: u64,
        read: &dyn Fn(u64) -> Option<(String, u64)>,
        rekey: &dyn Fn(u32) -> bool,
        now: Instant,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let Some(mut offset) = self.offset else {
            // The first read only finds the end of the log.
            if let Some((_, end)) = read(u64::MAX) {
                self.offset = Some(end);
                self.generation = generation;
            }
            return out;
        };
        if generation != self.generation {
            // The supervisor emptied the log and started charon again: all of
            // the log is newer than the offset, even where it has already
            // grown past it.
            self.generation = generation;
            self.partial.clear();
            self.start_over(conn, idx, &mut out);
            offset = 0;
        }
        let Some((mut text, mut end)) = read(offset) else {
            self.offset = Some(offset);
            return out;
        };
        if end < offset {
            // The log shrank: charon began a new one, all of which is newer
            // than the offset.
            self.partial.clear();
            self.start_over(conn, idx, &mut out);
            match read(0) {
                Some((all, all_end)) => (text, end) = (all, all_end),
                None => {
                    self.offset = Some(0);
                    return out;
                }
            }
        }
        self.offset = Some(end);
        self.partial.push_str(&text);
        let complete = match self.partial.rfind('\n') {
            Some(at) => {
                let rest = self.partial.split_off(at + 1);
                std::mem::replace(&mut self.partial, rest)
            }
            None => String::new(),
        };
        let newest = newest_logged_at(&complete);
        for event in scan(&complete, conn) {
            match event {
                LogEvent::MsgIdReset {
                    ike_id,
                    expected,
                    logged_at,
                } => {
                    if self.asked == Some(ike_id) {
                        continue;
                    }
                    self.asked = Some(ike_id);
                    let age = match (logged_at, newest) {
                        (Some(first), Some(newest)) => reset_age(first, newest, &self.tz),
                        _ => Duration::ZERO,
                    };
                    if age >= STALE_RESET_AFTER {
                        out.push(format!(
                            "[supervise] line {idx}: the ePDG restarted its IKE message IDs on \
                             {conn}[{ike_id}] (sent 0, expected {expected}), but the charon log \
                             was read {}s later; too late for a rekey to keep the tunnel, none \
                             asked for",
                            age.as_secs()
                        ));
                    } else if rekey(ike_id) {
                        self.pending = Some(Pending { ike_id, since: now });
                        out.push(format!(
                            "[supervise] line {idx}: the ePDG restarted its IKE message IDs on \
                             {conn}[{ike_id}] (sent 0, expected {expected}); rekeying the IKE_SA \
                             before it is lost ([vowifi].epdg_msgid_reset_rekey)"
                        ));
                    } else {
                        out.push(format!(
                            "[supervise] line {idx}: the ePDG restarted its IKE message IDs on \
                             {conn}[{ike_id}] (sent 0, expected {expected}); swanctl --rekey \
                             failed, the ordinary recovery follows"
                        ));
                    }
                }
                LogEvent::DaemonStarted => self.start_over(conn, idx, &mut out),
                LogEvent::IkeRekeyed { old_id, new_id } => {
                    if let Some(pending) = self.pending.filter(|p| p.ike_id == old_id) {
                        self.pending = None;
                        out.push(format!(
                            "[supervise] line {idx}: {conn}[{old_id}] rekeyed to {conn}[{new_id}] \
                             {}s after the ePDG's message-ID restart; tunnel kept",
                            now.saturating_duration_since(pending.since).as_secs()
                        ));
                    }
                }
            }
        }
        if let Some(pending) = self.pending {
            if now.saturating_duration_since(pending.since) >= REKEY_OUTCOME_WAIT {
                self.pending = None;
                out.push(format!(
                    "[supervise] line {idx}: {conn}[{}] was not rekeyed within {}s of the ePDG's \
                     message-ID restart; the ordinary recovery follows",
                    pending.ike_id,
                    REKEY_OUTCOME_WAIT.as_secs()
                ));
            }
        }
        out
    }

    /// Forgets everything known about charon's IKE_SAs, because charon started
    /// over and numbers them from 1 again. A rekey still awaited will not
    /// complete: that is said, once.
    ///
    /// Leaves `partial` alone: a restart seen in the log is followed by lines
    /// of the new run, which may end in one still being read.
    fn start_over(&mut self, conn: &str, idx: u32, out: &mut Vec<String>) {
        self.asked = None;
        if let Some(pending) = self.pending.take() {
            out.push(format!(
                "[supervise] line {idx}: charon restarted before {conn}[{}] was rekeyed after \
                 the ePDG's message-ID restart; the ordinary recovery follows",
                pending.ike_id
            ));
        }
    }
}

/// Sleeps `pause` in slices of at most [`WATCH_SLICE`], calling `each` after
/// every slice. Returns early, without calling `each`, once `stop` says the
/// bridge is stopping.
pub fn sleep_watching(
    sleep: &dyn Fn(Duration),
    pause: Duration,
    stop: &dyn Fn() -> bool,
    mut each: impl FnMut(),
) {
    let mut left = pause;
    while !left.is_zero() {
        let slice = left.min(WATCH_SLICE);
        sleep(slice);
        left -= slice;
        if stop() {
            return;
        }
        each();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    // The shape of the charon lines seen on 2026-12-12 (ims0), with
    // documentation addresses and synthetic identities.
    const RESET: &str =
        "2026-12-12 05:11:22 08[IKE] <ims0|30> received message ID 0, expected 302, ignored\n";
    const RESET_AGAIN: &str =
        "2026-12-12 05:11:25 09[IKE] <ims0|30> received message ID 0, expected 302, ignored\n";
    const REKEYED: &str = "2026-12-12 05:11:24 05[IKE] <ims0|30> IKE_SA ims0[31] rekeyed between \
        192.0.2.9[001010000000001@nai.epc.mnc001.mcc001.3gppnetwork.org]...198.51.100.190\
        [epdg.epc.mnc001.mcc001.pub.3gppnetwork.org]\n";

    const DAEMON_START: &str = "2026-12-12 05:11:00 00[DMN] Starting IKE charon daemon \
        (strongSwan 5.9.3, Linux 7.0.0-48-generic, x86_64)\n";

    /// A log in memory that the test appends to, read as `read_file_from`
    /// reads a file.
    struct Log(RefCell<String>);

    impl Log {
        fn new(s: &str) -> Self {
            Self(RefCell::new(s.to_string()))
        }
        fn push(&self, s: &str) {
            self.0.borrow_mut().push_str(s);
        }
        fn read(&self, offset: u64) -> Option<(String, u64)> {
            let all = self.0.borrow();
            let len = all.len() as u64;
            if offset >= len {
                return Some((String::new(), len));
            }
            Some((all[offset as usize..].to_string(), len))
        }
    }

    struct Rig {
        log: Log,
        rekeys: RefCell<Vec<u32>>,
        accept: Cell<bool>,
        generation: u64,
        watch: MsgIdResetWatch,
        t0: Instant,
    }

    impl Rig {
        /// A watch that has already read to the end of `history`.
        fn new(history: &str) -> Self {
            let mut rig = Self {
                log: Log::new(history),
                rekeys: RefCell::new(Vec::new()),
                accept: Cell::new(true),
                generation: 0,
                watch: MsgIdResetWatch::with_time_zone(TimeZone::UTC),
                t0: Instant::now(),
            };
            assert!(rig.poll(0).is_empty());
            rig
        }

        fn poll(&mut self, secs: u64) -> Vec<String> {
            let log = &self.log;
            let rekeys = &self.rekeys;
            let accept = &self.accept;
            self.watch.poll(
                "ims0",
                0,
                self.generation,
                &|o| log.read(o),
                &|id| {
                    rekeys.borrow_mut().push(id);
                    accept.get()
                },
                self.t0 + Duration::from_secs(secs),
            )
        }
    }

    #[test]
    fn scan_finds_a_reset_and_a_rekey_for_its_own_connection_only() {
        let log = format!(
            "{RESET}{REKEYED}\
             2026-12-12 05:11:22 08[IKE] <ims10|30> received message ID 0, expected 9, ignored\n\
             2026-12-12 05:11:22 08[IKE] <ims0|30> received message ID 7, expected 9, ignored\n\
             2026-12-12 05:11:22 08[IKE] <ims0|30> parsed INFORMATIONAL request 0 [ ]\n"
        );
        assert_eq!(
            scan(&log, "ims0"),
            vec![
                LogEvent::MsgIdReset {
                    ike_id: 30,
                    expected: 302,
                    logged_at: Some(jiff::civil::date(2026, 12, 12).at(5, 11, 22, 0)),
                },
                LogEvent::IkeRekeyed {
                    old_id: 30,
                    new_id: 31
                },
            ]
        );
        assert_eq!(scan(&log, "ims1"), vec![], "ims10's line is not ims1's");
        assert_eq!(scan(DAEMON_START, "ims1"), vec![LogEvent::DaemonStarted]);
    }

    /// A reset on IKE_SA 30, rekeyed once and to completion, so nothing is
    /// pending afterwards. After a restart charon numbers its IKE_SAs from 1,
    /// so 30 can come back.
    fn reset_on_30_is_rekeyed_once(rig: &mut Rig, secs: u64) {
        rig.log.push(RESET);
        rig.poll(secs);
        rig.log.push(RESET_AGAIN);
        rig.log.push(REKEYED);
        rig.poll(secs + 1);
    }

    #[test]
    fn a_restart_logged_by_charon_forgets_the_ike_sa_already_rekeyed() {
        let mut rig = Rig::new("");
        reset_on_30_is_rekeyed_once(&mut rig, 0);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
        rig.log.push(DAEMON_START);
        let lines = rig.poll(40);
        assert!(lines.is_empty(), "nothing was pending: {lines:?}");
        reset_on_30_is_rekeyed_once(&mut rig, 50);
        assert_eq!(*rig.rekeys.borrow(), vec![30, 30]);
    }

    #[test]
    fn a_new_log_generation_forgets_the_ike_sa_even_when_the_log_grew_past_the_offset() {
        let mut rig = Rig::new("");
        reset_on_30_is_rekeyed_once(&mut rig, 0);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
        // The supervisor emptied the log and started charon, whose new log is
        // already longer than the old offset (no shrink to see), and whose
        // first line has not been read.
        rig.generation = 1;
        *rig.log.0.borrow_mut() = format!(
            "{DAEMON_START}{}{RESET}",
            "2026-12-12 05:11:00 00[DMN] filler\n".repeat(20)
        );
        let lines = rig.poll(40);
        assert!(
            lines.iter().any(|l| l.contains("rekeying the IKE_SA")),
            "{lines:?}"
        );
        assert_eq!(*rig.rekeys.borrow(), vec![30, 30]);
    }

    #[test]
    fn a_restart_while_a_rekey_is_awaited_is_reported_once_and_not_timed_out() {
        let mut rig = Rig::new("");
        rig.log.push(RESET);
        rig.poll(0);
        rig.log.push(DAEMON_START);
        let lines = rig.poll(5);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("charon restarted before ims0[30] was rekeyed"),
            "{lines:?}"
        );
        assert!(rig.poll(REKEY_OUTCOME_WAIT.as_secs() + 1).is_empty());
    }

    #[test]
    fn a_line_still_being_written_after_a_restart_line_is_not_lost() {
        let mut rig = Rig::new("");
        reset_on_30_is_rekeyed_once(&mut rig, 0);
        let (head, tail) = RESET.split_at(40);
        rig.log.push(DAEMON_START);
        rig.log.push(head);
        rig.poll(40);
        rig.log.push(tail);
        rig.poll(42);
        assert_eq!(*rig.rekeys.borrow(), vec![30, 30]);
    }

    #[test]
    fn what_was_logged_before_the_watch_began_is_not_acted_on() {
        let mut rig = Rig::new(RESET);
        assert!(rig.poll(2).is_empty());
        assert!(rig.rekeys.borrow().is_empty());
    }

    #[test]
    fn the_first_poll_on_an_unreadable_log_waits_for_a_readable_one() {
        let mut watch = MsgIdResetWatch::new();
        let none = |_: u64| None;
        assert!(watch
            .poll("ims0", 0, 0, &none, &|_| panic!("no rekey"), Instant::now())
            .is_empty());
        // Readable now: its end is taken, the reset in it is history.
        let log = Log::new(RESET);
        assert!(watch
            .poll(
                "ims0",
                0,
                0,
                &|o| log.read(o),
                &|_| panic!("no rekey"),
                Instant::now()
            )
            .is_empty());
    }

    #[test]
    fn a_reset_rekeys_its_ike_sa_once_and_a_completed_rekey_is_reported() {
        let mut rig = Rig::new("");
        rig.log.push(RESET);
        let lines = rig.poll(2);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("ims0[30]") && lines[0].contains("expected 302"),
            "{lines:?}"
        );
        assert!(lines[0].contains("rekeying the IKE_SA"), "{lines:?}");

        // The ePDG keeps sending requests numbered 0: no second rekey.
        rig.log.push(RESET_AGAIN);
        assert!(rig.poll(4).is_empty());
        assert_eq!(*rig.rekeys.borrow(), vec![30]);

        rig.log.push(REKEYED);
        let lines = rig.poll(6);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("ims0[30] rekeyed to ims0[31] 4s after")
                && lines[0].contains("tunnel kept"),
            "{lines:?}"
        );
        // Nothing left pending, so no timeout line later.
        assert!(rig.poll(60).is_empty());
    }

    #[test]
    fn a_scheduled_rekey_is_not_reported_as_the_outcome() {
        let mut rig = Rig::new("");
        rig.log.push(REKEYED);
        assert!(rig.poll(2).is_empty());
    }

    #[test]
    fn a_rekey_that_does_not_complete_is_reported_once_after_the_wait() {
        let mut rig = Rig::new("");
        rig.log.push(RESET);
        rig.poll(0);
        assert!(rig.poll(REKEY_OUTCOME_WAIT.as_secs() - 1).is_empty());
        let lines = rig.poll(REKEY_OUTCOME_WAIT.as_secs());
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("ims0[30] was not rekeyed within 30s")
                && lines[0].contains("ordinary recovery"),
            "{lines:?}"
        );
        assert!(rig.poll(REKEY_OUTCOME_WAIT.as_secs() + 2).is_empty());
    }

    #[test]
    fn a_refused_rekey_is_reported_and_not_retried_for_the_same_sa() {
        let mut rig = Rig::new("");
        rig.accept.set(false);
        rig.log.push(RESET);
        let lines = rig.poll(0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("swanctl --rekey failed"), "{lines:?}");
        rig.log.push(RESET_AGAIN);
        assert!(rig.poll(3).is_empty());
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
        // Nothing pending, so no timeout line either.
        assert!(rig.poll(60).is_empty());
    }

    #[test]
    fn a_reset_on_the_next_ike_sa_is_rekeyed_too() {
        let mut rig = Rig::new("");
        rig.log.push(RESET);
        rig.log.push(REKEYED);
        rig.poll(1);
        rig.log.push(
            "2026-12-12 09:00:00 08[IKE] <ims0|31> received message ID 0, expected 40, ignored\n",
        );
        rig.poll(3);
        assert_eq!(*rig.rekeys.borrow(), vec![30, 31]);
    }

    #[test]
    fn a_line_split_across_two_reads_is_read_whole() {
        let mut rig = Rig::new("");
        let (head, tail) = RESET.split_at(40);
        rig.log.push(head);
        assert!(rig.poll(1).is_empty());
        assert!(rig.rekeys.borrow().is_empty());
        rig.log.push(tail);
        assert_eq!(rig.poll(2).len(), 1);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
    }

    #[test]
    fn a_log_that_shrank_is_read_from_its_start_and_forgets_the_ike_sa() {
        let mut rig = Rig::new(&"x\n".repeat(2048));
        reset_on_30_is_rekeyed_once(&mut rig, 0);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
        // charon restarted: a new, shorter log, without its start line read.
        *rig.log.0.borrow_mut() = RESET.to_string();
        assert_eq!(rig.poll(40).len(), 1);
        assert_eq!(*rig.rekeys.borrow(), vec![30, 30]);
    }

    #[test]
    fn sleep_watching_sleeps_the_whole_pause_in_slices_and_polls_after_each() {
        let slept = RefCell::new(Vec::new());
        let polls = Cell::new(0);
        sleep_watching(
            &|d| slept.borrow_mut().push(d),
            Duration::from_secs(5),
            &|| false,
            || polls.set(polls.get() + 1),
        );
        assert_eq!(
            *slept.borrow(),
            vec![
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(1)
            ]
        );
        assert_eq!(polls.get(), 3);
    }

    #[test]
    fn sleep_watching_stops_when_the_bridge_is_stopping() {
        let slept = Cell::new(0);
        let polls = Cell::new(0);
        sleep_watching(
            &|_| slept.set(slept.get() + 1),
            Duration::from_secs(30),
            &|| slept.get() >= 2,
            || polls.set(polls.get() + 1),
        );
        assert_eq!((slept.get(), polls.get()), (2, 1));
    }

    /// An `ims1` line logged `secs` after [`RESET`], read with it.
    fn later_line(secs: u32) -> String {
        format!(
            "2026-12-12 05:{:02}:{:02} 11[IKE] <ims1|7> sending keep alive\n",
            11 + (22 + secs) / 60,
            (22 + secs) % 60
        )
    }

    #[test]
    fn a_reset_read_too_late_is_logged_once_and_not_rekeyed() {
        // A tick that ran long: the reset is read together with a line of
        // another connection logged 30 s after it.
        let mut rig = Rig::new("");
        rig.log
            .push(&format!("{RESET}{RESET_AGAIN}{}", later_line(30)));
        let lines = rig.poll(2);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0]
                .contains("ims0[30] (sent 0, expected 302), but the charon log was read 30s later")
                && lines[0].contains("none asked for"),
            "{lines:?}"
        );
        assert!(rig.rekeys.borrow().is_empty());
        // The ePDG's next request numbered 0 on the same SA says nothing new,
        // and nothing waits on an outcome.
        rig.log.push(RESET_AGAIN);
        assert!(rig.poll(4).is_empty());
        assert!(rig.poll(REKEY_OUTCOME_WAIT.as_secs() + 4).is_empty());
        assert!(rig.rekeys.borrow().is_empty());
    }

    #[test]
    fn a_reset_read_just_in_time_is_rekeyed() {
        let mut rig = Rig::new("");
        rig.log.push(&format!("{RESET}{}", later_line(29)));
        let lines = rig.poll(2);
        assert!(lines[0].contains("rekeying the IKE_SA"), "{lines:?}");
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
    }

    #[test]
    fn a_reset_whose_time_cannot_be_read_is_rekeyed() {
        // No timestamp on the reset: its age is unknown, and it is acted on
        // as before the age was checked.
        let mut rig = Rig::new("");
        rig.log.push(&format!(
            "<ims0|30> received message ID 0, expected 302, ignored\n{}",
            later_line(120)
        ));
        rig.poll(2);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
        // Nor does a newest line that is older than the reset make it stale.
        let mut rig = Rig::new("");
        rig.log.push(&format!(
            "{RESET}2026-12-12 05:10:00 11[IKE] <ims1|7> sending keep alive\n"
        ));
        rig.poll(2);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
    }

    #[test]
    fn lateness_is_measured_across_a_daylight_saving_change() {
        // Clocks go forward at 01:00 on 2026-03-29 in this zone: 00:59:50 to
        // 02:00:05 on the log's clock is 15 s, not an hour and 15 s.
        let tz = TimeZone::posix("WET0WEST,M3.5.0/1,M10.5.0").unwrap();
        let mut rig = Rig::new("");
        rig.watch = MsgIdResetWatch::with_time_zone(tz.clone());
        assert!(rig.poll(0).is_empty());
        rig.log.push(
            "2026-03-29 00:59:50 08[IKE] <ims0|30> received message ID 0, expected 302, ignored\n\
             2026-03-29 02:00:05 11[IKE] <ims1|7> sending keep alive\n",
        );
        rig.poll(2);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
        // The same 15 s on the log's clock in UTC is an hour and 15 s.
        let first = jiff::civil::date(2026, 3, 29).at(0, 59, 50, 0);
        let newest = jiff::civil::date(2026, 3, 29).at(2, 0, 5, 0);
        assert_eq!(reset_age(first, newest, &tz), Duration::from_secs(15));
        assert_eq!(
            reset_age(first, newest, &TimeZone::UTC),
            Duration::from_secs(3615)
        );
    }

    #[test]
    fn a_reset_in_the_hour_repeated_when_clocks_go_back_is_rekeyed() {
        // Clocks go back from 02:00 to 01:00 on 2026-10-25 in this zone, so
        // 01:59:50 happens twice. Read as the second one, the reset below is
        // 15 s old; read as the first, an hour and 15 s.
        let tz = TimeZone::posix("WET0WEST,M3.5.0/1,M10.5.0").unwrap();
        let mut rig = Rig::new("");
        rig.watch = MsgIdResetWatch::with_time_zone(tz.clone());
        assert!(rig.poll(0).is_empty());
        rig.log.push(
            "2026-10-25 01:59:50 08[IKE] <ims0|30> received message ID 0, expected 302, ignored\n\
             2026-10-25 02:00:05 11[IKE] <ims1|7> sending keep alive\n",
        );
        rig.poll(2);
        assert_eq!(*rig.rekeys.borrow(), vec![30]);
        let at = |h, m, s| jiff::civil::date(2026, 10, 25).at(h, m, s, 0);
        assert_eq!(reset_age(at(1, 59, 50), at(2, 0, 5), &tz), Duration::ZERO);
        // A newest time in the repeated hour is just as unknown.
        assert_eq!(reset_age(at(0, 59, 50), at(1, 0, 10), &tz), Duration::ZERO);
        // Times either side of that hour are still measured across it:
        // 00:59:50 summer time to 02:00:05 winter time is two hours and 15 s.
        assert_eq!(
            reset_age(at(0, 59, 50), at(2, 0, 5), &tz),
            Duration::from_secs(7215)
        );
    }
}
