//! Container teardown as an owned, ordered plan (specs/021-entrypoint-supervise-rust
//! Phase 2) — replacing `docker/entrypoint.sh`'s `cleanup()` trap, which
//! reconciled ~15 hand-tracked global PID arrays. [`build_shutdown_plan`] is
//! pure: given a record of what actually started this run, it returns the
//! exact step sequence, in order; [`ShutdownPlan::execute`] is the only place
//! any of it is actually run.
//!
//! Ordering mirrors the current trap 1:1, extended by specs/041-shutdown-
//! resource-cleanup to actually give back what a run took rather than only
//! signal its processes: every VoWiFi line's IKE_SA is terminated before its
//! shared charon is killed, every VoWiFi/VoLTE child is waited for (with a
//! kill escalation) before anything it might be using is deleted, this
//! deployment's own XFRM state is flushed, then each line's tunnel interface
//! and virtual cable pair are deleted explicitly — because destroying the
//! device is the only thing that actually releases a strongSwan XFRM
//! interface's `if_id` (see `research.md` R1); nothing else does, including
//! `ip netns del`. See the ordering-invariant tests below and `data-model.md`.

use super::runner::{ChildHandle, CommandRunner, Signal};
use std::collections::BTreeSet;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// How long a single `swanctl --terminate` may run before it is abandoned —
/// bounded so a wedged charon cannot hang the whole teardown (FR-009).
const TERMINATE_TIMEOUT_SECS: u32 = 5;
/// How long a single `ip link del` may run before it is abandoned. Deleting
/// an XFRM interface or a veth end is normally instant; this bound exists for
/// the case research.md R2/R3 exists to rule out — something still
/// referencing the device — so a stuck delete is diagnosed, not hung on.
const DELETE_LINK_TIMEOUT_SECS: u32 = 5;
/// How long a failed `DeleteLink` pauses before its single retry, giving the
/// kernel a moment to finish reaping a just-SIGKILLed child whose lingering
/// socket reference is what blocked the first attempt. Deliberately short:
/// a normally-scheduled process is reaped in well under this, and one stuck
/// in uninterruptible sleep will not be reaped by any wait at all.
const DELETE_RETRY_SETTLE: std::time::Duration = std::time::Duration::from_millis(500);

/// One step of container teardown. `Run`/`RunInNetns` cover the current
/// trap's non-signal actions (`volte-cleanup`, `ip netns del`); `KillChild`/`WaitForExit` cover its `kill`/poll-for-exit
/// pairs.
/// Borrows its handles from the [`StartedState`] it was built from, rather
/// than copying them: a `KillChild` and the `WaitForExit` that confirms it
/// both name the *same* child, which an owned, non-`Copy` [`ChildHandle`]
/// could not express. Borrowing is also the honest description — a teardown
/// step observes a child, it does not take ownership of one.
#[derive(Debug, Clone, PartialEq)]
pub enum TeardownStep<'a> {
    /// Reap every outstanding `swanctl --initiate` client (#139).
    ReapInitiates {
        clients: &'a super::engines::InitiateClients,
    },
    KillChild {
        handle: &'a ChildHandle,
        signal: Signal,
    },
    /// Poll `is_alive` up to `max_polls` times (matching the current trap's
    /// bounded `for _ in $(seq 1 20); do pgrep ... || break; sleep 0.25;
    /// done`), so a zombie cannot hang shutdown.
    WaitForExit {
        handle: &'a ChildHandle,
        max_polls: u32,
    },
    /// The IMS agents' graceful stop (#256): polls every one of `handles`
    /// until all have exited or `max_polls` have passed. One wait for all of
    /// them, since they got their `SIGTERM` together. Never abandoned, and the
    /// time it takes is not charged to the stop allowance (see
    /// [`execute_shutdown_plan`]): it is what lets each agent end its calls
    /// and de-register, and on a deployment with many lines the release
    /// reserve alone can use up the whole allowance, which would otherwise
    /// turn this into a `SIGTERM` followed at once by the `SIGKILL`. It is
    /// bounded by `max_polls` itself.
    AgentsStopping {
        handles: Vec<&'a ChildHandle>,
        max_polls: u32,
    },
    /// One of the always-present supervised children (the circuit-switched
    /// daemon, the SIP agent) finishing its own shutdown after the `SIGTERM`
    /// it got earlier in the plan: polls `is_alive` up to `max_polls` times.
    /// Like [`Self::AgentsStopping`] it is never abandoned and not charged to
    /// the stop allowance, so a large deployment's release reserve cannot cut
    /// the daemon's drain short. No `SIGKILL` follows: what has not exited
    /// is reported and left to the supervisor's own exit.
    AwaitShutdown {
        handle: &'a ChildHandle,
        max_polls: u32,
    },
    RunInNetns {
        netns: String,
        argv: Vec<String>,
    },
    Run {
        argv: Vec<String>,
    },
    /// Ask the shared charon to tear down one line's IKE_SA (and every
    /// CHILD_SA under it) — `swanctl --terminate --ike <conn_name>`, scoped
    /// to exactly this line's connection name so it can never take another
    /// line's tunnel down with it (see `engines::StrongswanEngine::terminate`,
    /// which this reuses the argv shape of). A no-op for a line whose engine
    /// has no in-place terminate concept (the swu fallback) — no step of
    /// this kind is emitted for one.
    TerminateIke {
        conn_name: String,
        timeout_secs: u32,
    },
    /// Delete one network device — `netns: Some(_)` runs `ip link del`
    /// inside that namespace, `None` runs it in the caller's own (the
    /// container's default) namespace, which is where a line's host-side
    /// veth end lives. This is the load-bearing step of the whole feature:
    /// destroying the device is the only thing that releases a strongSwan
    /// XFRM interface's `if_id` (research.md R1) — no flush and no
    /// `DeleteNetns` does.
    DeleteLink {
        netns: Option<String>,
        iface: String,
        timeout_secs: u32,
    },
    /// Flush this deployment's own XFRM state and policy, if and only if
    /// everything present is identifiably ours (`ours`, the set of `if_id`s
    /// this run's strongswan-engine lines claim) — reuses
    /// `epdg_iface::classify_and_maybe_flush`'s all-ours-or-nothing rule
    /// unchanged (FR-011), the same guard startup's `reclaim_stale_xfrm`
    /// applies, now also run at stop where it can actually help (research.md
    /// R5).
    FlushXfrm {
        ours: BTreeSet<u32>,
    },
    DeleteNetns {
        netns: String,
    },
}

/// One strongswan-engine VoWiFi line's IKE/XFRM teardown facts — absent for a
/// swu-engine line, which has no in-place terminate concept
/// (`SwuEngine::terminate` is a deliberate no-op) and whose tunnel is a plain
/// TUN device torn down with its dialer process rather than an XFRM
/// interface with a claimable `if_id`.
#[derive(Debug, Clone)]
pub struct StrongswanTeardownInfo {
    pub conn_name: String,
    pub tun_iface: String,
    pub if_id: u32,
}

/// One VoWiFi line's teardown-relevant resources, recorded so the plan can
/// name a device to delete rather than merely a namespace to remove. Absent
/// fields (`strongswan: None`) simply emit no step for the concept that does
/// not apply — the same "both bearers, one vocabulary" discipline
/// `StartedVolteLine` follows below (FR-018).
#[derive(Debug, Clone)]
pub struct StartedVowifiLine {
    pub index: u32,
    pub strongswan: Option<StrongswanTeardownInfo>,
    pub netns: String,
    /// This line's host-side (container-default-namespace) veth end.
    /// Deleting it removes the whole pair — the peer inside `netns` goes
    /// with it.
    pub veth_host: String,
}

/// One VoLTE line whose namespace/processes were actually started this run —
/// the typed replacement for `VOLTE_STARTED_LINE_NETNS`/`VOLTE_STARTED_LINE_INDEX`.
/// Handles are `Arc<ChildHandle>` because they are genuinely shared: the
/// supervision loop that spawned the child polls it for liveness on its own
/// thread, while this record exists so the shutdown plan can signal that same
/// child from another. Sharing the claim is the honest description; what is
/// *not* allowed is `wait()`ing on a shared claim, which the owned-only
/// signature of [`super::runner::CommandRunner::wait`] now prevents.
#[derive(Debug, Clone)]
pub struct StartedVolteLine {
    pub index: u32,
    pub netns: String,
    pub carrier_agent_handles: Vec<Arc<ChildHandle>>,
    /// This line's host-side veth end (`ensure_volte_line_veth`'s
    /// `veth_telephony`), if the carrier veth pair was created for it —
    /// `None` for the diagnostic single-`--modem` path, which has no
    /// namespace or veth at all. Deleting it removes the whole pair,
    /// mirroring `StartedVowifiLine::veth_host` (FR-018).
    pub veth_host: Option<String>,
}

/// Everything that actually started this run, appended-to only on success
/// (mirroring `STARTED_NETNS`'s existing append-on-success discipline) — the
/// typed replacement for the current trap's ~15 global PID arrays.
#[derive(Debug, Clone, Default)]
pub struct StartedState {
    pub daemon_supervisor: Option<Arc<ChildHandle>>,
    pub sip_agent_supervisor: Option<Arc<ChildHandle>>,
    pub pcscd: Option<Arc<ChildHandle>>,
    /// Every VoWiFi/strongswan-or-swu per-line child (charon, usim-bridge,
    /// swu dialer, keepalive/log-tail loops, ...) that should be killed
    /// before any namespace teardown, regardless of engine. Not the IMS
    /// agents: those are [`Self::ims_agent_handles`].
    pub vowifi_child_handles: Vec<Arc<ChildHandle>>,
    /// Every `vowifi-ims-agent` spawned this run, kept apart from
    /// [`Self::vowifi_child_handles`] because the plan stops them first: on
    /// `SIGTERM` an agent ends its calls and de-registers through its line's
    /// tunnel (`ims::agent::stop`), so it must be gone before that tunnel's
    /// IKE_SA is terminated, and before charon is touched.
    pub ims_agent_handles: Vec<Arc<ChildHandle>>,
    /// Every network namespace this run created (VoWiFi lines' `ims`/`imsN`
    /// namespaces AND VoLTE lines' `volteN` namespaces) — deleted last, after
    /// every process using it is gone.
    pub started_netns: Vec<String>,
    /// Auto-discovered multi-line VoLTE lines that actually started.
    pub volte_lines: Vec<StartedVolteLine>,
    pub volte_bridge_supervisor: Option<Arc<ChildHandle>>,
    /// Every VoWiFi line that reached the point where its namespace/tunnel
    /// setup returns — the same position `started_netns.push` occupies, so a
    /// line that fails later is still fully described here (data-model.md).
    pub vowifi_lines: Vec<StartedVowifiLine>,
    /// The shared charon's outstanding `swanctl --initiate` clients, which
    /// the plan reaps first so none outlives the bridge or races the IKE_SA
    /// terminate (#139, US6).
    pub initiate_clients: Option<Arc<super::engines::InitiateClients>>,
    /// The supervision loops still watching a child they started, so the
    /// supervisor can let each report its child's exit before it exits
    /// itself (#256).
    pub watched_exits: Arc<WatchedExits>,
}

