//! A hold from the phone/PBX, passed on to the carrier (specs/166 US2).
//!
//! The phone or PBX holds a bridged call by re-offering its own leg as held,
//! and PJSIP answers that on Agent B's side by itself. Agent B reports the
//! phone leg's new direction as `ControlMessage::PhoneHold`
//! (`vowifi::report_phone_direction`), and this module does two things with
//! it, per call:
//!
//! - **At once, whatever the carrier does** (FR-010): the call's
//!   [`CarrierLeg`](crate::ims::carrier_leg::CarrierLeg) gets the phone's
//!   direction beside the carrier's own (#222), and the relay sends toward
//!   the carrier only what both allow (FR-012). A `sendonly` hold still
//!   passes on what the phone/PBX sends, its hold music; an `inactive` one
//!   passes nothing; neither passes DTMF (FR-008).
//! - **Toward the carrier**, with `propagate_hold` on: a re-INVITE stating the
//!   phone's direction (RFC 3264 §8.4, TS 24.610 §4.5.2.1), offering the SDP
//!   this side last sent at its next `o=` version. One transaction at a time
//!   per call, never while another INVITE or this side's session-timer
//!   `UPDATE` is open on the dialog (RFC 3261 §14.1). A `491` is retried after
//!   the §14.1 delay; a `481` ends the call as a `BYE` would; any other
//!   refusal, or no final response within Timer B, leaves the carrier leg as
//!   it was, with the local suppression kept. A hold and resume before the
//!   first answer coalesce: once a transaction ends, the phone's latest
//!   direction is compared with what the carrier accepted, and only a
//!   difference starts another.
//!
//! With `propagate_hold` off a `PhoneHold` is ignored, exactly as before
//! specs/166. A call on the AMR forwarder (specs/120) has no carrier leg here
//! that could follow a re-offer (#222 declines every modification of one), so
//! its hold is applied locally by Agent B's forwarder and never sent to the
//! carrier.

use super::call::{end_call_carrier_gone, report_answered_call_ended};
use super::{DispatchParams, LoopState};
use crate::ims::lifecycle::EndedBy;
use crate::ims::sdp::{self, MediaDirection};
use crate::ims::sip_client::SipResponse;
use std::time::{Duration, Instant};

/// RFC 3261 Timer B (64·T1): how long a re-INVITE waits for a final
/// response before this side gives up on it.
pub(super) const HOLD_TIMER_B: Duration = Duration::from_secs(32);

/// RFC 3261 Timer A's first interval (T1), for a re-INVITE sent over UDP.
const HOLD_RETRANSMIT_INITIAL: Duration = Duration::from_millis(500);

/// One re-INVITE this side has sent and not yet seen a final response to.
#[derive(Debug)]
pub(super) struct HoldTransaction {
    /// Its `CSeq` number, taken from the dialog when it was built.
    pub(super) cseq: u32,
    /// The direction it offers.
    pub(super) offered: MediaDirection,
    /// The offer itself. It becomes the SDP this side last sent only on an
    /// acceptable `2xx`.
    pub(super) offer_sdp: String,
    /// The request as sent, resent unchanged on a UDP retransmission.
    request: String,
    pub(super) sent_at: Instant,
    /// When to resend it (UDP only; `None` over TCP, which retransmits for
    /// us), and the interval after that.
    retransmit: Option<(Instant, Duration)>,
}

/// The phone/PBX's hold and this side's passing it on, for one call
/// (data-model.md).
#[derive(Debug)]
pub(super) struct PhoneHoldState {
    /// The phone/PBX's direction, from the latest `PhoneHold`.
    pub(super) desired: MediaDirection,
    /// The direction the carrier last accepted from this side.
    pub(super) confirmed: MediaDirection,
    /// This side's open re-INVITE.
    pub(super) in_flight: Option<HoldTransaction>,
    /// Not before then: set by a `491` (RFC 3261 §14.1) or a send failure.
    pub(super) retry_at: Option<Instant>,
    /// The direction the carrier last refused, or answered with something
    /// this side cannot follow, or never answered. Not offered again until
    /// the phone asks for something else, so a refusal does not loop.
    refused: Option<MediaDirection>,
    /// The `CSeq` of the last `2xx` this side ACKed, so a retransmission of
    /// it is ACKed again (RFC 3261 §13.2.2.4).
    last_acked: Option<u32>,
}

impl Default for PhoneHoldState {
    fn default() -> Self {
        Self {
            desired: MediaDirection::SendRecv,
            confirmed: MediaDirection::SendRecv,
            in_flight: None,
            retry_at: None,
            refused: None,
            last_acked: None,
        }
    }
}

