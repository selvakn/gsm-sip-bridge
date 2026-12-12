//! Turning a deserialised [`raw::RawConfig`] into the runtime [`AppConfig`]:
//! range validation, enum parsing, derived-field defaults, and the two
//! sections whose bad values are deliberately *tolerated* rather than fatal.
//!
//! # Two validation policies, on purpose
//!
//! Most sections are **strict**: a value outside its documented range is a
//! startup error, because a bridge running with a nonsensical SIP port or
//! backoff is not usefully "up".
//!
//! `[scheduled_restart]` and `[alerts]` are **lenient**: a bad value disables
//! that feature and leaves the rest of the bridge running. A preventive
//! nightly modem restart and a Discord alert are both *auxiliary* — refusing
//! to answer calls because a cron expression was mistyped would be a strictly
//! worse outcome than not restarting on schedule. Both log what they rejected.
//!
//! This distinction predates the serde migration and is preserved exactly;
//! several tests pin it.

use super::raw::*;
use super::*;
use crate::error::{BridgeError, BridgeResult};

/// Rejects a value outside its documented range, naming the key and the range.
/// `reg_rejected_cooldown_sec`'s accepted range (specs/089 contracts/config.md):
/// the floor keeps an operator from configuring the #124 loop back in.
const REG_REJECTED_COOLDOWN_RANGE: std::ops::RangeInclusive<u64> = 60..=86400;
/// `sms_rp_ack_timeout_sec`'s accepted range. The floor keeps a value typed
/// as if in minutes from resending every SMS part before its RP-ACK can
/// come back — which is how a part gets delivered twice.
const SMS_RP_ACK_TIMEOUT_RANGE: std::ops::RangeInclusive<u64> = 30..=3600;
/// `[sms].outbox_capacity`'s accepted range. A line needs room for at least
/// one message; the ceiling only keeps a typo from holding an unbounded backlog
/// in an agent's memory. The outbox's RP-MRs do not depend on it: at most
/// `MAX_PARTS_IN_FLIGHT` parts are out at once however many messages wait.
const SMS_OUTBOX_CAPACITY_RANGE: std::ops::RangeInclusive<usize> = 1..=1024;

fn in_range<T>(value: T, key: &str, range: std::ops::RangeInclusive<T>) -> BridgeResult<T>
where
    T: PartialOrd + std::fmt::Display + Copy,
{
    if range.contains(&value) {
        Ok(value)
    } else {
        Err(BridgeError::Config(format!(
            "field {key} must be in {}..={}, got {value}",
            range.start(),
            range.end()
        )))
    }
}

/// Like [`in_range`] but for the lenient sections: out-of-range logs and
/// yields `None` so the caller can fall back rather than fail startup.
fn in_range_or_warn<T>(value: T, key: &str, range: std::ops::RangeInclusive<T>) -> Option<T>
where
    T: PartialOrd + std::fmt::Display + Copy,
{
    if range.contains(&value) {
        Some(value)
    } else {
        tracing::warn!(
            key,
            value = %value,
            "value out of range; falling back to the default"
        );
        None
    }
}

/// `[vowifi].dpd_delay_sec`: `0` (off), or 10–3600 (specs/098 R6). Below 10
/// the 30s supervisor tick cannot tell a false dead peer from a real one;
/// above an hour it is effectively off, which is what `0` is for.
fn dpd_delay_sec(value: u64) -> BridgeResult<u64> {
    if value == 0 || (10..=3600).contains(&value) {
        Ok(value)
    } else {
        Err(BridgeError::Config(format!(
            "field vowifi.dpd_delay_sec must be 0 or between 10 and 3600, got {value}"
        )))
    }
}

fn require_non_empty(value: &str, key: &str) -> BridgeResult<()> {
    if value.is_empty() {
        return Err(BridgeError::Config(format!(
            "required field {key} is missing"
        )));
    }
    Ok(())
}

// ------------------------------------------------------------------ sip ----

/// Rejects a key that is set but would have no effect in SIP-server mode.
///
/// A warning would be the softer choice, but this project already treats "a key
/// that silently does nothing" as the failure worth being strict about — it is
/// why `deny_unknown_fields` was adopted. An operator who leaves a PBX address
/// in place while enabling server mode has misunderstood the mode; telling them
/// at startup costs one restart, whereas a warning in a log nobody is watching
/// costs a debugging session (spec 024, research.md R-010).
fn forbid_in_server_mode(is_set: bool, key: &str, because: &str) -> BridgeResult<()> {
    if is_set {
        return Err(BridgeError::Config(format!(
            "field {key} has no effect when [sip_server].enabled = true — {because}. Remove it."
        )));
    }
    Ok(())
}

/// Resolves `[sip].public_addr` to a concrete IPv4 `IpAddr`, exactly once,
/// here at config-build (process-startup) time — never later, and never
/// again. An IP literal is used directly with no DNS query; a hostname is
/// resolved via the OS resolver, taking its first IPv4 result (skipping any
/// IPv6 ones — see below). Either way the *resolved* value is what every
/// PJSIP transport/account config downstream ever sees — `pjsua-safe` has no
/// `[sip].public_addr` string to re-resolve, by construction, which is what
/// keeps a hostname here from ever costing a blocking DNS lookup in the
/// call-answering path (`Account::set_identity` rebuilds its config on every
/// inbound SIP-server-mode call — see `specs/050-sip-public-addr/
/// research.md` Decision 2, and `2a04eae`, the unrelated bug this must not
/// reintroduce a variant of).
///
/// IPv4-only is deliberate, not an oversight: `pjsua-safe::Endpoint::create`
/// only ever creates `PJSIP_TRANSPORT_UDP`/`_TCP`/`_TLS` — the IPv4 transport
/// variants, never `_UDP6`/`_TCP6`/`_TLS6` — so an IPv6 `public_addr` would
/// be advertised in Contact/Via/SDP with no matching IPv6 signaling socket
/// actually listening, breaking registration and every call. Rejecting it
/// here, at config load, turns that into a clear startup error instead of
/// silent broken SIP.
fn resolve_public_addr(value: &str) -> BridgeResult<std::net::IpAddr> {
    if let Ok(ip) = value.parse::<std::net::IpAddr>() {
        return require_ipv4(ip, value);
    }
    use std::net::ToSocketAddrs;
    let resolved = (value, 0u16)
        .to_socket_addrs()
        .ok()
        .and_then(|addrs| addrs.map(|addr| addr.ip()).find(std::net::IpAddr::is_ipv4));
    resolved.ok_or_else(|| {
        BridgeError::Config(format!(
            "field sip.public_addr {value:?} is not a valid IPv4 address and \
             could not be resolved to one (this bridge's SIP transport is \
             IPv4-only; an IPv6-only hostname cannot be used here)"
        ))
    })
}

fn require_ipv4(ip: std::net::IpAddr, original: &str) -> BridgeResult<std::net::IpAddr> {
    if ip.is_ipv4() {
        Ok(ip)
    } else {
        Err(BridgeError::Config(format!(
            "field sip.public_addr {original:?} is an IPv6 address, but this \
             bridge's SIP transport is IPv4-only — advertising it would \
             break registration and calls rather than fix them"
        )))
    }
}

