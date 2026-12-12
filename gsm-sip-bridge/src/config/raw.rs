//! The `config.toml` document as serde sees it: one struct per section,
//! containing **exactly** that section's TOML keys and nothing else.
//!
//! # Why these are separate from the runtime types
//!
//! Several runtime config structs carry fields that are not settings at all.
//! `VowifiConfig` has `netns`, `veth_local_addr`, `strongswan_if_id`,
//! `vpcd_port` and more, every one of them *derived from a line's index* by
//! `line::resources` — the struct doubles as the per-line resolved view.
//! `AudioConfig` has `settings`, computed from `profile`.
//!
//! That is exactly why the parser could not simply grow
//! `#[serde(deny_unknown_fields)]`. `deny_unknown_fields` rejects keys absent
//! from the **struct**, so deriving it on `VowifiConfig` would have started
//! *accepting* `netns = "whatever"` in `[vowifi]` — letting an operator
//! hand-assign a namespace that every line then derives over, or worse, that
//! collides with another line's. Splitting the parsed shape from the runtime
//! shape is what makes the strictness safe.
//!
//! Each raw struct converts into its runtime counterpart via `From`, filling
//! derived fields with their placeholder defaults exactly as before — they are
//! overwritten per line by `vowifi::discovery::resolve_one_line` and
//! `volte::discovery::resolve_one_volte_line`.

use super::secret::Secret;
use serde::Deserialize;

