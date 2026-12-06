//! A second incoming call on a line with one answered call (specs/166 US1),
//! driven through the dispatch loop's real entry points.

use super::call::test_active_call;
use super::registration_refresh::RingLoop;
use super::test_rig::{Rig, CALLER_FROM, OUR_TAG};
use crate::ims::agent::inbound::RingService;
use crate::ims::session::Inbound;
use crate::ims::sip_client::{SipRequest, SipSink, SipTransport};
use crate::vowifi::control::{read_msg, ControlMessage};
use std::net::{TcpListener, UdpSocket};
use std::sync::mpsc;
use std::time::Duration;

const SECOND_CALLER: &str = "<sip:+919000000002@ims.example>;tag=second-tag";

/// A sink answering on `peer`, and `peer` to read what was sent.
fn sink_pair() -> (SipSink, UdpSocket) {
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let sink = SipTransport::connect(peer.local_addr().unwrap(), false)
        .unwrap()
        .sink()
        .unwrap();
    (sink, peer)
}

fn recv(peer: &UdpSocket) -> Option<String> {
    let mut buf = [0u8; 8192];
    peer.recv(&mut buf)
        .ok()
        .map(|n| String::from_utf8_lossy(&buf[..n]).to_string())
}

fn request(raw: &str) -> SipRequest {
    SipRequest::try_parse(raw.as_bytes()).unwrap().unwrap().0
}

/// An in-dialog request of call `call_id` from its caller.
fn in_dialog(
    method: &str,
    call_id: &str,
    caller_from: &str,
    our_tag: &str,
    cseq: u32,
) -> SipRequest {
    request(&format!(
        "{method} sip:me@ims.example SIP/2.0\r\n\
         Via: SIP/2.0/UDP 198.51.100.48:5060;branch=z9hG4bK{call_id}{method}{cseq}\r\n\
         From: {caller_from}\r\n\
         To: <sip:me@ims.example>;tag={our_tag}\r\n\
         Call-ID: {call_id}\r\nCSeq: {cseq} {method}\r\nContent-Length: 0\r\n\r\n"
    ))
}

const PCMU_OFFER: &str = "v=0\r\no=- 9 9 IN IP4 198.51.100.48\r\ns=-\r\nc=IN IP4 198.51.100.48\r\nt=0 0\r\nm=audio 40100 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";

/// A new call's INVITE.
fn new_invite(call_id: &str) -> SipRequest {
    request(&format!(
        "INVITE sip:me@ims.example SIP/2.0\r\n\
         Via: SIP/2.0/UDP 198.51.100.48:5060;branch=z9hG4bK{call_id}inv\r\n\
         From: {SECOND_CALLER}\r\n\
         To: <sip:me@ims.example>\r\n\
         Call-ID: {call_id}\r\nCSeq: 1 INVITE\r\n\
         Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{PCMU_OFFER}",
        PCMU_OFFER.len()
    ))
}

/// Every response sent to `peer` until it goes quiet.
fn all_responses(peer: &UdpSocket) -> Vec<String> {
    peer.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    std::iter::from_fn(|| recv(peer)).collect()
}

// ---- T022: admission at the loop ----------------------------------------

/// SC-004: with call waiting off, a second call is declined as before.
#[test]
fn with_call_waiting_off_a_second_invite_is_declined_486() {
    let mut rig = Rig::new();
    let inbound = Inbound::detached();
    let (sink, peer) = sink_pair();
    rig.with(|st, session, p| {
        st.handle_inbound_invite(session, &inbound, p, &new_invite("c2"), &sink)
    });
    let responses = all_responses(&peer);
    assert!(
        responses.iter().any(|r| r.starts_with("SIP/2.0 486 ")),
        "{responses:?}"
    );
    assert!(
        !responses.iter().any(|r| r.starts_with("SIP/2.0 180 ")),
        "never rung"
    );
    assert_eq!(rig.st.calls.len(), 1, "the first call is untouched");
}