/// How long the supervisor waits, after the plan, for the supervision loops
/// to report the exits the plan caused: each loop notices its child is gone
/// on its next one-second liveness poll, which can come after the plan's own
/// 250 ms wait has already seen it.
pub const EXIT_REPORT_WAIT: Duration = Duration::from_secs(2);

/// Counts the supervision loops that are watching a child they started: from
/// the spawn until the loop has printed that child's exit line. Without it the
/// supervisor could exit between the plan seeing the daemon gone and the
/// daemon's loop saying so, and the daemon's
/// "exited; the bridge is stopping, not restarting" line was lost.
#[derive(Debug, Default)]
pub struct WatchedExits {
    watching: Mutex<usize>,
    settled: Condvar,
}

/// One loop's watch; dropping it, once the exit is reported, ends it.
#[derive(Debug)]
#[must_use = "the watch ends when this is dropped"]
pub struct Watching(Arc<WatchedExits>);

impl WatchedExits {
    /// Starts a watch. Taken while the loop still holds its shutdown read
    /// guard, so a stop that has begun sees every watch it has to wait for.
    pub fn watch(self: &Arc<Self>) -> Watching {
        *self.watching.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        Watching(Arc::clone(self))
    }

    /// Waits until no loop is watching a child, or `limit` has passed;
    /// `true` when every watch has ended.
    pub fn wait_reported(&self, limit: Duration) -> bool {
        let watching = self.watching.lock().unwrap_or_else(|e| e.into_inner());
        let (watching, _) = self
            .settled
            .wait_timeout_while(watching, limit, |n| *n > 0)
            .unwrap_or_else(|e| e.into_inner());
        *watching == 0
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let mut watching = self.0.watching.lock().unwrap_or_else(|e| e.into_inner());
        *watching = watching.saturating_sub(1);
        if *watching == 0 {
            self.0.settled.notify_all();
        }
    }
}

/// Matches the current trap's `for _ in $(seq 1 20); do ...; sleep 0.25; done`
/// — a ~5s bound so a zombie process cannot hang shutdown.
const KILL_CONFIRM_MAX_POLLS: u32 = 20;
/// How long the plan waits for the IMS agents to end their calls and
/// de-register after their `SIGTERM` before the SIGKILL fallback: the agent's
/// own bound (`ims::agent::STOP_GRACE`) plus 1 s, derived so the two cannot
/// drift.
const IMS_AGENT_EXIT_MAX_POLLS: u32 = (crate::ims::agent::STOP_GRACE.as_millis() / 250) as u32 + 4;

/// How long the plan waits for the SIP agent to finish its own shutdown
/// after its `SIGTERM`, the same ~5 s bound a kill is confirmed in.
const SIP_AGENT_EXIT_MAX_POLLS: u32 = KILL_CONFIRM_MAX_POLLS;

/// The longest a stop can take before the supervisor exits: the waits that
/// are not charged to the allowance (the IMS agents' grace, the daemon's
/// drain, the SIP agent's shutdown) plus [`STOP_ALLOWANCE`] itself (the
/// exit-line wait comes out of the allowance). `stop_grace_period` in every
/// compose file and `TimeoutStopSec` in the sample systemd unit must stay
/// above it; contract tests pin them.
pub const STOP_UPPER_BOUND: Duration = Duration::from_millis(
    STOP_ALLOWANCE.as_millis() as u64
        + 250
            * (IMS_AGENT_EXIT_MAX_POLLS + DAEMON_EXIT_MAX_POLLS + SIP_AGENT_EXIT_MAX_POLLS) as u64,
);
/// How long the plan waits for the circuit-switched daemon to exit after its
/// `SIGTERM`: its own drain (`runtime::SHUTDOWN_GRACE_PERIOD_SECS`) plus 3 s.
/// The supervisor exiting first cuts that drain short: what is left is killed
/// the moment the main process is gone (the container's PID namespace goes
/// with it).
const DAEMON_EXIT_MAX_POLLS: u32 = ((crate::runtime::SHUTDOWN_GRACE_PERIOD_SECS + 3) * 4) as u32;

/// The whole-teardown budget (FR-010, FR-019). Must stay comfortably under
/// `stop_grace_period` in `docker/docker-compose.yml` — that value is what
/// the container runtime actually enforces, so being force-killed mid-
/// teardown means one of the two drifted; a contract test pins the
/// relationship (see `tests/test_shell_env_contracts.rs` and research.md R8).
///
/// Sized for the default line limit (`[vowifi].max_lines`, 8, #256): eight
/// strongSwan lines reserve 88 s for their link and namespace deletes and
/// may spend 40 s more terminating their IKE_SAs, so both fit inside it
/// (`the_default_line_limit_fits_the_allowance`). It was 60 s, which the
/// reserve alone used up from six lines on, skipping every wait and IKE_SA
/// terminate. The time is spent only when commands hang to their bounds; a
/// normal teardown takes well under a second.
pub const STOP_ALLOWANCE: std::time::Duration = std::time::Duration::from_secs(130);

/// Worst-case time a single `DeleteNetns` may take. Unlike `DeleteLink` it
/// carries no `timeout_secs` of its own (`ip netns del` unlinks a name and
/// does not block on device teardown), but it is not free either, so the
/// reserve budgets for it explicitly rather than assuming zero.
const DELETE_NETNS_BUDGET_SECS: u64 = 1;

/// What the non-abandonable release steps in `plan` need in the worst case —
/// the reserve [`TeardownBudget`] holds back so the fallback still has time
/// to reach them (FR-019).
///
/// **Derived from the plan, not a constant** (Greptile P1). It was a flat 15s,
/// which silently understated reality: a four-line deployment emits eight
/// `DeleteLink` steps bounded at [`DELETE_LINK_TIMEOUT_SECS`] each, so the
/// true worst case is ~40s plus namespace deletes — nearly three times the
/// reserve. A budget that under-reserves is worse than none: it lets the
/// fallback fire "in time" and then get force-killed mid-delete anyway,
/// leaving exactly the claimed `if_id` this feature exists to prevent.
/// Deriving it means it stays correct when the supported line count changes,
/// with nobody having to remember this constant exists.
pub fn release_reserve_for(plan: &[TeardownStep]) -> std::time::Duration {
    plan.iter()
        .map(|s| match s {
            // One attempt per link. The settle-and-retry in its `execute`
            // arm is deliberately *opportunistic* — taken only when the
            // budget still has slack — so it does not belong in the reserve.
            // Reserving for two pathological attempts per link would put the
            // reserve (~88s for four lines) above STOP_ALLOWANCE itself,
            // which would mark the budget exhausted before the first step
            // and starve every abandonable step from the outset: no IKE
            // terminate, no child waits, on every single stop.
            TeardownStep::DeleteLink { timeout_secs, .. } => {
                std::time::Duration::from_secs(u64::from(*timeout_secs))
            }
            TeardownStep::DeleteNetns { .. } => {
                std::time::Duration::from_secs(DELETE_NETNS_BUDGET_SECS)
            }
            _ => std::time::Duration::ZERO,
        })
        .sum()
}

