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
//!   it was, with the local suppression kept. Every final answer is ACKed,
//!   a refusal on the re-INVITE's own branch (§17.1.1.3), including one that
//!   arrives after Timer B gave up. A `2xx` that late is the call's state
//!   only if no offer/answer exchange has completed since it was sent (a
//!   carrier re-INVITE answered `200 OK`, offerless or not, or a newer
//!   re-INVITE of ours accepted); otherwise it is ACKed at its own
//!   `Contact` and changes nothing. Because the carrier may have applied an
//!   offer it never confirmed, every SDP this side sends next, a resent one
//!   included, is versioned above it (RFC 3264 §8). A refused direction is
//!   offered again only once the phone asks for something else first. A hold and resume before the first answer
//!   coalesce: once a transaction ends, the phone's latest direction is
//!   compared with what the carrier accepted, and only a difference starts
//!   another.
//!
//! With `propagate_hold` off a `PhoneHold` is ignored, exactly as before
//! specs/166. A call on the AMR forwarder (specs/120) has no carrier leg here
//! that could follow a re-offer (#222 declines every modification of one), so
//! its hold is applied locally by Agent B's forwarder (audio by direction,
//! digits stopped by any hold) and never sent to the carrier; status still
//! shows it held.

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
    /// Its Via branch: the `ACK` of a non-2xx answer reuses it
    /// (RFC 3261 §17.1.1.3).
    branch: String,
    /// The carrier re-INVITEs answered `200 OK` on the call when it was sent
    /// ([`EstablishedMedia::carrier_exchanges`](super::reinvite::EstablishedMedia::carrier_exchanges)):
    /// a late answer is the call's state only while none has been since.
    carrier_exchanges: u64,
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
    /// The latest re-INVITEs Timer B gave up on. A final answer can still
    /// come, and is ACKed when it does (a `2xx` left unACKed makes the
    /// carrier end the call, RFC 3261 §13.3.1.4). A late `2xx` is taken as
    /// the call's state only when no offer/answer exchange has completed
    /// since it was sent: no carrier re-INVITE answered
    /// ([`HoldTransaction::carrier_exchanges`]), and no newer re-INVITE of
    /// ours accepted ([`Self::applied_cseq`]).
    expired: std::collections::VecDeque<HoldTransaction>,
    /// The `CSeq` number of the latest of this side's re-INVITEs whose `2xx`
    /// was taken as the call's state (0 for none). The carrier answers this
    /// side's re-INVITEs in `CSeq` order, so a late `2xx` to an older one
    /// must not undo it.
    applied_cseq: u32,
    /// The latest re-INVITEs whose final answer this side ACKed, by `CSeq`
    /// number, with that `ACK`, resent when the answer is retransmitted
    /// (RFC 3261 §13.2.2.4 for a `2xx`, §17.1.1.2 for any other). A few, as
    /// a late answer to an old one can arrive after a newer one settled.
    settled: std::collections::VecDeque<(u32, String)>,
}

/// How many settled re-INVITEs' ACKs [`PhoneHoldState::settled`] keeps, and
/// how many timed-out ones [`PhoneHoldState::expired`] does.
const SETTLED_KEPT: usize = 4;

