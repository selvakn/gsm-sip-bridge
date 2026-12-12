//! The injectable boundary between orchestration decision logic and the outside
//! world (specs/021-entrypoint-supervise-rust, research.md R1/R2).
//!
//! Every `docker/entrypoint.sh` shell-out — `ip`, `dig`, `swanctl`,
//! `stty`, raw serial AT writes, and the spawning/signalling/liveness-checking
//! of long-running children (`charon`, `pcscd`, the vowifi/volte agents, the
//! circuit-switched daemon, keepalive loops) — goes through [`CommandRunner`].
//! Decision logic (what to run, in what order, on what observed state) is
//! written against the trait, not against `std::process` directly, so it can be
//! exercised in tests without root, hardware, or any of those real processes.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// One long-running child process this feature's supervisors start (charon,
/// pcscd, an ims/carrier agent, the circuit-switched daemon, a keepalive
/// loop, ...). Constructed by the caller; `CommandRunner::spawn` decides how
/// to actually start it.
#[derive(Debug, Clone)]
pub struct ChildSpec {
    pub argv: Vec<String>,
    /// Run inside this network namespace via `ip netns exec`, matching the
    /// current script's per-line `ip netns exec "$netns" ...` invocations.
    pub netns: Option<String>,
    /// Tee stdout+stderr to this file, matching e.g. the ims-agent's
    /// `tee "$agent_log"` and charon's `> >(tee "$log_file")`.
    pub stdout_capture_path: Option<std::path::PathBuf>,
}

impl ChildSpec {
    pub fn new(argv: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            netns: None,
            stdout_capture_path: None,
        }
    }

    pub fn in_netns(mut self, netns: impl Into<String>) -> Self {
        self.netns = Some(netns.into());
        self
    }

    pub fn capture_stdout_to(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.stdout_capture_path = Some(path.into());
        self
    }
}

/// Opaque handle to a spawned child. Real impl maps it to a real
/// `std::process::Child`; the mock impl maps it to a synthetic bookkeeping
/// entry the test controls directly — callers never see a raw pid, so no test
/// needs a real OS process to exist (research.md R2).
///
/// # Deliberately neither `Copy` nor `Clone`
///
/// This handle is a *claim on a live child*, and [`CommandRunner::wait`] —
/// the one operation that ends the child's trackability for everyone —
/// consumes it. That is not stylistic. The most expensive defect in this
/// module's history was reaching a handle *after* something had waited on it.
///
/// [`RealCommandRunner::wait`] removes the table entry before blocking
/// (closing a pid-reuse race — see its doc comment), so a waited-on handle is
/// permanently un-signalable: a later `signal`/`is_alive` is a silent no-op
/// and the child can never be stopped, continued, or killed again.
/// `MockCommandRunner` did not model that, so the failure was invisible to
/// unit tests — it shipped **seven times**, in the vowifi-usim-bridge holder,
/// all three VoLTE supervision loops, the circuit-switched daemon loop, the
/// shared vowifi-sip-agent loop, and the per-line vowifi-ims-agent loop, and
/// was caught only by live hardware and code review, one site at a time.
///
/// Without `Copy`, `wait`'s by-value signature makes every one of those a
/// borrow-checker error. Three shapes remain, and they are the correct ones:
///
/// - **Sole owner, wants the exit status** — [`CommandRunner::wait`]. Only
///   reachable when nothing else holds the handle, which is the invariant
///   that was being violated.
/// - **Wants the child gone** — [`CommandRunner::reap`]. Borrows, because it
///   signals and then polls rather than untracking up front, so it is safe
///   even while others hold a claim.
/// - **Shared between a supervision loop and the shutdown plan** —
///   `Arc<ChildHandle>`. Both clones can `signal`/`is_alive`/`reap`; neither
///   can `wait`, which is exactly right.
///
/// If you want to clone this bare, you want `Arc<ChildHandle>` or `is_alive`.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct ChildHandle(u64);

impl ChildHandle {
    /// The handle's opaque identity, for logging and for test assertions that
    /// need to refer to a child *after* ownership has moved on (into an
    /// engine's `RefCell`, into a shutdown plan, into `reap`).
    ///
    /// Read-only on purpose: the tuple field stays private, so an id cannot
    /// be turned back into a `ChildHandle`. There is no way to fabricate a
    /// claim on a child you did not spawn.
    pub fn id(&self) -> u64 {
        self.0
    }
}

/// Signals sent to a [`ChildHandle`]. `Kill` (SIGKILL) is required, not
/// optional, for any child that may be blocked mid-AT-transaction on a serial
/// port — see the ordering-invariant tests in `shutdown.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
    Stop,
    Cont,
}

/// Poll bound for [`CommandRunner::reap`] at each of its two stages, matching
/// `shutdown`'s own `KILL_CONFIRM_MAX_POLLS` — a ~5s budget per stage, so a
/// process ignoring `SIGTERM` costs 5s before escalation rather than hanging
/// its supervision thread forever (which the `wait()` this replaced could).
const REAP_MAX_POLLS: u32 = 20;
const REAP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// The outcome of [`CommandRunner::http_get`].
///
/// Three states rather than `Option<String>`, because the healthcheck has to
/// tell "the daemon is not answering" apart from "the daemon answered but its
/// scrape could not be read". Collapsing them made a slow or truncated
/// `/metrics` encode report the *whole container* unhealthy — a new failure mode
/// introduced by upgrading this probe from a bare TCP connect, and one that a
/// large registry under load can plausibly trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpProbe {
    /// A 200 response, with its body.
    Body(String),
    /// The connection was established, but the response could not be read
    /// within the timeout, was malformed, or was not a 200. The endpoint is up;
    /// there is simply no body to draw conclusions from.
    ///
    /// Note this deliberately does *not* become a fault on its own. An endpoint
    /// that stays unreadable shows up as a gap in the metrics themselves, which
    /// is where a persistent scrape failure belongs; making it a container-level
    /// fault here would trade a real signal for a flaky one.
    Unreadable,
    /// Nothing answered at all.
    Unreachable,
}

impl HttpProbe {
    /// Whether the endpoint answered, regardless of what it said. This is the
    /// exact question the pre-existing bare TCP connect answered, so it keeps
    /// that check's behaviour unchanged.
    pub fn reachable(&self) -> bool {
        !matches!(self, HttpProbe::Unreachable)
    }

    /// The response body, or `""` when there is nothing to consult.
    pub fn body(&self) -> &str {
        match self {
            HttpProbe::Body(b) => b,
            HttpProbe::Unreadable | HttpProbe::Unreachable => "",
        }
    }
}

/// The outcome of [`CommandRunner::agent_status`]: one `StatusQuery` to a
/// line's IMS agent (specs/094).
///
/// Two states, mirroring what the HEALTHCHECK can conclude: the agent said
/// *something* (and the classifier decides whether it is healthy), or it said
/// nothing usable in time. A refused or timed-out connect, a read timeout, an
/// early close and an unparsable reply all collapse into `NoAnswer`, with the
/// error text kept for the fault message.
// One probe result exists at a time and is consumed at once, so the size of the
// largest control message (the status reply grows with each field the CLIs
// show) costs nothing worth an indirection at every construction site.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStatusProbe {
    /// One message, read before the timeouts. Any variant; the caller decides.
    Reply(crate::vowifi::control::ControlMessage),
    /// No usable answer, and why.
    NoAnswer(String),
}

/// What [`CommandRunner::poll`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildPoll {
    Running,
    /// The child has exited; `None` when it left no status (it died to a
    /// signal, or its status was already collected).
    Exited(Option<i32>),
}

/// The trait every orchestration decision is written against.
pub trait CommandRunner: Send + Sync {
    /// One-shot command, captures stdout/stderr/status. Replaces a direct
    /// `Command::new(...)` call site.
    fn run(&self, argv: &[&str]) -> io::Result<Output>;

    /// Same, prefixed with `ip netns exec <netns>` — replaces the current
    /// script's `ip netns exec "$netns" ...` invocations.
    fn run_in_netns(&self, netns: &str, argv: &[&str]) -> io::Result<Output>;

    /// Reads a log/state file (charon.log, a reset log, an agent's tee'd
    /// output, a P-CSCF source-path file). Modeled separately from `run`
    /// because the original script scrapes files that accumulate across the
    /// container's lifetime, independent of any single command's own stdout.
    fn read_file(&self, path: &Path) -> io::Result<String>;

    /// What `path` holds from byte `offset` on, and the offset it ends at, for
    /// a caller that follows a growing log every few seconds without reading
    /// it whole each time. An `offset` at or past the end reads nothing and
    /// returns the file's length, so a file that shrank (truncated or
    /// replaced) shows as an end before the offset. Bytes that are not UTF-8
    /// are replaced, not an error. A fake may serve it from
    /// [`Self::read_file`], as this default does; the real runner seeks.
    fn read_file_from(&self, path: &Path, offset: u64) -> io::Result<(String, u64)> {
        let all = self.read_file(path)?;
        let bytes = all.as_bytes();
        let len = bytes.len() as u64;
        match usize::try_from(offset) {
            Ok(start) if offset < len => {
                Ok((String::from_utf8_lossy(&bytes[start..]).into_owned(), len))
            }
            _ => Ok((String::new(), len)),
        }
    }

    /// Writes a rendered asset or state file.
    fn write_file(&self, path: &Path, contents: &str) -> io::Result<()>;

    /// Writes a file another process reads concurrently, so the reader sees
    /// either the old contents or the new, never a torn mix (specs/091
    /// contracts/files.md). The real runner writes `<path>.tmp` and renames it
    /// over `path`; a fake may simply store it.
    fn write_file_atomic(&self, path: &Path, contents: &str) -> io::Result<()> {
        self.write_file(path, contents)
    }

    /// Starts a long-running child, returns a handle to it.
    fn spawn(&self, spec: ChildSpec) -> io::Result<ChildHandle>;

    /// Starts a fire-and-forget child — matches the bash convention of
    /// backgrounding a command with a trailing `&` and never referencing its
    /// pid again. Not for `swanctl --initiate`: that client is tracked, so
    /// there is at most one per line and shutdown can reach it (#139).
    /// Deliberately
    /// returns no [`ChildHandle`]: there is no legitimate later use for one
    /// (nothing will ever signal or query this specific process again), and
    /// a caller holding a handle here would be tempted to track it — leading
    /// to exactly the bug this method exists to prevent (a real review
    /// finding: `spawn` + discard the handle still inserts a table entry
    /// that nothing ever reaps, so repeated recovery attempts over a
    /// long-running container's lifetime accumulate zombie processes and
    /// leaked table entries without bound). The real implementation still
    /// reaps the child (so it never becomes a zombie) — see
    /// `RealCommandRunner`'s doc comment on its own impl.
    fn spawn_detached(&self, spec: ChildSpec) -> io::Result<()>;

    /// Signals a previously spawned child. Best-effort, matching the current
    /// script's `kill ... 2>/dev/null || true` convention — a signal to an
    /// already-dead child is not an error.
    ///
    /// Borrows the handle, so the caller keeps it and can signal again.
    fn signal(&self, handle: &ChildHandle, sig: Signal);

    /// `kill -0`-equivalent liveness check. Borrows, so this is the operation
    /// to poll in a loop when the child must stay reachable — see
    /// [`ChildHandle`].
    fn is_alive(&self, handle: &ChildHandle) -> bool;

