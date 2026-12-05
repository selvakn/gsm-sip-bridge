//! Stopping the agent cleanly. On `SIGTERM` or `SIGINT` the dispatch loop
//! ends the line's calls, the agent de-registers, and only then does the
//! process exit, all within [`STOP_GRACE`].
//!
//! Before this the agent had no handler, so the default action killed it on
//! the spot: no call got a `BYE` and no de-REGISTER went out, and the carrier
//! kept the binding until it expired (up to an hour), next to the one the
//! agent's successor registered. The supervisor signals the agent both when
//! the bridge stops and when it restarts the agent after a tunnel recovery
//! (`pkill`), and both now end the same way.
//!
//! A signal that arrives while no registration is being served (startup,
//! registering, backing off) exits at once, as before: there is nothing to
//! undo, and a registration attempt can block for longer than the grace.

use super::registration_refresh::OpenCard;
use crate::ims::registration_auth::{Answer, ChallengeJob, Reauthentication};
use crate::ims::session::Inbound;
use crate::ims::sip_client::{SipMessage, SipResponse};
use crate::ims::{register_request_uri, Deregister, ImsRegisterConfig, RegisteredSession};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long the agent may take, from the signal, to end its calls and
/// de-register before it exits regardless: the loop's notice of the stop (at
/// most `IDLE_POLL_INTERVAL`, 1 s) plus [`DEREGISTER_BUDGET`], with room to
/// spare. The shutdown plan's wait for the agent is derived from it
/// (`supervise::shutdown`'s `IMS_AGENT_EXIT_MAX_POLLS`, 1 s longer), so the
/// agent leaves on its own rather than being killed mid-request. Long only
/// when the network challenges the de-REGISTER and the SIM is slow: an
/// unchallenged one is answered within a second.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(15);

/// RFC 3261 T1, for resending the de-REGISTER over UDP (§17.1.2.2).
const T1: Duration = Duration::from_millis(500);

/// The exit status of a process ended by `SIGTERM` (128 + 15), used when the
/// agent exits from the signal thread rather than by returning.
const EXIT_ON_SIGNAL: i32 = 143;

/// Whether the agent has been asked to stop, shared between the signal thread
/// and the dispatch loop.
#[derive(Debug, Clone, Default)]
pub(crate) struct StopRequest {
    state: Arc<Mutex<StopState>>,
}

#[derive(Debug, Default)]
struct StopState {
    /// Registrations being served ([`StopRequest::serving`]). A count, not a
    /// flag, so one loop ending cannot leave another unprotected.
    serving: u32,
    requested: bool,
}

/// What the signal thread does with a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnSignal {
    /// A registration is being served: let the loop end it, within the grace.
    Graceful,
    /// Nothing to undo, or a second signal: exit now.
    ExitNow,
}

impl StopRequest {
    /// The process's stop request, with its signal thread started on first
    /// use. One per process, so a second caller cannot start a second thread
    /// that would see the same signal and exit at once.
    pub(crate) fn install() -> Self {
        static PROCESS: OnceLock<StopRequest> = OnceLock::new();
        PROCESS
            .get_or_init(|| {
                let stop = StopRequest::default();
                let listener = stop.clone();
                if let Err(e) = std::thread::Builder::new()
                    .name("stop-signal".into())
                    .spawn(move || listen(&listener))
                {
                    tracing::warn!(error = %e, "no stop-signal thread; a SIGTERM will kill the agent without de-registering");
                }
                stop
            })
            .clone()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, StopState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the loop should end its calls and return.
    pub(crate) fn requested(&self) -> bool {
        self.state().requested
    }

    /// Marks a registration as being served until the guard drops, so a
    /// signal meanwhile is left to the loop instead of exiting at once.
    pub(crate) fn serving(&self) -> Serving<'_> {
        self.state().serving += 1;
        Serving { stop: self }
    }

    fn on_signal(&self) -> OnSignal {
        let mut state = self.state();
        let first = !std::mem::replace(&mut state.requested, true);
        if first && state.serving > 0 {
            OnSignal::Graceful
        } else {
            OnSignal::ExitNow
        }
    }

    /// Raises the request as a signal would, for tests.
    #[cfg(test)]
    pub(crate) fn request(&self) {
        let _ = self.on_signal();
    }
}

/// See [`StopRequest::serving`].
pub(crate) struct Serving<'a> {
    stop: &'a StopRequest,
}

