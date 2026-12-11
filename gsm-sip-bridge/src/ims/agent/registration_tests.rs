//! The dispatch loop's handling of an in-place registration refresh, driven
//! against a real UDP socket standing in for the P-CSCF. The agent as a whole
//! needs a modem and SIM, so these exercise `LoopState` with the same narrow
//! context the loop passes it.

use super::call::test_active_call;
use super::pcscf_pool::PcscfPool;
use super::registration_refresh::{GmLink, RefreshCtx, REJECTIONS_BEFORE_FALLBACK};
use super::*;
use crate::ims::observability::AgentObservability;
use crate::ims::sip_client::{SipMessage, SipResponse, SipSink, SipTransport};
use crate::ims::{RegistrationAuth, RegistrationState, RegistrationStatus};
use std::net::UdpSocket;
use std::sync::mpsc;

const CALLER_FROM: &str = "<sip:caller@example.net>;tag=abc";

/// The Gm connection for the tests: a queue the test can feed, and a repair that
/// either fails or puts a fresh connection to the same peer on the session.
struct FakeLink {
    inbound: crate::ims::session::Inbound,
    peer: std::net::SocketAddr,
    repairs: u32,
    repair_fails: bool,
    alive: bool,
}

impl FakeLink {
    fn new(peer: std::net::SocketAddr) -> Self {
        Self {
            inbound: crate::ims::session::Inbound::detached(),
            peer,
            repairs: 0,
            repair_fails: false,
            alive: true,
        }
    }
}

impl GmLink for FakeLink {
    fn queue(&self) -> &mpsc::Receiver<(SipMessage, SipSink)> {
        &self.inbound.rx
    }

    fn client_alive(&self) -> bool {
        self.alive
    }

    fn repair(&mut self, session: &mut crate::ims::RegisteredSession) -> BridgeResult<()> {
        self.repairs += 1;
        self.alive = true;
        if self.repair_fails {
            return Err(BridgeError::Ims("reconnect refused".into()));
        }
        let transport = SipTransport::connect(self.peer, false)?;
        session.local_addr = transport.local_addr()?;
        session.contact_addr = session.local_addr;
        session.transport = Some(transport);
        Ok(())
    }

    fn read_connection(
        &self,
        transport: &SipTransport,
    ) -> BridgeResult<crate::ims::session::ClientReader> {
        crate::ims::session::read_client_connection(transport, &self.inbound)
    }

    fn adopt_reader(
        &self,
        reader: crate::ims::session::ClientReader,
    ) -> crate::ims::session::ClientReader {
        crate::ims::session::adopt_client_reader(&self.inbound, reader)
    }
}

struct Rig {
    st: LoopState,
    session: crate::ims::RegisteredSession,
    status: Arc<Mutex<RegistrationStatus>>,
    obs: AgentObservability,
    cfg: ImsRegisterConfig,
    peer: UdpSocket,
    link: FakeLink,
}

impl Rig {
    fn new() -> Self {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let transport = SipTransport::connect(peer.local_addr().unwrap(), false).unwrap();
        let local = transport.local_addr().unwrap();
        let mut session =
            crate::ims::test_session_with_sa(Some(transport), peer.local_addr().unwrap(), None);
        session.local_addr = local;
        session.contact_addr = local;
        session.use_tcp = false;
        session.registration_auth = Some(RegistrationAuth {
            authorization: "Digest nonce=\"cached\",response=\"last-response\"".into(),
        });
        let cfg = ImsRegisterConfig {
            modem_port: "/must-not-open-modem".into(),
            pcsc_reader: false,
            pcscf_addr: peer.local_addr().unwrap().ip(),
            pcscf_port: peer.local_addr().unwrap().port(),
            mcc: "001".into(),
            mnc: "01".into(),
            imsi: None,
            imei: None,
            use_tcp: false,
            sec_agree: false,
            msisdn: None,
            access_network_info: "3GPP-WLAN".into(),
            register_uri_home_domain: true,
            gm_auth_alg: None,
            gm_cipher_alg: None,
        };
        // Granted an hour, 3100 s ago: the refresh fell due at 3000 s.
        let now = SystemTime::now();
        let status = Arc::new(Mutex::new(RegistrationStatus {
            state: RegistrationState::Registered,
            registered_at: Some(now - Duration::from_secs(3100)),
            expires_at: Some(now + Duration::from_secs(500)),
            ..Default::default()
        }));
        let obs = AgentObservability::new(
            crate::observability::reporter::Reporter::spawn(
                "/nonexistent/no-daemon.sock".to_string(),
                crate::control::protocol::AgentKind::Ims,
                "refresh-test".into(),
                Duration::from_secs(3600),
            ),
            "refresh-test".into(),
            None,
            "sip:pbx@192.0.2.1".into(),
            crate::store::Transport::Vowifi,
        );
        Self {
            st: LoopState::new(),
            session,
            status,
            obs,
            cfg,
            link: FakeLink::new(peer.local_addr().unwrap()),
            peer,
        }
    }

    fn ctx(&self) -> RefreshCtx<'_> {
        RefreshCtx {
            status: &self.status,
            obs: &self.obs,
            reg_cfg: &self.cfg,
        }
    }

    fn drive(&mut self) -> BridgeResult<()> {
        let ctx = RefreshCtx {
            status: &self.status,
            obs: &self.obs,
            reg_cfg: &self.cfg,
        };
        self.st
            .drive_registration_refresh(&mut self.session, &ctx, &mut self.link)
    }

    fn answer(&mut self, response: &SipResponse) -> bool {
        let ctx = RefreshCtx {
            status: &self.status,
            obs: &self.obs,
            reg_cfg: &self.cfg,
        };
        self.st
            .handle_registration_answer(&mut self.session, &ctx, &mut self.link, response)
            .unwrap()
    }

    fn received(&self) -> Option<String> {
        let mut bytes = [0; 8192];
        let size = self.peer.recv(&mut bytes).ok()?;
        Some(String::from_utf8(bytes[..size].to_vec()).unwrap())
    }

    /// The answer a P-CSCF would send to `request`.
    fn reply_to(&self, request: &str, status: u16, extra: &[(&str, &str)]) -> SipResponse {
        let header = |name: &str| {
            request
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{name}: ")))
                .unwrap_or_default()
                .to_string()
        };
        let mut headers = vec![
            ("Call-ID".to_string(), header("Call-ID")),
            ("CSeq".to_string(), header("CSeq")),
            ("Via".to_string(), header("Via")),
        ];
        headers.extend(extra.iter().map(|(n, v)| (n.to_string(), v.to_string())));
        SipResponse {
            status,
            reason: "test".into(),
            headers,
            body: String::new(),
        }
    }

    fn contact(&self, expires: u32) -> String {
        format!(
            "<sip:user@{};transport=udp>;expires={expires}",
            self.session.contact_addr
        )
    }

    fn pool(&mut self, other: &str) {
        let first = self.session.pcscf_addr.ip();
        let second: IpAddr = other.parse().unwrap();
        self.st.pool = PcscfPool::new(first, vec![first, second], None);
        // The registration is through `first`: the pool only attributes a
        // failure to the address it last selected.
        self.st.pool.select(SystemTime::now());
    }
}

fn expiry(rig: &Rig) -> SystemTime {
    rig.status.lock().unwrap().expires_at.unwrap()
}

#[test]
fn a_due_refresh_goes_out_in_place_on_the_live_connection() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let wire = rig.received().expect("a REGISTER was sent");
    assert!(wire.starts_with("REGISTER "));
    assert!(wire.contains("Authorization: Digest nonce=\"cached\""));
    assert!(rig.st.registration_refresh.is_some());
}

#[test]
fn a_refresh_that_is_not_yet_due_is_not_sent() {
    let mut rig = Rig::new();
    let now = SystemTime::now();
    {
        let mut guard = rig.status.lock().unwrap();
        guard.registered_at = Some(now - Duration::from_secs(60));
        guard.expires_at = Some(now + Duration::from_secs(3540));
    }
    rig.drive().unwrap();
    assert!(rig.received().is_none());
    assert!(rig.st.registration_refresh.is_none());
}

#[test]
fn only_one_refresh_is_outstanding_at_a_time() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    rig.received().unwrap();
    rig.drive().unwrap();
    assert!(
        rig.received().is_none(),
        "no second REGISTER while one is pending"
    );
}

#[test]
fn a_refresh_goes_out_during_a_call_and_leaves_the_call_alone() {
    let mut rig = Rig::new();
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    let cseq_before = rig.st.the_call().unwrap().dialog.cseq;
    let shared_cseq = rig.session.cseq;

    rig.drive().unwrap();

    assert!(
        rig.received().is_some(),
        "the refresh must not wait for the call"
    );
    let call = rig.st.the_call().expect("the call is still up");
    assert_eq!(call.call_id, "c1");
    assert_eq!(call.dialog.cseq, cseq_before);
    assert_eq!(
        rig.session.cseq, shared_cseq,
        "calls and probes keep their own counter"
    );
    assert_eq!(
        rig.st.maintenance.deferred(),
        None,
        "an ordinary refresh is never reported as deferred maintenance"
    );
}

#[test]
fn an_accepted_refresh_moves_the_expiry_and_keeps_the_session() {
    let mut rig = Rig::new();
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3000);
    let before = expiry(&rig);
    rig.st.refresh_rejections = 1;

    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));

    assert!(rig.st.registration_refresh.is_none());
    assert_eq!(rig.st.refresh_rejections, 0);
    assert!(expiry(&rig) > before, "the expiry moved forward");
    let guard = rig.status.lock().unwrap();
    assert_eq!(guard.state, RegistrationState::Registered);
    let granted = guard
        .expires_at
        .unwrap()
        .duration_since(guard.registered_at.unwrap())
        .unwrap();
    assert_eq!(
        granted,
        Duration::from_secs(3000),
        "the lifetime the registrar granted"
    );
    drop(guard);
    assert!(rig.st.the_call().is_some());
    assert!(
        rig.session.transport().is_ok(),
        "the connection is the same one"
    );
}

#[test]
fn an_accepted_refresh_keeps_routing_the_answer_leaves_out() {
    let mut rig = Rig::new();
    rig.session.headers = vec![
        (
            "Service-Route".into(),
            "<sip:orig@ims.example.test;lr>".into(),
        ),
        (
            "P-Associated-URI".into(),
            "<sip:9000000000@ims.example.test>".into(),
        ),
    ];
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3600);
    let reply = rig.reply_to(
        &request,
        200,
        &[
            ("Contact", &contact),
            ("P-Associated-URI", "<sip:9000000001@ims.example.test>"),
        ],
    );
    assert!(rig.answer(&reply));
    let header = |name: &str| {
        rig.session
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        header("Service-Route").as_deref(),
        Some("<sip:orig@ims.example.test;lr>")
    );
    assert_eq!(
        header("P-Associated-URI").as_deref(),
        Some("<sip:9000000001@ims.example.test>"),
        "what the answer does say replaces the old value"
    );
}

#[test]
fn an_accepted_refresh_updates_or_preserves_its_telephone_identity() {
    for (initial, header, expected) in [
        (None, Some("<tel:+919000000001>"), Some("+919000000001")),
        (
            Some("<tel:+919000000000>"),
            Some("<tel:+919000000001>"),
            Some("+919000000001"),
        ),
        (Some("<tel:+919000000000>"), None, Some("+919000000000")),
        (
            Some("<tel:+919000000000>"),
            Some("<sip:001010123456789@ims.example.test>"),
            None,
        ),
    ] {
        let mut rig = Rig::new();
        if let Some(initial) = initial {
            rig.session
                .headers
                .push(("P-Associated-URI".into(), initial.into()));
        }
        rig.status.lock().unwrap().msisdn = rig.session.associated_msisdn();
        rig.drive().unwrap();
        let request = rig.received().unwrap();
        let contact = rig.contact(3600);
        let mut extra = vec![("Contact", contact.as_str())];
        if let Some(header) = header {
            extra.push(("p-associated-uri", header));
        }
        let reply = rig.reply_to(&request, 200, &extra);
        assert!(rig.answer(&reply));
        assert_eq!(rig.status.lock().unwrap().msisdn.as_deref(), expected);
        assert_eq!(rig.session.associated_msisdn().as_deref(), expected);
    }
}

