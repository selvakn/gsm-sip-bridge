use crate::metrics::ingest;
use axum::{http::StatusCode, response::IntoResponse, routing::get, Router};
use prometheus::TextEncoder;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// Where the SMS store lives, for the delivery gauges. Unset in processes
/// that serve no SMS store (tests), which then skip the refresh.
static SMS_DB_PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

static START_TIME: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
/// 3x `[metrics].agent_report_interval_seconds` (research.md §R5): one
/// missed heartbeat of tolerance before an agent is declared down.
static AGENT_STALENESS_THRESHOLD: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();

pub fn record_start_time() {
    START_TIME.get_or_init(Instant::now);
}

/// How long this process has been up, once [`record_start_time`] has run.
pub fn uptime() -> Option<Duration> {
    START_TIME.get().map(Instant::elapsed)
}

/// Sets the staleness threshold ahead of [`serve`]. The first call wins, as
/// with the value `serve` derives from `[metrics].agent_report_interval_seconds`;
/// for tests that need a line to go stale without waiting 30 seconds.
pub fn set_staleness_threshold(threshold: Duration) {
    let _ = AGENT_STALENESS_THRESHOLD.set(threshold);
}

pub(crate) fn staleness_threshold() -> Duration {
    *AGENT_STALENESS_THRESHOLD.get_or_init(|| Duration::from_secs(30))
}

/// specs/086: the supervisor owns no calls, so only its own gauge is zeroed --
/// zeroing `active_calls` for this module would wrongly wipe the IMS agent's.
fn zero_stale_supervisor_gauges(module_id: &str) {
    super::VOWIFI_CHILD_SA_UP
        .with_label_values(&[module_id])
        .set(0.0);
    // A supervisor that went quiet is not holding anything.
    super::VOWIFI_UPLINK_HELD
        .with_label_values(&[module_id])
        .set(0.0);
}

/// Evaluated on every scrape (FR-021a) rather than on a timer, mirroring how
/// `UPTIME_SECONDS` is already refreshed here: a silent VoWiFi agent's
/// `AGENT_UP` and the gauges it owns must read correctly even if the daemon
/// itself only just restarted and has never seen a report at all.
fn refresh_agent_liveness() {
    for state in ingest::evaluate_liveness(staleness_threshold()) {
        super::AGENT_UP
            .with_label_values(&[state.agent.as_str(), &state.module_id])
            .set(if state.up { 1.0 } else { 0.0 });
        super::AGENT_LAST_REPORT_SECONDS
            .with_label_values(&[state.agent.as_str(), &state.module_id])
            .set(state.age_seconds);

        // specs/039-at-stall-watchdog: the countdown is computed here rather
        // than reported, so the agent only sends the absolute expiry when it
        // changes — once per renewal — instead of once per second. Signed, so
        // "expired three hours ago" is distinguishable from "expired just now".
        if let Some(expires_at) = state.registration_expires_at {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let remaining = expires_at as f64 - now as f64;
            super::VOWIFI_REGISTRATION_EXPIRES_IN_SECONDS
                .with_label_values(&[&state.module_id])
                .set(remaining);
        }

        if !state.up {
            ingest::clear_active_call_details(state.agent, &state.module_id);
        }

        if !state.up && state.module_id == crate::sms::delivery::REPORTER_ID {
            // Not a line: it owns no gauge to zero, and zeroing would create
            // a tunnel series for a line that does not exist.
        } else if !state.up && state.agent == crate::control::protocol::AgentKind::Supervisor {
            zero_stale_supervisor_gauges(&state.module_id);
        } else if !state.up {
            super::ACTIVE_CALLS
                .with_label_values(&[state.module_id.as_str(), "vowifi"])
                .set(0.0);
            if state.agent == crate::control::protocol::AgentKind::Ims {
                super::VOWIFI_REGISTERED
                    .with_label_values(&[&state.module_id])
                    .set(0.0);
                super::VOWIFI_TUNNEL_UP
                    .with_label_values(&[&state.module_id])
                    .set(0.0);
            }
            // specs/028: the Gm-connection gauge is reported by whichever
            // agent runs the dispatch loop — `Ims` (VoWiFi) and `Volte` — and
            // is shared across transports keyed by `module`. A stale line must
            // not keep reading "connection up", the exact stale-healthy state
            // the other gauges above are zeroed to avoid.
            if matches!(
                state.agent,
                crate::control::protocol::AgentKind::Ims
                    | crate::control::protocol::AgentKind::Volte
            ) {
                super::VOWIFI_GM_CONNECTION_UP
                    .with_label_values(&[&state.module_id])
                    .set(0.0);
            }
        }
    }
}

