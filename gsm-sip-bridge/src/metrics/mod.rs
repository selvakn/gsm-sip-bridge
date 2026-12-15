pub mod ingest;
pub mod server;

use once_cell::sync::Lazy;
use prometheus::{
    opts, register_counter, register_counter_vec, register_gauge, register_gauge_vec,
    register_histogram_vec, Counter, CounterVec, Gauge, GaugeVec, HistogramVec, Registry,
};

pub static REGISTRY: Lazy<Registry> = Lazy::new(Registry::new);

/// Every call/SMS metric below carries a `transport` label (`"cs"` or
/// `"vowifi"`, see `store::Transport`) so circuit-switched and VoWiFi traffic
/// share one series family instead of needing separate metric names and
/// separate dashboard panels (specs/014-vowifi-metrics-restore).
pub static CALLS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!("gsm_sip_bridge_calls_total", "Total GSM calls observed"),
        &["module", "status", "transport"]
    )
    .unwrap()
});

pub static SIP_CALLS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_sip_calls_total",
            "Outbound SIP calls per module"
        ),
        &["module", "status", "transport"]
    )
    .unwrap()
});

pub static CALL_DURATION_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    register_histogram_vec!(
        "gsm_sip_bridge_call_duration_seconds",
        "Call duration in seconds",
        &["module", "transport"],
        vec![1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 1800.0]
    )
    .unwrap()
});

pub static ACTIVE_CALLS: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_active_calls",
            "Currently active calls per module"
        ),
        &["module", "transport"]
    )
    .unwrap()
});

/// How a circuit-switched line left `Cleanup` after a local `AT+CHUP`
/// (gh#160). `outcome` is `confirmed_clcc` (the modem's call list came back
/// empty), `confirmed_no_carrier` (`NO CARRIER` arrived), `stuck_alerted`
/// (still listed after the alert threshold) or `radio_restart` (still listed
/// at the restart threshold, so the radio was cycled).
pub static CS_HANGUP_CLEANUP_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_cs_hangup_cleanup_total",
            "Circuit-switched hang-up cleanups by module and outcome"
        ),
        &["module", "outcome"]
    )
    .unwrap()
});

pub static SIP_REGISTRATIONS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_sip_registrations_total",
            "SIP registration outcomes"
        ),
        &["status"]
    )
    .unwrap()
});

pub static SIP_REGISTERED: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_sip_registered",
        "1 if SIP registered, 0 otherwise"
    ))
    .unwrap()
});

// --------------------------------------------- embedded SIP registrar ------
//
// The opt-in mode where IP phones register to the bridge instead of the bridge
// registering to a PBX (spec 024). These are separate series from
// `SIP_REGISTERED` for the same reason `VOLTE_REGISTERED` is: an operator needs
// to see *which* registration is down, not an aggregate that hides it.

/// How many IP phones currently hold a live registration.
pub static SIP_SERVER_BINDINGS: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_sip_server_bindings",
        "IP phones currently registered to the embedded SIP registrar"
    ))
    .unwrap()
});

/// 1 when the account inbound calls ring is actually reachable.
///
/// The one gauge that answers "will a call ring?" — `SIP_SERVER_BINDINGS` can
/// be nonzero while the *ringing* account specifically is absent.
pub static SIP_SERVER_RING_AOR_REGISTERED: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_sip_server_ring_aor_registered",
        "1 when [sip_server].ring_aor has a live registration, 0 otherwise"
    ))
    .unwrap()
});

/// Registration outcomes. `rejected_auth` and `rejected_unknown_user` are
/// answered identically on the wire so the registrar cannot be used to
/// enumerate account names — this is the only place the two are separable.
pub static SIP_SERVER_REGISTRATIONS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_sip_server_registrations_total",
            "Registration attempts handled by the embedded SIP registrar, by outcome"
        ),
        &["outcome"]
    )
    .unwrap()
});

/// Every request the registrar answered. Surfaces a handset hammering
/// `OPTIONS` or repeatedly trying to dial out.
pub static SIP_SERVER_REQUESTS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_sip_server_requests_total",
            "SIP requests handled by the embedded registrar, by method and response status"
        ),
        &["method", "status"]
    )
    .unwrap()
});