impl PhoneHoldState {
    /// Whether the phone holds the call, as status and the web UI show it.
    pub(super) fn held(&self) -> bool {
        self.desired != MediaDirection::SendRecv
    }

    /// Whether a re-INVITE is owed now: the phone's direction differs from
    /// what the carrier accepted, nothing is open, it was not just refused,
    /// and any retry delay is over.
    fn owes_reinvite(&self, now: Instant) -> bool {
        self.in_flight.is_none()
            && self.desired != self.confirmed
            && self.refused != Some(self.desired)
            && self.retry_at.is_none_or(|at| now >= at)
    }
}

/// RFC 3261 §14.1: how long to wait after a `491` before trying again — the
/// owner of the Call-ID (the side that placed the call) waits 2.1–4 s, the
/// other 0–2 s, so the two ends do not collide again.
pub(super) fn glare_retry_delay(we_placed_the_call: bool) -> Duration {
    let ms: u64 = if we_placed_the_call {
        2100 + rand::random::<u64>() % 1901
    } else {
        rand::random::<u64>() % 2001
    };
    Duration::from_millis(ms)
}

/// The `CSeq` number and method of a response.
fn cseq_of(resp: &SipResponse) -> Option<(u32, &str)> {
    let mut parts = resp.header("CSeq")?.split_whitespace();
    let number = parts.next()?.parse().ok()?;
    Some((number, parts.next()?))
}

impl LoopState {
    /// Agent B reported that the phone/PBX leg of `call_id` now runs in
    /// `direction` (`sendonly`, `inactive` or `sendrecv`).
    pub(super) fn on_phone_hold(&mut self, p: &DispatchParams, call_id: &str, direction: &str) {
        let Some(direction) = MediaDirection::from_phone_hold(direction) else {
            tracing::warn!(call_id, direction, "phone hold: unknown direction; ignored");
            return;
        };
        if !p.propagate_hold {
            // specs/166 FR-008: off keeps a phone hold local, as before.
            tracing::debug!(
                call_id,
                direction = direction.as_phone_hold(),
                propagate_hold = false,
                "phone hold"
            );
            return;
        }
        let Some(call) = self.calls.get_mut(call_id) else {
            tracing::debug!(call_id, "phone hold for a call no longer up; ignored");
            return;
        };
        let leg = call
            .established_media
            .as_ref()
            .and_then(|media| media.carrier_leg());
        tracing::info!(
            call_id,
            direction = direction.as_phone_hold(),
            propagate_hold = true,
            forwarded = leg.is_none(),
            "phone hold"
        );
        match leg {
            Some(leg) => {
                // Applied now, whatever the carrier will say (FR-010).
                leg.set_phone_direction(direction);
                call.phone_hold.desired = direction;
            }
            None => {
                // No relay here can follow a re-offer: a forwarded AMR call
                // (specs/120), or one whose carrier SDP had no `o=` line.
                // Agent B's forwarder applies the hold to the media itself.
                tracing::info!(
                    call_id,
                    "phone hold: this call's carrier leg cannot follow a re-offer; \
                     applied by Agent B only, not sent to the carrier"
                );
            }
        }
        // Status and the web UI show the call held (FR-016).
        p.obs.set_live_call_held(call_id, call.phone_hold.held());
    }

