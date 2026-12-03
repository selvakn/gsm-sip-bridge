//! A bridged call's state, and every way one can end.
//!
//! Split out of `agent::mod` because a call outlives the message that created
//! it: [`ActiveCall`] is handed between the inbound and outbound paths and
//! then torn down by any of four different triggers (carrier `BYE`, a PBX-side
//! `CallEnded`, Agent B's control connection dropping, or a lost network
//! attachment). Collecting them here is what makes it checkable that all four
//! report the call the same way.

use super::observability;
use super::reinvite::EstablishedMedia;
use super::session_refresh::SessionRefreshState;
use crate::ims::lifecycle::{BridgedCall, MAX_CALLS_PER_LINE};
use crate::ims::session::respond;
use crate::ims::session::Inbound;
use crate::ims::sip_client::{
    build_200_ok_bye, build_bye, build_in_dialog_ack, build_reinvite, build_update, random_hex,
    ByeRequest, InDialogRequest, SipRequest, SipSink, UpdateRequest,
};
use crate::vowifi::control::{read_msg, reason, write_msg, ControlMessage};
use jiff::Timestamp;
use std::io::BufReader;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Answers "is the network attachment still up?" during a call, so a call whose
/// attachment genuinely dies mid-call can be ended with the cause stated,
/// distinct from the caller hanging up (FR-011).
///
/// Returns `true` while attached. LTE-only — the cellular path reads `CEREG`;
/// the Wi-Fi path passes `None`, because its ePDG tunnel is charon's to watch
/// and a lost tunnel already surfaces as the control connection dropping.
///
/// It is consulted only *during* a call and only after the media has stalled,
/// so it costs no modem traffic on a healthy call, and confirming genuine loss
/// before ending a call is what keeps a transient silence from being mistaken
/// for a dropped attachment.
pub(crate) type AttachmentHook = dyn Fn() -> bool + Send + Sync;

/// How long the carrier leg may carry no audio before the attachment is
/// checked. A real conversation with DTX still sends comfort-noise frames, so a
/// full stall this long is already abnormal; the check then decides whether it
/// is silence or a genuinely dead attachment.
const MEDIA_STALL_BEFORE_ATTACHMENT_CHECK: Duration = Duration::from_secs(6);

/// Consecutive attachment checks that must report "down" before a call is ended
/// for attachment loss. More than one so a single glitched `CEREG` read cannot
/// tear down a live call.
const ATTACHMENT_LOSS_CONFIRMATIONS: u32 = 2;

/// Minimum gap between attachment probes once the media has stalled — so a
/// stalled call is confirmed dead over a few seconds, not hammered at the
/// dispatch loop's fast poll rate.
const ATTACHMENT_PROBE_INTERVAL: Duration = Duration::from_secs(2);

/// Holds what's needed to tear a bridged call down again once a `BYE`
/// arrives — the control connection Agent B expects `CallEnded` on, and the
/// flag that stops the background RTP relay threads.
pub(super) struct ActiveCall {
    pub(super) control: TcpStream,
    /// Agent B's side of the control channel. Kept alive for the whole call so
    /// the dispatch loop hears about a hangup that starts on the *PBX* side —
    /// without it, only a carrier-originated `BYE` could ever end a call, and
    /// hanging up the SIP extension would leave the caller on a dead line.
    pub(super) ctrl_rx: mpsc::Receiver<ControlMessage>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) call_id: String,
    pub(super) to_tag: String,
    /// What's needed to hang up on the carrier ourselves, captured from the
    /// INVITE while we still had it.
    pub(super) dialog: DialogInfo,
    /// Observability bookkeeping (specs/014-vowifi-metrics-restore): who
    /// called and when the call was answered, needed at hangup time to
    /// report `CallCompleted`/write the history row.
    pub(super) caller: String,
    pub(super) answered_at: Timestamp,
    pub(super) answered_instant: Instant,
    /// Per-direction packet counts on the carrier leg, read at teardown for the
    /// FR-017 one-way-audio verdict.
    pub(super) meter: crate::ims::media_stats::MediaMeter,
    /// The transport-agnostic lifecycle record for this call (`ims::lifecycle`).
    /// A live `ActiveCall` only exists once the call actually bridged, so this
    /// is created already advanced to `CallStage::Bridged`; the dispatch loop
    /// attributes its ending through it so end-cause and success are decided by
    /// one model, not restated at each teardown site.
    pub(super) lifecycle: BridgedCall,
    /// What's needed to resend the exact `200 OK` that answered this call's
    /// INVITE, if a retransmission of it arrives (RFC 3261 §17.2.1;
    /// specs/042-dialog-transaction-identity). `None` for a call this side
    /// placed itself (UAC role, `origination.rs`) — an outbound-placed call
    /// never had an inbound INVITE of its own to answer, so any INVITE later
    /// naming that dialog is a modification attempt, never a retransmission.
    pub(super) answered_invite: Option<CachedInviteAnswer>,
    /// Shared state with this call's per-call RTCP thread (specs/046
    /// RTP-01), read at teardown for the far end's and this side's own
    /// media-quality figures. `None` when the call has no RTCP endpoint at
    /// all — either tier 3 (no port could be obtained) or a call outside
    /// this feature's scope (FR-023: only the carrier leg of *answered*
    /// calls carries one; an outbound-placed call never does).
    pub(super) rtcp: Option<RtcpHandle>,
    /// RFC 4028 session-timer refresh state (specs/049), set from the
    /// outbound call's `200 OK`, and replaced by every carrier
    /// session-refresh re-INVITE this bridge accepts (on a call in either
    /// direction — `agent::reinvite`). `None` for an inbound-answered call
    /// until such a re-INVITE, for an outbound call whose `200 OK` carried
    /// no `Session-Expires` (no obligation), and after a refresh re-INVITE
    /// that carried none (RFC 4028 §9: no session timer).
    pub(super) session_refresh: Option<SessionRefreshState>,
    /// The session description agreed at setup, against which a carrier's
    /// re-INVITE is judged a session refresh (answered with the same SDP)
    /// or a real modification (still declined) — `agent::reinvite`. `None`
    /// when the carrier's SDP had no `o=` line to compare with; every
    /// re-INVITE on that call is declined, as before.
    pub(super) established_media: Option<EstablishedMedia>,
    /// The phone/PBX's hold and this side's re-INVITE passing it on to the
    /// carrier (specs/166 US2, `agent::hold`).
    pub(super) phone_hold: super::hold::PhoneHoldState,
    /// FR-011 mid-call attachment watch: this call's own media baseline, so
    /// one call's silence is never judged against another's counts (it was
    /// `LoopState::watch`, reset per call, before a line could hold two).
    pub(super) watch: AttachmentWatch,
}

/// The calls a line has connected: one, or two with call waiting on
/// (specs/166 FR-002). Every handler addresses its call by the Call-ID the
/// request or control message names, so "which call" is a lookup, never an
/// order; nothing may rely on the order calls are held in.
///
/// Admission (`ims::lifecycle::Admission::for_line`) is what keeps this at
/// most [`MAX_CALLS_PER_LINE`]; `push` only checks it in debug builds.
#[derive(Default)]
pub(super) struct LineCalls {
    calls: Vec<ActiveCall>,
}

impl LineCalls {
    pub(super) fn get(&self, call_id: &str) -> Option<&ActiveCall> {
        self.calls.iter().find(|c| c.call_id == call_id)
    }

    pub(super) fn get_mut(&mut self, call_id: &str) -> Option<&mut ActiveCall> {
        self.calls.iter_mut().find(|c| c.call_id == call_id)
    }

    /// Removes and returns the call with `call_id`, leaving any other.
    pub(super) fn take(&mut self, call_id: &str) -> Option<ActiveCall> {
        let i = self.calls.iter().position(|c| c.call_id == call_id)?;
        Some(self.calls.remove(i))
    }

    /// Removes every call, for the teardowns that end them all (FR-017: a
    /// lost registration, tunnel or attachment).
    pub(super) fn take_all(&mut self) -> Vec<ActiveCall> {
        std::mem::take(&mut self.calls)
    }

