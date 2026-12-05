//! A dispatch loop with one connected call and everything it runs with, for
//! tests that drive it as the real loop would (specs/166).

use super::call::test_active_call;
use super::hold::PhoneHoldState;
use super::reinvite::tests::live_established;
use super::sms_outbound::{Outbox, SharedOutbox};
use super::sms_outbox_record::OutboxRecorder;
use super::{observability, watchdog, DispatchParams, LoopState, ReportAcks};
use crate::control::protocol::AgentKind;
use crate::ims::carrier_leg::{CarrierLeg, Relabel};
use crate::ims::sdp;
use crate::ims::sip_client::{SipResponse, SipTransport};
use crate::observability::reporter::Reporter;
use crate::volte::sms::{Dedupe, Reassembly};
use std::net::{IpAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) const CALLER_FROM: &str = "<sip:+919000000001@ims.example>;tag=caller-tag";
pub(super) const OUR_TAG: &str = "our-to-tag";

/// A loop with one connected call whose relay can follow a re-offer, a
/// session whose transport reaches `carrier`, and the parameters the
/// loop runs with.
pub(super) struct Rig {
    pub(super) st: LoopState,
    pub(super) session: crate::ims::RegisteredSession,
    pub(super) carrier: UdpSocket,
    pub(super) leg: Arc<CarrierLeg>,
    reg_cfg: crate::ims::ImsRegisterConfig,
    status: Arc<Mutex<crate::ims::RegistrationStatus>>,
    dedupe: Arc<Mutex<Dedupe>>,
    reassembly: Arc<Mutex<Reassembly>>,
    outbox: SharedOutbox,
    outbox_record: OutboxRecorder,
    report_acks: ReportAcks,
    obs: observability::AgentObservability,
    progress: Arc<watchdog::Progress>,
    pub(super) propagate_hold: bool,
    pub(super) call_waiting: bool,
    /// Where Agent B's control channel is (`127.0.0.1:9`, nothing, unless a
    /// test listens there).
    pub(super) control_addr: std::net::SocketAddr,
    /// The veth SIP port a new call's listener binds.
    pub(super) veth_sip_port: u16,
    /// The modem attachment probe (`None`: the line has none).
    pub(super) attachment_check: Option<Box<super::call::AttachmentHook>>,
    /// The agent's stop request, as the signal thread would raise it.
    pub(super) stop: super::stop::StopRequest,
}

impl Rig {
    pub(super) fn new() -> Self {
        let carrier = UdpSocket::bind("127.0.0.1:0").unwrap();
        carrier
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let transport = SipTransport::connect(carrier.local_addr().unwrap(), false).unwrap();
        let session =
            crate::ims::test_session_with_sa(Some(transport), carrier.local_addr().unwrap(), None);
        let mut st = LoopState::new();
        let (media, leg) = live_established(Relabel::Any);
        let mut call = test_active_call("c1", OUR_TAG, CALLER_FROM);
        call.established_media = Some(media);
        call.dialog.from = format!("<sip:me@ims.example>;tag={OUR_TAG}");
        st.calls.push(call);
        let obs = observability::AgentObservability::new(
            Reporter::spawn(
                "/nonexistent/ims-hold-test-no-daemon.sock".into(),
                AgentKind::Ims,
                "hold-test".into(),
                Duration::from_secs(3600),
            ),
            "hold-test".into(),
            None,
            "sip:pbx@example.test".into(),
            crate::store::Transport::Vowifi,
        );
        Self {
            st,
            session,
            carrier,
            leg,
            reg_cfg: crate::ims::test_register_config(),
            status: Arc::new(Mutex::new(crate::ims::RegistrationStatus::default())),
            dedupe: Arc::new(Mutex::new(Dedupe::default())),
            reassembly: Arc::new(Mutex::new(Reassembly::default())),
            // No SMS is submitted on this rig, so nothing is ever recorded.
            outbox: Arc::new(Mutex::new(Outbox::new(
                Duration::from_secs(crate::config::DEFAULT_SMS_RP_ACK_TIMEOUT_SEC),
                crate::config::DEFAULT_SMS_OUTBOX_CAPACITY,
            ))),
            outbox_record: OutboxRecorder::from_parts(
                "/nonexistent/ims-hold-test-store.db".into(),
                "hold-test",
                crate::store::Transport::Vowifi,
                crate::store::sms_outbox::Forwarding {
                    forward: false,
                    retry_eligible: false,
                },
                "127.0.0.1:9".parse().unwrap(),
                Duration::from_millis(100),
                None,
            ),
            report_acks: ReportAcks::default(),
            obs,
            progress: Arc::new(watchdog::Progress::new("hold-test")),
            propagate_hold: true,
            call_waiting: false,
            control_addr: "127.0.0.1:9".parse().unwrap(),
            veth_sip_port: {
                let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
                probe.local_addr().unwrap().port()
            },
            attachment_check: None,
            stop: Default::default(),
        }
    }

