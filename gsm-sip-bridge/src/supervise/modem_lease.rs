//! The per-line lease on a VoWiFi line's modem port (specs/171).
//!
//! The line's usim-bridge holds the modem's AT port, and its supervising
//! thread respawns it 5 s after any exit. A SIM-drop recovery needs the port
//! to itself: it stops the bridge, cycles the radio, and only then lets the
//! bridge back. [`ModemLease`] is the flag that tells the respawn loop to wait
//! (`may_spawn`); [`LeaseGuard`] clears it on every exit path of the recovery,
//! including a panic, so a failed recovery can never leave the line without
//! its bridge.
//!
//! The lease is never disarmed early: there is no `forget`/`into_parts`.
//!
//! It serialises the recovery against the bridge only. `[scheduled_restart]`
//! acts on circuit-switched pool modems, and discovery excludes every port a
//! VoWiFi line owns from that pool (specs/171 research D5), so no second
//! subsystem addresses a line's `modem_port`.

use super::runner::{ChildHandle, CommandRunner};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Shared between the line's usim thread (reads) and its agent thread
/// (takes). Cloning shares the flag. Defaults to released.
///
/// The usim thread starts the bridge and publishes its handle under
/// [`ModemLease::spawn_gate`]; [`ModemLease::acquire`] takes the same gate, so
/// an acquisition either happens before the thread's check (it sees the lease
/// held and spawns nothing) or after the handle is published (the stop finds
/// it). There is no window in which a bridge is starting that the recovery
/// cannot see.
#[derive(Clone, Debug, Default)]
pub struct ModemLease {
    held: Arc<AtomicBool>,
    gate: Arc<Mutex<()>>,
}

/// Held by the usim thread from its lease check to the publication of the
/// handle it spawned.
#[derive(Debug)]
pub struct SpawnGate<'a>(#[allow(dead_code)] std::sync::MutexGuard<'a, ()>);

impl ModemLease {
    /// Whether the usim thread may start the bridge now.
    pub fn may_spawn(&self) -> bool {
        !self.held.load(Ordering::SeqCst)
    }

    /// For the usim thread: `Some` only while the lease is free, and while the
    /// gate is held no recovery can take it.
    pub fn spawn_gate(&self) -> Option<SpawnGate<'_>> {
        let guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        self.may_spawn().then_some(SpawnGate(guard))
    }

    /// Takes the lease, or `None` if it is already held.
    #[must_use = "dropping the guard releases the lease at once"]
    pub fn acquire(&self) -> Option<LeaseGuard> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        self.held
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| LeaseGuard(Arc::clone(&self.held)))
    }
}

/// Releases the lease when dropped, whatever the reason.
#[derive(Debug)]
pub struct LeaseGuard(Arc<AtomicBool>);

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Blocks, in one-second steps through the runner, until the lease is free.
/// `false` means shutdown began first and nothing should be spawned. Called by
/// the usim thread before it takes the shutdown guard, so a shutdown never
/// waits on this loop.
pub fn wait_until_released(
    lease: &ModemLease,
    runner: &dyn CommandRunner,
    stopping: &dyn Fn() -> bool,
) -> bool {
    while !lease.may_spawn() {
        if stopping() {
            return false;
        }
        runner.sleep(std::time::Duration::from_secs(1));
    }
    true
}

/// How [`stop_bridge`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopResult {
    /// The bridge is gone (stopped now, or it had already exited).
    Stopped,
    /// There was no bridge to stop.
    NoBridge,
    /// Shutdown began first; nothing was signalled.
    Interrupted,
}