impl Drop for Serving<'_> {
    fn drop(&mut self) {
        // A stop stays requested: only the count goes down.
        let mut state = self.stop.state();
        state.serving = state.serving.saturating_sub(1);
    }
}

/// The signal thread: waits for `SIGTERM`/`SIGINT` on a runtime of its own
/// (the agent is otherwise synchronous) and acts on each.
fn listen(stop: &StopRequest) {
    use tokio::signal::unix::{signal, SignalKind};
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::warn!(error = %e, "no stop-signal runtime; a SIGTERM will kill the agent without de-registering");
            return;
        }
    };
    runtime.block_on(async {
        let (mut term, mut int) = match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(term), Ok(int)) => (term, int),
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(error = %e, "could not watch for SIGTERM; it will kill the agent without de-registering");
                return;
            }
        };
        loop {
            let name = tokio::select! {
                _ = term.recv() => "SIGTERM",
                _ = int.recv() => "SIGINT",
            };
            match stop.on_signal() {
                OnSignal::ExitNow => {
                    tracing::info!(signal = name, "stopping: no registration to end; exiting");
                    std::process::exit(EXIT_ON_SIGNAL);
                }
                OnSignal::Graceful => {
                    tracing::info!(
                        signal = name,
                        grace_secs = STOP_GRACE.as_secs(),
                        "stopping: ending calls and de-registering"
                    );
                    let spawned = std::thread::Builder::new()
                        .name("stop-grace".into())
                        .spawn(|| {
                            std::thread::sleep(STOP_GRACE);
                            tracing::warn!(
                                grace_secs = STOP_GRACE.as_secs(),
                                "stopping: not finished within the grace; exiting"
                            );
                            std::process::exit(EXIT_ON_SIGNAL);
                        });
                    if spawned.is_err() {
                        // Without the bound, a loop parked somewhere could keep
                        // the process up until the supervisor kills it.
                        std::process::exit(EXIT_ON_SIGNAL);
                    }
                }
            }
        }
    });
}

/// Ends the registration: sends the de-REGISTER on the client connection and
/// waits for its answer on the loop's own queue, where the client reader
/// delivers it. Best-effort, logged either way: a binding that is not removed
/// expires on its own. The whole procedure ends by `budget`.
///
/// The network may challenge it (TS 24.229 §5.1.1.6.1, seen live: a `401`
/// with a fresh AKA challenge). The SIM then answers, through `open_card` as
/// a challenged refresh does, and the de-REGISTER goes out again carrying the
/// answer, or first its AUTS when the SIM's sequence number is behind
/// (§5.1.1.5.1). It goes out on the working connection: the de-REGISTER
/// proposes no new security association, so the challenge offers none
/// (no `Security-Server`) and there is nothing to set up.
///
/// Anything else that arrives meanwhile is dropped: the line is going away,
/// and the network retransmits what it still wants answered.
pub(crate) fn deregister(
    session: &mut RegisteredSession,
    inbound: &Inbound,
    cfg: &ImsRegisterConfig,
    open_card: &OpenCard,
    budget: Duration,
) {
    let deadline = Instant::now() + budget;
    let mut answer: Option<String> = None;
    let mut challenges = 0;
    loop {
        let dereg = session.build_deregister(cfg, answer.as_deref());
        let wait_until = deadline.min(Instant::now() + ANSWER_WAIT);
        let Some(resp) = transact(session, inbound, &dereg, wait_until) else {
            return;
        };
        let challenge = resp.header("WWW-Authenticate");
        match (resp.status, challenge) {
            (401, Some(challenge)) if challenges < MAX_CHALLENGES => {
                challenges += 1;
                tracing::info!(
                    cseq = dereg.cseq(),
                    "the network challenged the de-registration; asking the SIM"
                );
                match answer_challenge(session, cfg, open_card, challenge, deadline) {
                    Some(next) => answer = Some(next),
                    None => return,
                }
            }
            _ => {
                dereg.log_answer(&resp);
                return;
            }
        }
    }
}

/// How long the whole de-registration may take, a challenged one included:
/// the first answer, the SIM's AKA (a modem SIM is allowed far longer than
/// this when registering, a card reader takes well under a second), and the
/// answer to the second REGISTER. Under [`STOP_GRACE`] by the loop's notice.
pub(crate) const DEREGISTER_BUDGET: Duration = Duration::from_secs(12);