    pub(super) fn push(&mut self, call: ActiveCall) {
        debug_assert!(
            self.calls.len() < MAX_CALLS_PER_LINE,
            "admission lets at most {MAX_CALLS_PER_LINE} calls onto a line"
        );
        self.calls.push(call);
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &ActiveCall> {
        self.calls.iter()
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut ActiveCall> {
        self.calls.iter_mut()
    }

    /// The Call-IDs of the calls up, for the checks that only ask whether a
    /// request names one of them.
    pub(super) fn call_ids(&self) -> impl Iterator<Item = &str> {
        self.calls.iter().map(|c| c.call_id.as_str())
    }

    pub(super) fn len(&self) -> usize {
        self.calls.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }
}

impl ActiveCall {
    /// This call as the web UI shows it in progress (specs/122-management-
    /// webui). A call this side answered kept the INVITE it answered; one it
    /// placed did not.
    pub(super) fn live_call(&self) -> observability::LiveCall {
        observability::LiveCall {
            call_id: self.call_id.clone(),
            remote: self.caller.clone(),
            direction: if self.answered_invite.is_some() {
                crate::control::protocol::CallDirectionWire::Inbound
            } else {
                crate::control::protocol::CallDirectionWire::Outbound
            },
            started_at_unix: u64::try_from(self.answered_at.as_second()).unwrap_or(0),
            answered: true,
            receive: self
                .rtcp
                .as_ref()
                .map(|r| (Arc::clone(&r.receive), r.clock_rate)),
            far_end: self.rtcp.as_ref().map(|r| Arc::clone(&r.far_end)),
            held: self.phone_hold.held(),
        }
    }
}

/// See [`ActiveCall::rtcp`]. Holds only what teardown needs to *read* — the
/// RTCP thread itself owns the socket and the send-side accounting, and
/// exits on its own once it observes `ActiveCall::stop` (research.md
/// Decision 2: no teardown call site needs to change for this).
pub(super) struct RtcpHandle {
    pub(super) far_end: Arc<Mutex<crate::ims::rtcp::FarEndQuality>>,
    pub(super) receive: Arc<Mutex<crate::ims::media_stats::ReceiveTracker>>,
    /// The carrier leg's clock rate, needed to convert `receive`'s jitter
    /// (in RTP timestamp units) into a duration at read time.
    pub(super) clock_rate: u32,
}

/// See [`ActiveCall::answered_invite`].
pub(super) struct CachedInviteAnswer {
    /// The raw `CSeq` header value of the INVITE this side answered (e.g.
    /// `"1 INVITE"`). RFC 3261 §12.2.2 requires every subsequent in-dialog
    /// request to carry a strictly higher CSeq, so an exact match can only be
    /// a retransmission of this same transaction, never a fresh re-INVITE.
    pub(super) invite_cseq: String,
    pub(super) contact: String,
    pub(super) answer_sdp: String,
}

/// How an inbound `INVITE` naming the call already active on this line
/// relates to the answer already given for it (specs/042-dialog-transaction-identity,
/// MT-01/MT-02).
pub(super) enum InDialogInvite {
    /// Same Call-ID, identical CSeq to the INVITE already answered.
    RetransmittedOriginal,
    /// Same Call-ID, anything else — a genuine re-INVITE, or any inbound
    /// INVITE naming a call this side placed itself (which never has a
    /// cached answer to retransmit).
    ReInvite,
}

/// Classifies an inbound INVITE that has already been confirmed to name the
/// active call's `Call-ID` — see [`InDialogInvite`].
pub(super) fn classify_in_dialog_invite(
    req: &SipRequest,
    answered_invite: Option<&CachedInviteAnswer>,
) -> InDialogInvite {
    match answered_invite {
        Some(cached) if req.header("CSeq") == Some(cached.invite_cseq.as_str()) => {
            InDialogInvite::RetransmittedOriginal
        }
        _ => InDialogInvite::ReInvite,
    }
}

/// The dialog state needed to send an in-dialog request (a `BYE`) on a call we
/// answered as a UAS. See `sip_client::ByeRequest` for the role reversal.
pub(super) struct DialogInfo {
    /// The caller's `Contact` URI — where in-dialog requests must be sent.
    pub(super) remote_target: String,
    /// `Record-Route` from the INVITE, reversed.
    pub(super) route_headers: Vec<String>,
    /// Our `From` on outgoing in-dialog requests: the INVITE's `To` plus our tag.
    pub(super) from: String,
    /// Our `To`: the INVITE's `From`, tag included.
    pub(super) to: String,
    pub(super) local_addr: SocketAddr,
    pub(super) use_tcp: bool,
    /// Our own CSeq counter for this dialog: the number the **next** request
    /// this side sends on it takes. On a call we answered, the caller's CSeq
    /// space is theirs and ours starts fresh; on one we placed, it follows
    /// the INVITE's. Every builder that sends a new request uses it and then
    /// moves it on, so this side's UPDATE, re-INVITE and BYE are strictly
    /// increasing and contiguous (RFC 3261 §12.2.1.1). It used to be moved on
    /// *before* use by the `UPDATE` builder only, which left a later `BYE`
    /// reusing the `UPDATE`'s number (found in specs/166).
    pub(super) cseq: u32,
    /// `Security-Verify` echo of the association this call's requests go out
    /// under (`None` when it negotiated no Gm SA). Captured here, like
    /// `local_addr` and `use_tcp`. A re-authentication replaces the association
    /// during a call (the registration refresh is never held for one), so
    /// `activate_swap` in `registration_refresh.rs` rewrites `local_addr` and
    /// this at the switch; nothing else may assume they stay fixed.
    pub(super) security_verify: Option<String>,
    /// The carrier's side of the dialog's sequence numbers: the highest `CSeq`
    /// of a carrier request this side has processed on it (RFC 3261 §12.2.2's
    /// "remote sequence number"). On a call we answered it starts at the
    /// INVITE's; on one we placed it is empty until the carrier's first
    /// request. Only the requests that change the dialog (a re-INVITE, an
    /// `UPDATE`) move it, so it can lag the carrier's real count, which only
    /// ever lets an old request through, never refuses a new one. See
    /// [`admit_peer_request`](Self::admit_peer_request).
    pub(super) remote_cseq: Option<u32>,
    /// The answers sent to the carrier's re-INVITEs and `UPDATE`s on this
    /// dialog that it may still retransmit, each resent unchanged to a
    /// retransmission of its own request (RFC 3261 §17.2.1, §17.2.2). One per
    /// transaction, not one per dialog: a body-less `UPDATE` may cross a
    /// re-INVITE still awaiting its `ACK` (RFC 3311 §5.1), and that
    /// re-INVITE's retransmission must still get its `200 OK`, though its
    /// `CSeq` is now below [`remote_cseq`](Self::remote_cseq).
    pub(super) peer_answers: Vec<PeerAnswer>,
}

/// How long a carrier may retransmit its request, and so how long its answer
/// is kept to resend: 64 × T1, Timer B for an INVITE and Timer F for an
/// `UPDATE`, equal at the IMS T1 of 2 s.
const PEER_ANSWER_LIFETIME: Duration = super::reg_subscription::TIMER_F;

/// At most this many answers are kept per dialog; the oldest goes first. A
/// carrier has one or two transactions open on a dialog at a time.
const MAX_PEER_ANSWERS: usize = 8;

/// A `CSeq` header value's number and method (`"2 UPDATE"`).
fn parse_cseq(value: &str) -> Option<(u32, &str)> {
    let mut parts = value.split_whitespace();
    let number = parts.next()?.parse().ok()?;
    Some((number, parts.next()?))
}

/// See [`DialogInfo::peer_answers`].
pub(super) struct PeerAnswer {
    cseq: u32,
    method: String,
    response: String,
    /// When the carrier can no longer be retransmitting the request.
    until: Instant,
}

/// How a carrier re-INVITE or `UPDATE` on an established dialog relates to
/// the ones already processed on it ([`DialogInfo::admit_peer_request`]).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PeerRequest {
    /// Newer than any processed: handle it. The dialog has already recorded
    /// its `CSeq`.
    New,
    /// The request answered last, sent again: resend this answer and change
    /// nothing.
    Retransmitted(String),
    /// Older than the last one processed, and not a retransmission of a
    /// request whose answer is still kept (a delayed copy over UDP): refuse it
    /// `500` and change nothing (RFC 3261 §12.2.2), so it cannot undo the
    /// newer request's timer terms or target.
    OutOfOrder { last: u32 },
}

impl DialogInfo {
    /// Matches a carrier re-INVITE or `UPDATE` to a transaction already
    /// answered, then orders it against the dialog's remote sequence number
    /// (RFC 3261 §12.2.2), recording it when it is new.
    ///
    /// The transaction match comes first, as RFC 3261's transaction layer
    /// absorbs a retransmission before the dialog sees it: a request whose
    /// answer is still kept is a retransmission, whatever newer requests
    /// came since. A `CSeq` equal to the last one processed with no answer
    /// kept (it could not be sent, or the number is the answered INVITE's
    /// own) is handled again as new, as every such request was before this
    /// check: answering it a second time is what the carrier is asking for.
    /// A request whose `CSeq` cannot be read is handled as new too.
    pub(super) fn admit_peer_request(&mut self, req: &SipRequest, now: Instant) -> PeerRequest {
        let Some((number, method)) = req.header("CSeq").and_then(parse_cseq) else {
            return PeerRequest::New;
        };
        self.peer_answers.retain(|a| a.until > now);
        if let Some(answer) = self.peer_answer(number, method) {
            return PeerRequest::Retransmitted(answer.response.clone());
        }
        match self.remote_cseq {
            Some(last) if number < last => PeerRequest::OutOfOrder { last },
            _ => {
                self.remote_cseq = Some(number);
                PeerRequest::New
            }
        }
    }

