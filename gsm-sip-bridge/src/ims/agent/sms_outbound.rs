//! Short messages this line submits over IMS (TS 24.341 §5.3.1), held in
//! memory part by part until the network has confirmed every one.
//!
//! # What "confirmed" means
//!
//! Each part travels as its own SIP `MESSAGE` carrying an RP-DATA
//! (`sms_pdu::build_rp_data_submit`) around an SMS-SUBMIT
//! (`sms_submit::encode_sms_submit`). The SIP answer (`202 Accepted`) only says
//! the request reached the network. The short message is taken only when the
//! service centre's **RP-ACK** comes back — as a `MESSAGE` request of its own
//! (TS 24.341 §5.3.1.3), which `handle_message` answers `200 OK` and hands
//! here as a [`SubmitAnswer`]. A part is confirmed by that RP-ACK and nothing
//! else; a message leaves memory once every one of its parts is confirmed.
//!
//! # When a part is sent again
//!
//! - the SIP request fails (a final non-2xx answer, or it could not be
//!   written at all);
//! - an RP-ERROR comes back, unless its RP-Cause is a permanent one (below);
//! - the `MESSAGE` gets no SIP answer within [`SIP_ANSWER_TIMEOUT`] (TR1M,
//!   TS 24.011 §10: at most 45 s);
//! - the network took the `MESSAGE` (2xx) but no RP-ACK follows within the
//!   line's `sms_rp_ack_timeout_sec` (3 min by default);
//! - the registration was replaced before the `MESSAGE` was answered, so its
//!   SIP answer can no longer reach this line.
//!
//! The next attempt goes after a backoff ([`RETRY_INITIAL_BACKOFF`] doubling
//! to [`RETRY_MAX_BACKOFF`]), as a new SIP transaction with a new RP-MR, but
//! with the part's **same TP-MR and TP-RD set** (TS 23.040 §9.2.3.6,
//! §9.2.3.25). If an earlier copy is still held by the SC, the SC refuses
//! the new one as a duplicate (TP-FCS `0xC5`) and that refusal confirms the
//! part.
//!
//! # Not sending a part twice
//!
//! TP-RD does not protect a copy the SC has already **delivered**: it no
//! longer holds it, so a retransmission is a new short message and the
//! recipient gets the text twice. That is what a premature retry does on a
//! live network, where the RP-ACK was seen 52 s after the `202` — past
//! TR1M. So the outbox avoids retrying what the SC may already have:
//!
//! - once the `MESSAGE` is answered 2xx, the RP-ACK is awaited for the
//!   longer `sms_rp_ack_timeout_sec` (`[vowifi]`/`[volte]`, 3 min by
//!   default), not TR1M;
//! - every RP-MR a part was sent with is remembered until the part is
//!   confirmed, and is not handed to another attempt meanwhile, so an RP-ACK
//!   to **any** earlier attempt still confirms the part — also when it
//!   arrives after the timeout, while the retry waits out its backoff;
//! - a replaced registration resends only parts whose `MESSAGE` was never
//!   answered. An accepted part's RP-ACK is a request to the line's public
//!   identity, which the network routes to the new binding.
//!
//! A part is given up on after [`MAX_SUBMIT_ATTEMPTS`]; the whole message is
//! then dropped and logged as failed. Without a bound, a message that never
//! gets through would be resent forever and hold one of the outbox's slots
//! (`[sms].outbox_capacity`) for good with it.
//!
//! An RP-ERROR whose RP-Cause says the SC will refuse the same SMS again
//! however often it is sent ([`PERMANENT_RP_CAUSES`]: an unassigned number,
//! barring, SMS not subscribed or blocked by the operator, a malformed PDU)
//! fails the message at once instead of waiting out every attempt. Any other
//! cause, and an RP-ERROR without one, is retried as above.
//!
//! # Numbering
//!
//! Each part's TP-MR is given when the part is first sent, one above the
//! last one given (TS 23.040 §9.2.3.6), continuing the SIM's own counter
//! (EF_SMSS), which the line reads at its first registration; every number
//! given out is saved back to the SIM in the background
//! ([`super::sms_counter`]). Without the SIM's counter the numbering starts
//! at random.
//!
//! # Ownership
//!
//! The status listener thread accepts submissions (a `ControlMessage::SendSms`,
//! whoever sent it) and answers at once: [`Outbox::prepare`] validates and
//! splits the text, the listener stores the message as one `sms_outbox` row
//! (`store::sms_outbox`, `queued`), and [`Outbox::enqueue`] queues it under
//! that row's `id`. The dispatch loop, sole owner of the registration, does all the
//! sending and answer matching. Both reach the [`Outbox`] through one mutex,
//! held only for bookkeeping and the non-blocking writes of a pass, never
//! across a store write.
//!
//! What the store needs to hear comes out as [`OutboxEvent`]s
//! ([`Outbox::take_events`]): a message's first part about to go out (it is
//! `sending` from then on, no longer `queued`: at most
//! [`MAX_PARTS_IN_FLIGHT`] parts of all the line's messages are out at once,
//! so a message may wait its turn), a part first sent (when the message asks
//! for delivery reports), a part confirmed, and a message finished, sent or
//! given up. The parts themselves live only in memory: a restart loses
//! whatever was still unconfirmed, and the next agent marks those rows failed
//! (`store::sms_outbox::fail_interrupted`).
//!
//! # Delivery reports
//!
//! With `[sms].request_status_reports` on when a message is prepared, each of
//! its parts asks the service centre for an SMS-STATUS-REPORT (TP-SRR). Each
//! part is reported with its TP-MR when it is first sent
//! ([`OutboxEvent::PartSubmitted`]), so the store can match a report to it
//! even when the report overtakes the part's RP-ACK, and again when it is
//! confirmed ([`OutboxEvent::PartAccepted`]) (`store::sms_delivery`). The
//! reports themselves may come back long after the message has left memory,
//! so they go to the store, not here.

use super::sms_counter::TpMrWriter;
use crate::ims::sms_codec::PhoneNumber;
use crate::ims::sms_pdu::{build_rp_data_submit, TP_FCS_DUPLICATE_SM};
use crate::ims::sms_submit::{encode_sms_submit, split_text, SubmitPart};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Parts awaiting the network's answer at any one time, across all messages.
/// Paces a long message instead of firing every part at the SC at once, and
/// bounds the RP-MRs in use well below the 256 an octet allows.
pub(crate) const MAX_PARTS_IN_FLIGHT: usize = 4;
/// How long a sent part may go without any final SIP answer to its
/// `MESSAGE` before it is sent again: TR1M's upper bound (TS 24.011 §10,
/// 35–45 s). Without an answer it is unknown whether the network has the
/// part at all.
pub(crate) const SIP_ANSWER_TIMEOUT: Duration = Duration::from_secs(45);
/// The wait before the first retry; doubles per attempt.
pub(crate) const RETRY_INITIAL_BACKOFF: Duration = Duration::from_secs(15);
/// The longest wait between two attempts.
pub(crate) const RETRY_MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Attempts per part before the message is given up on. With the backoff
/// above that is about half an hour of trying — long enough to ride out a
/// registration renewal or a short outage.
pub(crate) const MAX_SUBMIT_ATTEMPTS: u32 = 10;

/// RP-Causes of an RP-ERROR to an SMS-SUBMIT (TS 24.011 §8.2.5.4, Annex E)
/// that resending the same part cannot change, with their names. A part
/// refused with one of them fails its message at once. Left out, and so
/// retried: the network's temporary states (38 network out of order, 41
/// temporary failure, 42 congestion, 47 resources unavailable), 28
/// unidentified subscriber (a registration problem a renewal can fix), 81
/// invalid transfer reference (each attempt has a new RP-MR), 98 and 111
/// (protocol state), 127 interworking, and any value not listed.
pub(crate) const PERMANENT_RP_CAUSES: &[(u8, &str)] = &[
    (1, "unassigned number"),
    (8, "operator determined barring"),
    (10, "call barred"),
    (21, "short message transfer rejected"),
    (29, "facility rejected"),
    (30, "unknown subscriber"),
    (50, "requested facility not subscribed"),
    (69, "requested facility not implemented"),
    (95, "semantically incorrect message"),
    (96, "invalid mandatory information"),
    (97, "message type non-existent or not implemented"),
    (99, "information element non-existent or not implemented"),
];

