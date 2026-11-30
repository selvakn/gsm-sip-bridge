//! Retry of undelivered SMS Discord notifications (specs/121-sms-alert-retry).
//!
//! Delivery state lives in the shared SQLite `sms_inbox` table, and in `sms_outbox`
//! for the outcome of an SMS this bridge sent; one sweep serves both. The daemon and both
//! VoWiFi agents each own a [`SmsForwarder`] and may sweep concurrently, so
//! duplicate-send safety is the atomic lease claim in `store::sms`, never an
//! in-process lock.

use super::discord::DiscordClient;
use crate::config::SmsConfig;
use crate::control::protocol::SmsOutcome;
use crate::error::{BridgeError, BridgeResult};
use crate::observability::reporter::Reporter;
use crate::store::sms::{self, RetryCandidate, RetryTable, SmsDirection, RETRY_LEASE_SECS};
use crate::store::sms_outbox::{self, OutboxReport};
use crate::store::Transport;
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;

/// Rows re-posted per sweep pass. A long outage's backlog therefore drains
/// across several triggers rather than in one burst against Discord.
const SWEEP_BATCH: usize = 50;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// A Discord client plus everything needed to retry what it fails to deliver.
/// Replaces a bare `DiscordClient` wherever SMS is forwarded, so the retry
/// settings travel with the client instead of through every call chain.
#[derive(Clone)]
pub struct SmsForwarder {
    pub(super) client: DiscordClient,
    pub(super) db_path: String,
    pub(super) retry_enabled: bool,
    retry_interval: Duration,
    max_age_secs: i64,
    /// `module_id` → the SIM's own number, used for the `Phone` field of a
    /// retried embed. Seeded from configuration and extended by every fresh
    /// text that carries its number, so a retry names the right SIM.
    phones: Arc<Mutex<HashMap<String, String>>>,
    /// Set from a Discord `Retry-After`; no backlog row is posted before it.
    /// Shared by every clone, so the first-attempt path, the next-alert sweep
    /// and the timer all honour one pause. Per process: the daemon and each
    /// agent learn of a throttle from their own 429.
    cooldown_until: Arc<Mutex<Option<tokio::time::Instant>>>,
}

/// Upper bound on a honoured pause, so a bogus header cannot park retries.
const MAX_COOLDOWN: Duration = Duration::from_secs(3600);

impl SmsForwarder {
    pub fn new(client: DiscordClient, cfg: &SmsConfig, phones: HashMap<String, String>) -> Self {
        Self {
            client,
            db_path: cfg.db_path.clone(),
            retry_enabled: cfg.retry_enabled,
            retry_interval: Duration::from_secs(cfg.retry_interval_sec),
            max_age_secs: cfg.retry_max_age_sec as i64,
            phones: Arc::new(Mutex::new(phones)),
            cooldown_until: Arc::new(Mutex::new(None)),
        }
    }

    /// Records a Discord rate limit so retries wait out its `Retry-After`.
    pub(super) fn note_rate_limit(&self, retry_after: Duration) {
        let until = tokio::time::Instant::now() + retry_after.min(MAX_COOLDOWN);
        if let Ok(mut c) = self.cooldown_until.lock() {
            if c.is_none_or(|cur| until > cur) {
                *c = Some(until);
            }
        }
    }

    fn cooling_down(&self) -> bool {
        self.cooldown_until
            .lock()
            .ok()
            .and_then(|c| *c)
            .is_some_and(|until| tokio::time::Instant::now() < until)
    }

    pub(super) fn remember_phone(&self, module_id: &str, phone: &str) {
        if let Ok(mut map) = self.phones.lock() {
            map.insert(module_id.to_string(), phone.to_string());
        }
    }

    /// The `Phone` of a fresh notification for `module_id`: `phone` when given
    /// (remembered for later ones), else the number last given for that line.
    /// So a received SMS from the modem-storage route, which knows no number,
    /// still names the line's.
    pub(super) fn resolve_phone(&self, module_id: &str, phone: Option<String>) -> Option<String> {
        match phone.filter(|p| !p.trim().is_empty()) {
            Some(p) => {
                self.remember_phone(module_id, &p);
                Some(p)
            }
            None => self.phone_for(module_id),
        }
    }