    /// Polls a child **and keeps its exit status**: [`ChildPoll::Running`]
    /// while it runs, [`ChildPoll::Exited`] with the status once it has.
    ///
    /// Use this, not `is_alive` followed by `wait`, when a caller must both
    /// stay free to signal the child while it runs and learn how it ended.
    /// [`RealCommandRunner::is_alive`] reaps an exited child and drops its
    /// table entry, so a `wait` after it finds nothing and returns `None`
    /// (specs/171: a recovery that had succeeded read as a timeout). The
    /// status is handed over exactly once: once `Exited` has been returned
    /// the entry is gone, and every later poll says `Exited(None)`.
    fn poll(&self, handle: &ChildHandle) -> ChildPoll;

    /// Blocks until the child exits, returns its exit status if available.
    ///
    /// **Consumes the handle, and is only correct for a sole owner.**
    /// [`RealCommandRunner::wait`] untracks the child *before* blocking, so
    /// from the moment this is called the child can never be signalled again
    /// — by anyone. Taking the handle by value is what enforces that: a
    /// handle shared with a supervision loop or with [`super::shutdown`] is
    /// held as an `Arc<ChildHandle>` and simply cannot be passed here.
    ///
    /// If you want the child *dead* rather than its exit status, you want
    /// [`reap`](Self::reap).
    fn wait(&self, handle: ChildHandle) -> Option<i32>;

    /// Terminates a child and confirms it is really gone: `SIGTERM`, poll
    /// until it exits, escalate to `SIGKILL` if it will not.
    ///
    /// This is the correct replacement for the `signal(Term); wait();` pair
    /// that used to appear at every restart path. That pair was wrong twice
    /// over: `signal()` alone never removes the entry from
    /// `RealCommandRunner`'s tracked-children table (an unbounded leak across
    /// a long-running container's restarts), and the `wait()` that was
    /// supposed to fix that untracked the child up front — so if anything
    /// else still held the handle, it was silently defeated from then on.
    ///
    /// Polling `is_alive` instead has neither problem: the entry is dropped
    /// only once the child has *actually exited*, so a concurrent holder
    /// keeps working right up until there is nothing left to signal. That
    /// makes this safe to call while others still hold a claim, which is why
    /// it borrows. It also terminates: an old charon that ignores `SIGTERM`
    /// gets `SIGKILL` rather than blocking a supervision thread forever.
    ///
    /// Provided, not required — there is one correct implementation, written
    /// in terms of the methods above, so no implementor can get it wrong.
    fn reap(&self, handle: &ChildHandle) {
        self.signal(handle, Signal::Term);
        for _ in 0..REAP_MAX_POLLS {
            if !self.is_alive(handle) {
                return;
            }
            self.sleep(REAP_POLL_INTERVAL);
        }
        self.signal(handle, Signal::Kill);
        for _ in 0..REAP_MAX_POLLS {
            if !self.is_alive(handle) {
                return;
            }
            self.sleep(REAP_POLL_INTERVAL);
        }
    }

    /// Blocks the calling thread for `d`. Routed through the runner (rather
    /// than a bare `std::thread::sleep` call at each site) so decision logic
    /// with real, load-bearing sleep durations (poll cadences, settle delays)
    /// stays exactly as tested as everything else: `MockCommandRunner`
    /// records the requested duration and returns immediately, so a
    /// table-driven test exercising a 15-attempt, 1s-apart poll loop runs in
    /// microseconds, not 15 real seconds — while still asserting the actual
    /// requested durations, so a change to a cadence constant still fails a
    /// test.
    fn sleep(&self, d: std::time::Duration);

    /// Best-effort TCP connect probe (matches the original script's `exec
    /// 3<>"/dev/tcp/$host/$port"` readiness/keepalive check) — `true` iff a
    /// connection was established within a short timeout. Routed through the
    /// runner like every other real-world effect so the vpcd-readiness gate
    /// and tunnel keepalive decision logic stay testable without a real
    /// socket.
    fn tcp_connect_ok(&self, host: &str, port: u16) -> bool;

    /// The same probe, performed **from inside `netns`**.
    ///
    /// A line's P-CSCF is reachable only through that line's own ePDG tunnel,
    /// which lives in that line's network namespace. Probing it from the
    /// default namespace therefore fails no matter how healthy the line is —
    /// not hypothetically: it made the container's `HEALTHCHECK` report every
    /// genuinely working deployment as unhealthy.
    fn tcp_connect_ok_in_netns(&self, netns: &str, host: &str, port: u16) -> bool;

    /// Best-effort connect probe on a Unix stream socket — `true` iff a
    /// connection was established. Used for pcscd's control socket: a
    /// systemd socket unit accepts the connect itself (and activates its
    /// service), a pcscd accepts it once it is serving, and a stale socket
    /// file nothing listens on refuses it.
    ///
    /// Never blocks. A blocking `connect(2)` on a Unix stream socket waits,
    /// with no timeout, for room in the listener's accept queue, so a pcscd
    /// that has stopped accepting clients would hang the caller and its
    /// poll bound would never be reached. A full queue therefore counts as
    /// "not ready", and the caller's own poll loop tries again.
    fn unix_connect_ok(&self, path: &Path) -> bool;

    /// `(device, inode)` of whatever is at `path`, or `None` if nothing is.
    /// Tells a socket file a freshly spawned daemon created apart from one
    /// that was already there before it started.
    fn path_identity(&self, path: &Path) -> Option<(u64, u64)>;

    /// Keeps one PC/SC context open on the pcscd behind the control socket
    /// for the rest of this process, re-establishing it whenever that
    /// pcscd goes away. Used while the host's pcscd serves the bridge: a
    /// pcscd started by systemd's socket activation runs with
    /// `--auto-exit` and exits about a minute after its last context
    /// closes. Every PC/SC client the bridge runs opens a context only for
    /// one operation, so without this one the host's pcscd would come and
    /// go between registrations, taking the vpcd reader (and every
    /// `vowifi-usim-bridge` session on it) and the enumerated USB readers
    /// with it. Idempotent: later calls in the same process do nothing.
    fn hold_pcsc_context(&self);

    /// Fetch a URL over plain HTTP/1.0.
    ///
    /// Exists so the container healthcheck can read the daemon's own
    /// `/metrics` rather than merely proving the port accepts a connection --
    /// a distinction that mattered on 2026-08-16, when the port answered
    /// perfectly while the line behind it had been unreachable for hours
    /// (specs/039-at-stall-watchdog, FR-020).
    ///
    /// Routed through the runner like every other real-world effect, so the
    /// healthcheck's decision logic stays a pure function over the body.
    fn http_get(&self, url: &str) -> HttpProbe;

    /// Ask the IMS agent listening on `addr` (`ip:port`) for its status: one
    /// `StatusQuery`, the same one `vowifi-status` sends, with a 1s connect
    /// and a 1s read bound.
    ///
    /// Exists for the container HEALTHCHECK (specs/094, research R3), which
    /// reads the agent's own verdict on its Gm connection instead of opening
    /// another TCP connection to the P-CSCF. Routed through the runner like
    /// [`http_get`](Self::http_get), and for the same reason: the agent
    /// listens on a veth address that exists only inside a running
    /// deployment, and the healthcheck's decision logic should stay a pure
    /// function over the answer.
    fn agent_status(&self, addr: &str) -> AgentStatusProbe;

    /// Resolve `host` to its IPv4 addresses via the system resolver
    /// (getaddrinfo, honoring `/etc/resolv.conf`). Replaces the `dig +short A`
    /// shell-out that used to back ePDG resolution, so the runtime image no
    /// longer needs `bind-tools` (specs/033-slim-optional-swu-image). Routed
    /// through the runner like every other real-world effect so
    /// `epdg_target::resolve_epdg` stays testable without real DNS.
    ///
    /// Deliberately NOT a byte-for-byte replacement for `dig +short A` — the
    /// documented behavioural deltas (all benign for ePDG selection, since any
    /// returned A record is a valid ePDG entry point):
    /// - **Address order.** getaddrinfo is `AF_UNSPEC` and applies RFC 6724
    ///   destination-address sorting; `dig +short A` returned records in server
    ///   order. When a name has multiple A records the *first* address — the
    ///   one `epdg_target::resolve_epdg` starts on — can therefore differ from what `dig`
    ///   would have picked.
    /// - **Literal IPs.** If `host` is already a literal IPv4 string,
    ///   getaddrinfo returns it as-is; the old `dig` path returned nothing
    ///   (it queried the literal as a name). A benign improvement.
    /// - **Timeout.** getaddrinfo blocks per `/etc/resolv.conf` (musl's default
    ///   is ~5s × 2 attempts) on the calling thread, with no flag to bound it —
    ///   comparable to `dig`'s own default, just no longer tunable via a CLI
    ///   flag. `epdg_target::resolve_epdg` calls this from a *per-line*
    ///   supervision thread (one per VoWiFi line), so a slow resolver blocks
    ///   only that one line's bring-up, not process startup; so does a move
    ///   off a silent ePDG (#278), which blocks only that line's own tick.
    fn resolve_host(&self, host: &str) -> io::Result<Vec<std::net::Ipv4Addr>>;
}

/// Production implementation: real `std::process::Command`/`Child`, real
/// filesystem I/O. Long-running children are tracked in an internal table
/// keyed by opaque [`ChildHandle`] so the trait's callers never touch a raw
/// pid directly (matching the mock's shape exactly).
pub struct RealCommandRunner {
    next_id: AtomicU64,
    children: Mutex<HashMap<u64, Child>>,
}

impl Default for RealCommandRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl RealCommandRunner {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            children: Mutex::new(HashMap::new()),
        }
    }

    fn build_command(spec: &ChildSpec) -> Command {
        let (program, args): (&str, &[String]) = match &spec.netns {
            Some(netns) => {
                // `ip netns exec <netns> <argv...>` — built once here so
                // every long-running child honors `spec.netns` the same way,
                // rather than each caller remembering the prefix itself.
                let mut cmd = Command::new("ip");
                cmd.args(["netns", "exec", netns]).args(&spec.argv);
                return cmd;
            }
            None => (spec.argv[0].as_str(), &spec.argv[1..]),
        };
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd
    }
}

impl CommandRunner for RealCommandRunner {
    fn run(&self, argv: &[&str]) -> io::Result<Output> {
        Command::new(argv[0]).args(&argv[1..]).output()
    }

    fn run_in_netns(&self, netns: &str, argv: &[&str]) -> io::Result<Output> {
        Command::new("ip")
            .args(["netns", "exec", netns])
            .args(argv)
            .output()
    }