    /// Starts, retransmits and times out this side's hold re-INVITEs, once
    /// per pass of the loop or of a wait that parks it.
    pub(super) fn drive_holds(
        &mut self,
        session: &mut crate::ims::RegisteredSession,
        now: Instant,
    ) {
        let contact = super::inbound::session_uas_contact(session);
        for call in self.calls.iter_mut() {
            let hold = &mut call.phone_hold;
            if let Some(tx) = &mut hold.in_flight {
                if now.duration_since(tx.sent_at) >= HOLD_TIMER_B {
                    tracing::warn!(
                        call_id = %call.call_id,
                        offered = tx.offered.as_phone_hold(),
                        "hold re-INVITE got no final response (Timer B); the carrier leg is unchanged"
                    );
                    hold.refused = Some(tx.offered);
                    hold.in_flight = None;
                } else if let Some((at, interval)) = tx.retransmit {
                    if now >= at {
                        let _ = session.transport_mut().and_then(|t| t.send(&tx.request));
                        let next = (interval * 2).min(Duration::from_secs(4));
                        tx.retransmit = Some((now + next, next));
                    }
                }
                continue;
            }
            if !hold.owes_reinvite(now) {
                continue;
            }
            let Some(media) = call.established_media.as_ref() else {
                continue;
            };
            // RFC 3261 §14.1: not while another INVITE (the carrier's,
            // awaiting its ACK) or this side's own UPDATE is open.
            if media.awaiting_ack()
                || call
                    .session_refresh
                    .as_ref()
                    .is_some_and(|r| r.is_awaiting_any())
            {
                continue;
            }
            let offered = hold.desired;
            let offer_sdp = match sdp::build_hold_reoffer(media.local_sdp(), offered) {
                Ok(offer) => offer,
                Err(e) => {
                    tracing::warn!(call_id = %call.call_id, error = %e, "hold re-INVITE: this side's SDP cannot be re-offered");
                    hold.refused = Some(offered);
                    continue;
                }
            };
            let session_expires = call
                .session_refresh
                .as_ref()
                .map(|r| r.reinvite_header_value());
            let (request, cseq) = call.dialog.build_reinvite_for(
                &call.call_id,
                &contact,
                &offer_sdp,
                session_expires.as_deref(),
            );
            match session.transport_mut().and_then(|t| t.send(&request)) {
                Ok(()) => {
                    tracing::info!(
                        call_id = %call.call_id,
                        direction = offered.as_phone_hold(),
                        cseq,
                        "sending hold re-INVITE"
                    );
                    hold.retry_at = None;
                    hold.in_flight = Some(HoldTransaction {
                        cseq,
                        offered,
                        offer_sdp,
                        request,
                        sent_at: now,
                        retransmit: (!call.dialog.use_tcp)
                            .then_some((now + HOLD_RETRANSMIT_INITIAL, HOLD_RETRANSMIT_INITIAL)),
                    });
                }
                Err(e) => {
                    tracing::warn!(call_id = %call.call_id, error = %e, "hold re-INVITE could not be sent; retrying");
                    hold.retry_at = Some(now + Duration::from_secs(2));
                }
            }
        }
    }