/// The name of `cause` when it is a permanent refusal, `None` otherwise.
fn permanent_cause(cause: Option<u8>) -> Option<&'static str> {
    let cause = cause?;
    PERMANENT_RP_CAUSES
        .iter()
        .find(|(c, _)| *c == cause)
        .map(|(_, name)| *name)
}

/// The text a refusal is logged and reported with.
fn refusal_reason(cause: Option<u8>, tp_fcs: Option<u8>) -> String {
    let tp_fcs = tp_fcs.map_or("none".to_string(), |c| format!("0x{c:02X}"));
    match (cause, permanent_cause(cause)) {
        (Some(c), Some(name)) => format!(
            "the service centre refused it for good (RP-Cause {c}, {name}; TP-FCS {tp_fcs}); \
             not sent again"
        ),
        _ => format!(
            "the service centre refused it (RP-Cause {}, TP-FCS {tp_fcs})",
            cause.map_or("none".to_string(), |c| c.to_string()),
        ),
    }
}

/// Shared between the status listener (submits) and the dispatch loop
/// (sends, matches answers).
pub(crate) type SharedOutbox = Arc<Mutex<Outbox>>;

/// What a successful [`Outbox::enqueue`] tells the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Accepted {
    pub(crate) id: i64,
    pub(crate) parts: usize,
}

/// A message [`Outbox::prepare`] found sendable, split and encoded, waiting
/// for its store `id` before [`Outbox::enqueue`] queues it.
#[derive(Debug)]
pub(crate) struct Prepared {
    destination: PhoneNumber,
    text: String,
    parts: Vec<SubmitPart>,
    status_reports: bool,
}

impl Prepared {
    pub(crate) fn parts(&self) -> usize {
        self.parts.len()
    }

    pub(crate) fn destination(&self) -> String {
        self.destination.to_string()
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Its parts will ask for delivery reports.
    pub(crate) fn status_reports(&self) -> bool {
        self.status_reports
    }
}

/// What the store must record, in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutboxEvent {
    /// The first part of message `id` is about to go out: it is no longer
    /// waiting its turn behind other messages' parts.
    Started { id: i64 },
    /// The service centre confirmed another part of message `id`; `parts_sent`
    /// parts are now confirmed. A part confirmed again after a resend is not
    /// counted twice.
    Progress { id: i64, parts_sent: u32 },
    /// Part `part` (1-based) of message `id`, which asked for delivery
    /// reports, was sent for the first time with `tp_mr`, which every
    /// retransmission repeats and its report will name it by.
    PartSubmitted { id: i64, part: u32, tp_mr: u8 },
    /// The service centre took part `part` (1-based) of message `id`, which
    /// asked for delivery reports; its report will name it by `tp_mr`.
    /// Precedes the part's `Progress`.
    PartAccepted { id: i64, part: u32, tp_mr: u8 },
    /// Message `id` left memory: every part confirmed, or given up.
    Finished(Finished),
}

/// A message's outcome, with what its notification needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finished {
    pub(crate) id: i64,
    pub(crate) destination: String,
    pub(crate) text: String,
    pub(crate) created_at: String,
    pub(crate) parts_sent: u32,
    pub(crate) parts_total: u32,
    /// `None` when every part was confirmed; why it was given up otherwise.
    pub(crate) error: Option<String>,
}

/// The service centre's RP-layer verdict on one submitted part, as
/// `handle_message` decoded it from an inbound `MESSAGE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubmitAnswer {
    Ack {
        rp_mr: u8,
    },
    Error {
        rp_mr: u8,
        cause: Option<u8>,
        tp_fcs: Option<u8>,
    },
}