    fn peer_answer(&self, cseq: u32, method: &str) -> Option<&PeerAnswer> {
        self.peer_answers
            .iter()
            .find(|a| a.cseq == cseq && a.method.eq_ignore_ascii_case(method))
    }

    /// Remembers `response`, just sent at `now` to the carrier's request
    /// `req`, for [`admit_peer_request`](Self::admit_peer_request) to resend
    /// if `req` is retransmitted within [`PEER_ANSWER_LIFETIME`].
    pub(super) fn remember_peer_answer(&mut self, req: &SipRequest, response: &str, now: Instant) {
        let Some((cseq, method)) = req.header("CSeq").and_then(parse_cseq) else {
            return;
        };
        self.peer_answers
            .retain(|a| !(a.cseq == cseq && a.method.eq_ignore_ascii_case(method)));
        if self.peer_answers.len() >= MAX_PEER_ANSWERS {
            self.peer_answers.remove(0);
        }
        self.peer_answers.push(PeerAnswer {
            cseq,
            method: method.to_string(),
            response: response.to_string(),
            until: now + PEER_ANSWER_LIFETIME,
        });
    }

    pub(super) fn from_invite(
        invite: &SipRequest,
        to_tag: &str,
        session: &crate::ims::RegisteredSession,
    ) -> Self {
        // Fall back to the Request-URI if the caller sent no Contact — a BYE to
        // the wrong target is still better than never hanging up at all.
        let remote_target = invite
            .header("Contact")
            .and_then(contact_uri)
            .unwrap_or_else(|| invite.request_uri.clone());

        let route_headers = route_set_in_order(&invite.headers_all("Record-Route"));

        let from = match invite.header("To") {
            Some(to) if to.contains(";tag=") => to.to_string(),
            Some(to) => format!("{to};tag={to_tag}"),
            None => format!("<sip:{}>;tag={to_tag}", session.public_uri),
        };
        let to = invite.header("From").unwrap_or_default().to_string();

        Self {
            remote_target,
            route_headers,
            from,
            to,
            local_addr: session.local_addr,
            use_tcp: session.use_tcp,
            cseq: 1,
            security_verify: session.security_verify().map(str::to_string),
            remote_cseq: invite
                .header("CSeq")
                .and_then(parse_cseq)
                .map(|(number, _)| number),
            peer_answers: Vec::new(),
        }
    }

    /// The UAC-role counterpart to [`from_invite`](Self::from_invite) —
    /// specs/025-outbound-calling, research.md R-010: we *sent* the INVITE
    /// this dialog started from, so unlike `from_invite`, `from`/`to` come
    /// from what we sent/received rather than the reverse.
    ///
    /// `route_headers` is the dialog route set — build it with
    /// [`uac_route_set`] from the same 2xx, so the ACK and every later
    /// in-dialog request (BYE, UPDATE) agree on it (RFC 3261 §12.1.2).
    pub(super) fn from_uac_response(
        resp: &crate::ims::sip_client::SipResponse,
        route_headers: Vec<String>,
        callee_uri: &str,
        public_uri: &str,
        from_tag: &str,
        next_cseq: u32,
        session: &crate::ims::RegisteredSession,
    ) -> Self {
        // The far end's Contact is where in-dialog requests belong (RFC 3261
        // §12.1.2); no Contact on the 200 OK is malformed but not fatal — the
        // original callee URI is still a request the network already proved
        // it could route once.
        let remote_target = uac_remote_target(resp)
            // `callee_uri` is a bare `user@host`, so the scheme has to go back
            // on: a `Contact`-less response produced `BYE +91...@ims... SIP/2.0`
            // with no `sip:` at all, which Jio refused
            // `400 Bad Request - P - 16004` (observed 2026-08-15, when the
            // dialog was mistakenly built from a PRACK's response — those carry
            // no Contact).
            .unwrap_or_else(|| format!("sip:{callee_uri}"));

        let to = resp
            .header("To")
            .map(str::to_string)
            .unwrap_or_else(|| format!("<sip:{callee_uri}>"));
        let from = format!("<sip:{public_uri}>;tag={from_tag}");

        Self {
            remote_target,
            route_headers,
            from,
            to,
            local_addr: session.local_addr,
            use_tcp: session.use_tcp,
            cseq: next_cseq,
            security_verify: session.security_verify().map(str::to_string),
            remote_cseq: None,
            peer_answers: Vec::new(),
        }
    }

    /// RFC 3261 §12.2.2: a re-INVITE or an `UPDATE` (RFC 3311 §5.2) is a
    /// target refresh request, so once it is answered `2xx` the dialog's
    /// remote target is its `Contact`, and the next BYE, UPDATE or re-INVITE
    /// goes there. A request without one leaves the target as it was. The
    /// route set never changes after the dialog is established (§12.2), so it
    /// is left alone.
    ///
    /// Called only after the `2xx` is sent. A `2xx` to this side's own hold
    /// re-INVITE that applies (`hold.rs`) may overwrite the target later: if
    /// the carrier's `UPDATE` arrived while that re-INVITE was open, the
    /// re-INVITE's answer wins. Both are the carrier's own Contact for the
    /// same dialog, and RFC 3311 lets an `UPDATE` cross an INVITE transaction
    /// without ordering their targets. A body-less `UPDATE` deliberately does
    /// not bump `EstablishedMedia::carrier_exchanges`: that counts offer/answer
    /// exchanges, and counting one that carried no SDP would make the hold
    /// path reject a valid late answer (specs/167 research R4).
    pub(super) fn apply_target_refresh(&mut self, req: &SipRequest) {
        if let Some(target) = req.header("Contact").and_then(contact_uri) {
            self.remote_target = target;
        }
    }

    /// The `BYE` that ends this dialog. Every teardown path builds it the same
    /// way, with a fresh branch — it was written out four times before.
    pub(super) fn build_bye_for(&self, call_id: &str) -> String {
        build_bye(&ByeRequest {
            request_uri: &self.remote_target,
            route_headers: &self.route_headers,
            via_transport: if self.use_tcp { "TCP" } else { "UDP" },
            local_addr: self.local_addr,
            from: &self.from,
            to: &self.to,
            call_id,
            cseq: self.cseq,
            branch: &format!("z9hG4bK{}", random_hex(6)),
            security_verify: self.security_verify.as_deref(),
        })
    }