/// Calls that arrived with no phone registered to ring.
///
/// Counted apart from `SIP_CALLS_TOTAL{outcome="error"}` because the remedy is
/// entirely different: the bridge is healthy, the handset is not there.
pub static SIP_SERVER_RING_TARGET_MISSING_TOTAL: Lazy<Counter> = Lazy::new(|| {
    register_counter!(opts!(
        "gsm_sip_bridge_sip_server_ring_target_missing_total",
        "Inbound calls dropped because [sip_server].ring_aor had no live registration"
    ))
    .unwrap()
});

/// Outbound call attempts (spec 025), by outcome: `placed`,
/// `refused_no_idle_line`, `refused_all_lines_busy` (specs/166),
/// `refused_invalid_destination`,
/// `refused_network_failure`, `unanswered`, `caller_abandoned` (spec 029) —
/// the granularity data-model.md defines, matching what inbound calls already
/// report.
pub static OUTBOUND_ATTEMPTS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_outbound_attempts_total",
            "Outbound call attempts placed from the SIP side, by outcome"
        ),
        &["outcome"]
    )
    .unwrap()
});

/// 1 when the host-side VoLTE registration is currently accepted.
/// Deliberately separate from `SIP_REGISTERED` (the PBX-side registration) and
/// from the VoWiFi agent's gauge — an operator needs to see which of the three
/// is down, not an aggregate.
pub static VOLTE_REGISTERED: Lazy<Gauge> = Lazy::new(|| {
    let g = Gauge::new(
        "gsm_sip_bridge_volte_registered",
        "1 when the host-side IMS registration over LTE is accepted, 0 otherwise",
    )
    .expect("metric");
    REGISTRY.register(Box::new(g.clone())).expect("register");
    g
});

/// 1 when the IMS PDN is attached and routable.
pub static VOLTE_PDN_UP: Lazy<Gauge> = Lazy::new(|| {
    let g = Gauge::new(
        "gsm_sip_bridge_volte_pdn_up",
        "1 when the LTE IMS PDN is attached and has a default route, 0 otherwise",
    )
    .expect("metric");
    REGISTRY.register(Box::new(g.clone())).expect("register");
    g
});

pub static MODULE_INIT_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!("gsm_sip_bridge_module_init_total", "Module init attempts"),
        &["module", "status", "reason"]
    )
    .unwrap()
});

pub static MODULE_RETRIES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_module_retries_total",
            "Module retry attempts"
        ),
        &["module"]
    )
    .unwrap()
});

pub static MODULES_ACTIVE: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_modules_active",
        "Count of active modules"
    ))
    .unwrap()
});

pub static MODULES_FAILED: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_modules_failed",
        "Count of failed modules pending retry"
    ))
    .unwrap()
});

/// specs/026-disable-circuit-switched (FR-021b): 1 when `[cs].enabled` is
/// true, 0 when false. Set unconditionally at startup, in **both** states —
/// unlike `MODULES_ACTIVE`/`MODULES_FAILED`/etc, which are never registered
/// at all when the circuit-switched path is off (they are `Lazy` and only
/// ever dereferenced from inside `CardPool`, which does not run). This gauge
/// exists precisely to be present when those are absent, so a consumer can
/// tell "deliberately disabled" apart from "process down or scrape broken".
pub static CS_ENABLED: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_cs_enabled",
        "1 when the circuit-switched call path is enabled, 0 when disabled"
    ))
    .unwrap()
});

pub static AUDIO_ERRORS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_audio_errors_total",
            "Audio errors per module"
        ),
        &["module", "kind"]
    )
    .unwrap()
});

pub static SMS_RECEIVED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_sms_received_total",
            "SMS messages read from SIM"
        ),
        &["module", "transport"]
    )
    .unwrap()
});

pub static SMS_FORWARDED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_sms_forwarded_total",
            "Discord forwarding outcomes"
        ),
        // `direction`: `inbound` for a received text, `outbound` for the
        // outcome of an SMS this bridge sent.
        &["module", "outcome", "transport", "direction"]
    )
    .unwrap()
});

/// specs/121-sms-alert-retry: refreshed from the SQLite store on every scrape
/// (`server::refresh_sms_delivery`), not incremented in the hot path, so they
/// are correct across restarts and across the agent processes that write rows.
pub static SMS_UNDELIVERED: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_sms_undelivered",
            "SMS Discord notifications not yet delivered"
        ),
        &["state", "direction"]
    )
    .unwrap()
});

