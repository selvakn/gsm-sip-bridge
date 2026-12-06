//! Multipart delivery tests through the production IMS MESSAGE handler.

use super::*;
use crate::ims::sip_client::SipTransport;
use crate::store::Transport;
use crate::volte::sms::{Dedupe, Disposition, InboundMessage, MessageRoute, Reassembly};
use std::io::ErrorKind;
use std::net::{TcpListener, UdpSocket};

const SENDER: &str = "+12345";
const DEFAULT_SCTS: [u8; 7] = [0; 7];
const EARLIER_SCTS: [u8; 7] = [0x62, 0x11, 0x51, 0x41, 0x10, 0x00, 0x00];
const LATER_SCTS: [u8; 7] = [0x62, 0x11, 0x51, 0x41, 0x20, 0x00, 0x00];

struct SmsHarness {
    session: crate::ims::RegisteredSession,
    sink: SipSink,
    peer: UdpSocket,
    reports: ReportsInFlight,
    reg_cfg: ImsRegisterConfig,
    status: Arc<Mutex<crate::ims::RegistrationStatus>>,
    dedupe: Arc<Mutex<Dedupe>>,
    reassembly: Arc<Mutex<Reassembly>>,
    outbox: SharedOutbox,
    /// Records sent SMS in a throwaway store and relays their outcomes to
    /// `report_listener`, standing in for Agent B.
    outbox_record: OutboxRecorder,
    report_acks: ReportAcks,
    report_listener: TcpListener,
    store: crate::store::StoreHandle,
    db_path: std::path::PathBuf,
    _dir: tempfile::TempDir,
    obs: observability::AgentObservability,
    progress: Arc<watchdog::Progress>,
}

impl SmsHarness {
    fn new() -> Self {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let transport = SipTransport::connect(peer.local_addr().unwrap(), false).unwrap();
        let sink = transport.sink().unwrap();
        let session =
            crate::ims::test_session_with_sa(Some(transport), peer.local_addr().unwrap(), None);
        let obs = observability::AgentObservability::new(
            Reporter::spawn(
                "/nonexistent/ims-sms-test-no-daemon.sock".into(),
                AgentKind::Ims,
                "sms-test".into(),
                Duration::from_secs(3600),
            ),
            "sms-test".into(),
            None,
            "sip:pbx@example.test".into(),
            Transport::Vowifi,
        );
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("store.db");
        let store = crate::store::StoreHandle::open(&db_path).unwrap();
        let report_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let outbox_record = OutboxRecorder::from_parts(
            db_path.to_string_lossy().into_owned(),
            "sms-test",
            Transport::Vowifi,
            crate::store::sms_outbox::Forwarding {
                forward: true,
                retry_eligible: true,
            },
            report_listener.local_addr().unwrap(),
            Duration::from_secs(2),
            Some(store.sender()),
        );
        let status = Arc::new(Mutex::new(crate::ims::RegistrationStatus::default()));
        let outbox_record = outbox_record.with_line_status(Arc::clone(&status));
        Self {
            session,
            sink,
            peer,
            reports: ReportsInFlight::default(),
            reg_cfg: crate::ims::test_register_config(),
            status,
            dedupe: Arc::new(Mutex::new(Dedupe::default())),
            reassembly: Arc::new(Mutex::new(Reassembly::default())),
            outbox: Arc::new(Mutex::new(Outbox::new(
                Duration::from_secs(crate::config::DEFAULT_SMS_RP_ACK_TIMEOUT_SEC),
                crate::config::DEFAULT_SMS_OUTBOX_CAPACITY,
            ))),
            outbox_record,
            report_acks: ReportAcks::default(),
            report_listener,
            store,
            db_path,
            _dir: dir,
            obs,
            progress: Arc::new(watchdog::Progress::new("sms-test")),
        }
    }

    fn with_dispatch_params(
        &mut self,
        control_addr: SocketAddr,
        operation: impl FnOnce(
            &mut crate::ims::RegisteredSession,
            &DispatchParams,
            &mut ReportsInFlight,
            &SipSink,
        ),
    ) {
        let params = DispatchParams {
            reg_cfg: &self.reg_cfg,
            status: &self.status,
            control_addr,
            veth_local_ip: IpAddr::from([127, 0, 0, 1]),
            wideband: false,
            respond_on_client: false,
            answer_preference: sdp::AnswerPreference::legacy(),
            veth_sip_port: 5060,
            pre_renewal: None,
            attachment_check: None,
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
            call_waiting: false,
            propagate_hold: true,
            pcscf_source: None,
            stop: Default::default(),
        };
        operation(&mut self.session, &params, &mut self.reports, &self.sink);
    }

    fn receive(&mut self, control_addr: SocketAddr, req: &SipRequest) {
        self.with_dispatch_params(control_addr, |session, params, reports, sink| {
            handle_message(session, params, reports, req, sink);
        });
    }

    fn flush_reassembly(&mut self, control_addr: SocketAddr) {
        self.with_dispatch_params(control_addr, |_, params, _, _| {
            flush_expired_reassembly(params);
        });
    }

    fn assert_claim(&self, sequence: u8, total: u8, text: &str, admitted: bool, confirmed: bool) {
        self.assert_timestamped_claim(sequence, total, text, DEFAULT_SCTS, admitted, confirmed);
    }

    fn assert_timestamped_claim(
        &self,
        sequence: u8,
        total: u8,
        text: &str,
        scts: [u8; 7],
        admitted: bool,
        confirmed: bool,
    ) {
        // Independent of the production formatter: assert the original
        // per-segment identity rather than the joined message's text key.
        let key = segment_key(sequence, total, text, scts);
        let dedupe = self.dedupe.lock().unwrap();
        assert_eq!(
            dedupe.contains(&key),
            admitted,
            "claim for {sequence}/{total}"
        );
        assert_eq!(
            dedupe.is_confirmed(&key),
            confirmed,
            "confirmation for {sequence}/{total}"
        );
    }

    fn expect_ack(&self, request: &SipRequest, rp_mr: u8) {
        self.expect_ok(request);
        let mut buf = [0u8; 4096];
        let n = self.peer.recv(&mut buf).expect("expected an RP-ACK report");
        let (report, _) = SipRequest::try_parse(&buf[..n]).unwrap().unwrap();
        assert_rp_ack(&report, request, rp_mr);
    }

    /// The SIP `200 OK` to `request`, and nothing else yet.
    fn expect_ok(&self, request: &SipRequest) {
        let mut buf = [0u8; 4096];
        let n = self.peer.recv(&mut buf).expect("expected SIP 200 OK");
        let Some(SipMessage::Response(response)) =
            crate::ims::sip_client::parse_datagram(std::str::from_utf8(&buf[..n]).unwrap())
                .unwrap()
        else {
            panic!("expected a SIP response");
        };
        assert_eq!(response.status, 200);
        assert_eq!(response.header("Call-ID"), request.header("Call-ID"));
    }

