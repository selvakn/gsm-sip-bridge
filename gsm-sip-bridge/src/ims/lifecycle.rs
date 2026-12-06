//! Transport-agnostic inbound-call lifecycle: stage machine, end-cause
//! attribution, the single-call-slot admission rule, maintenance deferral, and
//! the derived service-health view.
//!
//! Extracted from `volte::bridge` (specs/017) so **one** model serves both the
//! Wi-Fi and cellular paths through the shared `ims::agent` dispatch loop — the
//! model was already transport-neutral; it just lived in the wrong module and
//! was exercised only by tests. `ims::agent` now drives it at runtime, and
//! reporting (`control::protocol::BridgeFailureReason`/`CallStatus` and the
//! `vowifi::control::reason` strings) is *derived* from it rather than passed
//! as ad-hoc literals at each teardown site.

use crate::control::protocol::CallStatus;
use crate::vowifi::control::reason;
use std::time::{Duration, SystemTime};

/// How far a call got. The basis of FR-016's outcome reporting.
///
/// ```text
/// Offered ──accept──> Answering ──> PbxRinging ──answers──> Bridged
///    │                    │              │                     │
///    └── busy ────────────┴──────────────┴─────────────────────┴──> Ended
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallStage {
    /// The network has offered the call; we have not yet accepted it.
    Offered,
    /// Accepted, placing the telephone-system leg.
    Answering,
    /// The telephone system is ringing; the caller hears real ringback.
    PbxRinging,
    /// Both legs up and relaying. **The only stage that can succeed.**
    Bridged,
    /// Over, for whatever reason.
    Ended,
}

impl CallStage {
    /// Whether this stage may legally be followed by `next`.
    ///
    /// Encoded rather than left implicit because a call that skips
    /// `PbxRinging` straight to `Bridged` would mean we answered the carrier
    /// before a human picked up — which is what makes a caller pay for
    /// silence.
    pub fn can_advance_to(self, next: CallStage) -> bool {
        matches!(
            (self, next),
            (CallStage::Offered, CallStage::Answering)
                | (CallStage::Answering, CallStage::PbxRinging)
                | (CallStage::PbxRinging, CallStage::Bridged)
        ) || next == CallStage::Ended && self != CallStage::Ended
    }

    /// Whether a call ending at this stage was a success.
    ///
    /// Only `Bridged` qualifies, and even then the media verdict can still
    /// demote it — a call carrying audio one way only is a failure (FR-017),
    /// a rule carried forward from feature 016 where it caught a real defect.
    pub fn is_success(self) -> bool {
        self == CallStage::Bridged
    }

    pub fn as_str(self) -> &'static str {
        match self {
            CallStage::Offered => "offered",
            CallStage::Answering => "answering",
            CallStage::PbxRinging => "pbx_ringing",
            CallStage::Bridged => "bridged",
            CallStage::Ended => "ended",
        }
    }
}

/// Who or what ended a call.
///
/// Always set. "The call ended" without a reason is what makes an operator
/// re-run a failure to learn anything (FR-004, FR-011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedBy {
    /// The caller hung up.
    Caller,
    /// The telephone system hung up, rejected, or never answered.
    Pbx,
    /// The network attachment was genuinely lost mid-call — **distinct from
    /// the caller hanging up**, because the two demand opposite responses
    /// (FR-011).
    AttachmentLost,
    /// The registration lapsed and could not be recovered.
    RegistrationLost,
    /// We could not set the bridge up at all.
    SetupFailed,
    /// RFC 4028 session-timer refresh failed or was never received in time
    /// (specs/049) — distinct from every other cause so it is diagnosable
    /// after the fact, rather than looking like an ordinary hangup.
    SessionTimerExpired,
    /// The bridge stopped, or restarted this line's agent, with the call up:
    /// the agent ends it before de-registering rather than dying under it.
    Shutdown,
}

impl EndedBy {
    pub fn as_str(self) -> &'static str {
        match self {
            EndedBy::Caller => "caller_hangup",
            EndedBy::Pbx => "pbx_hangup",
            EndedBy::AttachmentLost => "attachment_lost",
            EndedBy::RegistrationLost => "registration_lost",
            EndedBy::SetupFailed => "bridge_setup_failed",
            EndedBy::SessionTimerExpired => "session_timer_expired",
            EndedBy::Shutdown => "bridge_shutdown",
        }
    }

    /// The control-channel reason string to send the telephone-side half when
    /// *this* side originates the teardown. Lets the dispatch loop derive the
    /// wire string from the lifecycle cause instead of naming a
    /// [`reason`] constant by hand at each site — the strings coincide with
    /// [`Self::as_str`] for the causes both vocabularies share (asserted in the
    /// tests), which is exactly why the model can own the attribution.
    pub fn control_reason(self) -> &'static str {
        match self {
            EndedBy::Caller => reason::CALLER_HANGUP,
            EndedBy::Pbx => reason::PBX_HANGUP,
            EndedBy::AttachmentLost => reason::ATTACHMENT_LOST,
            EndedBy::RegistrationLost => reason::TRANSPORT_ERROR,
            EndedBy::SetupFailed => reason::VETH_LEG_FAILED,
            EndedBy::SessionTimerExpired => reason::SESSION_TIMER_EXPIRED,
            EndedBy::Shutdown => reason::BRIDGE_SHUTDOWN,
        }
    }
}

