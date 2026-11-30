//! Operator visibility into SMS delivery state (specs/121-sms-alert-retry):
//! the `sms-status` subcommand and the `/metrics` gauges, both fed from the
//! same seeded SQLite store.

use gsm_sip_bridge::metrics::server;
use gsm_sip_bridge::store::schema::init_schema;
use gsm_sip_bridge::store::sms::{insert_sms, SmsRecord};
use gsm_sip_bridge::store::sms_outbox::{self, Completion, Forwarding, NewOutboxSms, SendStatus};
use gsm_sip_bridge::store::Transport;
use rusqlite::Connection;
use std::process::Command;

const SECRET_BODY: &str = "one-time-code-482913";

fn seed(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    init_schema(&conn).unwrap();
    let now = jiff::Timestamp::now().as_second();
    for (i, (status, age)) in [
        ("sent", 900),
        ("sent", 800),
        ("failed", 3_600),
        ("pending", 120),
        ("abandoned", 700_000),
    ]
    .iter()
    .enumerate()
    {
        insert_sms(
            &conn,
            &SmsRecord {
                module_id: "line-1".into(),
                sender: "+919000000001".into(),
                body: SECRET_BODY.into(),
                received_at: format!("2026-03-0{}T00:00:00Z", i + 1),
                forwarding_status: "pending".into(),
                transport: Transport::Vowifi,
                retry_eligible: true,
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE sms_inbox SET forwarding_status=?1, first_seen_at=?2, claimed_until=NULL, \
             last_error=CASE WHEN ?1 IN ('failed','abandoned') THEN 'unreachable' END WHERE id=?3",
            rusqlite::params![status, now - age, conn.last_insert_rowid()],
        )
        .unwrap();
    }
    seed_outbox(&conn, now);
}

/// Sent SMS (`sms_outbox`): one whose outcome notification failed 10 min ago,
/// one delivered, and one still being sent, which has nothing to deliver yet.
fn seed_outbox(conn: &Connection, now: i64) {
    let on = Forwarding {
        forward: true,
        retry_eligible: true,
    };
    for (notification, outcome) in [
        ("failed", Some(SendStatus::Failed)),
        ("sent", Some(SendStatus::Sent)),
        ("pending", None),
    ] {
        let id = sms_outbox::insert(
            conn,
            &NewOutboxSms {
                module_id: "line-2".into(),
                destination: "+919000000002".into(),
                body: SECRET_BODY.into(),
                created_at: "2026-03-09T00:00:00Z".into(),
                transport: Transport::Volte,
                parts_total: 2,
                forwarding: on,
                status_reports: false,
                line_phone: None,
            },
        )
        .unwrap();
        let Some(status) = outcome else { continue };
        sms_outbox::finish(
            conn,
            &Completion {
                id,
                status,
                parts_sent: 1,
                error: None,
                completed_at: "2026-03-09T00:01:00Z".into(),
                forwarding: on,
            },
            now - 600,
        )
        .unwrap();
        conn.execute(
            "UPDATE sms_outbox SET forwarding_status = ?1, claimed_until = NULL, \
             last_error = CASE WHEN ?1 = 'failed' THEN 'rejected:400' END WHERE id = ?2",
            rusqlite::params![notification, id],
        )
        .unwrap();
    }
}

fn config_for(dir: &std::path::Path, db: &std::path::Path) -> std::path::PathBuf {
    std::env::set_var("SMS_STATUS_TEST_PW", "pw");
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        format!(
            "[sip]\nserver = \"127.0.0.1\"\nusername = \"u\"\npassword = \"env:SMS_STATUS_TEST_PW\"\n\
             [sms]\ndb_path = \"{}\"\n",
            db.display()
        ),
    )
    .unwrap();
    path
}

fn run_cli(cfg: &std::path::Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_gsm-sip-bridge"))
        .env("SMS_STATUS_TEST_PW", "pw")
        .arg("--config")
        .arg(cfg)
        .arg("sms-status")
        .args(extra)
        .output()
        .unwrap()
}

#[test]
fn sms_status_reports_counts_and_never_prints_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    seed(&db);
    let cfg = config_for(dir.path(), &db);

    let out = run_cli(&cfg, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("  delivered: 3   pending: 1   failed: 2   abandoned: 1"),
        "the totals count both kinds: {text}"
    );
    assert!(
        text.contains("received SMS:      delivered: 2   pending: 1   failed: 1   abandoned: 1"),
        "{text}"
    );
    assert!(
        text.contains("sent SMS outcomes: delivered: 1   pending: 0   failed: 1   abandoned: 0"),
        "a message still being sent is not counted: {text}"
    );
    assert!(text.contains("oldest undelivered: 1h 0m"), "{text}");
    assert!(text.contains("unreachable"), "{text}");
    assert!(text.contains("rejected:400"), "{text}");
    assert!(!text.contains(SECRET_BODY));

    let out = run_cli(&cfg, &["--json"]);
    assert!(out.status.success());
    let raw = String::from_utf8_lossy(&out.stdout);
    assert!(!raw.contains(SECRET_BODY));
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["counts"]["sent"], 3);
    assert_eq!(v["counts"]["failed"], 2);
    assert_eq!(v["by_direction"]["inbound"]["failed"], 1);
    assert_eq!(v["by_direction"]["outbound"]["failed"], 1);
    assert_eq!(v["by_direction"]["outbound"]["sent"], 1);
    let rows = v["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    let outbound: Vec<_> = rows
        .iter()
        .filter(|r| r["direction"] == "outbound")
        .collect();
    assert_eq!(outbound.len(), 1);
    assert_eq!(outbound[0]["sender"], "+919000000002", "the recipient");
    assert_eq!(outbound[0]["status"], "failed");
    let age = v["oldest_undelivered_age_sec"].as_i64().unwrap();
    assert!((3_600..3_700).contains(&age), "{age}");
}

#[test]
fn sms_status_fails_only_when_the_store_cannot_be_opened() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(dir.path(), &dir.path().join("missing.db"));
    let out = run_cli(&cfg, &[]);
    assert!(!out.status.success());
}

#[tokio::test]
async fn metrics_expose_the_same_state() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    seed(&db);

    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let task = tokio::spawn(server::serve(
        port,
        10,
        Some(db.to_string_lossy().into_owned()),
    ));
    let url = format!("http://127.0.0.1:{port}/metrics");
    let mut body = String::new();
    for _ in 0..50 {
        if let Ok(r) = reqwest::get(&url).await {
            body = r.text().await.unwrap();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    task.abort();

    for (series, value) in [
        ("{direction=\"inbound\",state=\"failed\"}", 1),
        ("{direction=\"inbound\",state=\"pending\"}", 1),
        ("{direction=\"outbound\",state=\"failed\"}", 1),
        ("{direction=\"outbound\",state=\"pending\"}", 0),
    ] {
        assert!(
            body.contains(&format!("gsm_sip_bridge_sms_undelivered{series} {value}")),
            "{series}: {body}"
        );
    }
    assert!(body.contains("gsm_sip_bridge_sms_abandoned 1"));
    let age_line = body
        .lines()
        .find(|l| l.starts_with("gsm_sip_bridge_sms_oldest_undelivered_age_seconds "))
        .expect("age gauge");
    let age: f64 = age_line.rsplit(' ').next().unwrap().parse().unwrap();
    assert!((3_600.0..3_700.0).contains(&age), "{age}");
    assert!(!body.contains(SECRET_BODY));
}