/// Declares a config section: the serde struct **and** its key list, from one
/// definition.
///
/// Every section is `deny_unknown_fields` + `default` — an unrecognised key is
/// an error (a typo used to silently do nothing), and an omitted section or
/// key falls back to the documented default.
///
/// The generated `KEYS` is what `tests/test_config_docs.rs` checks the
/// reference and example against. Emitting it from the same definition as the
/// fields is the point: the previous design had a hand-maintained `*_KEYS`
/// const beside each struct, so adding a field meant remembering to add it in
/// two places, and forgetting made the key silently unsettable.
macro_rules! section {
    (
        $(#[$m:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$fm:meta])*
                $fvis:vis $field:ident : $ty:ty
            ),* $(,)?
        }
    ) => {
        $(#[$m])*
        #[derive(Debug, Clone, Deserialize)]
        #[serde(deny_unknown_fields, default)]
        $vis struct $name {
            $(
                $(#[$fm])*
                $fvis $field : $ty,
            )*
        }

        impl $name {
            /// Every TOML key this section accepts, in declaration order.
            pub const KEYS: &'static [&'static str] = &[
                $( section!(@key $field $(#[$fm])*) ),*
            ];
        }
    };

    // Field names *are* TOML keys — no `#[serde(rename)]` anywhere, precisely
    // so this cannot disagree with what serde accepts.
    (@key $field:ident $(#[$fm:meta])*) => { stringify!($field) };
}

// ---------------------------------------------------------------- [sip] ----

section! {
    pub struct RawSip {
        pub server: String,
        pub port: u16,
        pub username: String,
        pub password: Secret<String>,
        pub transport: String,
        pub local_port: u16,
        /// Absent means "use `username`", which cannot be expressed as a
        /// `Default` because it depends on another field.
        pub display_name: Option<String>,
        pub tls_verify: String,
        /// Absent means "advertise whatever PJSIP's own address discovery
        /// picks" (today's behavior). An IP literal or a hostname; a
        /// hostname is resolved once, at config-build time — see
        /// `specs/050-sip-public-addr/`.
        pub public_addr: Option<String>,
        /// Phone-facing codec preference for VoWiFi/VoLTE (spec 085); absent
        /// keeps the default order. See `PhoneCodec` for accepted names.
        pub codecs: Option<Vec<String>>,
        /// Offer AMR octet-aligned (default) or bandwidth-efficient.
        pub amr_octet_align: bool,
        /// Extra PBX final statuses that mean "the person rejected the call"
        /// (spec 099). Added to the built-in 486/600/603. Integers rather
        /// than `u16` so a value out of range is reported by name, not as a
        /// bare serde overflow.
        pub reject_statuses: Option<Vec<i64>>,
    }
}

impl Default for RawSip {
    fn default() -> Self {
        Self {
            server: String::new(),
            port: 5060,
            username: String::new(),
            password: Secret::new(String::new()),
            transport: "udp".to_string(),
            local_port: 5060,
            display_name: None,
            tls_verify: "strict".to_string(),
            public_addr: None,
            codecs: None,
            amr_octet_align: true,
            reject_statuses: None,
        }
    }
}

// ------------------------------------------------------------- [bridge] ----

section! {
    pub struct RawBridge {
        pub sip_destination: String,
        pub sip_dial_timeout_sec: u64,
    }
}

impl Default for RawBridge {
    fn default() -> Self {
        Self {
            sip_destination: String::new(),
            sip_dial_timeout_sec: 30,
        }
    }
}

// ---------------------------------------------------------------- [sms] ----

section! {
    pub struct RawSms {
        pub enabled: bool,
        pub discord_webhook_url: Secret<String>,
        pub db_path: String,
        pub retry_enabled: bool,
        pub retry_interval_sec: u64,
        pub retry_max_age_sec: u64,
        pub outbox_capacity: usize,
        pub request_status_reports: bool,
        pub status_report_timeout_sec: u64,
    }
}

impl Default for RawSms {
    fn default() -> Self {
        Self {
            enabled: true,
            discord_webhook_url: Secret::new(String::new()),
            db_path: super::DEFAULT_SMS_DB_PATH.to_string(),
            retry_enabled: true,
            retry_interval_sec: 3600,
            retry_max_age_sec: 604_800,
            outbox_capacity: super::DEFAULT_SMS_OUTBOX_CAPACITY,
            request_status_reports: false,
            status_report_timeout_sec: super::DEFAULT_STATUS_REPORT_TIMEOUT_SEC,
        }
    }
}

// ------------------------------------------------------------ [metrics] ----

section! {
    pub struct RawMetrics {
        pub port: u16,
        pub agent_report_interval_seconds: u64,
        /// specs/122-management-webui: `0` disables signal polling.
        pub signal_poll_interval_seconds: u64,
    }
}

impl Default for RawMetrics {
    fn default() -> Self {
        Self {
            port: 9091,
            agent_report_interval_seconds: 15,
            signal_poll_interval_seconds: super::DEFAULT_SIGNAL_POLL_INTERVAL_SECONDS,
        }
    }
}

// -------------------------------------------------------------- [webui] ----

section! {
    /// specs/122-management-webui: the read-only management UI.
    pub struct RawWebui {
        pub enabled: bool,
        pub listen_addr: String,
        pub port: u16,
        pub password: Secret<String>,
        pub grafana_url: String,
    }
}

impl Default for RawWebui {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_addr: "0.0.0.0".to_string(),
            port: 8080,
            password: Secret::new(String::new()),
            grafana_url: String::new(),
        }
    }
}

// ------------------------------------------------------------ [modules] ----

section! {
    pub struct RawModules {
        pub retry_interval_sec: u64,
        pub max_concurrent: u64,
    }
}

impl Default for RawModules {
    fn default() -> Self {
        Self {
            retry_interval_sec: 30,
            max_concurrent: 4,
        }
    }
}

// --------------------------------------------------------- [resilience] ----

section! {
    pub struct RawResilience {
        pub initial_backoff_sec: u64,
        pub max_backoff_sec: u64,
        pub max_retries: u64,
        pub network_loss_timeout_sec: u64,
        pub network_poll_interval_sec: u64,
    }
}

impl Default for RawResilience {
    fn default() -> Self {
        Self {
            initial_backoff_sec: 5,
            max_backoff_sec: 120,
            max_retries: 10,
            network_loss_timeout_sec: 60,
            network_poll_interval_sec: 30,
        }
    }
}

// ------------------------------------------------------------ [control] ----

section! {
    pub struct RawControl {
        pub socket_path: String,
    }
}

impl Default for RawControl {
    fn default() -> Self {
        Self {
            socket_path: super::DEFAULT_CONTROL_SOCKET.to_string(),
        }
    }
}

// ------------------------------------------------------------ [logging] ----

section! {
    pub struct RawLogging {
        pub level: String,
    }
}

impl Default for RawLogging {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
        }
    }
}

// -------------------------------------------------------------- [audio] ----

section! {
    /// `settings` is absent on purpose — it is computed from `profile` by
    /// `AudioProfileSettings::for_profile`, not configured.
    pub struct RawAudio {
        pub profile: String,
        pub vad: bool,
        pub snd_rec_latency_ms: u32,
        pub snd_play_latency_ms: u32,
        /// See `AudioConfig::rtp_reorder_wait_ms`.
        pub rtp_reorder_wait_ms: u64,
    }
}

impl Default for RawAudio {
    fn default() -> Self {
        Self {
            profile: "lan".to_string(),
            vad: true,
            snd_rec_latency_ms: super::DEFAULT_SND_REC_LATENCY_MS,
            snd_play_latency_ms: super::DEFAULT_SND_PLAY_LATENCY_MS,
            rtp_reorder_wait_ms: super::DEFAULT_RTP_REORDER_WAIT_MS,
        }
    }
}

// -------------------------------------------------------- [modem_audio] ----

section! {
    pub struct RawModemAudio {
        pub rx_gain: Option<u32>,
        pub tx_level: f32,
        pub eec_mode: Option<u32>,
        pub rt_audio_prio: u32,
    }
}

impl Default for RawModemAudio {
    fn default() -> Self {
        Self {
            rx_gain: None,
            tx_level: 1.0,
            eec_mode: None,
            rt_audio_prio: 0,
        }
    }
}

// -------------------------------------------------- [scheduled_restart] ----

section! {
    pub struct RawScheduledRestart {
        pub enabled: bool,
        pub cron: String,
        pub start_jitter_seconds: u64,
        pub inter_card_gap_seconds: u64,
        pub inter_card_gap_jitter_seconds: u64,
        pub restart_mode: String,
    }
}

impl Default for RawScheduledRestart {
    fn default() -> Self {
        Self {
            enabled: true,
            cron: "0 1 * * *".to_string(),
            start_jitter_seconds: 600,
            inter_card_gap_seconds: 30,
            inter_card_gap_jitter_seconds: 15,
            restart_mode: "full".to_string(),
        }
    }
}

// ------------------------------------------------------------- [alerts] ----

section! {
    #[derive(Default)]
    pub struct RawAlertCategory {
        /// `None` distinguishes "not configured" from "explicitly false" —
        /// `[alerts.sms]` inherits `[sms].enabled` when unset.
        pub enabled: Option<bool>,
        pub discord_webhook_url: Option<Secret<String>>,
    }
}

section! {
    #[derive(Default)]
    pub struct RawModuleLifecycle {
        pub enabled: Option<bool>,
        pub discord_webhook_url: Option<Secret<String>>,
        pub at_worker_unresponsive_sec: Option<u64>,
    }
}

section! {
    #[derive(Default)]
    pub struct RawUnhealthyCategory {
        pub enabled: Option<bool>,
        pub discord_webhook_url: Option<Secret<String>>,
        pub unhealthy_sec: Option<u64>,
    }
}

section! {
    #[derive(Default)]
    pub struct RawAlerts {
        pub discord_webhook_url: Option<Secret<String>>,
        /// specs/034-alert-identity: `[alerts].instance_name`.
        pub instance_name: Option<String>,
        /// specs/122-management-webui: how long `events` rows are kept.
        pub event_retention_days: Option<u32>,
        pub sms: Option<RawAlertCategory>,
        pub module_lifecycle: Option<RawModuleLifecycle>,
        pub registration_loss: Option<RawUnhealthyCategory>,
        pub tunnel_failure: Option<RawUnhealthyCategory>,
        pub missed_call: Option<RawAlertCategory>,
        /// specs/027-discover-retry-health: no threshold field — this
        /// category's "threshold" is the retry loop's own bounded window
        /// (`supervise::orchestrate::DISCOVER_RETRY_WINDOW`), not a
        /// continuously-reported unhealthy-duration like
        /// `RawUnhealthyCategory`'s `unhealthy_sec`.
        pub line_discovery_failed: Option<RawAlertCategory>,
        /// specs/028-gm-tcp-reconnect: a continuously-reported
        /// unhealthy-duration like registration/tunnel loss, so it carries an
        /// `unhealthy_sec` threshold (`RawUnhealthyCategory`).
        pub gm_connection_lost: Option<RawUnhealthyCategory>,
        /// specs/097: a line that keeps rebuilding because its IMS agent has
        /// given up on every P-CSCF. Measured from the first such rebuild, so
        /// it too carries `unhealthy_sec`.
        pub pcscf_pool_exhausted: Option<RawUnhealthyCategory>,
    }
}

// ------------------------------------------------------------- [vowifi] ----

section! {
    /// Exactly the `[vowifi]` keys. Every per-line-derived field of
    /// `VowifiConfig` (`netns`, `veth_*`, `strongswan_*`, `mcc`, `mnc`,
    /// `modem_port`, the `*_override`s, `pcsc_reader`) is deliberately absent:
    /// including one here would make it settable, which is the bug this split
    /// exists to prevent.
    pub struct RawVowifi {
        pub enabled: bool,
        pub use_tcp: bool,
        pub sec_agree: bool,
        /// `"home-domain"` (default) or `"pcscf"` — which URI goes in the
        /// REGISTER request line. See `ims::register_session`'s `request_uri`
        /// for the captured evidence, and `AppConfig`'s field docs for why the
        /// default moved.
        pub register_request_uri: String,
        /// Pin the Gm IPsec algorithms instead of following the network's own
        /// `q=` preference. Empty string = follow it. See
        /// `ims::gm_ipsec::select_security_server`.
        pub gm_auth_alg: String,
        pub gm_cipher_alg: String,
        /// Answer network-initiated requests over the client leg instead of
        /// the socket they arrived on. See `VowifiConfig::respond_on_client`
        /// for the measurement — leave it off unless a carrier needs it.
        pub respond_on_client: bool,
        /// Whether an SMS delivered over IMS is acknowledged at the RP layer.
        /// See `VowifiConfig::sms_delivery_report`.
        pub sms_delivery_report: bool,
        /// See `VowifiConfig::sms_report_pcscf_route`.
        pub sms_report_pcscf_route: bool,
        /// Whether an inbound `Privacy: id`/`user` withholds the caller's
        /// CNAP name from the PBX/SIP-server leg. See
        /// `VowifiConfig::respect_caller_privacy`.
        pub respect_caller_privacy: bool,
        /// Optional originating (INVITE) header groups, by name. Empty (the
        /// default) is the minimal header set every carrier here originates
        /// on. See `config::OriginatingHeaders` for the accepted tokens.
        pub originating_headers: Vec<String>,
        pub pcscf_source_path: String,
        pub control_port: u16,
        pub wideband: bool,
        /// Whether a confirmed stall restarts the line. See
        /// `VowifiConfig::watchdog_recovery_enabled`.
        pub watchdog_recovery_enabled: bool,
        pub apn: String,
        pub epdg_fqdn: String,
        pub epdg_ip: Option<String>,
        pub src_addr: Option<String>,
        /// Whether the idle-tunnel keepalive runs. See
        /// `VowifiConfig::idle_keepalive`.
        pub idle_keepalive: bool,
        /// Recover a line whose modem lost its SIM by cycling the modem's
        /// radio (specs/171). Off by default. See `SimDropConfig`.
        pub sim_drop_recovery: bool,
        pub sim_drop_fail_threshold: u32,
        pub sim_drop_radio_off_sec: u64,
        pub sim_drop_ready_timeout_sec: u64,
        pub sim_drop_max_attempts: u32,
        pub sim_drop_window_sec: u64,
        pub sim_drop_backoff_sec: u64,
        pub sim_drop_idle_wait_sec: u64,
        /// Whether the line supervisor probes the P-CSCF. See
        /// `VowifiConfig::supervisor_pcscf_probe`.
        pub supervisor_pcscf_probe: bool,
        /// Whether the IMS agent sends the periodic idle SIP OPTIONS. See
        /// `VowifiConfig::gm_options_keepalive`.
        pub gm_options_keepalive: bool,
        /// Whether inbound AMR calls are forwarded without transcoding. See
        /// `VowifiConfig::amr_passthrough`.
        pub amr_passthrough: bool,
        /// See `VowifiConfig::amr_mode_set`.
        pub amr_mode_set: crate::amr_forward::ModeSetPolicy,
        /// See `VowifiConfig::amr_client_rtp_latch`.
        pub amr_client_rtp_latch: bool,
        pub keepalive_interval_sec: u64,
        /// charon's DPD delay for every strongSwan line. See
        /// `VowifiConfig::dpd_delay_sec`.
        pub dpd_delay_sec: u64,
        /// Whether the VoWiFi underlay guard runs. See
        /// `VowifiConfig::underlay_guard`.
        pub underlay_guard: bool,
        /// Whether a line rekeys an IKE_SA whose ePDG restarted its message
        /// IDs. See `VowifiConfig::epdg_msgid_reset_rekey`.
        pub epdg_msgid_reset_rekey: bool,
        /// How long a reg-event `rejected` holds registration off. See
        /// `VowifiConfig::reg_rejected_cooldown_sec`.
        pub reg_rejected_cooldown_sec: u64,
        /// How long a sent SMS part waits for its RP-ACK. See
        /// `VowifiConfig::sms_rp_ack_timeout_sec`.
        pub sms_rp_ack_timeout_sec: u64,
        /// Whether a line may carry a second, waiting call. See
        /// `VowifiConfig::call_waiting`.
        pub call_waiting: bool,
        /// Whether a hold from the phone/PBX is passed on to the carrier.
        /// See `VowifiConfig::propagate_hold`.
        pub propagate_hold: bool,
        pub tunnel_engine: String,
        /// `"dual"` (default), `"ipv4"` or `"ipv6"`. See
        /// `VowifiConfig::tunnel_address_family`.
        pub tunnel_address_family: String,
        pub vpcd_host: String,
        pub vpcd_port: u16,
        /// `"auto"` (default), `"managed"` or `"external"`. See
        /// `VowifiConfig::pcscd`.
        pub pcscd: String,
        pub max_lines: u32,
        /// `[[vowifi.line]]`. Named `line`, not `lines`, so the field name
        /// *is* the TOML key — a `#[serde(rename)]` would be invisible to the
        /// macro-generated `KEYS` (a captured `meta` fragment cannot be
        /// re-matched), silently putting the wrong name in the key list.
        pub line: Vec<RawVowifiLine>,
    }
}

impl Default for RawVowifi {
    fn default() -> Self {
        Self {
            enabled: false,
            use_tcp: true,
            sec_agree: true,
            register_request_uri: "home-domain".to_string(),
            gm_auth_alg: String::new(),
            gm_cipher_alg: String::new(),
            respond_on_client: false,
            sms_delivery_report: true,
            sms_report_pcscf_route: true,
            respect_caller_privacy: true,
            originating_headers: Vec::new(),
            pcscf_source_path: "/tmp/pcscf".to_string(),
            control_port: 7050,
            wideband: true,
            watchdog_recovery_enabled: true,
            apn: "ims".to_string(),
            epdg_fqdn: String::new(),
            epdg_ip: None,
            src_addr: None,
            idle_keepalive: false,
            sim_drop_recovery: false,
            sim_drop_fail_threshold: 3,
            sim_drop_radio_off_sec: 4,
            sim_drop_ready_timeout_sec: 60,
            sim_drop_max_attempts: 3,
            sim_drop_window_sec: 3600,
            sim_drop_backoff_sec: 60,
            sim_drop_idle_wait_sec: 120,
            supervisor_pcscf_probe: false,
            gm_options_keepalive: false,
            amr_passthrough: false,
            amr_mode_set: crate::amr_forward::ModeSetPolicy::Strict,
            amr_client_rtp_latch: false,
            keepalive_interval_sec: 30,
            dpd_delay_sec: crate::config::DEFAULT_DPD_DELAY_SEC,
            underlay_guard: true,
            epdg_msgid_reset_rekey: false,
            reg_rejected_cooldown_sec: crate::config::DEFAULT_REG_REJECTED_COOLDOWN_SEC,
            sms_rp_ack_timeout_sec: crate::config::DEFAULT_SMS_RP_ACK_TIMEOUT_SEC,
            call_waiting: false,
            propagate_hold: true,
            tunnel_engine: "strongswan".to_string(),
            tunnel_address_family: "dual".to_string(),
            vpcd_host: "127.0.0.1".to_string(),
            vpcd_port: 15963,
            pcscd: "auto".to_string(),
            max_lines: 8,
            line: Vec::new(),
        }
    }
}

section! {
    #[derive(Default)]
    pub struct RawVowifiLine {
        pub modem_serial: Option<String>,
        pub modem_port: Option<String>,
        pub mcc: Option<String>,
        pub mnc: Option<String>,
        pub imsi_override: Option<String>,
        pub imei_override: Option<String>,
        pub pcsc_reader: bool,
        /// Overrides `[vowifi].sim_drop_recovery` for this line (specs/171).
        pub sim_drop_recovery: Option<bool>,
        /// specs/034-alert-identity: `[[vowifi.line]].msisdn`.
        pub msisdn: Option<String>,
        /// specs/168-line-did: this line's DID, sent to the PBX as the
        /// inbound call's Request-URI user, and matched against a dial-out's
        /// caller ID to pick this line.
        pub did: Option<String>,
        /// Overrides `[vowifi].reg_rejected_cooldown_sec` for this line.
        pub reg_rejected_cooldown_sec: Option<u64>,
        /// Overrides `[vowifi].call_waiting` for this line.
        pub call_waiting: Option<bool>,
        /// Overrides `[vowifi].propagate_hold` for this line.
        pub propagate_hold: Option<bool>,
        /// Overrides `[vowifi].tunnel_address_family` for this line.
        pub tunnel_address_family: Option<String>,
    }
}

// -------------------------------------------------------------- [volte] ----

section! {
    /// Exactly the `[volte]` keys — see [`RawVowifi`] on why the derived
    /// namespace/veth fields are absent.
    pub struct RawVolte {
        pub enabled: bool,
        pub pcscf_source_path: String,
        pub max_lines: u32,
        /// Same accepted values and same rationale as
        /// `RawVowifi::register_request_uri` — the LTE access is subject to
        /// the same P-CSCF loop-detection rejection VoWiFi hit on Jio.
        pub register_request_uri: String,
        /// Same meaning as `RawVowifi::respond_on_client`.
        pub respond_on_client: bool,
        /// Same meaning as `RawVowifi::sms_delivery_report` — SMS-over-IP's
        /// RP-layer ack does not depend on the access. `None` distinguishes
        /// "not configured" from "explicitly true/false": a config written
        /// before this key existed already relied on `[vowifi]`'s value
        /// governing VoLTE too, so an absent `[volte]` key inherits it
        /// instead of silently reverting to a hardcoded default.
        pub sms_delivery_report: Option<bool>,
        /// Same meaning as `RawVowifi::sms_report_pcscf_route`; `None`
        /// inherits `[vowifi]`'s value.
        pub sms_report_pcscf_route: Option<bool>,
        /// Same meaning as `RawVowifi::respect_caller_privacy` — the RFC 3325
        /// `Privacy` header is a SIP/IMS-layer signal, not an access one.
        /// `None` inherits `[vowifi]`'s value for the same reason as
        /// `sms_delivery_report` above.
        pub respect_caller_privacy: Option<bool>,
        /// Same meaning as `RawVowifi::reg_rejected_cooldown_sec`. `None`
        /// inherits `[vowifi]`'s value, like `sms_delivery_report` above.
        pub reg_rejected_cooldown_sec: Option<u64>,
        /// Same meaning as `RawVowifi::sms_rp_ack_timeout_sec`. `None`
        /// inherits `[vowifi]`'s value, like `sms_delivery_report` above.
        pub sms_rp_ack_timeout_sec: Option<u64>,
        /// Same meaning as `RawVowifi::call_waiting`. `None` inherits
        /// `[vowifi]`'s value, like `sms_delivery_report` above.
        pub call_waiting: Option<bool>,
        /// Same meaning as `RawVowifi::propagate_hold`. `None` inherits
        /// `[vowifi]`'s value.
        pub propagate_hold: Option<bool>,
        /// `[[volte.line]]` — see [`RawVowifi::line`] on the naming.
        pub line: Vec<RawVolteLine>,
    }
}

impl Default for RawVolte {
    fn default() -> Self {
        Self {
            enabled: false,
            pcscf_source_path: "/tmp/pcscf-0".to_string(),
            max_lines: 8,
            // Confirmed on both Jio and Vodafone (2026-09-17): the home-domain
            // form works everywhere it's been tested, same as `[vowifi]`. Set
            // "pcscf" for a deployment that needs the old address form.
            register_request_uri: "home-domain".to_string(),
            // Confirmed on both Jio and Vodafone (2026-09-16): required on
            // Jio, harmless on Vodafone. Set `false` for a carrier proven to
            // need RFC 3261 §18.2.2's normal behaviour instead.
            respond_on_client: true,
            sms_delivery_report: None,
            sms_report_pcscf_route: None,
            respect_caller_privacy: None,
            reg_rejected_cooldown_sec: None,
            sms_rp_ack_timeout_sec: None,
            call_waiting: None,
            propagate_hold: None,
            line: Vec::new(),
        }
    }
}

section! {
    #[derive(Default)]
    pub struct RawVolteLine {
        pub modem_serial: Option<String>,
        pub modem_port: Option<String>,
        pub cid: Option<u8>,
        pub apn: Option<String>,
        pub pcscf: Option<String>,
        pub iface: Option<String>,
        pub msisdn: Option<String>,
        /// specs/168-line-did: this line's DID, sent to the PBX as the
        /// inbound call's Request-URI user, and matched against a dial-out's
        /// caller ID to pick this line.
        pub did: Option<String>,
        /// Overrides `[volte].reg_rejected_cooldown_sec` for this line.
        pub reg_rejected_cooldown_sec: Option<u64>,
        /// Overrides `[volte].call_waiting` for this line.
        pub call_waiting: Option<bool>,
        /// Overrides `[volte].propagate_hold` for this line.
        pub propagate_hold: Option<bool>,
    }
}

// --------------------------------------------------------- [sip_server] ----

section! {
    /// Exactly the `[sip_server]` keys.
    ///
    /// The opt-in mode in which the bridge *is* the SIP server — IP phones
    /// REGISTER to it and it INVITEs the registered phone — instead of
    /// registering to an external PBX (spec 024). Off by default; several
    /// `[sip]` keys become errors when it is on, see `build::build_sip_server`.
    pub struct RawSipServer {
        pub enabled: bool,
        pub listen_addr: String,
        pub listen_port: u16,
        pub realm: String,
        /// Which account inbound calls ring. Exactly one; other accounts may
        /// register but are never called.
        pub ring_aor: String,
        pub min_expires: u32,
        pub max_expires: u32,
        pub nonce_lifetime_sec: u64,
        /// `[[sip_server.account]]` — singular because the field name *is* the
        /// TOML key, the same reason `RawVowifi::line` is not `lines`.
        pub account: Vec<RawSipServerAccount>,
    }
}

impl Default for RawSipServer {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_addr: "0.0.0.0".to_string(),
            listen_port: 5060,
            realm: "gsm-sip-bridge".to_string(),
            ring_aor: String::new(),
            min_expires: 60,
            max_expires: 3600,
            nonce_lifetime_sec: 120,
            account: Vec::new(),
        }
    }
}

