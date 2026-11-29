pub mod calls;
pub mod events;
pub mod schema;
pub mod slots;
pub mod sms;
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
    /// The outcome of a sent SMS as a whole.
    FinishOutboxSms(sms_outbox::Completion),
    /// The first Discord attempt for a sent SMS's outcome.
    UpdateOutboxForwarding(sms_outbox::FirstAttempt),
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
            StoreCommand::FinishOutboxSms(completion) => {
                let now = jiff::Timestamp::now().as_second();
                if let Err(e) = sms_outbox::finish(&conn, &completion, now) {
                    tracing::error!(error = %e, sms_id = completion.id, "failed to record sent SMS outcome");
                }
            }
            StoreCommand::UpdateOutboxForwarding(attempt) => {
                if let Err(e) = sms_outbox::update_first_attempt(&conn, &attempt) {
                    tracing::error!(error = %e, sms_id = attempt.id, "failed to update sent SMS forwarding status");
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