/// Builds the exact, ordered teardown step sequence for this run — pure,
/// callable with zero real processes for testing (see `mod tests` below).
pub fn build_shutdown_plan<'a>(
    state: &'a StartedState,
    config_path: &str,
) -> Vec<TeardownStep<'a>> {
    let mut steps = Vec::new();

    // --- Initiate clients first: a client that outlives the bridge, or runs
    // while the IKE_SA is being terminated, would only start a negotiation the
    // rest of this plan is tearing down (#139). Not a child handle of the
    // flat list below: they come and go every 30s, so the registry reaps them.
    if let Some(clients) = &state.initiate_clients {
        steps.push(TeardownStep::ReapInitiates { clients });
    }

    // --- Stop every IMS agent first, while its tunnel is still up ---------
    // On SIGTERM an agent ends its calls with a BYE and de-registers, over
    // its line's tunnel, within `ims::agent::STOP_GRACE` (15 s, used up only
    // when the network challenges the de-REGISTER and the SIM is slow; the
    // wait below is 1 s longer). Terminating the IKE_SA first, as this plan once
    // did, left the de-REGISTER nothing to go out on: the carrier kept the
    // binding until it expired. Confirmed gone, SIGKILL as the fallback,
    // before the IKE_SA terminate. The wait is one step for every agent, and
    // runs whatever is left of the allowance (`TeardownStep::AgentsStopping`).
    for h in &state.ims_agent_handles {
        steps.push(TeardownStep::KillChild {
            handle: h,
            signal: Signal::Term,
        });
    }
    if !state.ims_agent_handles.is_empty() {
        steps.push(TeardownStep::AgentsStopping {
            handles: state.ims_agent_handles.iter().map(|h| &**h).collect(),
            max_polls: IMS_AGENT_EXIT_MAX_POLLS,
        });
    }
    for h in &state.ims_agent_handles {
        steps.push(TeardownStep::KillChild {
            handle: h,
            signal: Signal::Kill,
        });
        steps.push(TeardownStep::WaitForExit {
            handle: h,
            max_polls: KILL_CONFIRM_MAX_POLLS,
        });
    }

    // --- Terminate every VoWiFi line's IKE_SA, before charon is touched ----
    // (FR-003, invariant O-1). `vowifi_child_handles` is a flat list — it
    // does not distinguish which handle is charon — so this is placed before
    // the whole kill loop below rather than before one particular handle:
    // that is a strictly stronger guarantee than "before charon" alone.
    for line in &state.vowifi_lines {
        if let Some(sw) = &line.strongswan {
            steps.push(TeardownStep::TerminateIke {
                conn_name: sw.conn_name.clone(),
                timeout_secs: TERMINATE_TIMEOUT_SECS,
            });
        }
    }

    // --- VoWiFi + the two always-present supervisors, killed first --------
    if let Some(h) = &state.daemon_supervisor {
        steps.push(TeardownStep::KillChild {
            handle: h,
            signal: Signal::Term,
        });
    }
    if let Some(h) = &state.sip_agent_supervisor {
        steps.push(TeardownStep::KillChild {
            handle: h,
            signal: Signal::Term,
        });
    }
    for h in &state.vowifi_child_handles {
        steps.push(TeardownStep::KillChild {
            handle: h,
            signal: Signal::Term,
        });
    }
    // Confirm exit, escalating to SIGKILL, before anything these children
    // might be using (a line's tunnel device, its XFRM state) is deleted
    // (FR-001, FR-002, invariants O-2/O-3). Unlike the always-present
    // supervisors above, these children can run *inside* a line's namespace
    // (`vowifi-ims-agent`, via `ip netns exec`) or hold its XFRM SAs
    // (charon), so waiting for all of them — not just the in-namespace ones,
    // since the flat list cannot tell them apart — is what makes the later
    // `DeleteLink`/`FlushXfrm` steps safe. The escalating `KillChild` is
    // unconditional in the plan; signalling an already-exited process is a
    // harmless no-op at execution time.
    //
    // The SIGKILL gets its **own** confirming wait afterwards (Greptile P1).
    // Without it the guarantee above held only for children that exited on
    // the SIGTERM — precisely the ones that did *not* need escalating. A
    // child that ignored SIGTERM would be SIGKILLed and then left racing the
    // `DeleteLink` steps: SIGKILL is not synchronous, and until the kernel
    // has finished reaping the process it still holds its namespace
    // reference and its fds, which is exactly what makes an `ip link del`
    // fail and leave the `if_id` claimed into the next run — the failure
    // this whole feature exists to prevent.
    for h in &state.vowifi_child_handles {
        steps.push(TeardownStep::WaitForExit {
            handle: h,
            max_polls: KILL_CONFIRM_MAX_POLLS,
        });
        steps.push(TeardownStep::KillChild {
            handle: h,
            signal: Signal::Kill,
        });
        steps.push(TeardownStep::WaitForExit {
            handle: h,
            max_polls: KILL_CONFIRM_MAX_POLLS,
        });
    }

    // --- Auto-discovered multi-line VoLTE ----------------------------------
    // Every carrier-agent process killed first (SIGKILL, same AT-transaction
    // reasoning), THEN each line's own volte-cleanup run *inside its own
    // namespace* — netcfg::teardown's namespace-scoped ip/sysctl commands
    // silently find nothing if run from the wrong namespace — before that
    // namespace is deleted.
    if !state.volte_lines.is_empty() {
        if let Some(h) = &state.volte_bridge_supervisor {
            steps.push(TeardownStep::KillChild {
                handle: h,
                signal: Signal::Kill,
            });
        }
        for line in &state.volte_lines {
            for h in &line.carrier_agent_handles {
                steps.push(TeardownStep::KillChild {
                    handle: h,
                    signal: Signal::Kill,
                });
            }
        }
        for line in &state.volte_lines {
            for h in &line.carrier_agent_handles {
                steps.push(TeardownStep::WaitForExit {
                    handle: h,
                    max_polls: KILL_CONFIRM_MAX_POLLS,
                });
            }
        }
        for line in &state.volte_lines {
            steps.push(TeardownStep::RunInNetns {
                netns: line.netns.clone(),
                // The same binary the supervisor runs everything else from,
                // by path: a bare name would depend on the service's PATH.
                argv: vec![
                    super::orchestrate::gsm_sip_bridge_bin(),
                    "--config".to_string(),
                    config_path.to_string(),
                    "volte-cleanup".to_string(),
                    "--line".to_string(),
                    line.index.to_string(),
                ],
            });
        }
        // Same "the device outlives the netns" reasoning as VoWiFi's veth
        // below (FR-018): the pair is never deleted today, so it — and
        // whatever was still referencing it — waits on `ip netns del` alone.
        for line in &state.volte_lines {
            if let Some(veth) = &line.veth_host {
                steps.push(TeardownStep::DeleteLink {
                    netns: None,
                    iface: veth.clone(),
                    timeout_secs: DELETE_LINK_TIMEOUT_SECS,
                });
            }
        }
    }

    // --- Shared pcscd -------------------------------------------------------
    if let Some(h) = &state.pcscd {
        steps.push(TeardownStep::KillChild {
            handle: h,
            signal: Signal::Term,
        });
    }

    // --- This deployment's own XFRM state, flushed only if every entry is --
    // --- identifiably ours (FR-004, FR-011, invariant O-4) -----------------
    // Run here — after every VoWiFi child has been terminated/waited for
    // above — rather than only at startup, where `reclaim_stale_xfrm` cannot
    // help: by the time a later run looks, the device is inside a namespace
    // nothing can address (research.md R5). After a clean terminate this
    // dump should already be empty; this is belt-and-braces, not the primary
    // mechanism (R1's `DeleteLink` below is).
    let vowifi_if_ids: BTreeSet<u32> = state
        .vowifi_lines
        .iter()
        .filter_map(|l| l.strongswan.as_ref().map(|sw| sw.if_id))
        .collect();
    if !vowifi_if_ids.is_empty() {
        steps.push(TeardownStep::FlushXfrm {
            ours: vowifi_if_ids,
        });
    }

    // --- Delete every VoWiFi line's tunnel interface and veth end (FR-005, -
    // --- invariant O-5) — the load-bearing step: only destroying the -------
    // --- device releases its `if_id` (research.md R1). ---------------------
    for line in &state.vowifi_lines {
        if let Some(sw) = &line.strongswan {
            steps.push(TeardownStep::DeleteLink {
                netns: Some(line.netns.clone()),
                iface: sw.tun_iface.clone(),
                timeout_secs: DELETE_LINK_TIMEOUT_SECS,
            });
        }
        if !line.veth_host.is_empty() {
            steps.push(TeardownStep::DeleteLink {
                netns: None,
                iface: line.veth_host.clone(),
                timeout_secs: DELETE_LINK_TIMEOUT_SECS,
            });
        }
    }

    // --- The two always-present supervisors, signalled above, are waited --
    // --- for last, so each finishes its own shutdown ------------------------
    // The supervisor exits right after this plan, and whatever is still
    // running then is killed with the container's PID namespace: the daemon
    // would lose its drain. No SIGKILL here — what does
    // not exit in time is reported and left to that. Run whatever is left of
    // the allowance, and not charged to it (`TeardownStep::AwaitShutdown`).
    if let Some(h) = &state.daemon_supervisor {
        steps.push(TeardownStep::AwaitShutdown {
            handle: h,
            max_polls: DAEMON_EXIT_MAX_POLLS,
        });
    }
    if let Some(h) = &state.sip_agent_supervisor {
        steps.push(TeardownStep::AwaitShutdown {
            handle: h,
            max_polls: SIP_AGENT_EXIT_MAX_POLLS,
        });
    }

    // --- Finally, every namespace this run created (FR-006, FR-007, --------
    // --- invariants O-6/O-7) — after every device that lived in one has ----
    // --- already been deleted above. ----------------------------------------
    for netns in &state.started_netns {
        steps.push(TeardownStep::DeleteNetns {
            netns: netns.clone(),
        });
    }

    steps
}

/// What became of one [`TeardownStep`] — FR-012's report is rendered from a
/// sequence of these. Distinct from a plain bool/Result because "we declined
/// on purpose" (foreign XFRM state, FR-011) and "the budget ran out and we
/// skipped this on purpose" (FR-019) are not failures and must not read as
/// one, while still needing to be named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// Executed and, as far as this step can tell, succeeded.
    Ok,
    /// Executed, and either failed or deliberately declined (foreign XFRM
    /// state, FR-011) — the reason is stated either way.
    NotReleased(String),
    /// Never executed: the budget ran out and this step was abandonable
    /// (FR-019).
    Abandoned,
}

/// One step's recorded outcome, paired with a short label naming the
/// resource it concerned — FR-012's "naming the resource and the reason".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepReport {
    pub label: String,
    pub outcome: StepOutcome,
}

/// The whole teardown's result — FR-012's "report the outcome of the
/// teardown as a whole". Reporting only; per FR-020 this never raises an
/// alert and never changes the process exit code.
#[derive(Debug, Clone, Default)]
pub struct TeardownOutcome {
    pub steps: Vec<StepReport>,
}

impl TeardownOutcome {
    /// Resources that were not released, in order — the report's core
    /// content (SC-009).
    pub fn not_released(&self) -> impl Iterator<Item = (&str, &str)> {
        self.steps.iter().filter_map(|s| match &s.outcome {
            StepOutcome::NotReleased(reason) => Some((s.label.as_str(), reason.as_str())),
            _ => None,
        })
    }

    /// Steps abandoned to the budget fallback (FR-019, SC-010).
    pub fn abandoned(&self) -> impl Iterator<Item = &str> {
        self.steps
            .iter()
            .filter(|s| s.outcome == StepOutcome::Abandoned)
            .map(|s| s.label.as_str())
    }

    /// Whether every step that ran succeeded and nothing was abandoned —
    /// what "teardown completed cleanly" means.
    pub fn is_clean(&self) -> bool {
        self.steps.iter().all(|s| s.outcome == StepOutcome::Ok)
    }
}

/// The whole-teardown deadline required by FR-019, checked before each
/// *abandonable* step (see [`TeardownStep::is_abandonable`]) so that running
/// out of allowance costs the waits rather than the deletes that actually
/// release a resource — the step order is a dependency order, not a priority
/// order, and the deletes come last precisely because everything referencing
/// a device must go first (data-model.md `TeardownBudget`).
pub struct TeardownBudget {
    /// Moved later by the time an uncharged step took
    /// ([`TeardownStep::is_uncharged`]).
    deadline: std::cell::Cell<std::time::Instant>,
    /// What the non-abandonable release steps still need; once less than
    /// this remains before `deadline`, every following abandonable step is
    /// skipped rather than attempted.
    reserve: std::time::Duration,
}

impl TeardownBudget {
    pub fn new(allowance: std::time::Duration, reserve: std::time::Duration) -> Self {
        Self {
            deadline: std::cell::Cell::new(std::time::Instant::now() + allowance),
            reserve,
        }
    }

    /// A budget that never triggers the fallback — for tests and call sites
    /// that do not model the stop allowance at all.
    pub fn unbounded() -> Self {
        Self::new(
            std::time::Duration::from_secs(3600),
            std::time::Duration::ZERO,
        )
    }

    fn exhausted(&self) -> bool {
        std::time::Instant::now() + self.reserve >= self.deadline.get()
    }

