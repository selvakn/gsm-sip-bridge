//! SMS this bridge sends (`sms_outbox`, schema v7): one row per message, from
//! the moment a line's IMS agent queues it until every part is confirmed or
//! the message is given up on.
//!
//! The agent writes the row synchronously when it accepts a submission, so
//! the row's `id` is the message's id everywhere: in the web UI's answer, in
//! the agent's log and in the Discord notification. Progress (`parts_sent`)
//! and the outcome are written afterwards through the store's writer thread.
//!
//! The Discord notification of the outcome follows the received-SMS rules
//! (specs/121-sms-alert-retry): `pending` until its first attempt, then
//! `sent`/`failed`, with the same lease and retry columns, so the retry sweep
//! in `sms::retry` serves both tables through `store::sms::*_in`. A row is
//! offered to the sweep (`retry_eligible = 1`) only once its outcome is known.
//!
//! A message's parts live only in its agent's memory, so a restart ends it.
//! When the bridge starts, before any agent, every message still `queued` or
//! `sending` is failed ([`fail_unfinished`]), whether or not its line comes back; the
//! line's agent then posts the notification when it starts
//! ([`claim_unreported`]). For a line that does not, the retry sweep posts
//! it, or with retries off the supervisor's pass makes its one post
//! ([`unposted`]). An agent restarted on its own fails its line's messages itself
//! ([`fail_interrupted`]).
//!
//! Delivery reports, when a message was queued asking for them, are tracked
//! beside the send outcome in `store::sms_delivery`.

use crate::error::BridgeResult;
use crate::store::sms::FIRST_ATTEMPT_LEASE_SECS;
use crate::store::Transport;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// Why a message not finished (queued or being sent) when the bridge or its
/// line's agent started again failed: the parts lived only in that agent's memory.
pub const INTERRUPTED_ERROR: &str =
    "the bridge or the line's IMS agent restarted before every part was confirmed";

/// Where a message stands as a whole. A part resent along the way is not a
/// state of its own: only the message's outcome is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendStatus {
    /// Stored and held by the line's agent, no part sent yet: it waits its
    /// turn behind the parts of earlier messages.
    Queued,
    /// Its first part has gone out; some part is not confirmed yet.
    Sending,
    /// Every part was confirmed by the service centre.
    Sent,
    /// A part ran out of attempts, or the bridge or the agent restarted before
    /// the end.
    Failed,
}

impl SendStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SendStatus::Queued => "queued",
            SendStatus::Sending => "sending",
            SendStatus::Sent => "sent",
            SendStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(SendStatus::Queued),
            "sending" => Some(SendStatus::Sending),
            "sent" => Some(SendStatus::Sent),
            "failed" => Some(SendStatus::Failed),
            _ => None,
        }
    }
}

/// The `send_status` values of a message not finished yet, as an SQL list:
/// it is still held by its line's agent, queued or being sent.
pub const UNFINISHED: &str = "('queued','sending')";

/// Whether, and how, the outcome of a message goes to Discord. Decided by the
/// agent from `[sms]` (`enabled`, `discord_webhook_url`, `retry_enabled`) with
/// the same gate Agent B uses to build its client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Forwarding {
    /// A webhook is configured: the outcome will be posted.
    pub forward: bool,
    /// The retry sweep may post it again if the first attempt fails.
    pub retry_eligible: bool,
}

impl Forwarding {
    /// The gate Agent B applies before building its Discord client
    /// (`vowifi::build_discord_client`): SMS on and a webhook set.
    pub fn from_config(sms: &crate::config::SmsConfig) -> Self {
        let forward = sms.enabled && !sms.discord_webhook_url.expose_secret().is_empty();
        Forwarding {
            forward,
            retry_eligible: forward && sms.retry_enabled,
        }
    }
}

/// A message the agent has just accepted.
#[derive(Debug, Clone)]
pub struct NewOutboxSms {
    pub module_id: String,
    pub destination: String,
    pub body: String,
    /// When the line queued it (RFC 3339).
    pub created_at: String,
    pub transport: Transport,
    pub parts_total: u32,
    pub forwarding: Forwarding,
    /// Its parts ask the service centre for delivery reports
    /// (`[sms].request_status_reports` when it was queued).
    pub status_reports: bool,
    /// The sending line's own number as its IMS agent learned it at
    /// registration, for the notifications' `Phone` field.
    pub line_phone: Option<String>,
}

