//! Delivery reports for the SMS this bridge sends (schema v8).
//!
//! With `[sms].request_status_reports` on, every part goes out with TP-SRR set
//! (TS 23.040 §9.2.3.5), and the service centre sends an SMS-STATUS-REPORT
//! (§9.2.2.3) once it has delivered the part or given up on it, and possibly
//! interim ones while it is still trying. A concatenated message is not one
//! short message to the network: each part has its own TP-MR and gets its own
//! reports, in any order, at any time.
//!
//! # What is stored
//!
//! The message's `sms_outbox` row is `delivery_status = 'pending'` from the
//! moment it is queued with the request, and `in_delivery` from the first
//! report on any of its parts, interim or final, even one that arrives while
//! its last parts are still being sent. `delivery_status` only records the
//! reports; it is independent of `send_status`, and which of the two the web
//! UI shows is decided when the outbox is read (`webui::queries`).
//!
//! Each part gets an `sms_outbox_parts` row with its TP-MR when it is first
//! sent ([`record_submitted_part`]), so a report that overtakes the part's
//! RP-ACK still finds it. The row's `accepted_at` is set when the service
//! centre is known to have taken the part: its RP-ACK
//! ([`record_accepted_part`]) or a report on it, whichever comes first. A
//! final report sets the row's outcome ([`record_report`]). Only a taken part
//! is waited for: one the service centre never took cannot be delivered and
//! no report for it will come, so its row holds nothing up and is deleted
//! with the others when the message settles. Until then a late report on it
//! is still matched.
//!
//! A message the service centre took no part of (every part given up without
//! an RP-ACK, or the agent stopped before any was taken) has nothing to report
//! on. When it is no longer being sent its `delivery_status` is cleared to
//! `NULL`, as for a message sent without the request (`forgo`), so it shows
//! its send outcome (`failed`, "Not sent") and no delivery notification is
//! posted after the send one.
//!
//! # When a message settles
//!
//! Once the message is no longer being sent, at least one part was taken, and
//! every taken part has its final report, with `n` of its `N` parts
//! (`parts_total`) delivered:
//!
//! - `n == N`: `delivered`;
//! - `n == 0`: `undelivered`;
//! - otherwise `partially_delivered`, shown as `n/N`.
//!
//! Each part waits [`[sms].status_report_timeout_sec`] for its final report,
//! counted from when the service centre took it and restarted by every interim
//! report on it (`waiting_since`). Once every part still without a final
//! report has run out its wait, the message settles with what arrived
//! ([`expire`]): `unknown` if no final report did, `partially_delivered`
//! (`n/N`) if some did. Either way the message's part rows are deleted when it
//! settles; only the outcome stays.
//!
//! The request is decided per message when it is queued. A report is matched
//! against the part rows whatever `request_status_reports` says now, so a
//! message sent with the request keeps getting its reports after the option is
//! switched off.
//!
//! # Matching a report to its part
//!
//! A report names its part by TP-MR, one octet the agent counts up per part,
//! and by the recipient (TP-RA). Only parts of the same line still awaiting a
//! report are considered, and the recipient is compared by its digits, since
//! the service centre may write it in international form where it was sent
//! in national form. Should two such parts still share both (the TP-MR wrapped
//! round within the timeout), the one the service centre took closest to the
//! report's TP-SCTS wins.
//!
//! Settling a message deletes its part rows, so a report on it that arrives
//! after it settled would fall to a newer message that reused the TP-MR for
//! the same recipient, and give it the older one's outcome (PR review,
//! 2026-11-29). Two rules keep it off, and such a report matches nothing and
//! is still acknowledged:
//!
//! - **A repeat.** The service centre sends a report again when our RP-ACK
//!   is late or lost, which one operator's `400` makes routine. Every final
//!   report recorded leaves a fingerprint (`sms_report_fingerprints`): the
//!   line, TP-MR, recipient as reported, and TP-SCTS. A repeat is identical in
//!   all four, while a report on the newer message carries the time the
//!   service centre took that one. A report that matches a fingerprint is a
//!   repeat, however much the line has sent since. TP-SCTS is the same in
//!   every report on one part, so only final reports leave one, and the
//!   delivery status is not part of it: an old interim report arriving late
//!   is a repeat too. Fingerprints are kept for
//!   `[sms].status_report_timeout_sec` ([`expire`]).
//! - **A first report long after the message settled** (by timeout, say).
//!   A part is not a candidate for a report whose TP-SCTS, when the service
//!   centre took the short message reported on, is more than
//!   [`REPORT_CLOCK_SLACK_SECS`] before the part was first sent (`sent_at`).
//!
//! A report without a readable TP-SCTS is judged by neither, and a part whose
//! first send is not known (`sent_at` `NULL`: its row was made by the RP-ACK,
//! or before schema v9) not by the second.
//!
//! # The Discord notification
//!
//! A settled outcome is queued for a Discord notification
//! (`delivery_notice_status = 'pending'`), posted to the `[sms]` webhook while
//! SMS is on and a webhook is set, whatever `request_status_reports` says now.
//! With SMS or the webhook off it is `skipped` in the same write that settles
//! it ([`Notice::Skip`]), so it is never shown as being posted:
//!
//! - An outcome the line's agent settles (a report, or the end of sending) is
//!   claimed for [`NOTICE_LEASE_SECS`] in the same write ([`Notice::Claim`]),
//!   handed to Agent B, which posts it at once like the send outcome, and
//!   recorded ([`record_notice`]).
//! - The supervisor ([`due_notices`], [`claim_notice`]) posts what settles by
//!   timeout or when the bridge restarted, and picks up what Agent B could not
//!   post: a claim that ran out (the hand-over or Agent B failed) or a failed
//!   post, retried as late.
//!
//! Both sides claim before posting, so a notification is posted once.

use crate::error::BridgeResult;
use crate::store::sms_outbox::{SendStatus, UNFINISHED};
use crate::store::Transport;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// How much earlier than a part's first send a report's TP-SCTS may be and
/// still be about that part: the service centre's clock and ours differ.
/// Live, TP-SCTS was within seconds of our clock (2026-11-29); two hours also
/// covers a service centre an hour out, as a daylight-saving slip leaves it,
/// so a real report is never turned away. A report this much older than the
/// part is on an older message that used the same TP-MR (module docs). It
/// guards against a first report that comes long after its message settled;
/// a repeat is recognised by its fingerprint whatever the time between, since
/// a busy line can wrap its TP-MR within two hours.
pub const REPORT_CLOCK_SLACK_SECS: i64 = 2 * 3600;

/// How long a claimed notification is left to its claimant before the
/// supervisor may post it: the received-SMS first-attempt lease.
pub const NOTICE_LEASE_SECS: i64 = crate::store::sms::FIRST_ATTEMPT_LEASE_SECS;

/// What the write that settles a message does with its Discord notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// Queue it, claimed for [`NOTICE_LEASE_SECS`] by the caller, which hands
    /// it to Agent B.
    Claim,
    /// Queue it for the supervisor's pass to post.
    Queue,
    /// No webhook will take it (SMS or the webhook off): `skipped` at once.
    Skip,
}

impl Notice {
    /// [`Notice::Queue`] when a webhook will take it, else [`Notice::Skip`].
    pub fn queue_if(notify: bool) -> Self {
        if notify {
            Notice::Queue
        } else {
            Notice::Skip
        }
    }
}

/// `delivery_status` values of a message still awaiting reports.
const AWAITING: &str = "('pending','in_delivery')";

/// Where a message stands with its delivery reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    /// No report on it yet.
    Pending,
    /// Some report on it arrived; the others are still awaited.
    InDelivery,
    /// Every part was reported delivered.
    Delivered,
    /// Some parts were reported delivered, the others not, or not in time.
    PartiallyDelivered,
    /// No part was delivered: every report was a failure, or the service
    /// centre took no part.
    Undelivered,
    /// No final report came in time.
    Unknown,
}

impl DeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryStatus::Pending => "pending",
            DeliveryStatus::InDelivery => "in_delivery",
            DeliveryStatus::Delivered => "delivered",
            DeliveryStatus::PartiallyDelivered => "partially_delivered",
            DeliveryStatus::Undelivered => "undelivered",
            DeliveryStatus::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [
            DeliveryStatus::Pending,
            DeliveryStatus::InDelivery,
            DeliveryStatus::Delivered,
            DeliveryStatus::PartiallyDelivered,
            DeliveryStatus::Undelivered,
            DeliveryStatus::Unknown,
        ]
        .into_iter()
        .find(|d| d.as_str() == s)
    }
}