#[test]
fn unconfirmed_registration_answers_never_replace_the_telephone_identity() {
    for status in [180, 403, 200] {
        let mut rig = Rig::new();
        rig.session
            .headers
            .push(("P-Associated-URI".into(), "<tel:+919000000000>".into()));
        rig.status.lock().unwrap().msisdn = rig.session.associated_msisdn();
        rig.drive().unwrap();
        let request = rig.received().unwrap();
        let contact = rig.contact(3600);
        let mut reply = rig.reply_to(
            &request,
            status,
            &[
                ("Contact", &contact),
                ("P-Associated-URI", "<tel:+919000000001>"),
            ],
        );
        if status == 200 {
            // A success for a different transaction cannot teach us a number.
            reply.headers[0].1 = "unrelated-call-id".into();
        }
        assert_eq!(rig.answer(&reply), status != 200);
        assert_eq!(
            rig.status.lock().unwrap().msisdn.as_deref(),
            Some("+919000000000")
        );
        assert_eq!(
            rig.session.associated_msisdn().as_deref(),
            Some("+919000000000")
        );
    }
}

#[test]
fn an_answer_that_is_not_ours_does_not_confirm_the_refresh() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let before = expiry(&rig);

    // An OPTIONS probe's answer: same Call-ID, possibly the same number.
    let mut probe = rig.reply_to(&request, 200, &[]);
    probe.headers[1].1 = probe.headers[1].1.replace("REGISTER", "OPTIONS");
    assert!(!rig.answer(&probe));
    // An answer for a different Call-ID.
    let mut stranger = rig.reply_to(&request, 200, &[]);
    stranger.headers[0].1 = "someone-else".into();
    assert!(!rig.answer(&stranger));

    assert!(
        rig.st.registration_refresh.is_some(),
        "still waiting for the real answer"
    );
    assert_eq!(expiry(&rig), before);
}

#[test]
fn a_provisional_answer_keeps_the_refresh_pending() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let reply = rig.reply_to(&request, 100, &[]);
    assert!(rig.answer(&reply));
    assert!(rig.st.registration_refresh.is_some());
}

#[test]
fn a_late_answer_after_the_refresh_ended_is_ignored() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3000);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));
    let after = expiry(&rig);
    assert!(!rig.answer(&reply), "nothing is pending any more");
    assert_eq!(expiry(&rig), after);
}

#[test]
fn a_zero_lifetime_is_a_lost_binding_that_needs_a_full_registration() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(0);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));
    assert!(rig.st.force_renewal);
}

fn refused(rig: &mut Rig, status: u16, extra: &[(&str, &str)]) {
    rig.st.registration_refresh = None;
    // Past any backoff a previous failure set.
    rig.st.next_renewal_attempt = None;
    rig.drive().unwrap();
    let request = rig.received().expect("a refresh was sent");
    let reply = rig.reply_to(&request, status, extra);
    assert!(rig.answer(&reply));
}

#[test]
fn statuses_that_need_the_initial_procedure_ask_for_a_full_registration() {
    for status in [403, 408, 500, 504] {
        let mut rig = Rig::new();
        refused(&mut rig, status, &[]);
        assert!(
            rig.st.force_renewal,
            "{status} must lead to a full re-registration"
        );
        assert!(rig.st.registration_refresh.is_none());
    }
}

#[test]
fn a_rejected_refresh_does_not_discard_the_binding_or_end_the_call() {
    let mut rig = Rig::new();
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    refused(&mut rig, 403, &[]);
    assert!(rig.st.the_call().is_some());
    let guard = rig.status.lock().unwrap();
    assert_eq!(
        guard.state,
        RegistrationState::Registered,
        "the earlier grant still holds until it expires"
    );
    assert!(guard.last_failure.is_some());
}

#[test]
fn a_recovery_asked_for_during_a_call_waits_for_the_call() {
    let mut rig = Rig::new();
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    refused(&mut rig, 403, &[]);
    assert_eq!(
        rig.st
            .maintenance
            .decide(Maintenance::RegistrationRecovery, rig.st.busy()),
        MaintenanceDecision::Defer
    );
}

#[test]
fn a_long_service_unavailable_marks_the_proxy_and_fails_over() {
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    refused(&mut rig, 503, &[("Retry-After", "3600")]);
    let now = SystemTime::now();
    assert!(
        rig.st.pool.is_marked(rig.session.pcscf_addr.ip(), now),
        "an hour-long hint must not be waited out on the same proxy"
    );
    assert!(
        rig.st.force_renewal,
        "the next registration goes through the other proxy"
    );
    assert!(rig.st.next_renewal_attempt.is_none(), "and at once");
}

#[test]
fn a_short_service_unavailable_retries_the_same_proxy_after_the_wait() {
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    refused(&mut rig, 503, &[("Retry-After", "30")]);
    assert!(!rig
        .st
        .pool
        .is_marked(rig.session.pcscf_addr.ip(), SystemTime::now()));
    assert!(!rig.st.force_renewal);
    assert!(
        rig.st.next_renewal_attempt.is_some(),
        "a retry is scheduled on backoff"
    );
}

#[test]
fn a_service_unavailable_is_not_a_rejection_of_the_mechanism() {
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    for _ in 0..3 {
        refused(&mut rig, 503, &[("Retry-After", "30")]);
    }
    assert_eq!(rig.st.refresh_rejections, 0);
    assert!(!rig.st.refresh_fallback);
}

#[test]
fn consecutive_rejections_switch_the_next_cycle_to_a_full_registration() {
    let mut rig = Rig::new();
    for n in 1..=REJECTIONS_BEFORE_FALLBACK {
        assert!(!rig.st.refresh_fallback, "not before rejection {n}");
        refused(&mut rig, 403, &[]);
        rig.st.force_renewal = false;
    }
    assert!(rig.st.refresh_fallback);
    assert!(
        !rig.st
            .in_place_refresh_possible(&rig.session, Some(expiry(&rig))),
        "the next cycle must not try in place"
    );
}

#[test]
fn a_successful_full_registration_ends_the_fallback_and_in_place_resumes() {
    let mut rig = Rig::new();
    rig.st.refresh_fallback = true;
    rig.st.refresh_rejections = REJECTIONS_BEFORE_FALLBACK;
    rig.st.on_renewal_success();
    assert!(!rig.st.refresh_fallback);
    assert_eq!(rig.st.refresh_rejections, 0);
    assert!(rig
        .st
        .in_place_refresh_possible(&rig.session, Some(expiry(&rig))));
}

#[test]
fn an_accepted_refresh_resets_the_rejection_count() {
    let mut rig = Rig::new();
    refused(&mut rig, 403, &[]);
    rig.st.force_renewal = false;
    assert_eq!(rig.st.refresh_rejections, 1);
    rig.st.registration_refresh = None;
    rig.st.next_renewal_attempt = None;
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3600);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));
    assert_eq!(rig.st.refresh_rejections, 0);
}

#[test]
fn interval_too_brief_is_retried_once_in_place_and_does_not_count_as_a_rejection() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let reply = rig.reply_to(&request, 423, &[("Min-Expires", "7200")]);
    assert!(rig.answer(&reply));
    let retry = rig
        .received()
        .expect("a second REGISTER with the larger interval");
    assert!(retry.contains("Expires: 7200\r\n"));
    assert!(rig.st.registration_refresh.is_some());
    assert_eq!(rig.st.refresh_rejections, 0);
}

#[test]
fn a_lapsed_binding_is_refreshed_in_place_only_while_a_call_holds_the_line() {
    let mut rig = Rig::new();
    let lapsed = Some(SystemTime::now() - Duration::from_secs(5));
    assert!(
        !rig.st.in_place_refresh_possible(&rig.session, lapsed),
        "idle and lapsed: re-register in full"
    );
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    assert!(
        rig.st.in_place_refresh_possible(&rig.session, lapsed),
        "a call is up: keep trying the refresh, recover when it ends"
    );
}

#[test]
fn an_expiry_during_a_call_is_reported_without_ending_the_call() {
    let mut rig = Rig::new();
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    rig.status.lock().unwrap().expires_at = Some(SystemTime::now() - Duration::from_secs(1));
    refused(&mut rig, 500, &[]);
    assert!(rig.st.the_call().is_some());
    assert_eq!(rig.status.lock().unwrap().state, RegistrationState::Failed);
    assert!(
        rig.st.force_renewal,
        "re-registration is owed once the call ends"
    );
}

#[test]
fn a_spent_budget_mid_call_is_owed_not_taken() {
    let mut rig = Rig::new();
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    rig.st.consecutive_renewal_failures = MAX_CONSECUTIVE_RENEWAL_FAILURES - 1;
    rig.pool("127.0.0.2");
    refused(&mut rig, 503, &[("Retry-After", "30")]);
    assert!(rig.st.budget_exit_owed.is_some());
    assert!(rig.st.the_call().is_some());
}

#[test]
fn a_registration_without_cached_credentials_is_never_refreshed_in_place() {
    let mut rig = Rig::new();
    rig.session.registration_auth = None;
    assert!(!rig
        .st
        .in_place_refresh_possible(&rig.session, Some(expiry(&rig))));
}

#[test]
fn a_full_registration_request_pre_empts_the_refresh() {
    let mut rig = Rig::new();
    rig.st.force_renewal = true;
    rig.drive().unwrap();
    assert!(rig.received().is_none());
    assert!(rig.ctx().status.lock().is_ok());
}

/// A pass of the loop's front half for one queued message: what
/// `dispatch_loop` does between handlers.
fn one_pass(rig: &mut Rig) -> Option<bool> {
    let ctx = RefreshCtx {
        status: &rig.status,
        obs: &rig.obs,
        reg_cfg: &rig.cfg,
    };
    rig.st
        .begin_pass(&mut rig.session, &ctx, &mut rig.link)
        .unwrap();
    let (message, _) = rig
        .st
        .held
        .pop_front()
        .or_else(|| rig.link.inbound.rx.try_recv().ok())?;
    match message {
        SipMessage::Response(response) => Some(
            rig.st
                .handle_registration_answer(&mut rig.session, &ctx, &mut rig.link, &response)
                .unwrap(),
        ),
        _ => Some(false),
    }
}

fn queue_response(rig: &Rig, response: SipResponse) {
    let sink = rig.session.transport().unwrap().sink().unwrap();
    rig.link
        .inbound
        .tx
        .send((SipMessage::Response(response), sink))
        .unwrap();
}

#[test]
fn an_answer_that_arrived_while_a_call_rang_is_honoured_even_after_timer_f() {
    // 100 s into the 128 s transaction an INVITE arrives and rings for 40 s.
    // The carrier answered the refresh during the ring; the loop is back at
    // 140 s. The answer was in time and must not be thrown away.
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3000);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    queue_response(&rig, reply);
    rig.st
        .registration_refresh
        .as_mut()
        .unwrap()
        .set_deadline(Instant::now() - Duration::from_secs(12));

    assert_eq!(one_pass(&mut rig), Some(true));

    assert!(rig.st.registration_refresh.is_none());
    assert_eq!(
        rig.status.lock().unwrap().state,
        RegistrationState::Registered
    );
    assert_eq!(rig.st.refresh_rejections, 0);
    assert!(!rig.st.force_renewal && rig.st.next_renewal_attempt.is_none());
}

#[test]
fn without_an_answer_the_refresh_still_times_out_after_the_block() {
    let mut rig = Rig::new();
    // The connection was already rebuilt for this refresh once.
    rig.st.refresh_repaired = true;
    rig.drive().unwrap();
    rig.received().unwrap();
    rig.st
        .registration_refresh
        .as_mut()
        .unwrap()
        .set_deadline(Instant::now() - Duration::from_secs(12));

    assert_eq!(one_pass(&mut rig), None);

    assert!(rig.st.registration_refresh.is_none(), "Timer F ends it");
    assert!(
        rig.st.next_renewal_attempt.is_some(),
        "and a retry is scheduled"
    );
}