section! {
    pub struct RawSipServerAccount {
        pub username: String,
        pub password: Secret<String>,
    }
}

// Hand-written rather than derived: `Secret<String>` deliberately has no
// `Default` impl, so an unset secret cannot be conjured silently.
impl Default for RawSipServerAccount {
    fn default() -> Self {
        Self {
            username: String::new(),
            password: Secret::new(String::new()),
        }
    }
}

// ---------------------------------------------------------- [outbound] -----

section! {
    /// Exactly the `[outbound]` keys.
    ///
    /// The opt-in capability to place a call out over the mobile network from
    /// the SIP side — a PBX-originated INVITE, or (once accepted) a phone
    /// registered in `[sip_server]` mode (spec 025). Off by default. No
    /// allow-list, no path preference, no per-line configuration: enabling it
    /// is the only operator-visible decision (spec 025 Clarifications).
    pub struct RawOutbound {
        pub enabled: bool,
        /// `"proxy"` (default) or `"redirect"` — how a `[sip_server]` phone's
        /// dial-out INVITE reaches the dial-out account. See
        /// `config::SipServerDialMode`.
        pub sip_server_dial_mode: String,
    }
}

impl Default for RawOutbound {
    fn default() -> Self {
        Self {
            enabled: false,
            sip_server_dial_mode: "proxy".to_string(),
        }
    }
}