/// What a report's TP-Status (TS 23.040 §9.2.3.15) says about its part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportedOutcome {
    /// `0x00`–`0x1F`: the transaction completed — received by the recipient,
    /// forwarded without confirmation, or replaced by the service centre.
    Delivered,
    /// `0x40`–`0x7F`: a permanent error, or a temporary one the service centre
    /// stopped trying after.
    Undelivered,
    /// `0x20`–`0x3F`: a temporary error the service centre is still trying to
    /// get past, so a final report is still to come. Also the reserved values
    /// from `0x80`, which say nothing final either.
    NotFinal,
}

impl ReportedOutcome {
    pub fn from_tp_status(tp_status: u8) -> Self {
        match tp_status {
            0x00..=0x1F => ReportedOutcome::Delivered,
            0x40..=0x7F => ReportedOutcome::Undelivered,
            _ => ReportedOutcome::NotFinal,
        }
    }
}

/// The RP-ACK a line owes the network for a delivery report it received
/// (TS 24.341 §5.3.2.4): what the agent needs to send it. The store writer
/// hands it back only once the report is recorded
/// (`StoreCommand::RecordStatusReport`), so the network is never told a report
/// was taken that the store then lost; without it, the service centre sends
/// the report again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportAck {
    /// The report's RP-MR, which the RP-ACK quotes.
    pub rp_mr: u8,
    /// The IP-SM-GW to address it to: the report `MESSAGE`'s
    /// `P-Asserted-Identity`, else its `From`.
    pub ipsmgw: String,
    /// The report `MESSAGE`'s `Call-ID`, for the RP-ACK's `In-Reply-To`.
    pub in_reply_to: Option<String>,
}

/// One SMS-STATUS-REPORT as the line's agent received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    pub module_id: String,
    pub transport: Transport,
    pub tp_mr: u8,
    /// TP-RA as decoded: `+<digits>` when international.
    pub recipient: String,
    pub tp_status: u8,
    /// TP-SCTS (when the service centre took the part), Unix seconds; `None`
    /// when it does not parse.
    pub sc_timestamp: Option<i64>,
}

/// A message's settled delivery outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settled {
    pub status: DeliveryStatus,
    pub parts_delivered: u32,
    pub parts_total: u32,
}

/// What [`record_report`] did with a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportMatch {
    /// The final report on part `part` (1-based) of message `id`; `settled` is
    /// the message's outcome when this was the report it waited for.
    Final {
        id: i64,
        part: u32,
        outcome: ReportedOutcome,
        settled: Option<Settled>,
    },
    /// An interim report on that part: the service centre is still trying,
    /// and the part's wait starts again.
    NotFinal { id: i64, part: u32 },
    /// No part of this line awaits a report with this TP-MR and recipient: a
    /// message sent without the request, one already settled, or a repeat of
    /// a report already recorded, even once a newer part to the same
    /// recipient has reused the TP-MR (module docs).
    NoMatch,
}

/// Runs `f` in a `BEGIN IMMEDIATE` transaction, so the read and the writes
/// it decides on see no other writer in between.
fn immediate<T>(conn: &Connection, f: impl FnOnce() -> BridgeResult<T>) -> BridgeResult<T> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = f().and_then(|v| {
        conn.execute_batch("COMMIT")?;
        Ok(v)
    });
    if result.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    result
}

/// Records that part `part` (1-based) of message `id` was sent for the first
/// time with TP-MR `tp_mr` at `now` (`sent_at`), so a report on it can be
/// matched even before the service centre's RP-ACK, and a report from before
/// it is not. It is not yet known to be taken (`accepted_at` is `NULL`), so
/// nothing waits for its report yet. Does nothing for a message not awaiting
/// reports, or for a part already recorded.
pub fn record_submitted_part(
    conn: &Connection,
    id: i64,
    part: u32,
    tp_mr: u8,
    now: i64,
) -> BridgeResult<()> {
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO sms_outbox_parts (outbox_id, part, tp_mr, accepted_at, waiting_since, sent_at) \
             SELECT ?1, ?2, ?3, NULL, ?4, ?4 \
             WHERE EXISTS (SELECT 1 FROM sms_outbox WHERE id = ?1 AND delivery_status IN {AWAITING})"
        ),
        rusqlite::params![id, part, tp_mr, now],
    )?;
    Ok(())
}

/// Records that the service centre took part `part` (1-based) of message `id`
/// (its RP-ACK); its wait for a final report starts now. Keeps what is
/// already known: a part confirmed twice, or one a report already showed
/// taken, keeps its `accepted_at` and wait. A part with no row from its
/// submission gets one, with no `sent_at`: its first send is not known. Does
/// nothing for a message not awaiting reports.
pub fn record_accepted_part(
    conn: &Connection,
    id: i64,
    part: u32,
    tp_mr: u8,
    accepted_at: i64,
) -> BridgeResult<()> {
    conn.execute(
        &format!(
            "INSERT INTO sms_outbox_parts (outbox_id, part, tp_mr, accepted_at, waiting_since) \
             SELECT ?1, ?2, ?3, ?4, ?4 \
             WHERE EXISTS (SELECT 1 FROM sms_outbox WHERE id = ?1 AND delivery_status IN {AWAITING}) \
             ON CONFLICT (outbox_id, part) DO UPDATE \
                 SET accepted_at = excluded.accepted_at, waiting_since = excluded.waiting_since \
                 WHERE accepted_at IS NULL"
        ),
        rusqlite::params![id, part, tp_mr, accepted_at],
    )?;
    Ok(())
}

/// Whether a report's recipient is the number a message was sent to. Compared
/// by digits with leading zeros dropped, and a number of 7 digits or more
/// also matches the end of a longer one: the service centre may report
/// `+919000000001` for a message sent to `09000000001`.
fn same_number(sent_to: &str, reported: &str) -> bool {
    fn digits(s: &str) -> String {
        let d: String = s.chars().filter(char::is_ascii_digit).collect();
        d.trim_start_matches('0').to_string()
    }
    let (a, b) = (digits(sent_to), digits(reported));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    short == long || (short.len() >= 7 && long.ends_with(&short))
}

/// Records one report: the message is `in_delivery` from its first report;
/// an interim report restarts its part's wait; a final one records the part's
/// outcome, leaves its fingerprint, and settles the message when it was the
/// last one awaited. A repeat of a final report already recorded matches
/// nothing. `now` is Unix seconds.
pub fn record_report(
    conn: &Connection,
    report: &StatusReport,
    now: i64,
    notice: Notice,
) -> BridgeResult<ReportMatch> {
    immediate(conn, || {
        if is_repeat(conn, report)? {
            tracing::info!(
                tp_mr = report.tp_mr,
                "a repeat of a delivery report already recorded; not matched again"
            );
            return Ok(ReportMatch::NoMatch);
        }
        // A part not yet known to be taken is compared by when it was sent.
        let candidates: Vec<(i64, u32, i64, String, Option<i64>)> = conn
            .prepare(&format!(
                "SELECT p.outbox_id, p.part, COALESCE(p.accepted_at, p.waiting_since), o.destination, \
                        p.sent_at \
                 FROM sms_outbox_parts p JOIN sms_outbox o ON o.id = p.outbox_id \
                 WHERE o.module_id = ?1 AND o.transport = ?2 AND o.delivery_status IN {AWAITING} \
                   AND p.tp_mr = ?3 AND p.status = 'pending'"
            ))?
            .query_map(
                rusqlite::params![report.module_id, report.transport.as_str(), report.tp_mr],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?
            .collect::<Result<_, _>>()?;
        let best = candidates
            .into_iter()
            .filter(|(_, _, _, destination, _)| same_number(destination, &report.recipient))
            .filter(|&(id, part, _, _, sent_at)| {
                let older = report
                    .sc_timestamp
                    .zip(sent_at)
                    .is_some_and(|(sc, sent)| sc < sent - REPORT_CLOCK_SLACK_SECS);
                if older {
                    tracing::info!(
                        sms_id = id,
                        part,
                        tp_mr = report.tp_mr,
                        "a delivery report from before this part was sent is not about it: \
                         an older message used the same TP-MR"
                    );
                }
                !older
            })
            .min_by_key(|&(id, _, taken_at, _, _)| {
                let distance = report
                    .sc_timestamp
                    .map_or(0, |sc| (taken_at - sc).unsigned_abs());
                // Equally close (or no TP-SCTS): the latest part.
                (distance, std::cmp::Reverse((taken_at, id)))
            });
        let Some((id, part, _, _, _)) = best else {
            return Ok(ReportMatch::NoMatch);
        };
        conn.execute(
            "UPDATE sms_outbox SET delivery_status = 'in_delivery' \
             WHERE id = ?1 AND delivery_status = 'pending'",
            [id],
        )?;
        // A report on a part shows the service centre took it, even before
        // its RP-ACK arrives.
        let outcome = ReportedOutcome::from_tp_status(report.tp_status);
        let status = match outcome {
            ReportedOutcome::NotFinal => {
                conn.execute(
                    "UPDATE sms_outbox_parts SET tp_status = ?1, waiting_since = ?2, \
                        accepted_at = COALESCE(accepted_at, ?2) \
                     WHERE outbox_id = ?3 AND part = ?4",
                    rusqlite::params![report.tp_status, now, id, part],
                )?;
                return Ok(ReportMatch::NotFinal { id, part });
            }
            ReportedOutcome::Delivered => "delivered",
            ReportedOutcome::Undelivered => "undelivered",
        };
        conn.execute(
            "UPDATE sms_outbox_parts SET status = ?1, tp_status = ?2, reported_at = ?3, \
                accepted_at = COALESCE(accepted_at, ?3) \
             WHERE outbox_id = ?4 AND part = ?5 AND status = 'pending'",
            rusqlite::params![status, report.tp_status, now, id, part],
        )?;
        record_fingerprint(conn, report, now)?;
        let settled = settle(conn, id, now, notice)?;
        Ok(ReportMatch::Final {
            id,
            part,
            outcome,
            settled,
        })
    })
}

/// Whether `report` repeats a final report already recorded: the same line,
/// TP-MR, recipient as reported and TP-SCTS (module docs). A report without a
/// readable TP-SCTS cannot be told from another, and is not a repeat.
fn is_repeat(conn: &Connection, report: &StatusReport) -> BridgeResult<bool> {
    let Some(sc_timestamp) = report.sc_timestamp else {
        return Ok(false);
    };
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sms_report_fingerprints \
                        WHERE module_id = ?1 AND transport = ?2 AND tp_mr = ?3 \
                          AND recipient = ?4 AND sc_timestamp = ?5)",
        rusqlite::params![
            report.module_id,
            report.transport.as_str(),
            report.tp_mr,
            report.recipient,
            sc_timestamp
        ],
        |r| r.get(0),
    )?)
}

