use crate::error::{BridgeError, BridgeResult};
use rusqlite::Connection;

const SCHEMA_VERSION: &str = "9";

/// Connection settings, applied on every open.
const PRAGMAS_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous  = NORMAL;
PRAGMA foreign_keys = OFF;
"#;

/// The schema version that renamed `sms` to `sms_inbox`.
const SMS_INBOX_SINCE: u32 = 7;

/// The v1 schema, which every migration below starts from. Not applied to a
/// store at [`SMS_INBOX_SINCE`] or later: v7 renamed its `sms` table to
/// `sms_inbox`, so running it there would bring back an empty `sms` beside it.
const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous  = NORMAL;
PRAGMA foreign_keys = OFF;

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', '1');

CREATE TABLE IF NOT EXISTS calls (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    module_id         TEXT    NOT NULL,
    caller_id         TEXT    NOT NULL DEFAULT '',
    started_at        TEXT    NOT NULL,
    duration_seconds  REAL    NOT NULL DEFAULT 0.0,
    status            TEXT    NOT NULL CHECK (status IN ('answered','missed','failed')),
    sip_destination   TEXT    NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_calls_started_at ON calls(started_at);
CREATE INDEX IF NOT EXISTS idx_calls_module     ON calls(module_id);
CREATE INDEX IF NOT EXISTS idx_calls_status     ON calls(status);

CREATE TABLE IF NOT EXISTS sms (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    module_id           TEXT    NOT NULL,
    sender              TEXT    NOT NULL,
    body                TEXT    NOT NULL,
    received_at         TEXT    NOT NULL,
    forwarding_status   TEXT    NOT NULL CHECK (forwarding_status IN ('pending','sent','failed','skipped')),
    forwarded_at        TEXT,
    discord_status_code INTEGER
);

CREATE INDEX IF NOT EXISTS idx_sms_received_at ON sms(received_at);
CREATE INDEX IF NOT EXISTS idx_sms_module      ON sms(module_id);
CREATE INDEX IF NOT EXISTS idx_sms_status      ON sms(forwarding_status);

CREATE VIEW IF NOT EXISTS recent_calls AS
    SELECT id, module_id, caller_id, started_at, duration_seconds, status, sip_destination
    FROM calls
    ORDER BY id DESC
    LIMIT 200;

CREATE VIEW IF NOT EXISTS recent_sms AS
    SELECT id, module_id, sender, body, received_at, forwarding_status, forwarded_at, discord_status_code
    FROM sms
    ORDER BY id DESC
    LIMIT 200;
"#;

const SCHEMA_V2_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS card_slots (
    slot          INTEGER PRIMARY KEY,
    imei          TEXT    NOT NULL UNIQUE,
    usb_serial    TEXT    NOT NULL DEFAULT '',
    registered_at TEXT    NOT NULL
);

CREATE TABLE IF NOT EXISTS card_mode_prefs (
    slot  INTEGER PRIMARY KEY REFERENCES card_slots(slot),
    mode  TEXT    NOT NULL CHECK (mode IN ('2g','3g','4g','auto'))
);
"#;

/// Adds `transport` to `calls`/`sms` so VoWiFi call/SMS records (specs/014)
/// can share the same tables as circuit-switched ones. `DEFAULT 'cs'` is what
/// backfills every pre-existing row for free — accurate by construction,
/// since the VoWiFi path has never written a row before this migration
/// exists. Views are dropped and recreated rather than left alone because
/// `CREATE VIEW IF NOT EXISTS` would otherwise pin them to the pre-v3 column
/// list forever.
const SCHEMA_V3_SQL: &str = r#"
ALTER TABLE calls ADD COLUMN transport TEXT NOT NULL DEFAULT 'cs'
    CHECK (transport IN ('cs','vowifi'));
ALTER TABLE sms   ADD COLUMN transport TEXT NOT NULL DEFAULT 'cs'
    CHECK (transport IN ('cs','vowifi'));

CREATE INDEX IF NOT EXISTS idx_calls_transport ON calls(transport);
CREATE INDEX IF NOT EXISTS idx_sms_transport   ON sms(transport);

DROP VIEW IF EXISTS recent_calls;
CREATE VIEW recent_calls AS
    SELECT id, module_id, caller_id, started_at, duration_seconds, status, sip_destination, transport
    FROM calls
    ORDER BY id DESC
    LIMIT 200;

DROP VIEW IF EXISTS recent_sms;
CREATE VIEW recent_sms AS
    SELECT id, module_id, sender, body, received_at, forwarding_status, forwarded_at, discord_status_code, transport
    FROM sms
    ORDER BY id DESC
    LIMIT 200;
"#;

/// Adds `'volte'` to the `transport` CHECK on `calls` and `sms`. The v3
/// constraint listed only `('cs','vowifi')`, so the host-side LTE path
/// (specs/017) could not record a single call or text — every insert failed
/// the check silently, surfaced only once a live text was actually delivered
/// over the modem route.
///
/// SQLite cannot alter a column CHECK in place, so each table is rebuilt: a new
/// table with the widened constraint, the rows copied across, the old one
/// dropped, the new one renamed. Foreign keys are already `OFF` (set in
/// `SCHEMA_SQL`) and nothing references these two tables, so the rebuild is
/// safe. Indexes and views are recreated to match.
const SCHEMA_V4_SQL: &str = r#"
-- Drop the dependent views first: SQLite validates a view against its base
-- table during the table rebuild below, and would fail on the dropped `calls`.
DROP VIEW IF EXISTS recent_calls;
DROP VIEW IF EXISTS recent_sms;

CREATE TABLE calls_v4 (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    module_id         TEXT    NOT NULL,
    caller_id         TEXT    NOT NULL DEFAULT '',
    started_at        TEXT    NOT NULL,
    duration_seconds  REAL    NOT NULL DEFAULT 0.0,
    status            TEXT    NOT NULL CHECK (status IN ('answered','missed','failed')),
    sip_destination   TEXT    NOT NULL DEFAULT '',
    transport         TEXT    NOT NULL DEFAULT 'cs' CHECK (transport IN ('cs','vowifi','volte'))
);
INSERT INTO calls_v4 (id, module_id, caller_id, started_at, duration_seconds, status, sip_destination, transport)
    SELECT id, module_id, caller_id, started_at, duration_seconds, status, sip_destination, transport FROM calls;
DROP TABLE calls;
ALTER TABLE calls_v4 RENAME TO calls;

CREATE INDEX IF NOT EXISTS idx_calls_started_at ON calls(started_at);
CREATE INDEX IF NOT EXISTS idx_calls_module     ON calls(module_id);
CREATE INDEX IF NOT EXISTS idx_calls_status     ON calls(status);
CREATE INDEX IF NOT EXISTS idx_calls_transport  ON calls(transport);

CREATE TABLE sms_v4 (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    module_id           TEXT    NOT NULL,
    sender              TEXT    NOT NULL,
    body                TEXT    NOT NULL,
    received_at         TEXT    NOT NULL,
    forwarding_status   TEXT    NOT NULL CHECK (forwarding_status IN ('pending','sent','failed','skipped')),
    forwarded_at        TEXT,
    discord_status_code INTEGER,
    transport           TEXT    NOT NULL DEFAULT 'cs' CHECK (transport IN ('cs','vowifi','volte'))
);
INSERT INTO sms_v4 (id, module_id, sender, body, received_at, forwarding_status, forwarded_at, discord_status_code, transport)
    SELECT id, module_id, sender, body, received_at, forwarding_status, forwarded_at, discord_status_code, transport FROM sms;
DROP TABLE sms;
ALTER TABLE sms_v4 RENAME TO sms;

CREATE INDEX IF NOT EXISTS idx_sms_received_at ON sms(received_at);
CREATE INDEX IF NOT EXISTS idx_sms_module      ON sms(module_id);
CREATE INDEX IF NOT EXISTS idx_sms_status      ON sms(forwarding_status);
CREATE INDEX IF NOT EXISTS idx_sms_transport   ON sms(transport);

CREATE VIEW recent_calls AS
    SELECT id, module_id, caller_id, started_at, duration_seconds, status, sip_destination, transport
    FROM calls
    ORDER BY id DESC
    LIMIT 200;

CREATE VIEW recent_sms AS
    SELECT id, module_id, sender, body, received_at, forwarding_status, forwarded_at, discord_status_code, transport
    FROM sms
    ORDER BY id DESC
    LIMIT 200;
"#;

/// Delivery tracking for SMS Discord notifications (specs/121-sms-alert-retry).
/// Adds the retry state (`attempt_count`, `last_attempt_at`, `last_error`,
/// `first_seen_at`), a cross-process lease (`claimed_until`) and the
/// `retry_eligible` flag, and widens the `forwarding_status` CHECK with
/// `'abandoned'`. Rebuilt rather than altered because SQLite cannot change a
/// CHECK in place (same pattern as v4). Every pre-existing row keeps
/// `retry_eligible = 0`, so history is never replayed to Discord.
const SCHEMA_V5_SQL: &str = r#"
DROP VIEW IF EXISTS recent_sms;

CREATE TABLE sms_v5 (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    module_id           TEXT    NOT NULL,
    sender              TEXT    NOT NULL,
    body                TEXT    NOT NULL,
    received_at         TEXT    NOT NULL,
    forwarding_status   TEXT    NOT NULL CHECK (forwarding_status IN ('pending','sent','failed','skipped','abandoned')),
    forwarded_at        TEXT,
    discord_status_code INTEGER,
    transport           TEXT    NOT NULL DEFAULT 'cs' CHECK (transport IN ('cs','vowifi','volte')),
    attempt_count       INTEGER NOT NULL DEFAULT 0,
    last_attempt_at     INTEGER,
    last_error          TEXT,
    first_seen_at       INTEGER NOT NULL DEFAULT 0,
    claimed_until       INTEGER,
    retry_eligible      INTEGER NOT NULL DEFAULT 0
);
INSERT INTO sms_v5 (id, module_id, sender, body, received_at, forwarding_status, forwarded_at, discord_status_code, transport, first_seen_at, retry_eligible)
    SELECT id, module_id, sender, body, received_at, forwarding_status, forwarded_at, discord_status_code, transport, CAST(strftime('%s','now') AS INTEGER), 0 FROM sms;
DROP TABLE sms;
ALTER TABLE sms_v5 RENAME TO sms;

CREATE INDEX IF NOT EXISTS idx_sms_received_at ON sms(received_at);
CREATE INDEX IF NOT EXISTS idx_sms_module      ON sms(module_id);
CREATE INDEX IF NOT EXISTS idx_sms_status      ON sms(forwarding_status);
CREATE INDEX IF NOT EXISTS idx_sms_transport   ON sms(transport);
CREATE INDEX IF NOT EXISTS idx_sms_retry       ON sms(retry_eligible, forwarding_status, claimed_until);

CREATE VIEW recent_sms AS
    SELECT id, module_id, sender, body, received_at, forwarding_status, forwarded_at, discord_status_code, transport,
           attempt_count, last_attempt_at, last_error, first_seen_at, claimed_until, retry_eligible
    FROM sms
    ORDER BY id DESC
    LIMIT 200;
"#;

/// Management web UI (specs/122-management-webui): call direction and
/// per-call quality on `calls`, plus the `events` timeline.
///
/// Every earlier row backfills as `'unknown'`, not `'inbound'`: the
/// circuit-switched worker and the VoWiFi/VoLTE IMS agent both recorded calls
/// this bridge placed, with the dialled number in `caller_id`, and nothing
/// stored says which rows those were. Claiming them inbound would count old
/// outbound calls as received ones. Every row written from now on names its
/// direction explicitly. The view is recreated for the same reason v3/v4
/// recreated it.
const SCHEMA_V6_SQL: &str = r#"
ALTER TABLE calls ADD COLUMN direction TEXT NOT NULL DEFAULT 'unknown'
    CHECK (direction IN ('inbound','outbound','unknown'));
ALTER TABLE calls ADD COLUMN loss_percent REAL;
ALTER TABLE calls ADD COLUMN jitter_ms    REAL;
ALTER TABLE calls ADD COLUMN rtt_ms       REAL;

CREATE INDEX IF NOT EXISTS idx_calls_direction ON calls(direction);

CREATE TABLE IF NOT EXISTS events (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    at               TEXT    NOT NULL,
    module_id        TEXT,
    kind             TEXT    NOT NULL,
    severity         TEXT    NOT NULL CHECK (severity IN ('info','warning','critical')),
    detail           TEXT    NOT NULL DEFAULT '',
    raise_id         INTEGER,
    duration_seconds REAL
);
CREATE INDEX IF NOT EXISTS idx_events_at     ON events(at);
CREATE INDEX IF NOT EXISTS idx_events_module ON events(module_id);

DROP VIEW IF EXISTS recent_calls;
CREATE VIEW recent_calls AS
    SELECT id, module_id, caller_id, started_at, duration_seconds, status, sip_destination, transport,
           direction, loss_percent, jitter_ms, rtt_ms
    FROM calls
    ORDER BY id DESC
    LIMIT 200;
"#;

/// SMS this bridge sends (the web UI's "Send SMS" on an IMS line): one row per
/// message, however many parts it was split into. Received texts move to
/// `sms_inbox` beside it, and `recent_sms` lists both.
///
/// Modelled on `sms` (now `sms_inbox`) with what sending needs instead of receiving:
/// `destination` for `sender`, `created_at` (when the line queued it) for
/// `received_at`, the message's own outcome (`send_status`, `send_error`,
/// `completed_at`) and its part counters. `send_status` is `queued` while the
/// line's agent holds the message with no part sent yet (it waits its turn
/// behind earlier messages' parts), `sending` from its first part on, then
/// `sent` or `failed`. `parts_sent` counts parts the
/// service centre confirmed; a resent part counts once.
///
/// The Discord notification of the outcome is tracked exactly as for a received
/// text (specs/121-sms-alert-retry): the same `forwarding_status` values, lease
/// and retry columns. `retry_eligible` stays 0 while the message is still being
/// sent, so the retry sweep never posts an outcome that is not known yet.
const SCHEMA_V7_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS sms_outbox (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    module_id           TEXT    NOT NULL,
    destination         TEXT    NOT NULL,
    body                TEXT    NOT NULL,
    created_at          TEXT    NOT NULL,
    transport           TEXT    NOT NULL CHECK (transport IN ('cs','vowifi','volte')),
    parts_total         INTEGER NOT NULL CHECK (parts_total >= 1),
    parts_sent          INTEGER NOT NULL DEFAULT 0 CHECK (parts_sent >= 0),
    send_status         TEXT    NOT NULL DEFAULT 'queued' CHECK (send_status IN ('queued','sending','sent','failed')),
    send_error          TEXT,
    completed_at        TEXT,
    forwarding_status   TEXT    NOT NULL DEFAULT 'pending' CHECK (forwarding_status IN ('pending','sent','failed','skipped','abandoned')),
    forwarded_at        TEXT,
    discord_status_code INTEGER,
    attempt_count       INTEGER NOT NULL DEFAULT 0,
    last_attempt_at     INTEGER,
    last_error          TEXT,
    first_seen_at       INTEGER NOT NULL DEFAULT 0,
    claimed_until       INTEGER,
    retry_eligible      INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_sms_outbox_created_at ON sms_outbox(created_at);
CREATE INDEX IF NOT EXISTS idx_sms_outbox_module     ON sms_outbox(module_id);
CREATE INDEX IF NOT EXISTS idx_sms_outbox_send       ON sms_outbox(send_status);
CREATE INDEX IF NOT EXISTS idx_sms_outbox_retry      ON sms_outbox(retry_eligible, forwarding_status, claimed_until);

-- Received texts: `sms` becomes `sms_inbox`, its indexes renamed to match.
-- SQLite cannot rename an index, so each is dropped and created again; the
-- view goes first so the rename has nothing to rewrite. Renamed in legacy
-- mode, which renames the table only: the modern one also re-checks every
-- other view in the schema, so an unrelated view that no longer compiles
-- would stop the whole upgrade.
DROP VIEW IF EXISTS recent_sms;
DROP INDEX IF EXISTS idx_sms_received_at;
DROP INDEX IF EXISTS idx_sms_module;
DROP INDEX IF EXISTS idx_sms_status;
DROP INDEX IF EXISTS idx_sms_transport;
DROP INDEX IF EXISTS idx_sms_retry;
PRAGMA legacy_alter_table = ON;
ALTER TABLE sms RENAME TO sms_inbox;
PRAGMA legacy_alter_table = OFF;
CREATE INDEX IF NOT EXISTS idx_sms_inbox_received_at ON sms_inbox(received_at);
CREATE INDEX IF NOT EXISTS idx_sms_inbox_module      ON sms_inbox(module_id);
CREATE INDEX IF NOT EXISTS idx_sms_inbox_status      ON sms_inbox(forwarding_status);
CREATE INDEX IF NOT EXISTS idx_sms_inbox_transport   ON sms_inbox(transport);
CREATE INDEX IF NOT EXISTS idx_sms_inbox_retry       ON sms_inbox(retry_eligible, forwarding_status, claimed_until);

-- The 200 latest SMS of both kinds. `direction` says which table a row is
-- from (`id` is unique only within it); `contact` is the sender of a received
-- text or the recipient of a sent one, `timestamp` when it was received or
-- queued.
CREATE VIEW recent_sms AS
    SELECT direction, id, module_id, contact, body, timestamp, forwarding_status, forwarded_at,
           discord_status_code, transport, attempt_count, last_attempt_at, last_error,
           first_seen_at, claimed_until, retry_eligible
    FROM (
        SELECT 'inbound' AS direction, id, module_id, sender AS contact, body,
               received_at AS timestamp, forwarding_status, forwarded_at, discord_status_code,
               transport, attempt_count, last_attempt_at, last_error, first_seen_at,
               claimed_until, retry_eligible
        FROM sms_inbox
        UNION ALL
        SELECT 'outbound', id, module_id, destination, body,
               created_at, forwarding_status, forwarded_at, discord_status_code,
               transport, attempt_count, last_attempt_at, last_error, first_seen_at,
               claimed_until, retry_eligible
        FROM sms_outbox
    )
    ORDER BY timestamp DESC, id DESC
    LIMIT 200;
"#;

/// Delivery reports for SMS this bridge sends (`[sms].request_status_reports`,
/// `store::sms_delivery`).
///
/// On `sms_outbox`: `delivery_status` is `NULL` for a message sent without
/// asking for reports, `pending` until the first report on it arrives,
/// `in_delivery` after, and the settled outcome at the end (`delivered`,
/// `partially_delivered`, `undelivered`, `unknown`); `parts_delivered` is how
/// many parts were reported delivered, `delivery_settled_at` when it settled.
/// The `delivery_notice_*` columns track the Discord notification of the
/// settled outcome; it is abandoned counting from `delivery_settled_at`, and a
/// message still being sent waits for its reports counting from `created_at`.
/// `line_phone` is the sending line's own number as its IMS agent knew it
/// (`P-Associated-URI`), for the notifications' `Phone` field when `msisdn`
/// is not configured.
///
/// `sms_outbox_parts` holds one row per part sent, from its first
/// submission, with the TP-MR a report names it by, so a report that
/// overtakes the part's RP-ACK still finds it. `accepted_at` is `NULL` until
/// the service centre is known to have taken the part (its RP-ACK, or a
/// report on it); only a taken part is waited for. `waiting_since` is when
/// it was first sent, then when it was taken, then its latest interim
/// report: `[sms].status_report_timeout_sec` counts from it. The rows exist
/// only while their message awaits reports and are deleted when it settles.
const SCHEMA_V8_SQL: &str = r#"
ALTER TABLE sms_outbox ADD COLUMN delivery_status TEXT
    CHECK (delivery_status IN ('pending','in_delivery','delivered','partially_delivered','undelivered','unknown'));
ALTER TABLE sms_outbox ADD COLUMN parts_delivered INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sms_outbox ADD COLUMN delivery_settled_at TEXT;
ALTER TABLE sms_outbox ADD COLUMN delivery_notice_status TEXT
    CHECK (delivery_notice_status IN ('pending','sent','failed','skipped','abandoned'));
ALTER TABLE sms_outbox ADD COLUMN delivery_notice_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sms_outbox ADD COLUMN delivery_notice_last_attempt INTEGER;
ALTER TABLE sms_outbox ADD COLUMN delivery_notice_claimed_until INTEGER;
ALTER TABLE sms_outbox ADD COLUMN line_phone TEXT;
CREATE INDEX IF NOT EXISTS idx_sms_outbox_delivery ON sms_outbox(delivery_status);
CREATE INDEX IF NOT EXISTS idx_sms_outbox_delivery_notice ON sms_outbox(delivery_notice_status);

CREATE TABLE IF NOT EXISTS sms_outbox_parts (
    outbox_id     INTEGER NOT NULL REFERENCES sms_outbox(id),
    part          INTEGER NOT NULL CHECK (part >= 1),
    tp_mr         INTEGER NOT NULL CHECK (tp_mr BETWEEN 0 AND 255),
    accepted_at   INTEGER,
    waiting_since INTEGER NOT NULL,
    status        TEXT    NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','delivered','undelivered')),
    tp_status     INTEGER,
    reported_at   INTEGER,
    PRIMARY KEY (outbox_id, part)
);
CREATE INDEX IF NOT EXISTS idx_sms_outbox_parts_tp_mr ON sms_outbox_parts(tp_mr, status);
"#;

/// v9 (PR review, 2026-11-29), so that a delivery report on one message is
/// never matched to a newer one that reused its TP-MR (`store::sms_delivery`):
///
/// - `sms_outbox_parts.sent_at`, when the part was first sent (Unix seconds),
///   kept as `waiting_since` moves on. A report whose TP-SCTS is well before
///   it is on an older message. `NULL` where it is not known: a row the
///   RP-ACK made, and one taken before v9. A part not yet taken still has its
///   first send in `waiting_since`, so it is copied from there.
/// - `sms_report_fingerprints`, one row per final report recorded: the line,
///   TP-MR, recipient as reported, and TP-SCTS. A repeat of a report is the
///   same in all four and matches nothing. Kept for
///   `[sms].status_report_timeout_sec` from `recorded_at`.
const SCHEMA_V9_SQL: &str = r#"
ALTER TABLE sms_outbox_parts ADD COLUMN sent_at INTEGER;
UPDATE sms_outbox_parts SET sent_at = waiting_since WHERE accepted_at IS NULL;

CREATE TABLE IF NOT EXISTS sms_report_fingerprints (
    module_id    TEXT    NOT NULL,
    transport    TEXT    NOT NULL,
    tp_mr        INTEGER NOT NULL CHECK (tp_mr BETWEEN 0 AND 255),
    recipient    TEXT    NOT NULL,
    sc_timestamp INTEGER NOT NULL,
    recorded_at  INTEGER NOT NULL,
    PRIMARY KEY (module_id, transport, tp_mr, recipient, sc_timestamp)
);
CREATE INDEX IF NOT EXISTS idx_sms_report_fingerprints_recorded_at
    ON sms_report_fingerprints(recorded_at);
"#;

/// Every migration, in order: `(from_version, to_version, sql)`.
///
/// To add one: append `SCHEMA_V<N+1>_SQL`, add a row here, and bump
/// [`SCHEMA_VERSION`]. The loop in [`init_schema`] applies whichever subset an
/// existing database needs, so a fresh database (which `SCHEMA_SQL` creates at
/// v1) and one upgraded across several releases converge on the same shape.
const MIGRATIONS: &[(&str, &str, &str)] = &[
    ("1", "2", SCHEMA_V2_SQL),
    ("2", "3", SCHEMA_V3_SQL),
    ("3", "4", SCHEMA_V4_SQL),
    ("4", "5", SCHEMA_V5_SQL),
    ("5", "6", SCHEMA_V6_SQL),
    ("6", "7", SCHEMA_V7_SQL),
    ("7", "8", SCHEMA_V8_SQL),
    ("8", "9", SCHEMA_V9_SQL),
];

fn read_version(conn: &Connection) -> BridgeResult<String> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'schema_version'",
        [],
        |row| row.get(0),
    )
    .map_err(|e| BridgeError::Store(format!("failed to read schema_version: {e}")))
}