/// One inbound call and its two legs.
#[derive(Debug, Clone)]
pub struct BridgedCall {
    /// Correlates both legs and the history record.
    pub call_id: String,
    /// E.164 number of the caller, as supplied by the network.
    pub caller: String,
    /// Display name, when the network supplied one — it does (research R1).
    pub caller_name: Option<String>,
    pub stage: CallStage,
    pub ended_by: Option<EndedBy>,
    /// The network's own account of why it ended the call, verbatim — the
    /// RFC 3326 `Reason` on the carrier's `BYE`, when it sent one. Kept beside
    /// [`Self::ended_by`] because that cause is ours to infer: T2 ending a call
    /// with `Q.850;cause=113;text="Session Timer Expired"` still reads as
    /// [`EndedBy::Caller`] there.
    pub carrier_reason: Option<String>,
    pub started_at: SystemTime,
    /// High-water mark: whether the call ever reached [`CallStage::Bridged`].
    /// Needed because a *successful* call ends at `Ended` like any other, so
    /// the current stage cannot distinguish "bridged then hung up normally"
    /// from "never got off the ground".
    reached_bridged: bool,
}

impl BridgedCall {
    pub fn new(call_id: String, caller: String, caller_name: Option<String>) -> Self {
        Self {
            call_id,
            caller,
            caller_name,
            stage: CallStage::Offered,
            ended_by: None,
            carrier_reason: None,
            started_at: SystemTime::now(),
            reached_bridged: false,
        }
    }

    /// Whether the call ever reached [`CallStage::Bridged`].
    pub fn reached_bridged(&self) -> bool {
        self.reached_bridged
    }

    /// Advances the stage, refusing an illegal transition rather than
    /// recording a call state that cannot have happened.
    pub fn advance_to(&mut self, next: CallStage) -> bool {
        if self.stage.can_advance_to(next) {
            self.stage = next;
            self.reached_bridged |= next == CallStage::Bridged;
            true
        } else {
            false
        }
    }

    /// Ends the call, attributing it. Idempotent in the attribution: the
    /// *first* cause wins, because that is the one that actually happened —
    /// a later teardown observing "the leg is gone" must not overwrite it.
    pub fn end(&mut self, by: EndedBy) {
        if self.ended_by.is_none() {
            self.ended_by = Some(by);
        }
        self.stage = CallStage::Ended;
    }

    /// Whether this call should be recorded as a success.
    ///
    /// Two conditions, both required. The call must have reached `Bridged` —
    /// and `media_both_ways`, from the existing `MediaReport` verdict, must
    /// hold: a bridged call that carried audio in one direction only is a
    /// **failure** (FR-017), not a success with a caveat. Carried forward from
    /// feature 016, where exactly this rule caught a real defect.
    ///
    /// Note this reads the *high-water mark*, not the current stage, since a
    /// successful call ends at `Ended` like any other.
    pub fn succeeded(&self, media_both_ways: bool) -> bool {
        self.reached_bridged && media_both_ways
    }

    /// The top-level [`CallStatus`] to record for this call, derived from the
    /// same high-water mark and media verdict [`Self::succeeded`] uses.
    ///
    /// Deliberately coarse — it answers only "answered, missed, or failed". The
    /// finer [`BridgeFailureReason`] a not-answered call also carries is
    /// resolved at the teardown site that has the context to tell a ring
    /// timeout from a decline (`control::protocol::BridgeFailureReason`); the
    /// model does not try to, because [`EndedBy`] cannot distinguish them
    /// without losing fidelity.
    ///
    /// - reached `Bridged` with both-ways audio → [`CallStatus::Answered`]
    /// - reached `Bridged` but one-way audio → [`CallStatus::Failed`]
    /// - never bridged (declined, no answer, cancelled) → [`CallStatus::Missed`]
    pub fn call_status(&self, media_both_ways: bool) -> CallStatus {
        if self.succeeded(media_both_ways) {
            CallStatus::Answered
        } else if self.reached_bridged {
            CallStatus::Failed
        } else {
            CallStatus::Missed
        }
    }
}