fn build_sip(raw: RawSip, server: &SipServerConfig) -> BridgeResult<SipConfig> {
    if server.enabled {
        forbid_in_server_mode(
            !raw.server.is_empty(),
            "sip.server",
            "there is no PBX to register to in this mode",
        )?;
        forbid_in_server_mode(
            !raw.username.is_empty(),
            "sip.username",
            "the bridge does not register anywhere in this mode; phone accounts \
             live in [[sip_server.account]]",
        )?;
        forbid_in_server_mode(
            !raw.password.expose_secret().is_empty(),
            "sip.password",
            "the bridge does not register anywhere in this mode; phone passwords \
             live in [[sip_server.account]]",
        )?;
        if raw.local_port == server.listen_port {
            return Err(BridgeError::Config(format!(
                "[sip].local_port and [sip_server].listen_port are both {}, but they are two \
                 separate SIP endpoints and cannot share one UDP port. \
                 [sip_server].listen_port is what your IP phones register to — leave it and move \
                 the bridge's own calling port instead, e.g. [sip].local_port = 5062",
                server.listen_port
            )));
        }
        if !raw.transport.eq_ignore_ascii_case("udp") {
            return Err(BridgeError::Config(format!(
                "field sip.transport must be \"udp\" when [sip_server].enabled = true \
                 (the embedded registrar is UDP-only), got {:?}",
                raw.transport
            )));
        }
    } else {
        require_non_empty(&raw.server, "sip.server")?;
        require_non_empty(&raw.username, "sip.username")?;
        require_non_empty(raw.password.expose_secret(), "sip.password")?;
    }

    let transport = match raw.transport.to_ascii_lowercase().as_str() {
        "udp" => SipTransport::Udp,
        "tcp" => SipTransport::Tcp,
        "tls" => SipTransport::Tls,
        other => {
            return Err(BridgeError::Config(format!(
                "field sip.transport must be one of udp/tcp/tls, got {other:?}"
            )))
        }
    };

    let tls_verify = match raw.tls_verify.to_ascii_lowercase().as_str() {
        "strict" => TlsVerify::Strict,
        "skip" => TlsVerify::Skip,
        other => {
            return Err(BridgeError::Config(format!(
                "field sip.tls_verify must be one of strict/skip, got {other:?}"
            )))
        }
    };
    if tls_verify == TlsVerify::Skip {
        tracing::warn!(
            "sip.tls_verify = \"skip\" disables certificate validation — \
             diagnostics only, never production"
        );
    }

    // Defaulting the display name to the username keeps caller ID meaningful
    // without making every deployment set two fields. In server mode there is
    // no `sip.username` (it is forbidden above), so the ringing account stands
    // in — that is the identity the phone sees calls arrive from.
    let display_name = raw.display_name.clone().unwrap_or_else(|| {
        if server.enabled {
            server.ring_aor.clone()
        } else {
            raw.username.clone()
        }
    });

    let public_addr = raw
        .public_addr
        .as_deref()
        .map(resolve_public_addr)
        .transpose()?;

    let codecs = raw.codecs.as_deref().map(parse_phone_codecs).transpose()?;
    let reject_statuses = match raw.reject_statuses.as_deref() {
        Some(values) => parse_reject_statuses(values)?,
        None => RejectStatuses::defaults(),
    };

    Ok(SipConfig {
        server: raw.server,
        port: in_range(raw.port, "sip.port", 1..=65535)?,
        display_name,
        username: raw.username,
        password: raw.password,
        transport,
        local_port: in_range(raw.local_port, "sip.local_port", 1..=65535)?,
        tls_verify,
        public_addr,
        codecs,
        amr_octet_align: raw.amr_octet_align,
        reject_statuses,
    })
}

/// Validate `[sip].reject_statuses` (spec 099, FR-007). Every failure names
/// the key and the offending value.
fn parse_reject_statuses(values: &[i64]) -> BridgeResult<RejectStatuses> {
    let mut statuses = Vec::with_capacity(values.len());
    for &value in values {
        match u16::try_from(value) {
            Ok(status) if (400..=699).contains(&status) => statuses.push(status),
            _ => {
                return Err(BridgeError::Config(format!(
                    "[sip].reject_statuses: {value} is not a failure status (expected 400-699)"
                )))
            }
        }
    }
    Ok(RejectStatuses::with_extra(statuses))
}