/// FR-003/FR-004: with call waiting on, the second call rings as a waiting
/// call — the carrier's `180` says so — and is offered to Agent B as a new,
/// independent call, while the first stays up.
#[test]
fn with_call_waiting_on_a_second_invite_is_offered_to_agent_b() {
    let mut rig = Rig::new();
    rig.call_waiting = true;
    let agent_b = TcpListener::bind("127.0.0.1:0").unwrap();
    rig.control_addr = agent_b.local_addr().unwrap();
    let offered = std::thread::spawn(move || {
        let (stream, _) = agent_b.accept().unwrap();
        let mut reader = std::io::BufReader::new(stream);
        // Read the offer, then drop the connection: the setup then fails
        // and the carrier gets the usual `480`.
        read_msg(&mut reader).unwrap()
    });
    let inbound = Inbound::detached();
    let (sink, peer) = sink_pair();
    rig.with(|st, session, p| {
        st.handle_inbound_invite(session, &inbound, p, &new_invite("c2"), &sink)
    });

    match offered.join().unwrap() {
        ControlMessage::IncomingCall {
            call_id, caller, ..
        } => {
            assert_eq!(call_id, "c2");
            assert_eq!(caller, "+919000000002");
        }
        other => panic!("expected IncomingCall, got {other:?}"),
    }
    let responses = all_responses(&peer);
    let ringing = responses
        .iter()
        .find(|r| r.starts_with("SIP/2.0 180 "))
        .expect("the waiting call rang");
    assert!(
        ringing.contains("Alert-Info: <urn:alert:service:call-waiting>\r\n"),
        "{ringing}"
    );
    assert_eq!(rig.st.calls.len(), 1, "the first call stays up");
    assert!(!rig.st.ringing, "the ring is over either way");
}

/// FR-020: a call offered while the line's only call still rings is
/// declined, call waiting on or off.
#[test]
fn a_second_invite_while_the_first_still_rings_is_declined_486() {
    let mut rig = Rig::new();
    rig.call_waiting = true;
    rig.st.calls.take_all();
    rig.st.ringing = true;
    let inbound = Inbound::detached();
    let (sink, peer) = sink_pair();
    rig.with(|st, session, p| {
        st.handle_inbound_invite(session, &inbound, p, &new_invite("c2"), &sink)
    });
    let responses = all_responses(&peer);
    assert!(
        responses.iter().any(|r| r.starts_with("SIP/2.0 486 ")),
        "{responses:?}"
    );
}

/// FR-006: ending either call leaves the other.
#[test]
fn ending_either_call_leaves_the_other() {
    for (first_ended, left) in [("c1", "c2"), ("c2", "c1")] {
        let mut rig = Rig::new();
        rig.st
            .calls
            .push(test_active_call("c2", "tag-2", SECOND_CALLER));
        let (sink, peer) = sink_pair();
        let (caller, tag) = if first_ended == "c1" {
            (CALLER_FROM, OUR_TAG)
        } else {
            (SECOND_CALLER, "tag-2")
        };
        let bye = in_dialog("BYE", first_ended, caller, tag, 5);
        rig.with(|st, _, p| st.handle_carrier_bye(p, &bye, &sink));
        assert!(recv(&peer).unwrap().starts_with("SIP/2.0 200 OK"));
        assert!(rig.st.calls.get(first_ended).is_none());
        assert!(rig.st.calls.get(left).is_some(), "{left} is untouched");
        assert!(rig.st.busy(), "a call is still up");
    }
}

/// FR-017: a reg-event rejection ends every call on the line.
#[test]
fn a_reg_event_rejection_ends_both_calls() {
    let mut rig = Rig::new();
    rig.st
        .calls
        .push(test_active_call("c2", "tag-2", SECOND_CALLER));
    let mut ended = Vec::new();
    {
        let ended = std::cell::RefCell::new(&mut ended);
        let st = &mut rig.st;
        st.end_every_call(
            &mut rig.session,
            crate::ims::lifecycle::EndedBy::RegistrationLost,
            crate::vowifi::control::reason::REGISTRATION_REJECTED,
            "ending call: the network rejected our registration",
            &|call| ended.borrow_mut().push(call.call_id.clone()),
        );
    }
    ended.sort();
    assert_eq!(ended, ["c1", "c2"]);
    assert!(rig.st.calls.is_empty());
}