/// The most calls one VoWiFi/VoLTE line carries at once: one, or two with
/// call waiting on (specs/166 FR-002). Checked in one place, by
/// [`Admission::for_line`].
pub const MAX_CALLS_PER_LINE: usize = 2;

/// What a line is doing, as the admission rule needs it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LineOccupancy {
    /// Calls that are connected (bridged both ways).
    pub connected: usize,
    /// A call is being set up: an inbound one ringing the telephone side, or
    /// an outbound one being placed. At most one at a time on a line.
    pub setup_in_progress: bool,
}

/// What to do with a newly-offered call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Take it: the line is idle.
    Accept,
    /// Take it as a waiting call: the line has one connected call and call
    /// waiting is on (specs/166). The call already up is untouched.
    AcceptWaiting,
    /// Refuse it as busy. The calls in progress are untouched.
    RejectBusy,
}

impl Admission {
    /// The single admission rule, shared by [`CallSlot`] (the pure model, for
    /// tests) and every place the `ims::agent` dispatch loop meets a new call:
    /// an inbound INVITE, an INVITE reaching a wait that parks the loop, and
    /// an outbound `PlaceCall`. One definition means they cannot drift.
    ///
    /// - An idle line accepts.
    /// - A call still being set up (ringing, or being placed) fills the line,
    ///   with call waiting on or off: a line never rings the phone twice at
    ///   once, and waiting starts only once a call is answered (FR-020).
    /// - One connected call accepts a second as a waiting call only with
    ///   `call_waiting` on; with it off, the line keeps its single slot, as
    ///   before (specs/017 FR-006).
    /// - [`MAX_CALLS_PER_LINE`] connected calls fill the line (FR-002).
    pub fn for_line(line: &LineOccupancy, call_waiting: bool) -> Admission {
        if line.setup_in_progress {
            Admission::RejectBusy
        } else if line.connected == 0 {
            Admission::Accept
        } else if call_waiting && line.connected < MAX_CALLS_PER_LINE {
            Admission::AcceptWaiting
        } else {
            Admission::RejectBusy
        }
    }
}

/// Arbitrates a line's call slots.
///
/// One slot with call waiting off: a second concurrent call is **refused as
/// busy rather than queued** (specs/017 FR-006). With it on, a call offered
/// while one is connected takes the second slot as a waiting call
/// (specs/166). Either way, refusing a call must not disturb the calls
/// already up, which is the part worth testing.
#[derive(Debug, Default)]
pub struct CallSlot {
    calls: Vec<BridgedCall>,
    call_waiting: bool,
}

impl CallSlot {
    pub fn new(call_waiting: bool) -> Self {
        Self {
            calls: Vec::new(),
            call_waiting,
        }
    }

    /// The line as [`Admission::for_line`] reads it. Any call not yet
    /// `Ended` and not yet `Bridged` is a setup in progress, including one
    /// still `Offered` or `PbxRinging`, since a human is already being asked
    /// to answer it.
    pub fn occupancy(&self) -> LineOccupancy {
        let live = || self.calls.iter().filter(|c| c.stage != CallStage::Ended);
        LineOccupancy {
            connected: live().filter(|c| c.stage == CallStage::Bridged).count(),
            setup_in_progress: live().any(|c| c.stage != CallStage::Bridged),
        }
    }

    /// Decides whether an offered call can be taken, via the shared
    /// [`Admission::for_line`] rule.
    pub fn admit(&self) -> Admission {
        Admission::for_line(&self.occupancy(), self.call_waiting)
    }

    /// Places a call in a free slot. Returns `false` — leaving the existing
    /// calls **untouched** — if the rule refuses it.
    pub fn accept(&mut self, call: BridgedCall) -> bool {
        if self.admit() == Admission::RejectBusy {
            return false;
        }
        self.calls.push(call);
        true
    }

    /// The first call not yet ended, if any.
    pub fn active(&self) -> Option<&BridgedCall> {
        self.calls.iter().find(|c| c.stage != CallStage::Ended)
    }

    /// The call with `call_id`, if it is not yet ended.
    pub fn get_mut(&mut self, call_id: &str) -> Option<&mut BridgedCall> {
        self.calls
            .iter_mut()
            .find(|c| c.call_id == call_id && c.stage != CallStage::Ended)
    }

    pub fn active_mut(&mut self) -> Option<&mut BridgedCall> {
        self.calls.iter_mut().find(|c| c.stage != CallStage::Ended)
    }