/// The outcome of a whole message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub id: i64,
    /// [`SendStatus::Sent`] or [`SendStatus::Failed`].
    pub status: SendStatus,
    pub parts_sent: u32,
    pub error: Option<String>,
    pub completed_at: String,
    pub forwarding: Forwarding,
}

/// Everything the Discord notification of a finished message says. Carried
/// whole from the agent to Agent B, so the first post never depends on the
/// writer thread having stored the outcome yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxReport {
    pub id: i64,
    pub module_id: String,
    pub destination: String,
    pub body: String,
    pub created_at: String,
    pub completed_at: String,
    pub transport: String,
    pub status: SendStatus,
    pub parts_sent: u32,
    pub parts_total: u32,
    pub error: Option<String>,
    /// The sending line's own number from registration, when known: the
    /// `Phone` field when `msisdn` is not configured for the line.
    #[serde(default)]
    pub line_phone: Option<String>,
}

/// The result of an outcome's first Discord attempt.
#[derive(Debug, Clone)]
pub struct FirstAttempt {
    pub id: i64,
    pub forwarding_status: String,
    pub forwarded_at: Option<String>,
    pub discord_status_code: Option<i32>,
    /// Stable failure category (`None` on success), never a raw error string.
    pub last_error: Option<String>,
}