    fn phone_for(&self, module_id: &str) -> Option<String> {
        self.phones.lock().ok()?.get(module_id).cloned()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SweepOutcome {
    pub attempted: usize,
    pub delivered: usize,
    pub still_failing: usize,
    pub abandoned: usize,
    /// The pass stopped on a Discord rate limit; the next trigger continues.
    pub stopped_early: bool,
}

/// Runs a blocking store operation on a short-lived connection. Never held
/// across an `.await`, so a slow Discord post cannot pin a SQLite handle.
async fn with_conn<T, F>(db_path: &str, f: F) -> BridgeResult<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> BridgeResult<T> + Send + 'static,
{
    let path = db_path.to_string();
    tokio::task::spawn_blocking(move || {
        let conn = open(&path)?;
        f(&conn)
    })
    .await
    .map_err(|e| BridgeError::Store(format!("retry store task failed: {e}")))?
}

fn open(db_path: &str) -> BridgeResult<Connection> {
    let conn = Connection::open(db_path)
        .map_err(|e| BridgeError::Store(format!("failed to open store: {e}")))?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| BridgeError::Store(format!("failed to set busy_timeout: {e}")))?;
    Ok(conn)
}

/// Releases a row's lease if the sweep leaves a row without recording an
/// outcome — an early return or the task being cancelled mid-post. Without
/// it the row would stay unclaimable until the lease ran out.
struct LeaseGuard {
    db_path: String,
    table: RetryTable,
    id: i64,
    armed: bool,
}

impl LeaseGuard {
    fn new(db_path: &str, table: RetryTable, id: i64) -> Self {
        Self {
            db_path: db_path.to_string(),
            table,
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match open(&self.db_path).and_then(|c| sms::release_claim_in(&c, self.table, self.id)) {
            Ok(()) => {}
            Err(e) => tracing::warn!(id = self.id, error = %e, "failed to release SMS retry lease"),
        }
    }
}

/// One retry pass: abandon what has outlived `retry_max_age_sec`, then
/// re-post undelivered texts oldest-first, stopping early on a rate limit.
///
/// At-least-once, by design: if the process dies after Discord accepts a post
/// but before [`sms::mark_sent`] lands, the lease expires and the text is
/// posted again. That window is the accepted limit in the spec's edge cases;
/// closing it would need Discord-side idempotency, which webhooks lack.
pub async fn sweep(fwd: &SmsForwarder, reporter: &Option<Reporter>) -> SweepOutcome {
    sweep_excluding(fwd, reporter, None).await
}

/// The notification whose first attempt just ran, which the "next alert"
/// sweep right after it leaves alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JustAttempted<'a> {
    /// A received text, by `(module_id, received_at)`.
    Inbox {
        module_id: &'a str,
        received_at: &'a str,
    },
    /// The outcome of a sent SMS, by its `sms_outbox` id.
    Outbox(i64),
}

/// One notification the sweep may re-post.
enum Candidate {
    Inbox(RetryCandidate),
    Outbox(OutboxReport),
}

impl Candidate {
    fn table(&self) -> RetryTable {
        match self {
            Candidate::Inbox(_) => RetryTable::Inbox,
            Candidate::Outbox(_) => RetryTable::Outbox,
        }
    }

    fn id(&self) -> i64 {
        match self {
            Candidate::Inbox(c) => c.id,
            Candidate::Outbox(r) => r.id,
        }
    }

    fn module_id(&self) -> &str {
        match self {
            Candidate::Inbox(c) => &c.module_id,
            Candidate::Outbox(r) => &r.module_id,
        }
    }