/// A rejection while a waiting call rings ends the connected calls and
/// tells the ring wait to stop the ringing one, which is not among them;
/// the signal is taken once and does not outlive the ring.
#[test]
fn a_reg_event_rejection_while_a_call_rings_stops_the_ring() {
    use crate::ims::session::{DeregEvent, DeregScope, Deregistration};
    let mut rig = Rig::new();
    rig.st.ringing = true;
    rig.with(|st, session, p| {
        let _ = st.apply_reg_notify(
            session,
            p,
            Some(Deregistration {
                event: DeregEvent::Rejected,
                retry_after: None,
                scope: DeregScope::BindingRemoved,
            }),
        );
    });
    rig.st.ringing = false;
    assert!(rig.st.calls.is_empty(), "the connected call ended");
    assert_eq!(
        rig.st.ring_stop,
        Some(crate::vowifi::control::reason::REGISTRATION_REJECTED)
    );
    while_ringing(&mut rig, |ring, _| {
        assert_eq!(
            ring.stop_ringing(),
            Some(crate::vowifi::control::reason::REGISTRATION_REJECTED)
        );
        assert_eq!(ring.stop_ringing(), None, "taken once");
    });
    // With no call ringing, a rejection leaves no signal behind.
    let mut rig = Rig::new();
    rig.with(|st, session, p| {
        let _ = st.apply_reg_notify(
            session,
            p,
            Some(Deregistration {
                event: DeregEvent::Rejected,
                retry_after: None,
                scope: DeregScope::BindingRemoved,
            }),
        );
    });
    assert_eq!(rig.st.ring_stop, None);
}

/// The agent asked to stop while a call rings: the ring wait is told to stop
/// it, so the loop can end the rest and de-register within the grace.
#[test]
fn a_stop_while_a_call_rings_stops_the_ring() {
    let mut rig = Rig::new();
    let stop = rig.stop.clone();
    let _serving = stop.serving();
    stop.request();
    while_ringing(&mut rig, |ring, session| {
        ring.tick(session);
        assert_eq!(
            ring.stop_ringing(),
            Some(crate::vowifi::control::reason::BRIDGE_SHUTDOWN)
        );
    });
    assert!(stop.requested(), "the loop still sees the stop afterwards");
}

/// The attachment lost while a waiting call rings: the connected call ends,
/// and the ring wait is told to stop the ringing one, on the same attachment.
#[test]
fn an_attachment_loss_while_a_call_rings_stops_the_ring() {
    let mut rig = Rig::new();
    rig.attachment_check = Some(Box::new(|| false));
    rig.st.calls.get_mut("c1").unwrap().watch = super::call::AttachmentWatch::one_probe_from_loss();
    rig.st.ringing = true;
    let ended = rig.with(|st, session, p| st.handle_attachment_loss(session, p));
    rig.st.ringing = false;
    assert!(ended, "the loss was confirmed");
    assert!(rig.st.calls.is_empty());
    assert_eq!(
        rig.st.ring_stop,
        Some(crate::vowifi::control::reason::ATTACHMENT_LOST)
    );
}

// ---- T021: the first call is served while the second rings ---------------

/// Runs `f` with the loop parked on a ringing call, as the dispatch loop
/// parks it, and the service the ring wait hands requests to.
fn while_ringing(
    rig: &mut Rig,
    f: impl FnOnce(&mut RingLoop<'_, '_>, &mut crate::ims::RegisteredSession),
) {
    let inbound = Inbound::detached();
    rig.with(|st, session, p| {
        let mut ring = RingLoop::with_params(st, p, &inbound);
        f(&mut ring, session);
    });
}