/// How long each REGISTER of the de-registration waits for its answer. An
/// unreachable registrar costs this much, not the transport's 5 s receive
/// timeout or the whole budget.
const ANSWER_WAIT: Duration = Duration::from_secs(2);

/// Challenges answered before giving up: one resynchronisation, then the
/// answer to the fresh challenge that follows it.
const MAX_CHALLENGES: u32 = 2;

/// How often the SIM's thread is polled for its answer.
const SIM_POLL: Duration = Duration::from_millis(50);

/// The SIM's `Authorization` for `challenge`, by `deadline`: its answer, or its
/// AUTS for the network to resynchronise. `None`, logged, when it has none.
fn answer_challenge(
    session: &RegisteredSession,
    cfg: &ImsRegisterConfig,
    open_card: &OpenCard,
    challenge: &str,
    deadline: Instant,
) -> Option<String> {
    let job = ChallengeJob {
        cfg: cfg.clone(),
        realm: session.realm.clone(),
        uri: format!(
            "sip:{}",
            register_request_uri(
                session.pcscf_addr,
                &session.realm,
                cfg.register_uri_home_domain
            )
        ),
        www_authenticate: challenge.to_string(),
    };
    let open = Arc::clone(open_card);
    // One attempt: a card that cannot be reached now is not retried the way a
    // refresh retries it, there is no time for that.
    let work = Reauthentication::spawn(job, move |cfg| open(cfg));
    loop {
        if let Some(result) = work.poll() {
            return match result {
                Ok(Answer::Authenticated { authorization, .. }) => Some(authorization),
                Ok(Answer::Resynchronise { authorization }) => {
                    tracing::info!(
                        "the SIM's sequence number is behind; asking the network to resynchronise"
                    );
                    Some(authorization)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the SIM could not answer the de-registration's challenge; the binding is left to expire");
                    None
                }
            };
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                budget_secs = DEREGISTER_BUDGET.as_secs(),
                "the SIM did not answer the de-registration's challenge in time; the binding is left to expire"
            );
            return None;
        }
        std::thread::sleep(SIM_POLL);
    }
}