/// Stores a message the agent has accepted, `queued`, and returns its `id`.
pub fn insert(conn: &Connection, sms: &NewOutboxSms) -> BridgeResult<i64> {
    // Nobody will post the outcome of a message sent with no webhook, so it
    // is `skipped` from the start, as a received text is (FR-015).
    let forwarding_status = if sms.forwarding.forward {
        "pending"
    } else {
        "skipped"
    };
    conn.execute(
        "INSERT INTO sms_outbox (module_id, destination, body, created_at, transport, parts_total, \
                                 send_status, forwarding_status, delivery_status, line_phone) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, CASE WHEN ?8 THEN 'pending' END, ?9)",
        rusqlite::params![
            sms.module_id,
            sms.destination,
            sms.body,
            sms.created_at,
            sms.transport.as_str(),
            sms.parts_total,
            forwarding_status,
            sms.status_reports,
            sms.line_phone,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Records that the first part of a `queued` message is going out: it is
/// `sending` from now on. Never touches a message past `queued`.
pub fn mark_sending(conn: &Connection, id: i64) -> BridgeResult<()> {
    conn.execute(
        "UPDATE sms_outbox SET send_status = 'sending' WHERE id = ?1 AND send_status = 'queued'",
        [id],
    )?;
    Ok(())
}

/// Records how many parts the service centre has confirmed so far. Never
/// lowers the count and never touches a finished message.
pub fn record_progress(conn: &Connection, id: i64, parts_sent: u32) -> BridgeResult<()> {
    conn.execute(
        &format!(
            "UPDATE sms_outbox SET parts_sent = MAX(parts_sent, MIN(?1, parts_total)) \
             WHERE id = ?2 AND send_status IN {UNFINISHED}"
        ),
        rusqlite::params![parts_sent, id],
    )?;
    Ok(())
}

/// Records a message's outcome and makes its notification deliverable.
///
/// Agent B may already have recorded the first Discord attempt (the agent
/// hands it the outcome directly, while this runs on the writer thread), so a
/// `forwarding_status` other than `pending` is left as it is and the
/// first-attempt lease is taken only for a still-`pending` notification.
/// Returns `false` when the row was already finished.
///
/// A message awaiting delivery reports may settle now (every part the
/// service centre took already reported on, or none taken): the caller runs
/// `sms_delivery::settle` after this, and the supervisor's pass settles what
/// it misses.
pub fn finish(conn: &Connection, c: &Completion, now: i64) -> BridgeResult<bool> {
    let changed = conn.execute(
        &format!(
        "UPDATE sms_outbox SET \
            send_status = ?1, \
            parts_sent = MIN(?2, parts_total), \
            send_error = ?3, \
            completed_at = ?4, \
            forwarding_status = CASE WHEN ?5 THEN forwarding_status ELSE 'skipped' END, \
            attempt_count = CASE WHEN ?5 THEN MAX(attempt_count, 1) ELSE attempt_count END, \
            last_attempt_at = CASE WHEN ?5 THEN COALESCE(last_attempt_at, ?7) ELSE last_attempt_at END, \
            first_seen_at = ?7, \
            retry_eligible = ?6, \
            claimed_until = CASE WHEN ?6 AND forwarding_status = 'pending' THEN ?8 ELSE claimed_until END \
         WHERE id = ?9 AND send_status IN {UNFINISHED}"
        ),
        rusqlite::params![
            c.status.as_str(),
            c.parts_sent,
            c.error,
            c.completed_at,
            c.forwarding.forward,
            c.forwarding.forward && c.forwarding.retry_eligible,
            now,
            now + FIRST_ATTEMPT_LEASE_SECS,
            c.id,
        ],
    )?;
    Ok(changed == 1)
}

/// Fails every message of this line not finished yet (`queued` or `sending`):
/// called when the line's agent starts, since what its predecessor held in memory is gone.
/// Returns the finished messages, for their notifications. After a bridge
/// restart there are none left: [`fail_unfinished`] ran first.
pub fn fail_interrupted(
    conn: &Connection,
    module_id: &str,
    transport: Transport,
    completed_at: &str,
    forwarding: Forwarding,
    now: i64,
) -> BridgeResult<Vec<OutboxReport>> {
    let stale: Vec<(i64, u32)> = conn
        .prepare(&format!(
            "SELECT id, parts_sent FROM sms_outbox \
             WHERE module_id = ?1 AND transport = ?2 AND send_status IN {UNFINISHED} ORDER BY id"
        ))?
        .query_map(rusqlite::params![module_id, transport.as_str()], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut reports = Vec::new();
    for (id, parts_sent) in stale {
        let finished = finish(
            conn,
            &Completion {
                id,
                status: SendStatus::Failed,
                parts_sent,
                error: Some(INTERRUPTED_ERROR.to_string()),
                completed_at: completed_at.to_string(),
                forwarding,
            },
            now,
        )?;
        if finished {
            // Its delivery, if every report is already in: posted by the
            // supervisor, like everything a restart left.
            crate::store::sms_delivery::settle(
                conn,
                id,
                now,
                crate::store::sms_delivery::Notice::queue_if(forwarding.forward),
            )?;
            if let Some(report) = report(conn, id)? {
                reports.push(report);
            }
        }
    }
    Ok(reports)
}

const REPORT_COLUMNS: &str = "id, module_id, destination, body, created_at, \
     COALESCE(completed_at, ''), transport, send_status, parts_sent, parts_total, send_error, \
     line_phone";

fn report_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxReport> {
    let status: String = r.get(7)?;
    Ok(OutboxReport {
        id: r.get(0)?,
        module_id: r.get(1)?,
        destination: r.get(2)?,
        body: r.get(3)?,
        created_at: r.get(4)?,
        completed_at: r.get(5)?,
        transport: r.get(6)?,
        status: SendStatus::parse(&status).unwrap_or(SendStatus::Failed),
        parts_sent: r.get(8)?,
        parts_total: r.get(9)?,
        error: r.get(10)?,
        line_phone: r.get(11)?,
    })
}

/// One message as its notification describes it.
pub fn report(conn: &Connection, id: i64) -> BridgeResult<Option<OutboxReport>> {
    Ok(conn
        .query_row(
            &format!("SELECT {REPORT_COLUMNS} FROM sms_outbox WHERE id = ?1"),
            [id],
            report_row,
        )
        .optional()?)
}

/// Fails every message not finished yet (`queued` or `sending`), on every
/// line. Called once when the bridge starts, before it starts any IMS agent,
/// so nothing can still be sending one; a line that never comes back
/// (removed, moved to another transport, never registering) would otherwise
/// show it unfinished for ever.
///
/// Unlike [`finish`], the notification is left unattempted and unclaimed:
/// the bridge has no Discord client of its own here. The line's agent claims
/// and relays it when it starts ([`claim_unreported`]); if that line does not
/// start, the retry sweep posts it, or with retries off the supervisor's pass
/// makes its one post ([`unposted`]). Returns how many were failed.
pub fn fail_unfinished(
    conn: &Connection,
    completed_at: &str,
    forwarding: Forwarding,
    now: i64,
) -> BridgeResult<usize> {
    Ok(conn.execute(
        &format!(
            "UPDATE sms_outbox SET \
                send_status = 'failed', \
                send_error = ?1, \
                completed_at = ?2, \
                forwarding_status = CASE WHEN ?3 THEN forwarding_status ELSE 'skipped' END, \
                first_seen_at = ?4, \
                retry_eligible = ?5 \
             WHERE send_status IN {UNFINISHED}"
        ),
        rusqlite::params![
            INTERRUPTED_ERROR,
            completed_at,
            forwarding.forward,
            now,
            forwarding.forward && forwarding.retry_eligible,
        ],
    )?)
}

/// Claims, for its first attempt, the notification of every message of this
/// line that [`fail_unfinished`] finished and nobody has posted yet, and
/// returns them for the agent to relay. Each claim takes the first-attempt
/// lease exactly as [`finish`] does, and only while the retry sweep holds no
/// claim of its own, so a notification is posted once.
pub fn claim_unreported(
    conn: &Connection,
    module_id: &str,
    transport: Transport,
    now: i64,
) -> BridgeResult<Vec<OutboxReport>> {
    let ids: Vec<i64> = conn
        .prepare(&format!(
            "SELECT id FROM sms_outbox \
             WHERE module_id = ?1 AND transport = ?2 AND send_status NOT IN {UNFINISHED} \
               AND forwarding_status = 'pending' AND attempt_count = 0 ORDER BY id"
        ))?
        .query_map(rusqlite::params![module_id, transport.as_str()], |r| {
            r.get(0)
        })?
        .collect::<Result<_, _>>()?;
    let mut reports = Vec::new();
    for id in ids {
        let claimed = conn.execute(
            &format!(
                "UPDATE sms_outbox SET attempt_count = 1, last_attempt_at = ?1, claimed_until = ?2 \
                 WHERE id = ?3 AND send_status NOT IN {UNFINISHED} AND forwarding_status = 'pending' \
                   AND attempt_count = 0 AND (claimed_until IS NULL OR claimed_until <= ?1)"
            ),
            rusqlite::params![now, now + FIRST_ATTEMPT_LEASE_SECS, id],
        )? == 1;
        if claimed {
            if let Some(report) = report(conn, id)? {
                reports.push(report);
            }
        }
    }
    Ok(reports)
}

/// The notifications still owed a first post that the retry sweep will not
/// make: no outcome is recorded for them (`pending`), and they are not the
/// sweep's, because the row was finished with retries off or they are off now
/// (`retry_enabled`). The line's agent has had [`FIRST_ATTEMPT_LEASE_SECS`]
/// from the end of sending to post; one whose line does not come back, or
/// whose relay was lost, is the supervisor's (`sms::delivery`).
const UNPOSTED: &str = "send_status NOT IN ('queued','sending') AND forwarding_status = 'pending' \
     AND (retry_eligible = 0 OR NOT ?2) AND first_seen_at <= ?3 \
     AND (claimed_until IS NULL OR claimed_until <= ?1)";

/// Oldest-first [`UNPOSTED`] notifications. Only a list: [`claim_unposted`]
/// decides who posts.
pub fn unposted(
    conn: &Connection,
    now: i64,
    retry_enabled: bool,
    limit: usize,
) -> BridgeResult<Vec<OutboxReport>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REPORT_COLUMNS} FROM sms_outbox WHERE {UNPOSTED} ORDER BY id ASC LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                now,
                retry_enabled,
                now - FIRST_ATTEMPT_LEASE_SECS,
                limit as i64
            ],
            report_row,
        )?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Takes the first-attempt lease on one [`UNPOSTED`] notification, so that a
/// returning agent ([`claim_unreported`]) does not post it too. `true` only
/// for the caller that took it.
pub fn claim_unposted(
    conn: &Connection,
    id: i64,
    now: i64,
    retry_enabled: bool,
) -> BridgeResult<bool> {
    Ok(conn.execute(
        &format!(
            "UPDATE sms_outbox SET attempt_count = MAX(attempt_count, 1), last_attempt_at = ?1, \
                                   claimed_until = ?4 \
             WHERE id = ?5 AND {UNPOSTED}"
        ),
        rusqlite::params![
            now,
            retry_enabled,
            now - FIRST_ATTEMPT_LEASE_SECS,
            now + FIRST_ATTEMPT_LEASE_SECS,
            id
        ],
    )? == 1)
}

/// Records the outcome of a notification's first attempt. Matches only a
/// still-`pending` row, so it never overwrites what the retry sweep recorded,
/// and releases the first-attempt lease.
pub fn update_first_attempt(conn: &Connection, a: &FirstAttempt) -> BridgeResult<()> {
    conn.execute(
        "UPDATE sms_outbox SET forwarding_status = ?1, forwarded_at = ?2, discord_status_code = ?3, \
                               last_error = ?4, claimed_until = NULL \
         WHERE id = ?5 AND forwarding_status = 'pending'",
        rusqlite::params![
            a.forwarding_status,
            a.forwarded_at,
            a.discord_status_code,
            a.last_error,
            a.id,
        ],
    )?;
    Ok(())
}

/// Oldest-first notifications awaiting (re)delivery. Only a list: the sweep
/// must still win `store::sms::claim_for_retry_in` before posting one.
pub fn candidates(conn: &Connection, now: i64, limit: usize) -> BridgeResult<Vec<OutboxReport>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REPORT_COLUMNS} FROM sms_outbox \
         WHERE retry_eligible = 1 AND send_status NOT IN {UNFINISHED} \
           AND forwarding_status IN ('pending','failed') \
           AND (claimed_until IS NULL OR claimed_until <= ?1) \
         ORDER BY id ASC LIMIT ?2"
    ))?;
    let rows = stmt
        .query_map(rusqlite::params![now, limit as i64], report_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::schema::init_schema;
    use crate::store::sms::{claim_for_retry_in, RetryTable};

    const NOW: i64 = 1_800_000_000;
    const ON: Forwarding = Forwarding {
        forward: true,
        retry_eligible: true,
    };

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn
    }

    fn new_sms(parts: u32, forwarding: Forwarding) -> NewOutboxSms {
        NewOutboxSms {
            module_id: "line-a".into(),
            destination: "+919000000001".into(),
            body: "Hello".into(),
            created_at: "2026-11-16T10:00:00+00:00".into(),
            transport: Transport::Vowifi,
            parts_total: parts,
            forwarding,
            status_reports: false,
            line_phone: None,
        }
    }

    fn done(id: i64, status: SendStatus, parts_sent: u32, forwarding: Forwarding) -> Completion {
        Completion {
            id,
            status,
            parts_sent,
            error: (status == SendStatus::Failed).then(|| "refused".to_string()),
            completed_at: "2026-11-16T10:01:00+00:00".into(),
            forwarding,
        }
    }

    fn row(conn: &Connection, id: i64) -> (String, u32, String, i64, Option<i64>) {
        conn.query_row(
            "SELECT send_status, parts_sent, forwarding_status, retry_eligible, claimed_until \
             FROM sms_outbox WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap()
    }

    #[test]
    fn ids_are_the_autoincrement_and_one_row_per_message() {
        let conn = db();
        let a = insert(&conn, &new_sms(3, ON)).unwrap();
        let b = insert(&conn, &new_sms(1, ON)).unwrap();
        assert_eq!(b, a + 1);
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM sms_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "a three-part message is still one row");
        assert_eq!(
            row(&conn, a),
            ("queued".into(), 0, "pending".into(), 0, None)
        );
    }

    #[test]
    fn a_queued_message_is_sending_from_its_first_part_on() {
        let conn = db();
        let id = insert(&conn, &new_sms(2, ON)).unwrap();
        assert_eq!(row(&conn, id).0, "queued");
        mark_sending(&conn, id).unwrap();
        assert_eq!(row(&conn, id).0, "sending");
        finish(&conn, &done(id, SendStatus::Sent, 2, ON), NOW).unwrap();
        mark_sending(&conn, id).unwrap();
        assert_eq!(
            row(&conn, id).0,
            "sent",
            "a finished message stays finished"
        );
    }

    #[test]
    fn a_message_given_up_while_still_queued_is_failed() {
        let conn = db();
        let id = insert(&conn, &new_sms(1, ON)).unwrap();
        assert!(finish(&conn, &done(id, SendStatus::Failed, 0, ON), NOW).unwrap());
        assert_eq!(row(&conn, id).0, "failed");
    }

    #[test]
    fn progress_only_rises_and_stops_at_the_outcome() {
        let conn = db();
        let id = insert(&conn, &new_sms(3, ON)).unwrap();
        record_progress(&conn, id, 2).unwrap();
        record_progress(&conn, id, 1).unwrap();
        assert_eq!(row(&conn, id).1, 2, "a late, lower count never lowers it");
        record_progress(&conn, id, 9).unwrap();
        assert_eq!(row(&conn, id).1, 3, "never above the total");
        assert!(finish(&conn, &done(id, SendStatus::Failed, 2, ON), NOW).unwrap());
        record_progress(&conn, id, 3).unwrap();
        assert_eq!(row(&conn, id).1, 2, "a finished message is not touched");
        assert!(!finish(&conn, &done(id, SendStatus::Sent, 3, ON), NOW).unwrap());
    }

    #[test]
    fn a_finished_message_becomes_deliverable_under_a_first_attempt_lease() {
        let conn = db();
        let id = insert(&conn, &new_sms(1, ON)).unwrap();
        assert!(
            candidates(&conn, NOW + 10_000, 10).unwrap().is_empty(),
            "an outcome that is not known yet is never posted"
        );
        finish(&conn, &done(id, SendStatus::Sent, 1, ON), NOW).unwrap();
        let (status, sent, fwd, eligible, lease) = row(&conn, id);
        assert_eq!(
            (status.as_str(), sent, fwd.as_str()),
            ("sent", 1, "pending")
        );
        assert_eq!(eligible, 1);
        assert_eq!(lease, Some(NOW + FIRST_ATTEMPT_LEASE_SECS));
        assert!(candidates(&conn, NOW, 10).unwrap().is_empty(), "leased");
        let after = candidates(&conn, NOW + FIRST_ATTEMPT_LEASE_SECS, 10).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].status, SendStatus::Sent);
        assert!(claim_for_retry_in(
            &conn,
            RetryTable::Outbox,
            id,
            NOW + FIRST_ATTEMPT_LEASE_SECS,
            60
        )
        .unwrap());
    }

    #[test]
    fn a_first_attempt_recorded_before_the_outcome_is_kept() {
        let conn = db();
        let id = insert(&conn, &new_sms(1, ON)).unwrap();
        update_first_attempt(
            &conn,
            &FirstAttempt {
                id,
                forwarding_status: "sent".into(),
                forwarded_at: Some("2026-11-16T10:01:01+00:00".into()),
                discord_status_code: Some(204),
                last_error: None,
            },
        )
        .unwrap();
        finish(&conn, &done(id, SendStatus::Sent, 1, ON), NOW).unwrap();
        let (_, _, fwd, _, lease) = row(&conn, id);
        assert_eq!(fwd, "sent");
        assert_eq!(lease, None);
        assert!(candidates(&conn, NOW + 10_000, 10).unwrap().is_empty());
    }

    #[test]
    fn without_a_webhook_the_notification_is_skipped() {
        let conn = db();
        let off = Forwarding::default();
        let id = insert(&conn, &new_sms(1, off)).unwrap();
        assert_eq!(row(&conn, id).2, "skipped");
        finish(&conn, &done(id, SendStatus::Sent, 1, off), NOW).unwrap();
        let (_, _, fwd, eligible, lease) = row(&conn, id);
        assert_eq!((fwd.as_str(), eligible, lease), ("skipped", 0, None));
    }

    #[test]
    fn a_restart_fails_only_this_lines_unfinished_messages() {
        let conn = db();
        let mine = insert(&conn, &new_sms(2, ON)).unwrap();
        mark_sending(&conn, mine).unwrap();
        record_progress(&conn, mine, 1).unwrap();
        let waiting = insert(&conn, &new_sms(1, ON)).unwrap();
        let finished = insert(&conn, &new_sms(1, ON)).unwrap();
        finish(&conn, &done(finished, SendStatus::Sent, 1, ON), NOW).unwrap();
        let mut other_line = new_sms(1, ON);
        other_line.module_id = "line-b".into();
        let other = insert(&conn, &other_line).unwrap();
        let mut other_transport = new_sms(1, ON);
        other_transport.transport = Transport::Volte;
        let volte = insert(&conn, &other_transport).unwrap();

        let reports = fail_interrupted(
            &conn,
            "line-a",
            Transport::Vowifi,
            "2026-11-16T11:00:00+00:00",
            ON,
            NOW,
        )
        .unwrap();
        assert_eq!(reports.len(), 2, "sending and still queued alike");
        let r = &reports[0];
        assert_eq!(r.id, mine);
        assert_eq!(r.status, SendStatus::Failed);
        assert_eq!((r.parts_sent, r.parts_total), (1, 2));
        assert_eq!(r.error.as_deref(), Some(INTERRUPTED_ERROR));
        assert_eq!(reports[1].id, waiting);
        assert_eq!(reports[1].status, SendStatus::Failed);
        assert_eq!(row(&conn, other).0, "queued");
        assert_eq!(row(&conn, volte).0, "queued");
        assert_eq!(row(&conn, finished).0, "sent");
    }

    fn attempts(conn: &Connection, id: i64) -> i64 {
        conn.query_row(
            "SELECT attempt_count FROM sms_outbox WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// The bridge's own start fails what every line left `queued` or
    /// `sending`, its own line or not, and leaves each notification for
    /// whoever posts it first.
    #[test]
    fn a_bridge_restart_fails_every_unfinished_message_unclaimed() {
        let conn = db();
        let a = insert(&conn, &new_sms(3, ON)).unwrap();
        mark_sending(&conn, a).unwrap();
        record_progress(&conn, a, 2).unwrap();
        let mut gone = new_sms(1, ON);
        gone.module_id = "removed-line".into();
        gone.transport = Transport::Volte;
        let b = insert(&conn, &gone).unwrap();
        assert_eq!(row(&conn, b).0, "queued", "never got its turn");
        let finished = insert(&conn, &new_sms(1, ON)).unwrap();
        finish(&conn, &done(finished, SendStatus::Sent, 1, ON), NOW).unwrap();

        let n = fail_unfinished(&conn, "2026-11-16T11:00:00+00:00", ON, NOW).unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            row(&conn, a),
            ("failed".into(), 2, "pending".into(), 1, None),
            "progress kept, notification unclaimed"
        );
        assert_eq!(attempts(&conn, a), 0);
        let r = report(&conn, a).unwrap().unwrap();
        assert_eq!(r.error.as_deref(), Some(INTERRUPTED_ERROR));
        assert_eq!(r.completed_at, "2026-11-16T11:00:00+00:00");
        assert_eq!(row(&conn, b).0, "failed");
        assert_eq!(row(&conn, finished).0, "sent");

        // A line that never comes back is the retry sweep's.
        let due: Vec<i64> = candidates(&conn, NOW, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(due, vec![a, b]);
        // Nothing is left for an agent to fail.
        assert!(
            fail_interrupted(&conn, "line-a", Transport::Vowifi, "x", ON, NOW)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_bridge_restart_without_a_webhook_skips_the_notification() {
        let conn = db();
        let id = insert(&conn, &new_sms(1, ON)).unwrap();
        let off = Forwarding::default();
        fail_unfinished(&conn, "2026-11-16T11:00:00+00:00", off, NOW).unwrap();
        assert_eq!(
            row(&conn, id),
            ("failed".into(), 0, "skipped".into(), 0, None)
        );
    }

    /// The returning line's agent claims its own unposted notifications once,
    /// with the first-attempt lease, and never one the sweep holds.
    #[test]
    fn a_returning_agent_claims_its_lines_unreported_outcomes_once() {
        let conn = db();
        let mine = insert(&conn, &new_sms(2, ON)).unwrap();
        let swept = insert(&conn, &new_sms(1, ON)).unwrap();
        let mut other_line = new_sms(1, ON);
        other_line.module_id = "line-b".into();
        let other = insert(&conn, &other_line).unwrap();
        fail_unfinished(&conn, "2026-11-16T11:00:00+00:00", ON, NOW).unwrap();
        // Finished normally after the restart: its first attempt is its own.
        let later = insert(&conn, &new_sms(1, ON)).unwrap();
        finish(&conn, &done(later, SendStatus::Sent, 1, ON), NOW).unwrap();
        assert!(claim_for_retry_in(&conn, RetryTable::Outbox, swept, NOW, 60).unwrap());

        let claimed = claim_unreported(&conn, "line-a", Transport::Vowifi, NOW + 1).unwrap();
        let ids: Vec<i64> = claimed.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![mine]);
        assert_eq!(claimed[0].status, SendStatus::Failed);
        assert_eq!(claimed[0].parts_total, 2);
        assert_eq!(attempts(&conn, mine), 1);
        assert_eq!(
            row(&conn, mine).4,
            Some(NOW + 1 + FIRST_ATTEMPT_LEASE_SECS),
            "the first-attempt lease"
        );
        assert_eq!(attempts(&conn, other), 0, "another line's is not touched");

        assert!(
            claim_unreported(&conn, "line-a", Transport::Vowifi, NOW + 2)
                .unwrap()
                .is_empty()
        );
        // And the sweep cannot take the claimed one during the lease.
        assert!(!claim_for_retry_in(&conn, RetryTable::Outbox, mine, NOW + 2, 60).unwrap());
    }
}