    /// Runs `f` with the loop, the session and the dispatch parameters.
    pub(super) fn with<R>(
        &mut self,
        f: impl FnOnce(&mut LoopState, &mut crate::ims::RegisteredSession, &DispatchParams) -> R,
    ) -> R {
        let p = DispatchParams {
            reg_cfg: &self.reg_cfg,
            status: &self.status,
            control_addr: self.control_addr,
            veth_local_ip: IpAddr::from([127, 0, 0, 1]),
            wideband: false,
            respond_on_client: false,
            answer_preference: sdp::AnswerPreference::legacy(),
            veth_sip_port: self.veth_sip_port,
            pre_renewal: None,
            attachment_check: self.attachment_check.as_deref(),
            modem_lock: None,
            dedupe: &self.dedupe,
            reassembly: &self.reassembly,
            outbox: &self.outbox,
            outbox_record: &self.outbox_record,
            report_acks: &self.report_acks,
            sms_delivery_report: true,
            sms_report_pcscf_route: true,
            originating_headers: Default::default(),
            respect_caller_privacy: true,
            amr_passthrough: false,
            rtp_reorder_wait: Duration::ZERO,
            gm_options_keepalive: false,
            amr_mode_set: Default::default(),
            pbx_registered: None,
            obs: &self.obs,
            progress: &self.progress,
            reg_rejected_cooldown: Duration::from_secs(300),
            call_waiting: self.call_waiting,
            propagate_hold: self.propagate_hold,
            pcscf_source: None,
            stop: self.stop.clone(),
        };
        f(&mut self.st, &mut self.session, &p)
    }

    pub(super) fn phone_hold(&mut self, direction: &str) {
        self.with(|st, _, p| st.on_phone_hold(p, "c1", direction));
    }

    pub(super) fn drive_at(&mut self, now: Instant) {
        self.with(|st, session, _| st.drive_holds(session, now));
    }

    pub(super) fn drive(&mut self) {
        self.drive_at(Instant::now());
    }

    /// The next request the carrier received, if one came.
    pub(super) fn received(&self) -> Option<String> {
        let mut buf = [0u8; 8192];
        self.carrier
            .recv(&mut buf)
            .ok()
            .map(|n| String::from_utf8_lossy(&buf[..n]).to_string())
    }

    pub(super) fn nothing_received(&self) -> bool {
        self.carrier
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let none = self.received().is_none();
        self.carrier
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        none
    }

    pub(super) fn respond(&mut self, status: u16, cseq: u32, body: Option<&str>) -> bool {
        let mut headers = vec![
            ("Call-ID".to_string(), "c1".to_string()),
            ("CSeq".to_string(), format!("{cseq} INVITE")),
        ];
        if body.is_some() {
            headers.push(("Content-Type".to_string(), "application/sdp".to_string()));
            headers.push((
                "Contact".to_string(),
                "<sip:sbc@198.51.100.48:5060>".to_string(),
            ));
        }
        let resp = SipResponse {
            status,
            reason: "x".into(),
            headers,
            body: body.unwrap_or_default().to_string(),
        };
        self.with(|st, session, p| st.on_hold_response(session, p, &resp))
    }

    pub(super) fn hold(&self) -> &PhoneHoldState {
        &self.st.calls.get("c1").expect("the call is up").phone_hold
    }
}
