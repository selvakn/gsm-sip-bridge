pub mod calls;
pub mod events;
pub mod schema;
pub mod slots;
pub mod sms;
pub mod sms_delivery;
pub mod sms_outbox;

use crate::error::{BridgeError, BridgeResult};
use crate::modules::at_commander::NetworkMode;
use crossbeam_channel::{Receiver, Sender};
use rusqlite::Connection;
use std::path::Path;
use std::thread;
use std::time::Duration;

/// How long a connection waits for a lock before giving up as `SQLITE_BUSY`.
/// WAL mode (see `schema::SCHEMA_SQL`) lets readers and writers coexist, but
/// SQLite still allows only one writer at a time — and this database now has
/// up to three independent writer processes (the daemon, and both VoWiFi
/// agents, specs/014-vowifi-metrics-restore). Without this, a write that
/// loses a brief race for the lock fails immediately instead of waiting for
/// it, and a VoWiFi call completing at the same moment as an unrelated write
/// elsewhere would be silently dropped from history rather than merely
/// delayed by a few milliseconds.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Which path carried a call or SMS: the circuit-switched daemon, or one of
/// the VoWiFi agents (specs/014-vowifi-metrics-restore). Persisted as the
/// `transport` column added by the schema v3 migration, and used as the
/// Prometheus label of the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Cs,
    Vowifi,
    /// Host-side IMS over LTE (specs/017-volte-inbound-bridge). A third
    /// value on the *existing* label rather than a new metric, so dashboards
    /// keep matching — label matching is by subset (research R5).
    Volte,
}

impl Transport {
    pub fn as_str(&self) -> &'static str {
        match self {
            Transport::Cs => "cs",
            Transport::Vowifi => "vowifi",
            Transport::Volte => "volte",
        }
    }
}

impl Transport {
    /// Inverse of [`Transport::as_str`], for values read back from the store.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cs" => Some(Transport::Cs),
            "vowifi" => Some(Transport::Vowifi),
            "volte" => Some(Transport::Volte),
            _ => None,
        }
    }
}

impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Takes the claimed Discord notification of a delivery outcome the writer
/// just settled: the line's agent hands it to Agent B. Called on the writer
/// thread, so it must not block.
pub type NoticeSink = Box<dyn FnOnce(sms_delivery::DeliveryNotice) + Send>;

pub enum StoreCommand {
    InsertCall(calls::CallRecord),
    InsertSms(sms::SmsRecord),
    UpdateSmsForwarding(sms::SmsForwardingUpdate),
    UpdateSmsForwardingByTime(sms::SmsForwardingByTimeUpdate),
    /// Parts of a sent SMS the service centre has confirmed so far.
    UpdateOutboxProgress {
        id: i64,
        parts_sent: u32,
    },
    /// The first part of a queued SMS is going out (`sms_outbox::mark_sending`).
    MarkOutboxSending {
        id: i64,
    },
    /// The outcome of a sent SMS as a whole. If that also settles its
    /// delivery (every report already in, or no part taken), the claimed
    /// notification goes to `on_settled`; without one (no webhook) it is
    /// `skipped` as it settles.
    FinishOutboxSms {
        completion: sms_outbox::Completion,
        on_settled: Option<NoticeSink>,
    },
    /// The first Discord attempt for a sent SMS's outcome.
    UpdateOutboxForwarding(sms_outbox::FirstAttempt),
    /// A part of a sent SMS awaiting delivery reports went out for the first
    /// time (`sms_delivery::record_submitted_part`).
    RecordOutboxPartSubmitted {
        id: i64,
        /// 1-based.
        part: u32,
        tp_mr: u8,
        submitted_at: i64,
    },
    /// The service centre took a part of a sent SMS awaiting delivery
    /// reports (`sms_delivery::record_accepted_part`).
    RecordOutboxPartAccepted {
        id: i64,
        /// 1-based.
        part: u32,
        tp_mr: u8,
        accepted_at: i64,
    },
    /// A delivery report on a part of a sent SMS (`sms_delivery::record_report`).
    /// When it settles the message, the claimed notification goes to
    /// `on_settled`; without one (no webhook) it is `skipped` as it settles.
    RecordStatusReport {
        report: sms_delivery::StatusReport,
        on_settled: Option<NoticeSink>,
        /// The RP-ACK the line owes for the report, handed back on `acks`
        /// once the report is recorded, whether or not it matched a part.
        /// Dropped when recording fails, so the service centre sends the
        /// report again. `None` when the report gave no address to send one to.
        ack: Option<sms_delivery::ReportAck>,
        acks: Sender<sms_delivery::ReportAck>,
    },
    /// An attempt to post a sent SMS's delivery outcome to Discord
    /// (`sms_delivery::record_notice`); `posted` when it was posted.
    UpdateDeliveryNotice {
        id: i64,
        posted: bool,
    },
    UpsertSlot {
        imei: String,
        usb_serial: String,
    },
    SetModePref {
        slot: u32,
        mode: NetworkMode,
    },
    /// A row for the web UI's event timeline (specs/122-management-webui).
    InsertEvent(events::EventRecord),
    /// Deletes timeline rows older than the given time.
    PruneEvents {
        older_than: jiff::Timestamp,
    },
    Shutdown,
}