    fn read_file(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn read_file_from(&self, path: &Path, offset: u64) -> io::Result<(String, u64)> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        if offset >= len {
            return Ok((String::new(), len));
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = Vec::new();
        file.take(len - offset).read_to_end(&mut buf)?;
        Ok((
            String::from_utf8_lossy(&buf).into_owned(),
            offset + buf.len() as u64,
        ))
    }

    fn write_file(&self, path: &Path, contents: &str) -> io::Result<()> {
        std::fs::write(path, contents)
    }

    fn write_file_atomic(&self, path: &Path, contents: &str) -> io::Result<()> {
        crate::ims::pcscf_files::write_atomic(path, contents)
    }

    fn spawn_detached(&self, spec: ChildSpec) -> io::Result<()> {
        let mut cmd = Self::build_command(&spec);
        if let Some(path) = &spec.stdout_capture_path {
            let file = std::fs::File::create(path)?;
            cmd.stdout(Stdio::from(file.try_clone()?));
            cmd.stderr(Stdio::from(file));
        }
        let mut child = cmd.spawn()?;
        // Never inserted into `self.children` — there is no handle for a
        // caller to hold, so nothing could ever remove it from that table.
        // Reaped by a dedicated thread instead (real review finding: without
        // this, a fire-and-forget child that WAS still inserted accumulated
        // an un-reapable table entry on every call, unboundedly, over a
        // long-running container's lifetime). This thread's only job is to
        // wait out the child so the kernel can release it; the exit status
        // is intentionally discarded, matching the bash original's own
        // `swanctl --initiate ... &` — its exit code was never checked
        // either.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    fn spawn(&self, spec: ChildSpec) -> io::Result<ChildHandle> {
        let mut cmd = Self::build_command(&spec);
        if let Some(path) = &spec.stdout_capture_path {
            let file = std::fs::File::create(path)?;
            cmd.stdout(Stdio::from(file.try_clone()?));
            cmd.stderr(Stdio::from(file));
        }
        let child = cmd.spawn()?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.children.lock().unwrap().insert(id, child);
        Ok(ChildHandle(id))
    }

    fn signal(&self, handle: &ChildHandle, sig: Signal) {
        // Holds `children`'s lock for the ENTIRE check-then-signal
        // sequence — including the external `kill` invocation itself — not
        // just the pid lookup. A prior version released the lock as soon as
        // the pid was read, then shelled out to `kill` afterward; a second
        // review pass caught the resulting race: a concurrent `is_alive`/
        // `wait` call on another thread (this runner is `Send + Sync` and
        // genuinely used from multiple per-line supervisor threads) could
        // reap the same child in that window, and the OS could reuse its
        // pid, before our own `kill` call ever ran — so the signal could
        // land on a completely unrelated process despite the try_wait()
        // check having passed moments earlier. Holding the lock across the
        // whole thing means no other call on this runner can reap (or be
        // reaped as) this handle while a signal for it is in flight; the
        // `kill` subprocess itself is near-instant, so the brief
        // process-wide serialization this adds is an acceptable trade for
        // actually closing the race, not just narrowing it.
        //
        // Why this closes it rather than just narrowing it: POSIX guarantees
        // a child's pid is NOT returned to the system's free pool until it
        // has both (a) exited and (b) been reaped by ITS OWN PARENT via
        // wait()/waitpid() — a zombie's pid is reserved the entire time it
        // sits unreaped, globally, not just "protected from us." The only
        // code in this whole process that ever calls wait()/try_wait() on a
        // handle tracked here is gated behind this same mutex (spawn_detached
        // reaps its OWN, unrelated children on a separate thread, never
        // touching `self.children`); this binary also registers no SIGCHLD
        // handler anywhere (grep the codebase: the only `signal::unix::
        // signal` call requests `SignalKind::terminate()`, and nothing uses
        // `tokio::process`, which is the only other thing that would install
        // one). So between this method's try_wait() and its `kill` call, the
        // pid cannot yet be reused by anything, in this process or any
        // other, because nothing capable of reaping it runs outside this
        // critical section. If a future change adds a second reaper of these
        // handles (e.g. a global SIGCHLD handler, or `tokio::process` for
        // these specific children) outside this lock, this reasoning stops
        // holding and the mutex alone no longer suffices.
        let mut children = self.children.lock().unwrap();
        let Some(child) = children.get_mut(&handle.0) else {
            return;
        };
        let pid = match child.try_wait() {
            Ok(None) => child.id(),
            _ => {
                children.remove(&handle.0);
                return;
            }
        };
        // Shells out to `kill` rather than a raw `libc::kill(2)` call: this
        // crate's gsm-sip-bridge/src must contain zero `unsafe` blocks
        // (tools/count-unsafe.sh), and this is exactly the original script's
        // own `kill -TERM/-KILL/-STOP/-CONT "$pid" 2>/dev/null || true`
        // convention — a signal to an already-exited process is expected to
        // fail silently, not to be treated as an error.
        let flag = match sig {
            Signal::Term => "-TERM",
            Signal::Kill => "-KILL",
            Signal::Stop => "-STOP",
            Signal::Cont => "-CONT",
        };
        let _ = Command::new("kill").args([flag, &pid.to_string()]).status();
    }

    fn is_alive(&self, handle: &ChildHandle) -> bool {
        let mut children = self.children.lock().unwrap();
        let Some(child) = children.get_mut(&handle.0) else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                // Exited (or errored checking) — remove so no later signal()
                // can reach a since-reused pid.
                children.remove(&handle.0);
                false
            }
        }
    }

    fn poll(&self, handle: &ChildHandle) -> ChildPoll {
        let mut children = self.children.lock().unwrap();
        let Some(child) = children.get_mut(&handle.0) else {
            return ChildPoll::Exited(None);
        };
        match child.try_wait() {
            Ok(None) => ChildPoll::Running,
            Ok(Some(status)) => {
                children.remove(&handle.0);
                ChildPoll::Exited(status.code())
            }
            Err(_) => {
                children.remove(&handle.0);
                ChildPoll::Exited(None)
            }
        }
    }

    fn wait(&self, handle: ChildHandle) -> Option<i32> {
        // Removed from the table before the (potentially blocking) wait()
        // call, both to release the lock while blocked and so the handle is
        // already gone — and therefore un-signalable — for the whole
        // duration of the wait, not just after it returns.
        let mut child = {
            let mut children = self.children.lock().unwrap();
            children.remove(&handle.0)?
        };
        child.wait().ok().and_then(|status| status.code())
    }

    fn sleep(&self, d: std::time::Duration) {
        std::thread::sleep(d);
    }

    fn tcp_connect_ok(&self, host: &str, port: u16) -> bool {
        use std::net::ToSocketAddrs;
        let Ok(mut addrs) = (host, port).to_socket_addrs() else {
            return false;
        };
        let Some(addr) = addrs.next() else {
            return false;
        };
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(3)).is_ok()
    }

    fn http_get(&self, url: &str) -> HttpProbe {
        use std::io::{Read, Write};
        use std::net::ToSocketAddrs;

        /// Everything from the connect attempt onwards. Split out so the
        /// distinction between "never connected" and "connected but unreadable"
        /// is structural rather than a flag threaded through `?`.
        fn fetch(addr: std::net::SocketAddr, authority: &str, path: &str) -> HttpProbe {
            let timeout = std::time::Duration::from_secs(3);
            let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, timeout) else {
                return HttpProbe::Unreachable;
            };
            // Past this point the endpoint has answered, so every failure is
            // `Unreadable` -- never `Unreachable`.
            if stream.set_read_timeout(Some(timeout)).is_err()
                || stream.set_write_timeout(Some(timeout)).is_err()
            {
                return HttpProbe::Unreadable;
            }
            // HTTP/1.0 so the server closes the connection when done and the
            // read below terminates without having to parse Content-Length.
            if write!(stream, "GET {path} HTTP/1.0\r\nHost: {authority}\r\n\r\n").is_err() {
                return HttpProbe::Unreadable;
            }
            let mut raw = String::new();
            if stream.read_to_string(&mut raw).is_err() {
                return HttpProbe::Unreadable;
            }
            let Some((head, body)) = raw.split_once("\r\n\r\n") else {
                return HttpProbe::Unreadable;
            };
            if !head.starts_with("HTTP/1.0 200") && !head.starts_with("HTTP/1.1 200") {
                return HttpProbe::Unreadable;
            }
            HttpProbe::Body(body.to_string())
        }

        // Deliberately hand-rolled rather than pulling in an HTTP client: the
        // only caller fetches one loopback URL from the healthcheck, and a new
        // dependency for that would be out of proportion. Every step is
        // bounded -- this runs inside a container HEALTHCHECK with its own 5s
        // limit, and a probe that hangs is a probe that reports nothing.
        let Some(rest) = url.strip_prefix("http://") else {
            return HttpProbe::Unreachable;
        };
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, format!("/{p}")),
            None => (rest, "/".to_string()),
        };
        let Some(addr) = authority.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
            return HttpProbe::Unreachable;
        };
        fetch(addr, authority, &path)
    }

    fn agent_status(&self, addr: &str) -> AgentStatusProbe {
        let bound = std::time::Duration::from_secs(1);
        match crate::vowifi::query_status_bounded(addr, bound, Some(bound)) {
            Ok(msg) => AgentStatusProbe::Reply(msg),
            Err(e) => AgentStatusProbe::NoAnswer(e.to_string()),
        }
    }

    fn tcp_connect_ok_in_netns(&self, netns: &str, host: &str, port: u16) -> bool {
        // Entering another network namespace in-process needs `setns`, which
        // would be the only `unsafe` in this binary (see tools/count-unsafe.sh).
        // Re-executing this same binary under `ip netns exec` gets there with
        // no unsafe and no extra runtime dependency — the same approach
        // orchestration already uses to put each IMS agent in its namespace,
        // and the reason `tcp-probe` exists as a subcommand.
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let port = port.to_string();
        self.run_in_netns(netns, &[&exe.to_string_lossy(), "tcp-probe", host, &port])
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    fn unix_connect_ok(&self, path: &Path) -> bool {
        use socket2::{Domain, SockAddr, Socket, Type};
        // Nonblocking, so a full accept queue fails with EAGAIN at once
        // instead of waiting for room (see the trait's doc comment). On a
        // Unix socket a nonblocking connect otherwise completes or fails
        // immediately; there is no in-progress state to wait out.
        let Ok(addr) = SockAddr::unix(path) else {
            return false;
        };
        let Ok(socket) = Socket::new(Domain::UNIX, Type::STREAM, None) else {
            return false;
        };
        socket.set_nonblocking(true).is_ok() && socket.connect(&addr).is_ok()
    }

    fn hold_pcsc_context(&self) {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let spawned = std::thread::Builder::new()
                .name("pcsc-context".into())
                .spawn(hold_pcsc_context_forever);
            if let Err(e) = spawned {
                println!("[supervise] could not start the PC/SC context holder: {e}");
            }
        });
    }

    fn path_identity(&self, path: &Path) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path)
            .ok()
            .map(|m| (m.dev(), m.ino()))
    }

    fn resolve_host(&self, host: &str) -> io::Result<Vec<std::net::Ipv4Addr>> {
        use std::net::{IpAddr, ToSocketAddrs};
        // Port 0 is irrelevant — only the A records matter. musl's
        // getaddrinfo reads /etc/resolv.conf, the same place the old `dig`
        // resolved from (the container's main netns, before per-line setup).
        Ok((host, 0u16)
            .to_socket_addrs()?
            .filter_map(|addr| match addr.ip() {
                IpAddr::V4(v4) => Some(v4),
                IpAddr::V6(_) => None,
            })
            .collect())
    }
}

/// How often the held PC/SC context checks that its pcscd is still there.
const PCSC_CONTEXT_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
/// How long to wait before trying again when no context can be opened.
const PCSC_CONTEXT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

/// What one check of a held PC/SC context found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ContextCheck {
    /// pcscd answered: keep the context.
    Alive,
    /// The context no longer reaches a pcscd: open a new one.
    Lost(String),
}

/// Classifies one check of a held context, a reader listing, which is a
/// round trip to pcscd. A context whose pcscd has exited fails it
/// (`SCardIsValidContext` would not, it checks only the client side).
/// "No readers" is a valid answer from a live pcscd, for example one
/// whose vpcd slots are not connected yet, so it keeps the context.
fn classify_context_check(result: Result<usize, pcsc::Error>) -> ContextCheck {
    match result {
        Ok(_) | Err(pcsc::Error::NoReadersAvailable) => ContextCheck::Alive,
        Err(e) => ContextCheck::Lost(e.to_string()),
    }
}