    fn is(&self, just: Option<JustAttempted<'_>>) -> bool {
        match (self, just) {
            (
                Candidate::Inbox(c),
                Some(JustAttempted::Inbox {
                    module_id,
                    received_at,
                }),
            ) => c.module_id == module_id && c.received_at == received_at,
            (Candidate::Outbox(r), Some(JustAttempted::Outbox(id))) => r.id == id,
            _ => false,
        }
    }
}

/// [`sweep`] that leaves one notification alone: the one whose first attempt
/// just failed. The "next alert" trigger runs right after that attempt, and
/// whether its lease has already been cleared by the store writer is a race;
/// without the exclusion a failing webhook would be hit twice back to back
/// instead of on the next alert or timer tick.
pub async fn sweep_excluding(
    fwd: &SmsForwarder,
    reporter: &Option<Reporter>,
    just_attempted: Option<JustAttempted<'_>>,
) -> SweepOutcome {
    let mut out = SweepOutcome::default();
    if !fwd.retry_enabled {
        return out;
    }
    let db = fwd.db_path.as_str();
    let now = jiff::Timestamp::now().as_second();

    let max_age = fwd.max_age_secs;
    match with_conn(db, move |c| abandon_both(c, now, max_age)).await {
        Ok(n) => out.abandoned = n,
        Err(e) => {
            tracing::warn!(error = %e, "SMS retry sweep: could not read the store");
            return out;
        }
    }

    // After expiry, not before: abandoning needs no Discord request, so a
    // throttled webhook must not leave texts past the age limit reported as
    // failed.
    if fwd.cooling_down() {
        out.stopped_early = true;
        log_summary(&out);
        return out;
    }

    // Received texts first, then sent-SMS outcomes, oldest first in each and
    // at most `SWEEP_BATCH` in all.
    let candidates = match with_conn(db, move |c| {
        let mut list: Vec<Candidate> = sms::candidates(c, now, SWEEP_BATCH)?
            .into_iter()
            .map(Candidate::Inbox)
            .collect();
        let room = SWEEP_BATCH.saturating_sub(list.len());
        if room > 0 {
            list.extend(
                sms_outbox::candidates(c, now, room)?
                    .into_iter()
                    .map(Candidate::Outbox),
            );
        }
        Ok(list)
    })
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "SMS retry sweep: could not list candidates");
            return out;
        }
    };

    for cand in candidates {
        if cand.is(just_attempted) {
            continue;
        }
        let id = cand.id();
        let table = cand.table();
        let now = jiff::Timestamp::now().as_second();
        // Age is rechecked at claim time: earlier posts in a long pass may
        // have carried this row past `retry_max_age_sec` since the pass began.
        match with_conn(db, move |c| {
            let expired = sms::abandon_expired_in(c, table, now, max_age)?;
            let claimed = sms::claim_for_retry_in(c, table, id, now, RETRY_LEASE_SECS)?;
            Ok((expired, claimed))
        })
        .await
        {
            Ok((expired, true)) => out.abandoned += expired,
            // Another process (or a concurrent sweep) owns it now, or it just
            // aged out.
            Ok((expired, false)) => {
                out.abandoned += expired;
                continue;
            }
            Err(e) => {
                tracing::warn!(id, table = table.name(), error = %e, "SMS retry sweep: claim failed");
                continue;
            }
        }
        let mut guard = LeaseGuard::new(db, table, id);
        out.attempted += 1;

        let phone = fwd.phone_for(cand.module_id());
        let result = match &cand {
            Candidate::Inbox(c) => {
                fwd.client
                    .forward_sms(
                        &c.module_id,
                        &c.sender,
                        &c.body,
                        &c.received_at,
                        phone.as_deref(),
                        true,
                    )
                    .await
            }
            Candidate::Outbox(r) => {
                // A line with no `msisdn` configured: the number its agent
                // recorded with the message.
                let phone = phone.or_else(|| r.line_phone.clone());
                fwd.client
                    .forward_sms_report(r, phone.as_deref(), true)
                    .await
            }
        };

        let (transport, direction) = match &cand {
            Candidate::Inbox(c) => (
                Transport::parse(&c.transport).unwrap_or(Transport::Cs),
                SmsDirection::Inbound,
            ),
            Candidate::Outbox(r) => (
                Transport::parse(&r.transport).unwrap_or(Transport::Vowifi),
                SmsDirection::Outbound,
            ),
        };
        match result {
            Ok(code) => {
                let forwarded_at = jiff::Timestamp::now().to_string();
                let stored = with_conn(db, move |c| {
                    sms::mark_sent_in(c, table, id, &forwarded_at, code as i32)
                })
                .await;
                match stored {
                    Ok(()) => guard.disarm(),
                    // The guard still releases the lease; the row stays
                    // undelivered in the store and is re-sent next pass.
                    Err(e) => tracing::error!(id, error = %e, "delivered but could not record it"),
                }
                out.delivered += 1;
                super::report_outcome(
                    cand.module_id(),
                    transport,
                    direction,
                    SmsOutcome::Sent,
                    reporter,
                );
                tracing::info!(id, table = table.name(), module = %cand.module_id(), "late SMS notification delivered to Discord");
            }
            Err(e) => {
                let category = e.category();
                let code = e.status_code().map(i32::from);
                let stored = with_conn(db, move |c| {
                    sms::mark_failed_in(c, table, id, &category, code)
                })
                .await;
                if stored.is_ok() {
                    guard.disarm();
                }
                out.still_failing += 1;
                super::report_outcome(
                    cand.module_id(),
                    transport,
                    direction,
                    SmsOutcome::Failed,
                    reporter,
                );
                tracing::warn!(id, table = table.name(), module = %cand.module_id(), error = %e, "SMS retry failed");
                if let super::discord::PostError::RateLimited { retry_after } = e {
                    fwd.note_rate_limit(retry_after);
                    out.stopped_early = true;
                    break;
                }
            }
        }
    }

    log_summary(&out);
    out
}