#[test]
fn timers_are_not_judged_while_held_messages_wait() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let reply = rig.reply_to(&request, 100, &[]);
    queue_response(&rig, reply);
    rig.st
        .registration_refresh
        .as_mut()
        .unwrap()
        .set_deadline(Instant::now() - Duration::from_secs(1));
    let ctx = RefreshCtx {
        status: &rig.status,
        obs: &rig.obs,
        reg_cfg: &rig.cfg,
    };
    rig.st
        .begin_pass(&mut rig.session, &ctx, &mut rig.link)
        .unwrap();
    assert_eq!(rig.st.held.len(), 1);
    assert!(
        rig.st.registration_refresh.is_some(),
        "the pending refresh is not failed before the waiting message is read"
    );
}

#[test]
fn the_latest_refresh_outcome_is_kept_for_the_status() {
    let mut rig = Rig::new();
    assert!(rig.st.last_refresh.is_none());
    refused(&mut rig, 403, &[]);
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "rejected 403");
    rig.st.force_renewal = false;

    rig.st.registration_refresh = None;
    rig.st.next_renewal_attempt = None;
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3600);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "ok");

    rig.st.registration_refresh = None;
    rig.st.next_renewal_attempt = None;
    {
        let mut guard = rig.status.lock().unwrap();
        guard.registered_at = Some(SystemTime::now() - Duration::from_secs(3100));
        guard.expires_at = Some(SystemTime::now() + Duration::from_secs(500));
    }
    rig.drive().unwrap();
    rig.received().unwrap();
    rig.st.refresh_repaired = true;
    rig.st
        .registration_refresh
        .as_mut()
        .unwrap()
        .set_deadline(Instant::now() - Duration::from_secs(1));
    rig.drive().unwrap();
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "timeout");
}

#[test]
fn a_dead_connection_is_rebuilt_and_the_refresh_sent_again_without_blaming_the_proxy() {
    // The network closed the idle Gm connection: the send fails. The refresh
    // must not be reported as a P-CSCF fault; it rebuilds the connection and
    // goes out on the new one.
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    rig.session.transport = None;

    rig.drive().unwrap();

    assert_eq!(rig.link.repairs, 1);
    assert!(
        rig.received().is_some(),
        "the refresh went out on the rebuilt connection"
    );
    assert!(rig.st.registration_refresh.is_some());
    assert!(!rig
        .st
        .pool
        .is_marked(rig.session.pcscf_addr.ip(), SystemTime::now()));
    assert!(!rig.st.force_renewal);
    assert_eq!(rig.st.refresh_rejections, 0);
}

#[test]
fn an_unanswered_refresh_rebuilds_the_connection_once_and_tries_again() {
    // The first write into a connection the peer has closed succeeds and is
    // never answered. Timer F ends it; the connection is rebuilt and the
    // refresh sent again.
    let mut rig = Rig::new();
    rig.drive().unwrap();
    rig.received().unwrap();
    rig.st
        .registration_refresh
        .as_mut()
        .unwrap()
        .set_deadline(Instant::now() - Duration::from_secs(1));

    rig.drive().unwrap();

    assert_eq!(rig.link.repairs, 1);
    assert!(
        rig.received().is_some(),
        "sent again on the rebuilt connection"
    );
    assert!(rig.st.registration_refresh.is_some());
    assert!(
        rig.st.next_renewal_attempt.is_none(),
        "no backoff for the first loss"
    );
}

#[test]
fn a_second_loss_is_not_repaired_again_and_goes_to_the_normal_failure_path() {
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    rig.drive().unwrap();
    rig.received().unwrap();
    for _ in 0..2 {
        rig.st
            .registration_refresh
            .as_mut()
            .unwrap()
            .set_deadline(Instant::now() - Duration::from_secs(1));
        rig.drive().unwrap();
        let _ = rig.received();
    }
    assert_eq!(rig.link.repairs, 1, "one rebuild per refresh, not a loop");
    assert!(rig.st.registration_refresh.is_none());
    assert!(
        rig.st.force_renewal,
        "now it is the proxy's fault: marked, and the next registration goes to the other one"
    );
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "timeout");
}

#[test]
fn a_rebuild_that_fails_falls_back_to_the_failure_path() {
    let mut rig = Rig::new();
    rig.link.repair_fails = true;
    rig.session.transport = None;

    rig.drive().unwrap();

    assert_eq!(rig.link.repairs, 1);
    assert!(rig.st.registration_refresh.is_none());
    assert!(rig.st.next_renewal_attempt.is_some() || rig.st.force_renewal);
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "error");
}

#[test]
fn an_accepted_refresh_allows_the_next_cycle_its_own_rebuild() {
    let mut rig = Rig::new();
    rig.st.refresh_repaired = true;
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3600);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));
    assert!(!rig.st.refresh_repaired);
}

#[test]
fn a_rejected_refresh_is_not_a_connection_problem_and_is_not_repaired() {
    let mut rig = Rig::new();
    refused(&mut rig, 403, &[]);
    assert_eq!(rig.link.repairs, 0);
}

#[test]
fn every_saved_route_survives_an_answer_that_omits_them() {
    let mut rig = Rig::new();
    rig.session.headers = vec![
        (
            "Service-Route".into(),
            "<sip:first@ims.example.test;lr>".into(),
        ),
        (
            "Service-Route".into(),
            "<sip:second@ims.example.test;lr>".into(),
        ),
    ];
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3600);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));
    let routes: Vec<_> = rig
        .session
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("Service-Route"))
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(
        routes,
        [
            "<sip:first@ims.example.test;lr>",
            "<sip:second@ims.example.test;lr>"
        ],
        "both entries, in order"
    );
}

#[test]
fn a_silent_proxy_is_marked_once_the_connection_rebuild_did_not_help() {
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    rig.drive().unwrap();
    rig.received().unwrap();
    for _ in 0..2 {
        rig.st
            .registration_refresh
            .as_mut()
            .unwrap()
            .set_deadline(Instant::now() - Duration::from_secs(1));
        rig.drive().unwrap();
        let _ = rig.received();
    }
    assert!(
        rig.st
            .pool
            .is_marked(rig.session.pcscf_addr.ip(), SystemTime::now()),
        "two unanswered refreshes in a row are the proxy's fault"
    );
}

#[test]
fn the_carriers_pause_is_a_floor_under_the_retry() {
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    refused(&mut rig, 503, &[("Retry-After", "30")]);
    let at = rig.st.next_renewal_attempt.expect("a retry is scheduled");
    assert!(
        at >= Instant::now() + Duration::from_secs(28),
        "not the 5 s initial backoff"
    );
}

#[test]
fn a_zero_lifetime_removes_the_binding_from_the_status() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(0);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));
    let guard = rig.status.lock().unwrap();
    assert_eq!(guard.state, RegistrationState::Failed);
    assert!(guard.expires_at.unwrap() <= SystemTime::now());
    assert!(rig.st.force_renewal);
}

#[test]
fn a_connection_the_network_closed_is_rebuilt_before_the_refresh_is_sent() {
    // The reader ended: the peer closed the idle connection. No send is needed
    // to find that out, and the refresh must not be written into it.
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    rig.link.alive = false;

    rig.drive().unwrap();

    assert_eq!(rig.link.repairs, 1);
    assert!(rig.received().is_some(), "sent on the rebuilt connection");
    assert!(!rig
        .st
        .pool
        .is_marked(rig.session.pcscf_addr.ip(), SystemTime::now()));
}

#[test]
fn a_spent_budget_while_a_call_rings_is_owed_not_raised() {
    let mut rig = Rig::new();
    rig.st.consecutive_renewal_failures = MAX_CONSECUTIVE_RENEWAL_FAILURES - 1;
    rig.st.ringing = true;
    rig.drive().unwrap();
    rig.received().unwrap();
    rig.st
        .registration_refresh
        .as_mut()
        .unwrap()
        .set_deadline(Instant::now() - Duration::from_secs(1));
    rig.st.refresh_repaired = true;

    assert!(rig.drive().is_ok(), "the ring is not cut short");
    assert!(
        rig.st.budget_exit_owed.is_some(),
        "the exit waits for the line"
    );
    rig.st.ringing = false;
    assert!(rig.st.take_owed_budget_exit().is_err());
}

#[test]
fn a_silent_open_connection_is_not_rebuilt_while_a_call_may_be_using_it() {
    let mut rig = Rig::new();
    rig.st.ringing = true;
    rig.drive().unwrap();
    rig.received().unwrap();
    rig.st
        .registration_refresh
        .as_mut()
        .unwrap()
        .set_deadline(Instant::now() - Duration::from_secs(1));

    rig.drive().unwrap();

    assert_eq!(rig.link.repairs, 0, "the connection is left alone");
    assert!(rig.st.registration_refresh.is_none());
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "timeout");
}

#[test]
fn a_dead_connection_is_rebuilt_even_while_a_call_is_up() {
    let mut rig = Rig::new();
    rig.st.ringing = true;
    rig.link.alive = false;

    rig.drive().unwrap();

    assert_eq!(rig.link.repairs, 1);
    assert!(
        rig.st.registration_refresh.is_some(),
        "and the refresh is sent again"
    );
}

// --- network-requested re-authentication (Slice C) ---------------------------

use crate::ims::gm_ipsec::fake_kernel::Kernel;
use crate::ims::gm_ipsec::{SaSet, XfrmBackend};
use crate::ims::registration_auth::scripted::{
    card, challenge_header, success_reply, sync_failure_reply,
};

impl Rig {
    /// A registration with a Gm association, on a kernel that has the working
    /// generation installed. The SIM answers from `replies`.
    fn with_sa(replies: Vec<String>, sim_delay: Duration) -> (Self, Kernel) {
        Self::with_sa_on(replies, sim_delay, None)
    }

    /// As [`Self::with_sa`], with our protected server port set before the
    /// working generation is installed.
    fn with_sa_on(
        replies: Vec<String>,
        sim_delay: Duration,
        server_port: Option<u16>,
    ) -> (Self, Kernel) {
        let mut rig = Rig::new();
        rig.session.gm_state = crate::ims::test_session_with_sa(
            None,
            rig.peer.local_addr().unwrap(),
            Some("old-verify"),
        )
        .gm_state;
        rig.session.use_tcp = false;
        // The network keeps its protected ports across a re-authentication, as
        // the carriers do, so the two generations share some selectors.
        {
            let peer_port = rig.peer.local_addr().unwrap().port();
            let gm = rig.session.gm_state.as_mut().unwrap();
            gm.theirs.port_s = peer_port;
            gm.theirs.port_c = 7001;
            gm.endpoints.remote_s.set_port(peer_port);
            gm.endpoints.remote_c.set_port(7001);
            if let Some(port) = server_port {
                gm.endpoints.local_s.set_port(port);
                gm.proposal.port_s = port;
            }
        }
        if let Some(port) = server_port {
            rig.session.contact_addr.set_port(port);
        }
        let gm = rig.session.gm_state.as_ref().unwrap();
        let working = SaSet {
            endpoints: gm.endpoints.clone(),
            ours: gm.proposal.clone(),
            theirs: gm.theirs.clone(),
        };
        let kernel = Kernel::default();
        let keys =
            crate::ims::gm_ipsec::SaKeys::derive(&working.theirs, &[1; 16], &[2; 16]).unwrap();
        for state in working.states() {
            kernel.state_add(&state, &keys).unwrap();
        }
        for policy in working.policies() {
            kernel.policy_add(&policy).unwrap();
        }
        let table = kernel.clone();
        rig.st.reauth_env = registration_refresh::ReauthEnv {
            open_card: Arc::new(card(replies, sim_delay)),
            wait_for_port: Arc::new(|_| Ok(())),
            xfrm: Arc::new(move || Box::new(table.clone())),
            timing: crate::ims::registration_auth::CardTiming::default(),
        };
        (rig, kernel)
    }

    /// The challenge a registrar sends to a refresh: a nonce for the SIM, and
    /// replacement associations whose protected server port is the peer's.
    fn challenge(&self, request: &str) -> SipResponse {
        let offer = format!(
            "ipsec-3gpp; q=0.5; alg=hmac-sha-1-96; ealg=null; spi-c=9001; spi-s=9002; port-c=7001; port-s={}",
            self.peer.local_addr().unwrap().port()
        );
        self.reply_to(
            request,
            401,
            &[
                ("WWW-Authenticate", &challenge_header()),
                ("Security-Server", &offer),
            ],
        )
    }