/// Validate `[sip].codecs` (spec 085, FR-010). Every failure names the key.
fn parse_phone_codecs(names: &[String]) -> BridgeResult<Vec<PhoneCodec>> {
    let err = |reason: String| BridgeError::Config(format!("[sip].codecs: {reason}"));
    let accepted = || {
        PhoneCodec::ALL
            .iter()
            .map(|c| c.config_name())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if names.is_empty() {
        return Err(err(format!(
            "the list is empty; omit the key for the default order, or list some of: {}",
            accepted()
        )));
    }
    let mut out: Vec<PhoneCodec> = Vec::with_capacity(names.len());
    for name in names {
        let codec = PhoneCodec::parse(name).ok_or_else(|| {
            err(format!(
                "unknown codec {name:?}; accepted names (case-insensitive): {}",
                accepted()
            ))
        })?;
        if out.contains(&codec) {
            return Err(err(format!("duplicate entry {name:?}")));
        }
        out.push(codec);
    }
    if !out.contains(&PhoneCodec::Pcmu) {
        return Err(err(
            "PCMU is required: the bridge's internal link between its two agents \
             falls back to it, so it cannot be removed"
                .to_string(),
        ));
    }
    Ok(out)
}

// --------------------------------------------------------------- others ----

fn build_bridge(raw: RawBridge, server: &SipServerConfig) -> BridgeResult<BridgeSection> {
    if server.enabled {
        forbid_in_server_mode(
            !raw.sip_destination.is_empty(),
            "bridge.sip_destination",
            "the call destination in this mode is [sip_server].ring_aor",
        )?;
    }
    Ok(BridgeSection {
        sip_destination: raw.sip_destination,
        sip_dial_timeout_sec: in_range(
            raw.sip_dial_timeout_sec,
            "bridge.sip_dial_timeout_sec",
            5..=120,
        )?,
    })
}

fn build_sms(raw: RawSms) -> BridgeResult<SmsConfig> {
    Ok(SmsConfig {
        enabled: raw.enabled,
        discord_webhook_url: raw.discord_webhook_url,
        db_path: raw.db_path,
        retry_enabled: raw.retry_enabled,
        retry_interval_sec: in_range(
            raw.retry_interval_sec,
            "sms.retry_interval_sec",
            60..=86_400,
        )?,
        retry_max_age_sec: in_range(
            raw.retry_max_age_sec,
            "sms.retry_max_age_sec",
            3_600..=2_592_000,
        )?,
        outbox_capacity: in_range(
            raw.outbox_capacity,
            "sms.outbox_capacity",
            SMS_OUTBOX_CAPACITY_RANGE,
        )?,
        request_status_reports: raw.request_status_reports,
        status_report_timeout_sec: in_range(
            raw.status_report_timeout_sec,
            "sms.status_report_timeout_sec",
            3_600..=2_592_000,
        )?,
    })
}

fn build_metrics(raw: RawMetrics) -> BridgeResult<MetricsConfig> {
    Ok(MetricsConfig {
        port: in_range(raw.port, "metrics.port", 1..=65535)?,
        agent_report_interval_seconds: in_range(
            raw.agent_report_interval_seconds,
            "metrics.agent_report_interval_seconds",
            1..=3600,
        )?,
        signal_poll_interval_seconds: signal_poll_interval(raw.signal_poll_interval_seconds),
    })
}

/// `0` disables polling; 1–19 is raised to the 20s sweep interval, because a
/// faster poll could not be honoured by the loops it piggy-backs on.
fn signal_poll_interval(value: u64) -> u64 {
    if value != 0 && value < MIN_SIGNAL_POLL_INTERVAL_SECONDS {
        tracing::warn!(
            value,
            raised_to = MIN_SIGNAL_POLL_INTERVAL_SECONDS,
            "metrics.signal_poll_interval_seconds is below the sweep interval; raising it"
        );
        MIN_SIGNAL_POLL_INTERVAL_SECONDS
    } else {
        value
    }
}

/// `[webui]`. Cross-section port clashes are checked by [`build`], once
/// `[metrics]`, `[sip]` and `[sip_server]` are all built.
fn build_webui(raw: RawWebui) -> BridgeResult<WebuiConfig> {
    if raw.listen_addr.parse::<std::net::IpAddr>().is_err() {
        return Err(BridgeError::Config(format!(
            "field webui.listen_addr must be an IP address, got {:?}",
            raw.listen_addr
        )));
    }
    if raw.port == 0 {
        return Err(BridgeError::Config(
            "field webui.port must be non-zero".into(),
        ));
    }
    if raw.enabled && raw.password.expose_secret().is_empty() {
        return Err(BridgeError::Config(
            "webui.password must be set when webui.enabled = true \
             (prefer password = \"env:WEBUI_PASSWORD\")"
                .into(),
        ));
    }
    let has_scheme =
        raw.grafana_url.starts_with("http://") || raw.grafana_url.starts_with("https://");
    if !raw.grafana_url.is_empty() && !has_scheme {
        return Err(BridgeError::Config(format!(
            "field webui.grafana_url must start with http:// or https://, got {:?}",
            raw.grafana_url
        )));
    }
    Ok(WebuiConfig {
        enabled: raw.enabled,
        listen_addr: raw.listen_addr,
        port: raw.port,
        password: raw.password,
        grafana_url: raw.grafana_url,
    })
}

fn check_webui_port_clash(
    webui: &WebuiConfig,
    metrics: &MetricsConfig,
    sip: &SipConfig,
    sip_server: &SipServerConfig,
) -> BridgeResult<()> {
    if !webui.enabled {
        return Ok(());
    }
    let clashes = [
        ("metrics.port", metrics.port),
        ("sip.port", sip.port),
        (
            "sip_server.listen_port",
            if sip_server.enabled {
                sip_server.listen_port
            } else {
                0
            },
        ),
    ];
    for (key, port) in clashes {
        if port == webui.port {
            return Err(BridgeError::Config(format!(
                "webui.port {} clashes with {key}; pick a different port",
                webui.port
            )));
        }
    }
    Ok(())
}

fn build_modules(raw: RawModules) -> BridgeResult<ModulesConfig> {
    Ok(ModulesConfig {
        retry_interval_sec: in_range(
            raw.retry_interval_sec,
            "modules.retry_interval_sec",
            5..=600,
        )?,
        max_concurrent: in_range(raw.max_concurrent, "modules.max_concurrent", 1..=8)? as u32,
    })
}

fn build_resilience(raw: RawResilience) -> BridgeResult<ResilienceConfig> {
    Ok(ResilienceConfig {
        initial_backoff_sec: in_range(
            raw.initial_backoff_sec,
            "resilience.initial_backoff_sec",
            1..=600,
        )?,
        max_backoff_sec: in_range(raw.max_backoff_sec, "resilience.max_backoff_sec", 1..=3600)?,
        max_retries: in_range(raw.max_retries, "resilience.max_retries", 1..=1000)? as u32,
        network_loss_timeout_sec: in_range(
            raw.network_loss_timeout_sec,
            "resilience.network_loss_timeout_sec",
            10..=600,
        )?,
        network_poll_interval_sec: in_range(
            raw.network_poll_interval_sec,
            "resilience.network_poll_interval_sec",
            5..=300,
        )?,
    })
}

fn build_control(raw: RawControl) -> BridgeResult<ControlConfig> {
    Ok(ControlConfig {
        socket_path: raw.socket_path,
    })
}

fn build_logging(raw: RawLogging) -> BridgeResult<LoggingConfig> {
    let level = raw.level.to_ascii_lowercase();
    if !LOGGING_LEVELS.contains(&level.as_str()) {
        return Err(BridgeError::Config(format!(
            "field logging.level must be one of {}, got {:?}",
            LOGGING_LEVELS.join("/"),
            raw.level
        )));
    }
    Ok(LoggingConfig { level })
}

/// ALSA ring-buffer depth. Its own message rather than `in_range`'s generic
/// one because the unit matters to whoever has to fix it.
fn latency_ms(value: u32, key: &str) -> BridgeResult<u32> {
    if !(20..=2000).contains(&value) {
        return Err(BridgeError::Config(format!(
            "audio.{key} must be 20\u{2013}2000 (ms); got {value}"
        )));
    }
    Ok(value)
}

fn build_audio(raw: RawAudio) -> BridgeResult<AudioConfig> {
    let profile = match raw.profile.to_ascii_lowercase().as_str() {
        "lan" => AudioProfile::Lan,
        "wan" => AudioProfile::Wan,
        other => {
            return Err(BridgeError::Config(format!(
                "field audio.profile must be one of lan/wan, got {other:?}"
            )))
        }
    };
    Ok(AudioConfig {
        settings: AudioProfileSettings::for_profile(&profile),
        profile,
        vad: raw.vad,
        snd_rec_latency_ms: latency_ms(raw.snd_rec_latency_ms, "snd_rec_latency_ms")?,
        snd_play_latency_ms: latency_ms(raw.snd_play_latency_ms, "snd_play_latency_ms")?,
        rtp_reorder_wait_ms: raw.rtp_reorder_wait_ms,
    })
}

fn build_modem_audio(raw: RawModemAudio) -> BridgeResult<ModemAudioConfig> {
    if let Some(g) = raw.rx_gain {
        in_range(g, "modem_audio.rx_gain", 0..=65535)?;
    }
    if let Some(e) = raw.eec_mode {
        in_range(e, "modem_audio.eec_mode", 0..=65535)?;
    }
    if !(0.0..=2.0).contains(&raw.tx_level) {
        return Err(BridgeError::Config(format!(
            "field modem_audio.tx_level must be in 0..=2, got {}",
            raw.tx_level
        )));
    }
    // 0 means "leave at SCHED_OTHER"; any other value must be a valid
    // SCHED_FIFO priority.
    if raw.rt_audio_prio != 0 && !(1..=99).contains(&raw.rt_audio_prio) {
        return Err(BridgeError::Config(format!(
            "modem_audio.rt_audio_prio must be 0 (off) or 1\u{2013}99 \
             (SCHED_FIFO priority); got {}",
            raw.rt_audio_prio
        )));
    }
    Ok(ModemAudioConfig {
        rx_gain: raw.rx_gain,
        eec_mode: raw.eec_mode,
        tx_level: raw.tx_level,
        rt_audio_prio: raw.rt_audio_prio,
    })
}

// --------------------------------------------- scheduled_restart (lenient) --

fn build_scheduled_restart(raw: RawScheduledRestart) -> ScheduledRestartConfig {
    let d = ScheduledRestartConfig::default();
    if !raw.enabled {
        return ScheduledRestartConfig {
            enabled: false,
            ..d
        };
    }

    if raw.cron.is_empty() {
        tracing::error!("scheduled_restart.cron is empty; scheduled restart disabled for this run");
        return ScheduledRestartConfig::disabled();
    }

    let start_jitter = in_range_or_warn(
        raw.start_jitter_seconds,
        "scheduled_restart.start_jitter_seconds",
        0..=86400,
    );
    let gap = in_range_or_warn(
        raw.inter_card_gap_seconds,
        "scheduled_restart.inter_card_gap_seconds",
        0..=3600,
    );
    let gap_jitter = in_range_or_warn(
        raw.inter_card_gap_jitter_seconds,
        "scheduled_restart.inter_card_gap_jitter_seconds",
        0..=3600,
    );

    let (Some(start_jitter), Some(gap), Some(gap_jitter)) = (start_jitter, gap, gap_jitter) else {
        return ScheduledRestartConfig::disabled();
    };

    // Jitter larger than the gap could order two cards' restarts backwards,
    // defeating the point of spacing them at all.
    if gap_jitter > gap {
        tracing::error!(
            jitter = gap_jitter,
            gap,
            "scheduled_restart.inter_card_gap_jitter_seconds must be <= \
             inter_card_gap_seconds; scheduled restart disabled for this run"
        );
        return ScheduledRestartConfig::disabled();
    }

    // The same parser the card pool uses, so a schedule that validates here
    // is one the pool can arm.
    if let Err(e) = crate::modules::scheduler::parse_cron_5field(&raw.cron) {
        tracing::error!(
            cron = %raw.cron,
            error = %e,
            "scheduled_restart.cron is not a valid 5-field cron expression; \
             scheduled restart disabled for this run"
        );
        return ScheduledRestartConfig::disabled();
    }

    if raw.restart_mode != "full" && raw.restart_mode != "radio" {
        tracing::error!(
            restart_mode = %raw.restart_mode,
            "scheduled_restart.restart_mode must be \"full\" or \"radio\"; \
             scheduled restart disabled for this run"
        );
        return ScheduledRestartConfig::disabled();
    }

    ScheduledRestartConfig {
        enabled: true,
        cron: raw.cron,
        start_jitter_seconds: start_jitter,
        inter_card_gap_seconds: gap,
        inter_card_gap_jitter_seconds: gap_jitter,
        restart_mode: raw.restart_mode,
    }
}

// ------------------------------------------------------- alerts (lenient) --

fn category(raw: Option<RawAlertCategory>, default_enabled: bool) -> CategoryAlertConfig {
    let raw = raw.unwrap_or_default();
    CategoryAlertConfig {
        enabled: raw.enabled.unwrap_or(default_enabled),
        webhook_url_override: raw.discord_webhook_url,
    }
}

/// What `[alerts.sms]` means when the section says nothing at all: exactly
/// what `[sms]` already said. A deployment written before `[alerts]` existed
/// keeps forwarding SMS to the same webhook without touching its config.
fn legacy_sms_category(sms: &SmsConfig) -> CategoryAlertConfig {
    let webhook = sms.discord_webhook_url.expose_secret();
    CategoryAlertConfig {
        enabled: sms.enabled,
        webhook_url_override: (!webhook.is_empty()).then(|| Secret::new(webhook.clone())),
    }
}

fn build_alerts(raw: RawAlerts, sms: &SmsConfig) -> AlertsConfig {
    let d = AlertsConfig::default();

    let sms_cat = match raw.sms {
        None => legacy_sms_category(sms),
        Some(c) => category(Some(c), sms.enabled),
    };

    let ml_raw = raw.module_lifecycle.unwrap_or_default();
    let module_lifecycle = CategoryAlertConfig {
        enabled: ml_raw.enabled.unwrap_or(false),
        webhook_url_override: ml_raw.discord_webhook_url,
    };
    let module_lifecycle_thresholds = ModuleLifecycleThresholds {
        at_worker_unresponsive_sec: ml_raw
            .at_worker_unresponsive_sec
            .and_then(|v| {
                in_range_or_warn(
                    v,
                    "alerts.module_lifecycle.at_worker_unresponsive_sec",
                    5..=600,
                )
            })
            .unwrap_or(d.module_lifecycle_thresholds.at_worker_unresponsive_sec),
    };

    let tf_raw = raw.tunnel_failure.unwrap_or_default();
    let tunnel_failure = CategoryAlertConfig {
        enabled: tf_raw.enabled.unwrap_or(false),
        webhook_url_override: tf_raw.discord_webhook_url,
    };
    let tunnel_failure_thresholds = TunnelFailureThresholds {
        unhealthy_sec: tf_raw
            .unhealthy_sec
            .and_then(|v| in_range_or_warn(v, "alerts.tunnel_failure.unhealthy_sec", 30..=3600))
            .unwrap_or(d.tunnel_failure_thresholds.unhealthy_sec),
    };

    let rl_raw = raw.registration_loss.unwrap_or_default();
    let registration_loss = CategoryAlertConfig {
        enabled: rl_raw.enabled.unwrap_or(false),
        webhook_url_override: rl_raw.discord_webhook_url,
    };
    let registration_loss_thresholds = RegistrationLossThresholds {
        unhealthy_sec: rl_raw
            .unhealthy_sec
            .and_then(|v| in_range_or_warn(v, "alerts.registration_loss.unhealthy_sec", 30..=3600))
            .unwrap_or(d.registration_loss_thresholds.unhealthy_sec),
    };

    let gcl_raw = raw.gm_connection_lost.unwrap_or_default();
    let gm_connection_lost = CategoryAlertConfig {
        // Defaults enabled (specs/028): a registered line whose Gm connection
        // cannot be restored is an incident, not an opt-in.
        enabled: gcl_raw.enabled.unwrap_or(true),
        webhook_url_override: gcl_raw.discord_webhook_url,
    };
    let gm_connection_lost_thresholds = GmConnectionLostThresholds {
        unhealthy_sec: gcl_raw
            .unhealthy_sec
            .and_then(|v| in_range_or_warn(v, "alerts.gm_connection_lost.unhealthy_sec", 30..=3600))
            .unwrap_or(d.gm_connection_lost_thresholds.unhealthy_sec),
    };

    let ppe_raw = raw.pcscf_pool_exhausted.unwrap_or_default();
    let pcscf_pool_exhausted = CategoryAlertConfig {
        // Defaults enabled, like `gm_connection_lost` (specs/097): a line
        // rebuilt over and over because the carrier keeps handing out a dead
        // P-CSCF is down until the carrier fixes it, and only a person can
        // chase that.
        enabled: ppe_raw.enabled.unwrap_or(true),
        webhook_url_override: ppe_raw.discord_webhook_url,
    };
    let pcscf_pool_exhausted_thresholds = PcscfPoolExhaustedThresholds {
        unhealthy_sec: ppe_raw
            .unhealthy_sec
            .and_then(|v| {
                in_range_or_warn(v, "alerts.pcscf_pool_exhausted.unhealthy_sec", 30..=3600)
            })
            .unwrap_or(d.pcscf_pool_exhausted_thresholds.unhealthy_sec),
    };

    AlertsConfig {
        // Falls back to the legacy `[sms].discord_webhook_url` so a
        // deployment that never adopted `[alerts]` keeps its SMS forwarding.
        default_webhook_url: raw
            .discord_webhook_url
            .unwrap_or_else(|| sms.discord_webhook_url.clone()),
        instance_name: raw.instance_name.filter(|s| !s.is_empty()),
        event_retention_days: raw
            .event_retention_days
            .and_then(|v| in_range_or_warn(v, "alerts.event_retention_days", 1..=u32::MAX))
            .unwrap_or(d.event_retention_days),
        sms: sms_cat,
        module_lifecycle,
        registration_loss,
        tunnel_failure,
        missed_call: category(raw.missed_call, false),
        line_discovery_failed: category(raw.line_discovery_failed, false),
        gm_connection_lost,
        pcscf_pool_exhausted,
        module_lifecycle_thresholds,
        tunnel_failure_thresholds,
        registration_loss_thresholds,
        gm_connection_lost_thresholds,
        pcscf_pool_exhausted_thresholds,
    }
}

// --------------------------------------------------------- vowifi / volte --

fn digits(s: &str, key: &str, len: std::ops::RangeInclusive<usize>) -> BridgeResult<()> {
    if !s.chars().all(|c| c.is_ascii_digit()) || !len.contains(&s.len()) {
        return Err(BridgeError::Config(format!(
            "field {key} must be {}-{} ASCII digits, got {s:?}",
            len.start(),
            len.end()
        )));
    }
    Ok(())
}

/// A line's `did` (specs/168-line-did): an optional leading `+`, then 1 to
/// 32 digits. Digits only, so it is a valid SIP URI user part as it stands
/// and compares with a caller ID the same way however a PBX writes it.
fn line_did(did: Option<String>, key: &str) -> BridgeResult<Option<String>> {
    if let Some(value) = &did {
        digits(value.strip_prefix('+').unwrap_or(value), key, 1..=32)?;
    }
    Ok(did)
}

fn build_vowifi(raw: RawVowifi) -> BridgeResult<VowifiConfig> {
    let mut line_overrides = Vec::with_capacity(raw.line.len());
    for (i, l) in raw.line.into_iter().enumerate() {
        // Half a PLMN is not usable: the pair is what identifies the home
        // network, and one without the other silently falls back to
        // auto-derivation, which is not what the operator asked for.
        if l.mcc.is_some() != l.mnc.is_some() {
            return Err(BridgeError::Config(format!(
                "vowifi.line[{i}]: mcc and mnc must be set together"
            )));
        }
        if let Some(imsi) = &l.imsi_override {
            digits(imsi, "vowifi.line.imsi_override", 6..=15)?;
        }
        if let Some(imei) = &l.imei_override {
            digits(imei, "vowifi.line.imei_override", 14..=16)?;
        }
        if l.pcsc_reader {
            if l.modem_serial.is_some() || l.modem_port.is_some() {
                return Err(BridgeError::Config(format!(
                    "vowifi.line[{i}]: pcsc_reader = true cannot be combined with \
                     modem_serial/modem_port — a line is either modem-backed or \
                     card-reader-backed, never both"
                )));
            }
            // `mcc`/`mnc` are optional here, exactly as on a modem line:
            // both derive from files on the card itself (EF_IMSI for the
            // digits, EF_AD for the MNC length), which `vowifi-plmn
            // --pcsc-imsi` reads over PC/SC with no modem involved. Only the
            // legacy `AT+COPS` fallback is modem-only, so a card whose EF_AD
            // omits the MNC-length byte is the one case that still needs
            // them pinned — and it fails loudly at startup saying so.
            //
            // `imsi_override` stays mandatory, but not because the IMSI is
            // unreadable — `PcscTransport::connect` reads EF_IMSI off every
            // candidate reader. It is the *reader-to-line binding key*:
            // which physical card this line owns has to be known before any
            // card session exists, and strongSwan's `eap-sim-pcsc` needs it
            // in the rendered NAI at orchestration time for the same reason.
            if l.imsi_override.is_none() {
                return Err(BridgeError::Config(format!(
                    "vowifi.line[{i}]: pcsc_reader = true requires imsi_override \
                     — it names which reader's card this line owns"
                )));
            }
        }
        line_overrides.push(VowifiLineOverride {
            modem_serial: l.modem_serial,
            modem_port: l.modem_port,
            mcc: l.mcc,
            mnc: l.mnc,
            imsi_override: l.imsi_override,
            imei_override: l.imei_override,
            pcsc_reader: l.pcsc_reader,
            sim_drop_recovery: l.sim_drop_recovery,
            msisdn: l.msisdn,
            did: line_did(l.did, "vowifi.line.did")?,
            reg_rejected_cooldown_sec: l
                .reg_rejected_cooldown_sec
                .map(|v| {
                    in_range(
                        v,
                        "vowifi.line.reg_rejected_cooldown_sec",
                        REG_REJECTED_COOLDOWN_RANGE,
                    )
                })
                .transpose()?,
            call_waiting: l.call_waiting,
            propagate_hold: l.propagate_hold,
            tunnel_address_family: l
                .tunnel_address_family
                .map(|v| {
                    v.parse::<TunnelAddressFamily>().map_err(|e| {
                        BridgeError::Config(format!("vowifi.line[{i}].tunnel_address_family {e}"))
                    })
                })
                .transpose()?,
        });
    }

    // Two `pcsc_reader` lines sharing an IMSI would both resolve to the same
    // physical card, leaving whatever SIM the other line meant unused
    // (specs/023-omnikey-pcsc-vowifi).
    let mut seen = std::collections::HashSet::new();
    for o in line_overrides.iter().filter(|o| o.pcsc_reader) {
        if let Some(imsi) = &o.imsi_override {
            if !seen.insert(imsi.clone()) {
                return Err(BridgeError::Config(format!(
                    "two [[vowifi.line]] entries with pcsc_reader = true share \
                     imsi_override {imsi:?}; each card-reader line must name its \
                     own card"
                )));
            }
        }
    }

    let tunnel_address_family = raw
        .tunnel_address_family
        .parse::<TunnelAddressFamily>()
        .map_err(|e| BridgeError::Config(format!("vowifi.tunnel_address_family {e}")))?;
    // Checked here, before discovery merges the two levels, so the error can
    // say which one set it (specs/092 research R5). The swu dialer always
    // negotiates both families and has no knob for this.
    if raw.tunnel_engine == "swu" {
        let narrowed = std::iter::once((
            "vowifi.tunnel_address_family".to_string(),
            tunnel_address_family,
        ))
        .chain(line_overrides.iter().enumerate().filter_map(|(i, o)| {
            o.tunnel_address_family
                .map(|f| (format!("vowifi.line[{i}].tunnel_address_family"), f))
        }))
        .find(|(_, f)| *f != TunnelAddressFamily::Dual);
        if let Some((key, family)) = narrowed {
            return Err(BridgeError::Config(format!(
                "{key} = \"{family}\" requires tunnel_engine = \"strongswan\" (the swu \
                 engine always negotiates both families); remove it or set \"dual\""
            )));
        }
    }

    let pcscd = raw
        .pcscd
        .parse::<PcscdMode>()
        .map_err(|e| BridgeError::Config(format!("vowifi.pcscd {e}")))?;
    // The host's pcscd serves modem-backed lines too: it loads the vpcd
    // reader from the same `/etc/reader.conf.d/vpcd` that `supervise`
    // writes. Only the swu engine has no use for any pcscd.
    if pcscd == PcscdMode::External && raw.enabled && raw.tunnel_engine != "strongswan" {
        return Err(BridgeError::Config(
            "vowifi.pcscd = \"external\" requires tunnel_engine = \"strongswan\" \
             (the swu engine does not use pcscd)"
                .to_string(),
        ));
    }

    // Derived fields keep their placeholder defaults here and are overwritten
    // per line by `vowifi::discovery::resolve_one_line`. They are not TOML
    // keys — see `raw::RawVowifi`.
    let d = VowifiConfig::default();
    Ok(VowifiConfig {
        enabled: raw.enabled,
        use_tcp: raw.use_tcp,
        sec_agree: raw.sec_agree,
        register_request_uri: {
            if raw.register_request_uri != "pcscf" && raw.register_request_uri != "home-domain" {
                return Err(BridgeError::Config(format!(
                    "vowifi.register_request_uri must be \"pcscf\" or \"home-domain\", got {:?}",
                    raw.register_request_uri
                )));
            }
            raw.register_request_uri
        },
        gm_auth_alg: {
            const OK: [&str; 3] = ["", "hmac-sha-1-96", "hmac-md5-96"];
            if !OK.contains(&raw.gm_auth_alg.as_str()) {
                return Err(BridgeError::Config(format!(
                    "vowifi.gm_auth_alg must be \"hmac-sha-1-96\", \"hmac-md5-96\", \
                     or \"\" (follow the network's preference), got {:?}",
                    raw.gm_auth_alg
                )));
            }
            raw.gm_auth_alg
        },
        gm_cipher_alg: {
            const OK: [&str; 3] = ["", "aes-cbc", "null"];
            if !OK.contains(&raw.gm_cipher_alg.as_str()) {
                return Err(BridgeError::Config(format!(
                    "vowifi.gm_cipher_alg must be \"aes-cbc\", \"null\", \
                     or \"\" (follow the network's preference), got {:?}",
                    raw.gm_cipher_alg
                )));
            }
            raw.gm_cipher_alg
        },
        respond_on_client: raw.respond_on_client,
        sms_delivery_report: raw.sms_delivery_report,
        sms_report_pcscf_route: raw.sms_report_pcscf_route,
        respect_caller_privacy: raw.respect_caller_privacy,
        reg_rejected_cooldown_sec: in_range(
            raw.reg_rejected_cooldown_sec,
            "vowifi.reg_rejected_cooldown_sec",
            REG_REJECTED_COOLDOWN_RANGE,
        )?,
        sms_rp_ack_timeout_sec: in_range(
            raw.sms_rp_ack_timeout_sec,
            "vowifi.sms_rp_ack_timeout_sec",
            SMS_RP_ACK_TIMEOUT_RANGE,
        )?,
        call_waiting: raw.call_waiting,
        propagate_hold: raw.propagate_hold,
        originating_headers: {
            let mut set = crate::config::OriginatingHeaders::default();
            for token in &raw.originating_headers {
                match token.as_str() {
                    "icsi" => set.icsi = true,
                    "preferred-identity" => set.preferred_identity = true,
                    "supported" => set.supported = true,
                    "allow" => set.allow = true,
                    other => {
                        return Err(BridgeError::Config(format!(
                            "vowifi.originating_headers: unknown entry {other:?}; \
                             accepted entries are {:?}",
                            crate::config::OriginatingHeaders::TOKENS
                        )))
                    }
                }
            }
            set
        },
        pcscf_source_path: raw.pcscf_source_path,
        control_port: in_range(raw.control_port, "vowifi.control_port", 1..=65535)?,
        wideband: raw.wideband,
        watchdog_recovery_enabled: raw.watchdog_recovery_enabled,
        apn: raw.apn,
        epdg_fqdn: raw.epdg_fqdn,
        epdg_ip: raw.epdg_ip.filter(|s| !s.is_empty()),
        src_addr: raw.src_addr.filter(|s| !s.is_empty()),
        idle_keepalive: raw.idle_keepalive,
        sim_drop: crate::config::SimDropConfig {
            enabled: raw.sim_drop_recovery,
            fail_threshold: in_range(
                raw.sim_drop_fail_threshold,
                "vowifi.sim_drop_fail_threshold",
                crate::config::SIM_DROP_FAIL_THRESHOLD_RANGE,
            )?,
            radio_off_sec: in_range(
                raw.sim_drop_radio_off_sec,
                "vowifi.sim_drop_radio_off_sec",
                crate::config::SIM_DROP_RADIO_OFF_RANGE,
            )?,
            ready_timeout_sec: in_range(
                raw.sim_drop_ready_timeout_sec,
                "vowifi.sim_drop_ready_timeout_sec",
                crate::config::SIM_DROP_READY_TIMEOUT_RANGE,
            )?,
            max_attempts: in_range(
                raw.sim_drop_max_attempts,
                "vowifi.sim_drop_max_attempts",
                crate::config::SIM_DROP_MAX_ATTEMPTS_RANGE,
            )?,
            window_sec: in_range(
                raw.sim_drop_window_sec,
                "vowifi.sim_drop_window_sec",
                crate::config::SIM_DROP_WINDOW_RANGE,
            )?,
            backoff_sec: in_range(
                raw.sim_drop_backoff_sec,
                "vowifi.sim_drop_backoff_sec",
                crate::config::SIM_DROP_BACKOFF_RANGE,
            )?,
            idle_wait_sec: in_range(
                raw.sim_drop_idle_wait_sec,
                "vowifi.sim_drop_idle_wait_sec",
                crate::config::SIM_DROP_IDLE_WAIT_RANGE,
            )?,
        },
        supervisor_pcscf_probe: raw.supervisor_pcscf_probe,
        gm_options_keepalive: raw.gm_options_keepalive,
        amr_passthrough: raw.amr_passthrough,
        amr_mode_set: raw.amr_mode_set,
        amr_client_rtp_latch: raw.amr_client_rtp_latch,
        dpd_delay_sec: dpd_delay_sec(raw.dpd_delay_sec)?,
        underlay_guard: raw.underlay_guard,
        epdg_msgid_reset_rekey: raw.epdg_msgid_reset_rekey,
        keepalive_interval_sec: in_range(
            raw.keepalive_interval_sec,
            "vowifi.keepalive_interval_sec",
            1..=3600,
        )?,
        tunnel_engine: {
            if raw.tunnel_engine != "swu" && raw.tunnel_engine != "strongswan" {
                return Err(BridgeError::Config(format!(
                    "vowifi.tunnel_engine must be \"swu\" or \"strongswan\", got {:?}",
                    raw.tunnel_engine
                )));
            }
            raw.tunnel_engine
        },
        tunnel_address_family,
        vpcd_host: raw.vpcd_host,
        vpcd_port: in_range(raw.vpcd_port, "vowifi.vpcd_port", 1..=65535)?,
        pcscd,
        max_lines: in_range(raw.max_lines, "vowifi.max_lines", 1..=64)?,
        line_overrides,
        ..d
    })
}

fn build_volte(raw: RawVolte, vowifi: &VowifiConfig) -> BridgeResult<VolteConfig> {
    let mut line_overrides = Vec::with_capacity(raw.line.len());
    for (i, l) in raw.line.into_iter().enumerate() {
        // `AT+CGDCONT=0` is not a context an operator can attach.
        if l.cid == Some(0) {
            return Err(BridgeError::Config(format!(
                "volte.line[{i}].cid must be a non-zero PDP context id"
            )));
        }
        // Caught here rather than at attach time: an unparseable P-CSCF fails
        // silently at registration, long after startup looked fine.
        if let Some(addr) = &l.pcscf {
            if addr.parse::<std::net::IpAddr>().is_err() {
                return Err(BridgeError::Config(format!(
                    "volte.line[{i}].pcscf is not a valid IP address: {addr}"
                )));
            }
        }
        line_overrides.push(VolteLineOverride {
            modem_serial: l.modem_serial,
            modem_port: l.modem_port,
            cid: l.cid,
            apn: l.apn,
            pcscf: l.pcscf,
            iface: l.iface,
            msisdn: l.msisdn,
            did: line_did(l.did, "volte.line.did")?,
            reg_rejected_cooldown_sec: l
                .reg_rejected_cooldown_sec
                .map(|v| {
                    in_range(
                        v,
                        "volte.line.reg_rejected_cooldown_sec",
                        REG_REJECTED_COOLDOWN_RANGE,
                    )
                })
                .transpose()?,
            call_waiting: l.call_waiting,
            propagate_hold: l.propagate_hold,
        });
    }

    let d = VolteConfig::default();
    Ok(VolteConfig {
        enabled: raw.enabled,
        pcscf_source_path: raw.pcscf_source_path,
        max_lines: in_range(raw.max_lines, "volte.max_lines", 1..=64)?,
        line_overrides,
        register_request_uri: {
            if raw.register_request_uri != "pcscf" && raw.register_request_uri != "home-domain" {
                return Err(BridgeError::Config(format!(
                    "volte.register_request_uri must be \"pcscf\" or \"home-domain\", got {:?}",
                    raw.register_request_uri
                )));
            }
            raw.register_request_uri
        },
        respond_on_client: raw.respond_on_client,
        // Absent means "not configured", not "explicitly true": a config
        // written before [volte] had its own key already relied on
        // [vowifi]'s value governing VoLTE too, so it must keep meaning that
        // on upgrade rather than silently reverting to VolteConfig::default().
        sms_delivery_report: raw
            .sms_delivery_report
            .unwrap_or(vowifi.sms_delivery_report),
        sms_report_pcscf_route: raw
            .sms_report_pcscf_route
            .unwrap_or(vowifi.sms_report_pcscf_route),
        respect_caller_privacy: raw
            .respect_caller_privacy
            .unwrap_or(vowifi.respect_caller_privacy),
        // Absent inherits [vowifi], for the same reason as the two above.
        reg_rejected_cooldown_sec: raw
            .reg_rejected_cooldown_sec
            .map(|v| {
                in_range(
                    v,
                    "volte.reg_rejected_cooldown_sec",
                    REG_REJECTED_COOLDOWN_RANGE,
                )
            })
            .transpose()?
            .unwrap_or(vowifi.reg_rejected_cooldown_sec),
        sms_rp_ack_timeout_sec: raw
            .sms_rp_ack_timeout_sec
            .map(|v| in_range(v, "volte.sms_rp_ack_timeout_sec", SMS_RP_ACK_TIMEOUT_RANGE))
            .transpose()?
            .unwrap_or(vowifi.sms_rp_ack_timeout_sec),
        // Absent inherits [vowifi], as above (specs/166 FR-021).
        call_waiting: raw.call_waiting.unwrap_or(vowifi.call_waiting),
        propagate_hold: raw.propagate_hold.unwrap_or(vowifi.propagate_hold),
        ..d
    })
}

// ---------------------------------------------------------- [sip_server] ---

/// Validates `[sip_server]` — strict, because it is a call-path mode in the
/// same class as `[sip]`/`[vowifi]`/`[volte]`, not a lenient side feature.
///
/// A disabled section is parsed but not validated, so placeholder values left
/// behind by an operator who turned the mode off do not block startup — the
/// same courtesy `[vowifi]` and `[volte]` extend (spec 024, FR-001/FR-004).
fn build_sip_server(raw: RawSipServer) -> BridgeResult<SipServerConfig> {
    let accounts: Vec<SipServerAccount> = raw
        .account
        .into_iter()
        .map(|a| SipServerAccount {
            username: a.username,
            password: a.password,
        })
        .collect();

    let cfg = SipServerConfig {
        enabled: raw.enabled,
        listen_addr: raw.listen_addr,
        listen_port: raw.listen_port,
        realm: raw.realm,
        ring_aor: raw.ring_aor,
        min_expires: raw.min_expires,
        max_expires: raw.max_expires,
        nonce_lifetime_sec: raw.nonce_lifetime_sec,
        accounts,
    };

    if !cfg.enabled {
        return Ok(cfg);
    }

    require_non_empty(&cfg.realm, "sip_server.realm")?;
    // The realm is quoted into `WWW-Authenticate` and, when `listen_addr` is a
    // wildcard, becomes the host of the `From` URI (`identity_uri`). Either use
    // turns these characters into a malformed header rather than a rejected
    // setting, so they are refused here instead.
    if let Some(bad) = cfg
        .realm
        .chars()
        .find(|c| c.is_whitespace() || matches!(c, '"' | '\\' | '<' | '>' | '@' | ',' | ';'))
    {
        return Err(BridgeError::Config(format!(
            "field sip_server.realm must not contain {bad:?} — it is quoted into the \
             authentication challenge and can become the host of the calling identity, \
             and that character would malform the SIP header"
        )));
    }
    require_non_empty(&cfg.ring_aor, "sip_server.ring_aor")?;
    in_range(cfg.listen_port, "sip_server.listen_port", 1..=65535)?;
    if cfg.listen_addr.parse::<std::net::IpAddr>().is_err() {
        return Err(BridgeError::Config(format!(
            "field sip_server.listen_addr must be an IP address, got {:?}",
            cfg.listen_addr
        )));
    }

    if cfg.accounts.is_empty() {
        return Err(BridgeError::Config(
            "sip_server: at least one [[sip_server.account]] is required when enabled = true"
                .to_string(),
        ));
    }
    for (i, account) in cfg.accounts.iter().enumerate() {
        if account.username.is_empty() {
            return Err(BridgeError::Config(format!(
                "sip_server.account[{i}]: username must not be empty"
            )));
        }
        if account.password.expose_secret().is_empty() {
            return Err(BridgeError::Config(format!(
                "sip_server.account[{i}]: password must not be empty"
            )));
        }
        // Two accounts sharing a name leaves it undefined which one
        // authenticates — the same class of error as two VoWiFi lines sharing
        // an IMSI, and rejected the same way.
        if let Some(j) = cfg.accounts[..i]
            .iter()
            .position(|p| p.username == account.username)
        {
            return Err(BridgeError::Config(format!(
                "sip_server.account[{i}]: duplicate username {:?} (also used by account[{j}])",
                account.username
            )));
        }
    }

    // Without this the mode starts cleanly and then silently never rings —
    // the failure the operator would find hardest to diagnose (FR-004).
    if !cfg.accounts.iter().any(|a| a.username == cfg.ring_aor) {
        let available: Vec<&str> = cfg.accounts.iter().map(|a| a.username.as_str()).collect();
        return Err(BridgeError::Config(format!(
            "sip_server.ring_aor {:?} matches no configured account (available: {})",
            cfg.ring_aor,
            available.join(", ")
        )));
    }

    in_range(cfg.min_expires, "sip_server.min_expires", 30..=86400)?;
    in_range(cfg.max_expires, "sip_server.max_expires", 30..=86400)?;
    if cfg.min_expires > cfg.max_expires {
        return Err(BridgeError::Config(format!(
            "sip_server.min_expires ({}) must not exceed sip_server.max_expires ({})",
            cfg.min_expires, cfg.max_expires
        )));
    }
    in_range(
        cfg.nonce_lifetime_sec,
        "sip_server.nonce_lifetime_sec",
        10..=3600,
    )?;

    Ok(cfg)
}

/// Rejects a registrar port that a telephony agent already claims, and a
/// configuration in which two agents would both try to host the registrar.
///
/// Both failures are otherwise discovered only at `bind`, as an `EADDRINUSE`
/// deep inside a supervised child, which then enters its restart loop while that
/// carrier path silently carries no calls. The ports below are fixed constants
/// rather than settings, so an operator has no way to move them — the only
/// actionable advice is to move `listen_port`, and that is worth saying at
/// startup (PR #21 review).
fn check_sip_server_port_ownership(
    sip_server: &SipServerConfig,
    vowifi: &VowifiConfig,
    volte: &VolteConfig,
) -> BridgeResult<()> {
    if !sip_server.enabled {
        return Ok(());
    }

    // Only two agents would ever host the registrar, and only one may.
    // `supervise::orchestrate` already refuses this pairing for a different
    // reason (both would register the same IMPU), so this is defence in depth
    // plus an earlier, more specific message — and it also covers running the
    // agents by hand, which bypasses the supervisor entirely.
    if vowifi.enabled && volte.enabled {
        return Err(BridgeError::Config(
            "[vowifi].enabled and [volte].enabled are both active with \
             [sip_server].enabled. Both telephony sides would host a registrar on \
             sip_server.listen_port, and only one can bind it — the other's calls \
             would go nowhere. Enable exactly one inbound path."
                .to_string(),
        ));
    }

    // Ports held in the *host* network namespace, where the registrar also
    // lives. Agent A's 5070/5071 are deliberately absent: those are bound on a
    // veth address inside each line's own `ims` namespace, so they cannot
    // collide with a host-namespace socket.
    let mut reserved: Vec<(u16, &str, &str)> = Vec::new();
    if vowifi.enabled {
        reserved.push((
            crate::vowifi::AGENT_B_SIP_LOCAL_PORT,
            "vowifi-sip-agent's own SIP port",
            "[vowifi].enabled",
        ));
    }
    if volte.enabled {
        reserved.push((
            crate::volte::bridge::SIP_LOCAL_PORT,
            "the VoLTE telephony side's SIP port",
            "[volte].enabled",
        ));
        // The loopback trio is strided per line, and the line count is
        // discovered at runtime — so the whole span up to `max_lines` is
        // claimed, not just the first three.
        let stride = crate::volte::discovery::LINE_PORT_STRIDE;
        let span = stride.saturating_mul(volte.max_lines.max(1) as u16);
        let first = crate::volte::bridge::LOOPBACK_SIP_PORT;
        if let Some(last) = first.checked_add(span.saturating_sub(1)) {
            if sip_server.listen_port >= first && sip_server.listen_port <= last {
                return Err(BridgeError::Config(format!(
                    "sip_server.listen_port {} is inside {first}..={last}, which the VoLTE \
                     telephony side reserves for its per-line loopback ports (three per line, \
                     strided by {stride}, up to [volte].max_lines = {}). Those are fixed \
                     internal constants — move sip_server.listen_port instead.",
                    sip_server.listen_port, volte.max_lines
                )));
            }
        }
    }

    for (port, what, gated_by) in reserved {
        if sip_server.listen_port == port {
            return Err(BridgeError::Config(format!(
                "sip_server.listen_port {port} is already {what}, claimed because {gated_by} \
                 is set. That port is a fixed internal constant an operator cannot move, so \
                 change sip_server.listen_port instead."
            )));
        }
    }
    Ok(())
}

/// No validation beyond structural parsing — see
/// `specs/025-outbound-calling/contracts/config-schema.md`: unlike
/// `[sip_server]`, there is no cross-section fact `config::build` can check
/// (circuit-switched modems are discovered at runtime, not declared here).
fn build_outbound(raw: RawOutbound) -> BridgeResult<OutboundConfig> {
    let sip_server_dial_mode = match raw
        .sip_server_dial_mode
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "proxy" => SipServerDialMode::Proxy,
        "redirect" => SipServerDialMode::Redirect,
        other => {
            return Err(BridgeError::Config(format!(
                "outbound.sip_server_dial_mode must be \"proxy\" or \"redirect\", got \"{other}\""
            )))
        }
    };
    Ok(OutboundConfig {
        enabled: raw.enabled,
        sip_server_dial_mode,
    })
}