    /// Whether a call is in progress — the input to [`MaintenancePolicy`].
    pub fn is_busy(&self) -> bool {
        self.active().is_some()
    }

    /// Removes a finished call, returning it for recording.
    pub fn take_ended(&mut self) -> Option<BridgedCall> {
        let i = self
            .calls
            .iter()
            .position(|c| c.stage == CallStage::Ended)?;
        Some(self.calls.remove(i))
    }
}

/// Maintenance work that must yield to a call in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Maintenance {
    /// Refresh the registration in place on its live connection, preserving
    /// every dialog. Ordinary signalling, never deferred by a call.
    Renewal,
    /// Rebuild the registration and its transport after in-place refresh
    /// cannot do it (a lost binding, a rejected refresh, a dead connection).
    RegistrationRecovery,
    /// Re-establish the network attachment the carrier tore down.
    Reattachment,
}

impl Maintenance {
    pub fn as_str(self) -> &'static str {
        match self {
            Maintenance::Renewal => "renewal",
            Maintenance::RegistrationRecovery => "registration-recovery",
            Maintenance::Reattachment => "reattachment",
        }
    }
}

/// What to do with maintenance that has fallen due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceDecision {
    /// Do it now.
    Proceed,
    /// A call is in progress. Hold it until the call ends.
    Defer,
}

/// Decides whether due maintenance may run.
///
/// # What yields to a call, and what does not
///
/// An ordinary registration refresh ([`Maintenance::Renewal`]) is SIP
/// signalling on the connection the call already uses. TS 24.229 §5.1.1.4.1
/// gives it no call exemption, and it leaves every dialog, transport and
/// media path alone, so it always proceeds: deferring it let a long call
/// outlive its registration.
///
/// The other two are disruptive and wait for the call to end.
/// [`Maintenance::RegistrationRecovery`] replaces the signalling transport,
/// which the call's own `BYE` still needs.
///
/// **Re-attachment is worse.** It rebuilds the *network attachment
/// underneath* the registration, taking the media with it. The carrier tears
/// that attachment down roughly every two hours, so an unguarded re-attach is
/// not a rare edge case — it is a call dropped every two hours, indefinitely.
///
/// A call is deliberately allowed to **outlive a lost registration** rather
/// than be cut short (spec FR-015): dropping a live conversation to satisfy a
/// timer is worse than a registration lapsing slightly late.
#[derive(Debug, Default)]
pub struct MaintenancePolicy {
    deferred: Option<Maintenance>,
    deferred_since: Option<SystemTime>,
}

impl MaintenancePolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decides whether `what` may run now.
    ///
    /// Takes `call_in_progress` rather than reading a slot so the policy is
    /// testable without a carrier, a modem or a telephone system.
    pub fn decide(&mut self, what: Maintenance, call_in_progress: bool) -> MaintenanceDecision {
        if what == Maintenance::Renewal {
            return MaintenanceDecision::Proceed;
        }
        if call_in_progress {
            if self.deferred.is_none() {
                self.deferred_since = Some(SystemTime::now());
            }
            // Re-attachment subsumes registration recovery: the attachment is
            // underneath the registration, so if both fell due we must rebuild
            // the lower layer first or the recovery would only fail again.
            self.deferred = Some(match (self.deferred, what) {
                (Some(Maintenance::Reattachment), _) | (_, Maintenance::Reattachment) => {
                    Maintenance::Reattachment
                }
                _ => Maintenance::RegistrationRecovery,
            });
            MaintenanceDecision::Defer
        } else {
            MaintenanceDecision::Proceed
        }
    }

    /// Whether maintenance is currently being held back — reported in status
    /// so a deferred renewal reads as deliberate rather than as a stall.
    pub fn deferred(&self) -> Option<Maintenance> {
        self.deferred
    }

    /// How long maintenance has been held back, if it has.
    pub fn deferred_for(&self, now: SystemTime) -> Option<Duration> {
        self.deferred_since.and_then(|t| now.duration_since(t).ok())
    }

    /// Called when a call ends: returns the work that was held back, so the
    /// caller runs it immediately rather than waiting out another poll
    /// interval on a registration that may already have lapsed.
    pub fn release(&mut self) -> Option<Maintenance> {
        self.deferred_since = None;
        self.deferred.take()
    }
}