    /// Drives the loop until the next REGISTER goes out, then reads it.
    fn next_register(&mut self) -> (String, std::net::SocketAddr) {
        let until = Instant::now() + Duration::from_secs(5);
        let mut bytes = [0; 8192];
        loop {
            self.drive().unwrap();
            if let Ok((size, from)) = self.peer.recv_from(&mut bytes) {
                return (String::from_utf8(bytes[..size].to_vec()).unwrap(), from);
            }
            assert!(Instant::now() < until, "no REGISTER was sent");
        }
    }

    fn header(request: &str, name: &str) -> String {
        request
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name}: ")))
            .unwrap_or_default()
            .to_string()
    }
}

fn client_port(request: &str) -> u16 {
    Rig::header(request, "Security-Client")
        .split(';')
        .find_map(|p| p.trim().strip_prefix("port-c="))
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn a_challenge_during_a_call_is_answered_in_the_background_and_activated_on_success() {
    let (mut rig, kernel) = Rig::with_sa(vec![success_reply()], Duration::from_millis(250));
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    let working_port = rig.session.gm_state.as_ref().unwrap().proposal.port_c;
    let server_port = rig.session.gm_state.as_ref().unwrap().proposal.port_s;
    let old_states = kernel.states();

    rig.drive().unwrap();
    let refresh = rig.received().expect("the refresh was sent");
    assert!(rig.answer(&rig.challenge(&refresh)));

    // The SIM is still working: the loop is not held up, the registration is
    // untouched, and no full re-registration was asked for.
    let started = Instant::now();
    rig.drive().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "the loop must not wait for the SIM"
    );
    assert!(rig.st.challenged.is_some());
    assert!(!rig.st.force_renewal);
    assert_eq!(
        kernel.states(),
        old_states,
        "nothing is installed before the SIM answers"
    );
    assert!(rig.st.the_call().is_some());

    // The answer goes out from the proposed new client port, on the new
    // connection, over the associations the challenge offered.
    let (answer, from) = rig.next_register();
    assert!(answer.contains("Authorization: Digest username=\"001010000000001@"));
    assert!(
        !answer.contains("nonce=\"cached\""),
        "the cached authorization is not replayed"
    );
    assert_eq!(
        Rig::header(&answer, "Call-ID"),
        Rig::header(&refresh, "Call-ID")
    );
    assert_eq!(
        from.port(),
        client_port(&answer),
        "sent from the proposed client port"
    );
    assert_ne!(from.port(), working_port);
    assert!(Rig::header(&answer, "Security-Verify").contains("spi-c=9001"));
    assert!(
        kernel.states().len() > old_states.len(),
        "the new associations are installed beside the old"
    );
    let cseq = |r: &str| {
        Rig::header(r, "CSeq")
            .split(' ')
            .next()
            .unwrap()
            .parse::<u32>()
            .unwrap()
    };
    assert_eq!(cseq(&answer), cseq(&refresh) + 1);

    // Until the network confirms, the working association is what carries
    // traffic.
    assert_eq!(
        rig.session.gm_state.as_ref().unwrap().proposal.port_c,
        working_port
    );

    let ok = rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]);
    assert!(rig.answer(&ok));

    let gm = rig.session.gm_state.as_ref().unwrap();
    assert_eq!(
        gm.proposal.port_s, server_port,
        "the protected server port does not change"
    );
    assert_eq!(gm.proposal.port_c, from.port(), "the client port does");
    assert_eq!(gm.theirs.spi_c, 9001);
    assert_eq!(rig.session.local_addr.port(), from.port());
    assert!(rig
        .session
        .registration_auth
        .as_ref()
        .unwrap()
        .authorization
        .starts_with("Digest username="));
    assert!(rig.st.the_call().is_some(), "the call was never touched");
    assert_eq!(rig.st.retired_gm.len(), 1);
    assert!(!rig.st.force_renewal);
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "ok");
    assert!(expiry(&rig) > SystemTime::now() + Duration::from_secs(3500));
}

#[test]
fn the_retired_association_stays_for_the_drain_and_longer_while_a_call_is_being_placed() {
    let (mut rig, kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));
    let (answer, _) = rig.next_register();
    let ok = rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]);
    assert!(rig.answer(&ok));
    assert_eq!(kernel.states().len(), 8);

    let now = Instant::now();
    rig.st.drive_retired(now + Duration::from_secs(100), false);
    assert_eq!(rig.st.retired_gm.len(), 1, "128 s have not passed");

    // A call being placed may still be waiting on the old connection.
    rig.st.drive_retired(now + Duration::from_secs(200), true);
    assert_eq!(rig.st.retired_gm.len(), 1);
    assert_eq!(kernel.states().len(), 8);

    rig.st.drive_retired(now + Duration::from_secs(200), false);
    assert!(rig.st.retired_gm.is_empty());
    assert_eq!(kernel.states().len(), 4, "only the new generation remains");

    let (mut again, _) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    again.drive().unwrap();
    let refresh = again.received().unwrap();
    again.answer(&again.challenge(&refresh));
    let (answer, _) = again.next_register();
    again.answer(&again.reply_to(&answer, 200, &[("Contact", &again.contact(3600))]));
    again
        .st
        .drive_retired(Instant::now() + Duration::from_secs(700), true);
    assert!(
        again.st.retired_gm.is_empty(),
        "no call holds it past the limit"
    );
}

#[test]
fn an_answer_the_network_does_not_confirm_leaves_the_working_association_exactly_as_it_was() {
    for how in ["timer-f", "rejected"] {
        let (mut rig, kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
        rig.st
            .calls
            .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
        let (states, policies) = (kernel.states(), kernel.policies());
        let (local, proposal_port) = (
            rig.session.local_addr,
            rig.session.gm_state.as_ref().unwrap().proposal.port_c,
        );
        rig.drive().unwrap();
        let refresh = rig.received().unwrap();
        rig.answer(&rig.challenge(&refresh));
        let (answer, _) = rig.next_register();
        assert!(kernel.states().len() > states.len());

        if how == "timer-f" {
            rig.st
                .registration_refresh
                .as_mut()
                .unwrap()
                .set_deadline(Instant::now());
            rig.drive().unwrap();
        } else {
            assert!(rig.answer(&rig.reply_to(&answer, 403, &[])));
        }

        assert!(rig.st.force_renewal, "{how}: a full registration follows");
        assert!(rig.st.registration_refresh.is_none(), "{how}");
        assert_eq!(
            kernel.states(),
            states,
            "{how}: the staged associations are gone"
        );
        assert_eq!(kernel.policies(), policies, "{how}");
        assert_eq!(rig.session.local_addr, local, "{how}");
        assert_eq!(
            rig.session.gm_state.as_ref().unwrap().proposal.port_c,
            proposal_port,
            "{how}"
        );
        assert!(rig.st.the_call().is_some(), "{how}: the call survives");
        assert!(rig.st.retired_gm.is_empty(), "{how}");

        // A late answer from the abandoned attempt changes nothing.
        let late = rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]);
        assert!(!rig.answer(&late), "{how}: nobody is waiting for it");
        assert_eq!(rig.session.local_addr, local, "{how}");
        assert_eq!(kernel.states(), states, "{how}");
    }
}

#[test]
fn a_sim_that_cannot_answer_falls_back_to_a_full_registration_and_installs_nothing() {
    let (mut rig, kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    rig.st.reauth_env.open_card = Arc::new(|_| Err(BridgeError::Ims("no modem".into())));
    let states = kernel.states();
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));
    let until = Instant::now() + Duration::from_secs(5);
    while !rig.st.force_renewal {
        rig.drive().unwrap();
        assert!(Instant::now() < until, "never gave up");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(rig.st.challenged.is_none());
    assert_eq!(kernel.states(), states);
    assert!(rig.received().is_none(), "no answer was sent");
}

#[test]
fn a_challenge_without_new_associations_is_answered_on_the_working_connection() {
    let (mut rig, kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    let states = kernel.states();
    let working = rig.session.local_addr;
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    let bare = rig.reply_to(&refresh, 401, &[("WWW-Authenticate", &challenge_header())]);
    rig.answer(&bare);
    let (answer, from) = rig.next_register();
    assert_eq!(from, working, "sent from where the working connection is");
    assert_eq!(kernel.states(), states);
    let ok = rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]);
    assert!(rig.answer(&ok));
    assert_eq!(rig.session.local_addr, working);
    assert!(rig.st.retired_gm.is_empty());
    assert!(rig
        .session
        .registration_auth
        .as_ref()
        .unwrap()
        .authorization
        .contains("username="));
}

#[test]
fn a_sequence_mismatch_is_resynchronised_and_the_fresh_challenge_answered() {
    let (mut rig, kernel) =
        Rig::with_sa(vec![sync_failure_reply(), success_reply()], Duration::ZERO);
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));

    // The first AUTHENTICATE fails its sequence check: AUTS goes to the network,
    // on the working connection and with nothing installed.
    let states = kernel.states();
    let (resync, from) = rig.next_register();
    assert!(resync.contains("auts=\""));
    assert_eq!(from, rig.session.local_addr);
    assert_eq!(kernel.states(), states);

    // The network answers with a fresh challenge; this one succeeds.
    rig.answer(&rig.challenge(&resync));
    let (answer, _) = rig.next_register();
    assert!(!answer.contains("auts="));
    assert!(answer.contains("response=\""));
    assert!(kernel.states().len() > states.len());
    let ok = rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]);
    assert!(rig.answer(&ok));
    assert_eq!(rig.session.gm_state.as_ref().unwrap().theirs.spi_c, 9001);
}

#[test]
fn a_network_that_keeps_asking_for_a_resynchronisation_is_given_up_on() {
    let (mut rig, _kernel) = Rig::with_sa(vec![sync_failure_reply()], Duration::ZERO);
    rig.drive().unwrap();
    let mut request = rig.received().unwrap();
    let mut sent = 0;
    'rounds: for _ in 0..6 {
        rig.answer(&rig.challenge(&request));
        let until = Instant::now() + Duration::from_secs(5);
        let mut bytes = [0; 8192];
        loop {
            rig.drive().unwrap();
            if rig.st.force_renewal {
                break 'rounds;
            }
            if let Ok(size) = rig.peer.recv(&mut bytes) {
                request = String::from_utf8(bytes[..size].to_vec()).unwrap();
                sent += 1;
                break;
            }
            assert!(Instant::now() < until, "nothing happened");
        }
    }
    assert!(rig.st.force_renewal, "it must not resynchronise forever");
    assert_eq!(sent, 2, "two AUTS, then it gives up");
}

#[test]
fn a_challenge_to_the_answer_itself_is_a_rejection_and_falls_back() {
    let (mut rig, kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    let states = kernel.states();
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));
    let (answer, _) = rig.next_register();
    assert!(rig.answer(&rig.challenge(&answer)));
    assert!(rig.st.force_renewal);
    assert!(
        rig.st.challenged.is_none(),
        "it does not start a second round"
    );
    assert_eq!(kernel.states(), states);
}

#[test]
fn udp_replies_addressed_to_the_advertised_server_port_are_read() {
    // The registration's protected server port is a real socket here, as it is
    // in the agent (`spawn_gm_server`), feeding the same queue as the client
    // connection's reader. The network is free to answer to either.
    let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_port = probe.local_addr().unwrap().port();
    drop(probe);
    let (mut rig, _kernel) =
        Rig::with_sa_on(vec![success_reply()], Duration::ZERO, Some(server_port));
    let _server = crate::ims::sip_client::spawn_gm_server(
        rig.session.gm_state.as_ref().unwrap().endpoints.local_s,
        false,
        rig.link.inbound.tx.clone(),
    )
    .unwrap();

    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));
    let (answer, _) = rig.next_register();

    // The 200 comes to the server port, not to the new client port.
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    sender
        .send_to(
            format!(
                "SIP/2.0 200 OK\r\nCall-ID: {}\r\nCSeq: {}\r\nVia: {}\r\nContact: {}\r\nContent-Length: 0\r\n\r\n",
                Rig::header(&answer, "Call-ID"),
                Rig::header(&answer, "CSeq"),
                Rig::header(&answer, "Via"),
                Rig::header(&ok_contact(&rig), "Contact"),
            )
            .as_bytes(),
            ("127.0.0.1", server_port),
        )
        .unwrap();

    let (message, _) = rig
        .link
        .inbound
        .rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the reply to the server port reached the dispatch queue");
    let SipMessage::Response(response) = message else {
        panic!("expected a response");
    };
    assert!(rig.answer(&response), "and it confirmed the answer");
    assert_eq!(rig.session.gm_state.as_ref().unwrap().theirs.spi_c, 9001);
}