pub static SMS_ABANDONED: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_sms_abandoned",
        "SMS Discord notifications given up on (retry age limit)"
    ))
    .unwrap()
});

pub static SMS_OLDEST_UNDELIVERED_AGE_SECONDS: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_sms_oldest_undelivered_age_seconds",
        "Age of the oldest undelivered SMS notification; 0 when none"
    ))
    .unwrap()
});

pub static SMS_DB_WRITES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_sms_db_writes_total",
            "SMS row write attempts"
        ),
        &["outcome"]
    )
    .unwrap()
});

/// specs/022-discord-critical-alerts. `outcome` is `sent|suppressed|
/// skipped|failed` (`alerts::AlertOutcome::as_label`); `category` is
/// `alerts::AlertCategory::as_str` (contracts/metrics.md).
pub static CRITICAL_ALERTS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_critical_alerts_total",
            "Critical-event Discord alert decisions"
        ),
        &["category", "outcome"]
    )
    .unwrap()
});

/// SIM-drop recovery of a VoWiFi line's modem (specs/171). `line` is the
/// line's card id; `outcome` is one of `supervise::sim_drop::ALL_LABELS`
/// (`started`, `succeeded`, `failed_*`, `skipped_*`, `escalated_*`), produced
/// only by `supervise::sim_drop::{attempt_label, escalate_label}` so a change
/// to the label set is made in one place. Incremented by the supervisor
/// process; absent from a scrape of the daemon's endpoint.
pub static SIM_DROP_RECOVERY_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_sim_drop_recovery_total",
            "SIM-drop recovery attempts and escalations for a VoWiFi line's modem"
        ),
        &["line", "outcome"]
    )
    .unwrap()
});

/// 1 while `category` is in its alerted (post-threshold) unhealthy state
/// for `module`, 0 once recovered, whatever became of the Discord notice (set
/// only by `alerts::record_condition`). A module with no incident since the
/// process started has no series. Mirrors `AGENT_UP`'s gauge shape
/// (contracts/metrics.md).
pub static CRITICAL_EVENT_ACTIVE: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_critical_event_active",
            "1 while a critical-event category is in its alerted unhealthy state for this module/line"
        ),
        &["category", "module"]
    )
    .unwrap()
});

pub static STORE_WRITES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_store_writes_total",
            "All writes to the store"
        ),
        &["table", "outcome"]
    )
    .unwrap()
});

pub static STORE_QUEUE_DEPTH: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_store_queue_depth",
        "Pending work items for the DB writer thread"
    ))
    .unwrap()
});

pub static UPTIME_SECONDS: Lazy<Gauge> = Lazy::new(|| {
    register_gauge!(opts!(
        "gsm_sip_bridge_uptime_seconds",
        "Seconds since process start"
    ))
    .unwrap()
});

pub static SCHEDULED_RESTART_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_scheduled_restart_total",
            "Scheduled-restart attempts per slot and outcome"
        ),
        &["slot", "outcome"]
    )
    .unwrap()
});

// --- VoWiFi-specific health (specs/013-multi-card-vowifi,
// specs/014-vowifi-metrics-restore) ------------------------------------------
// Labeled `module` — the same `derive_module_id`-derived card identity every
// other per-card metric above uses (specs/013's `card_id` is that same
// value; consolidated onto one label name here rather than introducing a
// second vocabulary for the same concept). Reported by Agent A
// (`ims::agent`) over the observability protocol (`metrics::ingest`,
// `observability::reporter`) rather than written directly in Agent A's own
// process — Agent A serves no scrape endpoint of its own, so a direct write
// there lands in a registry nothing reads.

/// 1 if this VoWiFi line's IMS-AKA registration is active, 0 otherwise.
pub static VOWIFI_REGISTERED: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_registered",
            "1 if this VoWiFi line's IMS registration is active, 0 otherwise"
        ),
        &["module"]
    )
    .unwrap()
});

/// 1 if this VoWiFi line's ePDG tunnel is up, 0 otherwise — a liveness
/// proxy (Agent A has a P-CSCF assignment and a live transport to it), not
/// raw IKE/ESP SA state (research.md §R6).
pub static VOWIFI_TUNNEL_UP: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_tunnel_up",
            "1 if this VoWiFi line's ePDG tunnel is up, 0 otherwise"
        ),
        &["module"]
    )
    .unwrap()
});