pub fn init_schema(conn: &Connection) -> BridgeResult<()> {
    conn.execute_batch(PRAGMAS_SQL)
        .map_err(|e| BridgeError::Store(format!("failed to configure the store: {e}")))?;
    // The v1 schema goes onto a new database, and onto one from before v7 as
    // it always has (each statement is `IF NOT EXISTS` / `OR IGNORE`, so it
    // only fills in what is missing). From v7 on it would bring back the
    // `sms` table that v7 renamed (see `SCHEMA_SQL`), so it is skipped.
    let has_meta: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| BridgeError::Store(format!("failed to inspect schema: {e}")))?;
    // A `meta` without its version row is a v1 schema cut short: let the v1
    // statements finish it.
    let renamed_sms = has_meta
        && read_version(conn)
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v >= SMS_INBOX_SINCE);
    if !renamed_sms {
        conn.execute_batch(SCHEMA_SQL)
            .map_err(|e| BridgeError::Store(format!("failed to initialize schema: {e}")))?;
    }

    let mut version = read_version(conn)?;

    // Applied in order, each stepping the recorded version by one. A table
    // rather than a chain of near-identical `if version == "N"` blocks: the
    // chain grew by ~10 lines per migration, and every one of those lines was
    // an opportunity to paste the wrong version number into the `UPDATE`.
    // Adding a migration is now one entry.
    //
    // Each step is one `BEGIN IMMEDIATE` transaction covering the DDL *and*
    // the version bump, with the version re-read once the write lock is held:
    // a process killed mid-rebuild leaves the old schema intact (SQLite DDL is
    // transactional), and two processes starting together cannot both run it.
    for (from, to, sql) in MIGRATIONS {
        if version != *from {
            continue;
        }
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| BridgeError::Store(format!("schema v{from}→v{to}: lock failed: {e}")))?;
        let step = (|| -> BridgeResult<String> {
            let current = read_version(conn)?;
            if current != *from {
                // Another process migrated while we waited for the lock.
                return Ok(current);
            }
            conn.execute_batch(sql).map_err(|e| {
                BridgeError::Store(format!("schema v{from}→v{to} migration failed: {e}"))
            })?;
            conn.execute(
                "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                [to],
            )
            .map_err(|e| BridgeError::Store(format!("failed to update schema_version: {e}")))?;
            Ok(to.to_string())
        })();
        match step {
            Ok(v) => {
                conn.execute_batch("COMMIT").map_err(|e| {
                    BridgeError::Store(format!("schema v{from}→v{to}: commit failed: {e}"))
                })?;
                version = v;
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
    }

    if version != SCHEMA_VERSION {
        return Err(BridgeError::Store(format!(
            "incompatible schema version: expected {SCHEMA_VERSION}, found {version}"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fresh_schema_is_current() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let ver: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        // Verify new tables exist
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM card_slots", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn test_v1_migrates_to_current() {
        let conn = Connection::open_in_memory().unwrap();
        // Bootstrap a v1 schema manually
        conn.execute_batch(SCHEMA_SQL).unwrap();
        // SCHEMA_SQL inserts version '1' — already at v1
        init_schema(&conn).unwrap();
        let ver: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        // Tables should exist after migration
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM card_mode_prefs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn test_v2_to_v3_backfills_existing_rows_as_cs() {
        let conn = Connection::open_in_memory().unwrap();
        // Bootstrap a v2 schema manually (v1 base + v2 migration), with rows
        // already present in calls/sms — the pre-existing-history scenario.
        conn.execute_batch(SCHEMA_SQL).unwrap();
        conn.execute_batch(SCHEMA_V2_SQL).unwrap();
        conn.execute(
            "UPDATE meta SET value = '2' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO calls (module_id, caller_id, started_at, duration_seconds, status, sip_destination)
             VALUES ('ec20-AAAAAA', '+15551234', '2026-01-01T00:00:00Z', 12.5, 'answered', '1001')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sms (module_id, sender, body, received_at, forwarding_status)
             VALUES ('ec20-AAAAAA', '+15551234', 'hi', '2026-01-01T00:00:00Z', 'sent')",
            [],
        )
        .unwrap();

        init_schema(&conn).unwrap();

        let ver: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);

        let call_transport: String = conn
            .query_row("SELECT transport FROM calls LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(call_transport, "cs");

        let sms_transport: String = conn
            .query_row("SELECT transport FROM sms_inbox LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sms_transport, "cs");

        let null_calls: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM calls WHERE transport IS NULL OR transport = ''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(null_calls, 0);

        // Views were recreated with the new column.
        let view_transport: String = conn
            .query_row("SELECT transport FROM recent_calls LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(view_transport, "cs");
    }

    #[test]
    fn test_vowifi_transport_accepted() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO calls (module_id, caller_id, started_at, duration_seconds, status, sip_destination, transport)
             VALUES ('ec20-AAAAAA', '+15551234', '2026-01-01T00:00:00Z', 5.0, 'answered', '1001', 'vowifi')",
            [],
        )
        .unwrap();
        let transport: String = conn
            .query_row("SELECT transport FROM calls LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(transport, "vowifi");
    }

    #[test]
    fn test_volte_transport_accepted_for_calls_and_sms() {
        // The v3 constraint listed only ('cs','vowifi'), so a VoLTE call or
        // text failed its insert silently. This is the exact insert that was
        // failing live — it must now succeed on both tables.
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO calls (module_id, caller_id, started_at, duration_seconds, status, sip_destination, transport)
             VALUES ('volte', '+919000000000', '2026-07-23T00:00:00Z', 5.0, 'answered', '1001', 'volte')",
            [],
        )
        .expect("a volte call must be recordable");
        conn.execute(
            "INSERT INTO sms_inbox (module_id, sender, body, received_at, forwarding_status, transport)
             VALUES ('volte', '+919000000000', 'Hello', '2026-07-23T00:00:00Z', 'sent', 'volte')",
            [],
        )
        .expect("a volte text must be recordable");
    }

    #[test]
    fn test_a_v3_store_that_rejected_volte_accepts_it_after_upgrade() {
        // Reproduces the deployed database: a v3 schema whose transport CHECK
        // excludes 'volte'. Before the upgrade the insert is refused; after
        // `init_schema` migrates it to v4 the same insert succeeds.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        conn.execute_batch(SCHEMA_V2_SQL).unwrap();
        conn.execute_batch(SCHEMA_V3_SQL).unwrap();
        conn.execute(
            "UPDATE meta SET value = '3' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();

        let refused = conn.execute(
            "INSERT INTO sms (module_id, sender, body, received_at, forwarding_status, transport)
             VALUES ('volte', '+919000000000', 'Hello', '2026-07-23T00:00:00Z', 'sent', 'volte')",
            [],
        );
        assert!(refused.is_err(), "the v3 constraint must reject 'volte'");

        init_schema(&conn).unwrap();

        conn.execute(
            "INSERT INTO sms_inbox (module_id, sender, body, received_at, forwarding_status, transport)
             VALUES ('volte', '+919000000000', 'Hello', '2026-07-23T00:00:00Z', 'sent', 'volte')",
            [],
        )
        .expect("after the v4 upgrade 'volte' must be accepted");
    }

    #[test]
    fn test_v5_to_v6_keeps_rows_and_adds_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        conn.execute_batch(SCHEMA_V2_SQL).unwrap();
        conn.execute_batch(SCHEMA_V3_SQL).unwrap();
        conn.execute_batch(SCHEMA_V4_SQL).unwrap();
        conn.execute_batch(SCHEMA_V5_SQL).unwrap();
        conn.execute(
            "UPDATE meta SET value = '5' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO calls (module_id, caller_id, started_at, duration_seconds, status, sip_destination, transport)
             VALUES ('ec20-AAAAAA', '+919000000001', '2026-01-01T00:00:00Z', 12.5, 'answered', '1001', 'vowifi')",
            [],
        )
        .unwrap();

        init_schema(&conn).unwrap();

        let (direction, loss, jitter, rtt): (String, Option<f64>, Option<f64>, Option<f64>) = conn
            .query_row(
                "SELECT direction, loss_percent, jitter_ms, rtt_ms FROM calls",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            direction, "unknown",
            "history from before direction was recorded must not be called inbound"
        );
        assert!(loss.is_none() && jitter.is_none() && rtt.is_none());

        let view_direction: String = conn
            .query_row("SELECT direction FROM recent_calls", [], |r| r.get(0))
            .unwrap();
        assert_eq!(view_direction, "unknown");

        let names: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for idx in ["idx_events_at", "idx_events_module", "idx_calls_direction"] {
            assert!(names.iter().any(|n| n == idx), "missing {idx}");
        }
        let events: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(events, 0);
    }

    #[test]
    fn test_v6_to_v7_adds_sms_outbox_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        for sql in [
            SCHEMA_V2_SQL,
            SCHEMA_V3_SQL,
            SCHEMA_V4_SQL,
            SCHEMA_V5_SQL,
            SCHEMA_V6_SQL,
        ] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute(
            "UPDATE meta SET value = '6' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sms (module_id, sender, body, received_at, forwarding_status, transport)
             VALUES ('line-a', '+919000000001', 'Hello', '2026-11-01T00:00:00Z', 'sent', 'vowifi')",
            [],
        )
        .unwrap();
        let refused = conn.execute("SELECT COUNT(*) FROM sms_outbox", []);
        assert!(refused.is_err(), "a v6 store has no outbox yet");

        init_schema(&conn).unwrap();

        let ver: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM sms_inbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 1, "received texts survive the rename");
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'sms%'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!tables.iter().any(|n| n == "sms"), "{tables:?}");
        let indexes: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'sms_inbox'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for idx in [
            "idx_sms_inbox_received_at",
            "idx_sms_inbox_module",
            "idx_sms_inbox_status",
            "idx_sms_inbox_transport",
            "idx_sms_inbox_retry",
        ] {
            assert!(
                indexes.iter().any(|n| n == idx),
                "missing {idx}: {indexes:?}"
            );
        }
        assert!(
            !indexes
                .iter()
                .any(|n| n.starts_with("idx_sms_") && !n.starts_with("idx_sms_inbox_")),
            "an index kept its old name: {indexes:?}"
        );

        conn.execute(
            "INSERT INTO sms_outbox (module_id, destination, body, created_at, transport, parts_total)
             VALUES ('line-a', '+919000000001', 'Hi', '2026-11-01T00:00:00Z', 'volte', 2)",
            [],
        )
        .unwrap();
        let (send, fwd, sent, eligible): (String, String, i64, i64) = conn
            .query_row(
                "SELECT send_status, forwarding_status, parts_sent, retry_eligible FROM sms_outbox",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (send.as_str(), fwd.as_str(), sent, eligible),
            ("queued", "pending", 0, 0)
        );
        assert!(
            conn.execute(
                "INSERT INTO sms_outbox (module_id, destination, body, created_at, transport, parts_total)
                 VALUES ('line-a', '+919000000001', 'Hi', '2026-11-01T00:00:00Z', 'volte', 0)",
                [],
            )
            .is_err(),
            "a message has at least one part"
        );
    }

    #[test]
    fn test_v7_to_v8_adds_delivery_tracking_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        for sql in [
            SCHEMA_V2_SQL,
            SCHEMA_V3_SQL,
            SCHEMA_V4_SQL,
            SCHEMA_V5_SQL,
            SCHEMA_V6_SQL,
            SCHEMA_V7_SQL,
        ] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute(
            "UPDATE meta SET value = '7' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sms_outbox (module_id, destination, body, created_at, transport, parts_total, \
                                     send_status, parts_sent)
             VALUES ('line-a', '+919000000001', 'Hi', '2026-11-01T00:00:00Z', 'volte', 1, 'sent', 1)",
            [],
        )
        .unwrap();

        init_schema(&conn).unwrap();

        let ver: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        let (status, delivered, settled): (Option<String>, i64, Option<String>) = conn
            .query_row(
                "SELECT delivery_status, parts_delivered, delivery_settled_at FROM sms_outbox",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (status, delivered, settled),
            (None, 0, None),
            "a message sent before v8 asked for no report"
        );
        assert!(
            conn.execute("UPDATE sms_outbox SET delivery_status = 'lost'", [])
                .is_err(),
            "only the known delivery states are stored"
        );
        conn.execute(
            "INSERT INTO sms_outbox_parts (outbox_id, part, tp_mr, accepted_at, waiting_since) \
             VALUES (1, 1, 255, NULL, 0)",
            [],
        )
        .expect("a part sent but not yet taken has no accepted_at");
        let parent: String = conn
            .query_row(
                "SELECT \"table\" || '.' || \"to\" FROM pragma_foreign_key_list('sms_outbox_parts')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parent, "sms_outbox.id", "a part row belongs to its message");
        assert!(
            conn.execute(
                "INSERT INTO sms_outbox_parts (outbox_id, part, tp_mr, accepted_at, waiting_since) \
                 VALUES (1, 2, 256, 0, 0)",
                [],
            )
            .is_err(),
            "a TP-MR is one octet"
        );
    }

    #[test]
    fn test_v8_to_v9_adds_sent_at_and_report_fingerprints() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        for sql in [
            SCHEMA_V2_SQL,
            SCHEMA_V3_SQL,
            SCHEMA_V4_SQL,
            SCHEMA_V5_SQL,
            SCHEMA_V6_SQL,
            SCHEMA_V7_SQL,
            SCHEMA_V8_SQL,
        ] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute(
            "UPDATE meta SET value = '8' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sms_outbox (module_id, destination, body, created_at, transport, parts_total, \
                                     send_status, parts_sent, delivery_status)
             VALUES ('line-a', '+919000000001', 'Hi', '2026-11-01T00:00:00Z', 'volte', 2, 'sending', 1, 'pending')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sms_outbox_parts (outbox_id, part, tp_mr, accepted_at, waiting_since) \
             VALUES (1, 1, 10, 500, 500), (1, 2, 11, NULL, 400)",
            [],
        )
        .unwrap();

        init_schema(&conn).unwrap();

        let ver: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, "9");
        let sent_at: Vec<Option<i64>> = conn
            .prepare("SELECT sent_at FROM sms_outbox_parts ORDER BY part")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            sent_at,
            [None, Some(400)],
            "a taken part's first send is not known; one not yet taken was sent at waiting_since"
        );
        let insert = "INSERT INTO sms_report_fingerprints \
                      (module_id, transport, tp_mr, recipient, sc_timestamp, recorded_at) \
                      VALUES ('line-a', 'volte', 10, '+919000000001', 1000, 2000)";
        conn.execute(insert, []).unwrap();
        assert!(
            conn.execute(insert, []).is_err(),
            "one fingerprint per report"
        );
    }

    #[test]
    fn test_restarting_on_a_v7_store_does_not_bring_back_sms() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        init_schema(&conn).unwrap();
        let old: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN \
                 ('sms', 'idx_sms_received_at', 'idx_sms_module', 'idx_sms_status', \
                  'idx_sms_transport', 'idx_sms_retry')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            old, 0,
            "the v1 schema must not run again on an existing store"
        );
    }

    #[test]
    fn test_recent_sms_lists_both_tables_newest_first() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO sms_inbox (module_id, sender, body, received_at, forwarding_status, transport)
             VALUES ('line-a', '+919000000001', 'oldest, received', '2026-11-16T10:00:00Z', 'sent', 'vowifi'),
                    ('line-a', '+919000000002', 'newest, received', '2026-11-16T10:02:00Z', 'skipped', 'vowifi');
             INSERT INTO sms_outbox (module_id, destination, body, created_at, transport, parts_total)
             VALUES ('line-b', '+919000000003', 'middle, sent', '2026-11-16T10:01:00Z', 'volte', 1);",
        )
        .unwrap();
        let rows: Vec<(String, String, String, String)> = conn
            .prepare("SELECT direction, contact, body, timestamp FROM recent_sms")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let summary: Vec<(&str, &str)> = rows
            .iter()
            .map(|(d, c, _, _)| (d.as_str(), c.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("inbound", "+919000000002"),
                ("outbound", "+919000000003"),
                ("inbound", "+919000000001"),
            ]
        );
        assert_eq!(rows[1].3, "2026-11-16T10:01:00Z", "created_at as timestamp");

        // At most 200 rows, the newest.
        for i in 0..250 {
            conn.execute(
                "INSERT INTO sms_outbox (module_id, destination, body, created_at, transport, parts_total)
                 VALUES ('line-b', '+919000000003', 'bulk', ?1, 'volte', 1)",
                [format!("2026-11-17T00:{:02}:{:02}Z", i / 60, i % 60)],
            )
            .unwrap();
        }
        let (n, oldest): (i64, String) = conn
            .query_row("SELECT COUNT(*), MIN(timestamp) FROM recent_sms", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(n, 200);
        assert_eq!(oldest, "2026-11-17T00:00:50Z");
    }
}