/// The Contact header of a 200 for this registration, as request-shaped text.
fn ok_contact(rig: &Rig) -> String {
    format!("Contact: {}\r\n", rig.contact(3600))
}

#[test]
fn an_answered_call_follows_the_switch_to_the_new_association() {
    let (mut rig, _kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    let (remote_target, to) = {
        let d = &rig.st.the_call().unwrap().dialog;
        (d.remote_target.clone(), d.to.clone())
    };
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));
    let (answer, from) = rig.next_register();
    rig.answer(&rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]));

    // A BYE built now names the connection it is sent on and the association
    // in use, and is still the same dialog.
    let call = rig.st.the_call().unwrap();
    assert_eq!(call.dialog.local_addr.port(), from.port());
    assert_eq!(
        call.dialog.security_verify.as_deref(),
        rig.session.security_verify()
    );
    assert!(call
        .dialog
        .build_bye_for("c1")
        .contains(&format!(":{}", from.port())));
    assert_eq!(
        (call.dialog.remote_target.clone(), call.dialog.to.clone()),
        (remote_target, to)
    );
}

/// specs/166 D14: with two calls up, a Gm switch rewrites both dialogs, so
/// the next BYE of each names the new connection and association.
#[test]
fn a_gm_switch_rewrites_every_calls_dialog() {
    let (mut rig, _kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    rig.st
        .calls
        .push(test_active_call("c2", "our-to-tag-2", CALLER_FROM));
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));
    let (answer, from) = rig.next_register();
    rig.answer(&rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]));

    let security_verify = rig.session.security_verify().map(str::to_string);
    assert!(
        security_verify.is_some(),
        "the rig negotiates an association"
    );
    for call_id in ["c1", "c2"] {
        let call = rig.st.calls.get(call_id).expect("both calls are still up");
        let bye = call.dialog.build_bye_for(call_id);
        assert!(
            bye.contains(&format!(":{};branch=", from.port())),
            "{call_id}: Via sent-by names the new connection: {bye}"
        );
        assert!(
            bye.contains(&format!(
                "Security-Verify: {}",
                security_verify.as_deref().unwrap()
            )),
            "{call_id}: the new association's Security-Verify: {bye}"
        );
    }
}

/// specs/166 (learnings: after a transition, what does the next request of
/// every in-flight kind carry): a hold re-INVITE open across a Gm switch
/// stays open, and the ACK of its 2xx, built from the dialog when sent,
/// names the new connection and association.
#[test]
fn a_gm_switch_during_an_open_hold_reinvite_keeps_its_ack_on_the_new_association() {
    let (mut rig, _kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    let mut call = test_active_call("c1", "our-to-tag", CALLER_FROM);
    call.established_media =
        Some(super::reinvite::tests::live_established(crate::ims::carrier_leg::Relabel::Any).0);
    call.phone_hold.desired = crate::ims::sdp::MediaDirection::SendOnly;
    rig.st.calls.push(call);
    rig.st.drive_holds(&mut rig.session, Instant::now());
    let cseq = rig
        .st
        .calls
        .get("c1")
        .unwrap()
        .phone_hold
        .in_flight
        .as_ref()
        .expect("the hold re-INVITE went out")
        .cseq;
    // It went out on the same connection the refresh uses.
    let invite = rig.received().unwrap();
    assert!(invite.starts_with("INVITE "), "{invite}");

    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));
    let (answer, from) = rig.next_register();
    rig.answer(&rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]));

    let call = rig.st.calls.get("c1").unwrap();
    assert!(
        call.phone_hold.in_flight.is_some(),
        "the switch does not drop the open transaction"
    );
    let ack = call.dialog.build_ack_for("c1", cseq);
    assert!(
        ack.contains(&format!(":{};branch=", from.port())),
        "the ACK's Via names the new connection: {ack}"
    );
    if let Some(verify) = rig.session.security_verify() {
        assert!(ack.contains(&format!("Security-Verify: {verify}")), "{ack}");
    }
}

#[test]
fn the_second_permitted_resynchronisation_can_finish() {
    let (mut rig, _kernel) = Rig::with_sa(
        vec![sync_failure_reply(), sync_failure_reply(), success_reply()],
        Duration::ZERO,
    );
    rig.drive().unwrap();
    let mut request = rig.received().unwrap();
    for _ in 0..2 {
        rig.answer(&rig.challenge(&request));
        let (next, _) = rig.next_register();
        assert!(next.contains("auts=\""));
        request = next;
    }
    rig.answer(&rig.challenge(&request));
    let (answer, _) = rig.next_register();
    assert!(!answer.contains("auts="));
    assert!(!rig.st.force_renewal);
}

#[test]
fn a_connection_that_cannot_be_switched_to_is_closed_not_left_reading() {
    let (mut rig, kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    rig.answer(&rig.challenge(&refresh));
    let (answer, _) = rig.next_register();
    let states = kernel.states().len();
    // The kernel refuses the very next change: activation fails.
    {
        let mut t = kernel.0.lock().unwrap();
        t.calls = 0;
        t.fail_at = Some(0);
    }
    let ok = rig.reply_to(&answer, 200, &[("Contact", &rig.contact(3600))]);
    assert!(rig.answer(&ok));
    kernel.0.lock().unwrap().fail_at = None;
    assert!(rig.st.force_renewal, "a full registration settles it");
    assert!(rig.st.retired_gm.is_empty());
    assert!(
        kernel.states().len() < states,
        "the staged associations are gone"
    );
}

// --- #181: what observability is told about Gm ---------------------------

#[test]
fn a_starting_loop_reports_the_gm_state_it_starts_from() {
    let rig = Rig::new();
    assert_eq!(rig.obs.gm_connection_up(), None, "nothing said yet");

    rig.st.publish_initial_gm_state(&rig.obs);

    assert!(rig.st.gm_conn.is_up());
    assert_eq!(rig.obs.gm_connection_up(), Some(true));
}

/// Runs one refresh to a 200 that keeps our binding.
fn refresh_answered_ok(rig: &mut Rig) {
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    let contact = rig.contact(3000);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));
}

#[test]
fn a_refresh_answered_over_gm_ends_a_reconnect_whose_probe_is_gone() {
    let mut rig = Rig::new();
    // The state a repair leaves when its confirming probe is then dropped:
    // reported down, with nothing left to confirm it.
    rig.st.gm_conn = crate::ims::GmConnectionState::Reconnecting {
        since: SystemTime::now(),
        attempts: 1,
    };
    rig.st.reconnect_attempts = 1;
    rig.obs.set_gm_connection_up(false);
    rig.st.ping.reset();

    refresh_answered_ok(&mut rig);

    assert!(rig.st.gm_conn.is_up());
    assert_eq!(rig.st.reconnect_attempts, 0);
    assert_eq!(rig.obs.gm_connection_up(), Some(true));
}

/// A repair part-way through when the refresh is answered. Left in place, what
/// it still owes would report Gm down again and rebuild the connection the
/// answer has just proved.
fn check_a_refresh_ends_what_a_repair_owes(owe: fn(&mut super::ping::PingState)) {
    let mut rig = Rig::new();
    rig.st.gm_conn = crate::ims::GmConnectionState::Reconnecting {
        since: SystemTime::now(),
        attempts: 1,
    };
    rig.st.reconnect_attempts = 1;
    rig.obs.set_gm_connection_up(false);
    owe(&mut rig.st.ping);
    assert!(rig.st.ping.owes_a_probe());

    refresh_answered_ok(&mut rig);

    assert!(rig.st.gm_conn.is_up());
    assert_eq!(rig.obs.gm_connection_up(), Some(true));
    assert!(!rig.st.ping.owes_a_probe());
}

#[test]
fn a_refresh_answered_over_gm_clears_a_confirming_probe_still_pending() {
    check_a_refresh_ends_what_a_repair_owes(|ping| ping.on_sent(999, Instant::now()));
}

#[test]
fn a_refresh_answered_over_gm_clears_a_repair_retry_still_scheduled() {
    check_a_refresh_ends_what_a_repair_owes(|ping| ping.on_repair_failed(Instant::now()));
}

#[test]
fn a_refresh_does_not_end_a_failure_a_full_registration_still_owes() {
    let mut rig = Rig::new();
    rig.drive().unwrap();
    let request = rig.received().unwrap();
    // An endpoint failure while the refresh is on the wire: the escalation owns
    // the recovery from here, and it re-registers in full.
    rig.st.force_renewal = true;
    rig.st.gm_conn = crate::ims::GmConnectionState::Failed {
        since: SystemTime::now(),
    };
    rig.obs.set_gm_connection_up(false);

    let contact = rig.contact(3000);
    let reply = rig.reply_to(&request, 200, &[("Contact", &contact)]);
    assert!(rig.answer(&reply));

    assert!(!rig.st.gm_conn.is_up());
    assert!(rig.st.force_renewal);
    assert_eq!(rig.obs.gm_connection_up(), Some(false));
}

/// A second call offered while this line's call still rings is declined
/// through the dispatch loop's own busy path: `486` to the carrier, and the
/// decline remembered, so its ACK is recognised rather than logged as
/// matching nothing.
#[test]
fn a_call_declined_busy_from_the_ring_wait_is_the_loops_decline() {
    use super::inbound::RingService;

    let mut rig = Rig::new();
    let raw = "INVITE sip:me@10.0.0.9:5060 SIP/2.0\r\n\
               Via: SIP/2.0/UDP 10.1.1.1:5067;branch=z9hG4bKsecond\r\n\
               From: <sip:+919000000001@ims.example>;tag=b\r\n\
               To: <sip:me@ims.example>\r\n\
               Call-ID: second-call\r\nCSeq: 1 INVITE\r\nContent-Length: 0\r\n\r\n";
    let invite = SipRequest::try_parse(raw.as_bytes()).unwrap().unwrap().0;
    let sink = SipTransport::connect(rig.peer.local_addr().unwrap(), false)
        .unwrap()
        .sink()
        .unwrap();
    {
        let ctx = RefreshCtx {
            status: &rig.status,
            obs: &rig.obs,
            reg_cfg: &rig.cfg,
        };
        let mut ring = registration_refresh::RingLoop::new(&mut rig.st, ctx, &rig.link.inbound);
        ring.decline_busy(&invite, &sink);
    }

    let sent = rig.received().expect("a response to the second INVITE");
    assert!(sent.starts_with("SIP/2.0 486 Busy Here\r\n"), "{sent}");
    let ack = SipRequest::try_parse(
        raw.replacen("INVITE sip", "ACK sip", 1)
            .replace("CSeq: 1 INVITE", "CSeq: 1 ACK")
            .as_bytes(),
    )
    .unwrap()
    .unwrap()
    .0;
    assert_eq!(
        ack_disposition(&ack, &[], &rig.st.recent_declines, Instant::now()),
        AckDisposition::DeclinedCall
    );
}

// --- a card-reader SIM out of reach during a challenged refresh (#233) -------

use crate::ims::registration_auth::gated::{card_after, card_when, Opener};
use crate::ims::registration_auth::scripted::UNREACHABLE;
use crate::ims::registration_auth::CardTiming;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// A card-reader line on a registration with a Gm association, with the
/// shortened card timing and `opener` as its card.
fn reader_rig(opener: Opener) -> (Rig, Kernel, Arc<AtomicUsize>) {
    let (mut rig, kernel) = Rig::with_sa(vec![success_reply()], Duration::ZERO);
    rig.cfg.pcsc_reader = true;
    rig.st.reauth_env.timing = CardTiming::fast();
    let (open, opens) = opener;
    rig.st.reauth_env.open_card = Arc::from(open);
    (rig, kernel, opens)
}