/// What [`run_pcsc_context_holder`] needs from the outside world, so the
/// loop can be driven without a pcscd.
trait PcscContextSource {
    type Context;
    /// Opens a context to pcscd (which starts a socket-activated pcscd).
    fn establish(&mut self) -> Result<Self::Context, String>;
    /// Checks that `ctx` still reaches a pcscd.
    fn check(&mut self, ctx: &Self::Context) -> ContextCheck;
    /// Waits `d`. Returns `false` to stop the loop (tests only; the real
    /// source never stops).
    fn sleep(&mut self, d: std::time::Duration) -> bool;
    fn log(&mut self, line: &str);
}

/// Holds one PC/SC context open for as long as `source` keeps the loop
/// going: checks it every [`PCSC_CONTEXT_CHECK_INTERVAL`], opens a new
/// one as soon as a check finds it lost, and retries a failed open every
/// [`PCSC_CONTEXT_RETRY_DELAY`]. A run of failed opens is logged once,
/// and the next successful open says so.
fn run_pcsc_context_holder<S: PcscContextSource>(source: &mut S) {
    let mut logged_failure = false;
    loop {
        match source.establish() {
            Ok(ctx) => {
                if logged_failure {
                    source.log("[supervise] PC/SC context to the host's pcscd open again");
                    logged_failure = false;
                }
                loop {
                    if !source.sleep(PCSC_CONTEXT_CHECK_INTERVAL) {
                        return;
                    }
                    if let ContextCheck::Lost(e) = source.check(&ctx) {
                        source.log(&format!(
                            "[supervise] PC/SC context to the host's pcscd lost ({e}); \
                             opening a new one"
                        ));
                        break;
                    }
                }
            }
            Err(e) => {
                if !logged_failure {
                    source.log(&format!(
                        "[supervise] cannot open a PC/SC context to the host's pcscd ({e}); \
                         retrying every {PCSC_CONTEXT_RETRY_DELAY:?}"
                    ));
                    logged_failure = true;
                }
                if !source.sleep(PCSC_CONTEXT_RETRY_DELAY) {
                    return;
                }
            }
        }
    }
}

/// The real [`PcscContextSource`]: pcsc-lite's client library.
struct RealPcscContextSource;

impl PcscContextSource for RealPcscContextSource {
    type Context = pcsc::Context;

    fn establish(&mut self) -> Result<pcsc::Context, String> {
        pcsc::Context::establish(pcsc::Scope::System).map_err(|e| e.to_string())
    }

    fn check(&mut self, ctx: &pcsc::Context) -> ContextCheck {
        classify_context_check(ctx.list_readers_len())
    }

    fn sleep(&mut self, d: std::time::Duration) -> bool {
        std::thread::sleep(d);
        true
    }

    fn log(&mut self, line: &str) {
        println!("{line}");
    }
}

/// The body of [`RealCommandRunner::hold_pcsc_context`]'s thread.
fn hold_pcsc_context_forever() {
    run_pcsc_context_holder(&mut RealPcscContextSource);
}

#[cfg(test)]
mod pcsc_context_holder_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::time::Duration;

    /// A scripted source: each `establish` and `check` takes the next
    /// scripted answer, and the loop stops once `sleeps_allowed` sleeps
    /// have happened. Contexts are numbered in the order they were opened,
    /// so a test can tell which one a check was made on.
    #[derive(Default)]
    struct FakeSource {
        establishes: VecDeque<Result<(), String>>,
        checks: VecDeque<ContextCheck>,
        sleeps_allowed: usize,
        opened: u32,
        /// `(context number, check result)` per check, in order.
        checked: Vec<(u32, ContextCheck)>,
        sleeps: Vec<Duration>,
        logs: Vec<String>,
    }

    impl PcscContextSource for FakeSource {
        type Context = u32;

        fn establish(&mut self) -> Result<u32, String> {
            self.establishes
                .pop_front()
                .expect("establish called more often than scripted")?;
            self.opened += 1;
            Ok(self.opened)
        }

        fn check(&mut self, ctx: &u32) -> ContextCheck {
            let result = self
                .checks
                .pop_front()
                .expect("check called more often than scripted");
            self.checked.push((*ctx, result.clone()));
            result
        }

        fn sleep(&mut self, d: Duration) -> bool {
            if self.sleeps.len() == self.sleeps_allowed {
                return false;
            }
            self.sleeps.push(d);
            true
        }

        fn log(&mut self, line: &str) {
            self.logs.push(line.to_string());
        }
    }

    fn lost(why: &str) -> ContextCheck {
        ContextCheck::Lost(why.to_string())
    }

    #[test]
    fn a_live_context_is_kept_and_checked_at_the_check_interval() {
        let mut source = FakeSource {
            establishes: VecDeque::from([Ok(())]),
            checks: VecDeque::from(vec![ContextCheck::Alive; 3]),
            sleeps_allowed: 3,
            ..Default::default()
        };
        run_pcsc_context_holder(&mut source);
        assert_eq!(source.opened, 1, "a live context is never replaced");
        assert_eq!(
            source.checked,
            vec![(1, ContextCheck::Alive); 3],
            "every check is made on the one context"
        );
        assert_eq!(source.sleeps, vec![PCSC_CONTEXT_CHECK_INTERVAL; 3]);
        assert!(source.logs.is_empty(), "{:?}", source.logs);
    }

    #[test]
    fn a_lost_context_is_replaced_at_once() {
        let mut source = FakeSource {
            establishes: VecDeque::from([Ok(()), Ok(())]),
            checks: VecDeque::from([
                ContextCheck::Alive,
                lost("Service was stopped"),
                ContextCheck::Alive,
            ]),
            sleeps_allowed: 3,
            ..Default::default()
        };
        run_pcsc_context_holder(&mut source);
        assert_eq!(source.opened, 2);
        assert_eq!(
            source.checked,
            vec![
                (1, ContextCheck::Alive),
                (1, lost("Service was stopped")),
                (2, ContextCheck::Alive),
            ]
        );
        assert_eq!(
            source.sleeps,
            vec![PCSC_CONTEXT_CHECK_INTERVAL; 3],
            "no retry delay before reopening after a loss"
        );
        assert_eq!(source.logs.len(), 1, "{:?}", source.logs);
        assert!(
            source.logs[0].contains("lost (Service was stopped)"),
            "{:?}",
            source.logs
        );
    }

    #[test]
    fn failed_opens_are_retried_and_logged_once_until_one_succeeds() {
        let mut source = FakeSource {
            establishes: VecDeque::from([
                Err("Service not available".to_string()),
                Err("Service not available".to_string()),
                Err("Service not available".to_string()),
                Ok(()),
            ]),
            checks: VecDeque::from([ContextCheck::Alive]),
            sleeps_allowed: 4,
            ..Default::default()
        };
        run_pcsc_context_holder(&mut source);
        assert_eq!(source.opened, 1);
        assert_eq!(source.checked, vec![(1, ContextCheck::Alive)]);
        assert_eq!(
            source.sleeps,
            vec![
                PCSC_CONTEXT_RETRY_DELAY,
                PCSC_CONTEXT_RETRY_DELAY,
                PCSC_CONTEXT_RETRY_DELAY,
                PCSC_CONTEXT_CHECK_INTERVAL,
            ]
        );
        assert_eq!(source.logs.len(), 2, "{:?}", source.logs);
        assert!(
            source.logs[0].contains("cannot open a PC/SC context")
                && source.logs[0].contains("Service not available"),
            "{:?}",
            source.logs
        );
        assert!(source.logs[1].contains("open again"), "{:?}", source.logs);
    }

    #[test]
    fn a_reopen_that_fails_after_a_loss_keeps_retrying() {
        // pcscd gone for good for a while: the context is lost, the first
        // reopens fail, a later one brings it back.
        let mut source = FakeSource {
            establishes: VecDeque::from([
                Ok(()),
                Err("Service not available".to_string()),
                Err("Service not available".to_string()),
                Ok(()),
            ]),
            checks: VecDeque::from([lost("Service was stopped"), ContextCheck::Alive]),
            sleeps_allowed: 4,
            ..Default::default()
        };
        run_pcsc_context_holder(&mut source);
        assert_eq!(source.opened, 2);
        assert_eq!(
            source.checked,
            vec![(1, lost("Service was stopped")), (2, ContextCheck::Alive)]
        );
        assert_eq!(
            source.sleeps,
            vec![
                PCSC_CONTEXT_CHECK_INTERVAL,
                PCSC_CONTEXT_RETRY_DELAY,
                PCSC_CONTEXT_RETRY_DELAY,
                PCSC_CONTEXT_CHECK_INTERVAL,
            ]
        );
        assert_eq!(source.logs.len(), 3, "{:?}", source.logs);
        assert!(source.logs[0].contains("lost"), "{:?}", source.logs);
        assert!(source.logs[1].contains("cannot open"), "{:?}", source.logs);
        assert!(source.logs[2].contains("open again"), "{:?}", source.logs);
    }

    #[test]
    fn no_readers_is_a_live_pcscd_and_any_other_error_is_a_lost_one() {
        assert_eq!(classify_context_check(Ok(0)), ContextCheck::Alive);
        assert_eq!(classify_context_check(Ok(42)), ContextCheck::Alive);
        assert_eq!(
            classify_context_check(Err(pcsc::Error::NoReadersAvailable)),
            ContextCheck::Alive
        );
        for e in [
            pcsc::Error::NoService,
            pcsc::Error::ServiceStopped,
            pcsc::Error::InvalidHandle,
            pcsc::Error::CommError,
        ] {
            assert!(
                matches!(classify_context_check(Err(e)), ContextCheck::Lost(_)),
                "{e:?} must replace the context"
            );
        }
    }
}

#[cfg(test)]
mod real_runner_tests {
    // Integration-style, not mock-based (constitution Principle I): these
    // exercise RealCommandRunner against genuinely spawned, always-available
    // processes (`true`, `sleep`) — no hardware/charon/pcscd needed, so no
    // mock justification applies here; this is exactly the kind of thing
    // that must NOT be tested only against MockCommandRunner; the previous
    // version of this file signaled a raw pid after reaping a child, which a
    // mock (which has no concept of PID reuse at all) could never have
    // caught.
    use super::*;

    /// A listener whose accept queue is already full: `listen(0)` admits one
    /// pending connection, which is made here and never accepted.
    fn listener_with_a_full_queue(path: &Path) -> (socket2::Socket, socket2::Socket) {
        use socket2::{Domain, SockAddr, Socket, Type};
        let addr = SockAddr::unix(path).unwrap();
        let listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        listener.bind(&addr).unwrap();
        listener.listen(0).unwrap();
        let queued = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        queued.connect(&addr).unwrap();
        (listener, queued)
    }