// -------------------------------------------------------------- [cs] -------

section! {
    /// Exactly the `[cs]` keys.
    ///
    /// The opt-out switch for the circuit-switched call path (specs/026-
    /// disable-circuit-switched). Circuit-switched tuning itself lives in
    /// `[modules]` (`retry_interval_sec`, `max_concurrent`); this section
    /// exists solely to hold the on/off flag, kept separate so it reads next
    /// to `[vowifi]`/`[volte]` where an operator looks for the switch.
    pub struct RawCs {
        pub enabled: bool,
    }
}

// NOT #[derive(Default)]. `section!` applies `#[serde(default)]`, so an
// absent `[cs]` section (or an absent `enabled` key within it) falls back to
// this impl. `[cs]` is the first *opt-out* flag in this file — every other
// `enabled` key here (`RawVowifi`, `RawVolte`, `RawOutbound`, `RawSipServer`)
// is opt-in and correctly derives `false`. Deriving `Default` here would
// silently disable circuit switching for every existing deployment on
// upgrade — the exact regression this feature's spec (User Story 2) forbids.
impl Default for RawCs {
    fn default() -> Self {
        Self { enabled: true }
    }
}

// ------------------------------------------------- unknown-key checking ----

/// Every section's accepted keys, keyed by the section's TOML path.
///
/// Generated from the structs above, not hand-maintained — that is what the
/// `section!` macro's `KEYS` exists for.
pub fn section_key_lists() -> Vec<(&'static str, &'static [&'static str])> {
    vec![
        ("sip", RawSip::KEYS),
        ("bridge", RawBridge::KEYS),
        ("sms", RawSms::KEYS),
        ("metrics", RawMetrics::KEYS),
        ("webui", RawWebui::KEYS),
        ("modules", RawModules::KEYS),
        ("resilience", RawResilience::KEYS),
        ("control", RawControl::KEYS),
        ("audio", RawAudio::KEYS),
        ("modem_audio", RawModemAudio::KEYS),
        ("scheduled_restart", RawScheduledRestart::KEYS),
        ("logging", RawLogging::KEYS),
        ("alerts", RawAlerts::KEYS),
        ("alerts.sms", RawAlertCategory::KEYS),
        ("alerts.missed_call", RawAlertCategory::KEYS),
        ("alerts.module_lifecycle", RawModuleLifecycle::KEYS),
        ("alerts.registration_loss", RawUnhealthyCategory::KEYS),
        ("alerts.tunnel_failure", RawUnhealthyCategory::KEYS),
        ("alerts.line_discovery_failed", RawAlertCategory::KEYS),
        ("alerts.gm_connection_lost", RawUnhealthyCategory::KEYS),
        ("alerts.pcscf_pool_exhausted", RawUnhealthyCategory::KEYS),
        ("vowifi", RawVowifi::KEYS),
        ("vowifi.line", RawVowifiLine::KEYS),
        ("volte", RawVolte::KEYS),
        ("volte.line", RawVolteLine::KEYS),
        ("sip_server", RawSipServer::KEYS),
        ("sip_server.account", RawSipServerAccount::KEYS),
        ("outbound", RawOutbound::KEYS),
        ("cs", RawCs::KEYS),
        ("discovery", RawDiscovery::KEYS),
    ]
}

/// Collects every unrecognised key in the document, section-qualified.
///
/// serde's own `deny_unknown_fields` would catch these, but it reports only
/// the *first* one and its message names neither the section nor the file — so
/// an operator with three typos needs three restarts to find them all, and
/// `max_lines` (a real key in two different sections) gives no clue which one
/// is wrong. This walk exists purely for the error message; serde still
/// enforces the same rule immediately afterwards.
pub fn collect_unknown_keys(root: &toml::Value) -> Vec<String> {
    let mut unknown = Vec::new();
    let Some(table) = root.as_table() else {
        return unknown;
    };
    let lists = section_key_lists();
    let top: Vec<&str> = lists
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| !n.contains('.'))
        .collect();

    for (section, value) in table {
        if !top.contains(&section.as_str()) {
            unknown.push(section.clone());
            continue;
        }
        check_section(section, value, &lists, &mut unknown);
    }
    unknown.sort();
    unknown
}