#[test]
fn while_a_waiting_call_rings_the_first_calls_bye_is_handled() {
    let mut rig = Rig::new();
    let (sink, peer) = sink_pair();
    while_ringing(&mut rig, |ring, session| {
        ring.serve(
            session,
            &in_dialog("BYE", "c1", CALLER_FROM, OUR_TAG, 5),
            &sink,
        );
    });
    assert!(recv(&peer).unwrap().starts_with("SIP/2.0 200 OK"));
    assert!(rig.st.calls.is_empty(), "the first call ended");
    assert!(!rig.st.ringing, "the ring's guard was released");
}

#[test]
fn while_a_waiting_call_rings_the_first_calls_reinvite_is_answered() {
    let mut rig = Rig::new();
    let (sink, peer) = sink_pair();
    let refresh = super::reinvite::tests::LIVE_SETUP_ANSWER.to_string();
    let reinvite = request(&format!(
        "INVITE sip:me@ims.example SIP/2.0\r\n\
         Via: SIP/2.0/UDP 198.51.100.48:5060;branch=z9hG4bKre\r\n\
         From: {CALLER_FROM}\r\n\
         To: <sip:me@ims.example>;tag={OUR_TAG}\r\n\
         Call-ID: c1\r\nCSeq: 9 INVITE\r\n\
         Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{refresh}",
        refresh.len()
    ));
    while_ringing(&mut rig, |ring, session| {
        ring.serve(session, &reinvite, &sink)
    });
    let resp = recv(&peer).unwrap();
    assert!(resp.starts_with("SIP/2.0 200 OK"), "{resp}");
    assert_eq!(rig.st.calls.len(), 1);
}

/// FR-002: a third call, while one is up and one rings, is declined.
#[test]
fn while_a_waiting_call_rings_a_third_invite_is_declined_486() {
    let mut rig = Rig::new();
    rig.call_waiting = true;
    let (sink, peer) = sink_pair();
    while_ringing(&mut rig, |ring, session| {
        ring.serve(session, &new_invite("c3"), &sink)
    });
    let responses = all_responses(&peer);
    assert!(
        responses.iter().any(|r| r.starts_with("SIP/2.0 486 ")),
        "{responses:?}"
    );
    assert_eq!(rig.st.calls.len(), 1, "the first call is untouched");
}

/// The PBX hanging up the first call while the second rings: the ring
/// wait's tick runs the loop's per-pass work, which BYEs the carrier.
#[test]
fn while_a_waiting_call_rings_agent_bs_call_ended_for_the_first_call_hangs_it_up() {
    let mut rig = Rig::new();
    let (tx, rx) = mpsc::channel();
    rig.st.calls.get_mut("c1").unwrap().ctrl_rx = rx;
    tx.send(ControlMessage::CallEnded {
        call_id: "c1".into(),
        reason: "pbx_hangup".into(),
    })
    .unwrap();
    while_ringing(&mut rig, |ring, session| ring.tick(session));
    let bye = rig.received().expect("a BYE to the carrier");
    assert!(
        bye.starts_with("BYE sip:caller@example.net SIP/2.0\r\n"),
        "{bye}"
    );
    assert!(bye.contains("Call-ID: c1\r\n"), "{bye}");
    assert!(rig.st.calls.is_empty());
    drop(tx);
}

// ---- T020: the waiting call's alerting -----------------------------------

/// D5: a waiting call's `180` adds `Alert-Info`; a lone call's is byte for
/// byte what it always was (#85), and a retransmission resends the same.
#[test]
fn a_waiting_call_rings_with_the_call_waiting_alert_info() {
    use crate::ims::sip_client::build_180_ringing;
    let invite = new_invite("c2");
    let lone = super::inbound::ringing_180(&invite, "t", "<sip:me@x>", false);
    assert_eq!(lone, build_180_ringing(&invite, "t", "<sip:me@x>"));
    assert!(!lone.contains("Alert-Info"));
    let waiting = super::inbound::ringing_180(&invite, "t", "<sip:me@x>", true);
    assert!(
        waiting.contains("Alert-Info: <urn:alert:service:call-waiting>\r\n"),
        "{waiting}"
    );
    assert_eq!(
        waiting.replace("Alert-Info: <urn:alert:service:call-waiting>\r\n", ""),
        lone,
        "nothing else differs"
    );
}