/// What a live status query answers (FR-014, FR-033).
///
/// Assembled from parts that already exist rather than tracked separately,
/// so it cannot disagree with the thing it describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceHealth {
    /// Whether the registration is currently accepted.
    pub registered: bool,
    /// Whether the network attachment is up **and routable** — attached but
    /// unrouted is the failure mode specs/015 R15 spent two hours proving is
    /// real, so "attached" alone is not enough.
    pub attached: bool,
    /// Whether the telephone-side half holds the PBX registration the outbound
    /// bridge leg needs. A bridged call needs *both* legs, so a call cannot be
    /// answered when this is false however healthy the carrier side is.
    pub pbx_registered: bool,
    /// Whether the Gm signaling connection carrying this line's SIP is up
    /// (specs/028). A registration can read accepted while its connection is
    /// silently dead — in which case no inbound call can be delivered — so
    /// this is a distinct condition from `registered`.
    pub gm_connection_up: bool,
    /// Whether a call is in progress.
    pub busy: bool,
    /// Whether the registration's granted lifetime has elapsed
    /// (specs/039-at-stall-watchdog, FR-016).
    ///
    /// Distinct from `!registered`: the state machine can read `Registered` or
    /// `Renewing` while the binding has quietly lapsed underneath it, which is
    /// exactly what happened on 2026-08-16 — `can_answer` stayed true and every
    /// dashboard agreed, for 2h45m, while the network was telling callers the
    /// phone was switched off.
    pub registration_expired: bool,
    /// Maintenance currently being held back for a call, if any.
    pub deferred: Option<Maintenance>,
}

impl ServiceHealth {
    /// Whether an incoming call could actually be answered right now.
    ///
    /// # Why this must never be optimistic
    ///
    /// Card assignment is exclusive (FR-034): a card on this path has **no
    /// circuit-switched fallback**, so when the path is down that card takes
    /// no calls at all. A `can_answer` that says yes when the answer is no
    /// does not merely mislead a dashboard — it means calls are being missed
    /// and nothing is reporting it (SC-009).
    ///
    /// So every condition must hold, and each is checked independently rather
    /// than inferred from another. In particular `registered` does not imply
    /// `attached`: the registration is allowed to outlive the attachment
    /// briefly, which is exactly when an optimistic answer would be wrong.
    pub fn can_answer(&self) -> bool {
        self.registered
            && !self.registration_expired
            && self.attached
            && self.gm_connection_up
            && self.pbx_registered
            && !self.busy
    }