pub struct StoreHandle {
    tx: Sender<StoreCommand>,
    // Read-only connection for synchronous queries (called before async context is available).
    read_conn: Connection,
    thread: Option<thread::JoinHandle<()>>,
}

impl StoreHandle {
    pub fn open(db_path: &Path) -> BridgeResult<Self> {
        let path = db_path.to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BridgeError::Store(format!("failed to create store directory: {e}"))
            })?;
        }

        let conn = Connection::open(&path)
            .map_err(|e| BridgeError::Store(format!("failed to open store: {e}")))?;
        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| BridgeError::Store(format!("failed to set busy_timeout: {e}")))?;
        schema::init_schema(&conn)?;

        let read_conn = Connection::open(&path)
            .map_err(|e| BridgeError::Store(format!("failed to open read connection: {e}")))?;
        read_conn
            .busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| BridgeError::Store(format!("failed to set busy_timeout: {e}")))?;

        let (tx, rx): (Sender<StoreCommand>, Receiver<StoreCommand>) =
            crossbeam_channel::unbounded();

        let thread = thread::Builder::new()
            .name("store-writer".into())
            .spawn(move || writer_loop(conn, rx))
            .map_err(|e| BridgeError::Store(format!("failed to spawn writer thread: {e}")))?;

        Ok(Self {
            tx,
            read_conn,
            thread: Some(thread),
        })
    }

    pub fn sender(&self) -> Sender<StoreCommand> {
        self.tx.clone()
    }

    pub fn lookup_slot(&self, imei: &str) -> BridgeResult<Option<u32>> {
        slots::lookup_slot(&self.read_conn, imei)
    }

    pub fn assign_slot_sync(&self, imei: &str, usb_serial: &str) -> BridgeResult<u32> {
        slots::assign_slot(&self.read_conn, imei, usb_serial)
    }

    pub fn get_mode_pref(&self, slot: u32) -> BridgeResult<Option<NetworkMode>> {
        slots::get_mode_pref(&self.read_conn, slot)
    }

    pub fn shutdown(mut self) {
        let _ = self.tx.send(StoreCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// What the writer does with the notification of an outcome it settles:
/// claimed for the line's sink (relayed to Agent B), or, without one (no
/// webhook: the agent builds a sink exactly when one is set), `skipped`.
fn notice_for(sink: Option<&NoticeSink>) -> sms_delivery::Notice {
    if sink.is_some() {
        sms_delivery::Notice::Claim
    } else {
        sms_delivery::Notice::Skip
    }
}

/// Hands the claimed notification of a delivery outcome the writer just
/// settled to `sink`. A failure here leaves the claim to run out, and the
/// supervisor posts it then.
fn hand_on_settled(
    conn: &Connection,
    id: i64,
    settled: BridgeResult<bool>,
    sink: Option<NoticeSink>,
) {
    match settled {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            tracing::warn!(error = %e, sms_id = id, "could not settle a sent SMS's delivery reports; the supervisor settles it");
            return;
        }
    }
    let Some(sink) = sink else { return };
    match sms_delivery::notice(conn, id) {
        Ok(Some(notice)) => sink(notice),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(error = %e, sms_id = id, "could not read a sent SMS's delivery outcome; the supervisor posts it");
        }
    }
}