    /// This bridge's own RFC 4028 session-timer refresh `UPDATE`
    /// (specs/049), on the dialog's next `CSeq`, which it then moves on — so
    /// a later `build_bye_for` always picks a strictly higher `CSeq` than any
    /// refresh already sent (RFC 3261 §12.2.1.1). Read `self.cseq` before
    /// calling for the number it carries.
    pub(super) fn build_update_for(&mut self, call_id: &str, session_expires: &str) -> String {
        let cseq = self.next_cseq();
        build_update(&UpdateRequest {
            request_uri: &self.remote_target,
            route_headers: &self.route_headers,
            via_transport: if self.use_tcp { "TCP" } else { "UDP" },
            local_addr: self.local_addr,
            from: &self.from,
            to: &self.to,
            call_id,
            cseq,
            branch: &format!("z9hG4bK{}", random_hex(6)),
            session_expires,
            security_verify: self.security_verify.as_deref(),
        })
    }

    /// Takes the dialog's next `CSeq` for a new request, moving it on.
    fn next_cseq(&mut self) -> u32 {
        let cseq = self.cseq;
        self.cseq += 1;
        cseq
    }

    fn in_dialog<'a>(&'a self, call_id: &'a str, branch: &'a str) -> InDialogRequest<'a> {
        InDialogRequest {
            request_uri: &self.remote_target,
            route_headers: &self.route_headers,
            via_transport: if self.use_tcp { "TCP" } else { "UDP" },
            local_addr: self.local_addr,
            from: &self.from,
            to: &self.to,
            call_id,
            cseq: self.cseq,
            branch,
            security_verify: self.security_verify.as_deref(),
        }
    }

    /// This side's hold or resume re-INVITE offering `sdp` (specs/166), on
    /// the dialog's next `CSeq`, which it then moves on, as
    /// [`Self::build_update_for`] does: a later `build_bye_for` always picks a
    /// strictly higher `CSeq`. Returns the request, the `CSeq` it carries and
    /// its Via branch, which the `ACK` of a non-2xx answer reuses.
    pub(super) fn build_reinvite_for(
        &mut self,
        call_id: &str,
        contact: &str,
        sdp: &str,
        session_expires: Option<&str>,
    ) -> (String, u32, String) {
        let branch = format!("z9hG4bK{}", random_hex(6));
        let req = self.in_dialog(call_id, &branch);
        let cseq = req.cseq;
        let request = build_reinvite(&req, contact, sdp, session_expires);
        self.cseq += 1;
        (request, cseq, branch)
    }

    /// The `ACK` of a `2xx` to this side's re-INVITE with `CSeq` number
    /// `cseq` that is not taken as the dialog's state (a late answer to a
    /// re-INVITE something newer has overtaken): sent to `target`, the
    /// `Contact` that `2xx` names (RFC 3261 §13.2.2.4), without making it
    /// the dialog's remote target.
    pub(super) fn build_ack_to(&self, call_id: &str, cseq: u32, target: &str) -> String {
        let branch = format!("z9hG4bK{}", random_hex(6));
        let mut req = self.in_dialog(call_id, &branch);
        req.cseq = cseq;
        req.request_uri = target;
        build_in_dialog_ack(&req)
    }

    /// The `ACK` of a non-2xx final answer to this side's re-INVITE with
    /// `CSeq` number `cseq`: part of the INVITE's own client transaction, so
    /// on its `branch` (RFC 3261 §17.1.1.3). Without it the carrier keeps
    /// resending the answer until its Timer H.
    pub(super) fn build_non2xx_ack_for(&self, call_id: &str, cseq: u32, branch: &str) -> String {
        let mut req = self.in_dialog(call_id, branch);
        req.cseq = cseq;
        build_in_dialog_ack(&req)
    }

    /// The `ACK` of the `2xx` to this side's re-INVITE with `CSeq` number
    /// `cseq`, on a fresh branch (RFC 3261 §13.2.2.4). Built from the dialog
    /// as it stands now, so after a Gm switch it names the new association.
    pub(super) fn build_ack_for(&self, call_id: &str, cseq: u32) -> String {
        let branch = format!("z9hG4bK{}", random_hex(6));
        let mut req = self.in_dialog(call_id, &branch);
        req.cseq = cseq;
        build_in_dialog_ack(&req)
    }
}

/// Reads Agent B's control messages on a thread, so the caller can wait on
/// them with a timeout while also servicing the carrier's SIP signaling —
/// without a partially-read line ever corrupting the newline-JSON framing,
/// which is what polling the socket with a read timeout would risk.
pub(super) fn spawn_control_reader(stream: TcpStream) -> mpsc::Receiver<ControlMessage> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        loop {
            match read_msg(&mut reader) {
                Ok(msg) => {
                    if tx.send(msg).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    tracing::debug!(error = %e, "Agent B control connection reader stopped");
                    return;
                }
            }
        }
    });
    rx
}

/// Reports an answered call ending — `CallCompleted{Answered}`, the history
/// row, and the call off the in-progress list — shared by every path that can
/// end an `ActiveCall` (carrier `BYE`, PBX-originated `CallEnded`, Agent B's
/// control connection dropping mid-call). The `active_calls` count is the
/// caller's to publish (`LoopState::publish_calls`): only it knows whether
/// another call is still up on the line (specs/166).
///
/// **Known, accepted staleness** (specs/046-rtcp-reporting, PR #66 review):
/// every caller sets `call.stop` immediately before calling this, but the
/// relay and RTCP threads that publish `call.meter`/`call.rtcp`'s shared
/// state are never joined — only signaled — so a report or packet still
/// being processed at the moment of this call is not reflected here. The
/// window is bounded to roughly one `RELAY_POLL_INTERVAL`/
/// `REPORT_POLL_INTERVAL` (200ms) of trailing local packets, or one RTCP
/// report interval of far-end data. Closing it fully would mean every relay
/// spawn function (`spawn_relay`, `spawn_transcoding_relay`,
/// `rtcp::spawn_report_loop` — none of which return a `JoinHandle` today)
/// growing one, `ActiveCall` storing them, and every one of this function's
/// three call sites joining them first — a structural change to
/// long-established, heavily call-tested relay-spawning code (predating
/// this feature) for a benefit bounded to the tail of one diagnostic log
/// line and a few histogram observations. `call.meter`'s own
/// `carrier_rx`/`pbx_rx` counts have had this identical characteristic
/// since specs/016-volte-calls, five conformance-review batches before
/// this one, with no prior finding raised against it — RTP-01 extends the
/// same pattern to two more values rather than introducing a new one.
/// Deliberately not fixed here; revisit only if it is ever shown to matter
/// in practice (e.g. a short call whose tail carried a real quality drop).
pub(super) fn report_answered_call_ended(
    obs: &observability::AgentObservability,
    call: &ActiveCall,
) {
    let verdict = call
        .meter
        .verdict(crate::ims::media_stats::DEFAULT_ONE_WAY_THRESHOLD_PERCENT);

    // specs/046-rtcp-reporting: the far end's own view of this call
    // (FR-006/007/008/009) and this side's own receive quality on the
    // carrier leg (FR-011/012/013) — both absent (`None`) on a call with
    // no RTCP endpoint (tier 3) or where the relevant side never reported
    // anything, distinct from a defaulted zero.
    let far_end_reports = call
        .rtcp
        .as_ref()
        .and_then(|r| r.far_end.lock().ok())
        .filter(|fe| fe.reports_received > 0)
        .map(|fe| *fe);
    let receive_stats = call.rtcp.as_ref().and_then(|r| {
        r.receive
            .lock()
            .ok()
            .map(|t| t.stats(r.clock_rate))
            .filter(|s| s.received_packets > 0 || s.lost_packets > 0)
    });

    tracing::info!(
        call_id = %call.call_id,
        media = verdict.as_str(),
        carrier_rx = call.meter.carrier_rx(),
        pbx_rx = call.meter.pbx_rx(),
        far_end_reported = far_end_reports.is_some(),
        far_end_fraction_lost = far_end_reports.as_ref().and_then(|fe| fe.fraction_lost),
        far_end_jitter_ms = far_end_reports
            .as_ref()
            .and_then(|fe| fe.jitter)
            .map(|j| j.as_secs_f64() * 1000.0),
        round_trip_ms = far_end_reports
            .as_ref()
            .and_then(|fe| fe.round_trip)
            .map(|j| j.as_secs_f64() * 1000.0),
        local_received_packets = receive_stats.map(|s| s.received_packets),
        local_lost_packets = receive_stats.map(|s| s.lost_packets),
        local_reordered_packets = receive_stats.map(|s| s.reordered_packets),
        local_jitter_ms = receive_stats.map(|s| s.jitter.as_secs_f64() * 1000.0),
        // The lifecycle model's own account of the call: who ended it and the
        // status it derives from the same media verdict. Logged so the model
        // that drives admission and teardown is auditable against the metric
        // reported just below (`ims::lifecycle`).
        ended_by = call.lifecycle.ended_by.map(|e| e.as_str()).unwrap_or("unknown"),
        carrier_reason = call.lifecycle.carrier_reason.as_deref().unwrap_or("none"),
        outcome = call.lifecycle.call_status(verdict.is_success()).as_str(),
        "call media verdict"
    );
    if !verdict.is_success() {
        tracing::warn!(
            call_id = %call.call_id,
            media = verdict.as_str(),
            "answered call did not carry audio both ways: {}",
            verdict.diagnosis()
        );
    }
    if let Some(fe) = &far_end_reports {
        obs.report_media_quality(
            crate::control::protocol::QualitySource::Remote,
            // RFC 3550 §6.4.1: the field is a fraction of 256, not 255 (PR
            // review finding, 2026-08-28 — every nonzero remote-loss
            // reading was overstated ~0.4% relative).
            fe.fraction_lost
                .map(|f| f as f64 / 256.0 * 100.0)
                .unwrap_or(0.0),
            fe.jitter.map(|j| j.as_secs_f64()).unwrap_or(0.0),
            fe.round_trip.map(|r| r.as_secs_f64()),
        );
    }
    if let Some(s) = &receive_stats {
        obs.report_media_quality(
            crate::control::protocol::QualitySource::Local,
            s.loss_percent(),
            s.jitter.as_secs_f64(),
            None,
        );
    }
    obs.report_call_answered_and_ended(
        &call.caller,
        call.answered_at,
        call.answered_instant.elapsed().as_secs_f64(),
        verdict,
        // A call this side placed has no INVITE of its own to have answered.
        if call.answered_invite.is_some() {
            crate::store::calls::CallDirection::Inbound
        } else {
            crate::store::calls::CallDirection::Outbound
        },
    );
    obs.end_live_call(&call.call_id);
}