/// Sends the due refresh and has the network challenge it.
fn challenge_the_refresh(rig: &mut Rig) {
    rig.drive().unwrap();
    let refresh = rig.received().expect("the refresh was sent");
    rig.answer(&rig.challenge(&refresh));
}

/// Drives passes until `done` holds, for at most five seconds.
fn drive_until(rig: &mut Rig, what: &str, done: impl Fn(&Rig) -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done(rig) {
        rig.drive().unwrap();
        assert!(Instant::now() < until, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Drives passes for `span`.
fn drive_for(rig: &mut Rig, span: Duration) {
    let until = Instant::now() + span;
    while Instant::now() < until {
        rig.drive().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A card-reader line whose challenge has run out of time to reach the card,
/// now waiting for it.
fn reader_rig_waiting(opener: Opener) -> (Rig, Kernel, Arc<AtomicUsize>) {
    let (mut rig, kernel, opens) = reader_rig(opener);
    challenge_the_refresh(&mut rig);
    drive_until(&mut rig, "waiting for the card", |r| {
        r.st.awaiting_card.is_some()
    });
    (rig, kernel, opens)
}

/// A card that is out of reach until the returned flag is set.
fn card_until_flipped() -> (Opener, Arc<AtomicBool>) {
    let back = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&back);
    (
        card_when(
            move |_| flag.load(Ordering::SeqCst),
            vec![success_reply()],
            Duration::ZERO,
        ),
        back,
    )
}

fn set_expiry(rig: &Rig, at: SystemTime) {
    rig.status.lock().unwrap().expires_at = Some(at);
}

#[test]
fn card_reader_challenge_survives_two_resets() {
    let (mut rig, _kernel, opens) =
        reader_rig(card_after(2, vec![success_reply()], Duration::ZERO));
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    challenge_the_refresh(&mut rig);
    let (answer, _) = rig.next_register();
    assert!(answer.contains("response=\""), "{answer}");
    assert!(
        !answer.contains("last-response"),
        "the answer, not the cached one"
    );
    assert!(!answer.contains("auts="));
    assert!(!rig.st.force_renewal);
    assert!(rig.st.challenged.is_none());
    assert!(rig.st.awaiting_card.is_none());
    assert_eq!(opens.load(Ordering::SeqCst), 3);
    assert!(rig.st.the_call().is_some(), "the call is untouched");
}

#[test]
fn card_reader_reset_mid_aka_is_retried() {
    let (mut rig, _kernel, opens) = reader_rig(card_after(
        0,
        vec![UNREACHABLE.into(), success_reply()],
        Duration::ZERO,
    ));
    challenge_the_refresh(&mut rig);
    let (answer, _) = rig.next_register();
    assert!(answer.contains("response=\"") && !answer.contains("last-response"));
    assert!(!rig.st.force_renewal);
    assert_eq!(opens.load(Ordering::SeqCst), 2);
}

#[test]
fn card_reader_retry_that_finds_the_sqn_moved_resynchronises() {
    let (mut rig, _kernel, _opens) = reader_rig(card_after(
        1,
        vec![sync_failure_reply(), success_reply()],
        Duration::ZERO,
    ));
    challenge_the_refresh(&mut rig);
    let (resync, _) = rig.next_register();
    assert!(resync.contains("auts=\""), "{resync}");
    assert!(!rig.st.force_renewal);
}

#[test]
fn card_reader_card_error_is_not_retried() {
    let (mut rig, _kernel, opens) = reader_rig(card_after(0, vec!["6982".into()], Duration::ZERO));
    challenge_the_refresh(&mut rig);
    drive_until(&mut rig, "a full registration", |r| r.st.force_renewal);
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    assert!(rig.st.awaiting_card.is_none());
    assert!(rig.received().is_none(), "no answer was sent");
}

#[test]
fn card_reader_stuck_card_ends_the_challenge_at_its_deadline_and_blocks_the_next_check() {
    // The SIM takes 1.2 s inside the AKA: longer than the shortened window
    // plus its bound (500 ms).
    let (mut rig, _kernel, opens) = reader_rig(card_after(
        0,
        vec![success_reply()],
        Duration::from_millis(1200),
    ));
    rig.drive().unwrap();
    let refresh = rig.received().unwrap();
    let challenged_at = Instant::now();
    rig.answer(&rig.challenge(&refresh));
    drive_until(&mut rig, "waiting for the card", |r| {
        r.st.awaiting_card.is_some()
    });
    assert!(
        challenged_at.elapsed() < Duration::from_millis(900),
        "given up after {:?}, not at its deadline",
        challenged_at.elapsed()
    );
    assert!(!rig.st.force_renewal, "the registration is kept");
    // The stuck attempt still holds the card. No check starts beside it,
    // although checks are due every 20 to 80 ms.
    while challenged_at.elapsed() < Duration::from_millis(1000) {
        rig.drive().unwrap();
        assert_eq!(
            opens.load(Ordering::SeqCst),
            1,
            "a second worker went to the card"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // Once it returns, a check finds the card and the refresh goes out.
    let (request, _) = rig.next_register();
    assert_eq!(opens.load(Ordering::SeqCst), 2);
    assert!(request.contains("last-response"), "an ordinary refresh");
}

#[test]
fn card_reader_outage_past_the_window_keeps_the_registration() {
    let (mut rig, kernel, _opens) =
        reader_rig_waiting(card_after(usize::MAX, vec![], Duration::ZERO));
    let states = kernel.states();
    let local = rig.session.local_addr;
    let spi = rig.session.gm_state.as_ref().unwrap().theirs.spi_c;
    assert!(!rig.st.force_renewal);
    assert!(rig.st.challenged.is_none());
    assert!(rig.st.registration_refresh.is_none());
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "awaiting-card");
    // The refresh is overdue the whole time, and checks keep failing.
    drive_for(&mut rig, Duration::from_millis(300));
    assert!(rig.received().is_none(), "no REGISTER while waiting");
    assert!(rig.st.awaiting_card.is_some());
    assert!(!rig.st.force_renewal);
    assert_eq!(rig.session.local_addr, local);
    assert_eq!(rig.session.gm_state.as_ref().unwrap().theirs.spi_c, spi);
    assert_eq!(kernel.states(), states);
}

#[test]
fn card_reader_card_back_sends_one_in_place_refresh() {
    let (opener, back) = card_until_flipped();
    let (mut rig, _kernel, _opens) = reader_rig_waiting(opener);
    drive_for(&mut rig, Duration::from_millis(50));
    back.store(true, Ordering::SeqCst);
    let (request, _) = rig.next_register();
    assert!(
        request.contains("last-response"),
        "the cached authorization"
    );
    assert!(!request.contains("auts="));
    assert!(rig.st.awaiting_card.is_none());
    assert!(!rig.st.force_renewal);
    drive_for(&mut rig, Duration::from_millis(200));
    assert!(rig.received().is_none(), "only one refresh");
    let ok = rig.reply_to(&request, 200, &[("Contact", &rig.contact(3600))]);
    assert!(rig.answer(&ok));
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "ok");
}

#[test]
fn card_reader_margin_or_lapse_when_idle_registers_in_full() {
    for (how, at) in [
        ("margin", SystemTime::now() + Duration::from_secs(30)),
        ("lapsed", SystemTime::now() - Duration::from_secs(1)),
    ] {
        let (mut rig, _kernel, _opens) =
            reader_rig_waiting(card_after(usize::MAX, vec![], Duration::ZERO));
        set_expiry(&rig, at);
        rig.drive().unwrap();
        assert!(rig.st.force_renewal, "{how}");
        assert!(rig.st.awaiting_card.is_none(), "{how}");
        rig.drive().unwrap();
        assert!(rig.received().is_none(), "{how}: no REGISTER");
    }
}

#[test]
fn card_reader_margin_during_a_call_keeps_waiting_and_refreshes_in_place() {
    let (opener, back) = card_until_flipped();
    let (mut rig, _kernel, _opens) = reader_rig_waiting(opener);
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    set_expiry(&rig, SystemTime::now() - Duration::from_secs(1));
    drive_for(&mut rig, Duration::from_millis(100));
    assert!(
        !rig.st.force_renewal,
        "a full registration would cut the call"
    );
    assert!(rig.st.awaiting_card.is_some());
    back.store(true, Ordering::SeqCst);
    let (request, _) = rig.next_register();
    assert!(request.contains("last-response"), "an in-place refresh");
    assert!(rig.st.the_call().is_some());
}

/// A path that asks for a full registration, by name.
type Takeover = (&'static str, fn(&mut Rig));

/// Every path that asks for a full registration while a line waits for its
/// SIM, shared by the card-reader and modem-line tests.
fn takeovers() -> [Takeover; 4] {
    [
        ("force_renewal", |r| r.st.force_renewal = true),
        ("refresh_fallback", |r| r.st.refresh_fallback = true),
        ("network deregistration", |r| {
            let _ = r.st.on_network_deregistration(
                Instant::now(),
                false,
                &Deregistration {
                    event: DeregEvent::Unregistered,
                    retry_after: None,
                    scope: crate::ims::session::DeregScope::BindingRemoved,
                },
                Duration::from_secs(60),
            );
        }),
        ("P-CSCF failover", |r| {
            r.pool("127.0.0.2");
            let failure = RegisterFailure {
                error: BridgeError::Ims(
                    "IMS registration refresh timed out waiting for a SIP response (Timer F)"
                        .into(),
                ),
                status: None,
                retry_after: None,
            };
            let addr = r.session.pcscf_addr.ip();
            r.st.on_renewal_failure(addr, &failure, true, SystemTime::now())
                .unwrap();
            assert!(
                r.st.force_renewal,
                "the failover asks for a full registration"
            );
        }),
    ]
}

#[test]
fn card_reader_waiting_ends_on_every_takeover() {
    for (how, take_over) in takeovers() {
        let (mut rig, _kernel, _opens) =
            reader_rig_waiting(card_after(usize::MAX, vec![], Duration::ZERO));
        take_over(&mut rig);
        rig.drive().unwrap();
        assert!(rig.st.awaiting_card.is_none(), "{how}");
        rig.drive().unwrap();
        assert!(rig.received().is_none(), "{how}: no REGISTER");
    }
}

#[test]
fn card_reader_check_card_error_falls_back() {
    let (mut rig, _kernel, _opens) =
        reader_rig_waiting(card_after(usize::MAX, vec![], Duration::ZERO));
    rig.st.reauth_env.open_card = Arc::new(|_| Err(BridgeError::Ims("card answered 6F00".into())));
    drive_until(&mut rig, "a full registration", |r| r.st.force_renewal);
    assert!(rig.st.awaiting_card.is_none());
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "error");
}

// --- a modem line whose modem is out of reach during a challenged refresh ----
// (specs/170: the card-reader behaviour of #233, on a modem line)

use crate::ims::registration_auth::gated::modem_after;

const PORT: &str = "/dev/ttyUSB0";

fn port_missing(_: usize) -> BridgeError {
    BridgeError::PortMissing(format!(
        "failed to open serial {PORT}: No such file or directory"
    ))
}

fn port_out_of_step(_: usize) -> BridgeError {
    BridgeError::PortOutOfStep(format!("{PORT} did not answer its sync within 5000 ms"))
}

/// A held port on the first opening, then a SIM that is not ready yet.
fn busy_then_not_ready(n: usize) -> BridgeError {
    if n == 0 {
        BridgeError::PortBusy(format!(
            "failed to open serial {PORT}: Unable to acquire exclusive lock on serial port"
        ))
    } else {
        BridgeError::SimNotReady("the modem's SIM is not ready: SIM busy".into())
    }
}

/// A modem line on a registration with a Gm association, with the shortened
/// card timing and `opener` as its SIM.
fn modem_rig(opener: Opener) -> (Rig, Kernel, Arc<AtomicUsize>) {
    let (mut rig, kernel, opens) = reader_rig(opener);
    rig.cfg.pcsc_reader = false;
    (rig, kernel, opens)
}

/// A modem line whose challenge ran out of time to reach the SIM, now waiting
/// for the modem.
fn modem_rig_waiting(opener: Opener) -> (Rig, Kernel, Arc<AtomicUsize>) {
    let (mut rig, kernel, opens) = modem_rig(opener);
    challenge_the_refresh(&mut rig);
    drive_until(&mut rig, "waiting for the modem", |r| {
        r.st.awaiting_card.is_some()
    });
    (rig, kernel, opens)
}

/// A modem that is missing until the returned flag is set.
fn modem_until_flipped() -> (Opener, Arc<AtomicBool>) {
    let back = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&back);
    (
        crate::ims::registration_auth::gated::sim_when(
            move |_| flag.load(Ordering::SeqCst),
            port_missing,
            vec![success_reply()],
            Duration::ZERO,
        ),
        back,
    )
}

/// The 2026-12-08 case, short: the modem's node is gone for two attempts.
#[test]
fn modem_line_challenge_survives_a_missing_port() {
    let (mut rig, _kernel, opens) = modem_rig(modem_after(
        2,
        port_missing,
        vec![success_reply()],
        Duration::ZERO,
    ));
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    challenge_the_refresh(&mut rig);
    let (answer, _) = rig.next_register();
    assert!(answer.contains("response=\""), "{answer}");
    assert!(!answer.contains("last-response"), "the answer");
    assert!(!rig.st.force_renewal, "no full registration");
    assert!(rig.st.challenged.is_none());
    assert!(rig.st.awaiting_card.is_none());
    assert_eq!(opens.load(Ordering::SeqCst), 3);
    assert!(rig.st.the_call().is_some(), "the call is untouched");
}

#[test]
fn modem_line_port_out_of_step_is_retried() {
    let (mut rig, _kernel, opens) = modem_rig(modem_after(
        2,
        port_out_of_step,
        vec![success_reply()],
        Duration::ZERO,
    ));
    challenge_the_refresh(&mut rig);
    let (answer, _) = rig.next_register();
    assert!(answer.contains("response=\"") && !answer.contains("last-response"));
    assert!(!rig.st.force_renewal);
    assert_eq!(opens.load(Ordering::SeqCst), 3);
}

#[test]
fn modem_line_busy_port_and_unready_sim_are_retried() {
    let (mut rig, _kernel, opens) = modem_rig(modem_after(
        2,
        busy_then_not_ready,
        vec![success_reply()],
        Duration::ZERO,
    ));
    challenge_the_refresh(&mut rig);
    let (answer, _) = rig.next_register();
    assert!(answer.contains("response=\"") && !answer.contains("last-response"));
    assert!(!rig.st.force_renewal);
    assert_eq!(opens.load(Ordering::SeqCst), 3);
}

#[test]
fn modem_line_retry_that_finds_the_sqn_moved_resynchronises() {
    let (mut rig, _kernel, _opens) = modem_rig(modem_after(
        1,
        port_missing,
        vec![sync_failure_reply(), success_reply()],
        Duration::ZERO,
    ));
    challenge_the_refresh(&mut rig);
    let (resync, _) = rig.next_register();
    assert!(resync.contains("auts=\""), "{resync}");
    assert!(!rig.st.force_renewal);
}

#[test]
fn modem_line_sim_error_is_not_retried() {
    let (mut rig, _kernel, opens) = modem_rig(modem_after(
        0,
        port_missing,
        vec!["6982".into()],
        Duration::ZERO,
    ));
    challenge_the_refresh(&mut rig);
    drive_until(&mut rig, "a full registration", |r| r.st.force_renewal);
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    assert!(rig.st.awaiting_card.is_none());
    assert!(rig.received().is_none(), "no answer was sent");
}

/// `AT+CSIM failed` is the supervisor's SIM-fault signal, not an outage.
#[test]
fn modem_line_csim_failure_is_not_retried() {
    let (mut rig, _kernel, opens) = modem_rig(modem_after(
        usize::MAX,
        |_| BridgeError::Ims("AT+CSIM failed: 0".into()),
        vec![],
        Duration::ZERO,
    ));
    challenge_the_refresh(&mut rig);
    drive_until(&mut rig, "a full registration", |r| r.st.force_renewal);
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    assert!(rig.st.awaiting_card.is_none());
}

/// The 2026-12-08 case as it happened: the modem is out past the window.
#[test]
fn modem_line_outage_past_the_window_keeps_the_registration() {
    let (mut rig, kernel, _opens) = modem_rig_waiting(modem_after(
        usize::MAX,
        port_missing,
        vec![],
        Duration::ZERO,
    ));
    let states = kernel.states();
    let local = rig.session.local_addr;
    let spi = rig.session.gm_state.as_ref().unwrap().theirs.spi_c;
    assert!(!rig.st.force_renewal);
    assert!(rig.st.challenged.is_none());
    assert!(rig.st.registration_refresh.is_none());
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "awaiting-card");
    drive_for(&mut rig, Duration::from_millis(300));
    assert!(rig.received().is_none(), "no REGISTER while waiting");
    assert!(rig.st.awaiting_card.is_some());
    assert!(!rig.st.force_renewal);
    assert_eq!(rig.session.local_addr, local);
    assert_eq!(rig.session.gm_state.as_ref().unwrap().theirs.spi_c, spi);
    assert_eq!(kernel.states(), states);
}

#[test]
fn modem_line_modem_back_sends_one_in_place_refresh() {
    let (opener, back) = modem_until_flipped();
    let (mut rig, _kernel, _opens) = modem_rig_waiting(opener);
    drive_for(&mut rig, Duration::from_millis(50));
    back.store(true, Ordering::SeqCst);
    let (request, _) = rig.next_register();
    assert!(request.contains("last-response"), "an in-place refresh");
    assert!(rig.st.awaiting_card.is_none());
    assert!(!rig.st.force_renewal);
    drive_for(&mut rig, Duration::from_millis(200));
    assert!(rig.received().is_none(), "only one refresh");
    let ok = rig.reply_to(&request, 200, &[("Contact", &rig.contact(3600))]);
    assert!(rig.answer(&ok));
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "ok");
}

#[test]
fn modem_line_margin_or_lapse_when_idle_registers_in_full() {
    for (how, at) in [
        ("margin", SystemTime::now() + Duration::from_secs(30)),
        ("lapsed", SystemTime::now() - Duration::from_secs(1)),
    ] {
        let (mut rig, _kernel, _opens) = modem_rig_waiting(modem_after(
            usize::MAX,
            port_missing,
            vec![],
            Duration::ZERO,
        ));
        set_expiry(&rig, at);
        rig.drive().unwrap();
        assert!(rig.st.force_renewal, "{how}");
        assert!(rig.st.awaiting_card.is_none(), "{how}");
    }
}

#[test]
fn modem_line_margin_during_a_call_keeps_waiting() {
    let (opener, back) = modem_until_flipped();
    let (mut rig, _kernel, _opens) = modem_rig_waiting(opener);
    rig.st
        .calls
        .push(test_active_call("c1", "our-to-tag", CALLER_FROM));
    set_expiry(&rig, SystemTime::now() - Duration::from_secs(1));
    drive_for(&mut rig, Duration::from_millis(100));
    assert!(
        !rig.st.force_renewal,
        "a full registration would cut the call"
    );
    assert!(rig.st.awaiting_card.is_some());
    back.store(true, Ordering::SeqCst);
    let (request, _) = rig.next_register();
    assert!(request.contains("last-response"), "an in-place refresh");
    assert!(rig.st.the_call().is_some());
}

#[test]
fn modem_line_waiting_ends_on_every_takeover() {
    for (how, take_over) in takeovers() {
        let (mut rig, _kernel, _opens) = modem_rig_waiting(modem_after(
            usize::MAX,
            port_missing,
            vec![],
            Duration::ZERO,
        ));
        take_over(&mut rig);
        rig.drive().unwrap();
        assert!(rig.st.awaiting_card.is_none(), "{how}");
        rig.drive().unwrap();
        assert!(rig.received().is_none(), "{how}: no REGISTER");
    }
}

/// The review case (specs/170): the modem comes back near the end of the
/// retry window and its SIM takes longer over AKA than the window's slack
/// leaves. The line waits for that answer and refreshes in place with it.
#[test]
fn modem_line_answer_from_a_modem_back_late_in_the_window_is_used() {
    let start = Instant::now();
    let (mut rig, _kernel, opens) = modem_rig(crate::ims::registration_auth::gated::sim_when(
        move |_| start.elapsed() >= Duration::from_millis(220),
        port_missing,
        vec![success_reply()],
        Duration::from_millis(350),
    ));
    challenge_the_refresh(&mut rig);
    let (answer, _) = rig.next_register();
    assert!(answer.contains("response=\"") && !answer.contains("last-response"));
    assert!(
        rig.st.awaiting_card.is_none(),
        "the answer was not thrown away"
    );
    assert!(!rig.st.force_renewal);
    assert!(opens.load(Ordering::SeqCst) >= 2);
}

/// An attempt stuck inside the modem ends the challenge at its deadline, and
/// the line then waits instead of registering in full.
#[test]
fn modem_line_stuck_attempt_ends_the_challenge_at_its_deadline() {
    let (mut rig, _kernel, opens) = modem_rig(modem_after(
        0,
        port_missing,
        vec![success_reply()],
        Duration::from_millis(1200),
    ));
    challenge_the_refresh(&mut rig);
    drive_until(&mut rig, "waiting for the modem", |r| {
        r.st.awaiting_card.is_some()
    });
    assert!(!rig.st.force_renewal, "the registration is kept");
    assert_eq!(opens.load(Ordering::SeqCst), 1);
}

#[test]
fn modem_line_check_sim_error_falls_back() {
    let (mut rig, _kernel, _opens) = modem_rig_waiting(modem_after(
        usize::MAX,
        port_missing,
        vec![],
        Duration::ZERO,
    ));
    rig.st.reauth_env.open_card = Arc::new(|_| Err(BridgeError::Ims("AT+CSIM failed: 0".into())));
    drive_until(&mut rig, "a full registration", |r| r.st.force_renewal);
    assert!(rig.st.awaiting_card.is_none());
    assert_eq!(rig.st.last_refresh.as_ref().unwrap().1, "error");
}

// --- a full registration while the card reader's SIM is out of reach (#233) --
//
// `on_idle_tick`'s full registration calls the real `attempt_renewal`, which
// needs a SIM CI does not have, so these tests hand `on_full_renewal_failure`
// the failure `attempt_renewal` returns.

fn card_unreachable_failure() -> RegisterFailure {
    RegisterFailure {
        error: crate::ims::registration_auth::scripted::reset_error(),
        status: None,
        retry_after: None,
    }
}

fn forbidden_failure() -> RegisterFailure {
    RegisterFailure {
        error: BridgeError::Ims("renewal REGISTER rejected: 403 Forbidden".into()),
        status: Some(403),
        retry_after: None,
    }
}

#[test]
fn card_reader_unreachable_full_registration_never_spends_the_budget() {
    let mut rig = Rig::new();
    rig.pool("127.0.0.2");
    let target = rig.session.pcscf_addr.ip();
    for n in 1..=2 * MAX_CONSECUTIVE_RENEWAL_FAILURES {
        rig.st
            .on_full_renewal_failure(target, &card_unreachable_failure(), true, true)
            .unwrap_or_else(|e| panic!("failure {n} exited the agent: {e}"));
    }
    assert_eq!(rig.st.consecutive_renewal_failures, 0);
    assert!(rig.st.next_renewal_attempt.is_some());
    assert_eq!(rig.st.backoff, RETRY_MAX_BACKOFF);
    assert!(!rig.st.force_renewal, "no failover");
    assert!(!rig.st.pool.is_marked(target, SystemTime::now()));
    assert_eq!(rig.st.pool.candidates(SystemTime::now()).len(), 2);
}

#[test]
fn card_reader_other_failures_still_count() {
    let mut rig = Rig::new();
    let target = rig.session.pcscf_addr.ip();
    for n in 1..=MAX_CONSECUTIVE_RENEWAL_FAILURES {
        rig.st
            .on_full_renewal_failure(target, &card_unreachable_failure(), true, true)
            .unwrap();
        let result = rig
            .st
            .on_full_renewal_failure(target, &forbidden_failure(), true, true);
        assert_eq!(rig.st.consecutive_renewal_failures, n);
        assert_eq!(
            result.is_err(),
            n == MAX_CONSECUTIVE_RENEWAL_FAILURES,
            "403 number {n}"
        );
    }
}

#[test]
fn modem_line_unreachable_failures_still_count() {
    let mut rig = Rig::new();
    let target = rig.session.pcscf_addr.ip();
    for n in 1..=MAX_CONSECUTIVE_RENEWAL_FAILURES {
        let result =
            rig.st
                .on_full_renewal_failure(target, &card_unreachable_failure(), true, false);
        assert_eq!(
            result.is_err(),
            n == MAX_CONSECUTIVE_RENEWAL_FAILURES,
            "failure {n}"
        );
    }
}

// --- a modem line's port is waited for off the loop (#261 defect 3) -------

/// Polls the gate until it stops waiting, failing past `within`.
fn gate_until_settled(rig: &mut Rig, within: Duration) -> super::PortGate {
    let deadline = Instant::now() + within;
    loop {
        match rig.st.modem_port_gate(&rig.cfg.clone(), Instant::now()) {
            super::PortGate::Waiting => {
                assert!(Instant::now() < deadline, "the port wait never ended");
                std::thread::sleep(Duration::from_millis(10));
            }
            settled => return settled,
        }
    }
}

/// The 2026-12-08 case: the port is held for a while. The loop is not held
/// with it; it hears "waiting" at once and registers once the port is free.
#[test]
fn a_modem_lines_port_is_waited_for_off_the_loop() {
    let mut rig = Rig::new();
    let waits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&waits);
    rig.st.reauth_env.wait_for_port = Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        Ok(())
    });
    let started = Instant::now();
    let first = rig.st.modem_port_gate(&rig.cfg.clone(), Instant::now());
    assert!(matches!(first, super::PortGate::Waiting), "{first:?}");
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "the loop waited for the port: {:?}",
        started.elapsed()
    );
    let settled = gate_until_settled(&mut rig, Duration::from_secs(3));
    assert!(matches!(settled, super::PortGate::Ready), "{settled:?}");
    assert_eq!(
        waits.load(Ordering::SeqCst),
        1,
        "one wait, not one per pass"
    );
    assert!(rig.st.port_wait.is_none());
}