/// Hands the RP-ACK owed for a delivery report back to the line's agent, only
/// when the report was `recorded`: an RP-ACK for a report the store lost would
/// stop the service centre from sending it again.
fn hand_back_report_ack(
    report: &sms_delivery::StatusReport,
    recorded: bool,
    ack: Option<sms_delivery::ReportAck>,
    acks: &Sender<sms_delivery::ReportAck>,
) {
    let Some(ack) = ack else { return };
    if !recorded {
        tracing::warn!(
            tp_mr = report.tp_mr,
            rp_mr = ack.rp_mr,
            "not acknowledging a delivery report the store could not record; the service centre sends it again"
        );
        return;
    }
    let rp_mr = ack.rp_mr;
    if acks.send(ack).is_err() {
        tracing::warn!(
            tp_mr = report.tp_mr,
            rp_mr,
            "recorded a delivery report, but its line's agent is gone; the service centre sends it again"
        );
    }
}

/// What became of a delivery report, in the agent's log.
fn log_status_report(
    report: &sms_delivery::StatusReport,
    result: &BridgeResult<sms_delivery::ReportMatch>,
) {
    use sms_delivery::ReportMatch;
    match result {
        Ok(ReportMatch::Final {
            id,
            part,
            outcome,
            settled,
        }) => {
            tracing::info!(
                sms_id = id,
                part,
                tp_mr = report.tp_mr,
                tp_status = format_args!("0x{:02X}", report.tp_status),
                outcome = ?outcome,
                "recorded a delivery report on a sent SMS part"
            );
            if let Some(s) = settled {
                tracing::info!(
                    sms_id = id,
                    delivery = s.status.as_str(),
                    parts_delivered = s.parts_delivered,
                    parts = s.parts_total,
                    "every delivery report on a sent SMS is in"
                );
            }
        }
        Ok(ReportMatch::NotFinal { id, part }) => tracing::info!(
            sms_id = id,
            part,
            tp_mr = report.tp_mr,
            tp_status = format_args!("0x{:02X}", report.tp_status),
            "the service centre is still trying to deliver a sent SMS part"
        ),
        Ok(ReportMatch::NoMatch) => tracing::info!(
            tp_mr = report.tp_mr,
            tp_status = format_args!("0x{:02X}", report.tp_status),
            "a delivery report matches no sent SMS part awaiting one; ignored"
        ),
        Err(e) => tracing::error!(
            error = %e,
            tp_mr = report.tp_mr,
            "failed to record a delivery report on a sent SMS"
        ),
    }
}