/// No validation beyond structural parsing — a boolean has no invalid value,
/// and every combination with `[vowifi]`/`[volte]` is accepted (FR-003).
fn build_cs(raw: RawCs) -> CsConfig {
    CsConfig {
        enabled: raw.enabled,
    }
}

/// Lenient by design: an empty or whitespace `excluded_ports` entry is dropped
/// rather than fatal (`PortMatcher::parse` returns `None`), so a stray blank in
/// the list can't take the bridge down. `probe_timeout_ms` is clamped up to
/// `MIN_PROBE_TIMEOUT_MS` (with a warning) rather than accepted as-is: `0` — or
/// any value below the internal AT-open timeout — would abandon every port and,
/// after three scans, quarantine every modem for the process lifetime, bricking
/// discovery with no diagnosable cause. A too-*high* value is left alone (the
/// operator's call).
fn build_discovery(raw: RawDiscovery) -> DiscoveryConfig {
    let probe_timeout_ms = if raw.probe_timeout_ms < MIN_PROBE_TIMEOUT_MS {
        tracing::warn!(
            configured_ms = raw.probe_timeout_ms,
            floor_ms = MIN_PROBE_TIMEOUT_MS,
            "[discovery].probe_timeout_ms is below the safe floor; clamping up \
             (too low a value would abandon every port and quarantine all modems)"
        );
        MIN_PROBE_TIMEOUT_MS
    } else {
        raw.probe_timeout_ms
    };
    DiscoveryConfig {
        excluded: raw
            .excluded_ports
            .iter()
            .filter_map(|e| PortMatcher::parse(e))
            .collect(),
        probe_timeout: std::time::Duration::from_millis(probe_timeout_ms),
    }
}