/// A wait that fails is the registration's failure, with the wait's error.
#[test]
fn a_failed_port_wait_is_the_registrations_failure() {
    let mut rig = Rig::new();
    rig.st.reauth_env.wait_for_port = Arc::new(|_| Err(port_missing(0)));
    let settled = gate_until_settled(&mut rig, Duration::from_secs(3));
    let super::PortGate::Failed(e) = settled else {
        panic!("{settled:?}");
    };
    assert!(matches!(e, BridgeError::PortMissing(_)), "{e:?}");
    assert!(rig.st.port_wait.is_none(), "the next attempt starts afresh");
}

/// A wait stuck past its bound is given up on as a port that did not open.
#[test]
fn a_port_wait_past_its_bound_fails_as_a_stalled_open() {
    let mut rig = Rig::new();
    rig.st.reauth_env.wait_for_port = Arc::new(|_| {
        std::thread::sleep(Duration::from_secs(5));
        Ok(())
    });
    let first = rig.st.modem_port_gate(&rig.cfg.clone(), Instant::now());
    assert!(matches!(first, super::PortGate::Waiting), "{first:?}");
    let later = Instant::now() + crate::ims::MODEM_PORT_WAIT_BOUND + Duration::from_secs(1);
    let settled = rig.st.modem_port_gate(&rig.cfg.clone(), later);
    let super::PortGate::Failed(e) = settled else {
        panic!("{settled:?}");
    };
    assert!(e.is_port_open_stalled(), "{e:?}");
}

