use crate::error::{BridgeError, BridgeResult};
// Re-exported so callers name the budget through the transport they already
// use, rather than reaching into the worker module directly.
pub use crate::modules::at_worker::ResponseBudget;
use std::fmt;
use std::io::{Read, Write};
use std::path::Path;
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `pub(crate)` so `ims::agent::watchdog`'s budget-derivation test can recompute
/// the renewal worst case from the real constants rather than a copy of them.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// The most recent AT command this process issued, and when.
///
/// Recorded purely as a diagnostic for `ims::agent::watchdog`: when the
/// watchdog terminates a stalled line, "which AT command was it waiting on?" is
/// the first question anyone asks, and answering it in the log is the
/// difference between a five-second diagnosis and the live kernel-stack
/// forensics the 2026-08-16 incident needed.
///
/// A process-wide global rather than per-`AtCommander` state because agents run
/// one process per line, so there is exactly one interesting modem per process,
/// and threading a handle through every construction site would add parameters
/// to code paths that have no other reason to know about the watchdog.
static LAST_AT_COMMAND: Mutex<Option<(String, Instant)>> = Mutex::new(None);

fn record_last_at_command(cmd: &str) {
    let mut guard = LAST_AT_COMMAND.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((cmd.to_string(), Instant::now()));
}

/// The most recent AT command and when it was issued, if any.
pub(crate) fn last_at_command() -> Option<(String, Instant)> {
    LAST_AT_COMMAND
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}
const BAUD_RATE: u32 = 115200;

/// Matches `AT+CFUN=0` -> `AT+CFUN=1`'s settle time elsewhere in this
/// codebase (`supervise::sim_recovery::CFUN_CYCLE_DELAY`,
/// `vowifi::usim_bridge`'s in-place SIM reset) — the same modem-level
/// recipe, so the same wait.
const RADIO_CYCLE_DELAY: Duration = Duration::from_secs(4);

/// Slack added to the port's own timeout when waiting on the worker.
///
/// The worker applies the port timeout internally, so in normal operation it
/// always answers first and this outer wait never fires. It exists only to
/// catch the case the worker cannot report itself: its own `read(2)` never
/// returning.
pub(crate) const WORKER_GRACE: Duration = Duration::from_secs(2);

/// How long a caller waits for the device open of a port with this timeout
/// (#239): the same `timeout + WORKER_GRACE` the open's sync waits, so a failed
/// open costs no more than a failed sync. It covers the kernel's 5 s timeout
/// on the USB control transfer that raises DTR on open, so a device that is
/// slow but answering still opens.
fn open_bound(timeout: Duration) -> Duration {
    timeout + WORKER_GRACE
}

/// How long a caller waits for one command sent with this timeout before it
/// takes the worker for stuck: the timeout plus [`WORKER_GRACE`]. For callers
/// that must not give up on a command before the AT layer does
/// (`ims::registration_auth`).
pub(crate) fn command_wait(timeout: Duration) -> Duration {
    timeout + WORKER_GRACE
}

/// [`open_bound`] at [`DEFAULT_TIMEOUT`], for the budget derivations that count
/// a port open (`volte::sms`, `ims::agent::watchdog`).
#[cfg(test)]
pub(crate) const DEFAULT_OPEN_BOUND: Duration =
    Duration::from_secs(DEFAULT_TIMEOUT.as_secs() + WORKER_GRACE.as_secs());

/// `try_reopen`'s open loop. The old worker has to be scheduled, notice the
/// closed channel, and drop its port before we can open it, so a busy port is
/// tried again for a bounded window rather than once. A port that did not open
/// or sync in time ([`BridgeError::is_port_out_of_step`]) is not: the modem is not
/// answering, and a retry would cost another full bound (#239).
fn reopen_retrying<T>(
    path: &Path,
    mut open: impl FnMut() -> BridgeResult<T>,
    mut sleep: impl FnMut(Duration),
) -> Option<T> {
    const REOPEN_ATTEMPTS: usize = 20;
    const REOPEN_RETRY_DELAY: Duration = Duration::from_millis(100);
    for attempt in 0..REOPEN_ATTEMPTS {
        match open() {
            Ok(session) => return Some(session),
            Err(e) if e.is_port_out_of_step() => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "could not reopen the modem port; it is not answering"
                );
                return None;
            }
            // Expected while the abandoned worker still holds the flock.
            Err(_) if attempt + 1 < REOPEN_ATTEMPTS => sleep(REOPEN_RETRY_DELAY),
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "could not reopen the modem port; the previous worker is still holding it"
                );
            }
        }
    }
    None
}

/// An open of a port whose caller gave up on it (#239).
struct OpenAttempt {
    path: std::path::PathBuf,
    /// Tells this attempt's record apart from a later attempt's on the same
    /// port, so a finishing thread removes only its own.
    id: u64,
}

/// Opens whose caller gave up on them and that have not returned (#239).
/// While a port is here, opening it again fails at once, so no new open of it
/// starts. A port has more than one entry only when several opens of it were
/// already under way when it hung; that number does not grow.
static OUTSTANDING_OPENS: Mutex<Vec<OpenAttempt>> = Mutex::new(Vec::new());

static NEXT_OPEN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn outstanding_opens() -> std::sync::MutexGuard<'static, Vec<OpenAttempt>> {
    OUTSTANDING_OPENS.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long a worker may still be running after its owner let go of it
/// before it counts as stuck (#261): the longest response budget a worker
/// command is given (the SMS bulk listing's 30 s, `sms::reader`), plus
/// [`WORKER_GRACE`]. A worker that was merely slow has finished its command,
/// seen its channel closed and exited by then, releasing the port.
const STRANDED_AFTER: Duration = Duration::from_secs(30 + WORKER_GRACE.as_secs());

/// A port worker of this process that has not exited (#261).
struct LiveWorker {
    /// The port, as the open labels it (`open_session_deciding`).
    label: String,
    id: u64,
    /// When its owner let go of it: dropped the handle, gave up on its sync,
    /// or replaced it with a reopen. `None` while it is owned.
    released_at: Option<Instant>,
}

/// Every port worker that has not exited. A worker removes its own entry when
/// its thread ends, so an entry that was released long ago is a worker stuck
/// in `read(2)`, still holding its port's `flock`.
static LIVE_WORKERS: Mutex<Vec<LiveWorker>> = Mutex::new(Vec::new());

static NEXT_WORKER_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn live_workers() -> std::sync::MutexGuard<'static, Vec<LiveWorker>> {
    LIVE_WORKERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a worker of this process, released at least `after` ago, still
/// holds `label`.
fn stranded_worker_holds(label: &str, after: Duration) -> bool {
    live_workers()
        .iter()
        .any(|w| w.label == label && w.released_at.is_some_and(|at| at.elapsed() >= after))
}

/// The owner's claim on a worker. Dropping it, or [`WorkerLease::release`],
/// records when the owner let go (the first time only).
struct WorkerLease(u64);

impl WorkerLease {
    fn release(&self) {
        if let Some(w) = live_workers().iter_mut().find(|w| w.id == self.0) {
            w.released_at.get_or_insert_with(Instant::now);
        }
    }
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        self.release();
    }
}

/// Held by the worker thread: removes the worker's entry when the thread
/// ends, however it ends.
struct WorkerExit(u64);

impl Drop for WorkerExit {
    fn drop(&mut self) {
        live_workers().retain(|w| w.id != self.0);
    }
}

type OpenResult = Result<Box<dyn crate::modules::at_worker::AtPort>, OpenFailure>;

