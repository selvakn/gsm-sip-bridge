//! Where the SMS this line sends are recorded: one `sms_outbox` row per
//! message (`store::sms_outbox`), and the outcome handed to Agent B for its
//! Discord notification.
//!
//! - The row is inserted synchronously by the status listener when it accepts
//!   a submission, on a connection of its own, so its `id` can be the
//!   message's id in the answer to the web UI. A submission that cannot be
//!   stored is refused rather than sent unrecorded.
//! - Confirmed parts and the outcome ([`OutboxEvent`]) go through the store's
//!   writer thread, so the dispatch loop never waits on SQLite.
//! - A finished message is relayed to Agent B (`ControlMessage::SmsSendReport`)
//!   on a short-lived thread of its own, as a received text is: Agent A's
//!   namespace reaches only the IMS network, Agent B owns the webhook. When
//!   that relay fails, the retry sweep posts the outcome later (with
//!   `[sms].retry_enabled`).
//! - When the agent starts, it fails the messages a previous agent of its line
//!   left unfinished (`queued` or `sending`), and relays those and the ones
//!   the bridge failed at its own start (`store::sms_outbox::fail_unfinished`)
//!   that nobody has posted.
//! - For a message asking for delivery reports, each part is recorded with
//!   its TP-MR when it is first sent and again when the service centre takes
//!   it (its RP-ACK), and each SMS-STATUS-REPORT the line receives goes to
//!   the store to be matched against those parts (`store::sms_delivery`),
//!   through the writer thread as well. Both come from the dispatch thread
//!   through the one writer, so a part's row is written before any report on
//!   it, which can only follow its submission, is matched. The RP-ACK owed
//!   for a report goes with it and comes back from the writer only once the
//!   report is recorded; the dispatch loop sends it then. When the
//!   writer settles the message's delivery (on a report, or when its sending
//!   ends with every report in), it claims the notification and this
//!   recorder relays it to Agent B (`ControlMessage::SmsDeliveryReport`) as it
//!   relays the send outcome. A relay that fails leaves the claim to run out,
//!   and the supervisor posts the notification then.

use super::sms_outbound::{OutboxEvent, Prepared};
use crate::config::AppConfig;
use crate::ims::RegistrationStatus;
use crate::store::sms_delivery::{DeliveryNotice, ReportAck, StatusReport};
use crate::store::sms_outbox::{
    self, Completion, Forwarding, NewOutboxSms, OutboxReport, SendStatus,
};
use crate::store::{NoticeSink, StoreCommand, Transport};
use crate::vowifi::control::{write_msg, ControlMessage};
use crossbeam_channel::Sender;
use rusqlite::Connection;
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a store write may wait for the lock, as everywhere else.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// See the module docs.
pub(crate) struct OutboxRecorder {
    db_path: String,
    module_id: String,
    transport: Transport,
    forwarding: Forwarding,
    control_addr: SocketAddr,
    control_timeout: Duration,
    /// The agent's store writer; `None` when the store could not be opened.
    store_tx: Option<Sender<StoreCommand>>,
    /// The line's registration, whose `msisdn` (`P-Associated-URI`) is
    /// recorded with each message for its notifications' `Phone` field.
    line_status: Option<Arc<Mutex<RegistrationStatus>>>,
}

impl OutboxRecorder {
    pub(crate) fn new(
        config: &AppConfig,
        module_id: &str,
        transport: Transport,
        control_addr: SocketAddr,
        control_timeout: Duration,
        store_tx: Option<Sender<StoreCommand>>,
    ) -> Self {
        Self::from_parts(
            config.sms.db_path.clone(),
            module_id,
            transport,
            Forwarding::from_config(&config.sms),
            control_addr,
            control_timeout,
            store_tx,
        )
    }

    pub(crate) fn from_parts(
        db_path: String,
        module_id: &str,
        transport: Transport,
        forwarding: Forwarding,
        control_addr: SocketAddr,
        control_timeout: Duration,
        store_tx: Option<Sender<StoreCommand>>,
    ) -> Self {
        Self {
            db_path,
            module_id: module_id.to_string(),
            transport,
            forwarding,
            control_addr,
            control_timeout,
            store_tx,
            line_status: None,
        }
    }

    /// Records the line's own number from `status` with each message.
    pub(crate) fn with_line_status(mut self, status: Arc<Mutex<RegistrationStatus>>) -> Self {
        self.line_status = Some(status);
        self
    }