    /// What is left of the allowance (the reserve included).
    pub fn remaining(&self) -> std::time::Duration {
        self.deadline
            .get()
            .saturating_duration_since(std::time::Instant::now())
    }

    /// Gives back `spent`, the time an uncharged step took.
    fn refund(&self, spent: std::time::Duration) {
        self.deadline.set(self.deadline.get() + spent);
    }
}

impl TeardownStep<'_> {
    /// A short, stable label naming the resource this step concerns, for
    /// [`StepReport`] — deliberately independent of whether the step
    /// succeeded, so the same label appears whether it's reported as `Ok`,
    /// `NotReleased` or `Abandoned`.
    fn label(&self) -> String {
        match self {
            TeardownStep::ReapInitiates { .. } => "swanctl --initiate clients".to_string(),
            TeardownStep::KillChild { handle, .. } => format!("process {}", handle.id()),
            TeardownStep::WaitForExit { handle, .. } => format!("process {} exiting", handle.id()),
            TeardownStep::AwaitShutdown { handle, .. } => {
                format!("process {} finishing its shutdown", handle.id())
            }
            TeardownStep::AgentsStopping { handles, .. } => format!(
                "IMS agent(s) {} ending calls and de-registering",
                handles
                    .iter()
                    .map(|h| h.id().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            TeardownStep::RunInNetns { netns, argv } => {
                format!("`{}` in netns {netns}", argv.join(" "))
            }
            TeardownStep::Run { argv } => format!("`{}`", argv.join(" ")),
            TeardownStep::TerminateIke { conn_name, .. } => format!("IKE_SA {conn_name}"),
            TeardownStep::DeleteLink { netns, iface, .. } => match netns {
                Some(ns) => format!("{iface} in netns {ns}"),
                None => iface.clone(),
            },
            TeardownStep::FlushXfrm { .. } => "this deployment's XFRM state".to_string(),
            TeardownStep::DeleteNetns { netns } => format!("netns {netns}"),
        }
    }

    /// Whether the budget fallback (FR-019) may skip this step. `KillChild`
    /// is excluded even though it precedes a wait: signalling is
    /// non-blocking and cheap, so there is no time to save by skipping it,
    /// and skipping it would only make the following release steps more
    /// likely to find something still alive. `DeleteLink`/`DeleteNetns` are
    /// excluded because they are the steps that actually release a
    /// resource — the entire point of the fallback is to reach them.
    /// Whether the time this step takes is given back to the budget
    /// afterwards, so it costs the steps after it nothing. Such a step is
    /// never abandoned either, and must bound itself.
    fn is_uncharged(&self) -> bool {
        matches!(
            self,
            TeardownStep::AgentsStopping { .. } | TeardownStep::AwaitShutdown { .. }
        )
    }

    fn is_abandonable(&self) -> bool {
        matches!(
            self,
            TeardownStep::WaitForExit { .. }
                | TeardownStep::RunInNetns { .. }
                | TeardownStep::Run { .. }
                | TeardownStep::TerminateIke { .. }
                | TeardownStep::FlushXfrm { .. }
        )
    }

    /// `may_retry` is whether the budget still has slack for a step to make
    /// a second, best-effort attempt — see `DeleteLink`'s arm, the only one
    /// that uses it.
    fn execute(&self, runner: &dyn CommandRunner, may_retry: bool) -> StepOutcome {
        match self {
            TeardownStep::ReapInitiates { clients } => {
                clients.cancel_all(runner);
                StepOutcome::Ok
            }
            TeardownStep::KillChild { handle, signal } => {
                runner.signal(handle, *signal);
                StepOutcome::Ok
            }
            TeardownStep::WaitForExit { handle, max_polls } => {
                for _ in 0..*max_polls {
                    if !runner.is_alive(handle) {
                        return StepOutcome::Ok;
                    }
                    runner.sleep(std::time::Duration::from_millis(250));
                }
                StepOutcome::NotReleased("did not exit within the kill-confirm bound".to_string())
            }
            TeardownStep::AwaitShutdown { handle, max_polls } => {
                for _ in 0..*max_polls {
                    if !runner.is_alive(handle) {
                        return StepOutcome::Ok;
                    }
                    runner.sleep(std::time::Duration::from_millis(250));
                }
                StepOutcome::NotReleased("did not finish its shutdown in time".to_string())
            }
            TeardownStep::AgentsStopping { handles, max_polls } => {
                for _ in 0..*max_polls {
                    // Every agent each round, not up to the first one still
                    // running: they stop side by side.
                    let running = handles.iter().filter(|h| runner.is_alive(h)).count();
                    if running == 0 {
                        return StepOutcome::Ok;
                    }
                    runner.sleep(std::time::Duration::from_millis(250));
                }
                let left: Vec<String> = handles
                    .iter()
                    .filter(|h| runner.is_alive(h))
                    .map(|h| h.id().to_string())
                    .collect();
                if left.is_empty() {
                    StepOutcome::Ok
                } else {
                    StepOutcome::NotReleased(format!(
                        "process {} still running after the agents' grace",
                        left.join(", ")
                    ))
                }
            }
            TeardownStep::RunInNetns { netns, argv } => {
                let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                run_outcome(runner.run_in_netns(netns, &refs))
            }
            TeardownStep::Run { argv } => {
                let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                run_outcome(runner.run(&refs))
            }
            TeardownStep::TerminateIke {
                conn_name,
                timeout_secs,
            } => {
                let ts = timeout_secs.to_string();
                let env = format!(
                    "STRONGSWAN_CONF={}",
                    super::orchestrate::SHARED_STRONGSWAN_CONF
                );
                run_outcome(runner.run(&[
                    "timeout",
                    &ts,
                    "env",
                    &env,
                    "swanctl",
                    "--terminate",
                    "--ike",
                    conn_name,
                ]))
            }
            TeardownStep::DeleteLink {
                netns,
                iface,
                timeout_secs,
            } => {
                let ts = timeout_secs.to_string();
                let argv = ["timeout", ts.as_str(), "ip", "link", "del", iface.as_str()];
                let attempt = |r: &dyn CommandRunner| match netns {
                    Some(ns) => r.run_in_netns(ns, &argv),
                    None => r.run(&argv),
                };

                // Retry once after a short settle (Greptile P1: "kill
                // confirmation remains non-gating").
                //
                // The confirming wait before this step is best-effort by
                // design: the budget fallback may abandon it (FR-019
                // deliberately spends the last of the allowance on releases
                // rather than waits), and it can time out on a child stuck
                // in uninterruptible sleep. So this step can be reached with
                // a SIGKILLed child not yet reaped, still holding a socket
                // reference that makes the kernel's unregister block until
                // the bound fires.
                //
                // Gating on the confirmation instead — skipping the delete
                // when the child has not been confirmed gone — would be
                // strictly worse: it *guarantees* the `if_id` stays claimed
                // into the next run, which is the exact failure this whole
                // feature exists to prevent. The delete is the thing that
                // must happen; what it needs is tolerance, not a veto.
                //
                // A settle-and-retry is that tolerance, and it targets the
                // case that is actually recoverable: a normally-scheduled
                // process reaped moments after the SIGKILL. (A child wedged
                // in D-state is not recoverable by any amount of waiting —
                // that outcome is reported rather than papered over.)
                //
                // `may_retry` keeps it opportunistic. Reserving for two
                // pathological attempts per link would push the reserve
                // above the whole allowance and starve every abandonable
                // step on every stop; instead the reserve covers one attempt
                // and the retry is taken only while slack remains — which,
                // since a real delete completes in milliseconds, is every
                // realistic case. Under genuine budget exhaustion the single
                // best-effort delete is the correct FR-019 prioritisation.
                match run_outcome(attempt(runner)) {
                    StepOutcome::Ok => StepOutcome::Ok,
                    first_failure if !may_retry => first_failure,
                    _ => {
                        runner.sleep(DELETE_RETRY_SETTLE);
                        // The second attempt's outcome is the one reported:
                        // after the settle it is the more honest description
                        // of why the resource is still held.
                        run_outcome(attempt(runner))
                    }
                }
            }
            TeardownStep::FlushXfrm { ours } => {
                use super::epdg_iface::{classify_and_maybe_flush, XfrmFlushOutcome};
                match classify_and_maybe_flush(runner, ours) {
                    XfrmFlushOutcome::Empty | XfrmFlushOutcome::Flushed => StepOutcome::Ok,
                    XfrmFlushOutcome::LeftForeign => StepOutcome::NotReleased(
                        "XFRM state present that is not this deployment's — left untouched, \
                         same rule as at startup"
                            .to_string(),
                    ),
                    XfrmFlushOutcome::Unreadable => {
                        StepOutcome::NotReleased("could not read the host's XFRM state".to_string())
                    }
                }
            }
            TeardownStep::DeleteNetns { netns } => {
                run_outcome(runner.run(&["ip", "netns", "del", netns]))
            }
        }
    }
}

fn run_outcome(result: std::io::Result<std::process::Output>) -> StepOutcome {
    match result {
        Ok(out) if out.status.success() => StepOutcome::Ok,
        Ok(out) => {
            StepOutcome::NotReleased(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
        Err(e) => StepOutcome::NotReleased(e.to_string()),
    }
}

/// Executes every step in order — the only place a real signal/command is
/// ever issued. Best-effort throughout, matching the current trap's
/// `... 2>/dev/null || true` convention: one step's failure must not stop the
/// rest of cleanup. Once `budget` is exhausted, every remaining abandonable
/// step (see [`TeardownStep::is_abandonable`]) is skipped rather than run,
/// so the steps that actually release a device or namespace are always
/// reached (FR-019).
pub fn execute_shutdown_plan(
    steps: &[TeardownStep],
    runner: &dyn CommandRunner,
    budget: &TeardownBudget,
) -> TeardownOutcome {
    let mut outcome = TeardownOutcome::default();
    for step in steps {
        let label = step.label();
        // Evaluated per step, not once up front: the budget drains as the
        // plan runs, so a retry that had slack early may not later.
        let exhausted = budget.exhausted();
        let result = if step.is_uncharged() {
            let began = std::time::Instant::now();
            let result = step.execute(runner, !exhausted);
            budget.refund(began.elapsed());
            result
        } else if step.is_abandonable() && exhausted {
            StepOutcome::Abandoned
        } else {
            step.execute(runner, !exhausted)
        };
        outcome.steps.push(StepReport {
            label,
            outcome: result,
        });
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::runner::{ChildSpec, MockCommandRunner};

    fn handle(runner: &MockCommandRunner, n: u32) -> Arc<ChildHandle> {
        // Each call returns a fresh handle; spawn N throwaway children to get
        // N distinct handles for a test's fixture.
        let mut h = runner.spawn(ChildSpec::new(["true"])).unwrap();
        for _ in 1..n {
            h = runner.spawn(ChildSpec::new(["true"])).unwrap();
        }
        Arc::new(h)
    }

    #[test]
    fn initiate_clients_are_reaped_before_anything_else() {
        let runner = MockCommandRunner::new();
        let clients = Arc::new(super::super::engines::InitiateClients::default());
        let state = StartedState {
            initiate_clients: Some(Arc::clone(&clients)),
            ..Default::default()
        };
        let plan = build_shutdown_plan(&state, "/tmp/cfg.toml");
        assert!(
            matches!(plan.first(), Some(TeardownStep::ReapInitiates { .. })),
            "the first step must reap the initiate clients, got {:?}",
            plan.first()
        );
        assert_eq!(
            plan[0].execute(&runner, false),
            StepOutcome::Ok,
            "reaping with none outstanding is a no-op"
        );
    }

    #[test]
    fn every_lines_child_kill_precedes_its_own_pdn_or_namespace_teardown() {
        let runner = MockCommandRunner::new();
        let carrier = handle(&runner, 1);
        let state = StartedState {
            volte_lines: vec![StartedVolteLine {
                index: 0,
                netns: "volte0".to_string(),
                carrier_agent_handles: vec![carrier.clone()],
                veth_host: None,
            }],
            started_netns: vec!["volte0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let kill_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::KillChild { handle: h, .. } if h.id() == carrier.id()))
            .expect("carrier kill step must exist");
        let cleanup_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::RunInNetns { netns, .. } if netns == "volte0"))
            .expect("this line's volte-cleanup step must exist");
        let netns_del_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::DeleteNetns { netns } if netns == "volte0"))
            .expect("this line's namespace deletion step must exist");

        assert!(
            kill_pos < cleanup_pos,
            "child kill must precede this line's PDN/namespace teardown"
        );
        assert!(
            cleanup_pos < netns_del_pos,
            "volte-cleanup must run before its namespace is deleted"
        );
    }

    #[test]
    fn a_volte_lines_cleanup_step_is_scoped_to_run_inside_its_own_namespace() {
        let runner = MockCommandRunner::new();
        let carrier = handle(&runner, 1);
        let state = StartedState {
            volte_lines: vec![StartedVolteLine {
                index: 2,
                netns: "volte2".to_string(),
                carrier_agent_handles: vec![carrier.clone()],
                veth_host: None,
            }],
            started_netns: vec!["volte2".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let cleanup_step = steps
            .iter()
            .find(|s| matches!(s, TeardownStep::RunInNetns { .. }))
            .expect("a RunInNetns step must exist");
        match cleanup_step {
            TeardownStep::RunInNetns { netns, argv } => {
                assert_eq!(netns, "volte2");
                assert!(argv.contains(&"--line".to_string()));
                assert!(argv.contains(&"2".to_string()));
            }
            _ => unreachable!(),
        }
        // Never a bare `Run` (unscoped) for a multi-line VoLTE cleanup — that
        // would execute in the default namespace, where netcfg::teardown's
        // ip/sysctl commands silently find nothing.
        assert!(!steps.iter().any(
            |s| matches!(s, TeardownStep::Run { argv } if argv.iter().any(|a| a == "volte-cleanup"))
        ));
    }

    #[test]
    fn a_child_that_may_block_mid_at_transaction_is_killed_not_terminated() {
        // A VoLTE carrier agent may be blocked mid-AT-transaction on the
        // modem's serial port, so it MUST get SIGKILL: a graceful SIGTERM
        // could leave the child holding the port past any timeout, racing
        // `volte-cleanup`'s reopen.
        let runner = MockCommandRunner::new();
        let carrier_handle = handle(&runner, 1);
        let state = StartedState {
            volte_lines: vec![StartedVolteLine {
                index: 0,
                netns: "volte0".to_string(),
                carrier_agent_handles: vec![carrier_handle.clone()],
                veth_host: None,
            }],
            started_netns: vec!["volte0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let kill_step = steps
            .iter()
            .find(|s| matches!(s, TeardownStep::KillChild { handle, .. } if handle.id() == carrier_handle.id()))
            .expect("expected a kill step for the carrier agent");
        match kill_step {
            TeardownStep::KillChild { signal, .. } => {
                assert_eq!(*signal, Signal::Kill, "must be SIGKILL, not SIGTERM")
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn the_always_present_supervisors_get_sigterm_not_sigkill() {
        // The circuit-switched daemon and the shared vowifi-sip-agent have no
        // serial-port-blocking concern the way an AT-transaction-driving
        // child does — matches the current trap's plain `kill` (SIGTERM).
        let runner = MockCommandRunner::new();
        let daemon = handle(&runner, 1);
        let sip_agent = handle(&runner, 1);
        let state = StartedState {
            daemon_supervisor: Some(daemon.clone()),
            sip_agent_supervisor: Some(sip_agent.clone()),
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        for h in [daemon, sip_agent] {
            let step = steps
                .iter()
                .find(|s| matches!(s, TeardownStep::KillChild { handle, .. } if handle.id() == h.id()))
                .unwrap();
            match step {
                TeardownStep::KillChild { signal, .. } => assert_eq!(*signal, Signal::Term),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn pcscd_is_killed_before_any_namespace_is_deleted() {
        let runner = MockCommandRunner::new();
        let pcscd = handle(&runner, 1);
        let state = StartedState {
            pcscd: Some(pcscd.clone()),
            started_netns: vec!["ims0".to_string(), "ims1".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let pcscd_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::KillChild { handle, .. } if handle.id() == pcscd.id()))
            .unwrap();
        for netns in ["ims0", "ims1"] {
            let del_pos = steps
                .iter()
                .position(|s| matches!(s, TeardownStep::DeleteNetns { netns: n } if n == netns))
                .unwrap();
            assert!(pcscd_pos < del_pos);
        }
    }

    #[test]
    fn every_started_namespace_gets_exactly_one_delete_step() {
        let state = StartedState {
            started_netns: vec!["ims0".to_string(), "volte1".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        for netns in ["ims0", "volte1"] {
            let count = steps
                .iter()
                .filter(|s| matches!(s, TeardownStep::DeleteNetns { netns: n } if n == netns))
                .count();
            assert_eq!(count, 1, "{netns} should be deleted exactly once");
        }
    }

    #[test]
    fn an_empty_started_state_produces_an_empty_plan() {
        // Nothing started this run (e.g. a fatal precondition failed before
        // anything spawned) -> nothing to tear down. Guards against a plan
        // builder that assumes some subsystem is always present.
        let state = StartedState::default();
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        assert!(steps.is_empty());
    }

    #[test]
    fn executing_the_plan_against_a_mock_runner_issues_exactly_the_built_steps() {
        let runner = MockCommandRunner::new();
        let daemon = handle(&runner, 1);
        let state = StartedState {
            daemon_supervisor: Some(daemon.clone()),
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let outcome = execute_shutdown_plan(&steps, &runner, &TeardownBudget::unbounded());

        assert_eq!(runner.signals_for(&daemon), vec![Signal::Term]);
        let netns_deletes = runner.run_calls.lock().unwrap();
        assert!(netns_deletes
            .iter()
            .any(|argv| argv == &["ip", "netns", "del", "ims0"]));
        assert!(outcome.is_clean(), "a clean mock run should report clean");
    }

    // ------------------------------------------------------------------
    // specs/041-shutdown-resource-cleanup: ordering invariants O-1..O-11
    // (data-model.md), the budget fallback, and idempotence. See
    // contracts/observable-contracts.md C1 for the full intended sequence.
    // ------------------------------------------------------------------

    fn strongswan_line(idx: u32, netns: &str, if_id: u32) -> StartedVowifiLine {
        StartedVowifiLine {
            index: idx,
            strongswan: Some(StrongswanTeardownInfo {
                conn_name: format!("ims{idx}"),
                tun_iface: format!("tun23-{idx}"),
                if_id,
            }),
            netns: netns.to_string(),
            veth_host: format!("veth-sip{idx}"),
        }
    }

    fn swu_line(idx: u32, netns: &str) -> StartedVowifiLine {
        StartedVowifiLine {
            index: idx,
            strongswan: None,
            netns: netns.to_string(),
            veth_host: format!("veth-sip{idx}"),
        }
    }

    #[test]
    fn o1_terminate_ike_precedes_every_vowifi_child_kill_including_charons() {
        let runner = MockCommandRunner::new();
        // The flat handle list cannot say which one is charon, so the
        // invariant this test actually needs is the stronger one: every
        // TerminateIke precedes the *whole* kill loop.
        let charon = handle(&runner, 1);
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            vowifi_child_handles: vec![charon.clone()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let terminate_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::TerminateIke { conn_name, .. } if conn_name == "ims0"))
            .expect("a TerminateIke step must exist");
        let kill_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::KillChild { handle: h, signal: Signal::Term } if h.id() == charon.id()))
            .expect("charon's kill step must exist");
        assert!(terminate_pos < kill_pos);
    }

    /// The IMS agent de-registers through its line's tunnel on SIGTERM, so it
    /// is signalled, and confirmed gone (SIGKILL as the fallback), before the
    /// tunnel's IKE_SA is terminated and before charon is signalled.
    #[test]
    fn an_ims_agent_is_gone_before_its_ike_sa_is_terminated() {
        let runner = MockCommandRunner::new();
        let agent = handle(&runner, 1);
        let charon = handle(&runner, 1);
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            vowifi_child_handles: vec![charon.clone()],
            ims_agent_handles: vec![agent.clone()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let pos = |f: &dyn Fn(&TeardownStep) -> bool| steps.iter().position(f).unwrap();
        let last = |f: &dyn Fn(&TeardownStep) -> bool| steps.iter().rposition(f).unwrap();
        let term = pos(
            &|s| matches!(s, TeardownStep::KillChild { handle: h, signal: Signal::Term } if h.id() == agent.id()),
        );
        let wait = pos(
            &|s| matches!(s, TeardownStep::AgentsStopping { handles, .. } if handles.iter().any(|h| h.id() == agent.id())),
        );
        let kill = pos(
            &|s| matches!(s, TeardownStep::KillChild { handle: h, signal: Signal::Kill } if h.id() == agent.id()),
        );
        let gone = last(
            &|s| matches!(s, TeardownStep::WaitForExit { handle: h, .. } if h.id() == agent.id()),
        );
        let terminate = pos(&|s| matches!(s, TeardownStep::TerminateIke { .. }));
        let charon_term = pos(
            &|s| matches!(s, TeardownStep::KillChild { handle: h, signal: Signal::Term } if h.id() == charon.id()),
        );
        assert!(term < wait && wait < kill && kill < gone, "{steps:?}");
        assert!(gone < terminate, "the agent is gone before the IKE_SA goes");
        assert!(
            terminate < charon_term,
            "and the IKE_SA before charon (O-1)"
        );
    }

    /// The agent's own bound must fit inside the plan's wait for it, or the
    /// plan's SIGKILL lands in the middle of the de-registration.
    #[test]
    fn the_plans_wait_for_an_agent_outlasts_the_agents_grace() {
        let wait = std::time::Duration::from_millis(250) * IMS_AGENT_EXIT_MAX_POLLS;
        assert!(crate::ims::agent::STOP_GRACE < wait);
    }

    /// Every wait the allowance does not pay for is in the stop's upper bound.
    #[test]
    fn the_upper_bound_counts_every_uncharged_wait() {
        let poll = std::time::Duration::from_millis(250);
        let runner = MockCommandRunner::new();
        let state = StartedState {
            daemon_supervisor: Some(handle(&runner, 1)),
            sip_agent_supervisor: Some(handle(&runner, 1)),
            ims_agent_handles: vec![handle(&runner, 1), handle(&runner, 1)],
            ..Default::default()
        };
        let uncharged: std::time::Duration = build_shutdown_plan(&state, "/c")
            .iter()
            .filter(|s| s.is_uncharged())
            .map(|s| match s {
                TeardownStep::AgentsStopping { max_polls, .. }
                | TeardownStep::AwaitShutdown { max_polls, .. } => poll * *max_polls,
                other => panic!("an uncharged step with no bound: {other:?}"),
            })
            .sum();
        assert_eq!(STOP_ALLOWANCE + uncharged, STOP_UPPER_BOUND);
    }

    /// Agents that got their `SIGTERM` together are waited for together: one
    /// grace for all of them, not one each.
    #[test]
    fn every_agent_shares_one_grace() {
        let runner = MockCommandRunner::new();
        let agents: Vec<_> = (0..3).map(|_| handle(&runner, 1)).collect();
        let state = StartedState {
            ims_agent_handles: agents.clone(),
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let graces: Vec<_> = steps
            .iter()
            .filter_map(|s| match s {
                TeardownStep::AgentsStopping { handles, .. } => Some(handles.len()),
                _ => None,
            })
            .collect();
        assert_eq!(graces, vec![3], "{steps:?}");
        assert!(
            !build_shutdown_plan(&StartedState::default(), "/c")
                .iter()
                .any(|s| matches!(s, TeardownStep::AgentsStopping { .. })),
            "no agents, no grace"
        );
    }

    /// A stop of `lines` strongSwan lines, each with its IMS agent taking a
    /// few polls to de-register, a daemon that drains for a while and a SIP
    /// agent that takes a moment, run against `STOP_ALLOWANCE` and the plan's
    /// own reserve. Returns the outcome, the plan's reserve, and the runner
    /// with the agents', daemon's and SIP agent's handles.
    fn stop_of(
        lines: u32,
    ) -> (
        TeardownOutcome,
        Duration,
        MockCommandRunner,
        Vec<Arc<ChildHandle>>,
        [Arc<ChildHandle>; 2],
    ) {
        let runner = MockCommandRunner::new();
        let agents: Vec<_> = (0..lines).map(|_| handle(&runner, 1)).collect();
        for (n, agent) in agents.iter().enumerate() {
            // Each takes a few polls to de-register, the last the longest.
            runner.exit_polls_after_term(agent, 2 + n as u32);
        }
        let daemon = handle(&runner, 1);
        runner.exit_polls_after_term(&daemon, 30);
        let sip_agent = handle(&runner, 1);
        runner.exit_polls_after_term(&sip_agent, 3);
        let state = StartedState {
            vowifi_lines: (0..lines)
                .map(|i| strongswan_line(i, &format!("ims{i}"), 23 + i))
                .collect(),
            started_netns: (0..lines).map(|i| format!("ims{i}")).collect(),
            ims_agent_handles: agents.clone(),
            daemon_supervisor: Some(daemon.clone()),
            sip_agent_supervisor: Some(sip_agent.clone()),
            ..Default::default()
        };
        let plan = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let reserve = release_reserve_for(&plan);
        let budget = TeardownBudget::new(STOP_ALLOWANCE, reserve);
        let outcome = execute_shutdown_plan(&plan, &runner, &budget);
        (outcome, reserve, runner, agents, [daemon, sip_agent])
    }

    /// The agents' grace, the daemon's drain and the SIP agent's shutdown
    /// each ran to the end, with no SIGKILL for the two supervisors.
    fn assert_graceful_waits_ran(
        outcome: &TeardownOutcome,
        runner: &MockCommandRunner,
        agents: &[Arc<ChildHandle>],
        supervisors: &[Arc<ChildHandle>; 2],
    ) {
        let grace = outcome
            .steps
            .iter()
            .find(|r| r.label.starts_with("IMS agent(s)"))
            .expect("the agents' grace ran");
        assert_eq!(
            grace.outcome,
            StepOutcome::Ok,
            "every agent exited on its own"
        );
        for agent in agents {
            assert_eq!(
                runner.signals_for(agent).first(),
                Some(&Signal::Term),
                "each agent's first signal is its SIGTERM"
            );
        }
        for (who, h) in ["daemon", "SIP agent"].iter().zip(supervisors) {
            let wait = outcome
                .steps
                .iter()
                .find(|r| r.label == format!("process {} finishing its shutdown", h.id()))
                .unwrap_or_else(|| panic!("the {who}'s wait ran"));
            assert_eq!(
                wait.outcome,
                StepOutcome::Ok,
                "the {who} finished its shutdown"
            );
            assert_eq!(
                runner.signals_for(h),
                vec![Signal::Term],
                "no SIGKILL for the {who}"
            );
        }
    }

    /// #256 review: at the default line limit (`[vowifi].max_lines`, 8)
    /// the release reserve (88 s) and every IKE_SA terminate fit inside the
    /// allowance, so nothing is abandoned on the way.
    #[test]
    fn the_default_line_limit_fits_the_allowance() {
        let lines = crate::config::VowifiConfig::default().max_lines;
        let state = StartedState {
            vowifi_lines: (0..lines)
                .map(|i| strongswan_line(i, &format!("ims{i}"), 23 + i))
                .collect(),
            started_netns: (0..lines).map(|i| format!("ims{i}")).collect(),
            ..Default::default()
        };
        let plan = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let terminates: Duration = plan
            .iter()
            .map(|s| match s {
                TeardownStep::TerminateIke { timeout_secs, .. } => {
                    Duration::from_secs(u64::from(*timeout_secs))
                }
                _ => Duration::ZERO,
            })
            .sum();
        let reserve = release_reserve_for(&plan);
        assert!(
            reserve + terminates < STOP_ALLOWANCE,
            "{lines} lines: reserve {reserve:?} + IKE_SA terminates {terminates:?} must fit \
             inside STOP_ALLOWANCE ({STOP_ALLOWANCE:?})"
        );

        let (outcome, reserve, runner, agents, supervisors) = stop_of(lines);
        assert!(reserve < STOP_ALLOWANCE);
        assert!(
            !outcome
                .steps
                .iter()
                .any(|r| r.outcome == StepOutcome::Abandoned),
            "{:?}",
            outcome.steps
        );
        assert_graceful_waits_ran(&outcome, &runner, &agents, &supervisors);
    }

    /// #256 review: past the point where the release reserve alone is above
    /// the allowance (`max_lines` raised from its default), the budget is
    /// spent before the first step and every abandonable step is skipped.
    /// The agents' grace still runs: each agent ends its calls and
    /// de-registers before the SIGKILL fallback, instead of being killed
    /// right after its SIGTERM. So do the waits for the daemon's drain and
    /// the SIP agent's shutdown.
    #[test]
    fn graceful_waits_run_however_large_the_release_reserve() {
        // Two link deletes (5 s each) and a namespace delete (1 s) a line.
        let lines = (STOP_ALLOWANCE.as_secs() / 11 + 1) as u32;
        let (outcome, reserve, runner, agents, supervisors) = stop_of(lines);
        assert!(
            reserve >= STOP_ALLOWANCE,
            "the case under test: {lines} lines, {reserve:?}"
        );
        assert_graceful_waits_ran(&outcome, &runner, &agents, &supervisors);
        assert!(
            outcome
                .steps
                .iter()
                .any(|r| r.outcome == StepOutcome::Abandoned),
            "the other waits are still skipped with the budget spent"
        );
    }

    /// An agent that ignores its `SIGTERM` is waited for only up to the
    /// grace, then killed.
    #[test]
    fn an_agent_past_its_grace_is_killed() {
        let runner = MockCommandRunner::new();
        let agent = handle(&runner, 1);
        runner.exit_polls_after_term(&agent, u32::MAX);
        let state = StartedState {
            ims_agent_handles: vec![agent.clone()],
            ..Default::default()
        };
        let plan = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let outcome = execute_shutdown_plan(&plan, &runner, &TeardownBudget::unbounded());

        assert!(matches!(
            outcome
                .steps
                .iter()
                .find(|r| r.label.starts_with("IMS agent(s)"))
                .map(|r| &r.outcome),
            Some(StepOutcome::NotReleased(_))
        ));
        assert_eq!(runner.signals_for(&agent), vec![Signal::Term, Signal::Kill]);
        assert!(!runner.is_alive(&agent));
    }

    /// The agents' grace is not charged to the allowance: the steps after it
    /// keep what they had.
    #[test]
    fn the_agents_grace_is_given_back_to_the_budget() {
        let budget = TeardownBudget::new(Duration::from_secs(10), Duration::ZERO);
        let before = budget.remaining();
        budget.refund(Duration::from_secs(5));
        assert!(budget.remaining() > before + Duration::from_secs(4));
    }

    /// #256: the supervisor exited between the plan seeing the daemon gone
    /// and the daemon's loop saying so, and the "exited; the bridge is
    /// stopping" line was lost. It now waits for each loop's watch to end.
    #[test]
    fn the_supervisor_waits_for_each_loop_to_report_its_exit() {
        let exits = Arc::new(WatchedExits::default());
        assert!(
            exits.wait_reported(Duration::ZERO),
            "nothing watched: nothing to wait for"
        );

        let watch = exits.watch();
        let reporter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(watch);
        });
        let began = std::time::Instant::now();
        assert!(exits.wait_reported(Duration::from_secs(10)));
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "the wait ends with the last watch, not at its limit"
        );
        reporter.join().unwrap();
    }

    #[test]
    fn a_loop_that_never_reports_holds_the_supervisor_only_until_the_limit() {
        let exits = Arc::new(WatchedExits::default());
        let reported = exits.watch();
        let stuck = exits.watch();
        drop(reported);
        let began = std::time::Instant::now();
        assert!(!exits.wait_reported(Duration::from_millis(100)));
        assert!(began.elapsed() >= Duration::from_millis(100));
        drop(stuck);
        assert!(exits.wait_reported(Duration::ZERO));
    }

    #[test]
    fn the_wait_for_exit_lines_fits_the_stop_allowance() {
        let budget = TeardownBudget::new(Duration::from_secs(1), Duration::ZERO);
        assert!(budget.remaining() <= Duration::from_secs(1));
        let spent = TeardownBudget::new(Duration::ZERO, Duration::ZERO);
        assert_eq!(spent.remaining(), Duration::ZERO);
        // Every stop timeout pinned against STOP_ALLOWANCE has room for it.
        assert!(EXIT_REPORT_WAIT < STOP_ALLOWANCE);
    }

    /// The supervisor exits after the plan, and what still runs then is
    /// killed, so each always-present supervisor is waited for, the daemon
    /// for longer than its own drain.
    #[test]
    fn the_supervisors_are_waited_for_after_their_sigterm() {
        let runner = MockCommandRunner::new();
        let daemon = handle(&runner, 1);
        let sip_agent = handle(&runner, 1);
        let state = StartedState {
            daemon_supervisor: Some(daemon.clone()),
            sip_agent_supervisor: Some(sip_agent.clone()),
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        for h in [&daemon, &sip_agent] {
            let term = steps
                .iter()
                .position(|s| matches!(s, TeardownStep::KillChild { handle, signal: Signal::Term } if handle.id() == h.id()))
                .unwrap();
            let wait = steps
                .iter()
                .position(|s| matches!(s, TeardownStep::AwaitShutdown { handle, .. } if handle.id() == h.id()))
                .unwrap();
            assert!(term < wait);
            assert!(
                !steps.iter().any(|s| matches!(s, TeardownStep::KillChild { handle, signal: Signal::Kill } if handle.id() == h.id())),
                "no SIGKILL for a supervisor"
            );
        }
        let daemon_polls = steps
            .iter()
            .find_map(|s| match s {
                TeardownStep::AwaitShutdown { handle, max_polls } if handle.id() == daemon.id() => {
                    Some(*max_polls)
                }
                _ => None,
            })
            .unwrap();
        let drain = std::time::Duration::from_secs(crate::runtime::SHUTDOWN_GRACE_PERIOD_SECS);
        assert!(std::time::Duration::from_millis(250) * daemon_polls > drain);
    }

    #[test]
    fn a_swu_line_emits_no_terminate_ike_step() {
        let state = StartedState {
            vowifi_lines: vec![swu_line(0, "ims0")],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        assert!(!steps
            .iter()
            .any(|s| matches!(s, TeardownStep::TerminateIke { .. })));
    }

    #[test]
    fn o2_every_vowifi_child_gets_a_wait_with_kill_escalation() {
        let runner = MockCommandRunner::new();
        let ims_agent = handle(&runner, 1);
        let state = StartedState {
            vowifi_child_handles: vec![ims_agent.clone()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let term_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::KillChild { handle: h, signal: Signal::Term } if h.id() == ims_agent.id()))
            .expect("an initial SIGTERM must exist");
        let wait_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::WaitForExit { handle: h, .. } if h.id() == ims_agent.id()))
            .expect("a WaitForExit must exist (today's gap this feature closes)");
        let kill_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::KillChild { handle: h, signal: Signal::Kill } if h.id() == ims_agent.id()))
            .expect("an escalating SIGKILL must exist");
        assert!(term_pos < wait_pos, "must wait after the initial SIGTERM");
        assert!(wait_pos < kill_pos, "escalation must follow the wait");

        // Greptile P1: the SIGKILL needs its own confirming wait. Without
        // one, the only children whose exit was ever confirmed are those
        // that went down on the SIGTERM — i.e. exactly the ones that did not
        // need escalating — while a child that ignored SIGTERM races the
        // device deletes, still holding the namespace the kernel has not
        // finished reaping it out of.
        let confirm_pos = steps
            .iter()
            .skip(kill_pos)
            .position(|s| matches!(s, TeardownStep::WaitForExit { handle: h, .. } if h.id() == ims_agent.id()))
            .map(|p| p + kill_pos)
            .expect("the escalating SIGKILL must be followed by its own confirming wait");
        assert!(confirm_pos > kill_pos);
    }

    #[test]
    fn every_delete_step_is_preceded_by_a_confirmed_kill_of_every_child() {
        // The stronger form of O-2/O-3: not merely "a wait exists", but
        // "the *last* wait for every child precedes the first delete", which
        // is what actually makes the deletes safe.
        let runner = MockCommandRunner::new();
        let a = handle(&runner, 1);
        let b = handle(&runner, 1);
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            vowifi_child_handles: vec![a.clone(), b.clone()],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let first_delete = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::DeleteLink { .. }))
            .unwrap();
        for h in [&a, &b] {
            let last_wait = steps
                .iter()
                .rposition(|s| matches!(s, TeardownStep::WaitForExit { handle: x, .. } if x.id() == h.id()))
                .expect("every child must be waited for");
            let last_kill = steps
                .iter()
                .rposition(
                    |s| matches!(s, TeardownStep::KillChild { handle: x, .. } if x.id() == h.id()),
                )
                .unwrap();
            assert!(last_kill < last_wait, "the final signal must be confirmed");
            assert!(
                last_wait < first_delete,
                "confirm every child before deleting devices"
            );
        }
    }

    #[test]
    fn the_release_reserve_covers_every_non_abandonable_bound_in_the_plan() {
        // Greptile P1: this was a flat 15s constant while a four-line
        // deployment's release phase is bounded at ~40s+, so the fallback
        // could fire "in time" and still be force-killed mid-delete.
        // Deriving it from the plan keeps it right at any line count.
        let state = StartedState {
            vowifi_lines: vec![
                strongswan_line(0, "ims0", 23),
                strongswan_line(1, "ims1", 24),
                strongswan_line(2, "ims2", 25),
                strongswan_line(3, "ims3", 26),
            ],
            started_netns: vec![
                "ims0".to_string(),
                "ims1".to_string(),
                "ims2".to_string(),
                "ims3".to_string(),
            ],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let reserve = release_reserve_for(&steps);

        let worst_case: u64 = steps
            .iter()
            .map(|s| match s {
                TeardownStep::DeleteLink { timeout_secs, .. } => u64::from(*timeout_secs),
                TeardownStep::DeleteNetns { .. } => DELETE_NETNS_BUDGET_SECS,
                _ => 0,
            })
            .sum();
        assert_eq!(reserve.as_secs(), worst_case);
        assert!(
            reserve.as_secs() >= 8 * u64::from(DELETE_LINK_TIMEOUT_SECS),
            "four lines means eight bounded link deletes; reserve was {}s",
            reserve.as_secs()
        );
        assert!(
            reserve < STOP_ALLOWANCE,
            "the reserve must still fit inside the allowance it is carved out of"
        );
    }

    #[test]
    fn o3_o5_o6_every_wait_precedes_every_delete_link_and_delete_netns() {
        let runner = MockCommandRunner::new();
        let ims_agent = handle(&runner, 1);
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            vowifi_child_handles: vec![ims_agent],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let last_wait = steps
            .iter()
            .rposition(|s| matches!(s, TeardownStep::WaitForExit { .. }))
            .expect("a wait step must exist");
        let first_delete_link = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::DeleteLink { .. }))
            .expect("a DeleteLink step must exist");
        let netns_del_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::DeleteNetns { netns } if netns == "ims0"))
            .expect("the namespace delete must exist");

        assert!(
            last_wait < first_delete_link,
            "O-3: waits before device deletes"
        );
        assert!(
            first_delete_link < netns_del_pos,
            "O-6: device deletes before namespace delete"
        );
    }

    #[test]
    fn o4_flush_xfrm_follows_terminate_ike_and_the_vowifi_wait_escalate_block() {
        let runner = MockCommandRunner::new();
        let charon = handle(&runner, 1);
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            vowifi_child_handles: vec![charon],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let terminate_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::TerminateIke { .. }))
            .unwrap();
        let last_wait = steps
            .iter()
            .rposition(|s| matches!(s, TeardownStep::WaitForExit { .. }))
            .unwrap();
        let flush_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::FlushXfrm { .. }))
            .expect("a FlushXfrm step must exist when a strongswan line is present");
        assert!(terminate_pos < flush_pos);
        assert!(last_wait < flush_pos);
    }

    #[test]
    fn no_strongswan_lines_means_no_flush_xfrm_step() {
        let state = StartedState {
            vowifi_lines: vec![swu_line(0, "ims0")],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        assert!(!steps
            .iter()
            .any(|s| matches!(s, TeardownStep::FlushXfrm { .. })));
    }

    #[test]
    fn flush_xfrm_carries_exactly_this_runs_strongswan_if_ids() {
        let state = StartedState {
            vowifi_lines: vec![
                strongswan_line(0, "ims0", 23),
                strongswan_line(1, "ims1", 24),
                swu_line(2, "ims2"),
            ],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let flush = steps
            .iter()
            .find_map(|s| match s {
                TeardownStep::FlushXfrm { ours } => Some(ours),
                _ => None,
            })
            .unwrap();
        assert_eq!(flush, &BTreeSet::from([23, 24]));
    }

    #[test]
    fn o5_o6_a_strongswan_lines_tun_and_veth_are_deleted_before_its_namespace() {
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let tun_del = steps
            .iter()
            .position(|s| {
                matches!(s, TeardownStep::DeleteLink { netns: Some(ns), iface, .. }
                    if ns == "ims0" && iface == "tun23-0")
            })
            .expect("the tun interface must be deleted inside its netns");
        let veth_del = steps
            .iter()
            .position(|s| {
                matches!(s, TeardownStep::DeleteLink { netns: None, iface, .. } if iface == "veth-sip0")
            })
            .expect("the host-side veth end must be deleted in the container's own namespace");
        let netns_del = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::DeleteNetns { netns } if netns == "ims0"))
            .unwrap();
        assert!(tun_del < netns_del);
        assert!(veth_del < netns_del);
    }

    #[test]
    fn a_swu_lines_veth_is_still_deleted_even_with_no_tun_to_delete() {
        let state = StartedState {
            vowifi_lines: vec![swu_line(0, "ims0")],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        assert!(steps.iter().any(
            |s| matches!(s, TeardownStep::DeleteLink { netns: None, iface, .. } if iface == "veth-sip0")
        ));
        assert!(!steps
            .iter()
            .any(|s| matches!(s, TeardownStep::DeleteLink { netns: Some(_), .. })));
    }

    #[test]
    fn o7_a_namespace_with_no_started_line_at_all_still_gets_deleted() {
        // A line that failed before any StartedVowifiLine/StartedVolteLine
        // could be recorded (FR-007) — only started_netns knows about it.
        let state = StartedState {
            started_netns: vec!["ims3".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        assert!(steps
            .iter()
            .any(|s| matches!(s, TeardownStep::DeleteNetns { netns } if netns == "ims3")));
    }

    #[test]
    fn o8_every_terminate_and_delete_link_step_carries_a_nonzero_bound() {
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        for step in &steps {
            match step {
                TeardownStep::TerminateIke { timeout_secs, .. }
                | TeardownStep::DeleteLink { timeout_secs, .. } => {
                    assert!(*timeout_secs > 0, "{step:?} must carry a nonzero bound");
                }
                _ => {}
            }
        }
    }

    #[test]
    fn o9_a_volte_lines_relative_order_is_unchanged_by_the_bearer_unification() {
        let runner = MockCommandRunner::new();
        let carrier = handle(&runner, 1);
        let state = StartedState {
            volte_lines: vec![StartedVolteLine {
                index: 0,
                netns: "volte0".to_string(),
                carrier_agent_handles: vec![carrier.clone()],
                veth_host: Some("veth-tel0".to_string()),
            }],
            started_netns: vec!["volte0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");

        let kill_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::KillChild { handle: h, .. } if h.id() == carrier.id()))
            .unwrap();
        let cleanup_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::RunInNetns { netns, .. } if netns == "volte0"))
            .unwrap();
        let netns_del_pos = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::DeleteNetns { netns } if netns == "volte0"))
            .unwrap();
        assert!(kill_pos < cleanup_pos, "kill must still precede cleanup");
        assert!(
            cleanup_pos < netns_del_pos,
            "cleanup must still precede namespace deletion"
        );
    }

    #[test]
    fn o11_a_volte_lines_veth_is_deleted_before_its_namespace() {
        let state = StartedState {
            volte_lines: vec![StartedVolteLine {
                index: 0,
                netns: "volte0".to_string(),
                carrier_agent_handles: vec![],
                veth_host: Some("veth-tel0".to_string()),
            }],
            started_netns: vec!["volte0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let veth_del = steps
            .iter()
            .position(|s| {
                matches!(s, TeardownStep::DeleteLink { netns: None, iface, .. } if iface == "veth-tel0")
            })
            .expect("VoLTE's veth must now be explicitly deleted (FR-018) — it never was before");
        let netns_del = steps
            .iter()
            .position(|s| matches!(s, TeardownStep::DeleteNetns { netns } if netns == "volte0"))
            .unwrap();
        assert!(veth_del < netns_del);
    }

    #[test]
    fn a_volte_line_with_no_veth_emits_no_delete_link_step() {
        // The diagnostic single-`--modem` path: no carrier veth was ever
        // created for it, so there is nothing to delete.
        let state = StartedState {
            volte_lines: vec![StartedVolteLine {
                index: 0,
                netns: "volte0".to_string(),
                carrier_agent_handles: vec![],
                veth_host: None,
            }],
            started_netns: vec!["volte0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        assert!(!steps
            .iter()
            .any(|s| matches!(s, TeardownStep::DeleteLink { .. })));
    }

    #[test]
    fn fr008_building_the_same_plan_twice_yields_identical_steps() {
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            volte_lines: vec![StartedVolteLine {
                index: 1,
                netns: "volte1".to_string(),
                carrier_agent_handles: vec![],
                veth_host: Some("veth-tel1".to_string()),
            }],
            started_netns: vec!["ims0".to_string(), "volte1".to_string()],
            ..Default::default()
        };
        let a = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let b = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        assert_eq!(a, b);
    }

    #[test]
    fn o10_the_budget_fallback_still_reaches_every_delete_link_and_delete_netns() {
        // An immediately-exhausted budget must not cost a single
        // DeleteLink/DeleteNetns step — those are the ones that actually
        // release the if_id (FR-019).
        let runner = MockCommandRunner::new();
        let ims_agent = handle(&runner, 1);
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            vowifi_child_handles: vec![ims_agent],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let exhausted = TeardownBudget::new(std::time::Duration::ZERO, std::time::Duration::ZERO);
        let outcome = execute_shutdown_plan(&steps, &runner, &exhausted);

        let expected_release_steps = steps
            .iter()
            .filter(|s| {
                matches!(
                    s,
                    TeardownStep::DeleteLink { .. } | TeardownStep::DeleteNetns { .. }
                )
            })
            .count();
        let actually_released = outcome
            .steps
            .iter()
            .zip(&steps)
            .filter(|(r, s)| {
                matches!(
                    s,
                    TeardownStep::DeleteLink { .. } | TeardownStep::DeleteNetns { .. }
                ) && r.outcome == StepOutcome::Ok
            })
            .count();
        assert_eq!(
            actually_released, expected_release_steps,
            "every release step must still run even with a zero budget"
        );
        assert!(
            outcome.abandoned().next().is_some(),
            "an abandonable step (the wait) should have been skipped"
        );

        // The tun delete runs *inside* ims0 (`DeleteLink { netns: Some(_), .. }`),
        // so it lands in run_in_netns_calls, not run_calls.
        let netns_calls = runner.run_in_netns_calls.lock().unwrap();
        assert!(netns_calls.iter().any(|(ns, c)| ns == "ims0"
            && c.contains(&"del".to_string())
            && c.contains(&"tun23-0".to_string())));
    }

    // --- Greptile P1: the kill confirmation is not gating ------------------
    //
    // It cannot be: gating the delete on a confirmation that may legitimately
    // be abandoned (budget) or time out (D-state child) would *guarantee* the
    // if_id stays claimed, which is the failure this feature exists to
    // prevent. The delete must still be attempted — what it gains instead is
    // a settle-and-retry, so a child reaped moments after its SIGKILL does
    // not cost the identifier.

    fn count_netns_attempts(runner: &MockCommandRunner, netns: &str, iface: &str) -> usize {
        runner
            .run_in_netns_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(ns, c)| {
                ns == netns && c.contains(&"del".to_string()) && c.contains(&iface.to_string())
            })
            .count()
    }

    #[test]
    fn a_failed_device_delete_settles_and_retries_once() {
        let runner = MockCommandRunner::new();
        // Seed the delete itself as failing, as it would if a not-yet-reaped
        // child still held a reference to the device.
        runner.set_run_output("netns:ims0:timeout 5 ip link del tun23-0", failure_output());
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let outcome = execute_shutdown_plan(&steps, &runner, &TeardownBudget::unbounded());

        assert_eq!(
            count_netns_attempts(&runner, "ims0", "tun23-0"),
            2,
            "a failed delete must be retried once after a settle"
        );
        assert!(
            runner.sleeps.lock().unwrap().contains(&DELETE_RETRY_SETTLE),
            "the retry must be preceded by the settle pause"
        );
        // Still failing after the retry -> reported, never silently dropped.
        assert!(outcome
            .not_released()
            .any(|(label, _)| label.contains("tun23-0")));
    }

    #[test]
    fn a_device_delete_that_succeeds_is_never_retried() {
        let runner = MockCommandRunner::new();
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        execute_shutdown_plan(&steps, &runner, &TeardownBudget::unbounded());
        assert_eq!(count_netns_attempts(&runner, "ims0", "tun23-0"), 1);
    }

    #[test]
    fn an_exhausted_budget_still_attempts_every_delete_but_skips_the_retry() {
        // The delete itself is never sacrificed to the budget — only its
        // opportunistic second attempt is.
        let runner = MockCommandRunner::new();
        runner.set_run_output("netns:ims0:timeout 5 ip link del tun23-0", failure_output());
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let exhausted = TeardownBudget::new(std::time::Duration::ZERO, std::time::Duration::ZERO);
        execute_shutdown_plan(&steps, &runner, &exhausted);

        assert_eq!(
            count_netns_attempts(&runner, "ims0", "tun23-0"),
            1,
            "the delete is still attempted under budget pressure, the retry is not"
        );
    }

    #[test]
    fn failure_output_seeds_actually_fail() {
        // Guards the three tests above: if `failure_output()` ever stopped
        // registering as a failure, they would silently assert nothing.
        assert!(!failure_output().status.success());
    }

    #[test]
    fn a_generous_budget_abandons_nothing() {
        let runner = MockCommandRunner::new();
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let outcome = execute_shutdown_plan(&steps, &runner, &TeardownBudget::unbounded());
        assert_eq!(outcome.abandoned().count(), 0);
        assert!(outcome.is_clean());
    }

    #[test]
    fn flush_xfrm_reports_not_released_when_foreign_state_is_present() {
        let runner = MockCommandRunner::new();
        runner.set_run_output(
            "ip xfrm state",
            success_output("src 10.0.0.1 dst 10.0.0.2\n\tif_id 0x99\n"),
        );
        runner.set_run_output("ip xfrm policy", success_output(""));
        let state = StartedState {
            vowifi_lines: vec![strongswan_line(0, "ims0", 23)],
            started_netns: vec!["ims0".to_string()],
            ..Default::default()
        };
        let steps = build_shutdown_plan(&state, "/etc/gsm-sip-bridge/config.toml");
        let outcome = execute_shutdown_plan(&steps, &runner, &TeardownBudget::unbounded());
        assert_eq!(
            outcome.not_released().count(),
            1,
            "the foreign XFRM state must be reported, not silently skipped"
        );
        assert!(!outcome.is_clean());

        let calls = runner.run_calls.lock().unwrap();
        assert!(
            !calls.iter().any(|c| c.contains(&"flush".to_string())),
            "foreign XFRM state must never be flushed, at stop any more than at startup"
        );
    }

    fn failure_output() -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(256), // exit code 1
            stdout: vec![],
            stderr: b"RTNETLINK answers: Device or resource busy".to_vec(),
        }
    }

    fn success_output(stdout: &str) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: vec![],
        }
    }
}