/// Why a device open failed, kept past the opener so the port's absence and
/// another holder's lock become typed errors (specs/170). `text` is the
/// opener's own message, which the error's text carries as before.
#[derive(Debug)]
pub(crate) struct OpenFailure {
    kind: OpenFailureKind,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenFailureKind {
    /// The device node does not exist (`ENOENT`).
    Missing,
    /// Another process holds the port (`flock` or `TIOCEXCL`).
    Busy,
    /// Anything else.
    Other,
}

impl OpenFailure {
    #[cfg(test)]
    pub(crate) fn missing(text: &str) -> Self {
        Self {
            kind: OpenFailureKind::Missing,
            text: text.into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn busy(text: &str) -> Self {
        Self {
            kind: OpenFailureKind::Busy,
            text: text.into(),
        }
    }

    /// The error for a failed open of `label`, in the words the untyped error
    /// always had (`supervise::agent_exit` reads `failed to open serial`).
    fn into_error(self, label: &str) -> BridgeError {
        let text = format!("failed to open serial {label}: {}", self.text);
        match self.kind {
            OpenFailureKind::Missing => BridgeError::PortMissing(text),
            OpenFailureKind::Busy => BridgeError::PortBusy(text),
            OpenFailureKind::Other => BridgeError::Discovery(text),
        }
    }
}

impl From<serialport::Error> for OpenFailure {
    /// `serialport` 4 reports a missing node as `Io(NotFound)` and a port
    /// held by another process (its `flock`, or `EBUSY` from `TIOCEXCL`) as
    /// `NoDevice`.
    fn from(e: serialport::Error) -> Self {
        let kind = match e.kind() {
            serialport::ErrorKind::Io(std::io::ErrorKind::NotFound) => OpenFailureKind::Missing,
            serialport::ErrorKind::NoDevice => OpenFailureKind::Busy,
            _ => OpenFailureKind::Other,
        };
        Self {
            kind,
            text: e.to_string(),
        }
    }
}

impl From<&str> for OpenFailure {
    fn from(text: &str) -> Self {
        Self {
            kind: OpenFailureKind::Other,
            text: text.into(),
        }
    }
}

impl From<String> for OpenFailure {
    fn from(text: String) -> Self {
        Self {
            kind: OpenFailureKind::Other,
            text,
        }
    }
}

/// Who has an open's result. The caller's timeout decision and the thread's
/// delivery both happen under [`OpenSlot::handoff`], so a port either reaches a
/// caller that is still waiting, or stays with the open's thread, which closes
/// it there. It is never dropped on the caller's thread, where a close that
/// hangs on a silent device would hold the caller again (#239 review).
enum Handoff {
    /// The open has not returned, and its caller is still waiting.
    Waiting,
    /// The open returned in time; the caller takes it.
    Delivered(OpenResult),
    /// The caller gave up. Whatever the open returns is the thread's to close.
    Abandoned,
    /// The thread ended without a result: its opener panicked.
    Gone,
    /// The caller has taken what was delivered.
    Taken,
}

struct OpenSlot {
    handoff: Mutex<Handoff>,
    changed: std::sync::Condvar,
}

impl OpenSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Handoff> {
        self.handoff.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The open thread's side of the handoff. Dropped without delivering (a
/// panicking opener), it still settles the slot and the record.
struct OpenDelivery {
    slot: std::sync::Arc<OpenSlot>,
    id: u64,
    delivered: bool,
}

impl OpenDelivery {
    fn deliver(mut self, result: OpenResult) {
        self.delivered = true;
        let mut handoff = self.slot.lock();
        if matches!(*handoff, Handoff::Waiting) {
            *handoff = Handoff::Delivered(result);
            self.slot.changed.notify_one();
            return;
        }
        // The caller gave up: close the port here, and only then let the next
        // open of it through.
        drop(handoff);
        drop(result);
        self.forget();
    }

    fn forget(&self) {
        outstanding_opens().retain(|o| o.id != self.id);
    }
}

impl Drop for OpenDelivery {
    fn drop(&mut self) {
        if self.delivered {
            return;
        }
        let mut handoff = self.slot.lock();
        if matches!(*handoff, Handoff::Waiting) {
            *handoff = Handoff::Gone;
            self.slot.changed.notify_one();
            return;
        }
        drop(handoff);
        self.forget();
    }
}

/// How the commands issued through this handle actually reach a modem.
enum Transport {
    /// A real serial port, owned by a worker thread
    /// (specs/039-at-stall-watchdog). The caller waits on a channel with its
    /// own deadline, so a `read(2)` that never returns costs a leaked worker
    /// rather than a frozen line.
    Worker {
        /// `None` between dropping a doomed worker's sender and installing a
        /// replacement — see `try_reopen`. A `None` here means no worker can be
        /// reached, which `dispatch` treats as dead.
        tx: Option<std::sync::mpsc::Sender<crate::modules::at_worker::Request>>,
        /// This worker's entry in [`LIVE_WORKERS`]; released with `tx`.
        lease: WorkerLease,
        timeout: Duration,
        /// Set once a command has timed out. The next command resyncs before
        /// doing anything else; if that fails the channel is dead and every
        /// further command fails fast rather than queueing behind a worker
        /// that may never come back.
        state: ChannelState,
    },
    /// An in-memory stream, used only by tests.
    ///
    /// No worker: an in-memory `Read` cannot block on a syscall, so the whole
    /// reason the worker exists does not apply, and giving every scripted test
    /// a thread would buy nothing. Verified at the time of writing that all 26
    /// `from_stream` call sites are inside `#[cfg(test)]`.
    Direct(Box<crate::modules::at_worker::Session>),
}

/// Whether this handle's link to its worker is still usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelState {
    Healthy,
    /// A command timed out; try to resync before the next one.
    Suspect,
    /// Resync and reopen both failed — the worker is stuck holding the port.
    Dead,
}

pub struct AtCommander {
    transport: Transport,
    /// Kept so a dead channel can attempt a fresh open before giving up
    /// (FR-036). `None` for the in-memory test transport, which has no path.
    path: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone)]
pub enum AtResponse {
    Ok(Vec<String>),
    Error(String),
    CmeError(u32, String),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum Urc {
    Ring,
    Clip(String),
    Cmti { storage: String, index: u32 },
    NoCarrier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkType {
    FourGLte,
    ThreeGUmts,
    TwoGEdge,
    NoSignal,
    NoSim,
    Unknown,
}

impl fmt::Display for NetworkType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetworkType::FourGLte => write!(f, "4G/LTE"),
            NetworkType::ThreeGUmts => write!(f, "3G/UMTS"),
            NetworkType::TwoGEdge => write!(f, "2G/EDGE"),
            NetworkType::NoSignal => write!(f, "No Signal"),
            NetworkType::NoSim => write!(f, "No SIM"),
            NetworkType::Unknown => write!(f, "Unknown"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkMode {
    Auto,
    Gsm,
    Wcdma,
    Lte,
}

impl NetworkMode {
    pub fn at_value(self) -> u8 {
        match self {
            NetworkMode::Auto => 0,
            NetworkMode::Gsm => 1,
            NetworkMode::Wcdma => 2,
            NetworkMode::Lte => 3,
        }
    }

    pub fn from_at_value(v: u8) -> Option<Self> {
        match v {
            0 => Some(NetworkMode::Auto),
            1 => Some(NetworkMode::Gsm),
            2 => Some(NetworkMode::Wcdma),
            3 => Some(NetworkMode::Lte),
            _ => None,
        }
    }
}

impl fmt::Display for NetworkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetworkMode::Auto => write!(f, "auto"),
            NetworkMode::Gsm => write!(f, "2g"),
            NetworkMode::Wcdma => write!(f, "3g"),
            NetworkMode::Lte => write!(f, "4g"),
        }
    }
}

impl FromStr for NetworkMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "auto" => Ok(NetworkMode::Auto),
            "2g" | "gsm" => Ok(NetworkMode::Gsm),
            "3g" | "wcdma" => Ok(NetworkMode::Wcdma),
            "4g" | "lte" => Ok(NetworkMode::Lte),
            _ => Err(format!("unknown network mode: {s}")),
        }
    }
}

/// The start of the error `query_imsi` returns when the modem refuses
/// `AT+CIMI`, which a modem whose SIM has failed does (`+CME ERROR: SIM
/// failure`). `supervise::sim_recovery` recognises an agent that exited on it.
pub const IMSI_READ_FAILED: &str = "AT+CIMI failed";

impl AtCommander {
    pub fn open(path: &Path) -> BridgeResult<Self> {
        Self::open_with_timeout(path, DEFAULT_TIMEOUT)
    }

    /// Like `open`, but with an explicit read timeout — used by
    /// `modules::discovery`'s AT-probe (specs/013-multi-card-vowifi FR-002),
    /// which tries several candidate serial interfaces per modem and wants a
    /// short per-candidate timeout rather than `DEFAULT_TIMEOUT`'s 5s.
    ///
    /// # Cross-process serialization (research/012 item 6) is already handled
    ///
    /// One physical AT port can have several independent OS processes wanting
    /// it — this half's own registration/renewal, `vowifi-usim-bridge`'s
    /// EAP-SIM APDUs over `AT+CSIM`, `modules::discovery`'s probes, and the
    /// modem SMS sweep (specs/038-reliable-sms-delivery). research/012 item 6
    /// named "an advisory `flock` on the device path inside `AtCommander::
    /// open`" as the escalation if this ever needed closing.
    ///
    /// An earlier version of this function did exactly that, with its own
    /// separate lock file handle. It was both redundant and actively broken:
    /// the `serialport` crate (confirmed in its source, v4.9.0) already opens
    /// exclusively by default — `TIOCEXCL` *and* a non-blocking exclusive
    /// `flock` on the device path itself, failing fast with a distinct,
    /// already-propagated error when another holder has it. Taking a second,
    /// separately-held lock on the same path before calling `serialport`'s
    /// own `open()` made *that* call's internal flock always fail (a process
    /// cannot hold two independently-acquired, conflicting flocks on one
    /// inode via different file descriptions — confirmed empirically) —
    /// every real-device open would have failed, always. Nothing here needs
    /// to add locking; `serialport` already provides it, correctly, for free.
    ///
    /// That still holds — but note it is *cross-process* exclusion only.
    /// Threads within this process contend through
    /// [`crate::modules::modem_lock::ModemLock`], and since
    /// specs/039-at-stall-watchdog the port itself is owned by a worker thread
    /// rather than by the returned handle: a `read(2)` that never comes back
    /// therefore strands that worker, and with it this `flock`, until the
    /// process exits. That is deliberate — see `modules::at_worker` for why
    /// bounding the caller is worth stranding the worker — but it means "the
    /// port is free again" is not something a surviving process can assume
    /// after a timeout. `AtCommander::ensure_usable` is what tries to find out.
    ///
    /// # It proves the channel is in step before returning (#237)
    ///
    /// A reply that another holder of the port abandoned (it timed out and
    /// closed mid-command) is delivered to the *next* opener, even after the
    /// open's flush, and would be read as our first command's answer. So the
    /// new worker runs `Session::sync` before this returns, bounded by
    /// `timeout`. A modem that cannot complete it fails here with
    /// [`BridgeError::PortOutOfStep`], whose text still reads
    /// `AT command timeout`, and the worker exits after its bounded sync,
    /// releasing the port.
    ///
    /// # The device open is bounded too (#239)
    ///
    /// The open itself runs on a thread of its own and is waited for at most
    /// `timeout + WORKER_GRACE`, so a modem that is attached but not answering
    /// cannot hold the caller: it fails with [`BridgeError::PortOpenStalled`]
    /// (`<port> did not open within N ms`), and while that open has not
    /// returned, every further open of the port in this process fails the same
    /// way at once (`an earlier open of <port> has not returned`). See
    /// `open_session_with`.
    pub fn open_with_timeout(path: &Path, timeout: Duration) -> BridgeResult<Self> {
        let session = Self::open_session(path, timeout)?;
        let thread_name = format!(
            "at-port-{}",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unknown".into())
        );
        Ok(Self {
            transport: Self::start_worker(session, timeout, thread_name)?,
            path: Some(path.to_path_buf()),
        })
    }