/// Sends `dereg` and waits until `until` for its final answer. `None`, logged,
/// when it could not be sent or none came.
fn transact(
    session: &mut RegisteredSession,
    inbound: &Inbound,
    dereg: &Deregister,
    until: Instant,
) -> Option<SipResponse> {
    let send = |session: &mut RegisteredSession| {
        session
            .transport_mut()
            .and_then(|transport| transport.send(&dereg.message))
    };
    if let Err(e) = send(session) {
        tracing::warn!(error = %e, "could not send the de-registration; the binding is left to expire");
        return None;
    }
    let started = Instant::now();
    // Over UDP the request itself may be lost: resend on Timer E.
    let mut resend = (!session.use_tcp).then(|| (Instant::now() + T1, T1));
    loop {
        let now = Instant::now();
        if now >= until {
            tracing::warn!(
                wait_ms = until.saturating_duration_since(started).as_millis() as u64,
                "no answer to the de-registration; the binding is left to expire"
            );
            return None;
        }
        if let Some((at, interval)) = resend {
            if now >= at {
                let _ = send(session);
                resend = Some((now + interval * 2, interval * 2));
            }
        }
        let next = resend.map_or(until, |(at, _)| at.min(until));
        match inbound
            .rx
            .recv_timeout(next.saturating_duration_since(Instant::now()))
        {
            Ok((SipMessage::Response(resp), _)) if dereg.answers(&resp) => {
                if resp.status >= 200 {
                    return Some(resp);
                }
                // A provisional answer: the request arrived, stop resending.
                resend = None;
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                tracing::warn!("the connection closed before the de-registration was answered; the binding is left to expire");
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signal_while_serving_is_left_to_the_loop() {
        let stop = StopRequest::default();
        let serving = stop.serving();
        assert_eq!(stop.on_signal(), OnSignal::Graceful);
        assert!(stop.requested());
        drop(serving);
        assert!(
            stop.requested(),
            "a stop stays requested once the loop ends"
        );
    }

    #[test]
    fn a_signal_with_no_registration_served_exits_at_once() {
        let stop = StopRequest::default();
        assert_eq!(stop.on_signal(), OnSignal::ExitNow);
        let stop = StopRequest::default();
        drop(stop.serving());
        assert_eq!(
            stop.on_signal(),
            OnSignal::ExitNow,
            "after the loop has ended there is nothing left to wait for"
        );
    }

    /// Two registrations served in one process: the first one ending leaves
    /// the second still protected.
    #[test]
    fn one_loop_ending_leaves_another_protected() {
        let stop = StopRequest::default();
        let first = stop.serving();
        let _second = stop.serving();
        drop(first);
        assert_eq!(stop.on_signal(), OnSignal::Graceful);
    }

    #[test]
    fn a_second_signal_exits_at_once() {
        let stop = StopRequest::default();
        let _serving = stop.serving();
        assert_eq!(stop.on_signal(), OnSignal::Graceful);
        assert_eq!(stop.on_signal(), OnSignal::ExitNow);
    }

    use crate::ims::registration_auth::scripted;

    /// A SIM that answers every challenge with `replies` in turn.
    fn sim(replies: Vec<String>) -> OpenCard {
        Arc::new(scripted::card(replies, Duration::ZERO))
    }

    /// A SIM nobody should ask.
    fn no_sim() -> OpenCard {
        Arc::new(
            |_: &ImsRegisterConfig| -> crate::error::BridgeResult<crate::ims::OpenedCard> {
                panic!("the SIM was asked without a challenge")
            },
        )
    }

    /// A registrar on the rig's carrier socket: answers each REGISTER the
    /// session sends with the next of `statuses` (a `401` carrying an AKA
    /// challenge), putting the answer on the loop's queue as the client reader
    /// would, and returns the requests it saw.
    fn registrar(
        rig: &super::super::test_rig::Rig,
        inbound: &Inbound,
        statuses: Vec<u16>,
    ) -> std::thread::JoinHandle<Vec<String>> {
        let tx = inbound.tx.clone();
        let carrier = rig.carrier.try_clone().unwrap();
        // Short: a test that expects fewer requests than it has answers for
        // waits this long for the one that never comes.
        carrier
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let sink =
            crate::ims::sip_client::SipTransport::connect(carrier.local_addr().unwrap(), false)
                .unwrap()
                .sink()
                .unwrap();
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            for status in statuses {
                let mut buf = [0u8; 8192];
                let Ok(n) = carrier.recv(&mut buf) else {
                    break;
                };
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let header = |name: &str| {
                    request
                        .lines()
                        .find_map(|l| l.strip_prefix(&format!("{name}: ")))
                        .unwrap()
                        .to_string()
                };
                let mut headers = vec![
                    ("Via".to_string(), header("Via")),
                    ("Call-ID".to_string(), header("Call-ID")),
                    ("CSeq".to_string(), header("CSeq")),
                ];
                if status == 401 {
                    headers.push(("WWW-Authenticate".into(), scripted::challenge_header()));
                }
                let answer = SipMessage::Response(SipResponse {
                    status,
                    reason: if status == 401 { "Unauthorized" } else { "OK" }.into(),
                    headers,
                    body: String::new(),
                });
                tx.send((answer, sink.clone())).unwrap();
                seen.push(request);
            }
            seen
        })
    }

    fn cseq_of(request: &str) -> u32 {
        request
            .lines()
            .find_map(|l| l.strip_prefix("CSeq: "))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap()
    }

    /// The answer arrives on the loop's queue, where the client reader puts
    /// it, not on the connection: the de-registration takes it from there,
    /// past an unrelated answer that shares the registration's Call-ID.
    #[test]
    fn the_deregistration_takes_its_answer_from_the_loops_queue() {
        let mut rig = super::super::test_rig::Rig::new();
        let inbound = Inbound::detached();
        let stray = SipMessage::Response(SipResponse {
            status: 200,
            reason: "OK".into(),
            headers: vec![
                ("Call-ID".into(), "reg-1".into()),
                ("CSeq".into(), "1 OPTIONS".into()),
            ],
            body: String::new(),
        });
        let sink =
            crate::ims::sip_client::SipTransport::connect(rig.carrier.local_addr().unwrap(), false)
                .unwrap()
                .sink()
                .unwrap();
        inbound.tx.send((stray, sink)).unwrap();
        let registrar = registrar(&rig, &inbound, vec![200]);
        let started = Instant::now();
        deregister(
            &mut rig.session,
            &inbound,
            &crate::ims::test_register_config(),
            &no_sim(),
            Duration::from_secs(5),
        );
        let seen = registrar.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "it returned on its answer, not at the end of the wait"
        );
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with("REGISTER "), "{}", seen[0]);
        assert!(seen[0].contains("Expires: 0\r\n"), "{}", seen[0]);
    }

    /// An unanswered de-registration costs no more than its budget, not the
    /// transport's 5 s receive timeout.
    #[test]
    fn an_unanswered_deregistration_gives_up_at_its_budget() {
        let mut rig = super::super::test_rig::Rig::new();
        let inbound = Inbound::detached();
        let started = Instant::now();
        deregister(
            &mut rig.session,
            &inbound,
            &crate::ims::test_register_config(),
            &no_sim(),
            Duration::from_millis(200),
        );
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(200) && took < Duration::from_secs(2),
            "{took:?}"
        );
    }

    /// Seen live: the network challenges the de-REGISTER with a `401`. The SIM
    /// answers, and the de-REGISTER goes out again with the answer and the
    /// next CSeq, on the same connection, and is accepted.
    #[test]
    fn a_challenged_deregistration_is_answered_by_the_sim() {
        let mut rig = super::super::test_rig::Rig::new();
        let inbound = Inbound::detached();
        let registrar = registrar(&rig, &inbound, vec![401, 200]);
        deregister(
            &mut rig.session,
            &inbound,
            &crate::ims::test_register_config(),
            &sim(vec![scripted::success_reply()]),
            Duration::from_secs(5),
        );
        let seen = registrar.join().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        let answered = &seen[1];
        assert!(answered.contains("Expires: 0\r\n"), "{answered}");
        assert_eq!(cseq_of(answered), cseq_of(&seen[0]) + 1);
        assert!(
            answered.contains("Authorization: Digest username=\"001010000000001@"),
            "the SIM's identity: {answered}"
        );
        assert!(answered.contains("response=\""), "{answered}");
        assert!(!answered.contains("auts="), "{answered}");
    }

    /// A SIM whose sequence number is behind sends AUTS first; the network's
    /// fresh challenge is then answered.
    #[test]
    fn a_deregistration_resynchronises_then_answers() {
        let mut rig = super::super::test_rig::Rig::new();
        let inbound = Inbound::detached();
        let registrar = registrar(&rig, &inbound, vec![401, 401, 200]);
        deregister(
            &mut rig.session,
            &inbound,
            &crate::ims::test_register_config(),
            &sim(vec![
                scripted::sync_failure_reply(),
                scripted::success_reply(),
            ]),
            Duration::from_secs(5),
        );
        let seen = registrar.join().unwrap();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen[1].contains("auts="), "{}", seen[1]);
        assert!(!seen[2].contains("auts="), "{}", seen[2]);
        assert!(seen[2].contains("response=\""), "{}", seen[2]);
    }

    /// A network that keeps challenging is answered twice, then left alone.
    #[test]
    fn a_deregistration_stops_after_its_challenges() {
        let mut rig = super::super::test_rig::Rig::new();
        let inbound = Inbound::detached();
        let registrar = registrar(&rig, &inbound, vec![401, 401, 401, 401]);
        deregister(
            &mut rig.session,
            &inbound,
            &crate::ims::test_register_config(),
            &sim(vec![scripted::success_reply()]),
            Duration::from_secs(5),
        );
        let seen = registrar.join().unwrap();
        assert_eq!(seen.len(), 1 + MAX_CHALLENGES as usize, "{seen:?}");
    }

    /// A SIM that cannot answer ends the de-registration at once.
    #[test]
    fn a_sim_that_cannot_answer_ends_the_deregistration() {
        let mut rig = super::super::test_rig::Rig::new();
        let inbound = Inbound::detached();
        let registrar = registrar(&rig, &inbound, vec![401]);
        let failing: OpenCard =
            Arc::new(|_: &ImsRegisterConfig| Err(crate::error::BridgeError::Ims("no SIM".into())));
        let started = Instant::now();
        deregister(
            &mut rig.session,
            &inbound,
            &crate::ims::test_register_config(),
            &failing,
            Duration::from_secs(5),
        );
        assert_eq!(registrar.join().unwrap().len(), 1);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn the_grace_leaves_room_for_the_loop_and_the_deregistration() {
        let loop_notice = super::super::IDLE_POLL_INTERVAL;
        assert!(loop_notice + DEREGISTER_BUDGET < STOP_GRACE);
    }
}