    /// The line's own number as the registration gave it, if any.
    fn line_phone(&self) -> Option<String> {
        self.line_status
            .as_ref()?
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .msisdn
            .clone()
            .filter(|n| !n.trim().is_empty())
    }

    fn open(&self) -> Result<Connection, String> {
        let conn = Connection::open(&self.db_path).map_err(|e| e.to_string())?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(|e| e.to_string())?;
        Ok(conn)
    }

    /// Stores a message about to be queued and returns its `id`. Blocking:
    /// called from the status listener, never from the dispatch loop.
    pub(crate) fn insert(&self, prepared: &Prepared, created_at: &str) -> Result<i64, String> {
        let row = NewOutboxSms {
            module_id: self.module_id.clone(),
            destination: prepared.destination(),
            body: prepared.text().to_string(),
            created_at: created_at.to_string(),
            transport: self.transport,
            parts_total: u32::try_from(prepared.parts()).unwrap_or(u32::MAX),
            forwarding: self.forwarding,
            status_reports: prepared.status_reports(),
            line_phone: self.line_phone(),
        };
        self.open()
            .and_then(|conn| sms_outbox::insert(&conn, &row).map_err(|e| e.to_string()))
            .map_err(|e| {
                tracing::error!(error = %e, "could not store an SMS to send; refusing it");
                format!(
                    "the SMS could not be recorded in the message store ({e}), so it was not sent"
                )
            })
    }