/// A card-reader line's open does not wait: no port wait is started.
#[test]
fn a_card_reader_line_registers_without_a_port_wait() {
    let mut rig = Rig::new();
    rig.cfg.pcsc_reader = true;
    rig.st.reauth_env.wait_for_port = Arc::new(|_| panic!("a card reader has no port"));
    let gate = rig.st.modem_port_gate(&rig.cfg.clone(), Instant::now());
    assert!(matches!(gate, super::PortGate::Ready), "{gate:?}");
    assert!(rig.st.port_wait.is_none());
}

/// #261 review: a registration that finds its port taken again right after
/// the wait goes back to waiting, once in a row; anything else, and the same
/// thing straight after, fails as usual.
#[test]
fn a_port_taken_again_is_handed_back_to_the_wait_once() {
    let mut rig = Rig::new();
    let busy = || BridgeError::PortBusy("failed to open serial /dev/ttyUSB0: locked".into());
    assert!(rig.st.give_port_back(&busy(), false), "handed back");
    assert!(!rig.st.give_port_back(&busy(), false), "not twice in a row");
    assert!(
        rig.st.give_port_back(&port_missing(0), false),
        "again after a counted one"
    );
    rig.st.on_renewal_success();
    assert!(rig.st.give_port_back(&busy(), false), "a success resets it");
    rig.st.port_given_back = false;
    for (what, e, pcsc_reader) in [
        ("card reader", busy(), true),
        ("stranded", stranded_port(), false),
        ("out of step", port_out_of_step(0), false),
        (
            "rejected",
            BridgeError::Ims("renewal REGISTER rejected: 403".into()),
            false,
        ),
    ] {
        assert!(!rig.st.give_port_back(&e, pcsc_reader), "{what}");
    }
}

/// #261 review: while the port is waited for, the line still reports the
/// registration that is serving its calls, not "renewing".
#[test]
fn a_line_waiting_for_its_port_stays_registered() {
    let mut rig = super::test_rig::Rig::new();
    rig.st.reauth_env.wait_for_port = Arc::new(|_| {
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    });
    rig.with(|st, session, p| {
        {
            let mut status = p.status.lock().unwrap();
            status.state = crate::ims::RegistrationState::Registered;
            status.expires_at = Some(SystemTime::now() + Duration::from_secs(3600));
        }
        assert!(!st.modem_port_ready(session, p).unwrap(), "still waiting");
        let status = p.status.lock().unwrap();
        assert_eq!(status.state, crate::ims::RegistrationState::Registered);
        assert!(status.health_at(SystemTime::now()).registered);
    });
}

/// A failed wait is recorded as the registration's failure, on the budget.
#[test]
fn a_failed_port_wait_is_recorded_as_a_failed_registration() {
    let mut rig = super::test_rig::Rig::new();
    rig.st.reauth_env.wait_for_port = Arc::new(|_| Err(port_missing(0)));
    rig.with(|st, session, p| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while st.consecutive_renewal_failures == 0 {
            assert!(
                Instant::now() < deadline,
                "the failed wait was never recorded"
            );
            assert!(!st.modem_port_ready(session, p).unwrap());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            p.status.lock().unwrap().state,
            crate::ims::RegistrationState::Failed
        );
    });
    assert_eq!(rig.st.consecutive_renewal_failures, 1);
}

/// Starts a port wait that fails, and returns once it has ended.
fn finished_failed_port_wait(st: &mut LoopState, cfg: &ImsRegisterConfig) {
    st.reauth_env.wait_for_port = Arc::new(|_| Err(port_missing(0)));
    let first = st.modem_port_gate(cfg, Instant::now());
    assert!(matches!(first, super::PortGate::Waiting), "{first:?}");
    let done = st.port_wait.as_ref().expect("a wait").finished_flag();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !done.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the port wait never ended");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// #261 review: a wait that ends while a call or a backoff holds the
/// registration says nothing about the port by the time the registration
/// runs. It is dropped, not counted as that registration's failure.
#[test]
fn a_port_wait_that_ends_while_the_registration_is_held_is_dropped() {
    for held_by in ["a call", "a backoff"] {
        let mut rig = super::test_rig::Rig::new();
        if held_by == "a backoff" {
            rig.st.calls = Default::default();
            rig.st.next_renewal_attempt = Some(Instant::now() + Duration::from_secs(60));
        }
        rig.st.force_renewal = true;
        rig.with(|st, session, p| {
            let mut inbound = super::start_inbound(session).unwrap();
            finished_failed_port_wait(st, p.reg_cfg);
            st.on_idle_tick(session, &mut inbound, p).unwrap();
            assert!(st.port_wait.is_none(), "{held_by}: kept a stale result");
            assert_eq!(st.consecutive_renewal_failures, 0, "{held_by}");
        });
    }
}

/// A wait still running when a call holds the registration is kept: it has no
/// result to go stale.
#[test]
fn a_running_port_wait_is_kept_while_a_call_holds_the_registration() {
    let mut rig = super::test_rig::Rig::new();
    rig.st.force_renewal = true;
    rig.st.reauth_env.wait_for_port = Arc::new(|_| {
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    });
    rig.with(|st, session, p| {
        let mut inbound = super::start_inbound(session).unwrap();
        let first = st.modem_port_gate(p.reg_cfg, Instant::now());
        assert!(matches!(first, super::PortGate::Waiting), "{first:?}");
        st.on_idle_tick(session, &mut inbound, p).unwrap();
        assert!(st.port_wait.is_some());
    });
}

#[test]
fn the_port_wait_bound_covers_a_last_attempt_begun_at_the_end_of_the_wait() {
    let attempt =
        crate::modules::at_commander::command_wait(crate::modules::at_commander::DEFAULT_TIMEOUT)
            * 2;
    assert!(crate::ims::MODEM_PORT_WAIT_BOUND >= crate::ims::MODEM_OPEN_MAX_WAIT + attempt);
}

fn stranded_port() -> BridgeError {
    BridgeError::PortStranded(
        "failed to open serial /dev/ttyUSB0: an AT worker of this process is stuck on the port \
         and holds its lock; this line needs to be restarted"
            .into(),
    )
}

/// #261: a modem port held by a stuck worker of this agent ends the agent on
/// the first full registration that meets it, not after the whole budget.
#[test]
fn a_stranded_modem_port_exits_the_agent_at_once() {
    let mut rig = Rig::new();
    let target = rig.session.pcscf_addr.ip();
    let Err(e) = rig.st.on_full_renewal_failure(
        target,
        &RegisterFailure::from(stranded_port()),
        true,
        false,
    ) else {
        panic!("the agent kept running on a port only a restart frees");
    };
    let text = e.to_string();
    assert!(text.contains("stuck on the port"), "{text}");
    assert!(text.contains("exiting so the supervisor"), "{text}");
    assert_eq!(rig.st.consecutive_renewal_failures, 0, "not a budget exit");
    assert!(!rig.st.pool.is_marked(target, SystemTime::now()));
}

/// #261: a refresh whose modem port is stranded does not wait for the modem
/// (waiting cannot free it) and registers in full, which then ends the agent.
#[test]
fn modem_line_stranded_port_is_not_waited_for() {
    let (mut rig, _kernel, opens) = modem_rig(modem_after(
        usize::MAX,
        |_| stranded_port(),
        vec![],
        Duration::ZERO,
    ));
    challenge_the_refresh(&mut rig);
    drive_until(&mut rig, "a full registration", |r| r.st.force_renewal);
    assert!(rig.st.awaiting_card.is_none());
    assert_eq!(opens.load(Ordering::SeqCst), 1, "not retried");
}

#[test]
fn card_reader_success_after_exempt_failures_clears_the_ladder() {
    let mut rig = Rig::new();
    let target = rig.session.pcscf_addr.ip();
    for _ in 0..3 {
        rig.st
            .on_full_renewal_failure(target, &card_unreachable_failure(), true, true)
            .unwrap();
    }
    assert!(rig.st.backoff > RETRY_INITIAL_BACKOFF);
    rig.st.on_renewal_success();
    assert_eq!(rig.st.backoff, RETRY_INITIAL_BACKOFF);
    assert!(rig.st.next_renewal_attempt.is_none());
    assert_eq!(rig.st.consecutive_renewal_failures, 0);
}