    /// Runs the dispatch loop's RP-ACK step ([`send_recorded_report_acks`])
    /// until it sends one, for at most `within`; the RP-ACK it sent, if any.
    fn rp_ack_sent_within(&mut self, within: Duration) -> Option<SipRequest> {
        let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let deadline = Instant::now() + within;
        loop {
            self.with_dispatch_params(control_addr, |session, params, reports, _| {
                send_recorded_report_acks(session, params, reports);
            });
            self.peer.set_nonblocking(true).unwrap();
            let mut buf = [0u8; 4096];
            let received = self.peer.recv(&mut buf);
            self.peer.set_nonblocking(false).unwrap();
            if let Ok(n) = received {
                return Some(SipRequest::try_parse(&buf[..n]).unwrap().unwrap().0);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn expect_no_ack(&self) {
        self.peer.set_nonblocking(true).unwrap();
        let result = self.peer.recv(&mut [0u8; 4096]);
        self.peer.set_nonblocking(false).unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}

/// `report` is the RP-ACK owed for `request`, whose RP-MR is `rp_mr`: a
/// `MESSAGE` naming the request's `Call-ID` in `In-Reply-To`.
fn assert_rp_ack(report: &SipRequest, request: &SipRequest, rp_mr: u8) {
    assert_eq!(report.method, "MESSAGE");
    assert_eq!(report.header("In-Reply-To"), request.header("Call-ID"));
    assert_eq!(report.body_bytes, [0x02, rp_mr, 0x41, 0x02, 0x00, 0x00]);
}

fn control_listener() -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn assert_no_control_message(listener: &TcpListener) {
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

fn expect_control_sms(listener: &TcpListener, expected_body: &str) {
    take_control_sms(listener, expected_body);
    assert_no_control_message(listener);
}

fn take_control_sms(listener: &TcpListener, expected_body: &str) {
    let (stream, _) = listener.accept().expect("expected a control-channel relay");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let msg = read_msg(&mut BufReader::new(stream)).unwrap();
    match msg {
        ControlMessage::SmsReceived { sender, body, .. } => {
            assert_eq!(sender, SENDER);
            assert_eq!(body, expected_body);
        }
        other => panic!("expected an SMS relay, got {other:?}"),
    }
}

fn multipart_request(reference: u8, sequence: u8, total: u8, text: &str) -> SipRequest {
    multipart_request_with_scts(reference, sequence, total, text, DEFAULT_SCTS)
}

fn multipart_request_with_scts(
    reference: u8,
    sequence: u8,
    total: u8,
    text: &str,
    scts: [u8; 7],
) -> SipRequest {
    // UCS-2 avoids a test-only GSM7 encoder and preserves whitespace and
    // non-ASCII text in the original segment keys.
    let mut user_data = vec![0x05, 0x00, 0x03, reference, total, sequence];
    for code_unit in text.encode_utf16() {
        user_data.extend_from_slice(&code_unit.to_be_bytes());
    }
    // SMS-DELIVER, UDHI set; TP-OA +12345; PID 0; DCS UCS-2.
    let mut tpdu = vec![0x40, 5, 0x91, 0x21, 0x43, 0xf5, 0x00, 0x08];
    tpdu.extend_from_slice(&scts);
    tpdu.push(u8::try_from(user_data.len()).unwrap());
    tpdu.extend_from_slice(&user_data);
    let mut rp = vec![0x01, sequence, 0, 0];
    rp.push(u8::try_from(tpdu.len()).unwrap());
    rp.extend_from_slice(&tpdu);
    let timestamp: String = scts.iter().map(|byte| format!("{byte:02x}")).collect();

    let mut raw = format!(
        "MESSAGE sip:subscriber@example.test SIP/2.0\r\n\
         Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bKsms-{reference}-{sequence}-{timestamp}\r\n\
         From: <sip:gateway@example.test>;tag=gateway\r\n\
         To: <sip:subscriber@example.test>\r\n\
         P-Asserted-Identity: <sip:gateway@example.test>\r\n\
         Call-ID: sms-{reference}-{sequence}-{timestamp}@example.test\r\n\
         CSeq: 1 MESSAGE\r\n\
         Content-Type: application/vnd.3gpp.sms\r\n\
         Content-Length: {}\r\n\r\n",
        rp.len()
    )
    .into_bytes();
    raw.extend_from_slice(&rp);
    SipRequest::try_parse(&raw).unwrap().unwrap().0
}

fn segment_key(sequence: u8, total: u8, text: &str, scts: [u8; 7]) -> String {
    let timestamp: String = scts.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{timestamp}\u{1}{SENDER}\u{1}[{sequence}/{total}] {text}")
}

#[test]
fn sms_handler_confirms_all_parts_only_after_the_joined_relay_succeeds() {
    for arrival_order in [
        &[1u8, 2][..],
        &[3u8, 1, 2][..],
        &[1u8, 2, 3, 4, 5, 6, 7, 8][..],
        &[8u8, 1, 7, 2, 6, 3, 5, 4][..],
    ] {
        let mut h = SmsHarness::new();
        let listener = control_listener();
        let control_addr = listener.local_addr().unwrap();
        let total = u8::try_from(arrival_order.len()).unwrap();
        let texts = [
            " first\n", "世界\t", " third ", "fourth ", "fifth ", "sixth ", "seventh ", " last ",
        ];
        let requests: Vec<_> = (1..=total)
            .map(|sequence| multipart_request(9, sequence, total, texts[usize::from(sequence - 1)]))
            .collect();
        h.dedupe.lock().unwrap().admit("unrelated-pending-claim");

        for (arrival, sequence) in arrival_order.iter().copied().enumerate() {
            let request = &requests[usize::from(sequence - 1)];
            h.receive(control_addr, request);
            // Even a Pending segment gets both network acknowledgments.
            h.expect_ack(request, sequence);
            if arrival + 1 < arrival_order.len() {
                for previous in &arrival_order[..=arrival] {
                    h.assert_claim(
                        *previous,
                        total,
                        texts[usize::from(*previous - 1)],
                        true,
                        false,
                    );
                }
                assert_no_control_message(&listener);
            }
        }

        expect_control_sms(&listener, &texts[..usize::from(total)].concat());
        for sequence in 1..=total {
            let text = texts[usize::from(sequence - 1)];
            h.assert_claim(sequence, total, text, true, true);
            let modem_copy = InboundMessage {
                route: MessageRoute::ThroughModem,
                sender: SENDER.into(),
                body: format!("[{sequence}/{total}] {text}"),
                modem_index: Some(u32::from(sequence)),
                scts: Some(DEFAULT_SCTS),
            };
            let mut dedupe = h.dedupe.lock().unwrap();
            assert_eq!(
                crate::volte::sms::decide(&mut dedupe, &modem_copy),
                Disposition::AcknowledgeOnly
            );
            assert!(dedupe.is_confirmed(&modem_copy.dedupe_key()));
        }
        let dedupe = h.dedupe.lock().unwrap();
        assert!(dedupe.contains("unrelated-pending-claim"));
        assert!(!dedupe.is_confirmed("unrelated-pending-claim"));
        drop(dedupe);

        // Removal of the completed buffer prevents a later expiry from
        // emitting already-relayed fragments.
        let mut reassembly = h.reassembly.lock().unwrap();
        reassembly.expire_due(Instant::now() + crate::volte::sms::REASSEMBLY_TIMEOUT);
        assert!(reassembly.ready_for_delivery().is_empty());
        drop(reassembly);

        // Retrying an earlier arrival must still receive its RP-ACK, and
        // must not produce another joined message or individual fragment.
        let first = arrival_order[0];
        let request = &requests[usize::from(first - 1)];
        h.receive(control_addr, request);
        h.expect_ack(request, first);
        assert_no_control_message(&listener);
        h.expect_no_ack();
    }
}

#[test]
fn sms_handler_preserves_all_parts_until_a_failed_complete_relay_is_retried() {
    let mut h = SmsHarness::new();
    let listener = control_listener();
    let control_addr = listener.local_addr().unwrap();
    let first = multipart_request_with_scts(10, 1, 2, "first ", EARLIER_SCTS);
    let second = multipart_request_with_scts(10, 2, 2, "second", LATER_SCTS);
    let other_timestamp_key = segment_key(1, 2, "first ", LATER_SCTS);
    h.dedupe.lock().unwrap().admit(&other_timestamp_key);

    h.receive(control_addr, &first);
    h.expect_ack(&first, 1);
    h.assert_timestamped_claim(1, 2, "first ", EARLIER_SCTS, true, false);
    assert_no_control_message(&listener);

    // Port zero cannot host a listening TCP service. The real handler's
    // connect failure must release only the completing part's claim.
    h.receive("127.0.0.1:0".parse().unwrap(), &second);
    h.assert_timestamped_claim(1, 2, "first ", EARLIER_SCTS, true, false);
    h.assert_timestamped_claim(2, 2, "second", LATER_SCTS, false, false);
    assert_no_control_message(&listener);
    h.expect_no_ack();

    // Only part 2 is resent: completion proves part 1 survived the failed
    // relay, and success must finally confirm both original identities.
    h.receive(control_addr, &second);
    h.expect_ack(&second, 2);
    expect_control_sms(&listener, "first second");
    h.assert_timestamped_claim(1, 2, "first ", EARLIER_SCTS, true, true);
    h.assert_timestamped_claim(2, 2, "second", LATER_SCTS, true, true);
    assert!(!h.dedupe.lock().unwrap().is_confirmed(&other_timestamp_key));
}

#[test]
fn sms_handler_completion_preserves_another_pending_assembly_from_the_same_sender() {
    let mut h = SmsHarness::new();
    let listener = control_listener();
    let control_addr = listener.local_addr().unwrap();
    let first = multipart_request(12, 1, 2, "first ");
    let second = multipart_request(12, 2, 2, "second");
    let other_first = multipart_request(13, 1, 2, "other ");
    let other_second = multipart_request(13, 2, 2, "message");

    for request in [&first, &other_first] {
        h.receive(control_addr, request);
        h.expect_ack(request, 1);
    }
    assert_no_control_message(&listener);

    h.receive(control_addr, &second);
    h.expect_ack(&second, 2);
    expect_control_sms(&listener, "first second");
    h.assert_claim(1, 2, "first ", true, true);
    h.assert_claim(2, 2, "second", true, true);
    h.assert_claim(1, 2, "other ", true, false);

    h.receive(control_addr, &other_second);
    h.expect_ack(&other_second, 2);
    expect_control_sms(&listener, "other message");
    h.assert_claim(1, 2, "other ", true, true);
    h.assert_claim(2, 2, "message", true, true);
}

#[test]
fn sms_handler_does_not_reinsert_evicted_constituent_claims_when_confirming_completion() {
    let mut h = SmsHarness::new();
    h.dedupe = Arc::new(Mutex::new(Dedupe::new(2)));
    let listener = control_listener();
    let control_addr = listener.local_addr().unwrap();
    let first = multipart_request(11, 1, 2, "first ");
    let second = multipart_request(11, 2, 2, "second");

    h.receive(control_addr, &first);
    h.expect_ack(&first, 1);
    {
        let mut dedupe = h.dedupe.lock().unwrap();
        dedupe.admit("eviction-filler");
        dedupe.admit("unrelated-pending-claim");
    }
    h.assert_claim(1, 2, "first ", false, false);

    h.receive(control_addr, &second);
    h.expect_ack(&second, 2);
    expect_control_sms(&listener, "first second");
    h.assert_claim(1, 2, "first ", false, false);
    h.assert_claim(2, 2, "second", true, true);
    let dedupe = h.dedupe.lock().unwrap();
    assert_eq!(dedupe.len(), 2);
    assert!(dedupe.contains("unrelated-pending-claim"));
    assert!(!dedupe.is_confirmed("unrelated-pending-claim"));
}

#[test]
fn sms_handler_delivers_identical_multipart_text_again_with_new_scts_and_reused_reference() {
    let mut h = SmsHarness::new();
    let listener = control_listener();
    let control_addr = listener.local_addr().unwrap();
    let texts = ["same ", "multipart ", "text"];

    for timestamp in [EARLIER_SCTS, LATER_SCTS] {
        let requests: Vec<_> = (1..=3u8)
            .map(|sequence| {
                multipart_request_with_scts(
                    20,
                    sequence,
                    3,
                    texts[usize::from(sequence - 1)],
                    timestamp,
                )
            })
            .collect();
        for (index, request) in requests.iter().enumerate() {
            let sequence = u8::try_from(index + 1).unwrap();
            h.receive(control_addr, request);
            h.expect_ack(request, sequence);
            if sequence < 3 {
                h.assert_timestamped_claim(sequence, 3, texts[index], timestamp, true, false);
                assert_no_control_message(&listener);
            }
        }
        expect_control_sms(&listener, "same multipart text");
        for (index, request) in requests.iter().enumerate() {
            let sequence = u8::try_from(index + 1).unwrap();
            h.assert_timestamped_claim(sequence, 3, texts[index], timestamp, true, true);
            // Keeping TP-SCTS unchanged identifies a redelivery, even after
            // the completed assembly has been removed.
            h.receive(control_addr, request);
            h.expect_ack(request, sequence);
            assert_no_control_message(&listener);
        }
    }
    // The second delivery must not overwrite or forget the first one's
    // confirmations merely because sender, text and concat reference match.
    for (index, text) in texts.iter().enumerate() {
        let sequence = u8::try_from(index + 1).unwrap();
        for timestamp in [EARLIER_SCTS, LATER_SCTS] {
            h.assert_timestamped_claim(sequence, 3, text, timestamp, true, true);
        }
    }
}

#[test]
fn sms_handler_assembles_new_parts_despite_old_modem_claims_for_identical_text() {
    let mut h = SmsHarness::new();
    let listener = control_listener();
    let control_addr = listener.local_addr().unwrap();
    let texts = ["first ", "second ", "third"];
    let mut second_timestamp = LATER_SCTS;
    second_timestamp[5] = 0x10;
    let mut third_timestamp = LATER_SCTS;
    third_timestamp[5] = 0x20;
    let timestamps = [LATER_SCTS, second_timestamp, third_timestamp];

    // Model the historical failure: parts 1 and 2 of an older SMS were
    // already delivered through the modem before an identical new SMS.
    for sequence in 1..=2u8 {
        let old_copy = InboundMessage {
            route: MessageRoute::ThroughModem,
            sender: SENDER.into(),
            body: format!("[{sequence}/3] {}", texts[usize::from(sequence - 1)]),
            modem_index: Some(u32::from(sequence)),
            scts: Some(EARLIER_SCTS),
        };
        let mut dedupe = h.dedupe.lock().unwrap();
        assert_eq!(
            crate::volte::sms::decide(&mut dedupe, &old_copy),
            Disposition::Handle
        );
        dedupe.confirm(&old_copy.dedupe_key());
    }

    // Different TP-SCTS values on this message's individual segments must
    // distinguish deliveries without becoming the reassembly group key.
    for (arrival, sequence) in [3u8, 1, 2].into_iter().enumerate() {
        let index = usize::from(sequence - 1);
        let request = multipart_request_with_scts(21, sequence, 3, texts[index], timestamps[index]);
        h.receive(control_addr, &request);
        h.expect_ack(&request, sequence);
        if arrival < 2 {
            h.assert_timestamped_claim(sequence, 3, texts[index], timestamps[index], true, false);
            assert_no_control_message(&listener);
        }
    }
    expect_control_sms(&listener, "first second third");
    for (index, text) in texts.iter().enumerate() {
        let sequence = u8::try_from(index + 1).unwrap();
        h.assert_timestamped_claim(sequence, 3, text, timestamps[index], true, true);
        if sequence < 3 {
            h.assert_timestamped_claim(sequence, 3, text, EARLIER_SCTS, true, true);
        }
    }
}

#[test]
fn sms_handler_expiry_flush_retries_and_confirms_the_original_timestamped_keys() {
    let mut h = SmsHarness::new();
    let listener = control_listener();
    let control_addr = listener.local_addr().unwrap();
    let first = multipart_request_with_scts(22, 1, 3, "first ", EARLIER_SCTS);
    let second = multipart_request_with_scts(22, 2, 3, "second", LATER_SCTS);
    let shadow_keys = [
        segment_key(1, 3, "first ", LATER_SCTS),
        segment_key(2, 3, "second", EARLIER_SCTS),
    ];
    for key in &shadow_keys {
        h.dedupe.lock().unwrap().admit(key);
    }

    for (request, sequence) in [(&first, 1), (&second, 2)] {
        h.receive(control_addr, request);
        h.expect_ack(request, sequence);
    }
    assert_no_control_message(&listener);
    h.reassembly
        .lock()
        .unwrap()
        .expire_due(Instant::now() + crate::volte::sms::REASSEMBLY_TIMEOUT);
    assert_eq!(h.reassembly.lock().unwrap().ready_for_delivery().len(), 2);

    // A failed expiry flush must keep both original identities queued.
    h.flush_reassembly("127.0.0.1:0".parse().unwrap());
    assert_eq!(h.reassembly.lock().unwrap().ready_for_delivery().len(), 2);
    h.assert_timestamped_claim(1, 3, "first ", EARLIER_SCTS, true, false);
    h.assert_timestamped_claim(2, 3, "second", LATER_SCTS, true, false);
    assert_no_control_message(&listener);

    h.flush_reassembly(control_addr);
    take_control_sms(&listener, "[1/3] first ");
    take_control_sms(&listener, "[2/3] second");
    assert_no_control_message(&listener);
    h.assert_timestamped_claim(1, 3, "first ", EARLIER_SCTS, true, true);
    h.assert_timestamped_claim(2, 3, "second", LATER_SCTS, true, true);
    assert!(h.reassembly.lock().unwrap().ready_for_delivery().is_empty());
    for key in &shadow_keys {
        let dedupe = h.dedupe.lock().unwrap();
        assert!(dedupe.contains(key));
        assert!(!dedupe.is_confirmed(key));
    }
    // Already-acknowledged expiry parts need no new network acknowledgment,
    // and a later flush must not repeat their control-channel relays.
    h.expect_no_ack();
    h.flush_reassembly(control_addr);
    assert_no_control_message(&listener);
}

/// The network's RP-ACK (TS 24.341 §5.3.1.3) for the submission whose RP-MR
/// is `rp_mr`: a `MESSAGE` of its own from the service centre.
fn rp_answer_request(rp: &[u8]) -> SipRequest {
    rp_request_with_call_id(rp, "rp-answer@example.test")
}

/// A `MESSAGE` from the service centre carrying the RP message `rp`, with
/// its own `Call-ID`.
fn rp_request_with_call_id(rp: &[u8], call_id: &str) -> SipRequest {
    let mut raw = format!(
        "MESSAGE sip:subscriber@example.test SIP/2.0\r\n\
         Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bKrpack\r\n\
         From: <sip:smsc@example.test>;tag=smsc\r\n\
         To: <sip:subscriber@example.test>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 MESSAGE\r\n\
         Content-Type: application/vnd.3gpp.sms\r\n\
         Content-Length: {}\r\n\r\n",
        rp.len()
    )
    .into_bytes();
    raw.extend_from_slice(rp);
    SipRequest::try_parse(&raw).unwrap().unwrap().0
}

/// An RP-DATA (network to MS) with RP-MR `rp_mr` carrying an
/// SMS-STATUS-REPORT on the part numbered `tp_mr` sent to `+919000000001`,
/// with TP-ST `tp_status`. Its TP-SCTS and TP-DT are now, as a service
/// centre writes them for a part just sent: a report from long before the
/// part's first send is not about it (`store::sms_delivery`).
fn status_report_rp_data(rp_mr: u8, tp_mr: u8, tp_status: u8) -> Vec<u8> {
    let mut report = vec![0x06, tp_mr, 0x0C, 0x91];
    report.extend(crate::ims::sms_codec::encode_semi_octets("919000000001"));
    let now = scts_now();
    report.extend(now);
    report.extend(now);
    report.push(tp_status);
    let mut rp_data = vec![0x01, rp_mr, 0x00, 0x00, u8::try_from(report.len()).unwrap()];
    rp_data.extend(report);
    rp_data
}

/// The current UTC time as a TP-SCTS (TS 23.040 §9.2.3.11): swapped BCD
/// year to second, then a zero time zone.
fn scts_now() -> [u8; 7] {
    let t = jiff::tz::Offset::UTC.to_datetime(jiff::Timestamp::now());
    let bcd = |v: i64| -> u8 {
        let v = u8::try_from(v).unwrap();
        ((v % 10) << 4) | (v / 10)
    };
    [
        bcd(i64::from(t.year()) % 100),
        bcd(i64::from(t.month())),
        bcd(i64::from(t.day())),
        bcd(i64::from(t.hour())),
        bcd(i64::from(t.minute())),
        bcd(i64::from(t.second())),
        0x00,
    ]
}

/// Sends a one-part SMS to `+919000000001` asking for a delivery report, has
/// the service centre take it (its RP-ACK), and waits until the store has the
/// message `sent` with its part taken. Returns the message's id and its
/// part's TP-MR.
fn send_part_awaiting_report(h: &mut SmsHarness) -> (i64, u8) {
    let smsc = h.session.smsc().cloned().unwrap();
    {
        let mut outbox = h.outbox.lock().unwrap();
        outbox.set_smsc(Some(&smsc));
        outbox.set_status_reports(true);
    }
    let accepted = accept_sms(&h.outbox, &h.outbox_record, "+919000000001", "Hello").unwrap();
    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    h.with_dispatch_params(control_addr, |session, params, _, _| {
        drive_outbox(session, params);
    });
    let mut buf = [0u8; 4096];
    let n = h
        .peer
        .recv(&mut buf)
        .expect("expected the SMS-SUBMIT MESSAGE");
    let (submit, _) = SipRequest::try_parse(&buf[..n]).unwrap().unwrap();
    let rp = &submit.body_bytes;
    let rp_mr = rp[1];
    let tpdu = &rp[4 + usize::from(rp[3]) + 1..];
    assert_eq!(tpdu[0] & 0x20, 0x20, "TP-SRR set");
    let tp_mr = tpdu[1];

    h.receive(control_addr, &rp_answer_request(&[0x03, rp_mr]));
    h.peer
        .recv(&mut buf)
        .expect("expected 200 OK to the RP-ACK");
    let taken = |h: &SmsHarness| -> bool {
        let conn = rusqlite::Connection::open(&h.db_path).unwrap();
        conn.query_row(
            "SELECT o.send_status = 'sent' AND p.accepted_at IS NOT NULL \
             FROM sms_outbox o JOIN sms_outbox_parts p ON p.outbox_id = o.id \
             WHERE o.id = ?1",
            [accepted.id],
            |r| r.get(0),
        )
        .unwrap_or(false)
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !taken(h) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(taken(h), "the message is sent and its part taken");
    (accepted.id, tp_mr)
}

/// End to end through the production handlers: a submission is stored as one
/// `sms_outbox` row whose `id` the listener answers with, it goes out as a
/// `MESSAGE` to the service centre carrying an RP-DATA, the `202` keeps it
/// held, and only the RP-ACK the service centre sends back removes it — which
/// records the confirmed part and the outcome on the row and hands the outcome
/// to Agent B.
#[test]
fn a_submitted_sms_is_sent_to_the_smsc_and_released_only_by_its_rp_ack() {
    let mut h = SmsHarness::new();
    let smsc = h
        .session
        .smsc()
        .cloned()
        .expect("the test session has an SMSC");
    h.outbox.lock().unwrap().set_smsc(Some(&smsc));
    let accepted = accept_sms(&h.outbox, &h.outbox_record, "+919000000001", "Hello").unwrap();
    assert_eq!(accepted.parts, 1);
    let row = |h: &SmsHarness| -> (String, u32, u32, String) {
        let conn = rusqlite::Connection::open(&h.db_path).unwrap();
        conn.query_row(
            "SELECT send_status, parts_sent, parts_total, body FROM sms_outbox WHERE id = ?1",
            [accepted.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    };
    assert_eq!(
        row(&h),
        ("queued".to_string(), 0, 1, "Hello".to_string()),
        "the row exists before the answer, with the id the answer carries"
    );
    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    h.with_dispatch_params(control_addr, |session, params, _, _| {
        drive_outbox(session, params);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while row(&h).0 == "queued" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(row(&h).0, "sending", "its part has gone out");

    let mut buf = [0u8; 4096];
    let n = h
        .peer
        .recv(&mut buf)
        .expect("expected the SMS-SUBMIT MESSAGE");
    let (submit, _) = SipRequest::try_parse(&buf[..n]).unwrap().unwrap();
    assert_eq!(submit.method, "MESSAGE");
    assert_eq!(submit.header("To"), Some("<tel:+919000000009>"));
    assert_eq!(submit.header("Request-Disposition"), Some("no-fork"));
    assert_eq!(submit.header("P-Access-Network-Info"), Some("3GPP-WLAN"));
    assert_eq!(
        submit.header("Content-Type"),
        Some("application/vnd.3gpp.sms")
    );
    let rp = &submit.body_bytes;
    assert_eq!(rp[0], 0x00, "RP-DATA, MS to network");
    let rp_mr = rp[1];

    // The SIP answer alone does not confirm the message.
    let call_id = submit.header("Call-ID").unwrap().to_string();
    assert!(h
        .outbox
        .lock()
        .unwrap()
        .on_sip_response(&call_id, 202, "Accepted", Instant::now()));
    assert_eq!(h.outbox.lock().unwrap().len(), 1);

    // The service centre's RP-ACK does, and is answered 200 OK.
    let ack = rp_answer_request(&[0x03, rp_mr]);
    h.receive(control_addr, &ack);
    let n = h
        .peer
        .recv(&mut buf)
        .expect("expected 200 OK to the RP-ACK");
    let Some(SipMessage::Response(response)) =
        crate::ims::sip_client::parse_datagram(std::str::from_utf8(&buf[..n]).unwrap()).unwrap()
    else {
        panic!("expected a SIP response");
    };
    assert_eq!(response.status, 200);
    assert_eq!(h.outbox.lock().unwrap().len(), 0);
    // An RP-ACK is never relayed, and owes no delivery report of its own.
    h.expect_no_ack();

    // The outcome reaches Agent B whole, without waiting on the store.
    h.report_listener
        .set_nonblocking(false)
        .expect("blocking accept");
    let (stream, _) = h.report_listener.accept().expect("the outcome relay");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let ControlMessage::SmsSendReport { report } = read_msg(&mut BufReader::new(stream)).unwrap()
    else {
        panic!("expected SmsSendReport");
    };
    assert_eq!(report.id, accepted.id);
    assert_eq!(report.status, crate::store::sms_outbox::SendStatus::Sent);
    assert_eq!((report.parts_sent, report.parts_total), (1, 1));
    assert_eq!(report.destination, "+919000000001");
    assert_eq!(report.module_id, "sms-test");

    // And the row says so once the writer has caught up.
    let deadline = Instant::now() + Duration::from_secs(5);
    while row(&h).0 == "sending" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(row(&h), ("sent".to_string(), 1, 1, "Hello".to_string()));
    let _ = &h.store;
}

/// The review finding: the service centre's RP-ACK that reaches a ring wait
/// is handled there by the loop's own `MESSAGE` handler (`RingLoop::serve`),
/// so the part is confirmed and answered `200 OK` rather than lost and later
/// sent again.
#[test]
fn an_rp_ack_that_reaches_a_ring_wait_confirms_the_part() {
    let mut h = SmsHarness::new();
    let smsc = h.session.smsc().cloned().unwrap();
    h.outbox.lock().unwrap().set_smsc(Some(&smsc));
    accept_sms(&h.outbox, &h.outbox_record, "+919000000001", "Hello").unwrap();
    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    h.with_dispatch_params(control_addr, |session, params, _, _| {
        drive_outbox(session, params);
    });
    let mut buf = [0u8; 4096];
    let n = h
        .peer
        .recv(&mut buf)
        .expect("expected the SMS-SUBMIT MESSAGE");
    let (submit, _) = SipRequest::try_parse(&buf[..n]).unwrap().unwrap();
    let rp_mr = submit.body_bytes[1];

    let ack = rp_answer_request(&[0x03, rp_mr]);
    let mut state = LoopState::new();
    let inbound = Inbound::detached();
    h.with_dispatch_params(control_addr, |session, params, _, sink| {
        let mut ring = registration_refresh::RingLoop::with_params(&mut state, params, &inbound);
        inbound::RingService::serve(&mut ring, session, &ack, sink);
    });
    h.expect_ok(&ack);
    assert_eq!(h.outbox.lock().unwrap().len(), 0, "the part is confirmed");
}

/// A report the store records while a call rings is not left waiting for the
/// ring to end: each poll of the ring wait sends the RP-ACKs owed.
#[test]
fn a_ring_wait_sends_the_rp_acks_owed_for_recorded_reports() {
    let mut h = SmsHarness::new();
    let report = rp_request_with_call_id(&[0x01, 0x44], "status-report@example.test");
    h.report_acks
        .tx
        .send(crate::store::sms_delivery::ReportAck {
            rp_mr: 0x44,
            ipsmgw: "sip:ipsmgw@ims.example".into(),
            in_reply_to: Some("status-report@example.test".into()),
        })
        .unwrap();
    let mut state = LoopState::new();
    let inbound = Inbound::detached();
    h.with_dispatch_params("127.0.0.1:0".parse().unwrap(), |session, params, _, _| {
        let mut ring = registration_refresh::RingLoop::with_params(&mut state, params, &inbound);
        inbound::RingService::tick(&mut ring, session);
    });
    let rp_ack = h
        .rp_ack_sent_within(Duration::from_secs(2))
        .expect("the RP-ACK goes out from the ring wait");
    assert_rp_ack(&rp_ack, &report, 0x44);
}

/// Sends a one-part SMS, then has the network refuse its `MESSAGE` long enough
/// ago that the resend is due now. Returns the RP-MR of the attempt sent.
fn send_part_with_a_resend_due(h: &mut SmsHarness) -> u8 {
    let smsc = h.session.smsc().cloned().unwrap();
    h.outbox.lock().unwrap().set_smsc(Some(&smsc));
    accept_sms(&h.outbox, &h.outbox_record, "+919000000001", "Hello").unwrap();
    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    h.with_dispatch_params(control_addr, |session, params, _, _| {
        drive_outbox(session, params);
    });
    let mut buf = [0u8; 4096];
    let n = h
        .peer
        .recv(&mut buf)
        .expect("expected the SMS-SUBMIT MESSAGE");
    let (submit, _) = SipRequest::try_parse(&buf[..n]).unwrap().unwrap();
    let call_id = submit.header("Call-ID").unwrap().to_string();
    assert!(h.outbox.lock().unwrap().on_sip_response(
        &call_id,
        500,
        "Server Internal Error",
        Instant::now() - Duration::from_secs(600),
    ));
    submit.body_bytes[1]
}

/// The review finding: an RP-ACK that arrived while the loop was busy (relaying
/// a received SMS, say) is still queued when the part's resend falls due. The
/// resend waits for it, so the recipient does not get the text twice.
#[test]
fn a_queued_rp_ack_is_served_before_a_due_resend_goes_out() {
    let mut h = SmsHarness::new();
    let rp_mr = send_part_with_a_resend_due(&mut h);
    let ack = rp_answer_request(&[0x03, rp_mr]);
    let mut state = LoopState::new();
    let inbound = Inbound::detached();
    inbound
        .tx
        .send((SipMessage::Request(ack.clone()), h.sink.clone()))
        .unwrap();

    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    h.with_dispatch_params(control_addr, |session, params, reports, _| {
        state
            .drive_queued_timers(session, params, &mut &inbound)
            .unwrap();
        let (message, sink) = state.held.pop_front().expect("the RP-ACK is next");
        let SipMessage::Request(req) = message else {
            panic!("expected the queued request");
        };
        handle_message(session, params, reports, &req, &sink);
        state
            .drive_queued_timers(session, params, &mut &inbound)
            .unwrap();
    });

    // Its `200 OK` is the only thing sent: no second copy of the part.
    h.expect_ok(&ack);
    h.peer
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(h.peer.recv(&mut [0u8; 4096]).is_err(), "nothing was resent");
    assert_eq!(h.outbox.lock().unwrap().len(), 0, "the part is confirmed");
}

/// Only the oldest waiting message leaves the queue: a wait that parks the loop
/// reads the queue itself, so what is behind an `INVITE` must stay there.
#[test]
fn looking_for_a_waiting_message_takes_no_more_than_one() {
    let h = SmsHarness::new();
    let mut state = LoopState::new();
    let inbound = Inbound::detached();
    for rp_mr in [1, 2] {
        let ack = rp_answer_request(&[0x03, rp_mr]);
        inbound
            .tx
            .send((SipMessage::Request(ack), h.sink.clone()))
            .unwrap();
    }
    assert!(state.message_waiting(&mut &inbound));
    assert!(state.message_waiting(&mut &inbound));
    assert_eq!(state.held.len(), 1);
    assert!(inbound.rx.try_recv().is_ok(), "the second is still queued");
}

/// A queue that is never found empty does not put the timers off for ever.
#[test]
fn a_busy_queue_puts_the_timers_off_only_so_long() {
    let mut h = SmsHarness::new();
    send_part_with_a_resend_due(&mut h);
    let mut state = LoopState::new();
    let inbound = Inbound::detached();
    let other = rp_answer_request(&[0x03, 0]);
    inbound
        .tx
        .send((SipMessage::Request(other), h.sink.clone()))
        .unwrap();
    h.peer
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    h.with_dispatch_params(control_addr, |session, params, _, _| {
        for _ in 0..registration_refresh::MAX_TIMER_DEFERRALS {
            state
                .drive_queued_timers(session, params, &mut &inbound)
                .unwrap();
        }
    });
    let mut buf = [0u8; 4096];
    assert!(h.peer.recv(&mut buf).is_err(), "put off while it waits");

    h.with_dispatch_params(control_addr, |session, params, _, _| {
        state
            .drive_queued_timers(session, params, &mut &inbound)
            .unwrap();
    });
    let n = h.peer.recv(&mut buf).expect("then the resend goes out");
    let (submit, _) = SipRequest::try_parse(&buf[..n]).unwrap().unwrap();
    assert_eq!(submit.method, "MESSAGE");
}

/// With delivery reports asked for, the part goes out with TP-SRR, the RP-ACK
/// records it with its TP-MR, and the service centre's SMS-STATUS-REPORT, a
/// `MESSAGE` of its own, is answered `200 OK` at once and RP-ACK only once
/// the store has recorded it, settling the message `delivered`.
#[test]
fn a_delivery_report_is_acknowledged_and_settles_the_sent_sms() {
    let mut h = SmsHarness::new();
    // The line's own number, as registration gave it; no `msisdn` configured.
    h.status.lock().unwrap().msisdn = Some("+919000000000".into());
    let (id, tp_mr) = send_part_awaiting_report(&mut h);

    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    // TP-ST 0x00: received by the recipient.
    let status_report = rp_request_with_call_id(
        &status_report_rp_data(0x44, tp_mr, 0x00),
        "status-report@example.test",
    );
    h.receive(control_addr, &status_report);
    h.expect_ok(&status_report);
    h.expect_no_ack();

    let delivery = |h: &SmsHarness| -> (Option<String>, u32, i64) {
        let conn = rusqlite::Connection::open(&h.db_path).unwrap();
        conn.query_row(
            "SELECT delivery_status, parts_delivered, \
                    (SELECT COUNT(*) FROM sms_outbox_parts WHERE outbox_id = ?1) \
             FROM sms_outbox WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };
    let rp_ack = h
        .rp_ack_sent_within(Duration::from_secs(5))
        .expect("the RP-ACK once the report is recorded");
    assert_rp_ack(&rp_ack, &status_report, 0x44);
    assert_eq!(
        delivery(&h),
        (Some("delivered".to_string()), 1, 0),
        "recorded before the RP-ACK went out"
    );
    h.expect_no_ack();

    // Agent B is handed both outcomes: sent, then delivered, claimed for it.
    h.report_listener
        .set_nonblocking(false)
        .expect("blocking accept");
    let mut delivered = None;
    for _ in 0..2 {
        let (stream, _) = h.report_listener.accept().expect("a relay to Agent B");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        match read_msg(&mut BufReader::new(stream)).unwrap() {
            ControlMessage::SmsDeliveryReport { notice } => delivered = Some(notice),
            ControlMessage::SmsSendReport { report } => {
                assert_eq!(report.line_phone.as_deref(), Some("+919000000000"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    let notice = delivered.expect("SmsDeliveryReport");
    assert_eq!(notice.id, id);
    assert_eq!(
        notice.status,
        crate::store::sms_delivery::DeliveryStatus::Delivered
    );
    assert_eq!((notice.parts_delivered, notice.parts_total), (1, 1));
    assert_eq!(
        notice.line_phone.as_deref(),
        Some("+919000000000"),
        "for the Phone field"
    );
    let conn = rusqlite::Connection::open(&h.db_path).unwrap();
    let claimed: Option<i64> = conn
        .query_row(
            "SELECT delivery_notice_claimed_until FROM sms_outbox WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(claimed.is_some(), "the supervisor leaves it to Agent B");
    let _ = &h.store;
}

/// A report the store fails to record is answered `200 OK` but gets no
/// RP-ACK, so the service centre sends it again; a report after it that
/// matches nothing is still recorded as such and acknowledged.
#[test]
fn a_delivery_report_the_store_cannot_record_is_not_acknowledged() {
    let mut h = SmsHarness::new();
    let (_, tp_mr) = send_part_awaiting_report(&mut h);
    // Recording a report on the part has to mark the message in delivery;
    // make the store refuse that.
    rusqlite::Connection::open(&h.db_path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_delivery BEFORE UPDATE OF delivery_status ON sms_outbox \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();

    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let lost = rp_request_with_call_id(
        &status_report_rp_data(0x44, tp_mr, 0x00),
        "lost-report@example.test",
    );
    h.receive(control_addr, &lost);
    h.expect_ok(&lost);
    // The writer handles commands in order: once this one is acknowledged,
    // the first was handled before it.
    let unmatched = rp_request_with_call_id(
        &status_report_rp_data(0x45, tp_mr.wrapping_add(1), 0x00),
        "unmatched-report@example.test",
    );
    h.receive(control_addr, &unmatched);
    h.expect_ok(&unmatched);

    let rp_ack = h
        .rp_ack_sent_within(Duration::from_secs(5))
        .expect("an RP-ACK for the report that matched nothing");
    assert_rp_ack(&rp_ack, &unmatched, 0x45);
    assert!(
        h.rp_ack_sent_within(Duration::ZERO).is_none(),
        "no RP-ACK for the report the store did not record"
    );
    let _ = &h.store;
}

/// Without a store, a delivery report is answered `200 OK` and never gets an
/// RP-ACK.
#[test]
fn a_delivery_report_without_a_store_is_not_acknowledged() {
    let mut h = SmsHarness::new();
    h.outbox_record = OutboxRecorder::from_parts(
        h.db_path.to_string_lossy().into_owned(),
        "sms-test",
        Transport::Vowifi,
        Default::default(),
        "127.0.0.1:9".parse().unwrap(),
        Duration::from_millis(10),
        None,
    );
    let control_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let report = rp_request_with_call_id(
        &status_report_rp_data(0x44, 7, 0x00),
        "status-report@example.test",
    );
    h.receive(control_addr, &report);
    h.expect_ok(&report);
    assert!(h.rp_ack_sent_within(Duration::ZERO).is_none());
}

/// A store that cannot take the row refuses the submission: nothing is sent
/// unrecorded, and nothing is queued.
#[test]
fn a_submission_the_store_cannot_record_is_refused() {
    let h = SmsHarness::new();
    let smsc = h.session.smsc().cloned().unwrap();
    h.outbox.lock().unwrap().set_smsc(Some(&smsc));
    let broken = OutboxRecorder::from_parts(
        "/nonexistent/dir/store.db".into(),
        "sms-test",
        Transport::Vowifi,
        Default::default(),
        "127.0.0.1:9".parse().unwrap(),
        Duration::from_millis(10),
        None,
    );
    let refused = accept_sms(&h.outbox, &broken, "+919000000001", "Hello").unwrap_err();
    assert!(refused.contains("could not be recorded"), "{refused}");
    assert!(h.outbox.lock().unwrap().is_empty());
}

/// A restarted agent finds the rows its predecessor was still sending and
/// fails them, handing each outcome on.
#[test]
fn a_restarted_agent_fails_what_its_predecessor_left_sending() {
    let h = SmsHarness::new();
    let smsc = h.session.smsc().cloned().unwrap();
    h.outbox.lock().unwrap().set_smsc(Some(&smsc));
    let accepted = accept_sms(&h.outbox, &h.outbox_record, "+919000000001", "Hello").unwrap();
    // The predecessor dies here; its successor starts on the same store.
    h.outbox_record.fail_interrupted();
    let (stream, _) = h.report_listener.accept().expect("the outcome relay");
    let ControlMessage::SmsSendReport { report } = read_msg(&mut BufReader::new(stream)).unwrap()
    else {
        panic!("expected SmsSendReport");
    };
    assert_eq!(report.id, accepted.id);
    assert_eq!(report.status, crate::store::sms_outbox::SendStatus::Failed);
    assert_eq!(
        report.error.as_deref(),
        Some(crate::store::sms_outbox::INTERRUPTED_ERROR)
    );
}

/// After a bridge restart the bridge has already failed the message
/// (`fail_unfinished`); the line's agent, when it starts, relays its outcome
/// once and leaves nothing for a later start.
#[test]
fn a_starting_agent_relays_what_the_bridge_failed_at_its_start() {
    use crate::store::sms_outbox::{self, Forwarding, SendStatus, INTERRUPTED_ERROR};
    let h = SmsHarness::new();
    let smsc = h.session.smsc().cloned().unwrap();
    h.outbox.lock().unwrap().set_smsc(Some(&smsc));
    let accepted = accept_sms(&h.outbox, &h.outbox_record, "+919000000001", "Hello").unwrap();
    // The whole bridge stops here; at its next start, before any agent:
    let on = Forwarding {
        forward: true,
        retry_eligible: true,
    };
    let conn = rusqlite::Connection::open(&h.db_path).unwrap();
    assert_eq!(
        sms_outbox::fail_unfinished(&conn, "2026-11-16T11:00:00+00:00", on, 1_800_000_000).unwrap(),
        1
    );

    h.outbox_record.fail_interrupted();
    let (stream, _) = h.report_listener.accept().expect("the outcome relay");
    let ControlMessage::SmsSendReport { report } = read_msg(&mut BufReader::new(stream)).unwrap()
    else {
        panic!("expected SmsSendReport");
    };
    assert_eq!(report.id, accepted.id);
    assert_eq!(report.status, SendStatus::Failed);
    assert_eq!(report.error.as_deref(), Some(INTERRUPTED_ERROR));

    // Claimed: a second start relays nothing.
    h.outbox_record.fail_interrupted();
    h.report_listener.set_nonblocking(true).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        h.report_listener.accept().is_err(),
        "the outcome was relayed twice"
    );
}

/// The agent sends only from its own line: a `SendSms` naming another line
/// (a submitter that reached the wrong agent) is refused, and neither stores
/// nor queues anything.
#[test]
fn an_sms_submission_for_another_line_is_refused_and_not_queued() {
    let h = SmsHarness::new();
    let smsc = h
        .session
        .smsc()
        .cloned()
        .expect("the test session has an SMSC");
    h.outbox.lock().unwrap().set_smsc(Some(&smsc));

    let rows = |h: &SmsHarness| -> i64 {
        rusqlite::Connection::open(&h.db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sms_outbox", [], |r| r.get(0))
            .unwrap()
    };
    let reply = answer_send_sms(
        "card-1",
        true,
        &h.outbox,
        &h.outbox_record,
        "card-2",
        "+919000000001",
        "Hello",
    );
    assert_eq!(
        reply,
        ControlMessage::SmsSubmitWrongLine {
            serves: "card-1".into()
        }
    );
    assert!(h.outbox.lock().unwrap().is_empty());

    assert_eq!(rows(&h), 0, "nothing is stored for another line");

    let reply = answer_send_sms(
        "card-1",
        true,
        &h.outbox,
        &h.outbox_record,
        "card-1",
        "+919000000001",
        "Hello",
    );
    assert_eq!(
        reply,
        ControlMessage::SmsSubmitAccepted { id: 1, parts: 1 },
        "the id is the first sms_outbox row's"
    );
    assert_eq!(h.outbox.lock().unwrap().len(), 1);
    assert_eq!(rows(&h), 1);
}

/// `[sms].enabled = false` switches sending off at the agent itself, so no
/// submitter can send around it: the request is refused, nothing is queued
/// and nothing is stored.
#[test]
fn an_sms_submission_is_refused_and_not_stored_when_sms_is_switched_off() {
    let h = SmsHarness::new();
    let smsc = h
        .session
        .smsc()
        .cloned()
        .expect("the test session has an SMSC");
    h.outbox.lock().unwrap().set_smsc(Some(&smsc));

    let reply = answer_send_sms(
        "card-1",
        false,
        &h.outbox,
        &h.outbox_record,
        "card-1",
        "+919000000001",
        "Hello",
    );
    assert_eq!(
        reply,
        ControlMessage::SmsSubmitRejected {
            reason: SMS_DISABLED_REASON.into()
        }
    );
    assert!(h.outbox.lock().unwrap().is_empty());
    let rows: i64 = rusqlite::Connection::open(&h.db_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sms_outbox", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

/// The line continues the SIM's counter when its first registration read
/// one, and saves its numbers back unless the card has no EF_SMSS.
#[test]
fn the_sims_sms_counter_is_continued_and_saved_only_when_the_card_has_one() {
    use crate::ims::SimSmsCounter;
    let cfg = crate::ims::test_register_config();
    let addr: SocketAddr = "127.0.0.1:5060".parse().unwrap();
    let mut session = crate::ims::test_session_with_sa(None, addr, None);
    for (counter, last_used, writes) in [
        (SimSmsCounter::Last(0x6D), Some(0x6D), true),
        (SimSmsCounter::Unreadable, None, true),
        (SimSmsCounter::Missing, None, false),
        (SimSmsCounter::NotRead, None, false),
    ] {
        session.sms_counter = counter;
        let (got, writer) = sim_sms_counter(&session, &cfg, None);
        assert_eq!((got, writer.is_some()), (last_used, writes), "{counter:?}");
    }
}