/// 1 if the supervisor's last check found a usable IPsec CHILD_SA for this
/// line, 0 otherwise (specs/086). Unlike [`VOWIFI_TUNNEL_UP`] -- a
/// registration-liveness proxy reported by the IMS agent -- this is the SA state
/// as the supervisor observes it, so it reads 0 from the start of supervision.
pub static VOWIFI_CHILD_SA_UP: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_child_sa_up",
            "1 if the supervisor's last check found a usable IPsec CHILD_SA for this VoWiFi line, 0 otherwise"
        ),
        &["module"]
    )
    .unwrap()
});

/// 1 if this line's Gm signaling connection is up, 0 otherwise (specs/028).
/// Retains the `vowifi_` prefix even for VoLTE lines — the `module` label
/// distinguishes transports — matching the precedent already documented for
/// `gsm_sip_bridge_vowifi_tunnel_up{module="volte"}` below, rather than
/// fragmenting the metric vocabulary with a second prefix.
pub static VOWIFI_GM_CONNECTION_UP: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_gm_connection_up",
            "1 if this line's Gm signaling connection is up, 0 otherwise"
        ),
        &["module"]
    )
    .unwrap()
});

/// Seconds until this line's registration lapses; **negative once it has**
/// (specs/039-at-stall-watchdog, FR-018).
///
/// Signed deliberately. A gauge that merely clamps at zero cannot distinguish
/// "expired a moment ago" from "expired three hours ago", and that distinction
/// is the whole diagnostic: during the 2026-08-16 outage the binding had been
/// dead for 9752 seconds while every other signal read healthy.
///
/// Computed at scrape time from the absolute expiry the agent reports, so a
/// countdown costs no extra reports. Same `vowifi_` prefix convention as the
/// gauges above — the `module` label distinguishes transports.
pub static VOWIFI_REGISTRATION_EXPIRES_IN_SECONDS: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_registration_expires_in_seconds",
            "Seconds until this line's IMS registration expires; negative once it has"
        ),
        &["module"]
    )
    .unwrap()
});

pub static BUILD_INFO: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!("gsm_sip_bridge_build_info", "Build metadata"),
        &["version", "git_sha", "pjsip_version", "rust_version"]
    )
    .unwrap()
});

pub static VOWIFI_REGISTRATIONS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_registrations_total",
            "VoWiFi IMS registration attempts by outcome"
        ),
        &["module", "status"]
    )
    .unwrap()
});

pub static VOWIFI_BRIDGE_FAILURES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_bridge_failures_total",
            "Inbound VoWiFi calls that failed to bridge, by reason"
        ),
        &["module", "reason"]
    )
    .unwrap()
});

/// Steady-state recoveries the line supervisor performed on a strongSwan VoWiFi
/// line, by reason (specs/096). Reported by the supervisor as one event per
/// recovery, so a supervisor restart cannot rewind it. A rising
/// `default_route_missing` count is a route that keeps vanishing: each one is
/// repaired, and restarts the agent, but none counts as flapping.
pub static VOWIFI_TUNNEL_RECOVERIES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_tunnel_recoveries_total",
            "Supervisor recoveries of a VoWiFi line's tunnel, by reason"
        ),
        &["module", "reason"]
    )
    .unwrap()
});

/// IKE_SA losses to an unresponsive ePDG on a strongSwan VoWiFi line, by the
/// supervisor's verdict (specs/098): `false` when inbound ESP arrived while
/// charon was still retransmitting (the path worked again before it gave up:
/// the ePDG ignored an IKE request, or a short local outage ended), `real`
/// when it did not, `unknown` when it could not tell.
/// One event per loss, so a supervisor restart cannot rewind it.
pub static VOWIFI_DEAD_PEER_LOSSES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_dead_peer_losses_total",
            "IKE_SA losses to an unresponsive ePDG, by whether inbound ESP was still arriving"
        ),
        &["module", "verdict"]
    )
    .unwrap()
});