// ---- T056: a second dial-out on a busy line --------------------------------

/// contracts/control-protocol.md's table, each row: `allow_waiting` is
/// honoured only on a line with call waiting on, one connected call and no
/// setup in progress.
#[test]
fn outbound_refusal_allows_waiting_only_when_asked_and_enabled() {
    let rig = Rig::new(); // one connected call
    for (call_waiting, allow_waiting, expected) in [
        (false, false, Some("busy")),
        (false, true, Some("busy")),
        (true, false, Some("busy")),
        (true, true, None),
    ] {
        assert_eq!(
            rig.st.outbound_refusal(call_waiting, allow_waiting),
            expected,
            "call_waiting={call_waiting} allow_waiting={allow_waiting}"
        );
    }
    // Idle: always attempted.
    let mut idle = Rig::new();
    idle.st.calls.take_all();
    for flags in [(false, false), (true, true)] {
        assert_eq!(idle.st.outbound_refusal(flags.0, flags.1), None);
    }
    // A setup in progress, or two calls: busy whatever is asked.
    let mut setting_up = Rig::new();
    setting_up.st.ringing = true;
    assert_eq!(setting_up.st.outbound_refusal(true, true), Some("busy"));
    let mut full = Rig::new();
    full.st
        .calls
        .push(test_active_call("c2", "tag-2", SECOND_CALLER));
    assert_eq!(full.st.outbound_refusal(true, true), Some("busy"));
}

/// Agent B decides "busy, try the next line" by this exact string.
#[test]
fn the_busy_refusal_reason_is_exactly_busy() {
    let rig = Rig::new();
    assert_eq!(rig.st.outbound_refusal(false, false), Some("busy"));
}

// ---- FR-018: the log lines name the calls ----------------------------------

#[test]
fn the_waiting_and_full_line_logs_name_the_calls() {
    use crate::modules::at_worker::test_log::capture;
    // A waiting call offered behind c1.
    let mut rig = Rig::new();
    rig.call_waiting = true;
    let agent_b = TcpListener::bind("127.0.0.1:0").unwrap();
    rig.control_addr = agent_b.local_addr().unwrap();
    let b = std::thread::spawn(move || {
        let (stream, _) = agent_b.accept().unwrap();
        let _ = read_msg(&mut std::io::BufReader::new(stream));
    });
    let inbound = Inbound::detached();
    let (sink, _peer) = sink_pair();
    let ((), logs) = capture(|| {
        rig.with(|st, session, p| {
            st.handle_inbound_invite(session, &inbound, p, &new_invite("c2"), &sink)
        })
    });
    b.join().unwrap();
    let line = logs
        .lines()
        .find(|l| l.contains("offering a waiting call"))
        .unwrap_or_else(|| panic!("{logs}"));
    assert!(
        line.contains("call_id=\"c2\"") || line.contains("call_id=c2"),
        "{line}"
    );
    assert!(line.contains("waiting_behind=c1"), "{line}");

    // A third call on a full line.
    let mut full = Rig::new();
    full.call_waiting = true;
    full.st
        .calls
        .push(test_active_call("c2", "tag-2", SECOND_CALLER));
    let ((), logs) = capture(|| {
        full.with(|st, session, p| {
            st.handle_inbound_invite(session, &inbound, p, &new_invite("c3"), &sink)
        })
    });
    let line = logs
        .lines()
        .find(|l| l.contains("declining inbound call: the line already has two calls"))
        .unwrap_or_else(|| panic!("{logs}"));
    assert!(line.contains("c3"), "{line}");
    assert!(line.contains("calls=2"), "{line}");
}