    /// A worker-backed commander over any stream, through the same worker
    /// spawn and sync as [`AtCommander::open_with_timeout`]. The caller sets
    /// the stream's own read timeout.
    #[cfg(test)]
    pub(crate) fn start_for_test<S: crate::modules::at_worker::AtPort + 'static>(
        stream: S,
        timeout: Duration,
    ) -> BridgeResult<Self> {
        let session =
            crate::modules::at_worker::Session::new(Box::new(stream), timeout, "test-stream");
        Ok(Self {
            transport: Self::start_worker(session, timeout, "at-port-test".into())?,
            path: None,
        })
    }

    /// Hand `session` to a new worker thread and wait, bounded, for its sync.
    /// Every real port session starts here: the open and the reopen.
    ///
    /// On failure our sender is dropped before returning. The worker finishes
    /// its bounded sync, finds the channel closed and exits, dropping the
    /// port and its `flock`. A worker wedged in `read(2)` during the sync is
    /// stranded exactly as a wedged command is (see `modules::at_worker`).
    fn start_worker(
        session: crate::modules::at_worker::Session,
        timeout: Duration,
        thread_name: String,
    ) -> BridgeResult<Transport> {
        let label = session.label().to_string();
        let (tx, worker_rx) = std::sync::mpsc::channel();
        let id = NEXT_WORKER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Recorded before the thread starts, so its exit always finds it.
        live_workers().push(LiveWorker {
            label: label.clone(),
            id,
            released_at: None,
        });
        let lease = WorkerLease(id);
        let exit = WorkerExit(id);
        std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let _exit = exit;
                crate::modules::at_worker::run(session, worker_rx)
            })
            .map_err(|e| {
                BridgeError::Discovery(format!("could not start the AT port worker: {e}"))
            })?;
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let synced = tx
            .send(crate::modules::at_worker::Request::Sync { reply: reply_tx })
            .is_ok()
            && matches!(reply_rx.recv_timeout(timeout + WORKER_GRACE), Ok(Ok(())));
        if !synced {
            drop(tx);
            lease.release();
            return Err(BridgeError::PortOutOfStep(format!(
                "{label} did not answer its sync within {} ms",
                timeout.as_millis()
            )));
        }
        Ok(Transport::Worker {
            tx: Some(tx),
            lease,
            timeout,
            state: ChannelState::Healthy,
        })
    }

    fn open_session(
        path: &Path,
        timeout: Duration,
    ) -> BridgeResult<crate::modules::at_worker::Session> {
        let device = path.to_string_lossy().into_owned();
        Self::open_session_with(path, timeout, move || {
            serialport::new(device, BAUD_RATE)
                .timeout(timeout)
                .open()
                .map(|port| Box::new(port) as Box<dyn crate::modules::at_worker::AtPort>)
                .map_err(OpenFailure::from)
        })
    }

    /// Opens `path` through `opener` on a thread of its own, and waits for it
    /// at most [`open_bound`]`(timeout)` (#239).
    ///
    /// The device open is the one step of a session that used to run on the
    /// caller's thread with no bound. On a modem that is still attached but no
    /// longer answering (a stalled USB/IP link, a wedged hub), `open(2)` does
    /// not return. Raising DTR on open is a USB control transfer; it times out
    /// and the kernel cannot cancel it on the silent link (`usb_wwan_dtr_rts`
    /// → `usb_control_msg` → `usb_kill_urb`). An open behind a close stuck the
    /// same way waits for the tty's lock instead (`tty_lock_interruptible`).
    /// Both kernel stacks were taken live on 2026-11-28. The caller waited with
    /// it: the SMS sweep sat in it until the watchdog stopped the agent and the
    /// line registered in full. Now the caller gets the port in time, or
    /// [`BridgeError::PortOpenStalled`], which every open-retry loop already
    /// declines to retry.
    ///
    /// The thread is stranded as a wedged AT worker is. If its open completes
    /// after the caller left, it closes the port itself, releasing its `flock`.
    /// Until it returns, the port is recorded as having an outstanding open,
    /// and every further open of it in this process fails at once instead of
    /// stranding another thread. Only an open its caller gave up on is
    /// recorded: two opens of one port that each finish in time contend as
    /// they always have, through the port's exclusive lock.
    fn open_session_with(
        path: &Path,
        timeout: Duration,
        opener: impl FnOnce() -> OpenResult + Send + 'static,
    ) -> BridgeResult<crate::modules::at_worker::Session> {
        Self::open_session_deciding(path, timeout, opener, || {})
    }

    /// [`Self::open_session_with`], with `at_deadline` run when the wait has
    /// run out and the open has not returned, while the caller holds the
    /// handoff and before it gives up. Production passes nothing; a test uses it
    /// to make the open return at that moment.
    fn open_session_deciding(
        path: &Path,
        timeout: Duration,
        opener: impl FnOnce() -> OpenResult + Send + 'static,
        at_deadline: impl FnOnce(),
    ) -> BridgeResult<crate::modules::at_worker::Session> {
        let label = path.display().to_string();
        if outstanding_opens().iter().any(|o| o.path == path) {
            return Err(BridgeError::PortOpenStalled(format!(
                "an earlier open of {label} has not returned"
            )));
        }
        let id = NEXT_OPEN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let slot = std::sync::Arc::new(OpenSlot {
            handoff: Mutex::new(Handoff::Waiting),
            changed: std::sync::Condvar::new(),
        });
        let delivery = OpenDelivery {
            slot: slot.clone(),
            id,
            delivered: false,
        };
        std::thread::Builder::new()
            .name(format!(
                "at-open-{}",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "unknown".into())
            ))
            .spawn(move || delivery.deliver(opener()))
            .map_err(|e| {
                BridgeError::Discovery(format!("could not start the open of {label}: {e}"))
            })?;

        let bound = open_bound(timeout);
        let (mut handoff, _) = slot
            .changed
            .wait_timeout_while(slot.lock(), bound, |h| matches!(h, Handoff::Waiting))
            .unwrap_or_else(|e| e.into_inner());
        if matches!(*handoff, Handoff::Waiting) {
            at_deadline();
        }
        let result = match std::mem::replace(&mut *handoff, Handoff::Taken) {
            Handoff::Delivered(result) => result,
            Handoff::Waiting => {
                // Still under the handoff: the thread cannot deliver in
                // between, will find the open abandoned and close the port
                // itself, and the record is in place before it can look.
                *handoff = Handoff::Abandoned;
                outstanding_opens().push(OpenAttempt {
                    path: path.to_path_buf(),
                    id,
                });
                return Err(BridgeError::PortOpenStalled(format!(
                    "{label} did not open within {} ms",
                    bound.as_millis()
                )));
            }
            Handoff::Gone | Handoff::Abandoned | Handoff::Taken => {
                return Err(BridgeError::Discovery(format!(
                    "the open of {label} ended without a result"
                )))
            }
        };
        drop(handoff);
        let port = result.map_err(|e| {
            if e.kind == OpenFailureKind::Busy && stranded_worker_holds(&label, STRANDED_AFTER) {
                BridgeError::PortStranded(format!(
                    "failed to open serial {label}: an AT worker of this process is stuck on \
                     the port and holds its lock; this line needs to be restarted"
                ))
            } else {
                e.into_error(&label)
            }
        })?;
        Ok(crate::modules::at_worker::Session::new(
            port, timeout, label,
        ))
    }

    pub fn from_stream<S: Read + Write + Send + 'static>(stream: S, timeout: Duration) -> Self {
        Self {
            transport: Transport::Direct(Box::new(crate::modules::at_worker::Session::new(
                Box::new(crate::modules::at_worker::FixedTimeout(stream)),
                timeout,
                "stream",
            ))),
            path: None,
        }
    }

    pub fn reboot(&mut self) {
        // Fire-and-forget: modem will not send OK before it reboots
        self.send_command("AT+CFUN=1,1").ok();
    }

    /// `AT+CFUN=1,1`, reporting only an explicit refusal. A reset modem often
    /// answers nothing before it drops off the bus, so `OK`, a timeout or a
    /// port error all mean "the reset is under way". Only `ERROR` or
    /// `+CME ERROR` proves the module did not reset. An error that kept the
    /// command from being sent at all reads as "under way" too; that is safe
    /// only because initialisation refuses a line whose modem still lists a
    /// call ([`AtCommander::require_no_voice_call`]), so the line cannot come
    /// back into service on a reset that never happened.
    pub fn try_reboot(&mut self) -> Result<(), String> {
        match self.send_command("AT+CFUN=1,1") {
            Ok(AtResponse::Error(e)) => Err(format!("AT+CFUN=1,1 refused: {e}")),
            Ok(AtResponse::CmeError(code, e)) => {
                Err(format!("AT+CFUN=1,1 refused: +CME ERROR {code}: {e}"))
            }
            Ok(AtResponse::Ok(_)) | Err(_) => Ok(()),
        }
    }

    /// Soft radio-cycle (`AT+CFUN=0` -> `AT+CFUN=1`): drops and re-acquires
    /// network registration without power-cycling the module or
    /// re-enumerating USB, unlike `reboot`'s `AT+CFUN=1,1` (which resets the
    /// whole module and can move its ttyUSB path). Fire-and-forget like
    /// `reboot`, for the same reason — the caller (a scheduled/manual
    /// restart) already treats the card as `Recovering` and waits for it to
    /// come back on its own, so there is nothing useful to do with either
    /// command's response here.
    pub fn radio_restart(&mut self) {
        self.send_command("AT+CFUN=0").ok();
        std::thread::sleep(RADIO_CYCLE_DELAY);
        self.send_command("AT+CFUN=1").ok();
    }

    pub fn send_command(&mut self, cmd: &str) -> BridgeResult<AtResponse> {
        self.send(cmd, None)
    }

    /// Like [`AtCommander::send_command`], but for a command whose legitimate
    /// response outgrows the port's default bounds — a bulk listing such as
    /// `AT+CMGL="ALL"`. See [`ResponseBudget`] for why those bounds are
    /// per-command, and `sms::reader::BULK_LIST_BUDGET` for the values.
    pub fn send_command_within(
        &mut self,
        cmd: &str,
        budget: ResponseBudget,
    ) -> BridgeResult<AtResponse> {
        self.send(cmd, Some(budget))
    }

    fn send(&mut self, cmd: &str, budget: Option<ResponseBudget>) -> BridgeResult<AtResponse> {
        record_last_at_command(cmd);
        match &mut self.transport {
            Transport::Direct(session) => match budget {
                Some(budget) => session.send_command_within(cmd, budget),
                None => session.send_command(cmd),
            },
            Transport::Worker { .. } => {
                self.ensure_usable()?;
                let (reply_tx, reply_rx) = std::sync::mpsc::channel();
                self.dispatch(
                    crate::modules::at_worker::Request::Command {
                        cmd: cmd.to_string(),
                        budget,
                        reply: reply_tx,
                    },
                    reply_rx,
                    budget,
                )
            }
        }
    }

    /// Read one line, or fail on the deadline.
    ///
    /// The signature is unchanged for callers, but the *channel-state* decision
    /// underneath is not. A deadline reached with nothing buffered comes back
    /// from the worker as `Ok(None)` and leaves the channel `Healthy`; only then
    /// is it turned into the timeout error callers already handle. Treating an
    /// empty idle read as a worker error marked the channel `Suspect` on every
    /// poll of the circuit-switched URC loop, and the resync that followed
    /// discarded buffered bytes — silently dropping inbound `RING`/`+CMTI:`
    /// notifications, which is a strictly worse fault than the one being
    /// guarded against.
    pub fn read_line_raw(&mut self) -> BridgeResult<String> {
        let line = match &mut self.transport {
            Transport::Direct(session) => session.read_line_raw()?,
            Transport::Worker { .. } => {
                self.ensure_usable()?;
                let (reply_tx, reply_rx) = std::sync::mpsc::channel();
                self.dispatch(
                    crate::modules::at_worker::Request::ReadLine { reply: reply_tx },
                    reply_rx,
                    None,
                )?
            }
        };
        // Same error text as before, so `worker.rs`'s `contains("timeout")`
        // classification and every other caller keep working unchanged.
        line.ok_or_else(|| BridgeError::Discovery("AT read timeout".into()))
    }

    /// Hand a request to the worker and wait for it, bounded by our own
    /// deadline rather than the port's.
    ///
    /// The deadline is deliberately a little longer than the port's own
    /// timeout: the worker applies that timeout internally, so under normal
    /// operation it always answers first and this outer bound only fires when
    /// the worker itself is stuck in a syscall that will not return.
    ///
    /// `budget` is the one the worker was handed, so the two deadlines stay in
    /// step: a bulk listing that legitimately takes 30s must not be declared a
    /// stuck worker after the port's ordinary 5s.
    fn dispatch<T>(
        &mut self,
        request: crate::modules::at_worker::Request,
        reply_rx: std::sync::mpsc::Receiver<BridgeResult<T>>,
        budget: Option<ResponseBudget>,
    ) -> BridgeResult<T> {
        let Transport::Worker {
            tx, timeout, state, ..
        } = &mut self.transport
        else {
            unreachable!("dispatch is only reached on the worker transport");
        };
        let wait = command_wait(budget.map_or(*timeout, |b| b.timeout));
        let Some(tx) = tx.as_ref() else {
            *state = ChannelState::Dead;
            return Err(BridgeError::Discovery(
                "the AT port has no worker; this line needs to be restarted".into(),
            ));
        };
        if tx.send(request).is_err() {
            *state = ChannelState::Dead;
            return Err(BridgeError::Discovery(
                "the AT port worker has stopped".into(),
            ));
        }
        match reply_rx.recv_timeout(wait) {
            Ok(result) => {
                if result.is_err() {
                    // The worker answered, but the command failed -- most
                    // likely its own timeout. Treat the channel as suspect so
                    // the next command resyncs rather than risking a stale
                    // reply being read as its answer.
                    *state = ChannelState::Suspect;
                }
                result
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                *state = ChannelState::Suspect;
                Err(BridgeError::Discovery("AT command timeout".into()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                *state = ChannelState::Dead;
                Err(BridgeError::Discovery(
                    "the AT port worker has stopped".into(),
                ))
            }
        }
    }

    /// Bring a suspect channel back, or conclude it is dead (FR-036/FR-037).
    ///
    /// Cheapest remedy first. A resync costs two read-only round trips (the
    /// worker's `Session::sync`) and rescues the
    /// common case where the worker was merely slow -- no restart, no
    /// interruption. Only if the worker will not answer at all do we try a
    /// fresh open, which succeeds if the stuck worker has since finished and
    /// dropped the port. If that fails too, the port is held by a worker that
    /// is never coming back, and nothing short of restarting this process will
    /// free it -- so the channel is marked dead and every subsequent command
    /// fails immediately instead of queueing behind it.
    fn ensure_usable(&mut self) -> BridgeResult<()> {
        let state = match &self.transport {
            Transport::Worker { state, .. } => *state,
            Transport::Direct(_) => return Ok(()),
        };
        match state {
            ChannelState::Healthy => Ok(()),
            ChannelState::Dead => Err(BridgeError::Discovery(
                "the AT port is held by an abandoned operation and cannot be used;                  this line needs to be restarted"
                    .into(),
            )),
            ChannelState::Suspect => {
                if self.try_resync() {
                    if let Transport::Worker { state, .. } = &mut self.transport {
                        *state = ChannelState::Healthy;
                    }
                    return Ok(());
                }
                if self.try_reopen() {
                    return Ok(());
                }
                if let Transport::Worker { state, .. } = &mut self.transport {
                    *state = ChannelState::Dead;
                }
                Err(BridgeError::Discovery(
                    "the AT port could not be resynchronised or reopened;                      this line needs to be restarted"
                        .into(),
                ))
            }
        }
    }

    fn try_resync(&mut self) -> bool {
        let (tx, timeout) = match &self.transport {
            Transport::Worker {
                tx: Some(tx),
                timeout,
                ..
            } => (tx.clone(), *timeout),
            // No worker to ask.
            Transport::Worker { tx: None, .. } => return false,
            Transport::Direct(_) => return true,
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        if tx
            .send(crate::modules::at_worker::Request::Resync { reply: reply_tx })
            .is_err()
        {
            return false;
        }
        matches!(reply_rx.recv_timeout(timeout + WORKER_GRACE), Ok(Ok(())))
    }

    /// Try to take the port over with a brand-new worker.
    ///
    /// Dropping our sender first is what makes this reachable at all. A worker's
    /// `run` loop exits when every `Request` sender is gone, and only then does
    /// it drop the `Session` holding the port and its `flock`. While we kept the
    /// old `tx` alive, the old worker could never exit even after it had finished
    /// the command that made us suspicious, so `open_session` always failed with
    /// the port still held and this whole recovery path was dead code.
    ///
    /// It still cannot rescue a *genuinely* wedged worker: one parked in
    /// `read(2)` never returns to `recv()` and so never observes the closed
    /// channel. That case is what `ChannelState::Dead` and the process restart
    /// are for. What this rescues is the worker that was merely slow — it has
    /// since gone back to waiting, and now unwinds cleanly.
    fn try_reopen(&mut self) -> bool {
        let (
            Some(path),
            Transport::Worker {
                timeout, tx, lease, ..
            },
        ) = (self.path.clone(), &mut self.transport)
        else {
            return false;
        };
        let timeout = *timeout;
        // Release our end of the channel and let the old worker unwind.
        drop(tx.take());
        lease.release();

        let Some(session) = reopen_retrying(
            &path,
            || Self::open_session(&path, timeout),
            std::thread::sleep,
        ) else {
            return false;
        };
        // The reopened port syncs like a fresh open: the abandoned worker's
        // reply may still be on its way.
        let transport = match Self::start_worker(session, timeout, "at-port-reopen".into()) {
            Ok(transport) => transport,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "reopened the modem port, but it did not come back into step"
                );
                return false;
            }
        };
        tracing::warn!(
            path = %path.display(),
            "reopened the modem port after an abandoned AT operation; the previous worker              had released it"
        );
        self.transport = transport;
        true
    }

    pub fn check_signal(&mut self) -> BridgeResult<(u8, u8)> {
        match self.send_command("AT+CSQ")? {
            AtResponse::Ok(lines) => {
                for line in &lines {
                    if let Some(values) = line.strip_prefix("+CSQ: ") {
                        let parts: Vec<&str> = values.split(',').collect();
                        if parts.len() == 2 {
                            let rssi = parts[0].trim().parse().unwrap_or(99);
                            let ber = parts[1].trim().parse().unwrap_or(99);
                            return Ok((rssi, ber));
                        }
                    }
                }
                Err(BridgeError::Discovery("unexpected CSQ response".into()))
            }
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("CSQ failed: {e}")))
            }
        }
    }

    pub fn answer_call(&mut self) -> BridgeResult<()> {
        match self.send_command("ATA")? {
            AtResponse::Ok(_) => Ok(()),
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("ATA failed: {e}")))
            }
        }
    }

    /// Places an outbound voice call (spec 025). `ATD{number};` — the
    /// trailing `;` is what keeps this a voice call rather than a data call
    /// (3GPP TS 27.007). Symmetric with `answer_call`/`ATA`: `OK` means the
    /// modem accepted the dial attempt and started it, not that it was
    /// answered — final call disposition (busy, no answer, rejected,
    /// answered) arrives later as unsolicited result codes, the same way
    /// `RING` does for an inbound call, not as this command's own response.
    pub fn dial(&mut self, number: &str) -> BridgeResult<()> {
        match self.send_command(&format!("ATD{number};"))? {
            AtResponse::Ok(_) => Ok(()),
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("ATD failed: {e}")))
            }
        }
    }

    pub fn hangup(&mut self) -> BridgeResult<()> {
        match self.send_command("AT+CHUP")? {
            AtResponse::Ok(_) => Ok(()),
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("CHUP failed: {e}")))
            }
        }
    }

    /// Whether the modem still lists a voice call, via `AT+CLCC` (gh#160).
    ///
    /// Used after a locally-initiated `AT+CHUP` to confirm the call is really
    /// gone before the line is reused: a local hang-up often produces no
    /// `NO CARRIER`. A failed query is an `Err`, never `Ok(false)`: a broken
    /// AT channel says nothing about whether the call ended.
    pub fn has_voice_call(&mut self) -> BridgeResult<bool> {
        match self.send_command("AT+CLCC")? {
            AtResponse::Ok(lines) => Ok(clcc_lists_a_voice_call(&lines)),
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("CLCC failed: {e}")))
            }
        }
    }

    /// Initialisation gate (gh#160, Greptile on PR #175): a line must not be
    /// handed out while the modem may still carry a call. A worker can exit
    /// mid-hang-up, after a radio cycle, a reset it could not confirm or a port
    /// error, and the pool frees the line on any exit. This check before
    /// `Ready` is what guarantees the replacement starts on an empty line. A
    /// failed query is not an empty list, so it fails the init too; the pool
    /// retries on its backoff.
    pub fn require_no_voice_call(&mut self) -> Result<(), String> {
        match self.has_voice_call() {
            Ok(false) => Ok(()),
            Ok(true) => Err("modem still lists a voice call".into()),
            Err(e) => Err(format!("cannot confirm the line is free: {e}")),
        }
    }

    pub fn query_imei(&mut self) -> BridgeResult<String> {
        match self.send_command("AT+CGSN")? {
            // Digit-only, like `query_imsi` below — not just "first non-empty
            // line". A modem with command echo enabled (the power-on default
            // on some firmware; nothing here ever sends ATE0) puts the
            // echoed "AT+CGSN" text itself as the first response line, and a
            // bare non-empty check happily returns that literal string as
            // the "IMEI" — sent on to the network inside +sip.instance and
            // silently accepted (found live: a real IMS REGISTER went out
            // with `+sip.instance="<urn:gsma:imei:AT+CGSN>"`). GSMA IMEIs are
            // 14-16 ASCII digits (14 + optional check digit, sometimes an SVN
            // suffix), so requiring digits-only rejects the echo the same
            // way `query_imsi`'s digit filter already does.
            AtResponse::Ok(lines) => lines
                .into_iter()
                .find(|l| l.chars().all(|c| c.is_ascii_digit()) && l.len() >= 14 && l.len() <= 16)
                .ok_or_else(|| BridgeError::Discovery("AT+CGSN: no IMEI in response".into())),
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("AT+CGSN failed: {e}")))
            }
        }
    }

    pub fn query_imsi(&mut self) -> BridgeResult<String> {
        match self.send_command("AT+CIMI")? {
            AtResponse::Ok(lines) => lines
                .into_iter()
                .find(|l| l.chars().all(|c| c.is_ascii_digit()) && l.len() >= 6)
                .ok_or_else(|| BridgeError::Discovery("AT+CIMI: no IMSI in response".into())),
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("{IMSI_READ_FAILED}: {e}")))
            }
        }
    }

    /// Raw `AT+CPIN?` status string (e.g. `"READY"`, `"SIM PIN"`, `"SIM
    /// PUK"`) — interpreting what that means for a line's usability is the
    /// caller's job (`modules::discovery::probe_sim_status`,
    /// specs/013-multi-card-vowifi FR-006).
    pub fn query_cpin(&mut self) -> BridgeResult<String> {
        match self.send_command("AT+CPIN?")? {
            AtResponse::Ok(lines) => lines
                .into_iter()
                .find_map(|l| l.strip_prefix("+CPIN:").map(|s| s.trim().to_string()))
                .ok_or_else(|| BridgeError::Discovery("AT+CPIN?: no status in response".into())),
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("AT+CPIN? failed: {e}")))
            }
        }
    }

    /// Number of MNC digits (2 or 3) in the home network's IMSI, read from
    /// the SIM's EF_AD administrative data file (3GPP TS 31.102 §4.2.18):
    /// `AT+CRSM=176,28589,0,0,4` is READ BINARY (176) of file 0x6FAD
    /// (28589), 4 bytes. On success the response is e.g.
    /// `+CRSM: 144,0,"00000002"` — sw1=144 (0x90, success) and the 4th
    /// octet's low nibble is the MNC length. Errors out (rather than
    /// guessing) when the byte is absent or invalid — legacy 2G SIMs may
    /// omit it entirely (TS 51.011 makes it optional), and callers are
    /// expected to fall back to `query_cops_plmn`.
    pub fn query_mnc_length(&mut self) -> BridgeResult<u8> {
        match self.send_command("AT+CRSM=176,28589,0,0,4")? {
            AtResponse::Ok(lines) => {
                for line in &lines {
                    if let Some(rest) = line.strip_prefix("+CRSM:") {
                        let parts: Vec<&str> = rest.splitn(3, ',').collect();
                        if parts.len() < 3 {
                            return Err(BridgeError::Discovery(format!(
                                "EF_AD read returned no data: +CRSM:{rest}"
                            )));
                        }
                        let sw1: u32 = parts[0].trim().parse().unwrap_or(0);
                        if sw1 != 144 {
                            return Err(BridgeError::Discovery(format!(
                                "EF_AD read rejected by the SIM: +CRSM:{rest}"
                            )));
                        }
                        let data = parts[2].trim().trim_matches('"');
                        let Some(byte4) = data.get(6..8) else {
                            return Err(BridgeError::Discovery(format!(
                                "EF_AD shorter than 4 bytes (no MNC length byte): {data:?}"
                            )));
                        };
                        let mnc_len = u8::from_str_radix(byte4, 16).map_err(|_| {
                            BridgeError::Discovery(format!("EF_AD byte 4 not hex: {data:?}"))
                        })? & 0x0F;
                        if mnc_len == 2 || mnc_len == 3 {
                            return Ok(mnc_len);
                        }
                        return Err(BridgeError::Discovery(format!(
                            "EF_AD MNC length not 2 or 3 (unprogrammed?): {mnc_len}"
                        )));
                    }
                }
                Err(BridgeError::Discovery(
                    "AT+CRSM: no +CRSM line in response".into(),
                ))
            }
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("AT+CRSM failed: {e}")))
            }
        }
    }

    /// The registered (serving) PLMN as the raw numeric MCC+MNC string —
    /// 5 or 6 digits, so the MNC digit count is unambiguous. Sets numeric
    /// operator format and reads it as one concatenated command
    /// (`AT+COPS=3,2;+COPS?` — a single response round trip) rather than
    /// two, so the format switch and the query can't interleave with
    /// another AT user. Response: `+COPS: 0,2,"40443",7`. Errors when not
    /// registered to a network (`+COPS: 0` carries no operator field).
    pub fn query_cops_plmn(&mut self) -> BridgeResult<String> {
        match self.send_command("AT+COPS=3,2;+COPS?")? {
            AtResponse::Ok(lines) => {
                for line in &lines {
                    if let Some(rest) = line.strip_prefix("+COPS:") {
                        let parts: Vec<&str> = rest.splitn(4, ',').collect();
                        if parts.len() < 3 {
                            return Err(BridgeError::Discovery(format!(
                                "not registered to a network: +COPS:{rest}"
                            )));
                        }
                        let plmn = parts[2].trim().trim_matches('"');
                        if (plmn.len() == 5 || plmn.len() == 6)
                            && plmn.chars().all(|c| c.is_ascii_digit())
                        {
                            return Ok(plmn.to_string());
                        }
                        return Err(BridgeError::Discovery(format!(
                            "unexpected operator field in +COPS:{rest}"
                        )));
                    }
                }
                Err(BridgeError::Discovery(
                    "AT+COPS: no +COPS line in response".into(),
                ))
            }
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                Err(BridgeError::Discovery(format!("AT+COPS failed: {e}")))
            }
        }
    }

    pub fn query_phone_number(&mut self) -> BridgeResult<String> {
        match self.send_command("AT+CNUM")? {
            AtResponse::Ok(lines) => {
                for line in &lines {
                    if let Some(rest) = line.strip_prefix("+CNUM:") {
                        // +CNUM: "","+91XXXXXXXXXX",145
                        let parts: Vec<&str> = rest.splitn(3, ',').collect();
                        if parts.len() >= 2 {
                            let num = parts[1].trim().trim_matches('"');
                            if !num.is_empty() {
                                return Ok(num.to_string());
                            }
                        }
                    }
                }
                Ok("Unknown".to_string())
            }
            AtResponse::Error(_) | AtResponse::CmeError(_, _) => Ok("Unknown".to_string()),
        }
    }

    pub fn query_network_type(&mut self) -> BridgeResult<NetworkType> {
        match self.send_command("AT+QNWINFO")? {
            AtResponse::Ok(lines) => {
                for line in &lines {
                    if let Some(rest) = line.strip_prefix("+QNWINFO:") {
                        // +QNWINFO: "FDD LTE","46001","LTE BAND 3",1825
                        let act = rest
                            .trim()
                            .split(',')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .trim_matches('"');
                        let nt = if act.contains("LTE") {
                            NetworkType::FourGLte
                        } else if act.contains("WCDMA")
                            || act.contains("UMTS")
                            || act.contains("HSPA")
                        {
                            NetworkType::ThreeGUmts
                        } else if act.contains("GSM")
                            || act.contains("GPRS")
                            || act.contains("EDGE")
                        {
                            NetworkType::TwoGEdge
                        } else {
                            NetworkType::NoSignal
                        };
                        return Ok(nt);
                    }
                }
                Ok(NetworkType::NoSignal)
            }
            AtResponse::Error(_) | AtResponse::CmeError(_, _) => Ok(NetworkType::NoSignal),
        }
    }

    pub fn query_network_mode(&mut self) -> BridgeResult<NetworkMode> {
        match self.send_command(r#"AT+QCFG="nwscanmode""#)? {
            AtResponse::Ok(lines) => {
                for line in &lines {
                    if let Some(rest) = line.strip_prefix(r#"+QCFG: "nwscanmode","#) {
                        let val: u8 = rest
                            .trim()
                            .split(',')
                            .next()
                            .unwrap_or("0")
                            .trim()
                            .parse()
                            .unwrap_or(0);
                        return Ok(NetworkMode::from_at_value(val).unwrap_or(NetworkMode::Auto));
                    }
                    // Some firmware omits the quotes around value:
                    if let Some(rest) = line.strip_prefix("+QCFG: \"nwscanmode\",") {
                        let val: u8 = rest
                            .trim()
                            .split(',')
                            .next()
                            .unwrap_or("0")
                            .trim()
                            .parse()
                            .unwrap_or(0);
                        return Ok(NetworkMode::from_at_value(val).unwrap_or(NetworkMode::Auto));
                    }
                }
                Ok(NetworkMode::Auto)
            }
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => Err(BridgeError::Discovery(
                format!("query network mode failed: {e}"),
            )),
        }
    }

    pub fn set_network_mode(&mut self, mode: NetworkMode) -> BridgeResult<NetworkMode> {
        let cmd = format!(r#"AT+QCFG="nwscanmode",{}"#, mode.at_value());
        match self.send_command(&cmd)? {
            AtResponse::Ok(_) => {}
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => {
                return Err(BridgeError::Discovery(format!(
                    "set network mode failed: {e}"
                )));
            }
        }
        // Verify the change took effect
        let confirmed = self.query_network_mode()?;
        if confirmed != mode {
            return Err(BridgeError::Discovery(format!(
                "network mode mismatch after set: expected {mode}, got {confirmed}"
            )));
        }
        Ok(confirmed)
    }

    /// The modem's `<ims_conf>` (`AT+QCFG="ims"` → `+QCFG: "ims",<ims_conf>,
    /// <volte_cap>`): 0 = follow the MBN default, 1 = forcibly enable IMS,
    /// 2 = forcibly disable it. Only `<ims_conf>` is returned — `<volte_cap>`
    /// is derived by the modem from it and is not separately settable.
    pub fn query_ims_conf(&mut self) -> BridgeResult<u8> {
        match self.send_command(r#"AT+QCFG="ims""#)? {
            AtResponse::Ok(lines) => {
                for line in &lines {
                    if let Some(rest) = line.trim().strip_prefix(r#"+QCFG: "ims","#) {
                        return rest
                            .split(',')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .parse()
                            .map_err(|_| {
                                BridgeError::Discovery(format!(
                                    r#"AT+QCFG="ims": unparseable ims_conf in {line:?}"#
                                ))
                            });
                    }
                }
                Err(BridgeError::Discovery(
                    r#"AT+QCFG="ims": no +QCFG line in response"#.into(),
                ))
            }
            // Firmware without an IMS stack rejects the command outright.
            // That is a hard error, not "IMS is off": VoWiFi's correctness
            // depends on knowing the modem is not IMS-registered, and an
            // ERROR tells us nothing either way.
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => Err(BridgeError::Discovery(
                format!(r#"AT+QCFG="ims" failed: {e}"#),
            )),
        }
    }

    /// Sets `<ims_conf>`. The modem only applies it after a reboot
    /// (`AT+CFUN=1,1`) and persists it across power cycles, so the caller
    /// owns both the reboot and the re-verification — see
    /// `vowifi::ims_mode`.
    pub fn set_ims_conf(&mut self, ims_conf: u8) -> BridgeResult<()> {
        match self.send_command(&format!(r#"AT+QCFG="ims",{ims_conf}"#))? {
            AtResponse::Ok(_) => Ok(()),
            AtResponse::Error(e) | AtResponse::CmeError(_, e) => Err(BridgeError::Discovery(
                format!(r#"AT+QCFG="ims",{ims_conf} failed: {e}"#),
            )),
        }
    }
}

/// Whether an `AT+CLCC` response lists at least one voice call.
///
/// Each entry is `+CLCC: <id>,<dir>,<stat>,<mode>,<mpty>[,...]` (3GPP TS
/// 27.007 §7.18), where `<mode>` 0 is voice. Pure data and fax entries do
/// not count, so they cannot hold a voice line in cleanup. An entry whose
/// `<mode>` is unknown or unreadable counts as a call: a line kept busy a
/// little longer is better than one reused while a call is still up. Echo and
/// any other lines are ignored.
fn clcc_lists_a_voice_call(lines: &[String]) -> bool {
    lines.iter().any(|line| {
        let Some(fields) = line.trim().strip_prefix("+CLCC:") else {
            return false;
        };
        // 1 data, 2 fax (TS 27.007 §7.18). Everything else, including the
        // alternating voice/data modes, `9` unknown and an unreadable field,
        // is treated as a call.
        !matches!(fields.split(',').nth(3).map(str::trim), Some("1" | "2"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    // ---- gh#160: AT+CLCC after a local hang-up ----

    #[test]
    fn clcc_empty_list_is_no_call() {
        let mut at = make_commander("OK\r\n");
        assert!(!at.has_voice_call().unwrap());
    }

    #[test]
    fn clcc_active_voice_call_is_a_call() {
        let mut at = make_commander("+CLCC: 1,1,0,0,0,\"+919000000001\",145\r\nOK\r\n");
        assert!(at.has_voice_call().unwrap());
    }

    #[test]
    fn clcc_dialling_voice_call_is_a_call() {
        let mut at = make_commander("+CLCC: 1,0,2,0,0,\"+919000000001\",145\r\nOK\r\n");
        assert!(at.has_voice_call().unwrap());
    }

    #[test]
    fn clcc_data_entry_only_is_no_voice_call() {
        let mut at = make_commander("+CLCC: 1,0,0,1,0,\"\",128\r\nOK\r\n");
        assert!(!at.has_voice_call().unwrap());
    }

    #[test]
    fn clcc_echo_line_is_ignored() {
        let mut at = make_commander("AT+CLCC\r\nOK\r\n");
        assert!(!at.has_voice_call().unwrap());
    }

    #[test]
    fn clcc_error_is_not_an_empty_list() {
        let mut at = make_commander("ERROR\r\n");
        assert!(at.has_voice_call().is_err());
        let mut at = make_commander("+CME ERROR: 3\r\n");
        assert!(at.has_voice_call().is_err());
    }

    #[test]
    fn init_gate_passes_only_an_empty_call_list() {
        assert!(make_commander("OK\r\n").require_no_voice_call().is_ok());
        let listed = "+CLCC: 1,0,0,0,0,\"+919000000001\",145\r\nOK\r\n";
        assert!(make_commander(listed).require_no_voice_call().is_err());
        assert!(make_commander("ERROR\r\n").require_no_voice_call().is_err());
    }

    /// Mock stream: reads from a fixed byte buffer, discards writes.
    struct MockStream {
        reader: Cursor<Vec<u8>>,
    }

    impl MockStream {
        fn new(response: &str) -> Self {
            Self {
                reader: Cursor::new(response.as_bytes().to_vec()),
            }
        }
    }

    impl Read for MockStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reader.read(buf)
        }
    }

    impl Write for MockStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn make_commander(response: &str) -> AtCommander {
        AtCommander::from_stream(MockStream::new(response), Duration::from_secs(1))
    }

    #[test]
    fn dial_maps_ok_to_success() {
        let mut at = make_commander("OK\r\n");
        assert!(at.dial("+15551234567").is_ok());
    }

    #[test]
    fn dial_maps_error_to_failure() {
        let mut at = make_commander("ERROR\r\n");
        assert!(at.dial("15551234567").is_err());
    }

    #[test]
    fn dial_maps_cme_error_to_failure() {
        let mut at = make_commander("+CME ERROR: 30\r\n");
        assert!(at.dial("15551234567").is_err());
    }

    #[test]
    fn test_query_imei() {
        let mut at = make_commander("867584030123456\r\nOK\r\n");
        assert_eq!(at.query_imei().unwrap(), "867584030123456");
    }

    #[test]
    fn test_query_imei_skips_a_command_echo_line() {
        // A modem with command echo enabled (no ATE0 sent anywhere in this
        // codebase) puts the echoed "AT+CGSN" text as the first response
        // line — found live sending a real IMS REGISTER with
        // +sip.instance="<urn:gsma:imei:AT+CGSN>". The digit-only filter
        // must skip that line and find the real IMEI after it.
        let mut at = make_commander("AT+CGSN\r\n865396058758216\r\nOK\r\n");
        assert_eq!(at.query_imei().unwrap(), "865396058758216");
    }

    #[test]
    fn test_query_imei_rejects_a_too_short_digit_line() {
        // Not every all-digit line is a plausible IMEI — a stray short
        // numeric line (e.g. a status code on some other line) must not be
        // mistaken for one.
        let mut at = make_commander("123\r\n867584030123456\r\nOK\r\n");
        assert_eq!(at.query_imei().unwrap(), "867584030123456");
    }

    #[test]
    fn test_query_imsi() {
        let mut at = make_commander("404430000000000\r\nOK\r\n");
        assert_eq!(at.query_imsi().unwrap(), "404430000000000");
    }

    #[test]
    fn test_query_imsi_error() {
        let mut at = make_commander("ERROR\r\n");
        assert!(at.query_imsi().is_err());
    }

    #[test]
    fn test_query_cpin_ready() {
        let mut at = make_commander("+CPIN: READY\r\nOK\r\n");
        assert_eq!(at.query_cpin().unwrap(), "READY");
    }

    #[test]
    fn test_query_cpin_locked() {
        let mut at = make_commander("+CPIN: SIM PIN\r\nOK\r\n");
        assert_eq!(at.query_cpin().unwrap(), "SIM PIN");
    }

    #[test]
    fn test_query_cpin_error_no_sim() {
        let mut at = make_commander("+CME ERROR: 10\r\n");
        assert!(at.query_cpin().is_err());
    }

    #[test]
    fn test_query_phone_number_present() {
        let mut at = make_commander("+CNUM: \"\",\"+91XXXXXXXXXX\",145\r\nOK\r\n");
        assert_eq!(at.query_phone_number().unwrap(), "+91XXXXXXXXXX");
    }

    #[test]
    fn test_query_phone_number_error() {
        let mut at = make_commander("ERROR\r\n");
        assert_eq!(at.query_phone_number().unwrap(), "Unknown");
    }

    #[test]
    fn test_query_network_type_lte() {
        let mut at =
            make_commander("+QNWINFO: \"FDD LTE\",\"46001\",\"LTE BAND 3\",1825\r\nOK\r\n");
        assert_eq!(at.query_network_type().unwrap(), NetworkType::FourGLte);
    }

    #[test]
    fn test_query_network_type_wcdma() {
        let mut at = make_commander("+QNWINFO: \"WCDMA\",\"46001\",\"WCDMA 850\",4400\r\nOK\r\n");
        assert_eq!(at.query_network_type().unwrap(), NetworkType::ThreeGUmts);
    }

    #[test]
    fn test_query_network_type_gsm() {
        let mut at = make_commander("+QNWINFO: \"GSM\",\"46001\",\"GSM 900\",80\r\nOK\r\n");
        assert_eq!(at.query_network_type().unwrap(), NetworkType::TwoGEdge);
    }

    #[test]
    fn test_query_network_type_no_signal() {
        let mut at = make_commander("ERROR\r\n");
        assert_eq!(at.query_network_type().unwrap(), NetworkType::NoSignal);
    }

    #[test]
    fn test_query_network_mode() {
        let mut at = make_commander("+QCFG: \"nwscanmode\",3\r\nOK\r\n");
        assert_eq!(at.query_network_mode().unwrap(), NetworkMode::Lte);
    }

    #[test]
    fn test_network_mode_from_str() {
        assert_eq!("4g".parse::<NetworkMode>().unwrap(), NetworkMode::Lte);
        assert_eq!("2g".parse::<NetworkMode>().unwrap(), NetworkMode::Gsm);
        assert_eq!("3g".parse::<NetworkMode>().unwrap(), NetworkMode::Wcdma);
        assert_eq!("auto".parse::<NetworkMode>().unwrap(), NetworkMode::Auto);
        assert!("5g".parse::<NetworkMode>().is_err());
    }

    #[test]
    fn test_network_mode_display() {
        assert_eq!(NetworkMode::Lte.to_string(), "4g");
        assert_eq!(NetworkMode::Gsm.to_string(), "2g");
        assert_eq!(NetworkMode::Wcdma.to_string(), "3g");
        assert_eq!(NetworkMode::Auto.to_string(), "auto");
    }

    // Kills: NetworkType::fmt replaced with Ok(Default::default())
    #[test]
    fn test_network_type_display() {
        assert_eq!(NetworkType::FourGLte.to_string(), "4G/LTE");
        assert_eq!(NetworkType::ThreeGUmts.to_string(), "3G/UMTS");
        assert_eq!(NetworkType::TwoGEdge.to_string(), "2G/EDGE");
        assert_eq!(NetworkType::NoSignal.to_string(), "No Signal");
        assert_eq!(NetworkType::NoSim.to_string(), "No SIM");
        assert_eq!(NetworkType::Unknown.to_string(), "Unknown");
    }

    // Kills: NetworkMode::at_value returning wrong constant (0 or 1 for any variant)
    #[test]
    fn test_network_mode_at_value() {
        assert_eq!(NetworkMode::Auto.at_value(), 0);
        assert_eq!(NetworkMode::Gsm.at_value(), 1);
        assert_eq!(NetworkMode::Wcdma.at_value(), 2);
        assert_eq!(NetworkMode::Lte.at_value(), 3);
    }

    // Kills: NetworkMode::from_at_value match arms 0-3 deleted
    #[test]
    fn test_network_mode_from_at_value() {
        assert_eq!(NetworkMode::from_at_value(0), Some(NetworkMode::Auto));
        assert_eq!(NetworkMode::from_at_value(1), Some(NetworkMode::Gsm));
        assert_eq!(NetworkMode::from_at_value(2), Some(NetworkMode::Wcdma));
        assert_eq!(NetworkMode::from_at_value(3), Some(NetworkMode::Lte));
        assert_eq!(NetworkMode::from_at_value(4), None);
        assert_eq!(NetworkMode::from_at_value(255), None);
    }

    #[test]
    fn test_query_mnc_length_two_digits() {
        let mut at = make_commander("+CRSM: 144,0,\"00000002\"\r\nOK\r\n");
        assert_eq!(at.query_mnc_length().unwrap(), 2);
    }

    #[test]
    fn test_query_mnc_length_three_digits() {
        let mut at = make_commander("+CRSM: 144,0,\"01000003\"\r\nOK\r\n");
        assert_eq!(at.query_mnc_length().unwrap(), 3);
    }

    #[test]
    fn test_query_mnc_length_rejects_sim_error_status() {
        // sw1=106 (0x6A, file not found) — the SIM refused the read
        let mut at = make_commander("+CRSM: 106,130\r\nOK\r\n");
        assert!(at.query_mnc_length().is_err());
    }

    #[test]
    fn test_query_mnc_length_rejects_short_ef_ad() {
        // Legacy 2G SIM: EF_AD present but only 3 bytes, no MNC length byte
        let mut at = make_commander("+CRSM: 144,0,\"000000\"\r\nOK\r\n");
        assert!(at.query_mnc_length().is_err());
    }

    #[test]
    fn test_query_mnc_length_rejects_unprogrammed_value() {
        // 0xFF low nibble = 15 — neither 2 nor 3
        let mut at = make_commander("+CRSM: 144,0,\"000000FF\"\r\nOK\r\n");
        assert!(at.query_mnc_length().is_err());
    }

    #[test]
    fn test_query_mnc_length_at_error() {
        let mut at = make_commander("ERROR\r\n");
        assert!(at.query_mnc_length().is_err());
    }

    #[test]
    fn test_query_cops_plmn_five_digits() {
        let mut at = make_commander("+COPS: 0,2,\"40443\",7\r\nOK\r\n");
        assert_eq!(at.query_cops_plmn().unwrap(), "40443");
    }

    #[test]
    fn test_query_cops_plmn_six_digits() {
        let mut at = make_commander("+COPS: 0,2,\"405840\",7\r\nOK\r\n");
        assert_eq!(at.query_cops_plmn().unwrap(), "405840");
    }

    #[test]
    fn test_query_cops_plmn_not_registered() {
        // No operator field when unregistered
        let mut at = make_commander("+COPS: 0\r\nOK\r\n");
        assert!(at.query_cops_plmn().is_err());
    }

    #[test]
    fn test_query_cops_plmn_at_error() {
        let mut at = make_commander("ERROR\r\n");
        assert!(at.query_cops_plmn().is_err());
    }

    // Kills: || → && at line 296 (before UMTS) and 297 (before HSPA)
    #[test]
    fn test_query_network_type_umts_keyword() {
        let mut at = make_commander("+QNWINFO: \"UMTS\",\"46001\",\"UMTS 2100\",10812\r\nOK\r\n");
        assert_eq!(at.query_network_type().unwrap(), NetworkType::ThreeGUmts);
    }

    #[test]
    fn test_query_network_type_hspa_keyword() {
        let mut at = make_commander("+QNWINFO: \"HSPA\",\"46001\",\"WCDMA 2100\",10812\r\nOK\r\n");
        assert_eq!(at.query_network_type().unwrap(), NetworkType::ThreeGUmts);
    }

    // Kills: || → && at line 301 (before GPRS) and 302 (before EDGE)
    #[test]
    fn test_query_network_type_gprs_keyword() {
        let mut at = make_commander("+QNWINFO: \"GPRS\",\"46001\",\"GSM 900\",80\r\nOK\r\n");
        assert_eq!(at.query_network_type().unwrap(), NetworkType::TwoGEdge);
    }

    #[test]
    fn test_query_network_type_edge_keyword() {
        let mut at = make_commander("+QNWINFO: \"EDGE\",\"46001\",\"GSM 900\",80\r\nOK\r\n");
        assert_eq!(at.query_network_type().unwrap(), NetworkType::TwoGEdge);
    }

    // ---- #237: every open proves the channel is in step ----

    use crate::modules::at_worker::test_modem;
    use std::os::unix::net::UnixStream;

    fn socket_pair(read_timeout: Duration) -> (UnixStream, UnixStream) {
        let (ours, theirs) = UnixStream::pair().expect("socketpair");
        ours.set_read_timeout(Some(read_timeout))
            .expect("read timeout");
        (ours, theirs)
    }

    #[test]
    fn a_fresh_open_discards_the_previous_holders_late_reply() {
        // F2: the reply another holder abandoned is waiting when we open.
        let (ours, mut theirs) = socket_pair(Duration::from_millis(500));
        theirs
            .write_all(b"\r\n+CSIM: 4,\"FFFF\"\r\n\r\nOK\r\n")
            .expect("stale");
        let _events = test_modem::spawn(
            theirs,
            test_modem::Script::default().reply(
                "AT+CSQ",
                Duration::ZERO,
                "\r\n+CSQ: 21,99\r\n\r\nOK\r\n",
            ),
        );
        let mut at = AtCommander::start_for_test(ours, Duration::from_secs(2)).expect("open");
        assert_eq!(at.check_signal().expect("the first command"), (21, 99));
    }

    #[test]
    fn a_fresh_open_on_a_silent_port_fails_typed_within_its_bound() {
        let timeout = Duration::from_millis(300);
        let (ours, _theirs) = socket_pair(timeout);
        let started = Instant::now();
        let Err(e) = AtCommander::start_for_test(ours, timeout) else {
            panic!("a silent port must not open");
        };
        assert!(e.is_port_out_of_step(), "{e}");
        assert!(e.to_string().contains("AT command timeout"), "{e}");
        assert!(
            started.elapsed() < timeout + WORKER_GRACE + Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn an_open_that_fails_its_sync_releases_the_worker() {
        // The worker must exit and drop the port, or it holds the flock for
        // the life of the process and every later open fails.
        let timeout = Duration::from_millis(300);
        let (ours, mut theirs) = socket_pair(timeout);
        assert!(AtCommander::start_for_test(ours, timeout).is_err());
        theirs
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("read timeout");
        let deadline = Instant::now() + timeout + Duration::from_secs(1);
        let mut buf = [0u8; 256];
        loop {
            match theirs.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => panic!("unexpected read error: {e}"),
            }
            assert!(
                Instant::now() < deadline,
                "the worker still holds the port after its sync failed"
            );
        }
    }

    // ---- #239: the device open is bounded ----

    use crate::modules::at_worker::AtPort;

    type Opened = OpenResult;

    /// A port path of this test's own: the record of outstanding opens is
    /// process-wide, and tests run in parallel.
    fn test_port(name: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("/nonexistent/at-open-test/{name}"))
    }

    fn is_outstanding(path: &Path) -> bool {
        outstanding_opens().iter().any(|o| o.path == path)
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// An opener that blocks until the returned sender sends or is dropped,
    /// then returns `result`. It stands in for a USB serial device whose
    /// `open(2)` never returns (a DTR control transfer the kernel cannot
    /// cancel), which CI cannot produce; the thread, the channel, the bound and
    /// the record are real.
    fn held_open(
        result: Opened,
    ) -> (
        std::sync::mpsc::Sender<()>,
        impl FnOnce() -> Opened + Send + 'static,
    ) {
        let (release, held) = std::sync::mpsc::channel::<()>();
        (release, move || {
            let _ = held.recv();
            result
        })
    }

    fn read_until_eof(sock: &mut UnixStream, within: Duration) {
        UnixStream::set_read_timeout(sock, Some(Duration::from_millis(50))).expect("read timeout");
        let deadline = Instant::now() + within;
        let mut buf = [0u8; 64];
        loop {
            match sock.read(&mut buf) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => panic!("unexpected read error: {e}"),
            }
            assert!(Instant::now() < deadline, "the port was never closed");
        }
    }

    #[test]
    fn the_default_open_bound_is_the_bound_at_the_default_timeout() {
        assert_eq!(DEFAULT_OPEN_BOUND, open_bound(DEFAULT_TIMEOUT));
    }

    #[test]
    fn an_open_that_never_returns_fails_within_its_bound() {
        let path = test_port("never-returns");
        let timeout = Duration::from_millis(100);
        let (_held, opener) = held_open(Err("never reached".into()));
        let started = Instant::now();
        let Err(e) = AtCommander::open_session_with(&path, timeout, opener) else {
            panic!("an open that never returns must not succeed");
        };
        let took = started.elapsed();
        assert!(e.is_port_out_of_step(), "{e}");
        assert!(e.is_port_open_stalled(), "{e}");
        let text = e.to_string();
        assert!(text.contains("AT command timeout"), "{text}");
        assert!(
            text.contains(&format!("{} did not open within 2100 ms", path.display())),
            "{text}"
        );
        assert!(
            took >= open_bound(timeout) && took < open_bound(timeout) + Duration::from_millis(500),
            "{took:?}"
        );
        assert!(is_outstanding(&path));
    }

    #[test]
    fn an_open_in_time_is_handed_over_as_today() {
        let path = test_port("in-time");
        let timeout = Duration::from_secs(2);
        let (ours, theirs) = socket_pair(Duration::from_millis(500));
        let _events = test_modem::spawn(
            theirs,
            test_modem::Script::default().reply(
                "AT+CSQ",
                Duration::ZERO,
                "\r\n+CSQ: 21,99\r\n\r\nOK\r\n",
            ),
        );
        let session = AtCommander::open_session_with(&path, timeout, move || {
            Ok(Box::new(ours) as Box<dyn AtPort>)
        })
        .unwrap_or_else(|e| panic!("open: {e}"));
        let mut at = AtCommander {
            transport: AtCommander::start_worker(session, timeout, "at-port-test".into())
                .unwrap_or_else(|e| panic!("sync: {e}")),
            path: None,
        };
        assert_eq!(at.check_signal().expect("the first command"), (21, 99));
        assert!(!is_outstanding(&path));
    }

    #[test]
    fn an_open_error_keeps_its_text() {
        let path = test_port("missing");
        let Err(e) = AtCommander::open_session_with(&path, Duration::from_millis(100), || {
            Err("No such file or directory".into())
        }) else {
            panic!("a failed open must fail");
        };
        assert!(!e.is_port_out_of_step(), "{e}");
        assert_eq!(
            e.to_string(),
            format!(
                "discovery error: failed to open serial {}: No such file or directory",
                path.display()
            )
        );
        assert!(!is_outstanding(&path));
    }

    /// specs/170: a missing node and another holder's lock are typed, with
    /// the text the untyped error had, and any other failure stays untyped.
    #[test]
    fn a_missing_or_busy_port_is_typed_and_keeps_its_text() {
        let path = test_port("typed");
        let missing = "No such file or directory";
        let busy = "Unable to acquire exclusive lock on serial port";
        let Err(e) = AtCommander::open_session_with(&path, Duration::from_millis(100), move || {
            Err(OpenFailure::missing(missing))
        }) else {
            panic!("a failed open must fail");
        };
        assert!(matches!(e, BridgeError::PortMissing(_)), "{e:?}");
        assert_eq!(
            e.to_string(),
            format!(
                "discovery error: failed to open serial {}: {missing}",
                path.display()
            )
        );
        let Err(e) = AtCommander::open_session_with(&path, Duration::from_millis(100), move || {
            Err(OpenFailure::busy(busy))
        }) else {
            panic!("a failed open must fail");
        };
        assert!(matches!(e, BridgeError::PortBusy(_)), "{e:?}");
        assert_eq!(
            e.to_string(),
            format!(
                "discovery error: failed to open serial {}: {busy}",
                path.display()
            )
        );
        assert!(!is_outstanding(&path));
    }

    /// An entry for a worker of this process on `label`, released `ago`
    /// (`None`: still owned). Returns its id, for [`forget_worker`].
    fn record_worker(label: &str, ago: Option<Duration>) -> u64 {
        let id = NEXT_WORKER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        live_workers().push(LiveWorker {
            label: label.into(),
            id,
            released_at: ago.map(|d| Instant::now().checked_sub(d).expect("uptime")),
        });
        id
    }

    fn forget_worker(id: u64) {
        live_workers().retain(|w| w.id != id);
    }

    fn busy_open(path: &Path) -> BridgeError {
        let Err(e) = AtCommander::open_session_with(path, Duration::from_millis(100), || {
            Err(OpenFailure::busy(
                "Unable to acquire exclusive lock on serial port",
            ))
        }) else {
            panic!("a failed open must fail");
        };
        e
    }

    /// #261: the port's lock is our own, held by a worker released longer
    /// ago than any command it runs can take. The open says so, and no
    /// open-retry loop waits it out.
    #[test]
    fn a_lock_held_by_a_stuck_worker_of_this_process_is_reported_as_such() {
        let path = test_port("stranded");
        let label = path.display().to_string();
        let id = record_worker(&label, Some(STRANDED_AFTER + Duration::from_secs(1)));
        let e = busy_open(&path);
        forget_worker(id);
        assert!(e.is_port_stranded(), "{e:?}");
        assert!(e.is_port_out_of_step(), "not retried");
        let text = e.to_string();
        assert!(
            text.starts_with(&format!("discovery error: failed to open serial {label}: ")),
            "{text}"
        );
        assert!(text.contains("this line needs to be restarted"), "{text}");
    }

    /// A worker still owned, or released recently enough that it may be
    /// finishing its command, or on another port, leaves the lock a busy
    /// port, waited out as before.
    #[test]
    fn a_lock_is_busy_unless_a_stuck_worker_holds_that_port() {
        let path = test_port("not-stranded");
        let label = path.display().to_string();
        for (what, label, ago) in [
            ("owned", label.clone(), None),
            (
                "recently released",
                label.clone(),
                Some(Duration::from_secs(1)),
            ),
            (
                "another port",
                test_port("elsewhere").display().to_string(),
                Some(STRANDED_AFTER + Duration::from_secs(1)),
            ),
        ] {
            let id = record_worker(&label, ago);
            let e = busy_open(&path);
            forget_worker(id);
            assert!(matches!(e, BridgeError::PortBusy(_)), "{what}: {e:?}");
        }
    }

    /// A worker is recorded while it runs, released when its handle is
    /// dropped, and gone once its thread has ended.
    #[test]
    fn a_workers_entry_follows_its_handle_and_its_thread() {
        use crate::modules::at_worker::test_modem;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        ours.set_read_timeout(Some(Duration::from_millis(500)))
            .expect("read timeout");
        let _events = test_modem::spawn(theirs, test_modem::Script::default());
        let at = AtCommander::start_for_test(ours, Duration::from_secs(2)).expect("open");
        let Transport::Worker { lease, .. } = &at.transport else {
            panic!("a worker transport");
        };
        let id = lease.0;
        let entry = |id: u64| {
            live_workers()
                .iter()
                .find(|w| w.id == id)
                .map(|w| w.released_at.is_some())
        };
        assert_eq!(entry(id), Some(false), "recorded and owned");
        drop(at);
        let deadline = Instant::now() + Duration::from_secs(3);
        while entry(id).is_some() {
            assert!(Instant::now() < deadline, "the worker's entry outlived it");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_stuck_worker_is_one_released_past_its_longest_command() {
        let longest = crate::sms::reader::BULK_LIST_BUDGET
            .timeout
            .max(crate::modules::usim::AKA_RESPONSE_BUDGET.timeout);
        assert!(STRANDED_AFTER >= command_wait(longest));
    }

    /// The kinds `serialport` gives a missing node and a held port.
    #[test]
    fn serialport_errors_map_to_their_open_failure_kind() {
        use serialport::{Error, ErrorKind};
        let kind = |e: Error| OpenFailure::from(e).kind;
        assert_eq!(
            kind(Error::new(
                ErrorKind::Io(std::io::ErrorKind::NotFound),
                "No such file or directory"
            )),
            OpenFailureKind::Missing
        );
        assert_eq!(
            kind(Error::new(
                ErrorKind::NoDevice,
                "Unable to acquire exclusive lock on serial port"
            )),
            OpenFailureKind::Busy
        );
        assert_eq!(
            kind(Error::new(
                ErrorKind::Io(std::io::ErrorKind::PermissionDenied),
                "Permission denied"
            )),
            OpenFailureKind::Other
        );
        assert_eq!(
            kind(Error::new(ErrorKind::Unknown, "x")),
            OpenFailureKind::Other
        );
    }

    #[test]
    fn a_port_that_opens_after_its_caller_left_is_closed() {
        let path = test_port("opens-late");
        let (ours, mut theirs) = socket_pair(Duration::from_millis(500));
        let (release, opener) = held_open(Ok(Box::new(ours)));
        assert!(AtCommander::open_session_with(&path, Duration::from_millis(100), opener).is_err());
        assert!(is_outstanding(&path));
        release.send(()).expect("release the open");
        read_until_eof(&mut theirs, Duration::from_secs(3));
        wait_until("the late open's record is gone", || !is_outstanding(&path));
    }

    /// A port that reports, when it is dropped, which thread closed it and
    /// whether its open was still recorded as outstanding at that moment.
    struct WatchedPort {
        inner: UnixStream,
        path: std::path::PathBuf,
        closed: std::sync::mpsc::Sender<(Option<String>, bool)>,
    }

    impl Read for WatchedPort {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl Write for WatchedPort {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.inner.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    impl AtPort for WatchedPort {
        fn set_read_timeout(&mut self, timeout: Duration) -> std::io::Result<()> {
            UnixStream::set_read_timeout(&self.inner, Some(timeout))
        }
    }

    impl Drop for WatchedPort {
        fn drop(&mut self) {
            let _ = self.closed.send((
                std::thread::current().name().map(str::to_owned),
                is_outstanding(&self.path),
            ));
        }
    }

    #[test]
    fn a_port_delivered_as_its_caller_gives_up_is_closed_by_the_open_thread() {
        // The order from review: the open returns its port after the caller's
        // wait has run out but before the caller has decided. The port must not
        // be closed on the caller's thread, where a close that hangs on a
        // silent device would hold the caller again, and the record must stay
        // until that close is done.
        let path = test_port("delivers-at-deadline");
        let (ours, _theirs) = socket_pair(Duration::from_millis(500));
        let (closed_tx, closed) = std::sync::mpsc::channel();
        let port = WatchedPort {
            inner: ours,
            path: path.clone(),
            closed: closed_tx,
        };
        let (release, opener) = held_open(Ok(Box::new(port)));
        let result = AtCommander::open_session_deciding(
            &path,
            Duration::from_millis(100),
            opener,
            move || {
                release.send(()).expect("release the open");
                // Let the open return and reach the handoff this caller holds.
                std::thread::sleep(Duration::from_millis(200));
            },
        );
        assert!(result.is_err_and(|e| e.is_port_open_stalled()));
        let (thread, recorded) = closed
            .recv_timeout(Duration::from_secs(3))
            .expect("the late port is closed");
        assert_eq!(thread.as_deref(), Some("at-open-delivers-at-deadline"));
        assert!(recorded, "the record must outlive the close");
        wait_until("the late open's record is gone", || !is_outstanding(&path));
    }

    #[test]
    fn a_panicking_open_leaves_no_record_behind() {
        let path = test_port("panics");
        let (release, held) = std::sync::mpsc::channel::<()>();
        assert!(
            AtCommander::open_session_with(&path, Duration::from_millis(100), move || {
                let _ = held.recv();
                panic!("the opener failed in an unexpected way");
            })
            .is_err()
        );
        assert!(is_outstanding(&path));
        release.send(()).expect("release the open");
        wait_until("the panicked open's record is gone", || {
            !is_outstanding(&path)
        });
    }

    #[test]
    fn a_second_open_while_one_is_outstanding_fails_at_once() {
        let path = test_port("second-open");
        let (_held, opener) = held_open(Err("never reached".into()));
        assert!(AtCommander::open_session_with(&path, Duration::from_millis(100), opener).is_err());
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = called.clone();
        let started = Instant::now();
        let Err(e) = AtCommander::open_session_with(&path, Duration::from_millis(100), move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            Err("opened".into())
        }) else {
            panic!("an open behind an outstanding one must fail");
        };
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "{:?}",
            started.elapsed()
        );
        assert!(e.is_port_out_of_step(), "{e}");
        assert!(e.is_port_open_stalled(), "{e}");
        assert!(
            e.to_string().contains(&format!(
                "an earlier open of {} has not returned",
                path.display()
            )),
            "{e}"
        );
        assert!(
            !called.load(std::sync::atomic::Ordering::SeqCst),
            "no second open may be started"
        );
    }

    #[test]
    fn an_outstanding_open_does_not_block_another_port() {
        let stuck = test_port("stuck-port");
        let (_held, opener) = held_open(Err("never reached".into()));
        assert!(
            AtCommander::open_session_with(&stuck, Duration::from_millis(100), opener).is_err()
        );
        let (ours, _theirs) = socket_pair(Duration::from_millis(500));
        assert!(AtCommander::open_session_with(
            &test_port("other-port"),
            Duration::from_millis(100),
            move || Ok(Box::new(ours) as Box<dyn AtPort>),
        )
        .is_ok());
    }

    #[test]
    fn once_the_outstanding_open_returns_opens_work_again() {
        let path = test_port("returns");
        let (release, opener) = held_open(Err("Input/output error".into()));
        assert!(AtCommander::open_session_with(&path, Duration::from_millis(100), opener).is_err());
        release.send(()).expect("release the open");
        wait_until("the outstanding open's record is gone", || {
            !is_outstanding(&path)
        });
        let (ours, _theirs) = socket_pair(Duration::from_millis(500));
        assert!(
            AtCommander::open_session_with(&path, Duration::from_millis(100), move || {
                Ok(Box::new(ours) as Box<dyn AtPort>)
            })
            .is_ok()
        );
    }

    #[test]
    fn opens_already_in_flight_when_a_port_hangs_are_the_only_ones_left_behind() {
        // The SMS sweep and a refresh challenge may both be opening the port
        // when it hangs: each gives up and leaves its own open behind, and
        // after that no new open of the port starts.
        let path = test_port("hangs-mid-open");
        let (mut held, mut handles) = (Vec::new(), Vec::new());
        for _ in 0..2 {
            let (release, opener) = held_open(Err("never reached".into()));
            held.push(release);
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                AtCommander::open_session_with(&path, Duration::from_millis(100), opener)
                    .err()
                    .expect("a hung open fails")
            }));
        }
        for handle in handles {
            assert!(handle.join().expect("opener thread").is_port_open_stalled());
        }
        let entries = || {
            outstanding_opens()
                .iter()
                .filter(|o| o.path == path)
                .count()
        };
        assert_eq!(entries(), 2);
        assert!(
            AtCommander::open_session_with(&path, Duration::from_millis(100), || {
                Err("opened".into())
            })
            .is_err_and(|e| e.is_port_open_stalled())
        );
        assert_eq!(entries(), 2, "a refused open must not add an entry");
        drop(held);
        wait_until("both opens have returned", || entries() == 0);
    }

    #[test]
    fn opens_that_finish_in_time_are_not_recorded() {
        // Two opens of one port at once (the SMS sweep and a refresh challenge)
        // contend through the port's exclusive lock, as before: neither is
        // turned into an outstanding open.
        let path = test_port("concurrent");
        let open = |path: std::path::PathBuf| {
            std::thread::spawn(move || {
                AtCommander::open_session_with(&path, Duration::from_millis(500), || {
                    std::thread::sleep(Duration::from_millis(50));
                    Err("Unable to acquire exclusive lock on serial port".into())
                })
                .err()
                .expect("the scripted open fails")
            })
        };
        let (a, b) = (open(path.clone()), open(path.clone()));
        for e in [a.join().expect("first"), b.join().expect("second")] {
            assert!(!e.is_port_out_of_step(), "{e}");
        }
        assert!(!is_outstanding(&path));
    }

    #[test]
    fn reopen_does_not_retry_a_port_that_is_not_answering() {
        let (mut opens, mut sleeps) = (0, 0);
        let reopened: Option<()> = reopen_retrying(
            Path::new("/dev/ttyUSB0"),
            || {
                opens += 1;
                Err(BridgeError::PortOutOfStep("did not open".into()))
            },
            |_| sleeps += 1,
        );
        assert!(reopened.is_none());
        assert_eq!((opens, sleeps), (1, 0));
    }

    #[test]
    fn reopen_still_waits_out_a_busy_port() {
        let (mut opens, mut sleeps) = (0, 0);
        let reopened = reopen_retrying(
            Path::new("/dev/ttyUSB0"),
            || {
                opens += 1;
                if opens < 3 {
                    Err(BridgeError::Discovery(
                        "Unable to acquire exclusive lock".into(),
                    ))
                } else {
                    Ok(7)
                }
            },
            |_| sleeps += 1,
        );
        assert_eq!(reopened, Some(7));
        assert_eq!((opens, sleeps), (3, 2));
    }
}