/// Watches a call's carrier leg for a genuinely lost attachment (FR-011).
///
/// The signal is two-stage on purpose. Downlink packets stalling is cheap to
/// notice and happens first, but on its own it cannot tell a dropped attachment
/// from a caller who simply went quiet. So a stall only *arms* the check; the
/// authoritative answer — "is the modem still attached?" — is asked over the AT
/// port, and only after a stall has persisted, so a healthy call never touches
/// the modem at all. Loss is declared only after it is confirmed more than once,
/// so a single glitched read cannot tear down a live call.
#[derive(Default)]
pub(super) struct AttachmentWatch {
    carrier_rx_mark: u64,
    media_stalled_since: Option<Instant>,
    last_probe: Option<Instant>,
    down_count: u32,
}

impl AttachmentWatch {
    /// A watch whose next silent tick with a failing probe confirms the
    /// loss: stalled long enough, one probe already failed.
    #[cfg(test)]
    pub(super) fn one_probe_from_loss() -> Self {
        Self {
            carrier_rx_mark: u64::MAX,
            media_stalled_since: Instant::now()
                .checked_sub(MEDIA_STALL_BEFORE_ATTACHMENT_CHECK * 2),
            last_probe: None,
            down_count: ATTACHMENT_LOSS_CONFIRMATIONS - 1,
        }
    }

    /// Feeds the current downlink packet count and, once the carrier leg has
    /// been silent long enough, probes `check`. Returns `true` only when the
    /// attachment is confirmed lost.
    pub(super) fn attachment_lost(&mut self, carrier_rx: u64, check: &AttachmentHook) -> bool {
        if carrier_rx > self.carrier_rx_mark {
            // Audio is still arriving from the carrier — healthy; reset.
            self.carrier_rx_mark = carrier_rx;
            self.media_stalled_since = None;
            self.last_probe = None;
            self.down_count = 0;
            return false;
        }
        // The carrier leg is silent. Wait out the stall window before spending
        // an AT round-trip on it.
        let stalled_since = *self.media_stalled_since.get_or_insert_with(Instant::now);
        if stalled_since.elapsed() < MEDIA_STALL_BEFORE_ATTACHMENT_CHECK {
            return false;
        }
        if let Some(last) = self.last_probe {
            if last.elapsed() < ATTACHMENT_PROBE_INTERVAL {
                return false;
            }
        }
        self.last_probe = Some(Instant::now());
        if check() {
            // Attached: the silence is the caller, not a lost attachment. Rearm
            // the stall window rather than re-probing on every tick.
            self.media_stalled_since = Some(Instant::now());
            self.down_count = 0;
            false
        } else {
            self.down_count += 1;
            self.down_count >= ATTACHMENT_LOSS_CONFIRMATIONS
        }
    }
}

/// Ends a call this side decided, on its own, must end — originally FR-011's
/// attachment loss, now shared with specs/049's session-timer-refresh
/// failure (a different `reason`, identical shape).
///
/// The same coordinated teardown as a carrier `BYE` — stop the relay, tell
/// Agent B over the control channel so it drops the PBX leg — plus a
/// best-effort `BYE` toward the carrier. For attachment loss that `BYE`
/// will usually not arrive (the attachment it would travel over is the
/// thing that died), but sending it costs nothing and closes the dialog on
/// any path that survived.
pub(super) fn end_call_best_effort(
    session: &mut crate::ims::RegisteredSession,
    mut call: ActiveCall,
    reason: &str,
) {
    call.stop.store(true, Ordering::Relaxed);
    if let Err(e) = write_msg(
        &mut call.control,
        &ControlMessage::CallEnded {
            call_id: call.call_id.clone(),
            reason: reason.to_string(),
        },
    ) {
        tracing::warn!(call_id = %call.call_id, error = %e, "failed to notify Agent B of the teardown");
    }
    let bye = call.dialog.build_bye_for(&call.call_id);
    let _ = session.transport_mut().and_then(|t| t.send(&bye));
    tracing::info!(call_id = %call.call_id, reason, "call ended");
}