fn writer_loop(conn: Connection, rx: Receiver<StoreCommand>) {
    for cmd in rx {
        match cmd {
            StoreCommand::InsertCall(record) => {
                if let Err(e) = calls::insert_call(&conn, &record) {
                    tracing::error!(error = %e, "failed to insert call record");
                }
            }
            StoreCommand::InsertSms(record) => {
                if let Err(e) = sms::insert_sms(&conn, &record) {
                    tracing::error!(error = %e, "failed to insert SMS record");
                }
            }
            StoreCommand::UpdateSmsForwarding(update) => {
                if let Err(e) = sms::update_sms_forwarding(&conn, &update) {
                    tracing::error!(error = %e, "failed to update SMS forwarding status");
                }
            }
            StoreCommand::UpdateSmsForwardingByTime(update) => {
                if let Err(e) = sms::update_sms_forwarding_by_time(&conn, &update) {
                    tracing::error!(error = %e, "failed to update SMS forwarding status");
                }
            }
            StoreCommand::MarkOutboxSending { id } => {
                if let Err(e) = sms_outbox::mark_sending(&conn, id) {
                    tracing::error!(error = %e, sms_id = id, "failed to mark a queued SMS sending");
                }
            }
            StoreCommand::UpdateOutboxProgress { id, parts_sent } => {
                if let Err(e) = sms_outbox::record_progress(&conn, id, parts_sent) {
                    tracing::error!(error = %e, sms_id = id, "failed to record sent SMS progress");
                }
            }
            StoreCommand::FinishOutboxSms {
                completion,
                on_settled,
            } => {
                let now = jiff::Timestamp::now().as_second();
                match sms_outbox::finish(&conn, &completion, now) {
                    Ok(true) => {
                        let settled = sms_delivery::settle(
                            &conn,
                            completion.id,
                            now,
                            notice_for(on_settled.as_ref()),
                        );
                        hand_on_settled(
                            &conn,
                            completion.id,
                            settled.map(|s| s.is_some()),
                            on_settled,
                        );
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::error!(error = %e, sms_id = completion.id, "failed to record sent SMS outcome");
                    }
                }
            }
            StoreCommand::UpdateOutboxForwarding(attempt) => {
                if let Err(e) = sms_outbox::update_first_attempt(&conn, &attempt) {
                    tracing::error!(error = %e, sms_id = attempt.id, "failed to update sent SMS forwarding status");
                }
            }
            StoreCommand::RecordOutboxPartSubmitted {
                id,
                part,
                tp_mr,
                submitted_at,
            } => {
                if let Err(e) =
                    sms_delivery::record_submitted_part(&conn, id, part, tp_mr, submitted_at)
                {
                    tracing::error!(error = %e, sms_id = id, part, "failed to record a sent SMS part awaiting its delivery report");
                }
            }
            StoreCommand::RecordOutboxPartAccepted {
                id,
                part,
                tp_mr,
                accepted_at,
            } => {
                if let Err(e) =
                    sms_delivery::record_accepted_part(&conn, id, part, tp_mr, accepted_at)
                {
                    tracing::error!(error = %e, sms_id = id, part, "failed to record a sent SMS part awaiting its delivery report");
                }
            }
            StoreCommand::RecordStatusReport {
                report,
                on_settled,
                ack,
                acks,
            } => {
                let now = jiff::Timestamp::now().as_second();
                let result = sms_delivery::record_report(
                    &conn,
                    &report,
                    now,
                    notice_for(on_settled.as_ref()),
                );
                log_status_report(&report, &result);
                hand_back_report_ack(&report, result.is_ok(), ack, &acks);
                if let Ok(sms_delivery::ReportMatch::Final {
                    id,
                    settled: Some(_),
                    ..
                }) = result
                {
                    hand_on_settled(&conn, id, Ok(true), on_settled);
                }
            }
            StoreCommand::UpdateDeliveryNotice { id, posted } => {
                let now = jiff::Timestamp::now().as_second();
                if let Err(e) = sms_delivery::record_notice(&conn, id, posted, now) {
                    tracing::error!(error = %e, sms_id = id, "failed to record a sent SMS's delivery notification");
                }
            }
            StoreCommand::UpsertSlot { imei, usb_serial } => {
                if let Err(e) = slots::assign_slot(&conn, &imei, &usb_serial) {
                    tracing::error!(error = %e, imei = %imei, "failed to upsert card slot");
                }
            }
            StoreCommand::SetModePref { slot, mode } => {
                if let Err(e) = slots::set_mode_pref(&conn, slot, mode) {
                    tracing::error!(error = %e, slot = slot, "failed to set mode pref");
                }
            }
            StoreCommand::InsertEvent(record) => {
                if let Err(e) = events::insert_event(&conn, &record) {
                    tracing::error!(error = %e, "failed to insert event record");
                }
            }
            StoreCommand::PruneEvents { older_than } => {
                match events::prune_events(&conn, older_than) {
                    Ok(n) if n > 0 => tracing::info!(deleted = n, "pruned old timeline events"),
                    Ok(_) => {}
                    Err(e) => tracing::error!(error = %e, "failed to prune timeline events"),
                }
            }
            StoreCommand::Shutdown => {
                tracing::info!("store writer shutting down");
                break;
            }
        }
    }
}