    /// Takes the carrier's response to one of this side's hold re-INVITEs,
    /// or a retransmission of a `2xx` already ACKed. `true` when consumed.
    pub(super) fn on_hold_response(
        &mut self,
        session: &mut crate::ims::RegisteredSession,
        p: &DispatchParams,
        resp: &SipResponse,
    ) -> bool {
        let Some((cseq, method)) = cseq_of(resp) else {
            return false;
        };
        if !method.eq_ignore_ascii_case("INVITE") {
            return false;
        }
        let Some(call_id) = resp.header("Call-ID").map(str::to_string) else {
            return false;
        };
        let Some(call) = self.calls.get_mut(&call_id) else {
            return false;
        };
        let now = Instant::now();
        let ours = call
            .phone_hold
            .in_flight
            .as_ref()
            .is_some_and(|tx| tx.cseq == cseq);
        if !ours {
            // A retransmitted 2xx to a re-INVITE already settled is ACKed
            // again; anything else is not ours.
            if (200..300).contains(&resp.status) && call.phone_hold.last_acked == Some(cseq) {
                let ack = call.dialog.build_ack_for(&call_id, cseq);
                let _ = session.transport_mut().and_then(|t| t.send(&ack));
                return true;
            }
            return false;
        }
        if resp.status < 200 {
            // Provisional: the carrier is working on it, and over UDP it
            // stops our retransmissions (RFC 3261 §17.1.1.2).
            if let Some(tx) = &mut call.phone_hold.in_flight {
                tx.retransmit = None;
            }
            return true;
        }
        let tx = call
            .phone_hold
            .in_flight
            .take()
            .expect("matched as ours above");
        match resp.status {
            200..=299 => {
                // A re-INVITE is a target refresh (RFC 3261 §12.2.1.2), and the
                // ACK goes to the target its 2xx names (§13.2.2.4), so the
                // dialog takes it first.
                if let Some(target) = resp.header("Contact").and_then(super::call::contact_uri) {
                    call.dialog.remote_target = target;
                }
                // RFC 3261 §13.2.2.4: every 2xx is ACKed, whatever is in it.
                let ack = call.dialog.build_ack_for(&call_id, cseq);
                if let Err(e) = session.transport_mut().and_then(|t| t.send(&ack)) {
                    tracing::warn!(call_id = %call_id, error = %e, "could not ACK the carrier's 2xx to the hold re-INVITE");
                }
                call.phone_hold.last_acked = Some(cseq);
                let judged = match (
                    crate::ims::call::answer_sdp(resp),
                    call.established_media.as_mut(),
                ) {
                    (Ok(answer), Some(media)) => media.take_own_answer(&tx.offer_sdp, &answer),
                    (Err(_), _) => Err("the 2xx carries no SDP answer"),
                    (_, None) => Err("no session description was recorded at setup"),
                };
                match judged {
                    Ok(()) => {
                        call.phone_hold.confirmed = tx.offered;
                        call.phone_hold.refused = None;
                        if let Some(refresh) = &mut call.session_refresh {
                            refresh.on_refreshed(now);
                        }
                        tracing::info!(
                            call_id = %call_id,
                            direction = tx.offered.as_phone_hold(),
                            "carrier accepted hold"
                        );
                    }
                    Err(why) => {
                        call.phone_hold.refused = Some(tx.offered);
                        tracing::warn!(
                            call_id = %call_id,
                            direction = tx.offered.as_phone_hold(),
                            why,
                            "carrier answered the hold re-INVITE with media this side cannot follow; \
                             the carrier leg is unchanged"
                        );
                    }
                }
            }
            491 => {
                let after = glare_retry_delay(call.answered_invite.is_none());
                call.phone_hold.retry_at = Some(now + after);
                tracing::info!(
                    call_id = %call_id,
                    after_ms = u64::try_from(after.as_millis()).unwrap_or(u64::MAX),
                    "hold re-INVITE glare; retrying"
                );
            }
            481 => {
                // RFC 3261 §12.2.1.2: the dialog is gone at the carrier.
                tracing::warn!(call_id = %call_id, "carrier says the call no longer exists (481 to the hold re-INVITE); ending it");
                let mut call = self.calls.take(&call_id).expect("looked up above");
                call.lifecycle.carrier_reason = Some("481 to hold re-INVITE".to_string());
                call.lifecycle.end(EndedBy::Caller);
                call.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                report_answered_call_ended(p.obs, &call);
                end_call_carrier_gone(call);
                self.publish_calls(p.obs);
                self.release_if_idle();
            }
            status => {
                call.phone_hold.refused = Some(tx.offered);
                tracing::warn!(
                    call_id = %call_id,
                    status,
                    reason = %resp.reason,
                    direction = tx.offered.as_phone_hold(),
                    "carrier refused hold; the carrier leg is unchanged and the phone's hold still applies locally"
                );
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::call::test_active_call;
    use super::super::reinvite::tests::{live_established, LIVE_OUR_OFFER, LIVE_SETUP_ANSWER};
    use super::super::{observability, watchdog, DispatchParams, LoopState};
    use super::*;
    use crate::control::protocol::AgentKind;
    use crate::ims::carrier_leg::{CarrierLeg, Relabel};
    use crate::ims::sip_client::{SipRequest, SipTransport};
    use crate::observability::reporter::Reporter;
    use crate::volte::sms::{Dedupe, Reassembly};
    use std::net::{IpAddr, UdpSocket};
    use std::sync::{Arc, Mutex};

    const CALLER_FROM: &str = "<sip:+919000000001@ims.example>;tag=caller-tag";
    const OUR_TAG: &str = "our-to-tag";

    /// A loop with one connected call whose relay can follow a re-offer, a
    /// session whose transport reaches `carrier`, and the parameters the
    /// loop runs with.
    struct Rig {
        st: LoopState,
        session: crate::ims::RegisteredSession,
        carrier: UdpSocket,
        leg: Arc<CarrierLeg>,
        reg_cfg: crate::ims::ImsRegisterConfig,
        status: Arc<Mutex<crate::ims::RegistrationStatus>>,
        dedupe: Arc<Mutex<Dedupe>>,
        reassembly: Arc<Mutex<Reassembly>>,
        obs: observability::AgentObservability,
        progress: Arc<watchdog::Progress>,
        propagate_hold: bool,
    }

    impl Rig {
        fn new() -> Self {
            let carrier = UdpSocket::bind("127.0.0.1:0").unwrap();
            carrier
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let transport = SipTransport::connect(carrier.local_addr().unwrap(), false).unwrap();
            let session = crate::ims::test_session_with_sa(
                Some(transport),
                carrier.local_addr().unwrap(),
                None,
            );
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
                obs,
                progress: Arc::new(watchdog::Progress::new("hold-test")),
                propagate_hold: true,
            }
        }

        /// Runs `f` with the loop, the session and the dispatch parameters.
        fn with<R>(
            &mut self,
            f: impl FnOnce(&mut LoopState, &mut crate::ims::RegisteredSession, &DispatchParams) -> R,
        ) -> R {
            let p = DispatchParams {
                reg_cfg: &self.reg_cfg,
                status: &self.status,
                control_addr: "127.0.0.1:9".parse().unwrap(),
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
                propagate_hold: self.propagate_hold,
                pcscf_source: None,
            };
            f(&mut self.st, &mut self.session, &p)
        }

        fn phone_hold(&mut self, direction: &str) {
            self.with(|st, _, p| st.on_phone_hold(p, "c1", direction));
        }

        fn drive_at(&mut self, now: Instant) {
            self.with(|st, session, _| st.drive_holds(session, now));
        }

        fn drive(&mut self) {
            self.drive_at(Instant::now());
        }

        /// The next request the carrier received, if one came.
        fn received(&self) -> Option<String> {
            let mut buf = [0u8; 8192];
            self.carrier
                .recv(&mut buf)
                .ok()
                .map(|n| String::from_utf8_lossy(&buf[..n]).to_string())
        }

        fn nothing_received(&self) -> bool {
            self.carrier
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let none = self.received().is_none();
            self.carrier
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            none
        }

        fn respond(&mut self, status: u16, cseq: u32, body: Option<&str>) -> bool {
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

        fn hold(&self) -> &PhoneHoldState {
            &self.st.calls.get("c1").expect("the call is up").phone_hold
        }
    }

    fn cseq_of_request(msg: &str) -> u32 {
        msg.lines()
            .find_map(|l| l.strip_prefix("CSeq: "))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .expect("a CSeq header")
    }

    /// The carrier's answer to this side's offer stating `direction` (the
    /// direction it answers with), at its next version.
    fn carrier_answer(direction: &str, version: u32) -> String {
        format!(
            "{}{direction}\r\n",
            LIVE_SETUP_ANSWER.replace("73193688 73193688", &format!("73193688 {version}"))
        )
    }

    #[test]
    fn a_phone_hold_sends_a_reinvite_with_the_phones_direction() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        assert_eq!(
            rig.leg.state().phone_direction,
            MediaDirection::SendOnly,
            "applied at once"
        );
        rig.drive();
        let invite = rig.received().expect("a re-INVITE");
        let call = rig.st.calls.get("c1").unwrap();
        assert!(
            invite.starts_with("INVITE sip:caller@example.net SIP/2.0\r\n"),
            "{invite}"
        );
        assert!(
            invite.contains(&format!(
                "Via: SIP/2.0/TCP {};",
                crate::ims::sip_client::format_sip_addr(call.dialog.local_addr)
            )),
            "Via sent-by is the dialog's: {invite}"
        );
        assert!(
            invite.contains(&format!("From: <sip:me@ims.example>;tag={OUR_TAG}\r\n")),
            "{invite}"
        );
        assert!(
            invite.contains(&format!("To: {CALLER_FROM}\r\n")),
            "{invite}"
        );
        assert!(invite.contains("Call-ID: c1\r\n"));
        assert_eq!(cseq_of_request(&invite), 1, "the dialog's next CSeq");
        assert_eq!(call.dialog.cseq, 2, "moved on, so a later BYE is higher");
        assert!(
            invite.contains(&format!(
                "Contact: {}\r\n",
                super::super::inbound::session_uas_contact(&rig.session)
            )),
            "{invite}"
        );
        let body = invite.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(
            sdp::parse_offer(body).unwrap().direction,
            MediaDirection::SendOnly
        );
        assert!(
            body.contains("o=- 2357052722 2357052723 "),
            "next version: {body}"
        );
        assert!(!invite.contains("Session-Expires"), "no session timer runs");
    }

    #[test]
    fn the_reinvite_carries_security_verify_and_the_route_set() {
        let mut rig = Rig::new();
        {
            let call = rig.st.calls.get_mut("c1").unwrap();
            call.dialog.security_verify = Some("ipsec-3gpp;alg=hmac-sha-1-96".into());
            call.dialog.route_headers = vec!["Route: <sip:pcscf.example;lr>".into()];
        }
        rig.phone_hold("inactive");
        rig.drive();
        let invite = rig.received().unwrap();
        assert!(
            invite.contains("Route: <sip:pcscf.example;lr>\r\n"),
            "{invite}"
        );
        assert!(
            invite.contains("Security-Verify: ipsec-3gpp;alg=hmac-sha-1-96\r\n"),
            "{invite}"
        );
    }

    #[test]
    fn a_2xx_is_acked_and_becomes_the_baseline() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        rig.drive();
        let invite = rig.received().unwrap();
        let cseq = cseq_of_request(&invite);
        let offer = invite.split("\r\n\r\n").nth(1).unwrap().to_string();

        assert!(rig.respond(200, cseq, Some(&carrier_answer("a=recvonly", 73193689))));
        let ack = rig.received().expect("the 2xx is ACKed");
        assert!(
            ack.starts_with("ACK sip:sbc@198.51.100.48:5060 SIP/2.0\r\n"),
            "target refreshed: {ack}"
        );
        assert!(ack.contains(&format!("CSeq: {cseq} ACK\r\n")), "{ack}");
        assert_eq!(rig.hold().confirmed, MediaDirection::SendOnly);
        assert!(rig.hold().in_flight.is_none());
        let media = rig
            .st
            .calls
            .get("c1")
            .unwrap()
            .established_media
            .as_ref()
            .unwrap();
        assert_eq!(media.local_sdp(), offer, "our offer is the SDP last sent");

        // A later carrier re-offer is answered at our version + 1 over it.
        let reoffer = carrier_answer("a=sendrecv", 73193690);
        match media.classify_for(Some(&reoffer), MediaDirection::SendOnly) {
            super::super::reinvite::ReinviteVerdict::Modify(m) => {
                assert!(
                    m.answer().contains("o=- 2357052722 2357052724 "),
                    "{}",
                    m.answer()
                );
                assert_eq!(
                    m.local_direction(),
                    MediaDirection::SendOnly,
                    "narrowed by the phone's hold"
                );
            }
            other => panic!("expected a modification, got {other:?}"),
        }

        // A retransmission of the same 2xx is ACKed again.
        assert!(rig.respond(200, cseq, Some(&carrier_answer("a=recvonly", 73193689))));
        assert!(rig.received().unwrap().starts_with("ACK "));
    }

    #[test]
    fn a_491_retries_after_the_rfc_3261_delay_for_each_role() {
        for _ in 0..200 {
            let owner = glare_retry_delay(true);
            assert!(
                (Duration::from_millis(2100)..=Duration::from_millis(4000)).contains(&owner),
                "{owner:?}"
            );
            let other = glare_retry_delay(false);
            assert!(other <= Duration::from_millis(2000), "{other:?}");
        }
        // A call this side answered (it kept the INVITE it answered) is not
        // the Call-ID's owner: 0–2 s.
        let mut rig = Rig::new();
        rig.st.calls.get_mut("c1").unwrap().answered_invite =
            Some(super::super::call::CachedInviteAnswer {
                invite_cseq: "1 INVITE".into(),
                contact: String::new(),
                answer_sdp: String::new(),
            });
        rig.phone_hold("sendonly");
        rig.drive();
        let cseq = cseq_of_request(&rig.received().unwrap());
        let before = Instant::now();
        assert!(rig.respond(491, cseq, None));
        let retry_at = rig.hold().retry_at.expect("a retry is scheduled");
        assert!(
            retry_at <= before + Duration::from_millis(2100),
            "{:?}",
            retry_at - before
        );
        assert!(rig.hold().in_flight.is_none());
        // Not before the delay; the same direction once it is over.
        rig.drive_at(before);
        rig.drive_at(retry_at + Duration::from_millis(1));
        let retried = rig.received().expect("retried after the delay");
        assert!(cseq_of_request(&retried) > cseq);
        assert!(retried.contains("a=sendonly"));
    }

    #[test]
    fn a_481_ends_the_call_as_a_bye_would() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        rig.drive();
        let cseq = cseq_of_request(&rig.received().unwrap());
        assert!(rig.respond(481, cseq, None));
        assert!(rig.st.calls.is_empty(), "the call is over");
        assert!(
            rig.nothing_received(),
            "no BYE for a dialog the carrier no longer has"
        );
    }