/// Stops the line's usim-bridge so nothing else holds its modem port.
///
/// A stop, not a freeze: a SIGSTOPped holder keeps its fds and `TIOCEXCL`, and
/// its AT session would be stale after `CFUN`. Uses [`CommandRunner::reap`]
/// (`SIGTERM`, poll `is_alive`, `SIGKILL` after the bound), never `wait`, so
/// the handle stays signalable by the shutdown plan for as long as the process
/// lives. The holder is left in place: the usim thread replaces it when it
/// respawns.
pub fn stop_bridge(
    runner: &dyn CommandRunner,
    holder: &Mutex<Option<Arc<ChildHandle>>>,
    stopping: &dyn Fn() -> bool,
) -> StopResult {
    let Some(handle) = holder.lock().unwrap().clone() else {
        return StopResult::NoBridge;
    };
    if stopping() {
        return StopResult::Interrupted;
    }
    if runner.is_alive(&handle) {
        runner.reap(&handle);
    }
    StopResult::Stopped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::runner::{ChildSpec, MockCommandRunner, RealCommandRunner, Signal};

    fn holder_with<R: CommandRunner>(r: &R) -> (Mutex<Option<Arc<ChildHandle>>>, Arc<ChildHandle>) {
        let h = Arc::new(r.spawn(ChildSpec::new(["sleep", "60"])).unwrap());
        (Mutex::new(Some(Arc::clone(&h))), h)
    }

    #[test]
    fn a_held_lease_stops_the_respawn_and_its_guard_releases_it() {
        let lease = ModemLease::default();
        assert!(lease.may_spawn());
        let guard = lease.acquire().expect("free");
        assert!(!lease.may_spawn());
        assert!(lease.acquire().is_none(), "one holder at a time");
        drop(guard);
        assert!(lease.may_spawn());
    }

    #[test]
    fn the_respawn_waits_while_the_lease_is_held_and_gives_way_on_shutdown() {
        let runner = MockCommandRunner::new();
        let lease = ModemLease::default();
        assert!(
            wait_until_released(&lease, &runner, &|| true),
            "free: no wait"
        );
        assert!(runner.sleeps.lock().unwrap().is_empty());
        let _held = lease.acquire().unwrap();
        let polls = std::cell::Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() > 3
        };
        assert!(!wait_until_released(&lease, &runner, &stop));
        assert_eq!(runner.sleeps.lock().unwrap().len(), 3, "1 s steps");
        drop(_held);
        assert!(wait_until_released(&lease, &runner, &|| false));
    }

    #[test]
    fn the_spawn_gate_excludes_an_acquire_until_the_handle_is_published() {
        let lease = ModemLease::default();
        let gate = lease.spawn_gate().expect("free");
        let l2 = lease.clone();
        let t = std::thread::spawn(move || l2.acquire());
        // The acquire is parked on the gate while the spawn is in flight.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            !t.is_finished(),
            "acquire must wait for the spawn to publish"
        );
        drop(gate);
        let held = t.join().unwrap();
        assert!(held.is_some());
        assert!(lease.spawn_gate().is_none(), "held: no spawn");
    }

    #[test]
    fn the_guard_releases_on_an_early_return() {
        let lease = ModemLease::default();
        let early = |l: &ModemLease| -> Result<(), ()> {
            let _g = l.acquire().unwrap();
            Err(())?;
            Ok(())
        };
        assert!(early(&lease).is_err());
        assert!(lease.may_spawn());
    }

    #[test]
    fn the_guard_releases_on_a_panic() {
        let lease = ModemLease::default();
        let l2 = lease.clone();
        let r = std::panic::catch_unwind(move || {
            let _g = l2.acquire().unwrap();
            panic!("recovery blew up");
        });
        assert!(r.is_err());
        assert!(lease.may_spawn());
    }

    #[test]
    fn stopping_sends_term_polls_and_never_waits() {
        let runner = MockCommandRunner::new();
        let (holder, h) = holder_with(&runner);
        runner.exit_polls_after_term(&h, 3);
        assert_eq!(
            stop_bridge(&runner, &holder, &|| false),
            StopResult::Stopped
        );
        assert!(!runner.is_alive(&h));
        assert_eq!(runner.signals_for(&h), vec![Signal::Term]);
        assert!(!runner.waited_on(h.id()), "wait() would untrack the handle");
    }

    #[test]
    fn a_bridge_that_ignores_term_is_killed_after_the_bound() {
        let runner = MockCommandRunner::new();
        let (holder, h) = holder_with(&runner);
        runner.exit_polls_after_term(&h, 10_000);
        assert_eq!(
            stop_bridge(&runner, &holder, &|| false),
            StopResult::Stopped
        );
        assert_eq!(runner.signals_for(&h), vec![Signal::Term, Signal::Kill]);
        assert!(!runner.is_alive(&h));
    }

    #[test]
    fn no_bridge_and_already_exited_are_not_errors() {
        let runner = MockCommandRunner::new();
        let empty = Mutex::new(None);
        assert_eq!(
            stop_bridge(&runner, &empty, &|| false),
            StopResult::NoBridge
        );
        let (holder, h) = holder_with(&runner);
        runner.kill_child(&h, 0);
        assert_eq!(
            stop_bridge(&runner, &holder, &|| false),
            StopResult::Stopped
        );
        assert!(runner.signals_for(&h).is_empty());
    }

    #[test]
    fn shutdown_during_the_stop_signals_nothing() {
        let runner = MockCommandRunner::new();
        let (holder, h) = holder_with(&runner);
        assert_eq!(
            stop_bridge(&runner, &holder, &|| true),
            StopResult::Interrupted
        );
        assert!(runner.is_alive(&h));
        assert!(runner.signals_for(&h).is_empty());
    }

    /// The same stop against a real process, so the mock cannot drift from
    /// what `reap` does to one.
    #[test]
    fn a_real_bridge_is_stopped_and_gone() {
        let runner = RealCommandRunner::new();
        let (holder, h) = holder_with(&runner);
        assert!(runner.is_alive(&h));
        assert_eq!(
            stop_bridge(&runner, &holder, &|| false),
            StopResult::Stopped
        );
        assert!(!runner.is_alive(&h));
    }
}