/// Ages out undelivered notifications in both tables.
fn abandon_both(c: &Connection, now: i64, max_age: i64) -> BridgeResult<usize> {
    Ok(sms::abandon_expired_in(c, RetryTable::Inbox, now, max_age)?
        + sms::abandon_expired_in(c, RetryTable::Outbox, now, max_age)?)
}

fn log_summary(out: &SweepOutcome) {
    if out.attempted > 0 || out.abandoned > 0 {
        tracing::info!(
            attempted = out.attempted,
            delivered = out.delivered,
            still_failing = out.still_failing,
            abandoned = out.abandoned,
            stopped_early = out.stopped_early,
            "SMS retry sweep finished"
        );
    }
}

/// Sweeps every `retry_interval_sec`, first tick one full interval after
/// start: a restart storm must not hammer Discord, and a text waits at most
/// one interval after a restart. `Delay` turns a stalled runtime or a clock
/// jump into one late tick instead of a burst.
pub fn spawn_timer(
    handle: &Handle,
    fwd: SmsForwarder,
    reporter: Option<Reporter>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !fwd.retry_enabled {
        return None;
    }
    let period = fwd.retry_interval;
    Some(handle.spawn(async move {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            sweep(&fwd, &reporter).await;
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::secret::Secret;

    fn forwarder(phones: HashMap<String, String>) -> SmsForwarder {
        let cfg = SmsConfig {
            enabled: true,
            discord_webhook_url: Secret::new("http://127.0.0.1:9/hook".into()),
            db_path: String::new(),
            retry_enabled: true,
            retry_interval_sec: 3_600,
            retry_max_age_sec: 604_800,
            outbox_capacity: crate::config::DEFAULT_SMS_OUTBOX_CAPACITY,
            request_status_reports: false,
            status_report_timeout_sec: 604_800,
        };
        let client =
            DiscordClient::new(Secret::new("http://127.0.0.1:9/hook".into()), "test".into())
                .unwrap();
        SmsForwarder::new(client, &cfg, phones)
    }

    /// A notification from a route that knows no number (the modem storage)
    /// names the one the line gave last.
    #[test]
    fn a_line_without_a_number_now_gets_the_one_it_gave_last() {
        let fwd = forwarder(HashMap::new());
        assert_eq!(fwd.resolve_phone("line-a", None), None);
        assert_eq!(
            fwd.resolve_phone("line-a", Some("+919000000000".into())),
            Some("+919000000000".into())
        );
        assert_eq!(
            fwd.resolve_phone("line-a", None),
            Some("+919000000000".into())
        );
        assert_eq!(
            fwd.resolve_phone("line-a", Some("  ".into())),
            Some("+919000000000".into()),
            "a blank number is no number"
        );
        assert_eq!(fwd.resolve_phone("line-b", None), None, "per line");
    }

    #[test]
    fn a_configured_number_is_the_starting_point() {
        let fwd = forwarder([("line-a".to_string(), "+919000000001".to_string())].into());
        assert_eq!(
            fwd.resolve_phone("line-a", None),
            Some("+919000000001".into())
        );
    }
}