    /// Why the service cannot answer, for an operator who needs to fix it
    /// rather than merely observe it. `None` when it can.
    ///
    /// Order matters: the two layers *underneath* the Gm connection
    /// (`attached`, then `registered`) are reported first, because a down
    /// attachment or registration is the *cause* of a down connection —
    /// surfacing the symptom over the cause would send an operator to the
    /// wrong place. The connection then ranks above `pbx_registered`, which is
    /// the far telephone-side leg (specs/028 R9).
    ///
    /// Expiry ranks immediately below the attachment and *above* the generic
    /// "not registered" for the same reason: it is the more specific
    /// diagnosis. During the 2026-08-16 outage the status reported only "not
    /// registered", which was true but gave no hint that the lifetime had
    /// lapsed nearly three hours earlier.
    pub fn blocked_reason(&self) -> Option<&'static str> {
        if !self.attached {
            Some("the network attachment is down")
        } else if self.registration_expired {
            Some("the registration has expired")
        } else if !self.registered {
            Some("not registered")
        } else if !self.gm_connection_up {
            Some("the carrier signaling connection is down")
        } else if !self.pbx_registered {
            Some("the PBX registration is down")
        } else if self.busy {
            Some("a call is already in progress")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call() -> BridgedCall {
        BridgedCall::new(
            "abc@carrier".to_string(),
            "+919000000000".to_string(),
            Some("Selvakumar Natesan".to_string()),
        )
    }

    // ---- call stages ------------------------------------------------------

    #[test]
    fn a_call_walks_the_expected_stages() {
        let mut c = call();
        assert_eq!(c.stage, CallStage::Offered);
        assert!(c.advance_to(CallStage::Answering));
        assert!(c.advance_to(CallStage::PbxRinging));
        assert!(c.advance_to(CallStage::Bridged));
        assert!(c.stage.is_success());
    }

    #[test]
    fn a_call_cannot_reach_bridged_without_the_pbx_ringing() {
        // Skipping PbxRinging would mean answering the carrier before a human
        // picked up — the caller then pays for silence.
        let mut c = call();
        c.advance_to(CallStage::Answering);
        assert!(!c.advance_to(CallStage::Bridged));
        assert_eq!(c.stage, CallStage::Answering);
    }

    #[test]
    fn only_bridged_counts_as_success() {
        for stage in [
            CallStage::Offered,
            CallStage::Answering,
            CallStage::PbxRinging,
            CallStage::Ended,
        ] {
            assert!(!stage.is_success(), "{stage:?} must not be a success");
        }
        assert!(CallStage::Bridged.is_success());
    }

    #[test]
    fn a_bridged_call_carrying_audio_one_way_is_not_a_success() {
        // FR-017, carried forward from feature 016 where this rule caught a
        // real defect. Reporting a one-way call as successful is worse than
        // reporting a failure, because nobody investigates a success.
        let mut c = call();
        c.advance_to(CallStage::Answering);
        c.advance_to(CallStage::PbxRinging);
        c.advance_to(CallStage::Bridged);
        c.end(EndedBy::Caller);

        assert!(c.succeeded(true));
        assert!(
            !c.succeeded(false),
            "one-way audio must never be reported as a successful call"
        );
    }

    #[test]
    fn a_call_that_never_bridged_is_not_a_success_even_with_good_media() {
        let mut c = call();
        c.advance_to(CallStage::Answering);
        c.end(EndedBy::Pbx);
        assert!(!c.succeeded(true));
    }

    #[test]
    fn ending_normally_does_not_erase_that_the_call_was_bridged() {
        // A successful call ends at `Ended` like any other, so the current
        // stage alone cannot tell success from a call that never connected.
        let mut c = call();
        c.advance_to(CallStage::Answering);
        c.advance_to(CallStage::PbxRinging);
        c.advance_to(CallStage::Bridged);
        c.end(EndedBy::Caller);

        assert_eq!(c.stage, CallStage::Ended);
        assert!(c.reached_bridged());
    }

    #[test]
    fn a_call_can_end_from_any_stage() {
        for stage in [
            CallStage::Offered,
            CallStage::Answering,
            CallStage::PbxRinging,
            CallStage::Bridged,
        ] {
            assert!(stage.can_advance_to(CallStage::Ended));
        }
    }

    #[test]
    fn the_first_cause_of_ending_wins() {
        // A teardown that later notices "the leg is gone" must not overwrite
        // the attachment loss that actually caused it.
        let mut c = call();
        c.end(EndedBy::AttachmentLost);
        c.end(EndedBy::Caller);
        assert_eq!(c.ended_by, Some(EndedBy::AttachmentLost));
    }

    #[test]
    fn attachment_loss_is_distinguishable_from_a_hangup() {
        // The two demand opposite responses, so they must never collapse.
        assert_ne!(EndedBy::AttachmentLost.as_str(), EndedBy::Caller.as_str());
        assert_eq!(EndedBy::AttachmentLost.as_str(), "attachment_lost");
    }

    #[test]
    fn the_control_reason_matches_the_end_cause_string_where_they_overlap() {
        // The whole basis for the model owning the attribution: the wire
        // reason the dispatch loop sends the telephone-side half is the same
        // string `EndedBy::as_str` records, for every cause both carry. If
        // these ever diverged, a call's history row and the control-channel
        // teardown would disagree about why it ended.
        for e in [
            EndedBy::Caller,
            EndedBy::Pbx,
            EndedBy::AttachmentLost,
            EndedBy::SessionTimerExpired,
            EndedBy::Shutdown,
        ] {
            assert_eq!(e.control_reason(), e.as_str(), "{e:?}");
        }
        // And the control reason is always one the reason vocabulary defines.
        assert_eq!(
            EndedBy::AttachmentLost.control_reason(),
            reason::ATTACHMENT_LOST
        );
        assert_eq!(
            EndedBy::SessionTimerExpired.control_reason(),
            reason::SESSION_TIMER_EXPIRED
        );
    }

    #[test]
    fn call_status_follows_bridged_and_media() {
        // Never bridged -> Missed, whatever the media verdict claims.
        let mut c = call();
        c.advance_to(CallStage::Answering);
        c.end(EndedBy::Pbx);
        assert_eq!(c.call_status(true), CallStatus::Missed);

        // Bridged with both-ways audio -> Answered.
        let mut ok = call();
        ok.advance_to(CallStage::Answering);
        ok.advance_to(CallStage::PbxRinging);
        ok.advance_to(CallStage::Bridged);
        ok.end(EndedBy::Caller);
        assert_eq!(ok.call_status(true), CallStatus::Answered);

        // Bridged but one-way audio -> Failed, not a success with a caveat.
        assert_eq!(ok.call_status(false), CallStatus::Failed);
    }

    // ---- the call slots (specs/017 FR-006, specs/166) --------------------

    fn bridged(call_id: &str) -> BridgedCall {
        let mut c = BridgedCall::new(call_id.into(), "+919000000001".into(), None);
        c.advance_to(CallStage::Answering);
        c.advance_to(CallStage::PbxRinging);
        c.advance_to(CallStage::Bridged);
        c
    }

    fn occupancy(connected: usize, setup_in_progress: bool) -> LineOccupancy {
        LineOccupancy {
            connected,
            setup_in_progress,
        }
    }

    #[test]
    fn an_idle_line_accepts() {
        for call_waiting in [false, true] {
            assert_eq!(
                Admission::for_line(&LineOccupancy::default(), call_waiting),
                Admission::Accept
            );
        }
    }

    #[test]
    fn one_answered_call_accepts_waiting_only_with_call_waiting_on() {
        assert_eq!(
            Admission::for_line(&occupancy(1, false), true),
            Admission::AcceptWaiting
        );
        assert_eq!(
            Admission::for_line(&occupancy(1, false), false),
            Admission::RejectBusy
        );
    }

    /// FR-020: waiting applies only once a call is answered. A setup in
    /// progress fills the line on its own, and also beside a connected call.
    #[test]
    fn a_setup_in_progress_rejects_even_with_call_waiting_on() {
        for connected in [0, 1] {
            for call_waiting in [false, true] {
                assert_eq!(
                    Admission::for_line(&occupancy(connected, true), call_waiting),
                    Admission::RejectBusy,
                    "connected={connected} call_waiting={call_waiting}"
                );
            }
        }
    }

    /// FR-002: a third call is refused, whatever the setting.
    #[test]
    fn two_calls_reject() {
        for call_waiting in [false, true] {
            assert_eq!(
                Admission::for_line(&occupancy(MAX_CALLS_PER_LINE, false), call_waiting),
                Admission::RejectBusy
            );
        }
        let mut slot = CallSlot::new(true);
        assert!(slot.accept(bridged("one")));
        assert_eq!(slot.admit(), Admission::AcceptWaiting);
        assert!(slot.accept(bridged("two")));
        assert_eq!(slot.admit(), Admission::RejectBusy);
        assert!(!slot.accept(bridged("three")));
        assert_eq!(slot.occupancy(), occupancy(2, false));
    }

    /// SC-004: with call waiting off the line keeps its single slot, exactly
    /// as before specs/166.
    #[test]
    fn call_waiting_off_keeps_the_single_slot() {
        let mut slot = CallSlot::new(false);
        assert_eq!(slot.admit(), Admission::Accept);
        assert!(slot.accept(bridged("one")));
        assert_eq!(slot.admit(), Admission::RejectBusy);
        assert!(!slot.accept(bridged("two")));
        slot.active_mut().unwrap().end(EndedBy::Caller);
        assert_eq!(slot.admit(), Admission::Accept);
    }

    #[test]
    fn ending_a_waiting_call_frees_its_slot_and_keeps_the_other() {
        let mut slot = CallSlot::new(true);
        slot.accept(bridged("one"));
        slot.accept(bridged("two"));
        slot.get_mut("two").unwrap().end(EndedBy::Pbx);
        let ended = slot.take_ended().expect("the ended call is returned");
        assert_eq!(ended.call_id, "two");
        assert_eq!(slot.active().unwrap().call_id, "one");
        assert_eq!(slot.admit(), Admission::AcceptWaiting);
    }

    #[test]
    fn a_second_call_is_rejected_busy_and_the_first_is_undisturbed() {
        // call_waiting = false: specs/017 FR-006's single slot.
        let mut slot = CallSlot::new(false);
        let mut first = call();
        first.advance_to(CallStage::Answering);
        first.advance_to(CallStage::PbxRinging);
        first.advance_to(CallStage::Bridged);
        assert!(slot.accept(first));

        assert_eq!(slot.admit(), Admission::RejectBusy);
        let second = BridgedCall::new("second@carrier".into(), "+911111111111".into(), None);
        assert!(
            !slot.accept(second),
            "the second call must not take the slot"
        );

        let active = slot.active().expect("the first call must still be there");
        assert_eq!(active.call_id, "abc@carrier");
        assert_eq!(active.stage, CallStage::Bridged);
    }

    #[test]
    fn a_still_ringing_call_also_occupies_the_slot() {
        // A human is already being asked to answer it, so the line is full
        // even with call waiting on (FR-020).
        for call_waiting in [false, true] {
            let mut slot = CallSlot::new(call_waiting);
            let mut c = call();
            c.advance_to(CallStage::Answering);
            slot.accept(c);
            assert_eq!(slot.admit(), Admission::RejectBusy);
        }
    }

    #[test]
    fn the_slot_frees_once_the_call_ends() {
        let mut slot = CallSlot::new(false);
        slot.accept(call());
        slot.active_mut().unwrap().end(EndedBy::Caller);

        assert!(!slot.is_busy());
        assert_eq!(slot.admit(), Admission::Accept);
        let ended = slot
            .take_ended()
            .expect("the ended call is returned for recording");
        assert_eq!(ended.ended_by, Some(EndedBy::Caller));
        assert!(slot.accept(BridgedCall::new("next".into(), "+912".into(), None)));
    }

    // ---- maintenance deferral ---------------------------------------------

    #[test]
    fn renewal_due_while_idle_proceeds() {
        let mut p = MaintenancePolicy::new();
        assert_eq!(
            p.decide(Maintenance::Renewal, false),
            MaintenanceDecision::Proceed
        );
        assert_eq!(p.deferred(), None);
    }

    #[test]
    fn a_refresh_due_during_a_call_proceeds_and_is_never_recorded_as_deferred() {
        let mut p = MaintenancePolicy::new();
        assert_eq!(
            p.decide(Maintenance::Renewal, true),
            MaintenanceDecision::Proceed,
            "an in-place refresh leaves the call's transport and dialogs alone"
        );
        assert_eq!(p.deferred(), None);
        assert_eq!(p.deferred_for(SystemTime::now()), None);
        assert_eq!(p.release(), None);
    }

    #[test]
    fn a_refresh_does_not_cancel_a_deferred_recovery() {
        let mut p = MaintenancePolicy::new();
        p.decide(Maintenance::RegistrationRecovery, true);
        assert_eq!(
            p.decide(Maintenance::Renewal, true),
            MaintenanceDecision::Proceed
        );
        assert_eq!(p.release(), Some(Maintenance::RegistrationRecovery));
    }

    #[test]
    fn registration_recovery_due_during_a_call_is_deferred_until_it_ends() {
        let mut p = MaintenancePolicy::new();
        assert_eq!(
            p.decide(Maintenance::RegistrationRecovery, true),
            MaintenanceDecision::Defer,
            "replacing the transport mid-call would cut the signalling the call's BYE needs"
        );
        assert_eq!(p.release(), Some(Maintenance::RegistrationRecovery));
        assert_eq!(p.deferred(), None, "released work is not deferred twice");
    }

    #[test]
    fn reattachment_due_during_a_call_is_deferred() {
        // The hazard this feature adds. Unguarded this drops a call roughly
        // every two hours, because that is how often the carrier tears the
        // attachment down.
        let mut p = MaintenancePolicy::new();
        assert_eq!(
            p.decide(Maintenance::Reattachment, true),
            MaintenanceDecision::Defer
        );
        assert_eq!(p.release(), Some(Maintenance::Reattachment));
    }

    #[test]
    fn reattachment_outranks_renewal_when_both_were_deferred() {
        // The attachment is underneath the registration: renewing first would
        // only fail again.
        let mut p = MaintenancePolicy::new();
        p.decide(Maintenance::RegistrationRecovery, true);
        p.decide(Maintenance::Reattachment, true);
        assert_eq!(p.release(), Some(Maintenance::Reattachment));

        let mut p = MaintenancePolicy::new();
        p.decide(Maintenance::Reattachment, true);
        p.decide(Maintenance::RegistrationRecovery, true);
        assert_eq!(
            p.release(),
            Some(Maintenance::Reattachment),
            "order of arrival must not change which layer is rebuilt first"
        );
    }

    #[test]
    fn a_call_may_outlive_its_registration() {
        // Deliberate: dropping a live conversation to satisfy a timer is worse
        // than a registration lapsing slightly late.
        let mut p = MaintenancePolicy::new();
        for _ in 0..100 {
            assert_eq!(
                p.decide(Maintenance::RegistrationRecovery, true),
                MaintenanceDecision::Defer
            );
        }
        assert!(p.deferred().is_some());
    }

    #[test]
    fn deferral_is_visible_so_it_reads_as_deliberate_not_as_a_stall() {
        let mut p = MaintenancePolicy::new();
        let before = SystemTime::now();
        p.decide(Maintenance::RegistrationRecovery, true);
        assert_eq!(p.deferred(), Some(Maintenance::RegistrationRecovery));
        assert!(p.deferred_for(before + Duration::from_secs(30)).is_some());
    }

    #[test]
    fn maintenance_resumes_after_the_call_ends() {
        let mut p = MaintenancePolicy::new();
        p.decide(Maintenance::RegistrationRecovery, true);
        p.release();
        assert_eq!(
            p.decide(Maintenance::RegistrationRecovery, false),
            MaintenanceDecision::Proceed
        );
    }
}