// ----------------------------------------------------------------- entry ---

/// Assembles the runtime config from the deserialised document.
pub fn build(raw: RawConfig) -> BridgeResult<AppConfig> {
    let sms = build_sms(raw.sms)?;
    let alerts = build_alerts(raw.alerts, &sms);
    // Built first: `[sip_server].enabled` changes which `[sip]` and `[bridge]`
    // keys are required versus forbidden, so those two need it in hand. Same
    // shape as `build_alerts(raw.alerts, &sms)` above.
    let sip_server = build_sip_server(raw.sip_server)?;
    let vowifi = build_vowifi(raw.vowifi)?;
    let volte = build_volte(raw.volte, &vowifi)?;
    // Cross-section, so it runs once all three exist rather than inside any one
    // of their builders.
    check_sip_server_port_ownership(&sip_server, &vowifi, &volte)?;
    let sip = build_sip(raw.sip, &sip_server)?;
    let metrics = build_metrics(raw.metrics)?;
    let webui = build_webui(raw.webui)?;
    check_webui_port_clash(&webui, &metrics, &sip, &sip_server)?;
    Ok(AppConfig {
        sip,
        bridge: build_bridge(raw.bridge, &sip_server)?,
        sms,
        metrics,
        webui,
        modules: build_modules(raw.modules)?,
        resilience: build_resilience(raw.resilience)?,
        control: build_control(raw.control)?,
        audio: build_audio(raw.audio)?,
        modem_audio: build_modem_audio(raw.modem_audio)?,
        scheduled_restart: build_scheduled_restart(raw.scheduled_restart),
        vowifi,
        volte,
        logging: build_logging(raw.logging)?,
        alerts,
        sip_server,
        outbound: build_outbound(raw.outbound)?,
        cs: build_cs(raw.cs),
        discovery: build_discovery(raw.discovery),
    })
}
