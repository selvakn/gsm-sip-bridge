//! The supervisor's periodic pass over delivery reports of sent SMS
//! (`store::sms_delivery`): settles what timed out, and posts the Discord
//! notifications the line's Agent B does not.
//!
//! An outcome settled by a report (or by the end of sending with every report
//! in) is posted by Agent B, straight away, like the send outcome
//! (`sms::forward_delivery_notice`). This pass posts:
//!
//! - outcomes settled by timeout, and those it settles after a bridge restart;
//! - outcomes Agent B was handed but never posted: their claim ran out
//!   (the relay or Agent B failed);
//! - the first post of a send outcome the retry sweep will not make (retries
//!   off), when the line's agent has not posted it in time
//!   ([`post_unposted_outcomes`]);
//! - late retries of a failed post, every `retry_interval_sec` while
//!   `retry_enabled`, titled `[Late]`, until `retry_max_age_sec` after the
//!   message settled, when it is `abandoned`. With `retry_enabled` off a
//!   failed post stays `failed` and is never abandoned, as with the other SMS
//!   notifications.
//!
//! It runs in the supervisor because it must serve every line, including one
//! that never starts again. It claims each notification before posting it, as
//! the line's agent does, so the two never post the same one.
//!
//! Notifications are posted under the same gate as every other SMS
//! notification (`Forwarding::from_config`): SMS on and a webhook set;
//! otherwise every one not yet posted is marked `skipped`. Not
//! `[sms].request_status_reports`: that only decides whether new messages ask
//! for reports, and a message sent while it was on is reported, and
//! notified, after it is switched off.

use super::discord::{DiscordClient, PostError};
use crate::config::{AppConfig, SmsConfig};
use crate::control::protocol::{AgentKind, SmsOutcome};
use crate::error::BridgeResult;
use crate::observability::reporter::Reporter;
use crate::store::sms::SmsDirection;
use crate::store::sms_delivery::{self, DeliveryNotice, Settled};
use crate::store::sms_outbox::{self, FirstAttempt, OutboxReport};
use crate::store::Transport;
use rusqlite::Connection;
use std::collections::HashMap;
use std::time::Duration;

/// How often the pass runs: timeouts and leftovers need no more.
pub const PASS_INTERVAL: Duration = Duration::from_secs(60);

/// Notifications posted per pass, oldest first; a backlog drains over passes.
const NOTICE_BATCH: usize = 20;

/// What one pass needs from `[sms]`.
#[derive(Debug, Clone, Copy)]
pub struct PassSettings {
    pub timeout_secs: u64,
    /// SMS on and a webhook set, as for every SMS notification.
    pub notify: bool,
    pub retry_enabled: bool,
    pub retry_interval_secs: u64,
    pub max_age_secs: u64,
}

impl PassSettings {
    pub fn from_config(sms: &SmsConfig) -> Self {
        Self {
            timeout_secs: sms.status_report_timeout_sec,
            notify: crate::store::sms_outbox::Forwarding::from_config(sms).forward,
            retry_enabled: sms.retry_enabled,
            retry_interval_secs: sms.retry_interval_sec,
            max_age_secs: sms.retry_max_age_sec,
        }
    }
}

/// What a pass did, for the supervisor's log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassOutcome {
    pub settled: Vec<(i64, Settled)>,
    pub posted: Vec<i64>,
    pub failed: Vec<(i64, String)>,
    pub skipped: usize,
    pub abandoned: usize,
    /// Discord asked to slow down; the rest waits for the next pass.
    pub rate_limited: bool,
}