fn check_section(
    path: &str,
    value: &toml::Value,
    lists: &[(&'static str, &'static [&'static str])],
    unknown: &mut Vec<String>,
) {
    let Some(keys) = lists.iter().find(|(n, _)| *n == path).map(|(_, k)| *k) else {
        return;
    };
    let Some(table) = value.as_table() else {
        return;
    };
    for (key, child) in table {
        if !keys.contains(&key.as_str()) {
            unknown.push(format!("{path}.{key}"));
            continue;
        }
        // Recurse into nested tables and `[[array]]` entries that have their
        // own key list (`alerts.sms`, `vowifi.line`, ...).
        let child_path = format!("{path}.{key}");
        if lists.iter().any(|(n, _)| *n == child_path) {
            match child {
                toml::Value::Array(entries) => {
                    for e in entries {
                        check_section(&child_path, e, lists, unknown);
                    }
                }
                other => check_section(&child_path, other, lists, unknown),
            }
        }
    }
}

// ---------------------------------------------------------- [discovery] ----

section! {
    /// Serial-port discovery controls (specs/030-bad-port-isolation): which
    /// ports never to open/probe, and how long to wait on a single port's
    /// open/probe before abandoning it so one kernel-wedged port can't wedge
    /// the whole scan.
    pub struct RawDiscovery {
        pub excluded_ports: Vec<String>,
        pub probe_timeout_ms: u64,
    }
}

impl Default for RawDiscovery {
    fn default() -> Self {
        Self {
            excluded_ports: Vec::new(),
            probe_timeout_ms: super::DEFAULT_PROBE_TIMEOUT_MS,
        }
    }
}

// --------------------------------------------------------------- root ------

section! {
    #[derive(Default)]
    pub struct RawConfig {
        pub sip: RawSip,
        pub bridge: RawBridge,
        pub sms: RawSms,
        pub metrics: RawMetrics,
        pub webui: RawWebui,
        pub modules: RawModules,
        pub resilience: RawResilience,
        pub control: RawControl,
        pub audio: RawAudio,
        pub modem_audio: RawModemAudio,
        pub scheduled_restart: RawScheduledRestart,
        pub vowifi: RawVowifi,
        pub volte: RawVolte,
        pub logging: RawLogging,
        pub alerts: RawAlerts,
        pub sip_server: RawSipServer,
        pub outbound: RawOutbound,
        pub cs: RawCs,
        pub discovery: RawDiscovery,
    }
}