/// Sets the SMS delivery gauges from the store (specs/121-sms-alert-retry).
/// A read failure leaves the previous values and logs; a scrape never fails
/// because of it.
async fn refresh_sms_delivery() {
    let Some(path) = SMS_DB_PATH.get().cloned() else {
        return;
    };
    let read = tokio::task::spawn_blocking(move || {
        let conn = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(|e| e.to_string())?;
        conn.busy_timeout(Duration::from_secs(2))
            .map_err(|e| e.to_string())?;
        let now = jiff::Timestamp::now().as_second();
        crate::store::sms::summary(&conn, now).map_err(|e| e.to_string())
    })
    .await;
    match read {
        Ok(Ok(sum)) => {
            for (direction, counts) in [
                ("inbound", &sum.by_direction.inbound),
                ("outbound", &sum.by_direction.outbound),
            ] {
                super::SMS_UNDELIVERED
                    .with_label_values(&["pending", direction])
                    .set(counts.pending as f64);
                super::SMS_UNDELIVERED
                    .with_label_values(&["failed", direction])
                    .set(counts.failed as f64);
            }
            // Both kinds together: one number to alert on.
            super::SMS_ABANDONED.set(sum.counts.abandoned as f64);
            super::SMS_OLDEST_UNDELIVERED_AGE_SECONDS.set(sum.oldest_undelivered_age_sec as f64);
        }
        Ok(Err(e)) => tracing::warn!(error = %e, "could not read SMS delivery state for /metrics"),
        Err(e) => tracing::warn!(error = %e, "SMS delivery state task failed"),
    }
}

async fn metrics_handler() -> impl IntoResponse {
    if let Some(start) = START_TIME.get() {
        super::UPTIME_SECONDS.set(start.elapsed().as_secs_f64());
    }
    refresh_agent_liveness();
    super::refresh_signal_age();
    refresh_sms_delivery().await;

    let encoder = TextEncoder::new();
    // Both registries, not just the default one.
    //
    // `prometheus::gather()` collects the *default* registry. The host-side
    // LTE gauges (`gsm_sip_bridge_volte_*`) register into `metrics::REGISTRY`
    // instead, so for as long as they have existed they have been invisible
    // to every scrape — set faithfully by the code, collected by nobody.
    // Found live (specs/017 research R16) while checking that this path's
    // health was distinguishable from the Wi-Fi path's: it was not, because
    // it was not published at all.
    //
    // This is the failure `sms::record_and_forward` already warns about in
    // its own doc comment — "would land in a Prometheus registry nothing ever
    // reads" — reached by a different route.
    let mut metric_families = prometheus::gather();
    metric_families.extend(super::REGISTRY.gather());

    match encoder.encode_to_string(&metric_families) {
        Ok(output) => (
            StatusCode::OK,
            [("Content-Type", "text/plain; version=0.0.4")],
            output,
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "failed to encode metrics");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub async fn serve(
    port: u16,
    agent_report_interval_seconds: u64,
    sms_db_path: Option<String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(path) = sms_db_path {
        let _ = SMS_DB_PATH.set(path);
    }
    AGENT_STALENESS_THRESHOLD
        .get_or_init(|| Duration::from_secs(3 * agent_report_interval_seconds));

    let app = Router::new().route("/metrics", get(metrics_handler));
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    tracing::info!(port = port, "metrics server starting");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_supervisor_zeroes_only_its_child_sa_gauge() {
        let m = "test-server-stale-supervisor";
        super::super::VOWIFI_CHILD_SA_UP
            .with_label_values(&[m])
            .set(1.0);
        super::super::ACTIVE_CALLS
            .with_label_values(&[m, "vowifi"])
            .set(2.0);
        zero_stale_supervisor_gauges(m);
        assert_eq!(
            super::super::VOWIFI_CHILD_SA_UP
                .with_label_values(&[m])
                .get(),
            0.0
        );
        assert_eq!(
            super::super::ACTIVE_CALLS
                .with_label_values(&[m, "vowifi"])
                .get(),
            2.0
        );
    }
}