    /// Fails this line's messages a previous agent left `queued` or
    /// `sending`, and hands
    /// their outcomes on, with those of the messages the bridge failed when it
    /// started that are not posted yet. Blocking: called once, before the
    /// line serves.
    pub(crate) fn fail_interrupted(&self) {
        let now = jiff::Timestamp::now();
        let result = self.open().and_then(|conn| {
            let failed = sms_outbox::fail_interrupted(
                &conn,
                &self.module_id,
                self.transport,
                &now.to_string(),
                self.forwarding,
                now.as_second(),
            )
            .map_err(|e| e.to_string())?;
            let unreported = if self.forwarding.forward {
                sms_outbox::claim_unreported(
                    &conn,
                    &self.module_id,
                    self.transport,
                    now.as_second(),
                )
                .map_err(|e| e.to_string())?
            } else {
                Vec::new()
            };
            Ok((failed, unreported))
        });
        match result {
            Ok((failed, unreported)) => {
                for report in failed {
                    tracing::warn!(
                        sms_id = report.id,
                        destination = %report.destination,
                        parts_sent = report.parts_sent,
                        parts = report.parts_total,
                        "an SMS was still queued or being sent when this line's agent last stopped; marked it failed"
                    );
                    self.relay(report);
                }
                for report in unreported {
                    tracing::info!(
                        sms_id = report.id,
                        "relaying the outcome of an SMS the bridge failed when it restarted"
                    );
                    self.relay(report);
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not check the store for SMS a previous agent left unsent");
            }
        }
    }

    /// Records what the outbox reported and relays each outcome.
    pub(crate) fn apply(&self, events: Vec<OutboxEvent>) {
        for event in events {
            match event {
                OutboxEvent::Started { id } => {
                    self.store(StoreCommand::MarkOutboxSending { id });
                }
                OutboxEvent::PartSubmitted { id, part, tp_mr } => {
                    self.store(StoreCommand::RecordOutboxPartSubmitted {
                        id,
                        part,
                        tp_mr,
                        submitted_at: jiff::Timestamp::now().as_second(),
                    });
                }
                OutboxEvent::PartAccepted { id, part, tp_mr } => {
                    self.store(StoreCommand::RecordOutboxPartAccepted {
                        id,
                        part,
                        tp_mr,
                        accepted_at: jiff::Timestamp::now().as_second(),
                    });
                }
                OutboxEvent::Progress { id, parts_sent } => {
                    self.store(StoreCommand::UpdateOutboxProgress { id, parts_sent });
                }
                OutboxEvent::Finished(done) => {
                    let status = if done.error.is_none() {
                        SendStatus::Sent
                    } else {
                        SendStatus::Failed
                    };
                    let completed_at = jiff::Timestamp::now().to_string();
                    self.store(StoreCommand::FinishOutboxSms {
                        completion: Completion {
                            id: done.id,
                            status,
                            parts_sent: done.parts_sent,
                            error: done.error.clone(),
                            completed_at: completed_at.clone(),
                            forwarding: self.forwarding,
                        },
                        on_settled: self.notice_sink(),
                    });
                    self.relay(OutboxReport {
                        id: done.id,
                        module_id: self.module_id.clone(),
                        destination: done.destination,
                        body: done.text,
                        created_at: done.created_at,
                        completed_at,
                        transport: self.transport.as_str().to_string(),
                        status,
                        parts_sent: done.parts_sent,
                        parts_total: done.parts_total,
                        error: done.error,
                        line_phone: self.line_phone(),
                    });
                }
            }
        }
    }

    /// Hands a delivery report this line received to the store, which
    /// matches it to its part and settles the message when it is the last
    /// one awaited. Whatever `[sms].request_status_reports` says now: the
    /// request was made when the message was queued.
    ///
    /// `ack`, the RP-ACK owed for the report, comes back on `acks` once the
    /// writer has recorded it, never before. With no store, or one that
    /// cannot take the command, it never does: the report is not
    /// acknowledged, and the service centre sends it again.
    pub(crate) fn status_report(
        &self,
        tp_mr: u8,
        recipient: String,
        tp_status: u8,
        sc: Option<i64>,
        ack: Option<ReportAck>,
        acks: &Sender<ReportAck>,
    ) {
        let command = StoreCommand::RecordStatusReport {
            report: StatusReport {
                module_id: self.module_id.clone(),
                transport: self.transport,
                tp_mr,
                recipient,
                tp_status,
                sc_timestamp: sc,
            },
            on_settled: self.notice_sink(),
            ack,
            acks: acks.clone(),
        };
        let failure = match &self.store_tx {
            Some(tx) => match tx.send(command) {
                Ok(()) => return,
                Err(e) => e.to_string(),
            },
            None => "no message store this run".to_string(),
        };
        tracing::error!(
            error = %failure,
            tp_mr,
            "could not hand a delivery report to the store; not acknowledging it, so the service centre sends it again"
        );
    }

    /// What the writer calls with a delivery outcome it settled: the relay to
    /// Agent B, or nothing when no webhook will take it, and the writer then
    /// marks the notification `skipped` as it settles.
    fn notice_sink(&self) -> Option<NoticeSink> {
        if !self.forwarding.forward {
            return None;
        }
        let addr = self.control_addr;
        let timeout = self.control_timeout;
        Some(Box::new(move |notice: DeliveryNotice| {
            let id = notice.id;
            send_to_agent_b(
                addr,
                timeout,
                id,
                ControlMessage::SmsDeliveryReport {
                    notice: Box::new(notice),
                },
                "could not hand a sent SMS's delivery outcome to Agent B; the supervisor posts it later",
            );
        }))
    }

    fn store(&self, command: StoreCommand) {
        match &self.store_tx {
            Some(tx) => {
                if let Err(e) = tx.send(command) {
                    tracing::error!(error = %e, "failed to send a sent-SMS update to the store");
                }
            }
            None => tracing::warn!("no message store this run; a sent-SMS update is not recorded"),
        }
    }

    /// Hands a finished message to Agent B for its notification, off the
    /// calling thread: the connect may take up to the control timeout.
    fn relay(&self, report: OutboxReport) {
        if !self.forwarding.forward {
            return;
        }
        let id = report.id;
        send_to_agent_b(
            self.control_addr,
            self.control_timeout,
            id,
            ControlMessage::SmsSendReport {
                report: Box::new(report),
            },
            "could not hand a sent SMS's outcome to Agent B; the retry sweep posts it later",
        );
    }
}

/// Writes `msg` to Agent B's control port on a short-lived thread of its own:
/// the connect may take up to `timeout`, and the caller (the dispatch loop or
/// the store writer) must not wait for it. `failure` is logged if it fails.
fn send_to_agent_b(
    addr: SocketAddr,
    timeout: Duration,
    sms_id: i64,
    msg: ControlMessage,
    failure: &'static str,
) {
    let spawned = std::thread::Builder::new()
        .name("sms-report-relay".into())
        .spawn(move || {
            let outcome = TcpStream::connect_timeout(&addr, timeout)
                .map_err(|e| e.to_string())
                .and_then(|mut control| write_msg(&mut control, &msg));
            if let Err(e) = outcome {
                tracing::warn!(sms_id, error = %e, "{failure}");
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "could not start the sent-SMS report relay");
    }
}