impl Default for PhoneHoldState {
    fn default() -> Self {
        Self {
            desired: MediaDirection::SendRecv,
            confirmed: MediaDirection::SendRecv,
            in_flight: None,
            retry_at: None,
            refused: None,
            expired: std::collections::VecDeque::new(),
            applied_cseq: 0,
            settled: std::collections::VecDeque::new(),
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
        let hold = &mut call.phone_hold;
        if hold.desired != direction {
            // A new request from the phone: a direction the carrier refused
            // earlier may be offered again. Only a repeat of the same one
            // stays suppressed, so a refusal does not loop.
            hold.refused = None;
        }
        // Recorded either way, so status shows the hold (FR-016);
        // `drive_holds` sends a re-INVITE only for a call with a carrier leg.
        hold.desired = direction;
        match leg {
            // Applied now, whatever the carrier will say (FR-010).
            Some(leg) => leg.set_phone_direction(direction),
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
                    // Kept, so a final answer that still comes is ACKed.
                    if hold.expired.len() == SETTLED_KEPT {
                        hold.expired.pop_front();
                    }
                    hold.expired.extend(hold.in_flight.take());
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
            // Only a carrier leg that can follow a re-offer is sent one; a
            // forwarded call's hold stays with Agent B's forwarder.
            let Some(media) = call
                .established_media
                .as_ref()
                .filter(|media| media.carrier_leg().is_some())
            else {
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
            // Versioned above every SDP this side has sent, agreed or not.
            let offer_sdp = match sdp::build_hold_reoffer(&media.version_base(), offered) {
                Ok(offer) => offer,
                Err(e) => {
                    tracing::warn!(call_id = %call.call_id, error = %e, "hold re-INVITE: this side's SDP cannot be re-offered");
                    hold.refused = Some(offered);
                    continue;
                }
            };
            let carrier_exchanges = media.carrier_exchanges();
            let session_expires = call
                .session_refresh
                .as_ref()
                .map(|r| r.reinvite_header_value());
            let (request, cseq, branch) = call.dialog.build_reinvite_for(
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
                    if let Some(media) = call.established_media.as_mut() {
                        media.note_offer_sent(&offer_sdp);
                    }
                    hold.in_flight = Some(HoldTransaction {
                        cseq,
                        offered,
                        offer_sdp,
                        request,
                        branch,
                        carrier_exchanges,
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
        let hold = &mut call.phone_hold;
        let in_flight = hold.in_flight.as_ref().is_some_and(|tx| tx.cseq == cseq);
        let expired = hold.expired.iter().position(|tx| tx.cseq == cseq);
        if !in_flight && expired.is_none() {
            // A retransmitted final answer to a re-INVITE already settled
            // gets the same ACK again; anything else is not ours.
            if let Some((_, ack)) = hold
                .settled
                .iter()
                .find(|(settled, _)| *settled == cseq && resp.status >= 200)
            {
                let _ = session.transport_mut().and_then(|t| t.send(ack));
                return true;
            }
            return false;
        }
        if resp.status < 200 {
            // Provisional: the carrier is working on it, and over UDP it
            // stops our retransmissions (RFC 3261 §17.1.1.2).
            if let Some(tx) = hold.in_flight.as_mut().filter(|_| in_flight) {
                tx.retransmit = None;
            }
            return true;
        }
        let tx = match expired {
            Some(at) if !in_flight => hold.expired.remove(at),
            _ => hold.in_flight.take(),
        }
        .expect("matched above");
        let expired = expired.is_some() && !in_flight;
        // Every final answer is ACKed (RFC 3261 §13.2.2.4, §17.1.1.3).
        let success = (200..300).contains(&resp.status);
        // An answer to the re-INVITE still open is the call's state. A late
        // one, after Timer B, is only while no offer/answer exchange has
        // completed since it was sent: neither side starts an INVITE while
        // one is open (RFC 3261 §14.1), so the carrier answered it before
        // any later carrier re-INVITE, and before any newer re-INVITE of
        // ours, and applying it would undo those. A newer re-INVITE of ours
        // still open does not count: its answer decides after this one.
        let applies = in_flight
            || (success
                && cseq > call.phone_hold.applied_cseq
                && call
                    .established_media
                    .as_ref()
                    .is_some_and(|media| media.carrier_exchanges() == tx.carrier_exchanges));
        let contact = resp.header("Contact").and_then(super::call::contact_uri);
        let ack = match (success, applies, contact) {
            (true, true, contact) => {
                // A re-INVITE is a target refresh (RFC 3261 §12.2.1.2), and
                // the ACK goes to the target its 2xx names (§13.2.2.4), so
                // the dialog takes it first.
                if let Some(target) = contact {
                    call.dialog.remote_target = target;
                }
                call.dialog.build_ack_for(&call_id, cseq)
            }
            // Not the call's state: ACKed at the target it names, which the
            // dialog does not take.
            (true, false, Some(target)) => call.dialog.build_ack_to(&call_id, cseq, &target),
            (true, false, None) => call.dialog.build_ack_for(&call_id, cseq),
            (false, ..) => call.dialog.build_non2xx_ack_for(&call_id, cseq, &tx.branch),
        };
        if let Err(e) = session.transport_mut().and_then(|t| t.send(&ack)) {
            tracing::warn!(call_id = %call_id, status = resp.status, error = %e, "could not ACK the carrier's answer to the hold re-INVITE");
        }
        let settled = &mut call.phone_hold.settled;
        if settled.len() == SETTLED_KEPT {
            settled.pop_front();
        }
        settled.push_back((cseq, ack));
        if expired && !applies {
            // Timer B already gave up on it: a refusal changes nothing, and
            // a late 2xx that a completed exchange has overtaken is not
            // applied.
            tracing::info!(
                call_id = %call_id,
                status = resp.status,
                direction = tx.offered.as_phone_hold(),
                "late answer to a hold re-INVITE that had timed out; ACKed, not applied"
            );
            return true;
        }
        match resp.status {
            200..=299 => {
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
                        call.phone_hold.applied_cseq = call.phone_hold.applied_cseq.max(cseq);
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
    use super::super::reinvite::tests::{LIVE_OUR_OFFER, LIVE_SETUP_ANSWER};
    use super::*;
    use crate::ims::sip_client::{SipRequest, SipTransport};
    use std::net::UdpSocket;

    use super::super::test_rig::{Rig, CALLER_FROM, OUR_TAG};

    fn cseq_of_request(msg: &str) -> u32 {
        msg.lines()
            .find_map(|l| l.strip_prefix("CSeq: "))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .expect("a CSeq header")
    }

    /// `msg` is the ACK of a non-2xx answer to the re-INVITE with `CSeq`
    /// number `cseq`: the same number, and the INVITE's own branch
    /// (RFC 3261 §17.1.1.3), which the rig's re-INVITE recorded.
    fn assert_non2xx_ack(msg: &str, cseq: u32) {
        assert!(msg.starts_with("ACK "), "{msg}");
        assert!(msg.contains(&format!("CSeq: {cseq} ACK\r\n")), "{msg}");
    }

    /// The Via branch of a request.
    fn branch_of(msg: &str) -> String {
        msg.lines()
            .find(|l| l.starts_with("Via: "))
            .and_then(|l| l.split(";branch=").nth(1))
            .map(|b| b.split(';').next().unwrap_or(b).to_string())
            .expect("a Via branch")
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
        assert_non2xx_ack(&rig.received().expect("the 491 is ACKed"), cseq);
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
        assert_non2xx_ack(&rig.received().expect("the 481 is ACKed"), cseq);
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
        assert_non2xx_ack(&rig.received().expect("the 488 is ACKed"), cseq);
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

    /// Adds a second connected call, `c2`, with its own relay, to `rig`.
    fn with_second_call(rig: &mut Rig) -> std::sync::Arc<crate::ims::carrier_leg::CarrierLeg> {
        use super::super::call::test_active_call;
        let (media, leg) =
            super::super::reinvite::tests::live_established(crate::ims::carrier_leg::Relabel::Any);
        let mut call = test_active_call("c2", "tag-2", "<sip:+919000000002@ims.example>;tag=b2");
        call.established_media = Some(media);
        call.dialog.from = "<sip:me@ims.example>;tag=tag-2".to_string();
        call.dialog.remote_target = "sip:second@example.net".to_string();
        call.dialog.cseq = 40;
        rig.st.calls.push(call);
        leg
    }

    fn phone_hold_on(rig: &mut Rig, call_id: &str, direction: &str) {
        rig.with(|st, _, p| st.on_phone_hold(p, call_id, direction));
    }

    fn respond_on(rig: &mut Rig, call_id: &str, status: u16, cseq: u32, body: &str) -> bool {
        let resp = SipResponse {
            status,
            reason: "x".into(),
            headers: vec![
                ("Call-ID".to_string(), call_id.to_string()),
                ("CSeq".to_string(), format!("{cseq} INVITE")),
                ("Content-Type".to_string(), "application/sdp".to_string()),
            ],
            body: body.to_string(),
        };
        rig.with(|st, session, p| st.on_hold_response(session, p, &resp))
    }

    fn call_id_of(msg: &str) -> String {
        msg.lines()
            .find_map(|l| l.strip_prefix("Call-ID: "))
            .unwrap()
            .to_string()
    }

    /// specs/166 US3: five swaps, each holding one call and resuming the
    /// other at the carrier, each re-INVITE on its own call's dialog. After
    /// every swap exactly one call is `sendrecv` and the other held, and only
    /// the selected call's relay sends toward the carrier.
    #[test]
    fn swapping_five_times_alternates_which_call_is_held_at_the_carrier() {
        let mut rig = Rig::new();
        let leg2 = with_second_call(&mut rig);
        let leg1 = rig.leg.clone();
        // Call 2 was answered, so the phone holds call 1 first.
        let mut active = "c2";
        let mut versions = std::collections::HashMap::from([("c1", 73193689u32), ("c2", 73193689)]);
        phone_hold_on(&mut rig, "c1", "sendonly");
        for swap in 0..=5 {
            let held = if active == "c1" { "c2" } else { "c1" };
            if swap > 0 {
                phone_hold_on(&mut rig, held, "sendonly");
                phone_hold_on(&mut rig, active, "sendrecv");
            }
            rig.drive();
            let mut sent = Vec::new();
            while let Some(msg) = rig.received() {
                if msg.starts_with("INVITE ") {
                    sent.push(msg);
                }
                if sent.len() == if swap == 0 { 1 } else { 2 } {
                    break;
                }
            }
            for invite in &sent {
                let call_id = call_id_of(invite);
                let target = if call_id == "c1" {
                    "sip:caller@example.net"
                } else {
                    "sip:second@example.net"
                };
                assert!(
                    invite.starts_with(&format!("INVITE {target} ")),
                    "own dialog: {invite}"
                );
                let cseq = cseq_of_request(invite);
                let version = versions.get_mut(call_id.as_str()).unwrap();
                let direction = if call_id == held {
                    "a=recvonly"
                } else {
                    "a=sendrecv"
                };
                assert!(respond_on(
                    &mut rig,
                    &call_id,
                    200,
                    cseq,
                    &carrier_answer(direction, *version)
                ));
                *version += 1;
                assert!(rig.received().unwrap().starts_with("ACK "));
            }
            let hold = |id: &str| rig.st.calls.get(id).unwrap().phone_hold.confirmed;
            assert_eq!(
                hold(held),
                MediaDirection::SendOnly,
                "swap {swap}: {held} held at the carrier"
            );
            assert_eq!(
                hold(active),
                MediaDirection::SendRecv,
                "swap {swap}: {active} live"
            );
            let (held_leg, live_leg) = if held == "c1" {
                (&leg1, &leg2)
            } else {
                (&leg2, &leg1)
            };
            assert_eq!(held_leg.state().phone_direction, MediaDirection::SendOnly);
            assert_eq!(live_leg.state().phone_direction, MediaDirection::SendRecv);
            active = held;
        }
    }

    /// specs/166 US3 scenario 2: a phone-side three-way mix takes both calls
    /// off hold, and both carry audio toward the carrier at once.
    #[test]
    fn both_calls_unheld_at_once_carry_audio_both_ways() {
        use crate::ims::carrier_leg::CarrierEnd;
        let mut rig = Rig::new();
        let leg2 = with_second_call(&mut rig);
        phone_hold_on(&mut rig, "c1", "sendonly");
        phone_hold_on(&mut rig, "c1", "sendrecv");
        phone_hold_on(&mut rig, "c2", "sendrecv");
        for leg in [rig.leg.clone(), leg2] {
            let state = leg.state();
            assert!(CarrierEnd::Destination(leg.clone()).may_send(&state));
            assert!(CarrierEnd::Destination(leg.clone()).may_send_dtmf(&state));
            assert!(CarrierEnd::Source(leg).may_send(&state));
        }
    }

    /// Per-call transactions are independent: a 491 on one call delays only
    /// that call's retry, never the other call's hold.
    #[test]
    fn a_glare_on_one_call_does_not_delay_the_others_hold() {
        let mut rig = Rig::new();
        with_second_call(&mut rig);
        phone_hold_on(&mut rig, "c1", "sendonly");
        rig.drive();
        let first = rig.received().unwrap();
        assert_eq!(call_id_of(&first), "c1");
        assert!(respond_on(&mut rig, "c1", 491, cseq_of_request(&first), ""));
        assert_non2xx_ack(
            &rig.received().expect("the 491 is ACKed"),
            cseq_of_request(&first),
        );
        phone_hold_on(&mut rig, "c2", "inactive");
        rig.drive();
        let second = rig.received().expect("c2's hold goes out at once");
        assert_eq!(call_id_of(&second), "c2");
        assert!(second.contains("a=inactive"));
        assert!(rig
            .st
            .calls
            .get("c1")
            .unwrap()
            .phone_hold
            .retry_at
            .is_some());
        assert!(rig
            .st
            .calls
            .get("c2")
            .unwrap()
            .phone_hold
            .retry_at
            .is_none());
    }

    /// FR-018: each hold step is logged with the call it concerns.
    #[test]
    fn the_hold_logs_name_the_call_and_what_happened() {
        use crate::modules::at_worker::test_log::capture;
        let mut rig = Rig::new();
        let ((), logs) = capture(|| {
            rig.phone_hold("sendonly");
            rig.drive();
            let cseq = cseq_of_request(&rig.received().unwrap());
            assert!(rig.respond(491, cseq, None));
            rig.received().expect("the 491's ACK");
            rig.drive_at(Instant::now() + Duration::from_secs(5));
            let cseq = cseq_of_request(&rig.received().unwrap());
            assert!(rig.respond(488, cseq, None));
            rig.received().expect("the 488's ACK");
            rig.phone_hold("inactive");
            rig.drive();
            let cseq = cseq_of_request(&rig.received().unwrap());
            assert!(rig.respond(200, cseq, Some(&carrier_answer("a=inactive", 73193689))));
        });
        for (phrase, fields) in [
            (
                "phone hold",
                &[
                    "call_id=c1",
                    "direction=\"sendonly\"",
                    "propagate_hold=true",
                ][..],
            ),
            (
                "sending hold re-INVITE",
                &["call_id=c1", "direction=\"sendonly\""][..],
            ),
            (
                "hold re-INVITE glare; retrying",
                &["call_id=c1", "after_ms="][..],
            ),
            ("carrier refused hold", &["call_id=c1", "status=488"][..]),
            (
                "carrier accepted hold",
                &["call_id=c1", "direction=\"inactive\""][..],
            ),
        ] {
            let line = logs
                .lines()
                .find(|l| l.contains(phrase))
                .unwrap_or_else(|| panic!("no {phrase:?} in {logs}"));
            for field in fields {
                // A `&str` field logs quoted, a `%` one bare.
                let quoted = field
                    .split_once('=')
                    .map(|(k, v)| format!("{k}=\"{}\"", v.trim_matches('"')))
                    .unwrap_or_default();
                assert!(
                    line.contains(field) || line.contains(&quoted),
                    "{phrase}: {field} missing from {line}"
                );
            }
        }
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
        assert!(rig.nothing_received(), "no re-INVITE for a forwarded call");
        assert!(
            rig.hold().held(),
            "the phone's hold is still recorded, so status shows it (FR-016)"
        );
        assert!(rig.hold().in_flight.is_none());
    }

    /// RFC 3261 §17.1.1.3: a non-2xx final answer is ACKed on the
    /// re-INVITE's own branch, and a retransmission of it is ACKed again;
    /// otherwise the carrier resends it until its Timer H.
    #[test]
    fn a_refusal_is_acked_on_the_reinvites_branch_and_again_when_resent() {
        let mut rig = Rig::new();
        rig.phone_hold("inactive");
        rig.drive();
        let invite = rig.received().unwrap();
        let cseq = cseq_of_request(&invite);
        assert!(rig.respond(488, cseq, None));
        let ack = rig.received().expect("the 488 is ACKed");
        assert_non2xx_ack(&ack, cseq);
        assert_eq!(branch_of(&ack), branch_of(&invite), "{ack}");
        assert!(rig.respond(488, cseq, None), "a resent 488 is still ours");
        let again = rig.received().expect("the resent 488 is ACKed again");
        assert_eq!(again, ack);
        assert!(rig.nothing_received(), "and nothing else is sent");
    }

    /// A 2xx that comes after Timer B gave up is still ACKed (an unACKed
    /// 2xx makes the carrier end the call), and taken as accepted, since
    /// nothing newer is open.
    #[test]
    fn a_2xx_after_timer_b_is_acked_and_accepted() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        let cseq = cseq_of_request(&rig.received().unwrap());
        rig.drive_at(start + HOLD_TIMER_B);
        assert!(rig.hold().in_flight.is_none(), "Timer B gave up");
        assert!(rig.respond(200, cseq, Some(&carrier_answer("a=recvonly", 73193689))));
        let ack = rig.received().expect("the late 2xx is ACKed");
        assert!(
            ack.starts_with("ACK sip:sbc@198.51.100.48:5060 SIP/2.0\r\n"),
            "{ack}"
        );
        assert!(ack.contains(&format!("CSeq: {cseq} ACK\r\n")), "{ack}");
        assert_eq!(rig.hold().confirmed, MediaDirection::SendOnly);
        rig.drive();
        assert!(rig.nothing_received(), "nothing more is owed");
    }

    /// A 2xx to re-INVITE `cseq` of call `c1`, naming `contact`.
    fn respond_with_contact(rig: &mut Rig, cseq: u32, contact: &str, body: &str) -> bool {
        let resp = SipResponse {
            status: 200,
            reason: "OK".into(),
            headers: vec![
                ("Call-ID".to_string(), "c1".to_string()),
                ("CSeq".to_string(), format!("{cseq} INVITE")),
                ("Contact".to_string(), contact.to_string()),
                ("Content-Type".to_string(), "application/sdp".to_string()),
            ],
            body: body.to_string(),
        };
        rig.with(|st, session, p| st.on_hold_response(session, p, &resp))
    }

    fn version_of(msg: &str) -> u64 {
        crate::ims::sdp::origin_version(msg).expect("an o= line")
    }

    /// A timed-out re-INVITE A, then a newer one B the carrier accepts, then
    /// A's late 2xx: ACKed at the target A's 2xx names, but neither the
    /// direction, the SDP nor the dialog's target goes back to A's. B's
    /// offer is versioned above A's, which the carrier may have applied.
    #[test]
    fn a_late_2xx_after_a_newer_exchange_is_acked_but_not_applied() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        let a = rig.received().unwrap();
        rig.drive_at(start + HOLD_TIMER_B);
        rig.phone_hold("inactive");
        rig.drive_at(start + HOLD_TIMER_B);
        let b = rig.received().expect("the newer hold goes out");
        assert!(b.contains("a=inactive"), "{b}");
        assert_eq!(
            version_of(&b),
            version_of(&a) + 1,
            "never A's version again"
        );
        let b_answer = carrier_answer("a=inactive", 73193689);
        assert!(respond_with_contact(
            &mut rig,
            cseq_of_request(&b),
            "<sip:sbc@198.51.100.48:5060>",
            &b_answer
        ));
        let b_ack = rig.received().expect("B's 2xx is ACKed");
        assert_eq!(rig.hold().confirmed, MediaDirection::Inactive);
        let after_b = rig
            .st
            .calls
            .get("c1")
            .unwrap()
            .established_media
            .as_ref()
            .unwrap()
            .local_sdp()
            .to_string();

        assert!(respond_with_contact(
            &mut rig,
            cseq_of_request(&a),
            "<sip:old@198.51.100.99:5060>",
            &carrier_answer("a=recvonly", 73193690)
        ));
        let a_ack = rig.received().expect("A's late 2xx is ACKed");
        assert!(
            a_ack.starts_with("ACK sip:old@198.51.100.99:5060 SIP/2.0\r\n"),
            "{a_ack}"
        );
        assert!(
            a_ack.contains(&format!("CSeq: {} ACK\r\n", cseq_of_request(&a))),
            "{a_ack}"
        );
        let call = rig.st.calls.get("c1").unwrap();
        assert_eq!(
            call.phone_hold.confirmed,
            MediaDirection::Inactive,
            "B's still"
        );
        assert_eq!(
            call.dialog.remote_target, "sip:sbc@198.51.100.48:5060",
            "B's target still"
        );
        assert_eq!(
            call.established_media.as_ref().unwrap().local_sdp(),
            after_b,
            "B's SDP still"
        );

        // B's 2xx resent after that still gets B's ACK.
        assert!(respond_with_contact(
            &mut rig,
            cseq_of_request(&b),
            "<sip:sbc@198.51.100.48:5060>",
            &b_answer
        ));
        assert_eq!(rig.received().expect("B's ACK again"), b_ack);
    }

    /// A's late 2xx while the newer B is still open: the carrier answered A
    /// before B (RFC 3261 §14.1), so A is the call's state until B's own
    /// answer, which then decides.
    #[test]
    fn a_late_2xx_while_a_newer_reinvite_is_open_applies_until_the_newer_answer() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        let a = rig.received().unwrap();
        rig.drive_at(start + HOLD_TIMER_B);
        rig.phone_hold("inactive");
        rig.drive_at(start + HOLD_TIMER_B);
        let b = rig.received().unwrap();
        assert!(rig.respond(
            200,
            cseq_of_request(&a),
            Some(&carrier_answer("a=recvonly", 73193689))
        ));
        assert!(rig.received().unwrap().starts_with("ACK "));
        assert_eq!(rig.hold().confirmed, MediaDirection::SendOnly, "A's");
        assert_eq!(
            rig.hold().in_flight.as_ref().map(|tx| tx.cseq),
            Some(cseq_of_request(&b)),
            "B is still the open one"
        );
        assert!(rig.respond(
            200,
            cseq_of_request(&b),
            Some(&carrier_answer("a=inactive", 73193690))
        ));
        assert!(rig.received().unwrap().starts_with("ACK "));
        assert_eq!(rig.hold().confirmed, MediaDirection::Inactive, "then B's");
    }

    /// The carrier's in-dialog re-INVITE to call `c1` with `CSeq` `cseq` and
    /// `body` (`None`: offerless), answered by the loop; the answer it sent.
    fn carrier_reinvite(rig: &mut Rig, cseq: u32, body: Option<&str>) -> String {
        let body_headers = body.map_or_else(
            || "Content-Length: 0\r\n\r\n".to_string(),
            |b| {
                format!(
                    "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{b}",
                    b.len()
                )
            },
        );
        let raw = format!(
            "INVITE sip:me@ims.example SIP/2.0\r\n\
             Via: SIP/2.0/UDP 198.51.100.48:5060;branch=z9hG4bKcarrier{cseq}\r\n\
             From: {CALLER_FROM}\r\n\
             To: <sip:me@ims.example>;tag={OUR_TAG}\r\n\
             Call-ID: c1\r\nCSeq: {cseq} INVITE\r\n{body_headers}"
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
        String::from_utf8_lossy(&buf[..n]).to_string()
    }

    /// The carrier's `ACK` of its re-INVITE `cseq` to call `c1`, carrying
    /// `answer`, as the loop takes it.
    fn carrier_ack(rig: &mut Rig, cseq: u32, answer: &str) {
        let raw = format!(
            "ACK sip:me@ims.example SIP/2.0\r\n\
             Via: SIP/2.0/UDP 198.51.100.48:5060;branch=z9hG4bKack{cseq}\r\n\
             From: {CALLER_FROM}\r\n\
             To: <sip:me@ims.example>;tag={OUR_TAG}\r\n\
             Call-ID: c1\r\nCSeq: {cseq} ACK\r\n\
             Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{answer}",
            answer.len()
        );
        let req = SipRequest::try_parse(raw.as_bytes()).unwrap().unwrap().0;
        assert_eq!(rig.st.take_refresh_answer(&req), Some(Ok(())));
    }

    /// Greptile on PR #248: A timed out, then the carrier refreshed the call
    /// with an offerless re-INVITE, which this side answered with the SDP
    /// agreed before A and the carrier's ACK completed. A's late 2xx is
    /// ACKed but does not undo that exchange: the direction, the SDP and the
    /// dialog's target stay as it left them. The offer in that 200 is
    /// versioned above A's (RFC 3264 §8).
    #[test]
    fn a_late_2xx_after_an_offerless_carrier_refresh_is_acked_but_not_applied() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        let a = rig.received().unwrap();
        rig.drive_at(start + HOLD_TIMER_B);

        let ok = carrier_reinvite(&mut rig, 20, None);
        assert!(ok.starts_with("SIP/2.0 200 OK\r\n"), "{ok}");
        let offer = ok.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(version_of(offer), version_of(&a) + 1, "above A's");
        assert_eq!(
            sdp::parse_offer(offer).unwrap().direction,
            MediaDirection::SendRecv,
            "the content agreed before A"
        );
        carrier_ack(&mut rig, 20, &carrier_answer("a=sendrecv", 73193689));
        let after_refresh = rig
            .st
            .calls
            .get("c1")
            .unwrap()
            .established_media
            .as_ref()
            .unwrap()
            .local_sdp()
            .to_string();
        assert_eq!(after_refresh, offer);
        let target = rig.st.calls.get("c1").unwrap().dialog.remote_target.clone();

        assert!(respond_with_contact(
            &mut rig,
            cseq_of_request(&a),
            "<sip:old@198.51.100.99:5060>",
            &carrier_answer("a=recvonly", 73193690)
        ));
        let a_ack = rig.received().expect("A's late 2xx is ACKed");
        assert!(
            a_ack.starts_with("ACK sip:old@198.51.100.99:5060 SIP/2.0\r\n"),
            "{a_ack}"
        );
        let call = rig.st.calls.get("c1").unwrap();
        assert_eq!(call.phone_hold.confirmed, MediaDirection::SendRecv);
        assert_eq!(call.dialog.remote_target, target, "the target stays");
        assert_eq!(
            call.established_media.as_ref().unwrap().local_sdp(),
            after_refresh,
            "the refresh's SDP stays"
        );
        assert!(rig.leg.state().sending, "the carrier leg is not held");
    }

    /// A carrier refresh with an unchanged offer, answered 200 after A timed
    /// out, also completes an exchange A's late 2xx must not undo; its
    /// answer is versioned above A's.
    #[test]
    fn a_late_2xx_after_a_carrier_refresh_with_an_offer_is_not_applied() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        let a = rig.received().unwrap();
        rig.drive_at(start + HOLD_TIMER_B);
        let ok = carrier_reinvite(&mut rig, 20, Some(LIVE_SETUP_ANSWER));
        assert!(ok.starts_with("SIP/2.0 200 OK\r\n"), "{ok}");
        let answer = ok.split("\r\n\r\n").nth(1).unwrap();
        assert!(version_of(answer) > version_of(&a), "{answer}");
        assert!(rig.respond(
            200,
            cseq_of_request(&a),
            Some(&carrier_answer("a=recvonly", 73193690))
        ));
        assert!(rig.received().unwrap().starts_with("ACK "));
        assert_eq!(rig.hold().confirmed, MediaDirection::SendRecv);
    }

    /// Two re-INVITEs time out in turn: a late final answer to either is
    /// ACKed, not only to the latest.
    #[test]
    fn late_answers_to_two_timed_out_reinvites_are_both_acked() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        let a = rig.received().unwrap();
        rig.drive_at(start + HOLD_TIMER_B);
        rig.phone_hold("inactive");
        rig.drive_at(start + HOLD_TIMER_B);
        let b = rig.received().unwrap();
        rig.drive_at(start + HOLD_TIMER_B * 2);
        assert!(rig.hold().in_flight.is_none(), "both timed out");
        assert!(rig.respond(488, cseq_of_request(&a), None));
        assert_non2xx_ack(
            &rig.received().expect("A's refusal is ACKed"),
            cseq_of_request(&a),
        );
        assert!(rig.respond(
            200,
            cseq_of_request(&b),
            Some(&carrier_answer("a=inactive", 73193689))
        ));
        assert!(rig
            .received()
            .expect("B's 2xx is ACKed")
            .starts_with("ACK "));
        assert_eq!(rig.hold().confirmed, MediaDirection::Inactive);
    }

    /// A and then B time out, and two late 2xx come in, either order: the
    /// carrier answered A before B, so B's is the call's state either way.
    #[test]
    fn of_two_late_2xx_the_newer_reinvites_wins_whichever_arrives_first() {
        for a_first in [true, false] {
            let mut rig = Rig::new();
            rig.phone_hold("sendonly");
            let start = Instant::now();
            rig.drive_at(start);
            let a = cseq_of_request(&rig.received().unwrap());
            rig.drive_at(start + HOLD_TIMER_B);
            rig.phone_hold("inactive");
            rig.drive_at(start + HOLD_TIMER_B);
            let b = cseq_of_request(&rig.received().unwrap());
            rig.drive_at(start + HOLD_TIMER_B * 2);
            let a_answer = carrier_answer("a=recvonly", 73193689);
            let b_answer = carrier_answer("a=inactive", 73193690);
            let order = if a_first {
                [(a, &a_answer), (b, &b_answer)]
            } else {
                [(b, &b_answer), (a, &a_answer)]
            };
            for (cseq, answer) in order {
                assert!(rig.respond(200, cseq, Some(answer)));
                let ack = rig.received().expect("every late 2xx is ACKed");
                assert!(ack.contains(&format!("CSeq: {cseq} ACK\r\n")), "{ack}");
            }
            assert_eq!(
                rig.hold().confirmed,
                MediaDirection::Inactive,
                "B's (A first: {a_first})"
            );
            assert!(!rig.leg.state().sending, "{a_first}");
        }
    }

    /// A timed out, and the newer B was refused: nothing has been agreed
    /// since A, so A's late 2xx is the call's state (the carrier applied A,
    /// which may be why it refused B).
    #[test]
    fn a_late_2xx_after_a_newer_refusal_is_applied() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        let a = rig.received().unwrap();
        rig.drive_at(start + HOLD_TIMER_B);
        rig.phone_hold("inactive");
        rig.drive_at(start + HOLD_TIMER_B);
        let b = rig.received().unwrap();
        assert!(rig.respond(491, cseq_of_request(&b), None));
        rig.received().expect("the 491's ACK");
        assert!(rig.respond(
            200,
            cseq_of_request(&a),
            Some(&carrier_answer("a=recvonly", 73193689))
        ));
        assert!(rig.received().unwrap().starts_with("ACK "));
        assert_eq!(
            rig.hold().confirmed,
            MediaDirection::SendOnly,
            "A's, as the carrier has it"
        );
    }

    /// RFC 3264 §8: after a refused offer, the next one is versioned above
    /// it, not at the same version with other content.
    #[test]
    fn the_offer_after_a_refused_one_has_a_higher_version() {
        let mut rig = Rig::new();
        rig.phone_hold("inactive");
        rig.drive();
        let first = rig.received().unwrap();
        assert!(rig.respond(488, cseq_of_request(&first), None));
        rig.received().expect("the ACK");
        rig.phone_hold("sendonly");
        rig.drive();
        let second = rig.received().unwrap();
        assert_eq!(version_of(&second), version_of(&first) + 1);
    }

    /// A late refusal after Timer B is ACKed and changes nothing more.
    #[test]
    fn a_refusal_after_timer_b_is_acked() {
        let mut rig = Rig::new();
        rig.phone_hold("sendonly");
        let start = Instant::now();
        rig.drive_at(start);
        let cseq = cseq_of_request(&rig.received().unwrap());
        rig.drive_at(start + HOLD_TIMER_B);
        assert!(rig.respond(503, cseq, None));
        assert_non2xx_ack(&rig.received().expect("the late 503 is ACKed"), cseq);
        assert_eq!(rig.hold().confirmed, MediaDirection::SendRecv);
        assert_eq!(rig.st.calls.len(), 1);
    }

    /// A refusal is not offered again while the phone keeps asking for the
    /// same direction, but a new request from the phone for it is: refused
    /// `inactive`, resumed, then `inactive` again sends a re-INVITE. The
    /// same holds after Timer B.
    #[test]
    fn a_refused_direction_is_offered_again_after_the_phone_changes_its_mind() {
        let mut rig = Rig::new();
        rig.phone_hold("inactive");
        rig.drive();
        let cseq = cseq_of_request(&rig.received().unwrap());
        assert!(rig.respond(488, cseq, None));
        rig.received().expect("the ACK");
        rig.phone_hold("inactive");
        rig.drive();
        assert!(rig.nothing_received(), "the same request is not retried");
        rig.phone_hold("sendrecv");
        rig.drive();
        assert!(rig.nothing_received(), "sendrecv is what the carrier has");
        rig.phone_hold("inactive");
        rig.drive();
        let again = rig.received().expect("a new hold is offered");
        assert!(again.contains("a=inactive"), "{again}");

        // After Timer B, likewise.
        let start = Instant::now();
        rig.drive_at(start + HOLD_TIMER_B);
        assert!(rig.hold().in_flight.is_none());
        rig.phone_hold("sendrecv");
        rig.phone_hold("inactive");
        rig.drive_at(start + HOLD_TIMER_B);
        let third = rig.received().expect("offered again after Timer B");
        assert!(third.contains("a=inactive"), "{third}");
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
