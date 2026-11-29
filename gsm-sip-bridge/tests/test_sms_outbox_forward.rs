//! The Discord notification of a sent SMS's outcome (`sms_outbox`), forwarded
//! and retried like a received text's. A local wiremock server stands in for
//! the webhook; the real client, store and writer thread are exercised.

use gsm_sip_bridge::config::secret::Secret;
use gsm_sip_bridge::config::SmsConfig;
use gsm_sip_bridge::sms::discord::DiscordClient;
use gsm_sip_bridge::sms::forward_outbox_report;
use gsm_sip_bridge::sms::retry::{self, SmsForwarder};
use gsm_sip_bridge::store::schema::init_schema;
use gsm_sip_bridge::store::sms_outbox::{
    self, Completion, Forwarding, NewOutboxSms, OutboxReport, SendStatus,
};
use gsm_sip_bridge::store::{StoreHandle, Transport};
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const ON: Forwarding = Forwarding {
    forward: true,
    retry_eligible: true,
};

struct Rig {
    _dir: tempfile::TempDir,
    db: PathBuf,
    server: MockServer,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        init_schema(&Connection::open(&db).unwrap()).unwrap();
        Rig {
            _dir: dir,
            db,
            server: MockServer::start().await,
        }
    }

    fn conn(&self) -> Connection {
        let c = Connection::open(&self.db).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c
    }

    fn forwarder(&self) -> SmsForwarder {
        let cfg = SmsConfig {
            enabled: true,
            discord_webhook_url: Secret::new(self.server.uri()),
            db_path: self.db.to_string_lossy().into_owned(),
            retry_enabled: true,
            retry_interval_sec: 3600,
            retry_max_age_sec: 7 * 86_400,
            outbox_capacity: gsm_sip_bridge::config::DEFAULT_SMS_OUTBOX_CAPACITY,
        };
        let client = DiscordClient::new(Secret::new(self.server.uri()), "test".into()).unwrap();
        SmsForwarder::new(client, &cfg, HashMap::new())
    }

    async fn respond(&self, status: u16) {
        self.server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&self.server)
            .await;
    }

    async fn bodies(&self) -> Vec<serde_json::Value> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    /// A message the agent accepted; finished with `status` unless `None`.
    fn seed(&self, body: &str, parts: u32, outcome: Option<(SendStatus, u32)>) -> i64 {
        let conn = self.conn();
        let id = sms_outbox::insert(
            &conn,
            &NewOutboxSms {
                module_id: "line-a".into(),
                destination: "+919000000001".into(),
                body: body.into(),
                created_at: "2026-11-16T10:00:00+00:00".into(),
                transport: Transport::Vowifi,
                parts_total: parts,
                forwarding: ON,
            },
        )
        .unwrap();
        if let Some((status, sent)) = outcome {
            sms_outbox::finish(
                &conn,
                &Completion {
                    id,
                    status,
                    parts_sent: sent,
                    error: (status == SendStatus::Failed)
                        .then(|| format!("part {parts}/{parts}: refused")),
                    completed_at: "2026-11-16T10:01:00+00:00".into(),
                    forwarding: ON,
                },
                jiff::Timestamp::now().as_second(),
            )
            .unwrap();
        }
        id
    }

    fn report(&self, id: i64) -> OutboxReport {
        sms_outbox::report(&self.conn(), id).unwrap().unwrap()
    }

    fn forwarding(&self, id: i64) -> (String, Option<i64>) {
        self.conn()
            .query_row(
                "SELECT forwarding_status, discord_status_code FROM sms_outbox WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    /// Hands `id`'s outcome to the production entry point, as Agent B does on
    /// `SmsSendReport`, and waits for the first attempt to be recorded.
    async fn forward(&self, store: &StoreHandle, fwd: Option<SmsForwarder>, id: i64) {
        forward_outbox_report(
            &tokio::runtime::Handle::current(),
            store.sender(),
            fwd,
            self.report(id),
            Some("+919000000000".into()),
            None,
        );
        for _ in 0..400 {
            if self.forwarding(id).0 != "pending" {
                tokio::time::sleep(Duration::from_millis(200)).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("message {id} never left pending");
    }
}

fn embed(b: &serde_json::Value) -> &serde_json::Value {
    &b["embeds"][0]
}

fn field<'a>(b: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    embed(b)["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == name)
        .and_then(|f| f["value"].as_str())
}

#[tokio::test]
async fn a_sent_message_is_posted_once_and_recorded() {
    let rig = Rig::new().await;
    let store = StoreHandle::open(&rig.db).unwrap();
    rig.respond(204).await;
    let id = rig.seed("Привет", 1, Some((SendStatus::Sent, 1)));

    rig.forward(&store, Some(rig.forwarder()), id).await;

    assert_eq!(rig.forwarding(id), ("sent".to_string(), Some(204)));
    let bodies = rig.bodies().await;
    assert_eq!(bodies.len(), 1);
    let b = &bodies[0];
    assert_eq!(embed(b)["title"], "SMS to +919000000001 sent");
    assert_eq!(embed(b)["description"], "Привет");
    assert_eq!(field(b, "To"), Some("+919000000001"));
    assert_eq!(field(b, "Phone"), Some("+919000000000"));
    assert_eq!(field(b, "Parts sent"), Some("1"));
    assert_eq!(field(b, "Parts total"), Some("1"));
    assert_eq!(field(b, "Error"), None);
}

#[tokio::test]
async fn a_failed_post_is_retried_by_the_sweep_as_late() {
    let rig = Rig::new().await;
    let store = StoreHandle::open(&rig.db).unwrap();
    rig.respond(400).await;
    let id = rig.seed("long text", 3, Some((SendStatus::Failed, 2)));
    // Never posted: its outcome is not known yet.
    let sending = rig.seed("still going", 2, None);

    rig.forward(&store, Some(rig.forwarder()), id).await;
    assert_eq!(rig.forwarding(id).0, "failed");
    assert_eq!(
        rig.bodies().await.len(),
        1,
        "not retried by its own attempt"
    );

    rig.respond(204).await;
    let out = retry::sweep(&rig.forwarder(), &None).await;
    assert_eq!((out.attempted, out.delivered), (1, 1));
    assert_eq!(rig.forwarding(id).0, "sent");
    assert_eq!(rig.forwarding(sending).0, "pending");
    let bodies = rig.bodies().await;
    assert_eq!(bodies.len(), 1);
    let b = &bodies[0];
    assert_eq!(embed(b)["title"], "[Late] SMS to +919000000001 not sent");
    assert_eq!(field(b, "Parts sent"), Some("2"));
    assert_eq!(field(b, "Parts total"), Some("3"));
    assert_eq!(field(b, "Error"), Some("part 3/3: refused"));
    assert_eq!(
        field(b, "Originally finished"),
        Some("2026-11-16T10:01:00+00:00")
    );

    assert_eq!(retry::sweep(&rig.forwarder(), &None).await.attempted, 0);
}

/// A message the bridge failed at its start, on a line whose agent never comes
/// back, is posted by the retry sweep.
#[tokio::test]
async fn a_message_left_by_a_line_that_never_returns_is_posted_by_the_sweep() {
    let rig = Rig::new().await;
    rig.respond(204).await;
    let id = rig.seed("long text", 2, None);
    let settled = sms_outbox::fail_unfinished(
        &rig.conn(),
        "2026-11-16T11:00:00+00:00",
        ON,
        jiff::Timestamp::now().as_second(),
    )
    .unwrap();
    assert_eq!(settled, 1);

    let out = retry::sweep(&rig.forwarder(), &None).await;
    assert_eq!((out.attempted, out.delivered), (1, 1));
    assert_eq!(rig.forwarding(id).0, "sent");
    let bodies = rig.bodies().await;
    assert_eq!(bodies.len(), 1);
    let b = &bodies[0];
    assert_eq!(embed(b)["title"], "[Late] SMS to +919000000001 not sent");
    assert_eq!(field(b, "Parts sent"), Some("0"));
    assert_eq!(field(b, "Parts total"), Some("2"));
    assert_eq!(field(b, "Error"), Some(sms_outbox::INTERRUPTED_ERROR));
}

#[tokio::test]
async fn without_a_client_the_notification_is_skipped_not_left_pending() {
    let rig = Rig::new().await;
    let store = StoreHandle::open(&rig.db).unwrap();
    let id = rig.seed("hi", 1, Some((SendStatus::Sent, 1)));
    rig.forward(&store, None, id).await;
    assert_eq!(rig.forwarding(id).0, "skipped");
    assert!(rig.bodies().await.is_empty());
}