/// One pass. `post` sends one notification (`late` for a retry); it is only
/// called with `settings.notify` on.
pub fn pass(
    conn: &Connection,
    now: i64,
    settings: &PassSettings,
    post: &mut dyn FnMut(&DeliveryNotice, bool) -> Result<u16, PostError>,
) -> BridgeResult<PassOutcome> {
    let mut out = PassOutcome {
        settled: sms_delivery::expire(conn, now, settings.timeout_secs, settings.notify)?,
        ..PassOutcome::default()
    };
    if !settings.notify {
        out.skipped = sms_delivery::skip_notices(conn)?;
        return Ok(out);
    }
    // As for every other SMS notification, nothing is given up with retries
    // off: a failed post stays `failed`.
    if settings.retry_enabled {
        out.abandoned = sms_delivery::abandon_notices(conn, now, settings.max_age_secs)?;
    }
    let due = sms_delivery::due_notices(
        conn,
        now,
        settings.retry_enabled,
        settings.retry_interval_secs,
        NOTICE_BATCH,
    )?;
    for notice in due {
        if !sms_delivery::claim_notice(conn, notice.id, now)? {
            continue;
        }
        let result = post(&notice, notice.attempts > 0);
        sms_delivery::record_notice(conn, notice.id, result.is_ok(), now)?;
        match result {
            Ok(_) => out.posted.push(notice.id),
            Err(e) => {
                out.failed.push((notice.id, e.category()));
                if matches!(e, PostError::RateLimited { .. }) {
                    out.rate_limited = true;
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// The ID this pass reports to the daemon under. Not a line's: the daemon
/// keeps each line's supervisor record under the line's ID, and a second
/// reporter there would keep it looking alive and upset its replay tracking.
/// Each counted post names its own line.
pub const REPORTER_ID: &str = "sms-delivery-sweep";

/// Counts one send-outcome post in `gsm_sip_bridge_sms_forwarded_total`,
/// through `reporter` because this process serves no `/metrics`.
fn count_send_outcome(
    reporter: &Option<Reporter>,
    report: &OutboxReport,
    result: &Result<u16, PostError>,
) {
    super::report_outcome(
        &report.module_id,
        Transport::parse(&report.transport).unwrap_or(Transport::Vowifi),
        SmsDirection::Outbound,
        if result.is_ok() {
            SmsOutcome::Sent
        } else {
            SmsOutcome::Failed
        },
        reporter,
    );
}

/// What [`post_unposted_outcomes`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SendOutcomePosts {
    pub posted: Vec<i64>,
    pub failed: Vec<(i64, String)>,
}

/// Makes the first post of every send outcome nobody else will
/// (`store::sms_outbox::unposted`). Turning retries off stops later attempts,
/// not this one. A failed post is recorded `failed`.
pub fn post_unposted_outcomes(
    conn: &Connection,
    now: i64,
    settings: &PassSettings,
    post: &mut dyn FnMut(&OutboxReport) -> Result<u16, PostError>,
) -> BridgeResult<SendOutcomePosts> {
    let mut out = SendOutcomePosts::default();
    if !settings.notify {
        return Ok(out);
    }
    for report in sms_outbox::unposted(conn, now, settings.retry_enabled, NOTICE_BATCH)? {
        if !sms_outbox::claim_unposted(conn, report.id, now, settings.retry_enabled)? {
            continue;
        }
        let result = post(&report);
        sms_outbox::update_first_attempt(
            conn,
            &FirstAttempt {
                id: report.id,
                forwarding_status: if result.is_ok() { "sent" } else { "failed" }.to_string(),
                forwarded_at: Some(jiff::Timestamp::now().to_string()),
                discord_status_code: match &result {
                    Ok(code) => Some(i32::from(*code)),
                    Err(e) => e.status_code().map(i32::from),
                },
                last_error: result.as_ref().err().map(PostError::category),
            },
        )?;
        match result {
            Ok(_) => out.posted.push(report.id),
            Err(e) => {
                out.failed.push((report.id, e.category()));
                if matches!(e, PostError::RateLimited { .. }) {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Starts the pass on a thread of its own: at once, then every
/// [`PASS_INTERVAL`]. `runtime` runs the Discord posts; without it, or
/// without a client, notifications are left for a later start.
pub fn spawn(config: &AppConfig, runtime: Option<tokio::runtime::Handle>) {
    let settings = PassSettings::from_config(&config.sms);
    let db_path = config.sms.db_path.clone();
    let phones: HashMap<String, String> = crate::alerts::line_phone_map(config);
    let client = if settings.notify {
        match DiscordClient::new(
            config.sms.discord_webhook_url.clone(),
            crate::alerts::instance_label(&config.alerts),
        ) {
            Ok(client) => Some(client),
            Err(e) => {
                eprintln!("[supervise] no Discord client for SMS delivery notifications: {e}");
                None
            }
        }
    } else {
        None
    };
    let reporter = client.as_ref().map(|_| {
        Reporter::spawn(
            config.control.socket_path.clone(),
            AgentKind::Supervisor,
            REPORTER_ID.to_string(),
            Duration::from_secs(config.metrics.agent_report_interval_seconds),
        )
    });
    let spawned = std::thread::Builder::new()
        .name("sms-delivery-sweep".into())
        .spawn(move || loop {
            run_once(
                &db_path,
                &settings,
                client.as_ref(),
                runtime.as_ref(),
                &phones,
                &reporter,
            );
            std::thread::sleep(PASS_INTERVAL);
        });
    if let Err(e) = spawned {
        eprintln!("[supervise] could not start the SMS delivery-report sweep: {e}");
    }
}

fn run_once(
    db_path: &str,
    settings: &PassSettings,
    client: Option<&DiscordClient>,
    runtime: Option<&tokio::runtime::Handle>,
    phones: &HashMap<String, String>,
    reporter: &Option<Reporter>,
) {
    let conn = match Connection::open(db_path).and_then(|c| {
        c.busy_timeout(crate::store::BUSY_TIMEOUT)?;
        Ok(c)
    }) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[supervise] could not open the store for SMS delivery reports: {e}");
            return;
        }
    };
    let poster = client.zip(runtime);
    if settings.notify && poster.is_none() {
        // Configured, but nothing here can post: settle only, and leave the
        // notifications pending rather than skip them.
        if let Err(e) = sms_delivery::expire(
            &conn,
            jiff::Timestamp::now().as_second(),
            settings.timeout_secs,
            true,
        ) {
            eprintln!("[supervise] could not settle SMS delivery reports: {e}");
        }
        return;
    }
    let now = jiff::Timestamp::now().as_second();
    // Send outcomes before delivery outcomes, the order they happened in.
    let mut post_outcome = |report: &OutboxReport| -> Result<u16, PostError> {
        let Some((client, runtime)) = poster else {
            return Err(PostError::Unreachable("no Discord client".into()));
        };
        let phone = phones
            .get(&report.module_id)
            .map(String::as_str)
            .or(report.line_phone.as_deref());
        let result = runtime.block_on(client.forward_sms_report(report, phone, false));
        count_send_outcome(reporter, report, &result);
        result
    };
    match post_unposted_outcomes(&conn, now, settings, &mut post_outcome) {
        Ok(out) => {
            for id in &out.posted {
                println!("[supervise] sent SMS {id}: send outcome posted to Discord");
            }
            for (id, error) in &out.failed {
                eprintln!(
                    "[supervise] sent SMS {id}: posting the send outcome to Discord failed ({error})"
                );
            }
        }
        Err(e) => eprintln!("[supervise] could not post unsent SMS outcomes: {e}"),
    }
    let mut post = |notice: &DeliveryNotice, late: bool| -> Result<u16, PostError> {
        let Some((client, runtime)) = poster else {
            return Err(PostError::Unreachable("no Discord client".into()));
        };
        let phone = phone_for(phones, notice);
        runtime.block_on(client.forward_sms_delivery(notice, phone, late))
    };
    match pass(&conn, now, settings, &mut post) {
        Ok(out) => log(&out),
        Err(e) => eprintln!("[supervise] SMS delivery-report pass failed: {e}"),
    }
}

/// The `Phone` field of a notification: the line's configured `msisdn`
/// first, as for every alert; else the number the line's agent recorded with
/// the message from its registration.
fn phone_for<'a>(
    phones: &'a HashMap<String, String>,
    notice: &'a DeliveryNotice,
) -> Option<&'a str> {
    phones
        .get(&notice.module_id)
        .map(String::as_str)
        .or(notice.line_phone.as_deref())
}

fn log(out: &PassOutcome) {
    for (id, s) in &out.settled {
        println!(
            "[supervise] sent SMS {id}: delivery {} ({}/{} parts delivered)",
            s.status.as_str(),
            s.parts_delivered,
            s.parts_total
        );
    }
    for id in &out.posted {
        println!("[supervise] sent SMS {id}: delivery outcome posted to Discord");
    }
    for (id, error) in &out.failed {
        eprintln!(
            "[supervise] sent SMS {id}: posting the delivery outcome to Discord failed ({error})"
        );
    }
    if out.abandoned > 0 {
        eprintln!(
            "[supervise] gave up posting {} SMS delivery outcomes to Discord",
            out.abandoned
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::schema::init_schema;
    use crate::store::sms_outbox::{Completion, Forwarding, NewOutboxSms, SendStatus};

    const T0: i64 = 1_800_000_000;

    fn settings(notify: bool) -> PassSettings {
        PassSettings {
            timeout_secs: 7 * 86_400,
            notify,
            retry_enabled: true,
            retry_interval_secs: 3_600,
            max_age_secs: 7 * 86_400,
        }
    }

    /// A one-part message sent with reports asked for, whose part was taken
    /// and reported undelivered while it was still being sent: once it
    /// finishes, the pass settles it `undelivered`.
    fn settled_message(conn: &Connection) -> i64 {
        let id = sms_outbox::insert(
            conn,
            &NewOutboxSms {
                module_id: "line-a".into(),
                destination: "+919000000001".into(),
                body: "Hello".into(),
                created_at: "2027-01-15T08:00:00Z".into(), // T0
                transport: Transport::Volte,
                parts_total: 1,
                forwarding: Forwarding::default(),
                status_reports: true,
                line_phone: Some("+919000000000".into()),
            },
        )
        .unwrap();
        sms_delivery::record_accepted_part(conn, id, 1, 7, T0).unwrap();
        sms_delivery::record_report(
            conn,
            &sms_delivery::StatusReport {
                module_id: "line-a".into(),
                transport: Transport::Volte,
                tp_mr: 7,
                recipient: "+919000000001".into(),
                tp_status: 0x41,
                sc_timestamp: Some(T0),
            },
            T0,
            sms_delivery::Notice::Queue,
        )
        .unwrap();
        sms_outbox::finish(
            conn,
            &Completion {
                id,
                status: SendStatus::Sent,
                parts_sent: 1,
                error: None,
                completed_at: "2026-11-22T10:01:00Z".into(),
                forwarding: Forwarding::default(),
            },
            T0,
        )
        .unwrap();
        id
    }

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn
    }

    #[test]
    fn a_settled_outcome_is_posted_once() {
        let conn = db();
        let id = settled_message(&conn);
        let mut posts = Vec::new();
        let out = pass(&conn, T0 + 1, &settings(true), &mut |n, late| {
            posts.push((n.id, n.status, late));
            Ok(204)
        })
        .unwrap();
        assert_eq!(out.posted, vec![id]);
        assert_eq!(
            posts,
            vec![(id, sms_delivery::DeliveryStatus::Undelivered, false)]
        );
        let again = pass(&conn, T0 + 2, &settings(true), &mut |_, _| {
            panic!("posted twice")
        })
        .unwrap();
        assert!(again.posted.is_empty());
    }

    #[test]
    fn an_outcome_handed_to_agent_b_waits_for_its_claim_to_run_out() {
        let conn = db();
        let id = settled_message(&conn);
        // What the line's store writer does when the sending ends.
        sms_delivery::settle(&conn, id, T0, sms_delivery::Notice::Claim).unwrap();
        let early = pass(&conn, T0 + 1, &settings(true), &mut |_, _| {
            panic!("posted while Agent B holds it")
        })
        .unwrap();
        assert!(early.posted.is_empty());
        let mut late = None;
        let out = pass(
            &conn,
            T0 + sms_delivery::NOTICE_LEASE_SECS,
            &settings(true),
            &mut |_, l| {
                late = Some(l);
                Ok(204)
            },
        )
        .unwrap();
        assert_eq!(out.posted, vec![id]);
        assert_eq!(late, Some(false), "never attempted before");
    }

    #[test]
    fn the_phone_is_the_configured_one_else_the_one_recorded_with_the_message() {
        let conn = db();
        let id = settled_message(&conn);
        sms_delivery::expire(&conn, T0 + 1, 7 * 86_400, true).unwrap();
        let notice = sms_delivery::notice(&conn, id).unwrap().unwrap();
        assert_eq!(notice.line_phone.as_deref(), Some("+919000000000"));
        let none = HashMap::new();
        assert_eq!(phone_for(&none, &notice), Some("+919000000000"));
        let configured: HashMap<String, String> =
            [("line-a".to_string(), "+919000000001".to_string())].into();
        assert_eq!(phone_for(&configured, &notice), Some("+919000000001"));
    }

    #[test]
    fn a_failed_post_is_retried_late_after_the_interval() {
        let conn = db();
        let id = settled_message(&conn);
        let out = pass(&conn, T0 + 1, &settings(true), &mut |_, _| {
            Err(PostError::ServerError(500))
        })
        .unwrap();
        assert_eq!(out.failed, vec![(id, "server_error:500".to_string())]);
        let soon = pass(&conn, T0 + 60, &settings(true), &mut |_, _| {
            panic!("retried before the interval")
        })
        .unwrap();
        assert!(soon.posted.is_empty());
        let mut late = None;
        pass(&conn, T0 + 1 + 3_600, &settings(true), &mut |_, l| {
            late = Some(l);
            Ok(204)
        })
        .unwrap();
        assert_eq!(late, Some(true));
    }

    #[test]
    fn a_failed_post_is_abandoned_after_the_max_age_only_while_retries_are_on() {
        for retry_enabled in [true, false] {
            let conn = db();
            let id = settled_message(&conn);
            let settings = PassSettings {
                retry_enabled,
                ..settings(true)
            };
            pass(&conn, T0 + 1, &settings, &mut |_, _| {
                Err(PostError::ServerError(500))
            })
            .unwrap();
            let out = pass(&conn, T0 + 1 + 7 * 86_400, &settings, &mut |_, _| {
                Err(PostError::ServerError(500))
            })
            .unwrap();
            let status: String = conn
                .query_row(
                    "SELECT delivery_notice_status FROM sms_outbox WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            if retry_enabled {
                assert_eq!(out.abandoned, 1);
                assert_eq!(status, "abandoned");
            } else {
                assert_eq!(out.abandoned, 0);
                assert_eq!(status, "failed", "a failed post is kept with retries off");
            }
        }
    }

    /// A message left unfinished by a bridge restart, for a line that does
    /// not start again.
    fn interrupted_message(conn: &Connection, retry_eligible: bool) -> i64 {
        let forwarding = Forwarding {
            forward: true,
            retry_eligible,
        };
        let id = sms_outbox::insert(
            conn,
            &NewOutboxSms {
                module_id: "line-a".into(),
                destination: "+919000000001".into(),
                body: "Hello".into(),
                created_at: "2027-01-15T08:00:00Z".into(), // T0
                transport: Transport::Volte,
                parts_total: 1,
                forwarding,
                status_reports: false,
                line_phone: None,
            },
        )
        .unwrap();
        sms_outbox::fail_unfinished(conn, "2027-01-15T08:00:00Z", forwarding, T0).unwrap();
        id
    }

    fn forwarding_status(conn: &Connection, id: i64) -> String {
        conn.query_row(
            "SELECT forwarding_status FROM sms_outbox WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    const GRACE: i64 = crate::store::sms::FIRST_ATTEMPT_LEASE_SECS;

    /// The review finding: with retries off the retry sweep never runs, so
    /// the first post of an interrupted message's outcome is made here, once,
    /// after the line has had its chance.
    #[test]
    fn with_retries_off_an_interrupted_message_is_still_posted_once() {
        let conn = db();
        let id = interrupted_message(&conn, false);
        let off = PassSettings {
            retry_enabled: false,
            ..settings(true)
        };
        let early = post_unposted_outcomes(&conn, T0 + GRACE - 1, &off, &mut |_| {
            panic!("the line's agent still has its chance")
        })
        .unwrap();
        assert!(early.posted.is_empty());
        let out = post_unposted_outcomes(&conn, T0 + GRACE, &off, &mut |_| Ok(204)).unwrap();
        assert_eq!(out.posted, vec![id]);
        assert_eq!(forwarding_status(&conn, id), "sent");
        let again = post_unposted_outcomes(&conn, T0 + 10 * GRACE, &off, &mut |_| {
            panic!("posted twice")
        })
        .unwrap();
        assert!(again.posted.is_empty());
    }

    #[test]
    fn with_retries_off_a_failed_first_post_is_not_tried_again() {
        let conn = db();
        let id = interrupted_message(&conn, false);
        let off = PassSettings {
            retry_enabled: false,
            ..settings(true)
        };
        let out = post_unposted_outcomes(&conn, T0 + GRACE, &off, &mut |_| {
            Err(PostError::ServerError(500))
        })
        .unwrap();
        assert_eq!(out.failed, vec![(id, "server_error:500".to_string())]);
        assert_eq!(forwarding_status(&conn, id), "failed");
        post_unposted_outcomes(&conn, T0 + 10 * GRACE, &off, &mut |_| {
            panic!("retried with retries off")
        })
        .unwrap();
    }

    /// A send that ended normally and whose relay to Agent B was lost is owed
    /// the same first post.
    #[test]
    fn with_retries_off_a_lost_relay_of_a_finished_send_is_posted() {
        let conn = db();
        let id = interrupted_message(&conn, false);
        // As `finish` leaves it with retries off: no lease to run out.
        conn.execute(
            "UPDATE sms_outbox SET attempt_count = 1, send_status = 'sent' WHERE id = ?1",
            [id],
        )
        .unwrap();
        let off = PassSettings {
            retry_enabled: false,
            ..settings(true)
        };
        let out = post_unposted_outcomes(&conn, T0 + GRACE, &off, &mut |_| Ok(204)).unwrap();
        assert_eq!(out.posted, vec![id]);
    }

    /// The agent and this pass never both post one, and the retry sweep's
    /// rows stay the sweep's.
    #[test]
    fn unposted_outcomes_leave_claimed_and_retried_rows_alone() {
        let conn = db();
        interrupted_message(&conn, false);
        let claimed =
            sms_outbox::claim_unreported(&conn, "line-a", Transport::Volte, T0 + GRACE - 1)
                .unwrap();
        assert_eq!(claimed.len(), 1);
        let off = PassSettings {
            retry_enabled: false,
            ..settings(true)
        };
        post_unposted_outcomes(&conn, T0 + GRACE, &off, &mut |_| {
            panic!("the agent holds it")
        })
        .unwrap();

        let conn = db();
        let swept = interrupted_message(&conn, true);
        post_unposted_outcomes(&conn, T0 + GRACE, &settings(true), &mut |_| {
            panic!("the retry sweep's")
        })
        .unwrap();
        // Retries turned off since it finished: no sweep will run for it.
        let out = post_unposted_outcomes(&conn, T0 + GRACE, &off, &mut |_| Ok(204)).unwrap();
        assert_eq!(out.posted, vec![swept]);
    }

    /// The review finding: this process serves no `/metrics`, so each post is
    /// sent to the daemon to count, named for the line it was about.
    #[test]
    fn a_send_outcome_posted_here_is_counted_for_its_line() {
        use crate::control::protocol::{ControlCmd, ObservedEvent};
        use std::io::{BufRead, BufReader, Write};

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let daemon = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let reporter = Some(Reporter::spawn(
            socket.to_string_lossy().into_owned(),
            AgentKind::Supervisor,
            REPORTER_ID.to_string(),
            Duration::from_secs(3_600),
        ));
        let conn = db();
        let id = interrupted_message(&conn, false);
        let report = sms_outbox::report(&conn, id).unwrap().unwrap();

        for (result, expected) in [
            (Ok(204), SmsOutcome::Sent),
            (Err(PostError::ServerError(500)), SmsOutcome::Failed),
        ] {
            count_send_outcome(&reporter, &report, &result);
            let (mut stream, _) = daemon.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            stream.write_all(b"{\"ok\":true}\n").unwrap();
            let ControlCmd::Observe { report: sent } = serde_json::from_str(&line).unwrap() else {
                panic!("expected an Observe command");
            };
            assert_eq!(sent.module_id, REPORTER_ID);
            let [ObservedEvent::SmsForwarded {
                outcome,
                module,
                transport,
                direction,
            }] = sent.events.as_slice()
            else {
                panic!("expected one SmsForwarded event: {:?}", sent.events);
            };
            assert_eq!(*outcome, expected);
            assert_eq!(module.as_deref(), Some("line-a"));
            assert_eq!(transport.as_deref(), Some("volte"));
            assert_eq!(*direction, Some(SmsDirection::Outbound));
        }
    }

    #[test]
    fn a_rate_limit_stops_the_pass() {
        let conn = db();
        settled_message(&conn);
        settled_message(&conn);
        let mut calls = 0;
        let out = pass(&conn, T0 + 1, &settings(true), &mut |_, _| {
            calls += 1;
            Err(PostError::RateLimited {
                retry_after: Duration::from_secs(5),
            })
        })
        .unwrap();
        assert!(out.rate_limited);
        assert_eq!(calls, 1);
    }

    #[test]
    fn without_notifications_the_outcome_is_settled_and_skipped() {
        let conn = db();
        let id = settled_message(&conn);
        let out = pass(&conn, T0 + 1, &settings(false), &mut |_, _| {
            panic!("nothing is posted with notifications off")
        })
        .unwrap();
        assert_eq!(out.settled.len(), 1);
        assert_eq!(out.skipped, 0, "skipped as it settled, not after");
        let status: String = conn
            .query_row(
                "SELECT delivery_notice_status FROM sms_outbox WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "skipped");
    }

    #[test]
    fn notifications_follow_sms_and_the_webhook_not_the_request_option() {
        let base = SmsConfig {
            enabled: true,
            discord_webhook_url: crate::config::secret::Secret::new(
                "https://example.test/hook".into(),
            ),
            db_path: String::new(),
            retry_enabled: true,
            retry_interval_sec: 3_600,
            retry_max_age_sec: 604_800,
            outbox_capacity: crate::config::DEFAULT_SMS_OUTBOX_CAPACITY,
            request_status_reports: true,
            status_report_timeout_sec: 604_800,
        };
        assert!(PassSettings::from_config(&base).notify);
        assert!(
            PassSettings::from_config(&SmsConfig {
                request_status_reports: false,
                ..base.clone()
            })
            .notify,
            "messages sent while it was on are still notified"
        );
        for off in [
            SmsConfig {
                enabled: false,
                ..base.clone()
            },
            SmsConfig {
                discord_webhook_url: crate::config::secret::Secret::new(String::new()),
                ..base.clone()
            },
        ] {
            assert!(!PassSettings::from_config(&off).notify);
        }
    }
}