/// Times the underlay guard put a line on hold, by cause (specs/100). A hold
/// means the path to the ePDG was judged down and the supervisor stood back
/// from recoveries that are only inferred from the ePDG being unreachable.
pub static VOWIFI_UPLINK_HOLDS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_uplink_holds_total",
            "Times a VoWiFi line's recovery was put on hold for an uplink outage, by cause"
        ),
        &["module", "cause"]
    )
    .unwrap()
});

/// Seconds lines have spent on hold, by cause, added when each hold ends
/// (specs/100). A hold still in progress is visible as the gauge below.
pub static VOWIFI_UPLINK_HELD_SECONDS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_uplink_held_seconds_total",
            "Seconds a VoWiFi line's recovery has spent on hold for an uplink outage, by cause"
        ),
        &["module", "cause"]
    )
    .unwrap()
});

/// 1 while the underlay guard holds this line's recovery, 0 otherwise
/// (specs/100). Left untouched by a report that does not carry the signal.
pub static VOWIFI_UPLINK_HELD: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_vowifi_uplink_held",
            "1 while the underlay guard is holding this VoWiFi line's tunnel recovery, 0 otherwise"
        ),
        &["module"]
    )
    .unwrap()
});

// --- Agent liveness (specs/014-vowifi-metrics-restore) ---------------------
// Owned by `metrics::ingest`, evaluated at scrape time in `metrics::server`.
// Labeled by both `agent` (process kind: ims/sip) and `module` (card
// identity): specs/013-multi-card-vowifi means there can be several
// `vowifi-ims-agent` processes (one per line) and one `vowifi-sip-agent`
// process reporting on behalf of several lines, so a single process-kind
// label is no longer enough to identify *which* line's liveness a series
// describes.

pub static AGENT_UP: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_agent_up",
            "1 if this agent/module has reported within the last 3 report intervals"
        ),
        &["agent", "module"]
    )
    .unwrap()
});

pub static AGENT_LAST_REPORT_SECONDS: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        opts!(
            "gsm_sip_bridge_agent_last_report_seconds",
            "Age, in seconds, of this agent/module's most recent report"
        ),
        &["agent", "module"]
    )
    .unwrap()
});

pub static OBSERVABILITY_EVENTS_DROPPED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_observability_events_dropped_total",
            "Observability reports discarded by an agent's bounded buffer on overflow"
        ),
        &["agent", "module"]
    )
    .unwrap()
});

// --- RTCP-derived media quality (specs/046-rtcp-reporting, RTP-01) --------

/// Loss percentage per call, labelled by `source` (`"local"`: this
/// bridge's own measurement of the carrier leg; `"remote"`: what the
/// carrier's own RTCP reports said it observed of us) — never per-call or
/// per-caller, keeping cardinality bounded the same way every other
/// `ObservedEvent` variant already does (see that type's own doc comment).
pub static RTP_LOSS_PERCENT: Lazy<HistogramVec> = Lazy::new(|| {
    register_histogram_vec!(
        "gsm_sip_bridge_rtp_loss_percent",
        "RTCP-reported or locally-measured packet loss percentage per call",
        &["module", "source"],
        vec![0.0, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0]
    )
    .unwrap()
});

pub static RTP_JITTER_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    register_histogram_vec!(
        "gsm_sip_bridge_rtp_jitter_seconds",
        "RFC 3550 interarrival jitter per call, RTCP-reported or locally measured",
        &["module", "source"],
        vec![0.0, 0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.5]
    )
    .unwrap()
});

/// No `source` label: round-trip time is inherently the far end's report
/// about us, not something this bridge separately measures of itself.
pub static RTP_ROUND_TRIP_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    register_histogram_vec!(
        "gsm_sip_bridge_rtp_round_trip_seconds",
        "RTCP-derived round-trip time per call, where the far end's reports allow deriving one",
        &["module"],
        vec![0.01, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0]
    )
    .unwrap()
});

/// A call that proceeded with no RTCP endpoint at all (tier 3 of
/// `ims::rtcp::bind_rtp_and_rtcp`) — media still carried the call (SC-006),
/// but the conformance obligation this feature closes went unmet for that
/// one call. Should stay at or near zero; a rising rate means the RTP+1
/// convention and the ephemeral-port fallback are both failing routinely,
/// which is itself worth alerting on.
pub static RTCP_UNAVAILABLE_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_rtcp_unavailable_total",
            "Calls that proceeded with no RTCP endpoint obtainable at all"
        ),
        &["module"]
    )
    .unwrap()
});