/// Leaves the fingerprint of a final report just recorded, so a repeat of it
/// is known ([`is_repeat`]). Nothing for a report without a readable TP-SCTS.
fn record_fingerprint(conn: &Connection, report: &StatusReport, now: i64) -> BridgeResult<()> {
    let Some(sc_timestamp) = report.sc_timestamp else {
        return Ok(());
    };
    conn.execute(
        "INSERT OR IGNORE INTO sms_report_fingerprints \
             (module_id, transport, tp_mr, recipient, sc_timestamp, recorded_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![
            report.module_id,
            report.transport.as_str(),
            report.tp_mr,
            report.recipient,
            sc_timestamp,
            now
        ],
    )?;
    Ok(())
}

/// Settles message `id` if it awaits reports, is no longer being sent, and
/// every part the service centre took has its final report (see the module
/// docs). Returns the outcome when it settled. A message still being sent
/// never settles: a part not yet taken may still be delivered. A message the
/// service centre took no part of gets no outcome: its delivery is no longer
/// tracked (`forgo`), and `None` is returned. Called when a
/// report arrives and when the message finishes sending; runs inside the
/// caller's transaction, if any. `notice` says what becomes of the Discord
/// notification of an outcome settled here.
pub fn settle(
    conn: &Connection,
    id: i64,
    now: i64,
    notice: Notice,
) -> BridgeResult<Option<Settled>> {
    let row: Option<(String, Option<String>, u32)> = conn
        .query_row(
            "SELECT send_status, delivery_status, parts_total FROM sms_outbox WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((send_status, Some(delivery), parts_total)) = row else {
        return Ok(None);
    };
    let awaiting = matches!(
        DeliveryStatus::parse(&delivery),
        Some(DeliveryStatus::Pending | DeliveryStatus::InDelivery)
    );
    let unfinished = matches!(
        SendStatus::parse(&send_status),
        Some(SendStatus::Queued | SendStatus::Sending)
    );
    if !awaiting || unfinished {
        return Ok(None);
    }
    let (awaited, _, delivered) = part_counts(conn, id)?;
    if awaited > 0 {
        return Ok(None);
    }
    if !any_part_taken(conn, id)? {
        forgo(conn, id)?;
        return Ok(None);
    }
    let status = if delivered >= parts_total {
        DeliveryStatus::Delivered
    } else if delivered == 0 {
        DeliveryStatus::Undelivered
    } else {
        DeliveryStatus::PartiallyDelivered
    };
    conclude(conn, id, status, delivered, parts_total, now, notice)
}

/// `(taken parts still awaiting a final report, parts with one, parts
/// reported delivered)` of message `id`.
fn part_counts(conn: &Connection, id: i64) -> BridgeResult<(u32, u32, u32)> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(status = 'pending' AND accepted_at IS NOT NULL), 0), \
                COALESCE(SUM(status != 'pending'), 0), \
                COALESCE(SUM(status = 'delivered'), 0) \
         FROM sms_outbox_parts WHERE outbox_id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}

/// Whether the service centre took any part of message `id`: its RP-ACK or a
/// report on it. A part with a final report was taken, so `false` also means
/// no report came.
fn any_part_taken(conn: &Connection, id: i64) -> BridgeResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sms_outbox_parts \
                        WHERE outbox_id = ?1 AND accepted_at IS NOT NULL)",
        [id],
        |r| r.get(0),
    )?)
}

/// Stops tracking the delivery of message `id`, which the service centre took
/// no part of: `delivery_status` goes back to `NULL` (nothing to report on),
/// no outcome and no notification are written, and its part rows are deleted.
/// A late report on one of its parts then matches nothing, as after settling.
fn forgo(conn: &Connection, id: i64) -> BridgeResult<()> {
    conn.execute(
        &format!(
            "UPDATE sms_outbox SET delivery_status = NULL \
             WHERE id = ?1 AND delivery_status IN {AWAITING}"
        ),
        [id],
    )?;
    conn.execute("DELETE FROM sms_outbox_parts WHERE outbox_id = ?1", [id])?;
    Ok(())
}

/// Writes a message's outcome, queues its Discord notification (claimed for
/// the caller, or `skipped`, as `notice` says), and deletes its part rows.
fn conclude(
    conn: &Connection,
    id: i64,
    status: DeliveryStatus,
    parts_delivered: u32,
    parts_total: u32,
    now: i64,
    notice: Notice,
) -> BridgeResult<Option<Settled>> {
    let notice_status = if notice == Notice::Skip {
        "skipped"
    } else {
        "pending"
    };
    let changed = conn.execute(
        &format!(
            "UPDATE sms_outbox SET delivery_status = ?1, parts_delivered = ?2, \
                delivery_settled_at = ?3, delivery_notice_status = ?8, \
                delivery_notice_claimed_until = CASE WHEN ?6 THEN ?4 + ?7 END \
             WHERE id = ?5 AND delivery_status IN {AWAITING}"
        ),
        rusqlite::params![
            status.as_str(),
            parts_delivered,
            iso(now),
            now,
            id,
            notice == Notice::Claim,
            NOTICE_LEASE_SECS,
            notice_status,
        ],
    )?;
    conn.execute("DELETE FROM sms_outbox_parts WHERE outbox_id = ?1", [id])?;
    Ok((changed == 1).then_some(Settled {
        status,
        parts_delivered,
        parts_total,
    }))
}

/// Unix seconds as an RFC 3339 timestamp, as the other stored times are.
fn iso(secs: i64) -> String {
    jiff::Timestamp::from_second(secs)
        .unwrap_or_else(|_| jiff::Timestamp::now())
        .to_string()
}