/// Tells the carrier the call is over after the PBX side hangs up first.
///
/// The mirror image of `handle_bye` (which handles the carrier hanging up on
/// us); between them, a hangup from either end tears the whole bridge down.
/// The BYE goes out on the registered client transport, like every other
/// request we originate — it is routed by the dialog's route set, not by which
/// connection the INVITE happened to arrive on.
///
/// The client transport can die silently mid-call — a NAT or the P-CSCF
/// itself dropping an idle TCP connection, since no SIP traffic crosses this
/// leg for the whole call duration (media is a separate RTP path; see
/// `RegisteredSession::reconnect_transport`) — so the first `send` failing
/// does not mean the carrier leg is unreachable, only that this particular
/// socket is dead. One reconnect-and-retry recovers that case; if the retry
/// also fails, the carrier leg is left stuck up (rare: reconnect only fails
/// if the underlying network attachment itself is down, in which case the
/// carrier's own side will eventually time the call out).
pub(super) fn hangup_carrier(
    session: &mut crate::ims::RegisteredSession,
    inbound: &Inbound,
    call: ActiveCall,
    reason: &str,
) {
    call.stop.store(true, Ordering::Relaxed);
    let bye = call.dialog.build_bye_for(&call.call_id);
    match session.transport_mut().and_then(|t| t.send(&bye)) {
        Ok(()) => {
            tracing::info!(call_id = %call.call_id, reason, "PBX hung up; sent BYE to the carrier");
            return;
        }
        Err(e) => {
            tracing::warn!(call_id = %call.call_id, error = %e, "failed to BYE the carrier after a PBX hangup; reconnecting to retry");
        }
    }
    if let Err(e) = session.reconnect_transport() {
        tracing::warn!(call_id = %call.call_id, error = %e, "could not reconnect the carrier transport; carrier leg may be left up until the network times it out");
        return;
    }
    match session.transport_mut().and_then(|t| t.send(&bye)) {
        Ok(()) => {
            tracing::info!(call_id = %call.call_id, reason, "PBX hung up; sent BYE to the carrier after reconnecting");
        }
        Err(e) => {
            tracing::warn!(call_id = %call.call_id, error = %e, "failed to BYE the carrier even after reconnecting; carrier leg may be left up until the network times it out");
        }
    }
    if let Err(e) = crate::ims::session::restart_client_reader(session, inbound) {
        tracing::warn!(call_id = %call.call_id, error = %e, "failed to restart the Gm client reader after a mid-call transport reconnect");
    }
}

/// A minimal `ActiveCall` for `agent::mod`'s dialog-identity tests
/// (specs/042-dialog-transaction-identity) — only `call_id`, `to_tag` and
/// `dialog.to` (the caller's original `From`) are ever inspected by what's
/// under test; the rest exist only because the struct requires them.
#[cfg(test)]
pub(super) fn test_active_call(call_id: &str, to_tag: &str, caller_from: &str) -> ActiveCall {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let control = TcpStream::connect(addr).unwrap();
    let (_tx, ctrl_rx) = mpsc::channel();
    ActiveCall {
        control,
        ctrl_rx,
        stop: Arc::new(AtomicBool::new(false)),
        call_id: call_id.to_string(),
        to_tag: to_tag.to_string(),
        dialog: DialogInfo {
            remote_target: "sip:caller@example.net".to_string(),
            route_headers: Vec::new(),
            from: String::new(),
            to: caller_from.to_string(),
            local_addr: addr,
            use_tcp: true,
            cseq: 1,
            security_verify: None,
            remote_cseq: None,
            peer_answers: Vec::new(),
        },
        caller: "+919000000000".to_string(),
        answered_at: Timestamp::now(),
        answered_instant: Instant::now(),
        meter: crate::ims::media_stats::MediaMeter::new(),
        lifecycle: BridgedCall::new(call_id.to_string(), "+919000000000".to_string(), None),
        answered_invite: None,
        rtcp: None,
        session_refresh: None,
        established_media: None,
        phone_hold: Default::default(),
        watch: AttachmentWatch::default(),
    }
}

pub(super) fn handle_bye(sink: &SipSink, req: &SipRequest, call: ActiveCall) {
    respond(sink, "200 OK (BYE)", &build_200_ok_bye(req, &call.to_tag));
    end_call_carrier_gone(call);
}

/// Ends a call whose carrier dialog is already over — a carrier `BYE`, or a
/// `481` to this side's own in-dialog request (specs/166): the relay stops
/// and Agent B is told, as on a carrier hangup. Nothing is sent toward the
/// carrier.
pub(super) fn end_call_carrier_gone(mut call: ActiveCall) {
    call.stop.store(true, Ordering::Relaxed);
    if let Err(e) = write_msg(
        &mut call.control,
        &ControlMessage::CallEnded {
            call_id: call.call_id.clone(),
            reason: reason::CALLER_HANGUP.to_string(),
        },
    ) {
        tracing::warn!(call_id = %call.call_id, error = %e, "failed to notify Agent B of hangup");
    }
    tracing::info!(call_id = %call.call_id, "call ended");
}

/// The URI of a `Contact` header value (RFC 3261 §20.10): the `<...>` form,
/// or — when the URI carries no params or commas — the bare addr-spec form,
/// whose trailing `;params` belong to the header, not the URI. `None` when
/// nothing usable is there.
pub(super) fn contact_uri(value: &str) -> Option<String> {
    let value = value.trim();
    if let Some(start) = value.find('<') {
        let end = value[start..].find('>')? + start;
        return Some(value[start + 1..end].to_string());
    }
    let bare = value.split(';').next()?.trim();
    (!bare.is_empty()).then(|| bare.to_string())
}

/// The remote target of a UAC dialog: the URI inside the 2xx's `Contact`
/// (RFC 3261 §12.1.2). `None` when the response carries no usable Contact.
pub(super) fn uac_remote_target(resp: &crate::ims::sip_client::SipResponse) -> Option<String> {
    let target = contact_uri(resp.header("Contact")?);
    if target.is_none() {
        tracing::warn!(
            "2xx Contact is unparsable; in-dialog requests fall back to the dialled URI"
        );
    }
    target
}

/// `Record-Route` header values as `Route` headers, in the order received —
/// whether the entries arrive as separate headers or comma-joined in one.
/// A UAS keeps this order (RFC 3261 §12.1.1); a UAC reverses it
/// ([`uac_route_set`], §12.1.2).
pub(super) fn route_set_in_order(record_routes: &[&str]) -> Vec<String> {
    record_routes
        .iter()
        .flat_map(|v| crate::ims::identity::split_header_values(v))
        .map(|v| format!("Route: {v}"))
        .collect()
}