    #[test]
    fn read_file_from_returns_the_tail_and_where_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("charon.log");
        std::fs::write(&path, "line one\nline two\n").unwrap();
        let runner = RealCommandRunner::new();
        assert_eq!(
            runner.read_file_from(&path, 0).unwrap(),
            ("line one\nline two\n".to_string(), 18)
        );
        assert_eq!(
            runner.read_file_from(&path, 9).unwrap(),
            ("line two\n".to_string(), 18)
        );
        assert_eq!(
            runner.read_file_from(&path, 18).unwrap(),
            (String::new(), 18)
        );
        // Past the end: nothing, and the end, which is how a shrunk file shows.
        assert_eq!(
            runner.read_file_from(&path, 500).unwrap(),
            (String::new(), 18)
        );
        assert_eq!(
            runner.read_file_from(&path, u64::MAX).unwrap(),
            (String::new(), 18)
        );
        assert!(runner
            .read_file_from(&dir.path().join("absent"), 0)
            .is_err());
    }

    #[test]
    fn read_file_from_replaces_bytes_that_are_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("charon.log");
        std::fs::write(&path, b"ok \xff end\n").unwrap();
        let (text, end) = RealCommandRunner::new().read_file_from(&path, 0).unwrap();
        assert_eq!(end, 9);
        assert!(
            text.starts_with("ok ") && text.ends_with(" end\n"),
            "{text:?}"
        );
    }

    #[test]
    fn a_unix_listener_that_stopped_accepting_is_not_ready_and_does_not_block() {
        // A blocking connect would wait for room in the queue forever, and
        // the readiness poll around it would never reach its bound.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pcscd.comm");
        let _held = listener_with_a_full_queue(&path);
        let (tx, rx) = std::sync::mpsc::channel();
        let probe_path = path.clone();
        std::thread::spawn(move || {
            let _ = tx.send(RealCommandRunner::new().unix_connect_ok(&probe_path));
        });
        let ok = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("unix_connect_ok blocked on a full accept queue");
        assert!(!ok, "a full accept queue is not a pcscd ready for clients");
    }

    #[test]
    fn a_unix_listener_accepting_connections_is_ready() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pcscd.comm");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(RealCommandRunner::new().unix_connect_ok(&path));
    }

    #[test]
    fn a_missing_or_stale_unix_socket_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pcscd.comm");
        let runner = RealCommandRunner::new();
        assert!(!runner.unix_connect_ok(&path), "nothing at the path");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists(), "the socket file outlives its listener");
        // Other tests in this process spawn children at the same time. A
        // child forked while the listener was open holds a copy of its fd
        // until it execs (CLOEXEC acts only at exec), so the listener can
        // briefly outlive the drop and accept a connect. That copy is gone
        // within milliseconds; a file nobody listens on refuses for good.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while runner.unix_connect_ok(&path) {
            assert!(
                std::time::Instant::now() < deadline,
                "a file nobody listens on"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Polls `is_alive` until the child is gone, failing after 5 s. A
    /// fixed sleep before a single check failed under load: on a busy
    /// host (load average about 5 during `make test`) `true` had not been
    /// observed exiting 200 ms after its spawn.
    fn assert_exits_soon(runner: &RealCommandRunner, handle: &ChildHandle, what: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while runner.is_alive(handle) {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn a_reaped_child_is_removed_so_a_later_signal_is_a_safe_no_op() {
        let runner = RealCommandRunner::new();
        let handle = runner.spawn(ChildSpec::new(["true"])).unwrap();
        assert_exits_soon(&runner, &handle, "`true` should have exited by now");
        // Must not panic/error — and, per the fix, must not attempt to
        // signal the stale pid at all.
        runner.signal(&handle, Signal::Term);
        assert_eq!(runner.children.lock().unwrap().len(), 0);
    }

    /// `wait` untracks the child, and the type system now enforces that
    /// nothing can name it afterwards.
    ///
    /// This test used to end by calling `runner.signal(handle, Signal::Kill)`
    /// on the just-waited handle and asserting that it was harmlessly
    /// ignored. That line no longer compiles — `wait` takes the handle by
    /// value and `ChildHandle` is not `Copy` — which is the entire point of
    /// the change: the silent no-op that shipped seven times is now a
    /// borrow-checker error at the call site instead of something a test has
    /// to remember to check for.
    #[test]
    fn wait_untracks_the_child_and_consumes_the_handle() {
        let runner = RealCommandRunner::new();
        let handle = runner.spawn(ChildSpec::new(["true"])).unwrap();

        let status = runner.wait(handle);

        assert_eq!(status, Some(0));
        assert_eq!(runner.children.lock().unwrap().len(), 0);
        // `runner.signal(&handle, Signal::Kill);` here would be:
        //   error[E0382]: borrow of moved value: `handle`
    }

    #[test]
    fn a_handle_polled_via_is_alive_stays_signalable_the_whole_time_unlike_wait() {
        // Regression test for a real Greptile finding on the vowifi-usim-
        // bridge holder: its supervision loop used to block on wait(), which
        // (per wait_removes_the_entry_so_the_handle_cannot_be_signaled_
        // afterward above) removes the table entry before blocking — so
        // sim_recovery::reset_modem_sim's SIGSTOP/SIGCONT calls to that same
        // handle, issued from a different thread while the holder is still
        // alive, silently no-opped for the holder's entire lifetime.
        // Switching that loop to poll is_alive() instead keeps the table
        // entry — and therefore the handle's signalability — intact for as
        // long as the process is actually alive.
        let runner = std::sync::Arc::new(RealCommandRunner::new());
        let handle = runner.spawn(ChildSpec::new(["sleep", "2"])).unwrap();

        // Shared between the polling thread and this one — exactly the
        // `Arc<ChildHandle>` shape production now uses for a handle that a
        // supervision loop watches while something else must still signal it.
        let handle = std::sync::Arc::new(handle);
        let r1 = std::sync::Arc::clone(&runner);
        let h_poll = std::sync::Arc::clone(&handle);
        let poller = std::thread::spawn(move || {
            while r1.is_alive(&h_poll) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });

        // Give the poller a moment to start, then confirm the handle is
        // still genuinely tracked and signalable mid-flight — this is
        // exactly the property wait() breaks.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(runner.children.lock().unwrap().contains_key(&handle.0));
        runner.signal(&handle, Signal::Kill);
        poller.join().unwrap();
        assert!(!runner.is_alive(&handle));
    }

    #[test]
    fn a_still_running_child_can_be_signaled_and_is_observed_dead_after() {
        let runner = RealCommandRunner::new();
        let handle = runner.spawn(ChildSpec::new(["sleep", "30"])).unwrap();
        assert!(runner.is_alive(&handle));
        runner.signal(&handle, Signal::Kill);
        assert_exits_soon(&runner, &handle, "a killed child should be observed dead");
    }

    #[test]
    fn concurrent_signal_and_liveness_checks_on_the_same_handle_never_panic_or_misbehave() {
        // Regression test for the second review finding: signal() used to
        // release the table lock before actually shelling out to `kill`,
        // so a concurrent wait()/is_alive() on another thread could reap
        // the same handle (and the OS could reuse its pid) in that window.
        // Holding the lock for the whole check-then-signal sequence
        // serializes these instead of letting them interleave — this
        // hammers both from separate threads concurrently and just
        // requires it not to panic/deadlock and to end in a consistent
        // state (the child is gone, one way or another).
        let runner = std::sync::Arc::new(RealCommandRunner::new());
        let handle = runner.spawn(ChildSpec::new(["sleep", "2"])).unwrap();

        let handle = std::sync::Arc::new(handle);
        let r1 = std::sync::Arc::clone(&runner);
        let h1 = std::sync::Arc::clone(&handle);
        let liveness_checker = std::thread::spawn(move || {
            for _ in 0..50 {
                r1.is_alive(&h1);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });
        let r2 = std::sync::Arc::clone(&runner);
        let h2 = std::sync::Arc::clone(&handle);
        let signaler = std::thread::spawn(move || {
            r2.signal(&h2, Signal::Kill);
        });

        liveness_checker
            .join()
            .expect("liveness checker thread must not panic");
        signaler.join().expect("signaler thread must not panic");

        assert_exits_soon(&runner, &handle, "a killed child should be observed dead");
    }

    #[test]
    fn spawn_detached_never_leaves_a_table_entry_even_after_the_child_exits() {
        // Regression test for a real review finding: `spawn` + discarding
        // the handle still inserted an entry that nothing could ever remove
        // (no handle survives to call is_alive/wait/signal with). Repeating
        // this many times must never grow the table — spawn_detached must
        // never insert into it at all.
        let runner = RealCommandRunner::new();
        for _ in 0..10 {
            runner.spawn_detached(ChildSpec::new(["true"])).unwrap();
        }
        // Give the (near-instant) children a moment to actually exit, so
        // this also confirms they don't linger as zombies.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(
            runner.children.lock().unwrap().len(),
            0,
            "spawn_detached must never insert a tracked table entry"
        );
    }

    #[test]
    fn resolve_host_handles_a_literal_ip_and_a_local_name_without_network() {
        let runner = RealCommandRunner::new();
        // Literal IPv4 → itself, via getaddrinfo's numeric-host path (no DNS).
        assert_eq!(
            runner.resolve_host("127.0.0.1").unwrap(),
            vec![std::net::Ipv4Addr::LOCALHOST],
            "a literal IPv4 must resolve to itself"
        );
        // `localhost` is resolvable from /etc/hosts without a network. Tolerant
        // to IPv6-only environments (where the V4 filter yields an empty list):
        // the call must succeed, and any V4 it returns must be loopback.
        let localhost = runner.resolve_host("localhost").unwrap();
        assert!(
            localhost.is_empty() || localhost.contains(&std::net::Ipv4Addr::LOCALHOST),
            "localhost must resolve to loopback when it yields any IPv4, got {localhost:?}"
        );
    }
}

/// The handle-lifecycle contract, asserted against **both** implementations.
///
/// This module exists because of a specific, expensive failure mode: for the
/// whole of specs/021, `MockCommandRunner` and `RealCommandRunner` disagreed
/// about what `wait()` does to a handle, and every unit test in the module
/// ran only against the mock. The same bug shipped seven times, and each one
/// was found by live hardware or code review rather than by the 650-test
/// suite that was supposed to cover exactly this code.
///
/// "Hardware" and "OS process semantics" are different axes. The mock is a
/// legitimate stand-in for the first; it was never entitled to invent its own
/// answers for the second. Anything asserted here runs twice — once against
/// the mock, once against real `sleep`/`true` processes — so a future
/// divergence fails a test in CI instead of a container in production.
#[cfg(test)]
mod conformance {
    use super::*;
    use std::sync::Arc;

    /// Lets the shared assertions below look at each implementation's own
    /// tracked-children table, which is the thing the two disagreed about.
    /// Test-only: production code never asks whether an id is tracked, it
    /// holds a handle or it does not.
    trait TracksChildren {
        fn tracks(&self, id: u64) -> bool;
    }

    impl TracksChildren for RealCommandRunner {
        fn tracks(&self, id: u64) -> bool {
            self.children.lock().unwrap().contains_key(&id)
        }
    }

    impl TracksChildren for MockCommandRunner {
        fn tracks(&self, id: u64) -> bool {
            self.is_tracked(id)
        }
    }

    /// Every invariant callers are entitled to rely on, written once against
    /// the trait.
    fn assert_runner_conformance<R: CommandRunner>(runner: R, long_lived: &[&str]) {
        // 1. A freshly spawned child is alive.
        let handle = runner
            .spawn(ChildSpec::new(long_lived.iter().copied()))
            .unwrap();
        assert!(
            runner.is_alive(&handle),
            "a just-spawned long-lived child must be alive"
        );

        // 2. `is_alive` is non-consuming: polling it repeatedly, as every
        //    supervision loop does, must leave the handle usable — this is
        //    the property the seven-times bug destroyed.
        for _ in 0..3 {
            assert!(runner.is_alive(&handle), "is_alive must not consume");
        }

        // 3. A handle that has only ever been polled is still signalable.
        //    (`Term`'s default disposition terminates.)
        runner.signal(&handle, Signal::Term);

        // 4. ...and the child actually dies as a result, within a bounded
        //    time. `reap` is the operation that guarantees this.
        runner.reap(&handle);
        assert!(
            !runner.is_alive(&handle),
            "after reap the child must be gone"
        );

        // 5. `reap` is idempotent and safe on an already-dead child — the
        //    shutdown plan can and does run over children a supervision loop
        //    already replaced.
        runner.reap(&handle);

        // 6. Signalling a dead handle is a silent no-op, never a panic.
        runner.signal(&handle, Signal::Kill);
        assert!(!runner.is_alive(&handle));

        // 7. A handle shared as `Arc<ChildHandle>` — the shape production
        //    uses whenever a supervision loop and the shutdown plan both
        //    hold a claim — works identically through either clone.
        let shared = Arc::new(
            runner
                .spawn(ChildSpec::new(long_lived.iter().copied()))
                .unwrap(),
        );
        let other_claim = Arc::clone(&shared);
        assert!(runner.is_alive(&shared));
        assert!(
            runner.is_alive(&other_claim),
            "a second claim on the same child must see the same liveness"
        );
        runner.reap(&other_claim);
        assert!(
            !runner.is_alive(&shared),
            "reaping through one claim must be visible through the other"
        );

        // 8. `spawn` hands out distinct identities.
        let a = runner
            .spawn(ChildSpec::new(long_lived.iter().copied()))
            .unwrap();
        let b = runner
            .spawn(ChildSpec::new(long_lived.iter().copied()))
            .unwrap();
        assert_ne!(a.id(), b.id(), "each spawn must be a distinct child");
        runner.reap(&a);
        runner.reap(&b);

        // 9. `resolve_host` echoes a literal IPv4 back unchanged, on both
        //    implementations — the documented literal-IP behaviour of the real
        //    getaddrinfo path, which the mock mirrors deterministically. Needs
        //    no network (TEST-NET-1, 192.0.2.0/24, is never routed).
        assert_eq!(
            runner.resolve_host("192.0.2.1").unwrap(),
            vec![std::net::Ipv4Addr::new(192, 0, 2, 1)],
            "resolve_host must return a literal IPv4 as itself"
        );
    }

    /// The exit status a caller polling for the end of a child is entitled
    /// to: `is_alive` then `wait` lost it on the real runner while the mock
    /// kept it (specs/171, a successful recovery read as a timeout).
    fn assert_poll_keeps_the_exit_status<R: CommandRunner + TracksChildren>(
        runner: R,
        exits_with_7: &[&str],
    ) {
        let handle = runner
            .spawn(ChildSpec::new(exits_with_7.iter().copied()))
            .unwrap();
        let mut seen = ChildPoll::Running;
        for _ in 0..200 {
            seen = runner.poll(&handle);
            if seen != ChildPoll::Running {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(seen, ChildPoll::Exited(Some(7)));
        assert!(!runner.tracks(handle.id()), "an exited child is untracked");
        assert_eq!(runner.poll(&handle), ChildPoll::Exited(None), "once only");

        // The sequence the cycle used to run: found exited by `is_alive`,
        // then `wait`. Both implementations lose the status the same way.
        let handle = runner
            .spawn(ChildSpec::new(exits_with_7.iter().copied()))
            .unwrap();
        while runner.is_alive(&handle) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(runner.wait(handle), None, "is_alive collected the status");
    }

    #[test]
    fn mock_runner_poll_keeps_the_exit_status() {
        let runner = MockCommandRunner::new();
        runner.set_born_dead_exit_code("exit 7", 7);
        runner.set_born_dead_if_argv_contains("exit 7");
        assert_poll_keeps_the_exit_status(runner, &["sh", "-c", "exit 7"]);
    }

    #[test]
    fn real_runner_poll_keeps_the_exit_status() {
        assert_poll_keeps_the_exit_status(RealCommandRunner::new(), &["sh", "-c", "exit 7"]);
    }

    #[test]
    fn mock_runner_satisfies_the_handle_lifecycle_contract() {
        assert_runner_conformance(MockCommandRunner::new(), &["sleep", "60"]);
    }

    /// The same assertions against real `sleep(1)` processes. Slower than the
    /// mock but bounded, and it is the only thing that can catch the mock
    /// drifting away from OS semantics again.
    #[test]
    fn real_runner_satisfies_the_handle_lifecycle_contract() {
        assert_runner_conformance(RealCommandRunner::new(), &["sleep", "60"]);
    }

    /// The specific divergence that caused the seven bugs, pinned directly:
    /// `wait` untracks, `is_alive` (until the child exits) does not. Asserted
    /// on both implementations so they can never disagree about it again.
    fn assert_wait_untracks_but_polling_does_not<R: CommandRunner + TracksChildren>(runner: R) {
        let polled = runner.spawn(ChildSpec::new(["sleep", "60"])).unwrap();
        assert!(runner.is_alive(&polled));
        assert!(
            runner.is_alive(&polled),
            "polling must leave the child tracked and reachable"
        );
        runner.reap(&polled);

        let waited = runner.spawn(ChildSpec::new(["true"])).unwrap();
        let waited_id = waited.id();
        runner.wait(waited);
        // The handle is gone at the type level; all that is observable is
        // that nothing is tracked under its id any more.
        assert!(
            !runner.tracks(waited_id),
            "wait must untrack the child in every implementation"
        );
    }

    #[test]
    fn mock_wait_untracks_but_polling_does_not() {
        assert_wait_untracks_but_polling_does_not(MockCommandRunner::new());
    }

    #[test]
    fn real_wait_untracks_but_polling_does_not() {
        assert_wait_untracks_but_polling_does_not(RealCommandRunner::new());
    }
}

#[cfg(test)]
pub use mock::MockCommandRunner;

#[cfg(test)]
mod mock {
    use super::*;
    use std::collections::HashMap as Map;
    use std::sync::atomic::AtomicU64;
    use std::sync::Mutex;

    #[derive(Debug, Clone, Default)]
    pub struct MockChild {
        pub alive: bool,
        pub exit_code: Option<i32>,
        pub signals_received: Vec<Signal>,
        /// `Some(n)`: a `SIGTERM` leaves the child running for `n` more
        /// liveness polls, as a child with work to finish does (see
        /// [`MockCommandRunner::exit_polls_after_term`]). `None`: it dies at
        /// once, the default.
        pub polls_after_term: Option<u32>,
        /// Counting down once the `SIGTERM` came.
        pub term_countdown: Option<u32>,
    }

    /// Test-only `CommandRunner`: every call is recorded, and every
    /// observation (a "run" invocation's output, a file's content, a child's
    /// liveness) is whatever the test injected beforehand. No real process,
    /// no real filesystem, no root, no hardware.
    ///
    /// MOCK JUSTIFICATION (constitution Principle I, Integration-First
    /// Testing): stands in for `charon`/`pcscd`/`swanctl`/a live serial
    /// modem — exactly the "hardware not available in CI" carve-out the
    /// constitution names. The decision logic under test (what command runs
    /// next, what state transition follows) is real production code; only
    /// the process/filesystem boundary is faked.
    /// Successive `path_identity` answers for one path (see
    /// `MockCommandRunner::path_identities`).
    pub type PathIdentityQueue = std::collections::VecDeque<Option<(u64, u64)>>;

    #[derive(Default)]
    pub struct MockCommandRunner {
        pub run_calls: Mutex<Vec<Vec<String>>>,
        pub run_in_netns_calls: Mutex<Vec<(String, Vec<String>)>>,
        pub run_outputs: Mutex<Map<String, Output>>,
        /// Outputs a `run` returns one per call, before `run_outputs` applies.
        run_output_sequences: Mutex<Map<String, std::collections::VecDeque<Output>>>,
        pub files: Mutex<Map<std::path::PathBuf, String>>,
        /// Every path written, in call order — `files` alone cannot show that
        /// one file was written before another.
        pub write_order: Mutex<Vec<std::path::PathBuf>>,
        /// Paths whose writes fail, to exercise a full or read-only `/tmp`.
        pub failing_writes: Mutex<Vec<std::path::PathBuf>>,
        pub spawn_specs: Mutex<Vec<ChildSpec>>,
        pub children: Mutex<Map<u64, MockChild>>,
        /// Every requested sleep duration, in call order — recorded instead
        /// of actually slept, so tests exercising real cadence constants stay
        /// fast while still able to assert on them.
        pub sleeps: Mutex<Vec<std::time::Duration>>,
        /// Every handle `wait()` was called on, in call order — lets tests
        /// assert that a signaled-and-forgotten child was actually reaped,
        /// not just signaled (the class of bug a real review found in this
        /// PR: a handle nothing ever waits on leaks forever in
        /// `RealCommandRunner`'s table).
        pub wait_calls: Mutex<Vec<ChildHandle>>,
        /// Ids the runner no longer tracks, as `RealCommandRunner` drops a
        /// child's table entry the moment it finds it exited (or waits on
        /// it). `children` keeps every child for tests to inspect; this is
        /// what a caller can still reach.
        pub collected: Mutex<std::collections::HashSet<u64>>,
        /// Every later `spawn` outlives a `SIGTERM` by this many polls.
        pub term_polls_for_spawns: Mutex<Option<u32>>,
        /// Overrides `tcp_connect_ok`'s return value for a given
        /// `"host:port"` key; unseeded keys default to `false` (no
        /// real network in tests).
        pub tcp_connect_results: Mutex<Map<String, bool>>,
        /// Every `tcp_connect_ok` (`None`) and `tcp_connect_ok_in_netns`
        /// (`Some(netns)`) call as `(netns, host, port)`, in call order --
        /// lets a test assert that something did *not* connect anywhere
        /// (specs/094: the HEALTHCHECK never probes the P-CSCF).
        pub tcp_connect_attempts: Mutex<Vec<(Option<String>, String, u16)>>,
        /// Overrides `unix_connect_ok`'s return value per socket path;
        /// unseeded paths refuse (no pcscd in tests).
        pub unix_connect_results: Mutex<Map<String, bool>>,
        /// Every `unix_connect_ok` call's path, in call order.
        pub unix_connect_attempts: Mutex<Vec<String>>,
        /// Successive `path_identity` answers per path: each call takes the
        /// front entry while more than one is queued, then keeps returning
        /// the last. Unseeded paths have no identity (nothing there).
        pub path_identities: Mutex<Map<String, PathIdentityQueue>>,
        /// How many times `hold_pcsc_context` was called.
        pub pcsc_context_holds: AtomicU64,
        /// Overrides `resolve_host`'s return value for a given host;
        /// unseeded hosts resolve to an empty address list (no real DNS in
        /// tests).
        pub resolve_results: Mutex<Map<String, Vec<std::net::Ipv4Addr>>>,
        /// Overrides `http_get`'s outcome for a given URL; unseeded URLs come
        /// back `Unreachable` (no real HTTP in tests). Seed `Unreadable` to
        /// exercise "the endpoint answered but its body could not be read",
        /// which is a distinct case from either of the other two.
        pub http_responses: Mutex<Map<String, HttpProbe>>,
        /// Overrides `agent_status`'s outcome for a given `ip:port`; unseeded
        /// addresses come back `NoAnswer("unseeded")` (no real agent in tests).
        pub agent_statuses: Mutex<Map<String, AgentStatusProbe>>,
        /// Every address `agent_status` was asked about, in call order.
        pub agent_status_queries: Mutex<Vec<String>>,
        /// See [`Self::hold_agent_status_until`]: the number of queries that
        /// must be in flight together, how many are in flight, and how many
        /// gave up waiting.
        agent_status_rendezvous: Mutex<AgentStatusRendezvous>,
        agent_status_arrived: std::sync::Condvar,
        /// Argv substrings that make a future `spawn()` create its child
        /// already dead (`is_alive` false from the start) — lets a test
        /// force a deterministic `EstablishOutcome::FatalProcessDied` for a
        /// specific process (e.g. "charon") without racing a concurrently
        /// spawned sibling (e.g. vowifi-usim-bridge, spawned on its own
        /// thread) for handle-ID order.
        pub born_dead_substrings: Mutex<Vec<String>>,
        /// `(needle, exit status)`: a born-dead child whose argv contains the
        /// needle exits with that status instead of `1`.
        born_dead_exit_codes: Mutex<Vec<(String, i32)>>,
        /// See [`Self::set_netns_output_after`] / [`Self::set_output_after_run`]:
        /// `(trigger key, seeded key, output)`, applied when the trigger
        /// command runs.
        netns_effects: Mutex<Vec<(String, String, Output)>>,
        next_id: AtomicU64,
    }

    /// State behind [`MockCommandRunner::hold_agent_status_until`]. A
    /// `target` of 0 (the default) means queries reply at once.
    #[derive(Debug, Default)]
    struct AgentStatusRendezvous {
        target: usize,
        patience: std::time::Duration,
        arrived: usize,
        gave_up: usize,
    }

    impl MockCommandRunner {
        pub fn new() -> Self {
            Self {
                next_id: AtomicU64::new(1),
                ..Default::default()
            }
        }

        /// Seeds the content `read_file(path)` returns.
        pub fn set_file(&self, path: impl Into<std::path::PathBuf>, contents: impl Into<String>) {
            self.files
                .lock()
                .unwrap()
                .insert(path.into(), contents.into());
        }

        /// Seeds the `Output` a future `run(argv)` with this exact argv0
        /// returns (keyed by argv joined with spaces, good enough for tests
        /// that don't need to disambiguate identical commands).
        pub fn set_run_output(&self, argv_key: &str, output: Output) {
            self.run_outputs
                .lock()
                .unwrap()
                .insert(argv_key.to_string(), output);
        }

        /// Seeds what successive `run(argv)` calls return, for a command whose
        /// answer changes over time. Once these run out, `run` falls back to
        /// [`Self::set_run_output`]'s seed or the default.
        pub fn set_run_output_sequence(&self, argv_key: &str, outputs: Vec<Output>) {
            self.run_output_sequences
                .lock()
                .unwrap()
                .insert(argv_key.to_string(), outputs.into());
        }

        /// Seeds the stdout a future `run_in_netns(netns, argv)` returns.
        /// The convenience form of [`Self::set_run_output`] for the
        /// namespace-scoped variant, whose key encoding (`netns:<ns>:<argv>`)
        /// is an implementation detail callers should not have to spell out.
        pub fn set_netns_output(&self, netns: &str, argv: &[&str], stdout: &str) {
            let key = format!("netns:{netns}:{}", argv.join(" "));
            let mut out = empty_output(0);
            out.stdout = stdout.as_bytes().to_vec();
            self.run_outputs.lock().unwrap().insert(key, out);
        }

        /// Like [`Self::set_netns_output`], but only once `trigger` has run in
        /// `netns` — for a command whose effect a later read must observe,
        /// e.g. an `ip route replace` that makes the next `ip route show`
        /// list the route.
        pub fn set_netns_output_after(
            &self,
            netns: &str,
            trigger: &[&str],
            argv: &[&str],
            stdout: &str,
        ) {
            let mut out = empty_output(0);
            out.stdout = stdout.as_bytes().to_vec();
            self.netns_effects.lock().unwrap().push((
                format!("netns:{netns}:{}", trigger.join(" ")),
                format!("netns:{netns}:{}", argv.join(" ")),
                out,
            ));
        }

        /// Like [`Self::set_netns_output_after`], but triggered by a host
        /// (`run`) command and seeding an arbitrary output under a raw key —
        /// e.g. `ip link set wwan0 netns volte0` making the next in-namespace
        /// `ip link show wwan0` (key `netns:volte0:ip link show wwan0`) succeed.
        pub fn set_output_after_run(&self, trigger: &[&str], key: &str, output: Output) {
            self.netns_effects
                .lock()
                .unwrap()
                .push((trigger.join(" "), key.to_string(), output));
        }

        /// Applies every seeded effect whose trigger key is `key`.
        fn apply_effects(&self, key: &str) {
            for (trigger, seeded, out) in self.netns_effects.lock().unwrap().iter() {
                if trigger == key {
                    self.run_outputs
                        .lock()
                        .unwrap()
                        .insert(seeded.clone(), out.clone());
                }
            }
        }

        /// Seeds `tcp_connect_ok(host, port)`'s return value.
        pub fn set_tcp_connect_ok(&self, host: &str, port: u16, ok: bool) {
            self.tcp_connect_results
                .lock()
                .unwrap()
                .insert(format!("{host}:{port}"), ok);
        }

        /// Seeds `unix_connect_ok(path)`'s return value.
        pub fn set_unix_connect_ok(&self, path: &str, ok: bool) {
            self.unix_connect_results
                .lock()
                .unwrap()
                .insert(path.to_string(), ok);
        }

        /// Seeds the successive `path_identity(path)` answers (see
        /// `path_identities`).
        pub fn set_path_identities(&self, path: &str, ids: Vec<Option<(u64, u64)>>) {
            self.path_identities
                .lock()
                .unwrap()
                .insert(path.to_string(), ids.into());
        }

        /// Seeds the addresses `resolve_host(host)` returns.
        pub fn set_resolve_host(&self, host: &str, addrs: Vec<std::net::Ipv4Addr>) {
            self.resolve_results
                .lock()
                .unwrap()
                .insert(host.to_string(), addrs);
        }

        /// Seeds a probe made *from inside* `netns`. Deliberately a separate
        /// key space from [`set_tcp_connect_ok`]: a test that seeds only the
        /// default-namespace probe must not accidentally satisfy a
        /// netns-scoped one, since confusing the two is the exact bug this
        /// distinction exists to catch.
        pub fn set_tcp_connect_ok_in_netns(&self, netns: &str, host: &str, port: u16, ok: bool) {
            self.tcp_connect_results
                .lock()
                .unwrap()
                .insert(format!("netns:{netns}:{host}:{port}"), ok);
        }

        /// Every TCP connect probe made so far, as `(netns, host, port)`,
        /// oldest first. `netns` is `None` for the default-namespace probe.
        pub fn tcp_connect_attempts(&self) -> Vec<(Option<String>, String, u16)> {
            self.tcp_connect_attempts.lock().unwrap().clone()
        }

        /// Seeds `agent_status(addr)`'s outcome.
        pub fn set_agent_status(&self, addr: &str, probe: AgentStatusProbe) {
            self.agent_statuses
                .lock()
                .unwrap()
                .insert(addr.to_string(), probe);
        }

        /// Every address `agent_status` was asked about so far, oldest first.
        pub fn agent_status_queries(&self) -> Vec<String> {
            self.agent_status_queries.lock().unwrap().clone()
        }

        /// Makes every `agent_status` call wait, up to `patience`, until
        /// `n` calls are in flight at once before replying. Callers that
        /// query one at a time never get there, and each waiting query that
        /// gives up is counted in [`Self::agent_status_gave_up`]. This lets a
        /// test prove queries overlap without hanging when they don't.
        pub fn hold_agent_status_until(&self, n: usize, patience: std::time::Duration) {
            *self.agent_status_rendezvous.lock().unwrap() = AgentStatusRendezvous {
                target: n,
                patience,
                ..Default::default()
            };
        }

        /// How many held `agent_status` calls gave up waiting for the others.
        pub fn agent_status_gave_up(&self) -> usize {
            self.agent_status_rendezvous.lock().unwrap().gave_up
        }

        pub fn kill_child(&self, handle: &ChildHandle, exit_code: i32) {
            if let Some(c) = self.children.lock().unwrap().get_mut(&handle.0) {
                c.alive = false;
                c.exit_code = Some(exit_code);
            }
        }

        /// Makes `handle`'s child outlive a `SIGTERM` by `polls` liveness
        /// polls, then exit `143`, as a child that finishes work on
        /// `SIGTERM` does. A `SIGKILL` still ends it at once.
        pub fn exit_polls_after_term(&self, handle: &ChildHandle, polls: u32) {
            if let Some(c) = self.children.lock().unwrap().get_mut(&handle.0) {
                c.polls_after_term = Some(polls);
            }
        }

        /// [`Self::exit_polls_after_term`] for every child spawned from now
        /// on, for code that spawns the child itself.
        pub fn spawns_outlive_term_by(&self, polls: u32) {
            *self.term_polls_for_spawns.lock().unwrap() = Some(polls);
        }

        /// [`Self::kill_child`] for a child known only by id.
        pub fn kill_child_by_id(&self, id: u64, exit_code: i32) {
            self.kill_child(&ChildHandle(id), exit_code);
        }

        /// A future `spawn()` whose argv contains `needle` creates a child
        /// that is dead (`is_alive` false) from the moment it's spawned.
        pub fn set_born_dead_exit_code(&self, needle: &str, code: i32) {
            self.born_dead_exit_codes
                .lock()
                .unwrap()
                .push((needle.to_string(), code));
        }

        pub fn set_born_dead_if_argv_contains(&self, needle: &str) {
            self.born_dead_substrings
                .lock()
                .unwrap()
                .push(needle.to_string());
        }

        /// Whether `wait()` was ever called for the child with this id.
        /// Takes an id rather than a `&ChildHandle` because the interesting
        /// assertion is almost always about a handle that has since been
        /// consumed by `reap`/`wait` — capture `handle.id()` before handing
        /// ownership away.
        pub fn waited_on(&self, id: u64) -> bool {
            self.wait_calls.lock().unwrap().iter().any(|h| h.id() == id)
        }

        /// Ids of every child still in the runner's table (not yet found
        /// exited or waited on), oldest first — for tests asserting about a
        /// child the code under test spawned internally, whose handle the
        /// test therefore never sees, and that nothing leaked.
        pub fn child_ids(&self) -> Vec<u64> {
            let collected = self.collected.lock().unwrap();
            let mut ids: Vec<u64> = self
                .children
                .lock()
                .unwrap()
                .keys()
                .copied()
                .filter(|id| !collected.contains(id))
                .collect();
            ids.sort_unstable();
            ids
        }

        /// Ids of every child ever spawned, tracked or since collected, for
        /// a test about a child that has already been reaped.
        pub fn spawned_ids(&self) -> Vec<u64> {
            let mut ids: Vec<u64> = self.children.lock().unwrap().keys().copied().collect();
            ids.sort_unstable();
            ids
        }

        /// Whether the runner still tracks this child: not yet found exited
        /// by `is_alive`/`poll` and not waited on (what the real runner's
        /// table says). `child_ids` lists every child ever spawned.
        pub fn is_tracked(&self, id: u64) -> bool {
            self.children.lock().unwrap().contains_key(&id)
                && !self.collected.lock().unwrap().contains(&id)
        }

        /// Signals delivered to the child with this id. The id-taking
        /// variant of [`Self::signals_for`], for assertions about a child
        /// whose handle has since been moved into a `RefCell`, a shutdown
        /// plan, or `wait` — capture `handle.id()` before handing it over.
        pub fn signals_for_id(&self, id: u64) -> Vec<Signal> {
            self.children
                .lock()
                .unwrap()
                .get(&id)
                .map(|c| c.signals_received.clone())
                .unwrap_or_default()
        }

        pub fn signals_for(&self, handle: &ChildHandle) -> Vec<Signal> {
            self.children
                .lock()
                .unwrap()
                .get(&handle.0)
                .map(|c| c.signals_received.clone())
                .unwrap_or_default()
        }
    }

    fn empty_output(status: i32) -> Output {
        use std::os::unix::process::ExitStatusExt;
        Output {
            status: std::process::ExitStatus::from_raw(status),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    impl CommandRunner for MockCommandRunner {
        fn run(&self, argv: &[&str]) -> io::Result<Output> {
            let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let key = owned.join(" ");
            self.run_calls.lock().unwrap().push(owned);
            self.apply_effects(&key);
            if let Some(next) = self
                .run_output_sequences
                .lock()
                .unwrap()
                .get_mut(&key)
                .and_then(|outputs| outputs.pop_front())
            {
                return Ok(next);
            }
            Ok(self
                .run_outputs
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_else(|| empty_output(0)))
        }

        fn run_in_netns(&self, netns: &str, argv: &[&str]) -> io::Result<Output> {
            let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let key = format!("netns:{netns}:{}", owned.join(" "));
            self.run_in_netns_calls
                .lock()
                .unwrap()
                .push((netns.to_string(), owned));
            self.apply_effects(&key);
            Ok(self
                .run_outputs
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_else(|| empty_output(0)))
        }

        fn read_file(&self, path: &Path) -> io::Result<String> {
            self.files
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }

        fn write_file(&self, path: &Path, contents: &str) -> io::Result<()> {
            if self
                .failing_writes
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == path)
            {
                return Err(io::Error::other("injected write failure"));
            }
            self.files
                .lock()
                .unwrap()
                .insert(path.to_path_buf(), contents.to_string());
            self.write_order.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }

        fn spawn(&self, spec: ChildSpec) -> io::Result<ChildHandle> {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let born_dead = self
                .born_dead_substrings
                .lock()
                .unwrap()
                .iter()
                .any(|needle| spec.argv.iter().any(|a| a.contains(needle.as_str())));
            self.children.lock().unwrap().insert(
                id,
                MockChild {
                    alive: !born_dead,
                    exit_code: born_dead.then(|| {
                        self.born_dead_exit_codes
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|(n, _)| spec.argv.iter().any(|a| a.contains(n.as_str())))
                            .map_or(1, |(_, c)| *c)
                    }),
                    signals_received: Vec::new(),
                    polls_after_term: *self.term_polls_for_spawns.lock().unwrap(),
                    term_countdown: None,
                },
            );
            self.spawn_specs.lock().unwrap().push(spec);
            Ok(ChildHandle(id))
        }

        fn spawn_detached(&self, spec: ChildSpec) -> io::Result<()> {
            // Recorded in the same `spawn_specs` list as tracked spawns —
            // tests assert "was this argv issued," not "was it tracked" —
            // but, matching the real runner, never given a handle and never
            // inserted into `children` (there is nothing to leak here since
            // the mock has no OS process to reap).
            self.spawn_specs.lock().unwrap().push(spec);
            Ok(())
        }

        fn signal(&self, handle: &ChildHandle, sig: Signal) {
            if let Some(c) = self.children.lock().unwrap().get_mut(&handle.0) {
                c.signals_received.push(sig);
                // `Term` kills too, not just `Kill`: the default disposition
                // of SIGTERM is to terminate, and every child this
                // supervises is an ordinary process that does exactly that.
                // Modelling `Term` as survivable made `reap` always burn
                // through its full SIGTERM poll budget and escalate to
                // SIGKILL in tests, which is the opposite of what happens in
                // production and would have hidden a genuine "we never
                // escalate" regression behind an always-escalating mock.
                match (sig, c.polls_after_term) {
                    (Signal::Term, Some(polls)) => {
                        c.term_countdown.get_or_insert(polls);
                    }
                    (Signal::Kill | Signal::Term, _) => c.alive = false,
                    _ => {}
                }
            }
        }

        /// Like `RealCommandRunner::is_alive`: a child found exited is
        /// untracked, so a later `wait` finds nothing. (The mock used to keep
        /// it, which let a poll-then-wait caller read its exit status here and
        /// read `None` against the real runner, specs/171.)
        fn is_alive(&self, handle: &ChildHandle) -> bool {
            matches!(self.poll(handle), ChildPoll::Running)
        }

        fn poll(&self, handle: &ChildHandle) -> ChildPoll {
            if self.collected.lock().unwrap().contains(&handle.0) {
                return ChildPoll::Exited(None);
            }
            let mut children = self.children.lock().unwrap();
            let Some(c) = children.get_mut(&handle.0) else {
                return ChildPoll::Exited(None);
            };
            if c.alive {
                if let Some(left) = c.term_countdown.as_mut() {
                    if *left == 0 {
                        c.alive = false;
                        c.exit_code = Some(143);
                    } else {
                        *left -= 1;
                    }
                }
            }
            if c.alive {
                return ChildPoll::Running;
            }
            self.collected.lock().unwrap().insert(handle.0);
            ChildPoll::Exited(c.exit_code)
        }

        fn wait(&self, handle: ChildHandle) -> Option<i32> {
            let id = handle.0;
            self.wait_calls.lock().unwrap().push(handle);
            // Mirrors `RealCommandRunner::wait`, which removes the entry
            // before blocking. The mock deliberately did NOT do this, and
            // that single divergence is what hid the same handle-lifecycle
            // bug seven separate times: a supervision loop that waited on a
            // handle it still needed passed every mock test and silently
            // broke against real processes. `assert_runner_conformance`
            // below now pins the two implementations to the same semantics.
            // Likewise a child already found exited by `is_alive`/`poll` is
            // gone: waiting on it finds nothing, as the real runner does.
            if !self.collected.lock().unwrap().insert(id) {
                return None;
            }
            self.children
                .lock()
                .unwrap()
                .get(&id)
                .and_then(|c| c.exit_code)
        }

        fn sleep(&self, d: std::time::Duration) {
            self.sleeps.lock().unwrap().push(d);
        }

        fn tcp_connect_ok(&self, host: &str, port: u16) -> bool {
            self.tcp_connect_attempts
                .lock()
                .unwrap()
                .push((None, host.to_string(), port));
            self.tcp_connect_results
                .lock()
                .unwrap()
                .get(&format!("{host}:{port}"))
                .copied()
                .unwrap_or(false)
        }

        fn http_get(&self, url: &str) -> HttpProbe {
            self.http_responses
                .lock()
                .unwrap()
                .get(url)
                .cloned()
                .unwrap_or(HttpProbe::Unreachable)
        }

        fn agent_status(&self, addr: &str) -> AgentStatusProbe {
            self.agent_status_queries
                .lock()
                .unwrap()
                .push(addr.to_string());
            let mut rv = self.agent_status_rendezvous.lock().unwrap();
            if rv.target > 0 {
                rv.arrived += 1;
                self.agent_status_arrived.notify_all();
                let patience = rv.patience;
                let (mut rv, timeout) = self
                    .agent_status_arrived
                    .wait_timeout_while(rv, patience, |r| r.arrived < r.target)
                    .unwrap();
                if timeout.timed_out() {
                    rv.gave_up += 1;
                }
            }
            self.agent_statuses
                .lock()
                .unwrap()
                .get(addr)
                .cloned()
                .unwrap_or_else(|| AgentStatusProbe::NoAnswer("unseeded".into()))
        }

        fn tcp_connect_ok_in_netns(&self, netns: &str, host: &str, port: u16) -> bool {
            self.tcp_connect_attempts.lock().unwrap().push((
                Some(netns.to_string()),
                host.to_string(),
                port,
            ));
            self.tcp_connect_results
                .lock()
                .unwrap()
                .get(&format!("netns:{netns}:{host}:{port}"))
                .copied()
                .unwrap_or(false)
        }

        fn unix_connect_ok(&self, path: &Path) -> bool {
            let key = path.to_string_lossy().into_owned();
            self.unix_connect_attempts.lock().unwrap().push(key.clone());
            self.unix_connect_results
                .lock()
                .unwrap()
                .get(&key)
                .copied()
                .unwrap_or(false)
        }

        fn hold_pcsc_context(&self) {
            self.pcsc_context_holds.fetch_add(1, Ordering::SeqCst);
        }

        fn path_identity(&self, path: &Path) -> Option<(u64, u64)> {
            let key = path.to_string_lossy().into_owned();
            let mut ids = self.path_identities.lock().unwrap();
            let queue = ids.get_mut(&key)?;
            if queue.len() > 1 {
                queue.pop_front().flatten()
            } else {
                queue.front().copied().flatten()
            }
        }

        fn resolve_host(&self, host: &str) -> io::Result<Vec<std::net::Ipv4Addr>> {
            // A literal IPv4 resolves to itself with no DNS, exactly as
            // getaddrinfo (and so the real impl) does. This is NOT the mock
            // "inventing an answer" (cf. the conformance doctrine above) — the
            // address is the input — so it is safe to pin in the conformance
            // suite, and it lets the mock honour the documented literal-IP
            // delta rather than diverge from it.
            if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
                return Ok(vec![ip]);
            }
            // For hostnames: seeded addresses, else `Ok(vec![])` ("resolved,
            // no A record"). The real impl instead returns `Err` when
            // resolution *fails* entirely; both the empty-Ok and the Err paths
            // collapse to `None` in `epdg_target::resolve_epdg` (and to "use the
            // addresses known before" in a move off a silent ePDG), so no caller can tell
            // them apart today. A test needing the resolver-error path
            // specifically is out of this mock's scope by design.
            Ok(self
                .resolve_results
                .lock()
                .unwrap()
                .get(host)
                .cloned()
                .unwrap_or_default())
        }
    }

    #[test]
    fn a_freshly_spawned_child_is_alive_with_no_signals_received() {
        let runner = MockCommandRunner::new();
        let handle = runner.spawn(ChildSpec::new(["echo", "hi"])).unwrap();
        assert!(runner.is_alive(&handle));
        assert!(runner.signals_for(&handle).is_empty());
    }

    #[test]
    fn killing_a_child_marks_it_dead_and_records_the_signal() {
        let runner = MockCommandRunner::new();
        let handle = runner.spawn(ChildSpec::new(["sleep", "100"])).unwrap();
        runner.signal(&handle, Signal::Kill);
        assert!(!runner.is_alive(&handle));
        assert_eq!(runner.signals_for(&handle), vec![Signal::Kill]);
    }

    #[test]
    fn read_file_returns_seeded_content() {
        let runner = MockCommandRunner::new();
        runner.set_file("/tmp/charon-0.log", "hello");
        assert_eq!(
            runner.read_file(Path::new("/tmp/charon-0.log")).unwrap(),
            "hello"
        );
    }

    #[test]
    fn read_file_on_unseeded_path_is_not_found() {
        let runner = MockCommandRunner::new();
        assert!(runner.read_file(Path::new("/tmp/nope.log")).is_err());
    }

    #[test]
    fn tcp_connect_probes_are_recorded_in_call_order() {
        let runner = MockCommandRunner::new();
        runner.set_tcp_connect_ok("192.0.2.1", 80, true);
        assert!(runner.tcp_connect_ok("192.0.2.1", 80));
        assert!(!runner.tcp_connect_ok_in_netns("ims0", "192.0.2.10", 5060));
        assert_eq!(
            runner.tcp_connect_attempts(),
            vec![
                (None, "192.0.2.1".to_string(), 80),
                (Some("ims0".to_string()), "192.0.2.10".to_string(), 5060),
            ]
        );
    }
}