impl SubmitAnswer {
    fn rp_mr(self) -> u8 {
        match self {
            SubmitAnswer::Ack { rp_mr } | SubmitAnswer::Error { rp_mr, .. } => rp_mr,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PartState {
    /// To be sent once `due` has passed.
    Waiting {
        due: Instant,
    },
    /// Sent; waiting for the SIP answer and the RP-ACK.
    InFlight {
        call_id: String,
        rp_mr: u8,
        deadline: Instant,
        /// The SIP request was answered 2xx; only the RP-ACK is outstanding.
        sip_accepted: bool,
        /// This attempt carried TP-RD, so a duplicate refusal confirms it.
        reject_duplicates: bool,
    },
    Confirmed,
}

struct Part {
    body: SubmitPart,
    /// Given when the part is first sent, the next number of the line's
    /// counter, and fixed from then on: every retransmission repeats it.
    tp_mr: Option<u8>,
    attempts: u32,
    /// The RP-MR of every attempt written to the network, oldest first. An
    /// RP-ACK to any of them confirms the part; none is reused while the part
    /// is unconfirmed. Non-empty also means the next copy sets TP-RD.
    rp_mrs: Vec<u8>,
    state: PartState,
}

struct Message {
    /// The message's `sms_outbox` row.
    id: i64,
    destination: PhoneNumber,
    /// As typed, for the outcome's notification.
    text: String,
    /// When it was queued (RFC 3339), likewise.
    created_at: String,
    parts: Vec<Part>,
    /// Set when a part ran out of attempts or was refused for good; the
    /// message is dropped at the end of the call that set it.
    failed: Option<String>,
    /// Some part has been handed to the network ([`OutboxEvent::Started`]).
    started: bool,
    /// Every part asks for a delivery report (TP-SRR).
    status_reports: bool,
}

impl Message {
    fn label(&self, index: usize) -> String {
        format!("{}/{}", index + 1, self.parts.len())
    }

    fn confirmed(&self) -> u32 {
        let n = self
            .parts
            .iter()
            .filter(|p| p.state == PartState::Confirmed)
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Marks part `index` confirmed and records it in `events`.
    fn confirm(&mut self, index: usize, events: &mut Vec<OutboxEvent>) {
        self.parts[index].state = PartState::Confirmed;
        // A confirmed part was sent, so it has its TP-MR.
        if let (true, Some(tp_mr)) = (self.status_reports, self.parts[index].tp_mr) {
            events.push(OutboxEvent::PartAccepted {
                id: self.id,
                part: u32::try_from(index + 1).unwrap_or(u32::MAX),
                tp_mr,
            });
        }
        events.push(OutboxEvent::Progress {
            id: self.id,
            parts_sent: self.confirmed(),
        });
    }

    fn finished(&self, error: Option<String>) -> OutboxEvent {
        OutboxEvent::Finished(Finished {
            id: self.id,
            destination: self.destination.to_string(),
            text: self.text.clone(),
            created_at: self.created_at.clone(),
            parts_sent: self.confirmed(),
            parts_total: u32::try_from(self.parts.len()).unwrap_or(u32::MAX),
            error,
        })
    }
}

/// See the module docs.
pub(crate) struct Outbox {
    messages: VecDeque<Message>,
    smsc: Option<PhoneNumber>,
    events: Vec<OutboxEvent>,
    #[cfg(test)]
    next_test_id: i64,
    /// The TP-MR the next part sent gets: one above the SIM's counter
    /// ([`Outbox::continue_sim_counter`]), or a random start without it.
    next_tp_mr: u8,
    /// Saves each TP-MR given out to the SIM (`sms_counter`).
    tp_mr_writer: Option<TpMrWriter>,
    next_rp_mr: u8,
    next_reference: u8,
    /// How long, counted from the network's 2xx to the `MESSAGE`, a part may
    /// go without its RP-ACK before it is sent again: the line's
    /// `sms_rp_ack_timeout_sec` (`config::VowifiConfig`). Deliberately well
    /// past TR1M — see the module docs.
    rp_ack_timeout: Duration,
    /// Messages held at once, `[sms].outbox_capacity`. A submission beyond it
    /// is refused, not queued: the submitter is told so, and nothing grows
    /// without bound behind a slow network.
    capacity: usize,
    /// `[sms].request_status_reports`: messages prepared from now on ask for
    /// delivery reports.
    status_reports: bool,
}

impl Outbox {
    /// The TP-MR and concatenation reference start at random values so a
    /// restarted agent does not reuse the ones its predecessor just sent
    /// (a recipient's phone joins parts by reference and sender). The TP-MR
    /// continues the SIM's own counter instead once
    /// [`Outbox::continue_sim_counter`] is given it.
    pub(crate) fn new(rp_ack_timeout: Duration, capacity: usize) -> Self {
        Self {
            rp_ack_timeout,
            capacity,
            status_reports: false,
            messages: VecDeque::new(),
            smsc: None,
            events: Vec::new(),
            #[cfg(test)]
            next_test_id: 1,
            next_tp_mr: rand::random(),
            tp_mr_writer: None,
            next_rp_mr: rand::random(),
            next_reference: rand::random(),
        }
    }

    /// Numbers the parts sent from now on after `last_used`, the SIM's own
    /// counter (EF_SMSS, TS 23.040 §9.2.3.6), when it could be read, and
    /// hands every number given out to `writer` to save back to the SIM.
    /// Called once, when the line starts; a part queued before is numbered
    /// when it is first sent, so it continues the counter too.
    pub(crate) fn continue_sim_counter(
        &mut self,
        last_used: Option<u8>,
        writer: Option<TpMrWriter>,
    ) {
        if let Some(last_used) = last_used {
            self.next_tp_mr = last_used.wrapping_add(1);
        }
        self.tp_mr_writer = writer;
    }

    /// Asks for delivery reports on the messages prepared from now on
    /// (`[sms].request_status_reports`).
    pub(crate) fn set_status_reports(&mut self, on: bool) {
        self.status_reports = on;
    }

    /// Keeps the service centre in step with the registration, which reads
    /// it from the SIM each time it is made.
    pub(crate) fn set_smsc(&mut self, smsc: Option<&PhoneNumber>) {
        if self.smsc.as_ref() != smsc {
            self.smsc = smsc.cloned();
        }
    }

    /// Messages still held.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.messages.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// What happened since the last call, for the store, oldest first.
    pub(crate) fn take_events(&mut self) -> Vec<OutboxEvent> {
        std::mem::take(&mut self.events)
    }

    /// Validates and splits one message without queueing it. Errors are
    /// worded to be passed on as they are to whoever submitted it: a bad
    /// number, an empty or oversized text, a line that cannot send, or a full
    /// outbox.
    ///
    /// The caller stores the message and then calls [`Outbox::enqueue`] with
    /// its `id`, releasing the lock in between so a slow store never holds up
    /// the dispatch loop. Only the status listener prepares and enqueues, one
    /// submission at a time, and the dispatch loop only ever removes
    /// messages, so the capacity checked here still holds at the enqueue.
    pub(crate) fn prepare(&mut self, destination: &str, text: &str) -> Result<Prepared, String> {
        let destination = PhoneNumber::parse(destination)?;
        if self.smsc.is_none() {
            return Err(
                "this line has no SMS service centre address (the SIM's EF_SMSP is empty or \
                 unreadable), so it cannot send SMS"
                    .into(),
            );
        }
        if self.messages.len() >= self.capacity {
            return Err(format!(
                "{} messages are already waiting to be confirmed on this line; \
                 try again later",
                self.capacity
            ));
        }
        let parts = split_text(text, self.next_reference)?;
        if parts.len() > 1 {
            self.next_reference = self.next_reference.wrapping_add(1);
        }
        Ok(Prepared {
            destination,
            text: text.to_string(),
            parts,
            status_reports: self.status_reports,
        })
    }

    /// Queues a prepared message under its store `id`.
    pub(crate) fn enqueue(
        &mut self,
        prepared: Prepared,
        id: i64,
        created_at: String,
        now: Instant,
    ) -> Accepted {
        let Prepared {
            destination,
            text,
            parts,
            status_reports,
        } = prepared;
        let parts: Vec<Part> = parts
            .into_iter()
            .map(|body| Part {
                body,
                tp_mr: None,
                attempts: 0,
                rp_mrs: Vec::new(),
                state: PartState::Waiting { due: now },
            })
            .collect();
        let accepted = Accepted {
            id,
            parts: parts.len(),
        };
        tracing::info!(
            sms_id = id,
            destination = %destination,
            parts = parts.len(),
            "accepted an SMS to send; it is held in memory until every part is confirmed"
        );
        self.messages.push_back(Message {
            id,
            destination,
            text,
            created_at,
            parts,
            failed: None,
            started: false,
            status_reports,
        });
        accepted
    }

    /// [`Outbox::prepare`] and [`Outbox::enqueue`] with a made-up id.
    #[cfg(test)]
    pub(crate) fn submit(
        &mut self,
        destination: &str,
        text: &str,
        now: Instant,
    ) -> Result<Accepted, String> {
        let prepared = self.prepare(destination, text)?;
        let id = self.next_test_id;
        self.next_test_id += 1;
        Ok(self.enqueue(prepared, id, "2026-11-16T10:00:00+00:00".into(), now))
    }

    /// One dispatch pass: retries what timed out, then sends whatever is
    /// due, up to [`MAX_PARTS_IN_FLIGHT`]. `send` writes one RP-DATA to the
    /// service centre and returns the request's `Call-ID`, or `None` when it
    /// could not be written.
    pub(crate) fn service(
        &mut self,
        now: Instant,
        send: &mut dyn FnMut(&PhoneNumber, &[u8]) -> Option<String>,
    ) {
        for message in &mut self.messages {
            for index in 0..message.parts.len() {
                let timed_out = matches!(
                    &message.parts[index].state,
                    PartState::InFlight { deadline, .. } if *deadline <= now
                );
                if timed_out {
                    let reason = match &message.parts[index].state {
                        PartState::InFlight {
                            sip_accepted: true, ..
                        } => "no RP-ACK from the service centre in time",
                        _ => "no answer to the MESSAGE in time",
                    };
                    retry_later(message, index, now, reason);
                }
            }
        }
        self.drop_failed();

        let mut in_flight: Vec<u8> = self.in_flight_rp_mrs();
        let mut remembered: Vec<u8> = self.remembered_rp_mrs();
        for message in &mut self.messages {
            for index in 0..message.parts.len() {
                if in_flight.len() >= MAX_PARTS_IN_FLIGHT {
                    break;
                }
                let due = matches!(
                    message.parts[index].state,
                    PartState::Waiting { due } if due <= now
                );
                if !due || message.failed.is_some() {
                    continue;
                }
                let Some(smsc) = self.smsc.as_ref() else {
                    // Counts as an attempt, so a line whose SIM never yields
                    // a service centre again still gives up eventually.
                    message.parts[index].attempts += 1;
                    retry_later(
                        message,
                        index,
                        now,
                        "no SMS service centre address since the last registration",
                    );
                    continue;
                };
                if !message.started {
                    message.started = true;
                    self.events.push(OutboxEvent::Started { id: message.id });
                }
                let rp_mr = next_free(&mut self.next_rp_mr, &in_flight, &remembered);
                let label = message.label(index);
                let part = &mut message.parts[index];
                part.attempts += 1;
                let reject_duplicates = !part.rp_mrs.is_empty();
                let tp_mr = match part.tp_mr {
                    Some(tp_mr) => tp_mr,
                    None => {
                        let tp_mr = self.next_tp_mr;
                        self.next_tp_mr = tp_mr.wrapping_add(1);
                        part.tp_mr = Some(tp_mr);
                        if let Some(writer) = &self.tp_mr_writer {
                            writer.note(tp_mr);
                        }
                        tp_mr
                    }
                };
                let tpdu = encode_sms_submit(
                    &part.body,
                    &message.destination,
                    tp_mr,
                    reject_duplicates,
                    message.status_reports,
                );
                let rp_data = build_rp_data_submit(rp_mr, smsc, &tpdu);
                match send(smsc, &rp_data) {
                    Some(call_id) => {
                        if message.status_reports && part.rp_mrs.is_empty() {
                            self.events.push(OutboxEvent::PartSubmitted {
                                id: message.id,
                                part: u32::try_from(index + 1).unwrap_or(u32::MAX),
                                tp_mr,
                            });
                        }
                        part.rp_mrs.push(rp_mr);
                        remembered.push(rp_mr);
                        tracing::info!(
                            sms_id = message.id,
                            part = %label,
                            attempt = part.attempts,
                            rp_mr,
                            tp_mr,
                            reject_duplicates,
                            submit_call_id = %call_id,
                            "sent an SMS part to the service centre"
                        );
                        part.state = PartState::InFlight {
                            call_id,
                            rp_mr,
                            deadline: now + SIP_ANSWER_TIMEOUT,
                            sip_accepted: false,
                            reject_duplicates,
                        };
                        in_flight.push(rp_mr);
                    }
                    None => retry_later(message, index, now, "the MESSAGE could not be sent"),
                }
            }
        }
        self.drop_failed();
    }

    /// The network's SIP answer to one of our submissions. `true` when the
    /// response was ours (and so needs no other handling).
    pub(crate) fn on_sip_response(
        &mut self,
        call_id: &str,
        status: u16,
        reason: &str,
        now: Instant,
    ) -> bool {
        let Some((m, index)) = self.find(
            |part| matches!(&part.state, PartState::InFlight { call_id: c, .. } if c == call_id),
        ) else {
            return false;
        };
        let message = &mut self.messages[m];
        match status {
            100..=199 => {}
            200..=299 => {
                if let PartState::InFlight {
                    sip_accepted,
                    deadline,
                    ..
                } = &mut message.parts[index].state
                {
                    // The SC has the part now: give its RP-ACK the longer wait.
                    *sip_accepted = true;
                    *deadline = now + self.rp_ack_timeout;
                }
                tracing::debug!(
                    sms_id = message.id,
                    part = %message.label(index),
                    status,
                    "the network took the SMS MESSAGE; waiting for the service centre's RP-ACK"
                );
            }
            _ => retry_later(
                message,
                index,
                now,
                &format!("the network answered the MESSAGE {status} {reason}"),
            ),
        }
        self.drop_failed();
        true
    }

    /// The service centre's RP-ACK or RP-ERROR. `true` when it answered an
    /// attempt at a part of ours that is not confirmed yet — the one in
    /// flight or an earlier one.
    pub(crate) fn on_rp_answer(&mut self, answer: SubmitAnswer, now: Instant) -> bool {
        let rp_mr = answer.rp_mr();
        let Some((m, index)) =
            self.find(|part| part.state != PartState::Confirmed && part.rp_mrs.contains(&rp_mr))
        else {
            return false;
        };
        let message = &mut self.messages[m];
        let current = matches!(
            message.parts[index].state,
            PartState::InFlight { rp_mr: r, .. } if r == rp_mr
        );
        if !current {
            // An answer to an attempt already timed out, failed or replaced.
            // Its RP-ACK means the SC took that copy, so the part is done: a
            // retry still waiting is not sent, and one in flight can no
            // longer be stopped but needs no answer. An RP-ERROR to it
            // changes nothing while a newer copy is in flight — that copy's
            // own answer decides — but a permanent one fails a part still
            // waiting for its retry, which would only be refused again.
            match answer {
                SubmitAnswer::Ack { .. } => {
                    message.confirm(index, &mut self.events);
                    tracing::info!(
                        sms_id = message.id,
                        part = %message.label(index),
                        rp_mr,
                        "the service centre confirmed an earlier attempt at an SMS part; \
                         not sending it again"
                    );
                }
                SubmitAnswer::Error { cause, tp_fcs, .. }
                    if permanent_cause(cause).is_some()
                        && matches!(message.parts[index].state, PartState::Waiting { .. }) =>
                {
                    let reason = refusal_reason(cause, tp_fcs);
                    message.failed = Some(format!("part {}: {reason}", message.label(index)));
                }
                SubmitAnswer::Error { cause, tp_fcs, .. } => {
                    tracing::info!(
                        sms_id = message.id,
                        part = %message.label(index),
                        rp_mr,
                        cause = ?cause,
                        tp_fcs = ?tp_fcs,
                        "an RP-ERROR to an earlier attempt at an SMS part; its retry stands"
                    );
                }
            }
            self.drop_failed();
            self.drop_confirmed();
            return true;
        }
        let carried_rd = matches!(
            message.parts[index].state,
            PartState::InFlight {
                reject_duplicates: true,
                ..
            }
        );
        match answer {
            SubmitAnswer::Ack { .. } => {
                message.confirm(index, &mut self.events);
                tracing::info!(
                    sms_id = message.id,
                    part = %message.label(index),
                    rp_mr,
                    "the service centre confirmed an SMS part"
                );
            }
            SubmitAnswer::Error {
                tp_fcs: Some(TP_FCS_DUPLICATE_SM),
                ..
            } if carried_rd => {
                message.confirm(index, &mut self.events);
                tracing::info!(
                    sms_id = message.id,
                    part = %message.label(index),
                    rp_mr,
                    "the service centre already holds this SMS part from an earlier attempt; \
                     counting it as confirmed"
                );
            }
            SubmitAnswer::Error { cause, tp_fcs, .. } => {
                let reason = refusal_reason(cause, tp_fcs);
                if permanent_cause(cause).is_some() {
                    message.failed = Some(format!("part {}: {reason}", message.label(index)));
                } else {
                    retry_later(message, index, now, &reason);
                }
            }
        }
        self.drop_failed();
        self.drop_confirmed();
        true
    }

    /// The registration was replaced: the SIP answer to a `MESSAGE` still
    /// unanswered was due on a connection that no longer exists, so such a
    /// part is sent again now rather than after its timeout. Not an extra
    /// attempt — the one in flight already counted — and TP-RD is set.
    ///
    /// A part the network already accepted (2xx) is left waiting: the SC has
    /// it, and its RP-ACK is a request to the line's public identity, which
    /// reaches the new binding. Resending it would deliver the text twice
    /// once the SC has passed the first copy on (see the module docs).
    pub(crate) fn on_registration_replaced(&mut self, now: Instant) {
        for message in &mut self.messages {
            for part in &mut message.parts {
                if matches!(
                    part.state,
                    PartState::InFlight {
                        sip_accepted: false,
                        ..
                    }
                ) {
                    part.state = PartState::Waiting { due: now };
                }
            }
        }
    }

    fn find(&self, matches: impl Fn(&Part) -> bool) -> Option<(usize, usize)> {
        self.messages.iter().enumerate().find_map(|(m, message)| {
            message
                .parts
                .iter()
                .position(&matches)
                .map(|index| (m, index))
        })
    }

    fn in_flight_rp_mrs(&self) -> Vec<u8> {
        self.messages
            .iter()
            .flat_map(|m| m.parts.iter())
            .filter_map(|p| match p.state {
                PartState::InFlight { rp_mr, .. } => Some(rp_mr),
                _ => None,
            })
            .collect()
    }

    /// The RP-MRs of every attempt at a part not yet confirmed.
    fn remembered_rp_mrs(&self) -> Vec<u8> {
        self.messages
            .iter()
            .flat_map(|m| m.parts.iter())
            .filter(|p| p.state != PartState::Confirmed)
            .flat_map(|p| p.rp_mrs.iter().copied())
            .collect()
    }

    fn drop_confirmed(&mut self) {
        let events = &mut self.events;
        self.messages.retain(|message| {
            let done = message
                .parts
                .iter()
                .all(|p| p.state == PartState::Confirmed);
            if done {
                events.push(message.finished(None));
                tracing::info!(
                    sms_id = message.id,
                    destination = %message.destination,
                    parts = message.parts.len(),
                    "every part of the SMS is confirmed; removed it from memory"
                );
            }
            !done
        });
    }

    fn drop_failed(&mut self) {
        let events = &mut self.events;
        self.messages.retain(|message| {
            let Some(reason) = &message.failed else {
                return true;
            };
            let confirmed = message.confirmed();
            events.push(message.finished(Some(reason.clone())));
            tracing::error!(
                sms_id = message.id,
                destination = %message.destination,
                parts = message.parts.len(),
                confirmed,
                reason = %reason,
                "gave up sending an SMS; removed it from memory"
            );
            false
        });
    }
}

/// Schedules part `index` of `message` for another attempt after the
/// backoff its attempt count earns, or marks the message failed when it has
/// none left.
fn retry_later(message: &mut Message, index: usize, now: Instant, reason: &str) {
    let label = message.label(index);
    let part = &mut message.parts[index];
    if part.attempts >= MAX_SUBMIT_ATTEMPTS {
        message.failed = Some(format!(
            "part {label}: {reason}, after {MAX_SUBMIT_ATTEMPTS} attempts"
        ));
        return;
    }
    let backoff = backoff_after(part.attempts);
    tracing::warn!(
        sms_id = message.id,
        part = %label,
        attempt = part.attempts,
        retry_in_secs = backoff.as_secs(),
        reason,
        "an SMS part was not confirmed; sending it again"
    );
    part.state = PartState::Waiting { due: now + backoff };
}

/// [`RETRY_INITIAL_BACKOFF`] after the first attempt, doubling, capped at
/// [`RETRY_MAX_BACKOFF`]. A part that has not been attempted yet (no SMSC at
/// its first turn) waits the initial step too.
fn backoff_after(attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(16);
    RETRY_INITIAL_BACKOFF
        .saturating_mul(1 << doublings)
        .min(RETRY_MAX_BACKOFF)
}

/// The next RP-MR neither in flight nor `remembered` for an earlier attempt
/// at an unconfirmed part. An RP-ACK is matched by this value alone, so it
/// must name one attempt. Only if every value is remembered (hundreds of
/// unconfirmed attempts at once) does one of those go again — never one in
/// flight, of which there are at most [`MAX_PARTS_IN_FLIGHT`].
fn next_free(next: &mut u8, in_flight: &[u8], remembered: &[u8]) -> u8 {
    for _ in 0..=u8::MAX {
        let candidate = *next;
        *next = next.wrapping_add(1);
        if !in_flight.contains(&candidate) && !remembered.contains(&candidate) {
            return candidate;
        }
    }
    // Ends: fewer than 256 values are in flight.
    loop {
        let candidate = *next;
        *next = next.wrapping_add(1);
        if !in_flight.contains(&candidate) {
            return candidate;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ims::sms_pdu::{decode_vnd_3gpp_sms, DecodedRp};

    /// One recorded `send`: the RP-DATA bytes and the Call-ID handed back.
    struct Sent {
        rp_data: Vec<u8>,
        call_id: String,
    }

    /// The configured default, `sms_rp_ack_timeout_sec = 180`.
    const RP_ACK_TIMEOUT: Duration =
        Duration::from_secs(crate::config::DEFAULT_SMS_RP_ACK_TIMEOUT_SEC);

    /// The configured default, `[sms].outbox_capacity = 32`.
    const CAPACITY: usize = crate::config::DEFAULT_SMS_OUTBOX_CAPACITY;

    fn outbox() -> Outbox {
        let mut o = Outbox::new(RP_ACK_TIMEOUT, CAPACITY);
        o.set_smsc(Some(&PhoneNumber::parse("+919000000009").unwrap()));
        o
    }

    fn service(o: &mut Outbox, now: Instant, sent: &mut Vec<Sent>, writable: bool) {
        let mut n = sent.len();
        o.service(now, &mut |_, rp| {
            if !writable {
                return None;
            }
            n += 1;
            let call_id = format!("call-{n}");
            sent.push(Sent {
                rp_data: rp.to_vec(),
                call_id: call_id.clone(),
            });
            Some(call_id)
        });
    }

    /// RP-MR is octet 1 of an MO RP-DATA; the TPDU follows the SC address.
    fn rp_mr(rp: &[u8]) -> u8 {
        rp[1]
    }

    fn tpdu(rp: &[u8]) -> &[u8] {
        let da_len = usize::from(rp[3]);
        &rp[4 + da_len + 1..]
    }

    #[test]
    fn a_message_leaves_memory_only_when_every_part_is_confirmed() {
        let mut o = outbox();
        let now = Instant::now();
        let accepted = o.submit("+919000000001", &"x".repeat(200), now).unwrap();
        assert_eq!(accepted.parts, 2);
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert_eq!(sent.len(), 2);

        assert!(o.on_sip_response(&sent[0].call_id, 202, "Accepted", now));
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[0].rp_data)
            },
            now
        ));
        assert_eq!(o.len(), 1, "one part is still unconfirmed");
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[1].rp_data)
            },
            now
        ));
        assert_eq!(o.len(), 0);
    }

    #[test]
    fn the_rp_data_round_trips_to_a_submit_the_decoder_classifies() {
        let mut o = outbox();
        let now = Instant::now();
        o.submit("+919000000001", "Hi", now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        // An MO RP-DATA is MS→network: our own decoder must refuse to read it
        // as something the network sent us.
        assert!(decode_vnd_3gpp_sms(&sent[0].rp_data).is_err());
        assert_eq!(tpdu(&sent[0].rp_data)[0] & 0x03, 0x01, "SMS-SUBMIT");
    }

    #[test]
    fn parts_continue_the_sims_counter_and_wrap_after_ff() {
        let mut o = outbox();
        o.continue_sim_counter(Some(0xFE), None);
        let now = Instant::now();
        o.submit("+919000000001", &"x".repeat(200), now).unwrap();
        o.submit("+919000000002", "Hi", now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        let tp_mrs: Vec<u8> = sent.iter().map(|s| tpdu(&s.rp_data)[1]).collect();
        assert_eq!(
            tp_mrs,
            [0xFF, 0x00, 0x01],
            "one above the SIM's last, in send order"
        );
    }

    #[test]
    fn a_part_queued_before_the_counter_is_read_still_continues_it() {
        let mut o = outbox();
        let now = Instant::now();
        o.submit("+919000000001", "Hi", now).unwrap();
        o.continue_sim_counter(Some(0x6D), None);
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert_eq!(tpdu(&sent[0].rp_data)[1], 0x6E, "numbered when first sent");
    }

    #[test]
    fn a_line_without_the_sims_counter_keeps_its_own_numbering() {
        let mut o = outbox();
        let first = o.next_tp_mr;
        o.continue_sim_counter(None, None);
        assert_eq!(o.next_tp_mr, first);
    }

    #[test]
    fn every_number_given_out_goes_to_the_sim_writer_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = TpMrWriter::spawn(Some(0x10), move |v| {
            let _ = tx.send(v);
            Ok(())
        });
        let mut o = outbox();
        o.continue_sim_counter(Some(0x10), Some(writer));
        let start = Instant::now();
        o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        let wait = Duration::from_secs(5);
        assert_eq!(rx.recv_timeout(wait).unwrap(), 0x11);
        // A resend repeats the number and gives out none.
        service(&mut o, start + SIP_ANSWER_TIMEOUT, &mut sent, true);
        service(
            &mut o,
            start + SIP_ANSWER_TIMEOUT + RETRY_INITIAL_BACKOFF,
            &mut sent,
            true,
        );
        assert_eq!(sent.len(), 2);
        assert_eq!(tpdu(&sent[1].rp_data)[1], 0x11);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn an_unanswered_part_is_resent_with_its_tp_mr_and_tp_rd_set() {
        let mut o = outbox();
        let start = Instant::now();
        o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        assert_eq!(tpdu(&sent[0].rp_data)[0] & 0x04, 0, "first copy: no TP-RD");

        // Not yet timed out: nothing new goes out.
        service(&mut o, start + SIP_ANSWER_TIMEOUT / 2, &mut sent, true);
        assert_eq!(sent.len(), 1);

        // Timed out: scheduled, then sent after the backoff.
        let timed_out = start + SIP_ANSWER_TIMEOUT;
        service(&mut o, timed_out, &mut sent, true);
        assert_eq!(sent.len(), 1, "waits out the backoff first");
        service(&mut o, timed_out + RETRY_INITIAL_BACKOFF, &mut sent, true);
        assert_eq!(sent.len(), 2);

        let (first, again) = (tpdu(&sent[0].rp_data), tpdu(&sent[1].rp_data));
        assert_eq!(again[0] & 0x04, 0x04, "the retransmission sets TP-RD");
        assert_eq!(first[1], again[1], "the same TP-MR");
        assert_ne!(
            rp_mr(&sent[0].rp_data),
            rp_mr(&sent[1].rp_data),
            "a new RP transaction"
        );
        assert_ne!(sent[0].call_id, sent[1].call_id);

        // A late RP-ACK to the first attempt still confirms the part, and the
        // answer to the second then matches nothing.
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[0].rp_data)
            },
            timed_out
        ));
        assert_eq!(o.len(), 0);
        assert!(!o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[1].rp_data)
            },
            timed_out
        ));
    }

    /// The live case: the SC answered `202` at once and its RP-ACK came 52 s
    /// later. Resending at TR1M delivered the text twice.
    #[test]
    fn an_accepted_part_waits_past_tr1m_for_its_rp_ack_and_is_not_resent() {
        let mut o = outbox();
        let start = Instant::now();
        o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        assert!(o.on_sip_response(&sent[0].call_id, 202, "Accepted", start));

        for secs in [45, 52, 60, 90] {
            service(&mut o, start + Duration::from_secs(secs), &mut sent, true);
        }
        assert_eq!(sent.len(), 1, "nothing is resent while the RP-ACK is due");
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[0].rp_data)
            },
            start + Duration::from_secs(52)
        ));
        assert_eq!(o.len(), 0);
        service(&mut o, start + RP_ACK_TIMEOUT * 2, &mut sent, true);
        assert_eq!(sent.len(), 1);
    }

    #[test]
    fn an_rp_ack_arriving_during_the_backoff_cancels_the_retry() {
        let mut o = outbox();
        let start = Instant::now();
        o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        assert!(o.on_sip_response(&sent[0].call_id, 202, "Accepted", start));

        // The RP-ACK wait runs out: a retry is scheduled after the backoff…
        let timed_out = start + RP_ACK_TIMEOUT;
        service(&mut o, timed_out, &mut sent, true);
        assert_eq!(sent.len(), 1);
        // …and the late RP-ACK arrives before it is due.
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[0].rp_data)
            },
            timed_out + RETRY_INITIAL_BACKOFF / 2
        ));
        assert_eq!(o.len(), 0);
        service(&mut o, timed_out + RETRY_INITIAL_BACKOFF, &mut sent, true);
        assert_eq!(sent.len(), 1, "the retry was never sent");
    }

    #[test]
    fn an_rp_error_to_an_earlier_attempt_leaves_the_retry_alone() {
        let mut o = outbox();
        let start = Instant::now();
        o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        let timed_out = start + SIP_ANSWER_TIMEOUT;
        service(&mut o, timed_out, &mut sent, true);
        service(&mut o, timed_out + RETRY_INITIAL_BACKOFF, &mut sent, true);
        assert_eq!(sent.len(), 2);

        // An RP-ERROR to the first copy: the second, in flight, still stands.
        assert!(o.on_rp_answer(
            SubmitAnswer::Error {
                rp_mr: rp_mr(&sent[0].rp_data),
                cause: Some(41),
                tp_fcs: None,
            },
            timed_out + RETRY_INITIAL_BACKOFF
        ));
        let later = timed_out + RETRY_INITIAL_BACKOFF + SIP_ANSWER_TIMEOUT / 2;
        service(&mut o, later, &mut sent, true);
        assert_eq!(sent.len(), 2, "no extra retry for the earlier attempt");
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[1].rp_data)
            },
            later
        ));
        assert_eq!(o.len(), 0);
    }

    #[test]
    fn an_earlier_attempts_rp_mr_is_not_reused_while_its_part_is_unconfirmed() {
        let mut next = 10;
        // Skips what is in flight and what an earlier attempt used.
        assert_eq!(next_free(&mut next, &[10], &[11, 12]), 13);
        // With every value remembered, one not in flight still goes out.
        let all: Vec<u8> = (0..=u8::MAX).collect();
        let mut next = 10;
        assert_eq!(next_free(&mut next, &[10, 11], &all), 12);
    }

    #[test]
    fn an_rp_error_or_a_sip_failure_resends_the_part() {
        let mut o = outbox();
        let now = Instant::now();
        o.submit("+919000000001", "Hi", now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert!(o.on_rp_answer(
            SubmitAnswer::Error {
                rp_mr: rp_mr(&sent[0].rp_data),
                cause: Some(41),
                tp_fcs: None,
            },
            now
        ));
        service(&mut o, now + RETRY_INITIAL_BACKOFF, &mut sent, true);
        assert_eq!(sent.len(), 2);

        assert!(o.on_sip_response(&sent[1].call_id, 503, "Service Unavailable", now));
        service(&mut o, now + RETRY_MAX_BACKOFF, &mut sent, true);
        assert_eq!(sent.len(), 3);
        assert_eq!(o.len(), 1);
    }

    #[test]
    fn a_duplicate_refusal_of_a_retransmission_confirms_the_part() {
        let mut o = outbox();
        let now = Instant::now();
        o.submit("+919000000001", "Hi", now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        // A duplicate refusal of a first copy (no TP-RD) is not confirmation.
        assert!(o.on_rp_answer(
            SubmitAnswer::Error {
                rp_mr: rp_mr(&sent[0].rp_data),
                cause: Some(41),
                tp_fcs: Some(TP_FCS_DUPLICATE_SM),
            },
            now
        ));
        assert_eq!(o.len(), 1);
        service(&mut o, now + RETRY_INITIAL_BACKOFF, &mut sent, true);
        assert!(o.on_rp_answer(
            SubmitAnswer::Error {
                rp_mr: rp_mr(&sent[1].rp_data),
                cause: Some(41),
                tp_fcs: Some(TP_FCS_DUPLICATE_SM),
            },
            now
        ));
        assert_eq!(o.len(), 0);
    }

    #[test]
    fn a_permanent_rp_cause_fails_the_message_without_a_retry() {
        let mut o = outbox();
        let now = Instant::now();
        let accepted = o.submit("+919000000001", &"x".repeat(200), now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert_eq!(sent.len(), 2);
        // Part 1 is confirmed, part 2 refused: SMS not subscribed.
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[0].rp_data)
            },
            now
        ));
        assert!(o.on_rp_answer(
            SubmitAnswer::Error {
                rp_mr: rp_mr(&sent[1].rp_data),
                cause: Some(50),
                tp_fcs: None,
            },
            now
        ));
        assert_eq!(o.len(), 0, "the message left memory at once");
        service(&mut o, now + RETRY_MAX_BACKOFF, &mut sent, true);
        assert_eq!(sent.len(), 2, "nothing was sent again");
        let events = o.take_events();
        let [OutboxEvent::Started { .. }, OutboxEvent::Progress { .. }, OutboxEvent::Finished(done)] =
            events.as_slice()
        else {
            panic!("expected the start, progress, then the outcome, got {events:?}");
        };
        assert_eq!(done.id, accepted.id);
        assert_eq!((done.parts_sent, done.parts_total), (1, 2));
        let error = done.error.as_deref().unwrap();
        assert!(error.contains("part 2/2"), "{error}");
        assert!(
            error.contains("RP-Cause 50, requested facility not subscribed"),
            "{error}"
        );
    }

    #[test]
    fn a_temporary_or_absent_rp_cause_is_retried() {
        for cause in [
            None,
            Some(28),
            Some(38),
            Some(41),
            Some(42),
            Some(47),
            Some(127),
        ] {
            let mut o = outbox();
            let now = Instant::now();
            o.submit("+919000000001", "Hi", now).unwrap();
            let mut sent = Vec::new();
            service(&mut o, now, &mut sent, true);
            assert!(o.on_rp_answer(
                SubmitAnswer::Error {
                    rp_mr: rp_mr(&sent[0].rp_data),
                    cause,
                    tp_fcs: None,
                },
                now
            ));
            assert_eq!(o.len(), 1, "{cause:?}");
            service(&mut o, now + RETRY_INITIAL_BACKOFF, &mut sent, true);
            assert_eq!(sent.len(), 2, "{cause:?} was not retried");
        }
    }

    #[test]
    fn a_permanent_rp_error_to_an_earlier_attempt_fails_a_waiting_part_only() {
        // The first copy timed out without an RP-ACK; its retry waits out the
        // backoff when the SC's refusal of that copy arrives.
        let mut o = outbox();
        let start = Instant::now();
        o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        let timed_out = start + SIP_ANSWER_TIMEOUT;
        service(&mut o, timed_out, &mut sent, true);
        assert!(o.on_rp_answer(
            SubmitAnswer::Error {
                rp_mr: rp_mr(&sent[0].rp_data),
                cause: Some(1),
                tp_fcs: None,
            },
            timed_out
        ));
        assert_eq!(o.len(), 0);
        service(&mut o, timed_out + RETRY_MAX_BACKOFF, &mut sent, true);
        assert_eq!(sent.len(), 1, "the waiting retry was not sent");

        // With a newer copy already in flight, that copy's answer decides.
        let mut o = outbox();
        o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        service(&mut o, timed_out, &mut sent, true);
        service(&mut o, timed_out + RETRY_INITIAL_BACKOFF, &mut sent, true);
        assert_eq!(sent.len(), 2);
        assert!(o.on_rp_answer(
            SubmitAnswer::Error {
                rp_mr: rp_mr(&sent[0].rp_data),
                cause: Some(1),
                tp_fcs: None,
            },
            timed_out + RETRY_INITIAL_BACKOFF
        ));
        assert_eq!(o.len(), 1);
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[1].rp_data)
            },
            timed_out + RETRY_INITIAL_BACKOFF
        ));
        assert_eq!(o.len(), 0);
        let events = o.take_events();
        assert!(
            matches!(events.last(), Some(OutboxEvent::Finished(done)) if done.error.is_none()),
            "{events:?}"
        );
    }

    #[test]
    fn a_part_that_never_gets_through_is_given_up_after_the_attempt_limit() {
        let mut o = outbox();
        let mut now = Instant::now();
        o.submit("+919000000001", "Hi", now).unwrap();
        let mut sent = Vec::new();
        for _ in 0..MAX_SUBMIT_ATTEMPTS {
            service(&mut o, now, &mut sent, false);
            now += RETRY_MAX_BACKOFF;
        }
        assert_eq!(o.len(), 0);
    }

    #[test]
    fn at_most_max_parts_in_flight_are_outstanding() {
        let mut o = outbox();
        let now = Instant::now();
        o.submit("+919000000001", &"y".repeat(153 * 6), now)
            .unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert_eq!(sent.len(), MAX_PARTS_IN_FLIGHT);
        let mrs: Vec<u8> = sent.iter().map(|s| rp_mr(&s.rp_data)).collect();
        let mut unique = mrs.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), mrs.len(), "RP-MRs in flight are distinct");
        assert!(o.on_rp_answer(SubmitAnswer::Ack { rp_mr: mrs[0] }, now));
        service(&mut o, now, &mut sent, true);
        assert_eq!(sent.len(), MAX_PARTS_IN_FLIGHT + 1);
    }

    #[test]
    fn a_replaced_registration_resends_only_what_the_network_never_answered() {
        let mut o = outbox();
        let now = Instant::now();
        o.submit("+919000000001", &"z".repeat(200), now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert_eq!(sent.len(), 2);
        // Part 1 was accepted; part 2's answer was due on the old connection.
        assert!(o.on_sip_response(&sent[0].call_id, 202, "Accepted", now));
        o.on_registration_replaced(now);
        service(&mut o, now, &mut sent, true);
        assert_eq!(sent.len(), 3, "only the unanswered part goes again");
        assert_eq!(tpdu(&sent[2].rp_data)[0] & 0x04, 0x04);
        assert_eq!(tpdu(&sent[2].rp_data)[1], tpdu(&sent[1].rp_data)[1]);
        // The accepted part's RP-ACK reaches the new binding and confirms it.
        for s in [&sent[0], &sent[2]] {
            assert!(o.on_rp_answer(
                SubmitAnswer::Ack {
                    rp_mr: rp_mr(&s.rp_data)
                },
                now
            ));
        }
        assert_eq!(o.len(), 0);
    }

    #[test]
    fn submissions_are_refused_without_an_smsc_or_beyond_capacity() {
        let now = Instant::now();
        let mut no_smsc = Outbox::new(RP_ACK_TIMEOUT, CAPACITY);
        assert!(no_smsc.submit("+919000000001", "Hi", now).is_err());

        let mut o = outbox();
        assert!(o.submit("not a number", "Hi", now).is_err());
        assert!(o.submit("+919000000001", "", now).is_err());
        for _ in 0..CAPACITY {
            o.submit("+919000000001", "Hi", now).unwrap();
        }
        let refused = o.submit("+919000000001", "Hi", now).unwrap_err();
        assert!(
            refused.starts_with("32 messages are already waiting"),
            "{refused}"
        );
    }

    #[test]
    fn a_configured_capacity_is_the_limit() {
        let now = Instant::now();
        let mut o = Outbox::new(RP_ACK_TIMEOUT, 2);
        o.set_smsc(Some(&PhoneNumber::parse("+919000000009").unwrap()));
        o.submit("+919000000001", "Hi", now).unwrap();
        o.submit("+919000000001", "Hi", now).unwrap();
        let refused = o.submit("+919000000001", "Hi", now).unwrap_err();
        assert!(
            refused.starts_with("2 messages are already waiting"),
            "{refused}"
        );
    }

    #[test]
    fn a_message_asking_for_reports_names_each_confirmed_part_by_its_tp_mr() {
        let mut o = outbox();
        o.set_status_reports(true);
        let now = Instant::now();
        let accepted = o.submit("+919000000001", &"x".repeat(200), now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        for s in &sent {
            assert_eq!(tpdu(&s.rp_data)[0] & 0x20, 0x20, "TP-SRR on every part");
        }
        let tp_mr_1 = tpdu(&sent[0].rp_data)[1];
        let tp_mr_2 = tpdu(&sent[1].rp_data)[1];
        assert_eq!(
            o.take_events(),
            vec![
                OutboxEvent::Started { id: accepted.id },
                OutboxEvent::PartSubmitted {
                    id: accepted.id,
                    part: 1,
                    tp_mr: tp_mr_1,
                },
                OutboxEvent::PartSubmitted {
                    id: accepted.id,
                    part: 2,
                    tp_mr: tp_mr_2,
                },
            ],
            "each part is named before any report on it can come"
        );
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[1].rp_data)
            },
            now
        ));
        assert_eq!(
            o.take_events(),
            vec![
                OutboxEvent::PartAccepted {
                    id: accepted.id,
                    part: 2,
                    tp_mr: tp_mr_2,
                },
                OutboxEvent::Progress {
                    id: accepted.id,
                    parts_sent: 1,
                },
            ]
        );

        // Switched off: the next message asks for nothing, the first still does.
        o.set_status_reports(false);
        let plain_id = o.submit("+919000000001", "Hi", now).unwrap().id;
        let mut more = Vec::new();
        service(&mut o, now, &mut more, true);
        assert_eq!(
            o.take_events(),
            vec![OutboxEvent::Started { id: plain_id }],
            "a part asking for no report is not recorded for one"
        );
        let plain = more
            .iter()
            .find(|s| tpdu(&s.rp_data)[0] & 0x20 == 0)
            .expect("the new message goes out without TP-SRR");
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&plain.rp_data)
            },
            now
        ));
        assert!(
            !o.take_events()
                .iter()
                .any(|e| matches!(e, OutboxEvent::PartAccepted { .. })),
            "a message sent without the request awaits no report"
        );
    }

    #[test]
    fn a_resent_part_is_recorded_for_its_report_once() {
        let mut o = outbox();
        o.set_status_reports(true);
        let start = Instant::now();
        let accepted = o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        let tp_mr = tpdu(&sent[0].rp_data)[1];
        assert_eq!(
            o.take_events(),
            vec![
                OutboxEvent::Started { id: accepted.id },
                OutboxEvent::PartSubmitted {
                    id: accepted.id,
                    part: 1,
                    tp_mr,
                },
            ]
        );
        // No answer: the part times out and goes out again after its backoff.
        let later = start + SIP_ANSWER_TIMEOUT + RETRY_MAX_BACKOFF;
        service(&mut o, start + SIP_ANSWER_TIMEOUT, &mut sent, true);
        service(&mut o, later, &mut sent, true);
        assert_eq!(sent.len(), 2, "resent once");
        assert_eq!(tpdu(&sent[1].rp_data)[1], tp_mr, "with the same TP-MR");
        assert!(o.take_events().is_empty(), "already recorded");
    }

    #[test]
    fn the_decoder_and_the_outbox_agree_on_rp_ack_shape() {
        // What the SC sends back: MTI 3 (RP-ACK, network→MS) and our RP-MR.
        let decoded = decode_vnd_3gpp_sms(&[0x03, 0x2A]).unwrap();
        assert_eq!(decoded, DecodedRp::Ack { rp_mr: 0x2A });
    }

    #[test]
    fn backoff_doubles_up_to_its_cap() {
        assert_eq!(backoff_after(1), RETRY_INITIAL_BACKOFF);
        assert_eq!(backoff_after(2), RETRY_INITIAL_BACKOFF * 2);
        assert_eq!(backoff_after(MAX_SUBMIT_ATTEMPTS), RETRY_MAX_BACKOFF);
    }

    #[test]
    fn each_confirmed_part_and_the_outcome_are_reported_once() {
        let mut o = outbox();
        let now = Instant::now();
        let accepted = o.submit("+919000000001", &"x".repeat(200), now).unwrap();
        assert!(o.take_events().is_empty(), "queueing is not progress");
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert_eq!(
            o.take_events(),
            vec![OutboxEvent::Started { id: accepted.id }],
            "started once, however many parts went out"
        );
        let first = SubmitAnswer::Ack {
            rp_mr: rp_mr(&sent[0].rp_data),
        };
        assert!(o.on_rp_answer(first, now));
        // A repeated RP-ACK for a part already confirmed matches nothing.
        assert!(!o.on_rp_answer(first, now));
        assert_eq!(
            o.take_events(),
            vec![OutboxEvent::Progress {
                id: accepted.id,
                parts_sent: 1
            }]
        );
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[1].rp_data)
            },
            now
        ));
        let events = o.take_events();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            OutboxEvent::Progress {
                id: accepted.id,
                parts_sent: 2
            }
        );
        let OutboxEvent::Finished(done) = &events[1] else {
            panic!("expected the outcome, got {events:?}");
        };
        assert_eq!(done.id, accepted.id);
        assert_eq!((done.parts_sent, done.parts_total), (2, 2));
        assert_eq!(done.error, None);
        assert_eq!(done.destination, "+919000000001");
        assert_eq!(done.text, "x".repeat(200));
        assert!(o.take_events().is_empty());
    }

    #[test]
    fn a_message_behind_a_full_window_starts_only_when_its_first_part_goes_out() {
        let mut o = outbox();
        let now = Instant::now();
        let long = o
            .submit("+919000000001", &"y".repeat(153 * MAX_PARTS_IN_FLIGHT), now)
            .unwrap();
        let next = o.submit("+919000000002", "Hi", now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert_eq!(sent.len(), MAX_PARTS_IN_FLIGHT);
        assert_eq!(
            o.take_events(),
            vec![OutboxEvent::Started { id: long.id }],
            "the second message waits its turn, still queued"
        );
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[0].rp_data)
            },
            now
        ));
        service(&mut o, now, &mut sent, true);
        assert_eq!(sent.len(), MAX_PARTS_IN_FLIGHT + 1);
        assert_eq!(
            o.take_events(),
            vec![
                OutboxEvent::Progress {
                    id: long.id,
                    parts_sent: 1
                },
                OutboxEvent::Started { id: next.id },
            ]
        );
    }

    #[test]
    fn a_late_rp_ack_to_an_earlier_attempt_is_reported_as_progress_and_outcome() {
        let mut o = outbox();
        let start = Instant::now();
        let accepted = o.submit("+919000000001", "Hi", start).unwrap();
        let mut sent = Vec::new();
        service(&mut o, start, &mut sent, true);
        assert_eq!(
            o.take_events(),
            vec![OutboxEvent::Started { id: accepted.id }]
        );
        // No SIP answer in time: a retry is scheduled, then the first
        // attempt's RP-ACK arrives during the backoff.
        let timed_out = start + SIP_ANSWER_TIMEOUT;
        service(&mut o, timed_out, &mut sent, true);
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent[0].rp_data)
            },
            timed_out
        ));
        let events = o.take_events();
        assert_eq!(
            events[0],
            OutboxEvent::Progress {
                id: accepted.id,
                parts_sent: 1
            }
        );
        let [_, OutboxEvent::Finished(done)] = events.as_slice() else {
            panic!("expected progress then the outcome, got {events:?}");
        };
        assert_eq!((done.parts_sent, done.parts_total), (1, 1));
        assert_eq!(done.error, None);
    }

    #[test]
    fn a_resent_part_is_counted_once_and_a_given_up_message_reports_its_progress() {
        let mut o = outbox();
        let mut now = Instant::now();
        let accepted = o.submit("+919000000001", &"x".repeat(200), now).unwrap();
        let mut sent = Vec::new();
        service(&mut o, now, &mut sent, true);
        assert_eq!(
            o.take_events(),
            vec![OutboxEvent::Started { id: accepted.id }]
        );
        // Part 1 is refused once, resent and then confirmed.
        assert!(o.on_rp_answer(
            SubmitAnswer::Error {
                rp_mr: rp_mr(&sent[0].rp_data),
                cause: Some(41),
                tp_fcs: None,
            },
            now
        ));
        now += RETRY_INITIAL_BACKOFF;
        service(&mut o, now, &mut sent, true);
        assert!(o.on_rp_answer(
            SubmitAnswer::Ack {
                rp_mr: rp_mr(&sent.last().unwrap().rp_data)
            },
            now
        ));
        assert_eq!(
            o.take_events(),
            vec![OutboxEvent::Progress {
                id: accepted.id,
                parts_sent: 1
            }]
        );
        // Part 2 never gets an answer, and runs out of attempts. Each attempt
        // takes two passes: one notices its timeout, the next resends it.
        for _ in 0..2 * MAX_SUBMIT_ATTEMPTS {
            now += RETRY_MAX_BACKOFF;
            service(&mut o, now, &mut sent, true);
        }
        assert_eq!(o.len(), 0);
        let events = o.take_events();
        let [OutboxEvent::Finished(done)] = events.as_slice() else {
            panic!("expected only the outcome, got {events:?}");
        };
        assert_eq!((done.parts_sent, done.parts_total), (1, 2));
        assert!(done
            .error
            .as_deref()
            .is_some_and(|e| e.contains("part 2/2")));
    }
}