/// The dialog route set a UAC builds from a 2xx: its `Record-Route` entries
/// reversed, falling back to `service_route` (the registration's
/// Service-Route the INVITE was routed with) when the response records no
/// route at all.
///
/// Jio's P-CSCF record-routes with a `b2bdlg=` dialog token and only matches
/// an ACK that carries it; an ACK sent via the Service-Route is dropped, the
/// 200 OK is retransmitted at T1 backoff, and the carrier tears the call down
/// at Timer H (~32 s) — issue #97.
pub(super) fn uac_route_set(
    resp: &crate::ims::sip_client::SipResponse,
    service_route: &[String],
) -> Vec<String> {
    let mut set = route_set_in_order(&resp.headers_all("Record-Route"));
    set.reverse();
    if set.is_empty() {
        service_route.to_vec()
    } else {
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer_request(method: &str, cseq: &str) -> SipRequest {
        let raw = format!(
            "{method} sip:me@192.0.2.67:5060 SIP/2.0\r\n\
             Via: SIP/2.0/UDP 198.51.100.7:6000;branch=z9hG4bKpeer\r\n\
             From: <sip:a@b>;tag=x\r\n\
             To: <sip:me@example.net>;tag=our-to-tag\r\n\
             Call-ID: c1\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
        );
        SipRequest::try_parse(raw.as_bytes()).unwrap().unwrap().0
    }

    /// RFC 3261 §12.2.2: on a call this side answered, the carrier's
    /// sequence numbers start from its INVITE's; on one it placed, from the
    /// carrier's first request.
    #[test]
    fn the_remote_sequence_number_starts_at_the_answered_invites() {
        let session =
            crate::ims::test_session_with_sa(None, "127.0.0.1:5060".parse().unwrap(), None);
        let dialog = DialogInfo::from_invite(&peer_request("INVITE", "7 INVITE"), "t", &session);
        assert_eq!(dialog.remote_cseq, Some(7));
        let placed = test_active_call("c1", "our-to-tag", "<sip:a@b>;tag=x").dialog;
        assert_eq!(placed.remote_cseq, None);
    }

    /// PR #253 review: a retransmission gets the answer it got before, an
    /// older request with no answer kept is out of order, and only a newer
    /// one is handled.
    #[test]
    fn admit_peer_request_orders_the_carriers_requests_by_cseq() {
        let t0 = Instant::now();
        let mut dialog = test_active_call("c1", "our-to-tag", "<sip:a@b>;tag=x").dialog;
        let update = peer_request("UPDATE", "2 UPDATE");
        assert_eq!(dialog.admit_peer_request(&update, t0), PeerRequest::New);
        // Its answer could not be sent: the retransmission is handled again.
        assert_eq!(dialog.admit_peer_request(&update, t0), PeerRequest::New);
        dialog.remember_peer_answer(&update, "SIP/2.0 200 OK\r\n\r\n", t0);
        assert_eq!(
            dialog.admit_peer_request(&update, t0),
            PeerRequest::Retransmitted("SIP/2.0 200 OK\r\n\r\n".to_string())
        );
        assert_eq!(
            dialog.admit_peer_request(&peer_request("INVITE", "1 INVITE"), t0),
            PeerRequest::OutOfOrder { last: 2 }
        );
        assert_eq!(
            dialog.admit_peer_request(&peer_request("UPDATE", "3 UPDATE"), t0),
            PeerRequest::New
        );
        // Once the carrier can no longer be retransmitting it, the older
        // request's answer is dropped, and a copy of it is out of order.
        assert_eq!(
            dialog.admit_peer_request(&update, t0 + PEER_ANSWER_LIFETIME),
            PeerRequest::OutOfOrder { last: 3 }
        );
        assert_eq!(
            dialog.admit_peer_request(&peer_request("UPDATE", "x UPDATE"), t0),
            PeerRequest::New,
            "an unreadable CSeq is handled as before"
        );
        assert_eq!(dialog.remote_cseq, Some(3));
    }

    /// PR #253 second review: a body-less `UPDATE` crossing a re-INVITE that
    /// still awaits its `ACK` does not cost that re-INVITE its answer. Its
    /// retransmission (the `200 OK` was lost over UDP) gets the `200 OK`
    /// again, not `500`, though its `CSeq` is now the lower one.
    #[test]
    fn an_update_crossing_a_re_invite_keeps_the_re_invites_answer() {
        let t0 = Instant::now();
        let mut dialog = test_active_call("c1", "our-to-tag", "<sip:a@b>;tag=x").dialog;
        let reinvite = peer_request("INVITE", "2 INVITE");
        assert_eq!(dialog.admit_peer_request(&reinvite, t0), PeerRequest::New);
        dialog.remember_peer_answer(&reinvite, "SIP/2.0 200 OK\r\nCSeq: 2 INVITE\r\n\r\n", t0);
        let update = peer_request("UPDATE", "3 UPDATE");
        assert_eq!(dialog.admit_peer_request(&update, t0), PeerRequest::New);
        dialog.remember_peer_answer(&update, "SIP/2.0 200 OK\r\nCSeq: 3 UPDATE\r\n\r\n", t0);

        let later = t0 + PEER_ANSWER_LIFETIME - Duration::from_secs(1);
        assert_eq!(
            dialog.admit_peer_request(&reinvite, later),
            PeerRequest::Retransmitted("SIP/2.0 200 OK\r\nCSeq: 2 INVITE\r\n\r\n".to_string())
        );
        assert_eq!(
            dialog.admit_peer_request(&update, later),
            PeerRequest::Retransmitted("SIP/2.0 200 OK\r\nCSeq: 3 UPDATE\r\n\r\n".to_string())
        );
        assert_eq!(dialog.remote_cseq, Some(3));
    }

    /// The kept answers are bounded: the oldest goes first.
    #[test]
    fn a_dialog_keeps_a_bounded_number_of_answers() {
        let t0 = Instant::now();
        let mut dialog = test_active_call("c1", "our-to-tag", "<sip:a@b>;tag=x").dialog;
        for n in 1..=(MAX_PEER_ANSWERS as u32 + 1) {
            let req = peer_request("UPDATE", &format!("{n} UPDATE"));
            assert_eq!(dialog.admit_peer_request(&req, t0), PeerRequest::New);
            dialog.remember_peer_answer(&req, &format!("answer {n}"), t0);
        }
        assert_eq!(dialog.peer_answers.len(), MAX_PEER_ANSWERS);
        assert_eq!(
            dialog.admit_peer_request(&peer_request("UPDATE", "1 UPDATE"), t0),
            PeerRequest::OutOfOrder {
                last: MAX_PEER_ANSWERS as u32 + 1
            }
        );
        assert_eq!(
            dialog.admit_peer_request(&peer_request("UPDATE", "2 UPDATE"), t0),
            PeerRequest::Retransmitted("answer 2".to_string())
        );
    }

    /// RFC 3261 §12.2.1.1: this side's requests on a dialog carry strictly
    /// increasing, contiguous CSeq numbers, whatever came before — a BYE after
    /// a session-timer UPDATE or a hold re-INVITE never reuses its number.
    #[test]
    fn the_next_bye_after_a_refresh_or_hold_has_a_higher_cseq() {
        fn cseq_of(msg: &str) -> u32 {
            msg.lines()
                .find_map(|l| l.strip_prefix("CSeq: "))
                .and_then(|v| v.split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .expect("a CSeq header")
        }
        let mut call = test_active_call("c1", "our-to-tag", "<sip:a@b>;tag=x");
        let d = &mut call.dialog;
        let first_bye = cseq_of(&d.build_bye_for("c1"));
        let update = cseq_of(&d.build_update_for("c1", "300;refresher=uac"));
        assert_eq!(update, first_bye, "nothing was sent before the UPDATE");
        let after_update = cseq_of(&d.build_bye_for("c1"));
        assert_eq!(after_update, update + 1);
        let (reinvite, cseq, _branch) = d.build_reinvite_for("c1", "<sip:me@x>", "v=0\r\n", None);
        assert_eq!(cseq_of(&reinvite), cseq);
        assert_eq!(cseq, after_update);
        let after_hold = cseq_of(&d.build_bye_for("c1"));
        assert_eq!(after_hold, cseq + 1);
        // The ACK of the re-INVITE's 2xx repeats its number, and moves
        // nothing on.
        assert_eq!(cseq_of(&d.build_ack_for("c1", cseq)), cseq);
        assert_eq!(cseq_of(&d.build_bye_for("c1")), after_hold);
    }

    fn resp_with(headers: &[(&str, &str)]) -> crate::ims::sip_client::SipResponse {
        crate::ims::sip_client::SipResponse {
            status: 200,
            reason: "OK".into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: String::new(),
        }
    }

    /// Issue #97: the ACK/BYE target is the Contact URI, params outside the
    /// angle brackets (`;audio;video`) are not part of it.
    #[test]
    fn uac_remote_target_is_the_contact_uri() {
        let r = resp_with(&[(
            "Contact",
            "<sip:user@192.0.2.1:6000;b2bdlg=abc>;audio;video",
        )]);
        assert_eq!(
            uac_remote_target(&r).as_deref(),
            Some("sip:user@192.0.2.1:6000;b2bdlg=abc")
        );
        assert_eq!(uac_remote_target(&resp_with(&[])), None);
    }

    #[test]
    fn contact_uri_handles_the_bare_addr_spec_form() {
        assert_eq!(
            contact_uri("sip:user@192.0.2.1:6000;transport=tcp").as_deref(),
            Some("sip:user@192.0.2.1:6000")
        );
        assert_eq!(
            contact_uri("\"Bob\" <sip:user@192.0.2.1>;q=1").as_deref(),
            Some("sip:user@192.0.2.1")
        );
        assert_eq!(contact_uri("  "), None);
    }

    #[test]
    fn uac_route_set_prefers_record_route_over_service_route() {
        let r = resp_with(&[("Record-Route", "<sip:192.0.2.1:6000;lr;b2bdlg=abc>")]);
        let svc = vec!["Route: <sip:scscf.example.test;lr>".to_string()];
        assert_eq!(
            uac_route_set(&r, &svc),
            vec!["Route: <sip:192.0.2.1:6000;lr;b2bdlg=abc>".to_string()]
        );
    }

    /// RFC 3261 §12.1.2: a UAC reverses the Record-Route order, whether the
    /// entries arrive as separate headers or comma-joined in one.
    #[test]
    fn uac_route_set_reverses_record_route_order() {
        let expect = vec![
            "Route: <sip:c.example.test;lr>".to_string(),
            "Route: <sip:b.example.test;lr>".to_string(),
            "Route: <sip:a.example.test;lr>".to_string(),
        ];
        let separate = resp_with(&[
            ("Record-Route", "<sip:a.example.test;lr>"),
            ("Record-Route", "<sip:b.example.test;lr>"),
            ("Record-Route", "<sip:c.example.test;lr>"),
        ]);
        assert_eq!(uac_route_set(&separate, &[]), expect);
        let joined = resp_with(&[(
            "Record-Route",
            "<sip:a.example.test;lr>, <sip:b.example.test;lr>,<sip:c.example.test;lr>",
        )]);
        assert_eq!(uac_route_set(&joined, &[]), expect);
    }

    #[test]
    fn uac_route_set_falls_back_to_service_route_without_record_route() {
        let svc = vec!["Route: <sip:scscf.example.test;lr>".to_string()];
        assert_eq!(uac_route_set(&resp_with(&[]), &svc), svc);
    }

    /// A UAS keeps the received Record-Route order (RFC 3261 §12.1.1); only
    /// a UAC reverses it.
    #[test]
    fn route_set_in_order_keeps_the_received_order() {
        assert_eq!(
            route_set_in_order(&["<sip:a;lr>, <sip:b;lr>", "<sip:c;lr>"]),
            vec![
                "Route: <sip:a;lr>".to_string(),
                "Route: <sip:b;lr>".to_string(),
                "Route: <sip:c;lr>".to_string(),
            ]
        );
    }

    /// End to end through the builder: the ACK for the issue's 200 OK carries
    /// the Contact as Request-URI and the Record-Route as its only Route.
    #[test]
    fn ack_for_issue_97_200_ok_targets_contact_and_record_route() {
        let r = resp_with(&[
            ("Record-Route", "<sip:192.0.2.1:6000;lr;b2bdlg=abc>"),
            (
                "Contact",
                "<sip:405000000000001@192.0.2.1:6000;b2bdlg=abc>;audio",
            ),
        ]);
        let target = uac_remote_target(&r).unwrap();
        let routes = uac_route_set(&r, &["Route: <sip:scscf.example.test;lr>".to_string()]);
        let ack = crate::ims::call::build_ack(&crate::ims::call::AckParts {
            request_uri: &target,
            route_headers: &routes,
            via_transport: "TCP",
            local_addr: "10.0.0.2:5060".parse().unwrap(),
            public_uri: "+919000000000@ims.example.test",
            to_header: "<sip:9000000001@ims.example.test>;tag=t",
            call_id: "out-0",
            from_tag: "f",
            cseq: 5,
            branch: "z9hG4bKx",
            security_verify: None,
        });
        assert!(
            ack.starts_with("ACK sip:405000000000001@192.0.2.1:6000;b2bdlg=abc SIP/2.0\r\n"),
            "{ack}"
        );
        assert!(ack.contains("Route: <sip:192.0.2.1:6000;lr;b2bdlg=abc>\r\n"));
        assert!(!ack.contains("scscf.example.test"));
        assert!(!ack.contains("sip:sip:"));
    }

    #[test]
    fn a_call_with_flowing_audio_never_probes_the_attachment() {
        // The load-bearing safety property of FR-011's watch: while audio keeps
        // arriving from the carrier, it must never touch the modem — and so can
        // never mistake a healthy call for a dropped attachment. If this holds,
        // a live call cannot be torn down by the watch.
        let mut w = AttachmentWatch::default();
        let probed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probed_c = probed.clone();
        let check = move || {
            probed_c.store(true, Ordering::Relaxed);
            false // would report "down" — but must never be consulted here
        };
        for rx in 1..=1000 {
            assert!(
                !w.attachment_lost(rx, &check),
                "a call with flowing audio must never be declared lost"
            );
        }
        assert!(
            !probed.load(Ordering::Relaxed),
            "a healthy call must never probe the modem"
        );
    }

    #[test]
    fn a_call_that_never_carried_downlink_does_not_immediately_declare_loss() {
        // A brand-new call sits at carrier_rx=0 for its first ticks before media
        // ramps up; the watch must not fire during that window on the strength
        // of the stall alone — the stall only *arms* the modem probe, which has
        // not even been reached yet here.
        let mut w = AttachmentWatch::default();
        let check = || false;
        assert!(!w.attachment_lost(0, &check));
        assert!(!w.attachment_lost(0, &check));
    }

    fn invite_with_cseq(cseq: &str) -> SipRequest {
        let raw = format!(
            "INVITE sip:x SIP/2.0\r\nCall-ID: c\r\nCSeq: {cseq} INVITE\r\n\
             Content-Length: 0\r\n\r\n"
        );
        SipRequest::try_parse(raw.as_bytes()).unwrap().unwrap().0
    }

    fn cached_answer(invite_cseq: &str) -> CachedInviteAnswer {
        CachedInviteAnswer {
            invite_cseq: invite_cseq.to_string(),
            contact: "<sip:bridge@10.0.0.1>".to_string(),
            answer_sdp: "v=0".to_string(),
        }
    }

    #[test]
    fn classify_in_dialog_invite_recognizes_an_identical_cseq_as_a_retransmission() {
        let cached = cached_answer("1 INVITE");
        let req = invite_with_cseq("1");
        assert!(matches!(
            classify_in_dialog_invite(&req, Some(&cached)),
            InDialogInvite::RetransmittedOriginal
        ));
    }

    #[test]
    fn classify_in_dialog_invite_treats_a_higher_cseq_as_a_re_invite() {
        let cached = cached_answer("1 INVITE");
        let req = invite_with_cseq("2");
        assert!(matches!(
            classify_in_dialog_invite(&req, Some(&cached)),
            InDialogInvite::ReInvite
        ));
    }

    #[test]
    fn classify_in_dialog_invite_treats_no_cached_answer_as_a_re_invite() {
        // A call this side placed itself (UAC role) has no cached answer —
        // any INVITE later naming it must never be mistaken for a retransmission.
        let req = invite_with_cseq("1");
        assert!(matches!(
            classify_in_dialog_invite(&req, None),
            InDialogInvite::ReInvite
        ));
    }

    /// Specs/082 FR-008: a call set up under a registration echoes *that*
    /// registration's `Security-Server` list in its BYE and UPDATE, and a call
    /// set up under a newer registration echoes the newer list, never the old.
    #[test]
    fn a_dialog_echoes_the_list_of_the_registration_it_was_set_up_under() {
        let addr: SocketAddr = "127.0.0.1:5060".parse().unwrap();
        let r = resp_with(&[("Contact", "<sip:carrier@192.0.2.1:6000>")]);
        let dialog_under = |echo: Option<&str>| {
            let session = crate::ims::test_session_with_sa(None, addr, echo);
            DialogInfo::from_uac_response(
                &r,
                Vec::new(),
                "9000000001@ims.example.test",
                "9000000000@ims.example.test",
                "ftag",
                2,
                &session,
            )
        };

        let mut old = dialog_under(Some("old-list"));
        let mut new = dialog_under(Some("new-list-a, new-list-b"));
        for (dialog, want, stale) in [
            (&mut old, "Security-Verify: old-list\r\n", "new-list"),
            (
                &mut new,
                "Security-Verify: new-list-a, new-list-b\r\n",
                "old-list",
            ),
        ] {
            let bye = dialog.build_bye_for("c1");
            let update = dialog.build_update_for("c1", "300;refresher=uac");
            for msg in [bye, update] {
                assert!(msg.contains(want), "{msg}");
                assert!(msg.contains("Require: sec-agree\r\n"), "{msg}");
                assert!(msg.contains("Proxy-Require: sec-agree\r\n"), "{msg}");
                assert!(!msg.contains(stale), "{msg}");
            }
        }

        let mut plain = dialog_under(None);
        for msg in [
            plain.build_bye_for("c1"),
            plain.build_update_for("c1", "300;refresher=uac"),
        ] {
            assert!(
                !msg.contains("sec-agree") && !msg.contains("Security-Verify"),
                "{msg}"
            );
        }
    }
}