pub fn register_build_info() {
    BUILD_INFO
        .with_label_values(&[
            env!("CARGO_PKG_VERSION"),
            option_env!("GIT_SHA").unwrap_or("unknown"),
            "2.16",
            env!("CARGO_PKG_RUST_VERSION").len().to_string().as_str(), // placeholder
        ])
        .set(1.0);
}

// ---------------------------------------------------- signal / web UI ------
//
// specs/122-management-webui, contracts/metrics.md.

macro_rules! signal_gauge {
    ($static_name:ident, $metric:literal, $help:literal) => {
        pub static $static_name: Lazy<GaugeVec> = Lazy::new(|| {
            register_gauge_vec!(opts!($metric, $help), &["module", "transport"]).unwrap()
        });
    };
}

signal_gauge!(
    SIGNAL_RSSI_DBM,
    "gsm_sip_bridge_signal_rssi_dbm",
    "Modem RSSI in dBm from AT+CSQ; absent while unknown"
);
signal_gauge!(
    SIGNAL_RSRP_DBM,
    "gsm_sip_bridge_signal_rsrp_dbm",
    "LTE RSRP in dBm; absent off LTE or while unknown"
);
signal_gauge!(
    SIGNAL_RSRQ_DB,
    "gsm_sip_bridge_signal_rsrq_db",
    "LTE RSRQ in dB; absent off LTE or while unknown"
);
signal_gauge!(
    SIGNAL_SINR_DB,
    "gsm_sip_bridge_signal_sinr_db",
    "LTE SINR in dB; absent off LTE or while unknown"
);
signal_gauge!(
    SIGNAL_LAST_READ_SECONDS,
    "gsm_sip_bridge_signal_last_read_seconds",
    "Age, in seconds, of the last signal reading for this module"
);

/// Per `(module, transport)`: when the last reading was taken (unix seconds),
/// so the age can be recomputed at scrape time.
static SIGNAL_READ_AT: Lazy<std::sync::Mutex<std::collections::HashMap<(String, String), u64>>> =
    Lazy::new(Default::default);

/// Exports a reading. A value the modem did not report **removes** its series
/// rather than setting it to 0, so an unknown signal reads as a gap, not as a
/// perfect or an awful one (FR-023).
pub fn set_signal(module: &str, transport: &str, reading: &crate::modules::signal::SignalReading) {
    let labels = [module, transport];
    for (gauge, value) in [
        (&*SIGNAL_RSSI_DBM, reading.rssi_dbm),
        (&*SIGNAL_RSRP_DBM, reading.rsrp_dbm),
        (&*SIGNAL_RSRQ_DB, reading.rsrq_db),
        (&*SIGNAL_SINR_DB, reading.sinr_db),
    ] {
        match value {
            Some(v) => gauge.with_label_values(&labels).set(f64::from(v)),
            None => {
                let _ = gauge.remove_label_values(&labels);
            }
        }
    }
    if let Ok(mut map) = SIGNAL_READ_AT.lock() {
        map.insert((module.to_string(), transport.to_string()), reading.at_unix);
    }
}

/// Recomputes `signal_last_read_seconds` for every line that has been read.
/// Called from the scrape handler, like `agent_last_report_seconds`.
pub fn refresh_signal_age() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Ok(map) = SIGNAL_READ_AT.lock() {
        for ((module, transport), at) in map.iter() {
            SIGNAL_LAST_READ_SECONDS
                .with_label_values(&[module, transport])
                .set(now.saturating_sub(*at) as f64);
        }
    }
}

/// Events written to the timeline, by the part of `kind` before the `:`
/// (`alert_raised`, `tunnel_recovered`, ...), keeping the label closed.
pub static EVENTS_RECORDED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_events_recorded_total",
            "Events recorded to the web UI timeline"
        ),
        &["kind_group"]
    )
    .unwrap()
});

/// Web UI login attempts. Only dereferenced when `[webui]` is enabled, so a
/// deployment without the UI exposes no such series.
pub static WEBUI_LOGINS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        opts!(
            "gsm_sip_bridge_webui_logins_total",
            "Web UI login attempts by outcome (success, invalid, locked_out)"
        ),
        &["outcome"]
    )
    .unwrap()
});