    /// FR-010: a refusal leaves the carrier leg as it was and the phone's
    /// hold still applied locally; the same direction is not offered again.
    #[test]
    fn a_488_keeps_the_carrier_leg_and_local_suppression() {
        let mut rig = Rig::new();
        rig.phone_hold("inactive");
        rig.drive();
        let cseq = cseq_of_request(&rig.received().unwrap());
        assert!(rig.respond(488, cseq, None));
        assert_eq!(rig.hold().confirmed, MediaDirection::SendRecv);
        assert_eq!(rig.leg.state().phone_direction, MediaDirection::Inactive);
        assert!(rig.leg.state().sending, "the carrier's side is untouched");
        rig.drive();
        assert!(rig.nothing_received(), "a refusal does not loop");
        // A new direction from the phone is offered.
        rig.phone_hold("sendrecv");
        rig.drive();
        assert!(
            rig.hold().in_flight.is_none(),
            "sendrecv is what the carrier already has"
        );
        rig.phone_hold("sendonly");
        rig.drive();
        assert!(rig.received().unwrap().contains("a=sendonly"));
    }

    #[test]
    fn no_final_response_in_32s_is_logged_and_keeps_the_call() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        rig.received().unwrap();
        rig.drive_at(start + HOLD_TIMER_B - Duration::from_secs(1));
        assert!(
            rig.hold().in_flight.is_some(),
            "still waiting before Timer B"
        );
        rig.drive_at(start + HOLD_TIMER_B);
        assert!(rig.hold().in_flight.is_none());
        assert_eq!(rig.hold().confirmed, MediaDirection::SendRecv);
        assert_eq!(rig.st.calls.len(), 1, "the call is kept");
    }

    #[test]
    fn a_carrier_reinvite_while_ours_is_open_gets_491() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        rig.drive();
        rig.received().unwrap();
        let reoffer = carrier_answer("a=sendrecv", 73193690);
        let raw = format!(
            "INVITE sip:me@ims.example SIP/2.0\r\n\
             Via: SIP/2.0/UDP 198.51.100.48:5060;branch=z9hG4bKglare\r\n\
             From: {CALLER_FROM}\r\n\
             To: <sip:me@ims.example>;tag={OUR_TAG}\r\n\
             Call-ID: c1\r\nCSeq: 7 INVITE\r\n\
             Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{reoffer}",
            reoffer.len()
        );
        let req = SipRequest::try_parse(raw.as_bytes()).unwrap().unwrap().0;
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let sink = SipTransport::connect(peer.local_addr().unwrap(), false)
            .unwrap()
            .sink()
            .unwrap();
        rig.st
            .answer_reinvite(&req, &sink, "<sip:me@x>", "x", "IEEE-802.11");
        let mut buf = [0u8; 4096];
        let n = peer.recv(&mut buf).unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.starts_with("SIP/2.0 491 Request Pending\r\n"),
            "{resp}"
        );
        let media = rig
            .st
            .calls
            .get("c1")
            .unwrap()
            .established_media
            .as_ref()
            .unwrap();
        assert_eq!(media.local_sdp(), LIVE_OUR_OFFER, "nothing changed");
    }

    /// contracts/sip-behaviour.md: a carrier re-INVITE while the phone holds
    /// the call is answered with the direction narrowed by the phone's, and
    /// the carrier's own side of the leg follows only the carrier's offer.
    #[test]
    fn a_carrier_reinvite_while_the_phone_holds_is_answered_narrowed() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        rig.drive();
        let cseq = cseq_of_request(&rig.received().unwrap());
        assert!(rig.respond(200, cseq, Some(&carrier_answer("a=recvonly", 73193689))));
        rig.received().unwrap();

        let reoffer = carrier_answer("a=sendrecv", 73193690);
        let raw = format!(
            "INVITE sip:me@ims.example SIP/2.0\r\n\
             Via: SIP/2.0/UDP 198.51.100.48:5060;branch=z9hG4bKcarrier\r\n\
             From: {CALLER_FROM}\r\n\
             To: <sip:me@ims.example>;tag={OUR_TAG}\r\n\
             Call-ID: c1\r\nCSeq: 8 INVITE\r\n\
             Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{reoffer}",
            reoffer.len()
        );
        let req = SipRequest::try_parse(raw.as_bytes()).unwrap().unwrap().0;
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let sink = SipTransport::connect(peer.local_addr().unwrap(), false)
            .unwrap()
            .sink()
            .unwrap();
        rig.st
            .answer_reinvite(&req, &sink, "<sip:me@x>", "x", "IEEE-802.11");
        let mut buf = [0u8; 8192];
        let n = peer.recv(&mut buf).unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(resp.starts_with("SIP/2.0 200 OK\r\n"), "{resp}");
        let answer = resp.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(
            sdp::parse_offer(answer).unwrap().direction,
            MediaDirection::SendOnly,
            "{answer}"
        );
        let state = rig.leg.state();
        assert!(state.sending, "the carrier does not hold the call");
        assert_eq!(state.phone_direction, MediaDirection::SendOnly);
    }

    #[test]
    fn ours_waits_while_a_carrier_reinvite_awaits_its_ack() {
        let mut rig = Rig::new();
        let now = Instant::now();
        rig.st
            .calls
            .get_mut("c1")
            .unwrap()
            .established_media
            .as_mut()
            .unwrap()
            .await_ack(Some(9), false, now);
        rig.phone_hold("sendonly");
        rig.drive();
        assert!(rig.nothing_received(), "no INVITE while one awaits its ACK");
        rig.st
            .calls
            .get_mut("c1")
            .unwrap()
            .established_media
            .as_mut()
            .unwrap()
            .take_ack(Some(9));
        rig.drive();
        assert!(rig.received().unwrap().contains("a=sendonly"));
    }

    #[test]
    fn ours_waits_while_this_sides_refresh_update_is_open() {
        let mut rig = Rig::new();
        let now = Instant::now();
        let mut refresh = super::super::session_refresh::SessionRefreshState::from_2xx(
            Some("300;refresher=uac"),
            now,
        )
        .unwrap();
        refresh.on_sent(5, now);
        rig.st.calls.get_mut("c1").unwrap().session_refresh = Some(refresh);
        rig.phone_hold("inactive");
        rig.drive();
        assert!(rig.nothing_received(), "no INVITE while the UPDATE is open");
    }

    /// Coalescing: a hold and a resume before the first answer cost one more
    /// transaction (to resume), not two, and none at all when the phone ends
    /// up where the carrier already is.
    #[test]
    fn hold_then_resume_before_the_first_answer_is_one_more_transaction_not_two() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        rig.drive();
        let first = cseq_of_request(&rig.received().unwrap());
        rig.phone_hold("sendrecv");
        rig.phone_hold("sendonly");
        rig.phone_hold("sendrecv");
        rig.drive();
        assert!(rig.nothing_received(), "one transaction at a time");
        assert!(rig.respond(200, first, Some(&carrier_answer("a=recvonly", 73193689))));
        assert!(rig.received().unwrap().starts_with("ACK "));
        rig.drive();
        let second = rig.received().expect("one more, to resume");
        assert!(second.contains("a=sendrecv"), "{second}");
        let second = cseq_of_request(&second);
        assert!(rig.respond(200, second, Some(&carrier_answer("a=sendrecv", 73193690))));
        rig.received().unwrap();
        rig.drive();
        assert!(rig.nothing_received(), "and no third");
        assert_eq!(rig.hold().confirmed, MediaDirection::SendRecv);
    }

    #[test]
    fn with_a_session_timer_the_reinvite_carries_session_expires_and_its_2xx_counts_as_a_refresh() {
        use super::super::session_refresh::{RefreshVerdict, SessionRefreshState};
        let mut rig = Rig::new();
        let start = Instant::now();
        rig.st.calls.get_mut("c1").unwrap().session_refresh =
            Some(SessionRefreshState::from_2xx(Some("300;refresher=uac"), start).unwrap());
        rig.phone_hold("sendonly");
        rig.drive_at(start);
        let invite = rig.received().unwrap();
        assert!(invite.contains("Supported: timer\r\n"), "{invite}");
        assert!(
            invite.contains("Session-Expires: 300;refresher=uac\r\n"),
            "{invite}"
        );
        let cseq = cseq_of_request(&invite);
        assert!(rig.respond(200, cseq, Some(&carrier_answer("a=recvonly", 73193689))));
        // Refreshed now: the next refresh is due half an interval from now,
        // not from when the call started.
        let refresh = rig
            .st
            .calls
            .get("c1")
            .unwrap()
            .session_refresh
            .as_ref()
            .unwrap();
        assert!(matches!(
            refresh.verdict(Instant::now() + Duration::from_secs(149)),
            RefreshVerdict::Idle
        ));
    }

    #[test]
    fn the_next_bye_after_a_hold_has_a_higher_cseq() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        rig.drive();
        let reinvite = cseq_of_request(&rig.received().unwrap());
        let call = rig.st.calls.get("c1").unwrap();
        let bye = cseq_of_request(&call.dialog.build_bye_for("c1"));
        assert!(bye > reinvite, "BYE {bye} after re-INVITE {reinvite}");
    }

    /// SC-004: with `propagate_hold` off a phone hold changes nothing.
    #[test]
    fn with_propagate_hold_off_a_phone_hold_sends_nothing() {
        let mut rig = Rig::new();
        rig.propagate_hold = false;
        rig.phone_hold("inactive");
        rig.drive();
        assert!(rig.nothing_received());
        assert_eq!(
            rig.leg.state().phone_direction,
            MediaDirection::SendRecv,
            "not even locally"
        );
        assert_eq!(rig.hold().desired, MediaDirection::SendRecv);
    }

    /// A forwarded AMR call (specs/120) has no carrier leg that can follow a
    /// re-offer: Agent B's forwarder applies the hold, and no re-INVITE goes
    /// to the carrier.
    #[test]
    fn a_forwarded_call_applies_the_hold_locally_and_does_not_reinvite() {
        let mut rig = Rig::new();
        let call = rig.st.calls.get_mut("c1").unwrap();
        call.established_media = Some(
            crate::ims::agent::reinvite::EstablishedMedia::new(
                LIVE_OUR_OFFER.to_string(),
                LIVE_SETUP_ANSWER,
                "198.51.100.48:33694".parse().unwrap(),
                96,
            )
            .unwrap(),
        );
        rig.phone_hold("inactive");
        rig.drive();
        assert!(rig.nothing_received());
        assert_eq!(
            rig.hold().desired,
            MediaDirection::SendRecv,
            "nothing for Agent A to drive"
        );
    }

    #[test]
    fn an_unknown_direction_or_call_is_ignored() {
        let mut rig = Rig::new();
        rig.phone_hold("hold");
        rig.with(|st, _, p| st.on_phone_hold(p, "not-a-call", "sendonly"));
        rig.drive();
        assert!(rig.nothing_received());
    }
}