/// The periodic pass, on every line: settles each message whose reports are
/// all in (one the bridge failed at its start, say), settles each message
/// whose parts have all run out their `timeout_secs` wait with what arrived,
/// deletes part rows left without a message awaiting reports, and forgets
/// report fingerprints recorded more than `timeout_secs` ago. Returns
/// the messages it settled. Their notifications are queued for the pass to
/// post when `notify` (a webhook will take them), else `skipped`.
pub fn expire(
    conn: &Connection,
    now: i64,
    timeout_secs: u64,
    notify: bool,
) -> BridgeResult<Vec<(i64, Settled)>> {
    let notice = Notice::queue_if(notify);
    let mut settled = Vec::new();
    let ready: Vec<i64> = conn
        .prepare(&format!(
            "SELECT id FROM sms_outbox \
             WHERE delivery_status IN {AWAITING} AND send_status NOT IN {UNFINISHED} ORDER BY id"
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for id in ready {
        if let Some(s) = immediate(conn, || settle(conn, id, now, notice))? {
            settled.push((id, s));
        }
    }

    // Overdue: no part still within its wait. A message still being sent is
    // overdue only once its own wait, from when it was queued, is over too:
    // a part not yet taken may yet be.
    let cutoff = now.saturating_sub(i64::try_from(timeout_secs).unwrap_or(i64::MAX));
    let overdue_sql = format!(
        "SELECT o.id FROM sms_outbox o \
         WHERE o.delivery_status IN {AWAITING} \
           AND (o.send_status NOT IN {UNFINISHED} OR COALESCE(unixepoch(o.created_at), 0) <= ?1) \
           AND NOT EXISTS (SELECT 1 FROM sms_outbox_parts p \
                           WHERE p.outbox_id = o.id AND p.status = 'pending' \
                             AND p.accepted_at IS NOT NULL AND p.waiting_since > ?1)"
    );
    let overdue: Vec<i64> = conn
        .prepare(&overdue_sql)?
        .query_map([cutoff], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for id in overdue {
        let outcome = immediate(conn, || {
            // Re-checked under the lock: a report may have just restarted a wait.
            let still_overdue = conn
                .query_row(
                    &format!("{overdue_sql} AND o.id = ?2"),
                    rusqlite::params![cutoff, id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !still_overdue {
                return Ok(None);
            }
            let parts_total: u32 = conn.query_row(
                "SELECT parts_total FROM sms_outbox WHERE id = ?1",
                [id],
                |r| r.get(0),
            )?;
            let (_, reported, delivered) = part_counts(conn, id)?;
            let status = if reported == 0 {
                DeliveryStatus::Unknown
            } else {
                DeliveryStatus::PartiallyDelivered
            };
            conclude(conn, id, status, delivered, parts_total, now, notice)
        })?;
        if let Some(s) = outcome {
            settled.push((id, s));
        }
    }

    conn.execute(
        &format!(
            "DELETE FROM sms_outbox_parts WHERE outbox_id NOT IN \
                 (SELECT id FROM sms_outbox WHERE delivery_status IN {AWAITING})"
        ),
        [],
    )?;
    conn.execute(
        "DELETE FROM sms_report_fingerprints WHERE recorded_at <= ?1",
        [cutoff],
    )?;
    Ok(settled)
}

/// A settled outcome whose Discord notification is due. Carried whole from
/// the line's agent to Agent B (`ControlMessage::SmsDeliveryReport`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryNotice {
    pub id: i64,
    pub module_id: String,
    pub destination: String,
    pub body: String,
    /// When the message was queued (RFC 3339).
    pub created_at: String,
    /// When its delivery settled (RFC 3339).
    pub settled_at: String,
    pub status: DeliveryStatus,
    pub parts_delivered: u32,
    pub parts_total: u32,
    /// Earlier attempts to post it: a retried post is marked late.
    pub attempts: u32,
    /// The sending line's own number from registration, when known: the
    /// `Phone` field when `msisdn` is not configured for the line.
    #[serde(default)]
    pub line_phone: Option<String>,
}

const NOTICE_COLUMNS: &str = "id, module_id, destination, body, created_at, \
     COALESCE(delivery_settled_at, ''), delivery_status, parts_delivered, parts_total, \
     delivery_notice_attempts, line_phone";

fn notice_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DeliveryNotice> {
    let status: String = r.get(6)?;
    Ok(DeliveryNotice {
        id: r.get(0)?,
        module_id: r.get(1)?,
        destination: r.get(2)?,
        body: r.get(3)?,
        created_at: r.get(4)?,
        settled_at: r.get(5)?,
        status: DeliveryStatus::parse(&status).unwrap_or(DeliveryStatus::Unknown),
        parts_delivered: r.get(7)?,
        parts_total: r.get(8)?,
        attempts: r.get(9)?,
        line_phone: r.get(10)?,
    })
}

/// Message `id`'s notification, as posted.
pub fn notice(conn: &Connection, id: i64) -> BridgeResult<Option<DeliveryNotice>> {
    Ok(conn
        .query_row(
            &format!("SELECT {NOTICE_COLUMNS} FROM sms_outbox WHERE id = ?1"),
            [id],
            notice_row,
        )
        .optional()?)
}

/// Oldest first, up to `limit`, unclaimed: the notifications never attempted,
/// and, when `retry` is on, those whose last attempt failed at least
/// `retry_interval` seconds ago. Only a list: [`claim_notice`] decides.
pub fn due_notices(
    conn: &Connection,
    now: i64,
    retry: bool,
    retry_interval: u64,
    limit: usize,
) -> BridgeResult<Vec<DeliveryNotice>> {
    let retry_before = now.saturating_sub(i64::try_from(retry_interval).unwrap_or(i64::MAX));
    let mut stmt = conn.prepare(&format!(
        "SELECT {NOTICE_COLUMNS} FROM sms_outbox \
         WHERE (delivery_notice_status = 'pending' \
                OR (?1 AND delivery_notice_status = 'failed' \
                    AND COALESCE(delivery_notice_last_attempt, 0) <= ?2)) \
           AND COALESCE(delivery_notice_claimed_until, 0) <= ?3 \
         ORDER BY id LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                retry,
                retry_before,
                now,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            notice_row,
        )?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Claims message `id`'s notification for [`NOTICE_LEASE_SECS`] if it is
/// still to be posted and nobody holds it. `true` when this call claimed it.
pub fn claim_notice(conn: &Connection, id: i64, now: i64) -> BridgeResult<bool> {
    Ok(conn.execute(
        "UPDATE sms_outbox SET delivery_notice_claimed_until = ?1 \
         WHERE id = ?2 AND delivery_notice_status IN ('pending','failed') \
           AND COALESCE(delivery_notice_claimed_until, 0) <= ?3",
        rusqlite::params![now + NOTICE_LEASE_SECS, id, now],
    )? == 1)
}

/// Records one attempt to post a notification, and releases its claim:
/// `posted` when it was posted, else it failed.
pub fn record_notice(conn: &Connection, id: i64, posted: bool, now: i64) -> BridgeResult<()> {
    conn.execute(
        "UPDATE sms_outbox SET \
            delivery_notice_status = CASE WHEN ?1 THEN 'sent' ELSE 'failed' END, \
            delivery_notice_attempts = delivery_notice_attempts + 1, \
            delivery_notice_last_attempt = ?2, \
            delivery_notice_claimed_until = NULL \
         WHERE id = ?3 AND delivery_notice_status IN ('pending','failed')",
        rusqlite::params![posted, now, id],
    )?;
    Ok(())
}

/// Marks every notification not yet posted `skipped`: nothing will post them
/// (no webhook, SMS or delivery reports switched off). Returns how many.
pub fn skip_notices(conn: &Connection) -> BridgeResult<usize> {
    Ok(conn.execute(
        "UPDATE sms_outbox SET delivery_notice_status = 'skipped' \
         WHERE delivery_notice_status IN ('pending','failed')",
        [],
    )?)
}

/// Gives up on notifications still not posted `max_age` seconds after their
/// message settled: `abandoned`. Returns how many. The supervisor's pass
/// calls it only while `[sms].retry_enabled` (`sms::delivery::pass`).
pub fn abandon_notices(conn: &Connection, now: i64, max_age: u64) -> BridgeResult<usize> {
    let before = now.saturating_sub(i64::try_from(max_age).unwrap_or(i64::MAX));
    Ok(conn.execute(
        "UPDATE sms_outbox SET delivery_notice_status = 'abandoned' \
         WHERE delivery_notice_status IN ('pending','failed') \
           AND COALESCE(unixepoch(delivery_settled_at), 0) <= ?1",
        [before],
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::schema::init_schema;
    use crate::store::sms_outbox::{self, Completion, Forwarding, NewOutboxSms, SendStatus};

    const LINE: &str = "line-a";
    const TO: &str = "+919000000001";
    const T0: i64 = 1_800_000_000;
    const WEEK: u64 = 7 * 86_400;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn
    }

    fn queue(conn: &Connection, parts: u32, status_reports: bool) -> i64 {
        sms_outbox::insert(
            conn,
            &NewOutboxSms {
                module_id: LINE.into(),
                destination: TO.into(),
                body: "Hello".into(),
                created_at: "2027-01-15T08:00:00Z".into(), // T0
                transport: Transport::Volte,
                parts_total: parts,
                forwarding: Forwarding::default(),
                status_reports,
                line_phone: None,
            },
        )
        .unwrap()
    }

    fn finish(conn: &Connection, id: i64, status: SendStatus, parts_sent: u32) {
        sms_outbox::finish(
            conn,
            &Completion {
                id,
                status,
                parts_sent,
                error: (status == SendStatus::Failed).then(|| "refused".into()),
                completed_at: "2026-11-22T10:01:00Z".into(),
                forwarding: Forwarding::default(),
            },
            T0 + 60,
        )
        .unwrap();
        // As the agent's store writer does after it.
        settle(conn, id, T0 + 60, Notice::Claim).unwrap();
    }

    fn report(tp_mr: u8, tp_status: u8) -> StatusReport {
        StatusReport {
            module_id: LINE.into(),
            transport: Transport::Volte,
            tp_mr,
            recipient: TO.into(),
            tp_status,
            sc_timestamp: Some(T0 + 1),
        }
    }

    fn outcome(conn: &Connection, id: i64) -> (Option<String>, u32) {
        conn.query_row(
            "SELECT delivery_status, parts_delivered FROM sms_outbox WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    fn fingerprints(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM sms_report_fingerprints", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    fn part_rows(conn: &Connection, id: i64) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM sms_outbox_parts WHERE outbox_id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// A three-part message sent, with each part taken under TP-MR 10, 11, 12.
    fn sent_three_parts(conn: &Connection) -> i64 {
        let id = queue(conn, 3, true);
        for (part, tp_mr) in [(1, 10), (2, 11), (3, 12)] {
            record_accepted_part(conn, id, part, tp_mr, T0 + 1).unwrap();
        }
        finish(conn, id, SendStatus::Sent, 3);
        id
    }

    #[test]
    fn a_message_queued_without_the_request_awaits_no_report() {
        let conn = db();
        let id = queue(&conn, 1, false);
        record_accepted_part(&conn, id, 1, 10, T0).unwrap();
        assert_eq!(part_rows(&conn, id), 0);
        finish(&conn, id, SendStatus::Sent, 1);
        assert_eq!(
            record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap(),
            ReportMatch::NoMatch
        );
        assert_eq!(outcome(&conn, id), (None, 0));
    }

    fn accepted_at(conn: &Connection, id: i64, part: u32) -> Option<i64> {
        conn.query_row(
            "SELECT accepted_at FROM sms_outbox_parts WHERE outbox_id = ?1 AND part = ?2",
            rusqlite::params![id, part],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn a_report_that_overtakes_the_rp_ack_is_matched_to_the_submitted_part() {
        let conn = db();
        let id = queue(&conn, 1, true);
        record_submitted_part(&conn, id, 1, 10, T0).unwrap();
        assert_eq!(accepted_at(&conn, id, 1), None, "not known to be taken yet");
        assert!(matches!(
            record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap(),
            ReportMatch::Final {
                part: 1,
                outcome: ReportedOutcome::Delivered,
                settled: None,
                ..
            }
        ));
        assert_eq!(
            accepted_at(&conn, id, 1),
            Some(T0 + 5),
            "the report shows it taken"
        );
        record_accepted_part(&conn, id, 1, 10, T0 + 8).unwrap();
        assert_eq!(
            accepted_at(&conn, id, 1),
            Some(T0 + 5),
            "the late RP-ACK changes nothing"
        );
        finish(&conn, id, SendStatus::Sent, 1);
        assert_eq!(outcome(&conn, id), (Some("delivered".into()), 1));
        assert_eq!(part_rows(&conn, id), 0);
    }

    #[test]
    fn the_rp_ack_starts_the_wait_of_a_submitted_part() {
        let conn = db();
        let id = queue(&conn, 1, true);
        record_submitted_part(&conn, id, 1, 10, T0).unwrap();
        record_submitted_part(&conn, id, 1, 10, T0 + 3).unwrap();
        record_accepted_part(&conn, id, 1, 10, T0 + 50).unwrap();
        let (accepted, waiting): (Option<i64>, i64) = conn
            .query_row(
                "SELECT accepted_at, waiting_since FROM sms_outbox_parts WHERE outbox_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((accepted, waiting), (Some(T0 + 50), T0 + 50));
        finish(&conn, id, SendStatus::Sent, 1);
        assert_eq!(
            outcome(&conn, id),
            (Some("pending".into()), 0),
            "awaits its report"
        );
    }

    #[test]
    fn a_part_never_taken_holds_nothing_up_but_still_takes_a_late_report() {
        let conn = db();
        let id = queue(&conn, 3, true);
        for (part, tp_mr) in [(1, 10), (2, 11), (3, 12)] {
            record_submitted_part(&conn, id, part, tp_mr, T0).unwrap();
        }
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        record_accepted_part(&conn, id, 2, 11, T0 + 1).unwrap();
        // Part 3 got no RP-ACK and was given up.
        finish(&conn, id, SendStatus::Failed, 2);
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        assert_eq!(
            outcome(&conn, id),
            (Some("in_delivery".into()), 0),
            "part 2 is awaited"
        );
        // The service centre had part 3 after all.
        record_report(&conn, &report(12, 0x00), T0 + 6, Notice::Claim).unwrap();
        record_report(&conn, &report(11, 0x00), T0 + 7, Notice::Claim).unwrap();
        assert_eq!(outcome(&conn, id), (Some("delivered".into()), 3));
        assert_eq!(part_rows(&conn, id), 0);
    }

    #[test]
    fn a_message_whose_parts_were_never_taken_settles_when_sending_ends() {
        let conn = db();
        let id = queue(&conn, 2, true);
        record_submitted_part(&conn, id, 1, 10, T0).unwrap();
        record_submitted_part(&conn, id, 2, 11, T0).unwrap();
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        finish(&conn, id, SendStatus::Failed, 1);
        assert_eq!(outcome(&conn, id), (Some("partially_delivered".into()), 1));
        assert_eq!(part_rows(&conn, id), 0, "the untaken part's row goes too");
        assert_eq!(
            record_report(&conn, &report(11, 0x00), T0 + 9, Notice::Claim).unwrap(),
            ReportMatch::NoMatch,
            "a report after the message settled finds nothing"
        );
    }

    #[test]
    fn a_part_never_taken_does_not_hold_up_the_timeout() {
        let conn = db();
        let id = queue(&conn, 2, true);
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        // Sent for the first time long after part 1, and never taken.
        record_submitted_part(&conn, id, 2, 11, T0 + 2_000).unwrap();
        finish(&conn, id, SendStatus::Failed, 1);
        let settled = expire(&conn, T0 + 1 + WEEK as i64, WEEK, true).unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(outcome(&conn, id), (Some("unknown".into()), 0));
    }

    #[test]
    fn every_part_delivered_settles_delivered_and_drops_the_parts() {
        let conn = db();
        let id = sent_three_parts(&conn);
        assert_eq!(outcome(&conn, id), (Some("pending".into()), 0));
        // Out of order, as the network may send them.
        for tp_mr in [12, 10] {
            let m = record_report(&conn, &report(tp_mr, 0x00), T0 + 5, Notice::Claim).unwrap();
            assert!(
                matches!(m, ReportMatch::Final { settled: None, .. }),
                "{m:?}"
            );
            assert_eq!(outcome(&conn, id), (Some("in_delivery".into()), 0));
        }
        let last = record_report(&conn, &report(11, 0x00), T0 + 6, Notice::Claim).unwrap();
        assert_eq!(
            last,
            ReportMatch::Final {
                id,
                part: 2,
                outcome: ReportedOutcome::Delivered,
                settled: Some(Settled {
                    status: DeliveryStatus::Delivered,
                    parts_delivered: 3,
                    parts_total: 3,
                }),
            }
        );
        assert_eq!(outcome(&conn, id), (Some("delivered".into()), 3));
        assert_eq!(part_rows(&conn, id), 0);
        // The service centre repeating a report finds nothing left to match.
        assert_eq!(
            record_report(&conn, &report(11, 0x00), T0 + 7, Notice::Claim).unwrap(),
            ReportMatch::NoMatch
        );
    }

    #[test]
    fn every_part_failed_settles_undelivered() {
        let conn = db();
        let id = sent_three_parts(&conn);
        for tp_mr in [10, 11, 12] {
            record_report(&conn, &report(tp_mr, 0x41), T0 + 5, Notice::Claim).unwrap();
        }
        assert_eq!(outcome(&conn, id), (Some("undelivered".into()), 0));
        assert_eq!(part_rows(&conn, id), 0);
    }

    #[test]
    fn mixed_reports_settle_partially_delivered_with_the_count() {
        let conn = db();
        let id = sent_three_parts(&conn);
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        record_report(&conn, &report(11, 0x60), T0 + 5, Notice::Claim).unwrap();
        record_report(&conn, &report(12, 0x02), T0 + 5, Notice::Claim).unwrap();
        assert_eq!(outcome(&conn, id), (Some("partially_delivered".into()), 2));
        assert_eq!(part_rows(&conn, id), 0);
    }

    #[test]
    fn an_interim_report_leaves_the_part_awaiting_its_final_one() {
        let conn = db();
        let id = queue(&conn, 1, true);
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        finish(&conn, id, SendStatus::Sent, 1);
        assert_eq!(
            record_report(&conn, &report(10, 0x20), T0 + 5, Notice::Claim).unwrap(),
            ReportMatch::NotFinal { id, part: 1 }
        );
        assert_eq!(
            outcome(&conn, id),
            (Some("in_delivery".into()), 0),
            "an interim report is a first report too"
        );
        record_report(&conn, &report(10, 0x00), T0 + 50, Notice::Claim).unwrap();
        assert_eq!(outcome(&conn, id), (Some("delivered".into()), 1));
    }

    #[test]
    fn a_message_still_sending_settles_only_when_it_finishes() {
        let conn = db();
        let id = queue(&conn, 2, true);
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        // Part 1 is delivered before part 2 is even taken: recorded, but
        // nothing settles while the message is still being sent.
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        assert_eq!(outcome(&conn, id), (Some("in_delivery".into()), 0));
        record_accepted_part(&conn, id, 2, 11, T0 + 6).unwrap();
        // Sending ends with part 2 still awaiting its report.
        finish(&conn, id, SendStatus::Sent, 2);
        assert_eq!(outcome(&conn, id), (Some("in_delivery".into()), 0));
        record_report(&conn, &report(11, 0x00), T0 + 9, Notice::Claim).unwrap();
        assert_eq!(outcome(&conn, id), (Some("delivered".into()), 2));
    }

    #[test]
    fn a_part_never_taken_counts_as_not_delivered() {
        let conn = db();
        let id = queue(&conn, 2, true);
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        finish(&conn, id, SendStatus::Failed, 1);
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        assert_eq!(outcome(&conn, id), (Some("partially_delivered".into()), 1));
    }

    #[test]
    fn a_message_the_service_centre_took_no_part_of_has_no_delivery_outcome() {
        let conn = db();
        // Both parts sent, neither taken, and the message given up.
        let id = queue(&conn, 2, true);
        record_submitted_part(&conn, id, 1, 10, T0).unwrap();
        record_submitted_part(&conn, id, 2, 11, T0).unwrap();
        finish(&conn, id, SendStatus::Failed, 0);
        assert_eq!(outcome(&conn, id), (None, 0), "it shows its send outcome");
        assert_eq!(notice_state(&conn, id), (None, 0), "nothing to notify");
        assert_eq!(part_rows(&conn, id), 0);
        assert_eq!(
            record_report(&conn, &report(10, 0x00), T0 + 9, Notice::Claim).unwrap(),
            ReportMatch::NoMatch,
            "a late report finds nothing, as after settling"
        );

        // Still queued when the bridge stopped: the supervisor's pass forgoes it.
        let queued = queue(&conn, 1, true);
        sms_outbox::fail_unfinished(&conn, "2026-11-22T11:00:00Z", Forwarding::default(), T0 + 9)
            .unwrap();
        assert_eq!(expire(&conn, T0 + 10, WEEK, true).unwrap(), vec![]);
        assert_eq!(outcome(&conn, queued), (None, 0));
        assert_eq!(notice_state(&conn, queued), (None, 0));
        assert!(due_notices(&conn, T0 + 10, true, 0, 10).unwrap().is_empty());
    }

    #[test]
    fn no_report_in_time_settles_unknown() {
        let conn = db();
        let id = sent_three_parts(&conn);
        assert!(expire(&conn, T0 + WEEK as i64, WEEK, true)
            .unwrap()
            .is_empty());
        let settled = expire(&conn, T0 + 1 + WEEK as i64, WEEK, true).unwrap();
        assert_eq!(
            settled,
            vec![(
                id,
                Settled {
                    status: DeliveryStatus::Unknown,
                    parts_delivered: 0,
                    parts_total: 3,
                }
            )]
        );
        assert_eq!(outcome(&conn, id), (Some("unknown".into()), 0));
        assert_eq!(part_rows(&conn, id), 0);
        assert_eq!(
            record_report(
                &conn,
                &report(10, 0x00),
                T0 + WEEK as i64 + 2,
                Notice::Claim
            )
            .unwrap(),
            ReportMatch::NoMatch,
            "a report after the timeout changes nothing"
        );
    }

    #[test]
    fn some_reports_in_time_settle_partially_delivered() {
        let conn = db();
        let id = sent_three_parts(&conn);
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        record_report(&conn, &report(11, 0x00), T0 + 5, Notice::Claim).unwrap();
        expire(&conn, T0 + 1 + WEEK as i64, WEEK, true).unwrap();
        assert_eq!(outcome(&conn, id), (Some("partially_delivered".into()), 2));

        // Another message, so another TP-SCTS: the same one would be a repeat.
        let failed_only = sent_three_parts(&conn);
        let mut failed = report(10, 0x41);
        failed.sc_timestamp = Some(T0 + 2);
        record_report(&conn, &failed, T0 + 5, Notice::Claim).unwrap();
        expire(&conn, T0 + 1 + WEEK as i64, WEEK, true).unwrap();
        assert_eq!(
            outcome(&conn, failed_only),
            (Some("partially_delivered".into()), 0)
        );
    }

    #[test]
    fn an_interim_report_restarts_only_its_parts_wait() {
        let conn = db();
        let id = sent_three_parts(&conn);
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        // Part 2: the service centre is still trying, a day in.
        record_report(&conn, &report(11, 0x21), T0 + 86_400, Notice::Claim).unwrap();
        let week = WEEK as i64;
        assert!(
            expire(&conn, T0 + 1 + week, WEEK, true).unwrap().is_empty(),
            "part 3's wait is over, part 2's is not"
        );
        assert_eq!(outcome(&conn, id), (Some("in_delivery".into()), 0));
        let settled = expire(&conn, T0 + 86_400 + week, WEEK, true).unwrap();
        assert_eq!(
            settled,
            vec![(
                id,
                Settled {
                    status: DeliveryStatus::PartiallyDelivered,
                    parts_delivered: 1,
                    parts_total: 3,
                }
            )]
        );
    }

    #[test]
    fn an_interim_report_alone_settles_unknown_when_time_runs_out() {
        let conn = db();
        let id = queue(&conn, 1, true);
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        finish(&conn, id, SendStatus::Sent, 1);
        record_report(&conn, &report(10, 0x30), T0 + 10, Notice::Claim).unwrap();
        expire(&conn, T0 + 10 + WEEK as i64, WEEK, true).unwrap();
        assert_eq!(outcome(&conn, id), (Some("unknown".into()), 0));
    }

    fn notice_state(conn: &Connection, id: i64) -> (Option<String>, u32) {
        conn.query_row(
            "SELECT delivery_notice_status, delivery_notice_attempts \
             FROM sms_outbox WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn a_settled_outcome_is_queued_for_its_notification_once() {
        let conn = db();
        let id = sent_three_parts(&conn);
        assert!(due_notices(&conn, T0, true, 3_600, 10).unwrap().is_empty());
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        assert!(
            due_notices(&conn, T0 + 5, true, 3_600, 10)
                .unwrap()
                .is_empty(),
            "in delivery is not notified"
        );
        record_report(&conn, &report(11, 0x00), T0 + 6, Notice::Claim).unwrap();
        record_report(&conn, &report(12, 0x41), T0 + 7, Notice::Claim).unwrap();
        // Settled by a report: claimed for the agent to hand to Agent B.
        assert!(
            due_notices(&conn, T0 + 8, true, 3_600, 10)
                .unwrap()
                .is_empty(),
            "the supervisor leaves it to Agent B"
        );
        assert!(!claim_notice(&conn, id, T0 + 8).unwrap());
        let n = notice(&conn, id).unwrap().unwrap();
        assert_eq!(n.id, id);
        assert_eq!(n.status, DeliveryStatus::PartiallyDelivered);
        assert_eq!((n.parts_delivered, n.parts_total), (2, 3));
        assert_eq!(n.destination, TO);
        assert_eq!(n.attempts, 0);
        assert!(!n.settled_at.is_empty());

        record_notice(&conn, id, true, T0 + 9).unwrap();
        assert_eq!(notice_state(&conn, id), (Some("sent".into()), 1));
        assert!(due_notices(&conn, T0 + 99_999, true, 3_600, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_claim_agent_b_never_used_runs_out_for_the_supervisor() {
        let conn = db();
        let id = queue(&conn, 1, true);
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        finish(&conn, id, SendStatus::Sent, 1);
        record_report(&conn, &report(10, 0x00), T0 + 70, Notice::Claim).unwrap();
        let lapse = T0 + 70 + NOTICE_LEASE_SECS;
        assert!(due_notices(&conn, lapse - 1, true, 3_600, 10)
            .unwrap()
            .is_empty());
        let due = due_notices(&conn, lapse, true, 3_600, 10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].attempts, 0, "never attempted: not late");
        assert!(claim_notice(&conn, id, lapse).unwrap());
        assert!(!claim_notice(&conn, id, lapse).unwrap(), "claimed once");
        assert!(due_notices(&conn, lapse, true, 3_600, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_timeout_settles_unclaimed_for_the_supervisor() {
        let conn = db();
        let id = sent_three_parts(&conn);
        expire(&conn, T0 + 1 + WEEK as i64, WEEK, true).unwrap();
        let due = due_notices(&conn, T0 + 1 + WEEK as i64, true, 3_600, 10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id);
        assert_eq!(due[0].status, DeliveryStatus::Unknown);
    }

    /// A one-part message whose part was taken and reported undelivered,
    /// settled at `T0 + 60` with its notification claimed, as the agent's
    /// store writer leaves it.
    fn reported_undelivered(conn: &Connection) -> i64 {
        let id = queue(conn, 1, true);
        record_accepted_part(conn, id, 1, 30, T0 + 1).unwrap();
        finish(conn, id, SendStatus::Sent, 1);
        record_report(conn, &report(30, 0x41), T0 + 60, Notice::Claim).unwrap();
        assert_eq!(outcome(conn, id), (Some("undelivered".into()), 0));
        id
    }

    #[test]
    fn a_failed_notification_is_retried_after_the_interval_only_with_retry_on() {
        let conn = db();
        let id = reported_undelivered(&conn);
        record_notice(&conn, id, false, T0 + 100).unwrap();
        assert_eq!(notice_state(&conn, id), (Some("failed".into()), 1));
        assert!(due_notices(&conn, T0 + 200, true, 3_600, 10)
            .unwrap()
            .is_empty());
        assert!(due_notices(&conn, T0 + 3_700, false, 3_600, 10)
            .unwrap()
            .is_empty());
        let due = due_notices(&conn, T0 + 3_700, true, 3_600, 10).unwrap();
        assert_eq!(due[0].attempts, 1, "a retry is posted as late");

        assert_eq!(abandon_notices(&conn, T0 + 3_700, 86_400).unwrap(), 0);
        assert_eq!(abandon_notices(&conn, T0 + 60 + 86_400, 86_400).unwrap(), 1);
        assert_eq!(notice_state(&conn, id).0.as_deref(), Some("abandoned"));
    }

    #[test]
    fn notifications_nobody_will_post_are_skipped() {
        let conn = db();
        // Queued while the webhook was set; it was removed before the post.
        let id = reported_undelivered(&conn);
        assert_eq!(skip_notices(&conn).unwrap(), 1);
        assert_eq!(notice_state(&conn, id).0.as_deref(), Some("skipped"));
        assert!(due_notices(&conn, T0, true, 0, 10).unwrap().is_empty());
    }

    #[test]
    fn without_a_webhook_an_outcome_is_skipped_in_the_write_that_settles_it() {
        let conn = db();
        let skipped = |conn: &Connection, id: i64| {
            assert_eq!(notice_state(conn, id), (Some("skipped".into()), 0));
            let claimed: Option<i64> = conn
                .query_row(
                    "SELECT delivery_notice_claimed_until FROM sms_outbox WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(claimed, None, "nothing to hand to Agent B");
        };

        // By the end of sending: its only part reported on while it was still
        // being sent.
        let ended = queue(&conn, 1, true);
        record_accepted_part(&conn, ended, 1, 15, T0 + 1).unwrap();
        record_report(&conn, &report(15, 0x00), T0 + 5, Notice::Skip).unwrap();
        sms_outbox::finish(
            &conn,
            &Completion {
                id: ended,
                status: SendStatus::Sent,
                parts_sent: 1,
                error: None,
                completed_at: "2026-11-22T10:01:00Z".into(),
                forwarding: Forwarding::default(),
            },
            T0 + 60,
        )
        .unwrap();
        assert!(settle(&conn, ended, T0 + 60, Notice::Skip)
            .unwrap()
            .is_some());
        skipped(&conn, ended);

        // By the last report.
        let reported = queue(&conn, 1, true);
        record_accepted_part(&conn, reported, 1, 20, T0 + 1).unwrap();
        finish(&conn, reported, SendStatus::Sent, 1);
        record_report(&conn, &report(20, 0x00), T0 + 70, Notice::Skip).unwrap();
        assert_eq!(outcome(&conn, reported).0.as_deref(), Some("delivered"));
        skipped(&conn, reported);

        // By the timeout, in the supervisor's pass.
        let timed_out = sent_three_parts(&conn);
        expire(&conn, T0 + 1 + WEEK as i64, WEEK, false).unwrap();
        assert_eq!(outcome(&conn, timed_out).0.as_deref(), Some("unknown"));
        skipped(&conn, timed_out);

        assert!(due_notices(&conn, T0 + 2 * WEEK as i64, true, 0, 10)
            .unwrap()
            .is_empty());
        assert_eq!(skip_notices(&conn).unwrap(), 0, "nothing left to skip");
    }

    #[test]
    fn the_sweep_settles_a_message_the_bridge_failed_at_its_start() {
        let conn = db();
        let id = queue(&conn, 2, true);
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        record_report(&conn, &report(10, 0x00), T0 + 5, Notice::Claim).unwrap();
        sms_outbox::fail_unfinished(&conn, "2026-11-22T11:00:00Z", Forwarding::default(), T0 + 9)
            .unwrap();
        assert_eq!(outcome(&conn, id), (Some("in_delivery".into()), 0));
        expire(&conn, T0 + 10, WEEK, true).unwrap();
        assert_eq!(outcome(&conn, id), (Some("partially_delivered".into()), 1));
    }

    #[test]
    fn a_report_matches_only_its_line_and_recipient() {
        let conn = db();
        let id = queue(&conn, 1, true);
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        finish(&conn, id, SendStatus::Sent, 1);
        let mut other_line = report(10, 0x00);
        other_line.module_id = "line-b".into();
        let mut other_number = report(10, 0x00);
        other_number.recipient = "+919000000002".into();
        let mut other_tp_mr = report(11, 0x00);
        other_tp_mr.recipient = TO.into();
        for r in [other_line, other_number, other_tp_mr] {
            assert_eq!(
                record_report(&conn, &r, T0 + 5, Notice::Claim).unwrap(),
                ReportMatch::NoMatch
            );
        }
        // National form in the report, international when sent.
        let mut national = report(10, 0x00);
        national.recipient = "09000000001".into();
        assert!(matches!(
            record_report(&conn, &national, T0 + 5, Notice::Claim).unwrap(),
            ReportMatch::Final { .. }
        ));
    }

    #[test]
    fn a_reused_tp_mr_goes_to_the_part_taken_closest_to_the_report() {
        let conn = db();
        let older = queue(&conn, 1, true);
        record_submitted_part(&conn, older, 1, 10, T0 - 1).unwrap();
        record_accepted_part(&conn, older, 1, 10, T0).unwrap();
        finish(&conn, older, SendStatus::Sent, 1);
        let newer = queue(&conn, 1, true);
        record_submitted_part(&conn, newer, 1, 10, T0 + 86_399).unwrap();
        record_accepted_part(&conn, newer, 1, 10, T0 + 86_400).unwrap();
        finish(&conn, newer, SendStatus::Sent, 1);

        let mut late = report(10, 0x00);
        late.sc_timestamp = Some(T0 - 3);
        record_report(&conn, &late, T0 + 90_000, Notice::Claim).unwrap();
        assert_eq!(outcome(&conn, older).0.as_deref(), Some("delivered"));
        assert_eq!(outcome(&conn, newer).0.as_deref(), Some("pending"));
    }

    /// The review finding, on a busy line: the TP-MR wraps ten minutes after
    /// the older message was taken, well inside [`REPORT_CLOCK_SLACK_SECS`],
    /// and the report that settled the older message comes again (our RP-ACK
    /// to it late or lost). Its part rows are gone, so only the newer part
    /// shares the TP-MR and recipient; the fingerprint says it is a repeat.
    /// An old interim report arriving late is one too. The newer part's own
    /// report still settles it.
    #[test]
    fn a_repeated_report_is_not_matched_to_a_newer_part_however_soon_the_tp_mr_wraps() {
        let conn = db();
        let older = queue(&conn, 1, true);
        record_submitted_part(&conn, older, 1, 10, T0 - 1).unwrap();
        record_accepted_part(&conn, older, 1, 10, T0).unwrap();
        finish(&conn, older, SendStatus::Sent, 1);
        let delivered = report(10, 0x00);
        assert!(matches!(
            record_report(&conn, &delivered, T0 + 300, Notice::Claim).unwrap(),
            ReportMatch::Final {
                settled: Some(_),
                ..
            }
        ));
        let newer = queue(&conn, 1, true);
        record_submitted_part(&conn, newer, 1, 10, T0 + 600).unwrap();
        record_accepted_part(&conn, newer, 1, 10, T0 + 601).unwrap();
        finish(&conn, newer, SendStatus::Sent, 1);

        let mut interim = delivered.clone();
        interim.tp_status = 0x20;
        for again in [&delivered, &interim] {
            assert_eq!(
                record_report(&conn, again, T0 + 700, Notice::Claim).unwrap(),
                ReportMatch::NoMatch
            );
        }
        assert_eq!(outcome(&conn, newer), (Some("pending".into()), 0));
        assert_eq!(part_rows(&conn, newer), 1, "the newer part still waits");

        let mut own = report(10, 0x00);
        own.sc_timestamp = Some(T0 + 601);
        assert!(matches!(
            record_report(&conn, &own, T0 + 900, Notice::Claim).unwrap(),
            ReportMatch::Final {
                settled: Some(_),
                ..
            }
        ));
        assert_eq!(outcome(&conn, newer), (Some("delivered".into()), 1));
    }

    /// Only a final report leaves a fingerprint: every report on a part
    /// carries the same TP-SCTS, so the final one after an interim one is
    /// not taken for a repeat. A report without a readable TP-SCTS leaves
    /// none and is never a repeat.
    #[test]
    fn a_final_report_after_an_interim_one_is_not_a_repeat() {
        let conn = db();
        let id = queue(&conn, 1, true);
        record_submitted_part(&conn, id, 1, 10, T0).unwrap();
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        finish(&conn, id, SendStatus::Sent, 1);
        let mut interim = report(10, 0x20);
        interim.sc_timestamp = Some(T0 + 1);
        assert!(matches!(
            record_report(&conn, &interim, T0 + 60, Notice::Claim).unwrap(),
            ReportMatch::NotFinal { .. }
        ));
        assert_eq!(fingerprints(&conn), 0);
        let mut last = interim.clone();
        last.tp_status = 0x00;
        assert!(matches!(
            record_report(&conn, &last, T0 + 120, Notice::Claim).unwrap(),
            ReportMatch::Final { .. }
        ));
        assert_eq!(fingerprints(&conn), 1);

        let other = queue(&conn, 1, true);
        record_submitted_part(&conn, other, 1, 11, T0).unwrap();
        record_accepted_part(&conn, other, 1, 11, T0 + 1).unwrap();
        finish(&conn, other, SendStatus::Sent, 1);
        let mut unreadable = report(11, 0x00);
        unreadable.sc_timestamp = None;
        assert!(matches!(
            record_report(&conn, &unreadable, T0 + 120, Notice::Claim).unwrap(),
            ReportMatch::Final { .. }
        ));
        assert_eq!(fingerprints(&conn), 1, "no fingerprint without a TP-SCTS");
    }

    /// Fingerprints are kept for the report timeout, then forgotten by the
    /// periodic pass.
    #[test]
    fn report_fingerprints_are_kept_for_the_report_timeout() {
        let conn = db();
        let id = queue(&conn, 1, true);
        record_submitted_part(&conn, id, 1, 10, T0).unwrap();
        record_accepted_part(&conn, id, 1, 10, T0 + 1).unwrap();
        finish(&conn, id, SendStatus::Sent, 1);
        record_report(&conn, &report(10, 0x00), T0 + 100, Notice::Claim).unwrap();
        expire(&conn, T0 + 100 + 604_799, WEEK, true).unwrap();
        assert_eq!(fingerprints(&conn), 1, "kept within the timeout");
        expire(&conn, T0 + 100 + 604_800, WEEK, true).unwrap();
        assert_eq!(fingerprints(&conn), 0, "forgotten after it");
    }

    /// A first report long after its message settled without one (by
    /// timeout): no fingerprint can know it, and the TP-MR has since gone to
    /// a newer message to the same recipient. The report predates that part's
    /// first send by more than [`REPORT_CLOCK_SLACK_SECS`], so it is not
    /// about it; a report up to the slack before still is.
    #[test]
    fn a_report_long_after_its_message_settled_is_not_matched_to_a_newer_part() {
        let conn = db();
        let older = queue(&conn, 1, true);
        record_submitted_part(&conn, older, 1, 10, T0 - 1).unwrap();
        record_accepted_part(&conn, older, 1, 10, T0).unwrap();
        finish(&conn, older, SendStatus::Sent, 1);
        expire(&conn, T0 + WEEK as i64 + 1, WEEK, true).unwrap();
        assert_eq!(outcome(&conn, older).0.as_deref(), Some("unknown"));
        let sent = T0 + WEEK as i64 + 2;
        let newer = queue(&conn, 1, true);
        record_submitted_part(&conn, newer, 1, 10, sent).unwrap();
        record_accepted_part(&conn, newer, 1, 10, sent + 1).unwrap();
        finish(&conn, newer, SendStatus::Sent, 1);

        let mut late = report(10, 0x00);
        late.sc_timestamp = Some(T0);
        assert_eq!(
            record_report(&conn, &late, sent + 60, Notice::Claim).unwrap(),
            ReportMatch::NoMatch
        );
        assert_eq!(outcome(&conn, newer), (Some("pending".into()), 0));

        let mut own = report(10, 0x00);
        own.sc_timestamp = Some(sent - REPORT_CLOCK_SLACK_SECS);
        assert!(matches!(
            record_report(&conn, &own, sent + 120, Notice::Claim).unwrap(),
            ReportMatch::Final {
                settled: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn a_part_whose_first_send_is_not_known_is_not_judged_by_it() {
        let conn = db();
        let id = queue(&conn, 1, true);
        // No submission row: the RP-ACK made it, so `sent_at` is unknown.
        record_accepted_part(&conn, id, 1, 10, T0 + 86_400).unwrap();
        finish(&conn, id, SendStatus::Sent, 1);
        let mut early = report(10, 0x00);
        early.sc_timestamp = Some(T0);
        assert!(matches!(
            record_report(&conn, &early, T0 + 90_000, Notice::Claim).unwrap(),
            ReportMatch::Final { .. }
        ));
    }

    #[test]
    fn the_sweep_drops_part_rows_left_by_a_settled_message() {
        let conn = db();
        let id = queue(&conn, 1, true);
        conn.execute(
            "INSERT INTO sms_outbox_parts (outbox_id, part, tp_mr, accepted_at, waiting_since) \
             VALUES (?1, 1, 9, 0, 0)",
            [id + 100],
        )
        .unwrap();
        expire(&conn, T0, WEEK, true).unwrap();
        assert_eq!(part_rows(&conn, id + 100), 0);
    }

    #[test]
    fn tp_status_ranges() {
        assert_eq!(
            ReportedOutcome::from_tp_status(0x00),
            ReportedOutcome::Delivered
        );
        assert_eq!(
            ReportedOutcome::from_tp_status(0x1F),
            ReportedOutcome::Delivered
        );
        assert_eq!(
            ReportedOutcome::from_tp_status(0x20),
            ReportedOutcome::NotFinal
        );
        assert_eq!(
            ReportedOutcome::from_tp_status(0x3F),
            ReportedOutcome::NotFinal
        );
        assert_eq!(
            ReportedOutcome::from_tp_status(0x40),
            ReportedOutcome::Undelivered
        );
        assert_eq!(
            ReportedOutcome::from_tp_status(0x7F),
            ReportedOutcome::Undelivered
        );
        assert_eq!(
            ReportedOutcome::from_tp_status(0x80),
            ReportedOutcome::NotFinal
        );
    }
}
