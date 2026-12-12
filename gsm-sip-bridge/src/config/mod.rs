pub mod build;
pub mod env;
pub mod raw;
pub mod secret;

use crate::error::{BridgeError, BridgeResult};
use secret::Secret;
use std::path::Path;
use std::time::Duration;
use toml::Value;

pub const ALERTS_TUNNEL_FAILURE_KEYS: &[&str] =
    &["enabled", "discord_webhook_url", "unhealthy_sec"];
pub const ALERTS_REGISTRATION_LOSS_KEYS: &[&str] =
    &["enabled", "discord_webhook_url", "unhealthy_sec"];
const LOGGING_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error"];

const DEFAULT_SMS_DB_PATH: &str = "/var/lib/gsm-sip-bridge/store.db";
pub const DEFAULT_CONTROL_SOCKET: &str = "/tmp/gsm-sip-bridge.sock";
/// How long a reg-event `rejected` holds registration off by default
/// (`reg_rejected_cooldown_sec`, specs/089 FR-010).
pub const DEFAULT_REG_REJECTED_COOLDOWN_SEC: u64 = 1800;

/// Default `[vowifi].dpd_delay_sec`: a handset's DPD timer (specs/098 R1).
pub const DEFAULT_DPD_DELAY_SEC: u64 = 120;
/// Maximum time to wait for a missing carrier AMR RTP packet before decoding.
pub const DEFAULT_RTP_REORDER_WAIT_MS: u64 = 40;

/// Resolved SIM-drop recovery settings for one VoWiFi line (specs/171).
///
/// `enabled` is `[vowifi].sim_drop_recovery`, replaced by the line's own
/// `[[vowifi.line]].sim_drop_recovery` when it sets one (either direction).
/// Off by default: with `enabled = false` nothing in `supervise::sim_drop`
/// runs. The tuning values are global; they are validated at load whether or
/// not the option is on, so a typo cannot hide until it is enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SimDropConfig {
    pub enabled: bool,
    /// Consecutive qualifying agent exits before an attempt.
    pub fail_threshold: u32,
    /// Seconds `AT+CFUN=0` is held before `AT+CFUN=1`.
    pub radio_off_sec: u64,
    /// Seconds to wait for SIM ready and a network attach after the cycle.
    pub ready_timeout_sec: u64,
    /// Attempts allowed inside `window_sec`.
    pub max_attempts: u32,
    pub window_sec: u64,
    /// First gap between attempts; doubles per failed attempt.
    pub backoff_sec: u64,
    /// Seconds a call may defer an attempt before it is skipped.
    pub idle_wait_sec: u64,
}

pub const SIM_DROP_FAIL_THRESHOLD_RANGE: std::ops::RangeInclusive<u32> = 1..=20;
pub const SIM_DROP_RADIO_OFF_RANGE: std::ops::RangeInclusive<u64> = 1..=30;
pub const SIM_DROP_READY_TIMEOUT_RANGE: std::ops::RangeInclusive<u64> = 10..=300;
pub const SIM_DROP_MAX_ATTEMPTS_RANGE: std::ops::RangeInclusive<u32> = 1..=10;
pub const SIM_DROP_WINDOW_RANGE: std::ops::RangeInclusive<u64> = 60..=86400;
pub const SIM_DROP_BACKOFF_RANGE: std::ops::RangeInclusive<u64> = 5..=3600;
pub const SIM_DROP_IDLE_WAIT_RANGE: std::ops::RangeInclusive<u64> = 0..=1800;

impl Default for SimDropConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            fail_threshold: 3,
            radio_off_sec: 4,
            ready_timeout_sec: 60,
            max_attempts: 3,
            window_sec: 3600,
            backoff_sec: 60,
            idle_wait_sec: 120,
        }
    }
}

fn default_reg_rejected_cooldown_sec() -> u64 {
    DEFAULT_REG_REJECTED_COOLDOWN_SEC
}

/// How long a submitted SMS part waits for the service centre's RP-ACK
/// after the network accepted its `MESSAGE`, by default
/// (`sms_rp_ack_timeout_sec`; see `ims::agent::sms_outbound`).
pub const DEFAULT_SMS_RP_ACK_TIMEOUT_SEC: u64 = 180;

/// How many SMS one line's IMS agent holds at once, queued or being sent, by
/// default (`[sms].outbox_capacity`; see `ims::agent::sms_outbound`).
pub const DEFAULT_SMS_OUTBOX_CAPACITY: usize = 32;

fn default_sms_rp_ack_timeout_sec() -> u64 {
    DEFAULT_SMS_RP_ACK_TIMEOUT_SEC
}

fn default_true() -> bool {
    true
}

/// Which inner address families a line's ePDG tunnel requests (`vips`) and
/// carries (`remote_ts`): `[vowifi].tunnel_address_family`, overridable per
/// `[[vowifi.line]]` (specs/092-epdg-inner-address-family).
///
/// `Dual` is what every line negotiated before the setting existed. `Ipv4`
/// is the remedy for an ePDG that assigns only an IPv4 inner address and
/// then rejects every CHILD_SA rekey that still proposes `::/0` with
/// `INVALID_SELECTORS` (#107). Strongswan engine only; the swu engine
/// always negotiates both families.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelAddressFamily {
    #[default]
    Dual,
    Ipv4,
    Ipv6,
}

impl TunnelAddressFamily {
    /// The value rendered into the template's `@VIPS@`.
    pub fn vips(self) -> &'static str {
        match self {
            Self::Dual => "0.0.0.0, ::",
            Self::Ipv4 => "0.0.0.0",
            Self::Ipv6 => "::",
        }
    }

    /// The value rendered into the template's `@REMOTE_TS@`.
    pub fn remote_ts(self) -> &'static str {
        match self {
            Self::Dual => "0.0.0.0/0, ::/0",
            Self::Ipv4 => "0.0.0.0/0",
            Self::Ipv6 => "::/0",
        }
    }

    /// Whether a P-CSCF address of this family may be selected or published
    /// (specs/092 FR-013). An unparseable address is admitted only by
    /// `Dual`, which keeps the pre-092 behaviour.
    pub fn admits(self, addr: &str) -> bool {
        match self {
            Self::Dual => true,
            Self::Ipv4 => addr.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_ipv4()),
            Self::Ipv6 => addr.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_ipv6()),
        }
    }
}

impl std::str::FromStr for TunnelAddressFamily {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "dual" => Ok(Self::Dual),
            "ipv4" => Ok(Self::Ipv4),
            "ipv6" => Ok(Self::Ipv6),
            other => Err(format!(
                "must be \"dual\", \"ipv4\" or \"ipv6\", got {other:?}"
            )),
        }
    }
}

impl std::fmt::Display for TunnelAddressFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dual => "dual",
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
        })
    }
}

/// Who runs the pcscd smart-card daemon the strongswan engine's lines read
/// their SIMs through (`[vowifi].pcscd`).
///
/// `Managed` is the original behaviour: `supervise` spawns its own pcscd,
/// which is the only option inside the container image, where nothing else
/// provides one. `External` uses a pcscd the host already provides
/// (typically systemd's `pcscd.socket`), for card-reader and modem-backed
/// lines alike: the host's pcscd loads the vpcd virtual reader a
/// modem-backed line needs from the same `/etc/reader.conf.d/vpcd`
/// `supervise` writes. `Auto` picks `External` when something already
/// answers on pcscd's socket, otherwise `Managed`. Two pcscd instances
/// cannot coexist on one host: their control socket path is fixed at
/// compile time (specs/013-multi-card-vowifi research §4), and pcscd
/// refuses to start while another one's pid file names a live process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PcscdMode {
    #[default]
    Auto,
    Managed,
    External,
}

impl std::str::FromStr for PcscdMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "managed" => Ok(Self::Managed),
            "external" => Ok(Self::External),
            other => Err(format!(
                "must be \"auto\", \"managed\" or \"external\", got {other:?}"
            )),
        }
    }
}

impl std::fmt::Display for PcscdMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Managed => "managed",
            Self::External => "external",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SipTransport {
    Udp,
    Tcp,
    Tls,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsVerify {
    Strict,
    Skip,
}

#[derive(Clone, Debug)]
pub struct SipConfig {
    pub server: String,
    pub port: u16,
    pub username: String,
    pub password: Secret<String>,
    pub transport: SipTransport,
    pub local_port: u16,
    pub display_name: String,
    pub tls_verify: TlsVerify,
    /// Address this bridge advertises in SIP signaling (Contact/Via) and in
    /// SDP for RTP media, instead of letting PJSIP's own address discovery
    /// pick one. `None` (the default) preserves today's behavior. Already
    /// resolved — a `[sip].public_addr` hostname is resolved once, here at
    /// config-build time, never later (`specs/050-sip-public-addr/`).
    pub public_addr: Option<std::net::IpAddr>,
    /// Codecs the VoWiFi/VoLTE telephone-side agent may use toward the PBX or
    /// phone, most preferred first (`[sip].codecs`, spec 085). `None` keeps
    /// the default order with AMR/Opus pinned lowest. Ignored by the
    /// circuit-switched path. PCMU is always present when `Some`: the
    /// bridge's internal agent link falls back to it (research R4).
    pub codecs: Option<Vec<PhoneCodec>>,
    /// Offer AMR to the phone octet-aligned (`octet-align=1`) rather than
    /// bandwidth-efficient. Default `true`: most softphones (baresip,
    /// Linphone, many desk phones) implement only the octet-aligned packing
    /// and refuse the other. A far end that makes the offer is followed
    /// either way. VoWiFi/VoLTE only.
    pub amr_octet_align: bool,
    /// PBX final statuses that mean the person rejected the call
    /// (`[sip].reject_statuses`, spec 099). VoWiFi/VoLTE only.
    pub reject_statuses: RejectStatuses,
}

/// The PBX final statuses that count as "the person rejected the call", so
/// the carrier is told `486 Busy Here` rather than the retryable `480`.
///
/// The built-in `486`, `600` and `603` are the RFC 3261 decline responses.
/// `403` is deliberately NOT built in: it can also mean the bridge is not
/// authorised on the PBX, and reporting that as "busy" would hide a fault. A
/// PBX that rejects with a bare `403` is accommodated by listing it in
/// `[sip].reject_statuses`. Configuration only adds; the defaults can never
/// be removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectStatuses {
    extra: Vec<u16>,
}

impl RejectStatuses {
    /// The statuses that are rejects without any configuration.
    pub const DEFAULTS: [u16; 3] = [486, 600, 603];

    /// Only the built-in statuses.
    pub fn defaults() -> Self {
        Self { extra: Vec::new() }
    }

    /// The built-in statuses plus `extra`.
    pub fn with_extra(extra: impl IntoIterator<Item = u16>) -> Self {
        let mut extra: Vec<u16> = extra.into_iter().collect();
        extra.sort_unstable();
        extra.dedup();
        Self { extra }
    }

    pub fn contains(&self, status: u16) -> bool {
        Self::DEFAULTS.contains(&status) || self.extra.contains(&status)
    }
}

impl Default for RejectStatuses {
    fn default() -> Self {
        Self::defaults()
    }
}

/// A codec an operator may name in `[sip].codecs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoneCodec {
    G722,
    Pcmu,
    Pcma,
    AmrWb,
    AmrNb,
    Opus,
}

impl PhoneCodec {
    /// Every variant, in the order the config docs list them.
    pub const ALL: [PhoneCodec; 6] = [
        PhoneCodec::G722,
        PhoneCodec::Pcmu,
        PhoneCodec::Pcma,
        PhoneCodec::AmrWb,
        PhoneCodec::AmrNb,
        PhoneCodec::Opus,
    ];

    /// The name used in the config file.
    pub fn config_name(self) -> &'static str {
        match self {
            PhoneCodec::G722 => "G722",
            PhoneCodec::Pcmu => "PCMU",
            PhoneCodec::Pcma => "PCMA",
            PhoneCodec::AmrWb => "AMR-WB",
            PhoneCodec::AmrNb => "AMR-NB",
            PhoneCodec::Opus => "OPUS",
        }
    }

    /// The codec id PJSIP registers it under.
    pub fn pjsip_id(self) -> &'static str {
        self.pjsip_id_const()
    }

    /// `pjsip_id` as a `const fn`, so priority tables can be `const`.
    pub const fn pjsip_id_const(self) -> &'static str {
        match self {
            PhoneCodec::G722 => "G722/16000/1",
            PhoneCodec::Pcmu => "PCMU/8000/1",
            PhoneCodec::Pcma => "PCMA/8000/1",
            PhoneCodec::AmrWb => "AMR-WB/16000/1",
            PhoneCodec::AmrNb => "AMR/8000/1",
            PhoneCodec::Opus => "opus/48000/2",
        }
    }

    pub fn parse(name: &str) -> Option<PhoneCodec> {
        Self::ALL
            .into_iter()
            .find(|c| c.config_name().eq_ignore_ascii_case(name))
    }
}

#[derive(Clone, Debug)]
pub struct BridgeSection {
    pub sip_destination: String,
    pub sip_dial_timeout_sec: u64,
}

/// One IP phone the embedded registrar will accept (spec 024, FR-002).
#[derive(Clone, Debug)]
pub struct SipServerAccount {
    pub username: String,
    pub password: Secret<String>,
}

/// The opt-in SIP-server mode: IP phones REGISTER here instead of the bridge
/// registering to a PBX (spec 024).
///
/// When `enabled`, `[sip].server`/`username`/`password` and
/// `[bridge].sip_destination` become configuration *errors* rather than
/// requirements — there is no PBX for them to describe. See
/// `build::build_sip_server`.
#[derive(Clone, Debug)]
pub struct SipServerConfig {
    pub enabled: bool,
    pub listen_addr: String,
    pub listen_port: u16,
    pub realm: String,
    /// The single account inbound calls ring. Others may register but are
    /// never called — the bridge places one call at a time and does not fork.
    pub ring_aor: String,
    pub min_expires: u32,
    pub max_expires: u32,
    pub nonce_lifetime_sec: u64,
    pub accounts: Vec<SipServerAccount>,
}

impl SipServerConfig {
    /// The configured password for `username`, if that account exists.
    pub fn password_for(&self, username: &str) -> Option<&str> {
        self.accounts
            .iter()
            .find(|a| a.username == username)
            .map(|a| a.password.expose_secret().as_str())
    }

    /// The SIP URI inbound calls appear to come *from*, as the handset sees it.
    ///
    /// Not simply `ring_aor@listen_addr:listen_port`: `listen_addr` defaults to
    /// the wildcard `0.0.0.0`, which would put a literal `sip:1001@0.0.0.0:5060`
    /// in the `From` of every call — an unroutable address in a header the user
    /// may well see on the handset's screen. A wildcard means "every
    /// interface", which is not an identity, so the realm stands in: it is
    /// already this server's authentication domain, is guaranteed non-empty, and
    /// is guaranteed free of characters that would malform the header.
    ///
    /// Observed in the containerised run of spec 024 T071, which logged
    /// `id=sip:1001@0.0.0.0:5060`.
    pub fn identity_uri(&self) -> String {
        format!(
            "sip:{}@{}:{}",
            self.ring_aor,
            self.identity_host(),
            self.listen_port
        )
    }

    /// The `From` PJSIP should put on a call ringing the phone for a specific
    /// mobile caller — same host substitution as [`identity_uri`], but the
    /// caller's own number in place of `ring_aor`. Falls back to
    /// [`identity_uri`] when the caller ID is unknown (withheld or CLIP not
    /// provided by the network), reproducing the pre-existing behaviour for
    /// that case exactly.
    ///
    /// `pjsua_call_make_call` has no per-call override of `From` — only
    /// per-account (`acc_cfg.id`) — so the caller must rewrite the single
    /// server-mode account's identity before each call it places (see
    /// `pjsua_safe::Account::set_identity`).
    pub fn caller_identity_uri(&self, caller_did: &str) -> String {
        if caller_did.is_empty() {
            return self.identity_uri();
        }
        format!(
            "sip:{}@{}:{}",
            caller_did,
            self.identity_host(),
            self.listen_port
        )
    }

    /// Not simply `listen_addr`: see [`identity_uri`]'s doc comment for why a
    /// wildcard address falls back to the realm.
    fn identity_host(&self) -> &str {
        match self.listen_addr.parse::<std::net::IpAddr>() {
            Ok(ip) if ip.is_unspecified() => self.realm.as_str(),
            _ => self.listen_addr.as_str(),
        }
    }
}

/// The opt-in capability to place a call out over the mobile network from
/// the SIP side (spec 025). Off by default; deliberately minimal — no
/// allow-list, no path preference, no per-line knob (see spec.md
/// Clarifications).
#[derive(Clone, Debug, Default)]
pub struct OutboundConfig {
    pub enabled: bool,
    pub sip_server_dial_mode: SipServerDialMode,
}

/// How a phone registered in `[sip_server]` mode reaches the dial-out
/// account when it INVITEs (`[outbound].sip_server_dial_mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SipServerDialMode {
    /// The registrar relays the INVITE to the dial-out account itself and
    /// passes the responses back. Works with every handset — including those
    /// (e.g. PJSIP-based softphones) that treat a `302` as a failed call.
    #[default]
    Proxy,
    /// The registrar answers `302 Moved Temporarily` and the handset is
    /// expected to re-INVITE the dial-out account. Spec 025's original design.
    Redirect,
}

/// The opt-out switch for the circuit-switched call path (specs/026-
/// disable-circuit-switched). Defaults to enabled — see `RawCs`'s own doc
/// comment on why that default must never be derived.
#[derive(Clone, Debug)]
pub struct CsConfig {
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct SmsConfig {
    pub enabled: bool,
    pub discord_webhook_url: Secret<String>,
    pub db_path: String,
    /// Re-post undelivered Discord notifications (specs/121-sms-alert-retry).
    pub retry_enabled: bool,
    /// Interval of the background retry sweep, per process owning an SMS client.
    pub retry_interval_sec: u64,
    /// A text still undelivered this long after it was received is abandoned.
    pub retry_max_age_sec: u64,
    /// How many SMS each line's IMS agent holds at once, queued or being
    /// sent; a submission beyond it is refused, not queued
    /// (`ims::agent::sms_outbound`).
    pub outbox_capacity: usize,
    /// Ask the service centre for a delivery report (SMS-STATUS-REPORT,
    /// TS 23.040 §9.2.2.3) on every part of an SMS this bridge sends.
    /// Reports for messages already sent with the request are handled
    /// whatever this says now.
    pub request_status_reports: bool,
    /// A sent SMS whose reports have not all arrived this long after it was
    /// queued is settled with what did arrive (`store::sms_delivery`).
    pub status_report_timeout_sec: u64,
}

/// Default for `[sms].status_report_timeout_sec`: 7 days.
pub const DEFAULT_STATUS_REPORT_TIMEOUT_SEC: u64 = 604_800;

#[derive(Clone, Debug)]
pub struct MetricsConfig {
    pub port: u16,
    /// How often each VoWiFi agent re-reports its state
    /// (specs/014-vowifi-metrics-restore). Also sets the staleness
    /// threshold (3x this) after which `metrics::server` marks an agent
    /// down and zeros the gauges it owns.
    pub agent_report_interval_seconds: u64,
    /// How often modem signal quality is read for the web UI and the
    /// `signal_*` gauges (specs/122-management-webui). `0` disables polling.
    pub signal_poll_interval_seconds: u64,
}

/// Default for `[metrics].signal_poll_interval_seconds`.
pub const DEFAULT_EVENT_RETENTION_DAYS: u32 = 30;

pub const DEFAULT_SIGNAL_POLL_INTERVAL_SECONDS: u64 = 60;

/// Floor for a non-zero `[metrics].signal_poll_interval_seconds`: one modem
/// SMS sweep interval, the cadence the IMS path piggy-backs on.
pub const MIN_SIGNAL_POLL_INTERVAL_SECONDS: u64 = 20;

/// The read-only management web UI (specs/122-management-webui). Off unless
/// `enabled`.
#[derive(Clone, Debug)]
pub struct WebuiConfig {
    pub enabled: bool,
    pub listen_addr: String,
    pub port: u16,
    pub password: Secret<String>,
    /// Empty when unset.
    pub grafana_url: String,
}

#[derive(Clone, Debug)]
pub struct ModulesConfig {
    pub retry_interval_sec: u64,
    pub max_concurrent: u32,
}

#[derive(Clone, Debug)]
pub struct ResilienceConfig {
    pub initial_backoff_sec: u64,
    pub max_backoff_sec: u64,
    pub max_retries: u32,
    pub network_loss_timeout_sec: u64,
    pub network_poll_interval_sec: u64,
}

impl Default for ResilienceConfig {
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

#[derive(Clone, Debug)]
pub struct ControlConfig {
    pub socket_path: String,
}

/// Selects the audio latency preset.  `lan` targets same-machine / local-network SIP servers
/// where there is no packet jitter.  `wan` adds headroom for internet SIP trunks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioProfile {
    Lan,
    Wan,
}

/// The concrete numeric knobs derived from an `AudioProfile`.
#[derive(Clone, Debug)]
pub struct AudioProfileSettings {
    /// `ArrayQueue` depth for the capture and playback rings (frames of 20 ms each).
    pub ring_capacity: usize,
    /// PJMEDIA jitter-buffer initial pre-fill in milliseconds.
    pub jb_init_ms: i32,
    /// PJMEDIA jitter-buffer minimum pre-fetch frames.
    pub jb_min_pre: i32,
    /// PJMEDIA jitter-buffer hard ceiling in milliseconds.
    pub jb_max_ms: i32,
}

impl AudioProfileSettings {
    pub fn for_profile(profile: &AudioProfile) -> Self {
        match profile {
            AudioProfile::Lan => Self {
                ring_capacity: 4,
                jb_init_ms: 20,
                jb_min_pre: 1,
                jb_max_ms: 40,
            },
            AudioProfile::Wan => Self {
                ring_capacity: 16,
                jb_init_ms: 60,
                jb_min_pre: 2,
                jb_max_ms: 200,
            },
        }
    }
}

/// Shared by every audio path — circuit-switched AND VoWiFi/VoLTE IMS calls
/// (`vowifi::run_telephony_side`, reused by VoLTE per FR-019).
#[derive(Clone, Debug)]
pub struct AudioConfig {
    pub profile: AudioProfile,
    pub settings: AudioProfileSettings,
    /// When `true`, PJMEDIA VAD and noise suppression are active on the capture path.
    /// Disable only for diagnostics; leave enabled in production.
    pub vad: bool,
    /// ALSA capture (GSM→SIP) ring-buffer depth in milliseconds, passed to PJMEDIA as
    /// `snd_rec_latency`. Larger values absorb scheduling jitter / XRUNs at the cost of
    /// added one-way latency. Range 20–2000; default 150 (PJSUA default is 100).
    pub snd_rec_latency_ms: u32,
    /// ALSA playback (SIP→GSM) ring-buffer depth in milliseconds, passed to PJMEDIA as
    /// `snd_play_latency`. Range 20–2000; default 150 (PJSUA default is 140).
    pub snd_play_latency_ms: u32,
    /// Maximum milliseconds Agent A waits for the next carrier AMR RTP packet
    /// before skipping it and decoding the buffered packets in sequence order.
    /// Only the carrier-to-SIP/PBX transcoding direction uses this buffer;
    /// `0` disables waiting. Shared by VoWiFi and VoLTE, including early media.
    pub rtp_reorder_wait_ms: u64,
}

/// EC20 USB sound-device tuning. Circuit-switched calls ONLY — VoWiFi/VoLTE
/// never touches this modem's ALSA device (`vowifi::run_telephony_side`
/// hard-codes its own tx level and never reads `rx_gain`/`eec_mode`/
/// `rt_audio_prio` at all).
#[derive(Clone, Debug)]
pub struct ModemAudioConfig {
    /// EC20 downlink digital gain sent as `AT+QRXGAIN=<val>` during module init.
    /// Controls how loud SIP audio sounds on the GSM caller's end (SIP→GSM direction).
    /// `None` (default) leaves the modem's firmware default untouched.
    /// Range 0–65535; default varies by audio mode (typically ~32768).
    pub rx_gain: Option<u32>,
    /// EC20 echo-canceller mode word sent as `AT+QEEC=2,<val>` during module init.
    /// Controls which EC subsystems (AEC, DENS noise suppressor, NLPP) are active.
    /// `None` (default) leaves the modem's firmware default untouched.
    /// `Some(0)` disables all EC — recommended for USB audio bridges where there
    /// is no acoustic echo path and the EC only introduces noise artefacts.
    /// Range 0–65535.
    pub eec_mode: Option<u32>,
    /// PJSUA conference-bridge software gain applied to the capture→SIP path
    /// (`pjsua_conf_adjust_tx_level`).  1.0 = unity, <1.0 attenuates, >1.0 amplifies.
    /// Range 0.0–2.0, default 1.0.
    pub tx_level: f32,
    /// `SCHED_FIFO` priority to apply to PJMEDIA's `media` (sound-device) thread once a
    /// call's audio device is open. `0` (default) leaves it at `SCHED_OTHER`. Range 1–99;
    /// 10–30 is recommended. Requires `CAP_SYS_NICE` (privileged container); best-effort,
    /// failures are logged and never fatal.
    pub rt_audio_prio: u32,
}

/// Default ALSA capture latency (ms) — a modest bump over PJSUA's 100 ms to tolerate
/// containerized scheduling jitter without adding excessive one-way delay.
pub const DEFAULT_SND_REC_LATENCY_MS: u32 = 150;
/// Default ALSA playback latency (ms).
pub const DEFAULT_SND_PLAY_LATENCY_MS: u32 = 150;

impl Default for AudioConfig {
    fn default() -> Self {
        let profile = AudioProfile::Lan;
        let settings = AudioProfileSettings::for_profile(&profile);
        Self {
            profile,
            settings,
            vad: true,
            snd_rec_latency_ms: DEFAULT_SND_REC_LATENCY_MS,
            snd_play_latency_ms: DEFAULT_SND_PLAY_LATENCY_MS,
            rtp_reorder_wait_ms: DEFAULT_RTP_REORDER_WAIT_MS,
        }
    }
}

impl Default for ModemAudioConfig {
    fn default() -> Self {
        Self {
            rx_gain: None,
            eec_mode: None,
            tx_level: 1.0,
            rt_audio_prio: 0,
        }
    }
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            socket_path: DEFAULT_CONTROL_SOCKET.to_string(),
        }
    }
}

/// tracing filter level, passed to `observability::logging::init`.  One of
/// `trace`, `debug`, `info` (the default), `warn`, `error`.
#[derive(Clone, Debug)]
pub struct LoggingConfig {
    pub level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScheduledRestartConfig {
    pub enabled: bool,
    pub cron: String,
    pub start_jitter_seconds: u64,
    pub inter_card_gap_seconds: u64,
    pub inter_card_gap_jitter_seconds: u64,
    /// `"full"` (default) or `"radio"` — kept a plain `String` all the way
    /// through, same as `[vowifi].tunnel_engine`, and compared with `==` at
    /// the one call site that acts on it (`modules::CardPool::apply_send_reboot`).
    pub restart_mode: String,
}

impl Default for ScheduledRestartConfig {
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

impl ScheduledRestartConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// Discord alerting for critical operational events (specs/022-discord-
/// critical-alerts) — generalizes the existing `[sms]` webhook into a
/// shared default plus one enable/disable flag and optional webhook
/// override per category. `sms` defaults to enabled (unchanged behavior);
/// the four new categories default to disabled and require explicit
/// opt-in (FR-007).
#[derive(Clone, Debug)]
pub struct AlertsConfig {
    /// Shared default webhook, used by any category without its own
    /// override. Empty means "no default" (FR-008).
    pub default_webhook_url: Secret<String>,
    /// specs/034-alert-identity: operator-set name identifying this
    /// deployment, shown in every alert footer. `None`/empty ⇒ fall back to
    /// the host's system hostname (`alerts::instance_label`).
    pub instance_name: Option<String>,
    /// specs/122-management-webui: `events` rows older than this many days
    /// are pruned. At least 1.
    pub event_retention_days: u32,
    pub sms: CategoryAlertConfig,
    pub module_lifecycle: CategoryAlertConfig,
    pub registration_loss: CategoryAlertConfig,
    pub tunnel_failure: CategoryAlertConfig,
    pub missed_call: CategoryAlertConfig,
    /// specs/027-discover-retry-health. No paired `*Thresholds` struct: see
    /// `RawAlerts::line_discovery_failed`'s doc comment for why.
    pub line_discovery_failed: CategoryAlertConfig,
    /// specs/028-gm-tcp-reconnect. Unlike the categories above it defaults
    /// **enabled**: a registered line whose Gm connection cannot be restored
    /// is unambiguously an incident, not something an operator must opt into.
    pub gm_connection_lost: CategoryAlertConfig,
    /// specs/097. Defaults enabled, like `gm_connection_lost`: a line stuck
    /// rebuilding onto a dead P-CSCF pool is an incident.
    pub pcscf_pool_exhausted: CategoryAlertConfig,
    pub module_lifecycle_thresholds: ModuleLifecycleThresholds,
    pub tunnel_failure_thresholds: TunnelFailureThresholds,
    pub registration_loss_thresholds: RegistrationLossThresholds,
    pub gm_connection_lost_thresholds: GmConnectionLostThresholds,
    pub pcscf_pool_exhausted_thresholds: PcscfPoolExhaustedThresholds,
}

#[derive(Clone, Debug)]
pub struct CategoryAlertConfig {
    pub enabled: bool,
    /// `None` means "use `AlertsConfig::default_webhook_url`".
    pub webhook_url_override: Option<Secret<String>>,
}

impl CategoryAlertConfig {
    fn disabled() -> Self {
        Self {
            enabled: false,
            webhook_url_override: None,
        }
    }
}

/// FR-003, default 60s: how long a module's AT command worker may go
/// without a successful command before it is considered unresponsive.
#[derive(Clone, Copy, Debug)]
pub struct ModuleLifecycleThresholds {
    pub at_worker_unresponsive_sec: u64,
}

impl Default for ModuleLifecycleThresholds {
    fn default() -> Self {
        Self {
            at_worker_unresponsive_sec: 60,
        }
    }
}

/// FR-005, default 300s: how long a VoWiFi line's tunnel may stay
/// non-established before it is considered failed (spec Clarifications
/// Q8 — covers the swu engine's own ~180s bounded establish window plus
/// one steady-state restart cycle).
#[derive(Clone, Copy, Debug)]
pub struct TunnelFailureThresholds {
    pub unhealthy_sec: u64,
}

impl Default for TunnelFailureThresholds {
    fn default() -> Self {
        Self { unhealthy_sec: 300 }
    }
}

/// FR-006, default 300s: how long a line may stay unregistered before it
/// is considered a registration-loss failure (spec Clarifications Q9 —
/// same threshold as tunnel failure, since both sit behind an unbounded
/// auto-restart loop with no natural "give up" signal).
#[derive(Clone, Copy, Debug)]
pub struct RegistrationLossThresholds {
    pub unhealthy_sec: u64,
}

impl Default for RegistrationLossThresholds {
    fn default() -> Self {
        Self { unhealthy_sec: 300 }
    }
}

/// specs/028-gm-tcp-reconnect, default 300s: how long a line's Gm connection
/// may stay down (through reconnects and a re-registration) before it is
/// alerted on. Comfortably longer than detection (~130s) plus the reconnect
/// attempts and the escalation, so a drop that self-heals never pages.
#[derive(Clone, Copy, Debug)]
pub struct GmConnectionLostThresholds {
    pub unhealthy_sec: u64,
}

impl Default for GmConnectionLostThresholds {
    fn default() -> Self {
        Self { unhealthy_sec: 300 }
    }
}

/// specs/097, default 300s: how long after a line's first `PcscfPoolExhausted`
/// rebuild it may go without registering again before it is alerted on. A
/// single rebuild that lands on a working P-CSCF re-registers in well under
/// a minute, so one that self-heals never pages.
#[derive(Clone, Copy, Debug)]
pub struct PcscfPoolExhaustedThresholds {
    pub unhealthy_sec: u64,
}

impl Default for PcscfPoolExhaustedThresholds {
    fn default() -> Self {
        Self { unhealthy_sec: 300 }
    }
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            default_webhook_url: Secret::new(String::new()),
            instance_name: None,
            event_retention_days: DEFAULT_EVENT_RETENTION_DAYS,
            sms: CategoryAlertConfig {
                enabled: true,
                webhook_url_override: None,
            },
            module_lifecycle: CategoryAlertConfig::disabled(),
            registration_loss: CategoryAlertConfig::disabled(),
            tunnel_failure: CategoryAlertConfig::disabled(),
            missed_call: CategoryAlertConfig::disabled(),
            line_discovery_failed: CategoryAlertConfig::disabled(),
            // Defaults enabled — see the field doc on `AlertsConfig`.
            gm_connection_lost: CategoryAlertConfig {
                enabled: true,
                webhook_url_override: None,
            },
            pcscf_pool_exhausted: CategoryAlertConfig {
                enabled: true,
                webhook_url_override: None,
            },
            module_lifecycle_thresholds: ModuleLifecycleThresholds::default(),
            tunnel_failure_thresholds: TunnelFailureThresholds::default(),
            registration_loss_thresholds: RegistrationLossThresholds::default(),
            gm_connection_lost_thresholds: GmConnectionLostThresholds::default(),
            pcscf_pool_exhausted_thresholds: PcscfPoolExhaustedThresholds::default(),
        }
    }
}

/// Which optional originating headers the carrier INVITE carries, one flag
/// per `[vowifi] originating_headers` token.
///
/// All off by default. The minimal header set is what every carrier in
/// production originates on, and none of these has ever been needed to place
/// a call — they exist so a carrier that intercepts a minimal INVITE can be
/// tested against a TS 24.229/MTSI-shaped one without a rebuild
/// (`docs/plans/jio-vowifi-outbound-480.md`). Turn one on only with a capture
/// that says the carrier wants it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OriginatingHeaders {
    /// `"icsi"` — declare the call as MMTel voice, the way an MTSI UE does:
    /// `Accept-Contact: *;+g.3gpp.icsi-ref="…mmtel";explicit;require`,
    /// `P-Preferred-Service`, and the matching `+g.3gpp.icsi-ref` feature tag
    /// on `Contact`. TS 24.173 §5.2/TS 24.229 §5.1.2A.1. An S-CSCF whose
    /// initial filter criteria key MO voice on the ICSI will not match a
    /// request that omits it.
    pub icsi: bool,
    /// `"preferred-identity"` — `P-Preferred-Identity` with the same public
    /// identity already in `From` (TS 24.229 §5.1.2A.1). Only changes anything
    /// where the registration has more than one associated URI and the network
    /// would otherwise pick the wrong service profile.
    pub preferred_identity: bool,
    /// `"supported"` — `Supported: 100rel, timer`.
    ///
    /// **Not free**: advertising `100rel` lets the network answer with
    /// `Require: 100rel`, which obliges us to PRACK every reliable provisional
    /// (implemented — `origination::prack_if_required`), and advertising
    /// `timer` obliges us to refresh the session (RFC 4028 §7.4), which is
    /// **not** implemented. Only useful for testing whether the advertisement
    /// itself changes how the request is routed.
    pub supported: bool,
    /// `"allow"` — the full method list an MTSI UE offers
    /// (`…, PRACK, UPDATE, INFO, MESSAGE, NOTIFY, REFER`) in place of the
    /// five-method minimum.
    pub allow: bool,
}

impl OriginatingHeaders {
    /// The `[vowifi] originating_headers` tokens, in the order they are
    /// documented. Kept beside the struct so the parser and its error message
    /// cannot disagree about what is accepted.
    pub const TOKENS: [&'static str; 4] = ["icsi", "preferred-identity", "supported", "allow"];

    /// Whether any group is on — the check `build_invite` makes before
    /// deciding it can emit the pinned minimal header set verbatim.
    pub fn any(&self) -> bool {
        self.icsi || self.preferred_identity || self.supported || self.allow
    }
}

/// Configuration for the inbound VoWiFi-to-SIP bridge (feature
/// `011-vowifi-sip-bridge`) — a second, independent inbound call path
/// alongside the existing circuit-switched GSM-to-SIP bridge. See
/// `specs/011-vowifi-sip-bridge/plan.md`. Disabled by default: this section
/// only matters when running one of the `vowifi-ims-agent`/`vowifi-sip-agent`
/// subcommands (started automatically by `supervise::orchestrate` when
/// enabled), not for the normal daemon path.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct VowifiConfig {
    /// Master switch — the two `vowifi-*-agent` subcommands refuse to start
    /// (see `main.rs`) when this is `false`, so an operator who hasn't
    /// provisioned VoWiFi can't accidentally bring the mode up.
    pub enabled: bool,
    /// This line's Mobile Country Code, e.g. `"404"`. Not a `[vowifi]` TOML
    /// key — set it on a `[[vowifi.line]]` entry instead (`line_overrides`
    /// below); resolved here by `vowifi::discovery::resolve_one_line`. Empty
    /// (the default) means auto-derive it from the SIM at startup — IMSI via
    /// `AT+CIMI`, with the 2-vs-3-digit MNC ambiguity resolved via EF_AD
    /// (`AT+CRSM`), falling back to numeric `AT+COPS`.
    pub mcc: String,
    /// This line's Mobile Network Code, zero-padded to 3 digits, e.g.
    /// `"094"` (Airtel). Same per-line-only sourcing as `mcc`; empty means
    /// auto-derive.
    pub mnc: String,
    /// Serial AT port for the modem whose SIM authenticates the IMS
    /// registration. Resolved per line from discovery/`[[vowifi.line]]`, not
    /// a `[vowifi]` TOML key.
    pub modem_port: String,
    /// Use TCP (not UDP) for the SIP transport to the P-CSCF. `true` is the
    /// combination that reached `200 OK` on Airtel (see `ims::mod` docs).
    pub use_tcp: bool,
    /// Advertise `Require: sec-agree` / `Security-Client` and negotiate Gm
    /// IPsec. Required by networks (e.g. Vi) that reject a plain REGISTER;
    /// also the combination that worked on Airtel.
    pub sec_agree: bool,
    /// Which URI goes in the REGISTER request line: `"home-domain"` (the
    /// default — the `ims.mnc<MNC>.mcc<MCC>.3gppnetwork.org` realm that
    /// TS 24.229 §5.1.1.2 mandates, and what every real handset sends) or
    /// `"pcscf"` (the literal P-CSCF address, the historical default).
    ///
    /// The default moved to `"home-domain"` on evidence: Jio rejects the
    /// P-CSCF-address form *before any authentication challenge* — `483 Too
    /// Many Hops` from one instance, `403 Forbidden` from another, across four
    /// P-CSCFs and two SIMs on two hosts — because the proxy finds its own
    /// address in the request line and trips loop detection. Vodafone was then
    /// verified to register with the realm form too (2026-08-15).
    ///
    /// It stays configurable rather than becoming a constant because of one
    /// unverified counter-example: Airtel is recorded as answering `406 User
    /// Unknown` to the realm form. That predates this work and was never
    /// re-tested; `406` is an identity-resolution error, so it more likely
    /// pointed at a wrong IMPU at the time. If an Airtel deployment regresses,
    /// set `"pcscf"` — and please record the capture, because that would be
    /// the first real evidence for the old default.
    pub register_request_uri: String,
    /// Pin the Gm IPsec auth/cipher algorithm rather than taking the P-CSCF's
    /// highest-`q` offer. Empty = follow the network's preference. Needed when
    /// a P-CSCF advertises a preference it does not actually use, which shows
    /// up only as its ESP replies failing integrity — see
    /// `ims::gm_ipsec::select_security_server`.
    pub gm_auth_alg: String,
    pub gm_cipher_alg: String,
    /// Answer a network-initiated request (INVITE, BYE, NOTIFY, MESSAGE) over
    /// the Gm **client** leg — `port_uc -> port_ps`, the connection we
    /// registered over — instead of the socket the request arrived on.
    ///
    /// Off by default, and deliberately so: RFC 3261 §18.2.2 says a response
    /// belongs on the transport its request came in over, and Airtel and Vi
    /// answer correctly there today. Turning this on for them would move
    /// every response onto a leg they have never been asked to read.
    ///
    /// It exists because Jio ignores responses sent from `port_us` — verified
    /// on the wire to both of its protected ports, with the correct SPI,
    /// monotonic ESP sequence and well-formed SIP, while it validated our ESP
    /// on the client SA continuously. The symptom is call-independent and so
    /// cannot be blamed on anything in our SDP: Jio simply retransmits its
    /// INVITE every 2s, meaning not even our `100 Trying` lands. Answering on
    /// the SA it demonstrably trusts is what made an inbound Jio call reach a
    /// dialog at all (measured 2026-08-15, re-tested from scratch after the
    /// `disable_policy` and compact-header fixes rather than trusted).
    ///
    /// TS 33.203 keys all four SAs from one `IK`, so there is no
    /// cryptographic difference between the responses Jio accepts and the ones
    /// it drops, and no spec basis for this. It is a carrier quirk, recorded
    /// as one — like `register_request_uri` above, whose default moved on the
    /// same kind of evidence.
    pub respond_on_client: bool,
    /// Acknowledge an SMS delivered over IMS at the RP layer as well as the
    /// SIP one — TS 24.341 §5.3.2.4's delivery report, an RP-ACK carried in a
    /// `MESSAGE` request of our own back to the IP-SM-GW. On by default:
    /// §5.3.2.3 asks for both answers, and every real handset sends both.
    ///
    /// The procedure is the same over the cellular access as over Wi-Fi —
    /// see `VolteConfig::sms_delivery_report`, VoLTE's own copy of this
    /// switch, kept separate so a VoWiFi-only or VoLTE-only reader is never
    /// left wondering whether the other section's key affects them.
    ///
    /// On Jio this is not optional, measured by A/B on a live line
    /// (2026-08-24): with the report off, a submitted SMS is *never*
    /// delivered — the message centre sends only Type 0 reachability probes
    /// and holds the text, and `[cs].enabled` does not rescue it. Turning the
    /// report on released a message stranded twelve minutes earlier within
    /// 40s. Both stranded messages did eventually arrive once acknowledgement
    /// resumed — the second only ~42 minutes after it was sent, on the
    /// message centre's own retry schedule — so the failure mode is
    /// indefinite delay, not immediate loss. How long that holds before the
    /// centre gives up was not measured.
    ///
    /// Vodafone/Vi delivers real SMS without ever having received a report,
    /// so this is not a precondition everywhere. Turn it off only to isolate
    /// a carrier that turns out to dislike the report — and record the
    /// capture if you do, because no such carrier is known.
    pub sms_delivery_report: bool,
    /// Put the P-CSCF first in the delivery report's `Route` set, ahead of
    /// the registrar's `Service-Route` entries (TS 24.341 Annex B.6 table
    /// B.6-7, TS 24.229 §5.1.2A.1.1). On by default. Off restores the
    /// previous route set (Service-Route entries only), the immediate
    /// rollback if a carrier dislikes the extra hop. See
    /// `VolteConfig::sms_report_pcscf_route`.
    pub sms_report_pcscf_route: bool,
    /// Whether an inbound `Privacy: id`/`user` withholds the caller's CNAP
    /// name (`ims::session::caller_identity_is_private`) from the PBX/
    /// SIP-server leg — RFC 3325 §9.1's withholding obligation for onward
    /// signaling. On by default: the number itself was already presented
    /// unconditionally before this bridge learned to forward the name at
    /// all, so honouring `Privacy` on the new signal is the conservative
    /// default. Turn off only for a deployment where the onward leg is
    /// already fully trusted (e.g. an internal PBX no caller-facing party
    /// ever sees) and always showing the real name is preferred over
    /// honouring a carrier's withholding request.
    ///
    /// The `Privacy` header is a SIP/IMS-layer signal, not an access one —
    /// see `VolteConfig::respect_caller_privacy`, VoLTE's own copy, kept
    /// separate for the same reason as `sms_delivery_report` above.
    pub respect_caller_privacy: bool,
    /// How long, in seconds, a reg-event NOTIFY reporting our registration
    /// `rejected` holds this line off before its one next attempt
    /// (specs/089, TS 24.229 §5.1.1.7). The network's own `retry-after`
    /// wins when it is longer. Never counted against the renewal-failure
    /// budget, so a network that keeps rejecting us does not restart the
    /// agent. `60..=86400`; per line via `[[vowifi.line]]`.
    #[serde(default = "default_reg_rejected_cooldown_sec")]
    pub reg_rejected_cooldown_sec: u64,
    /// How long, in seconds, an SMS part this line sends waits for the
    /// service centre's RP-ACK once the network has answered its `MESSAGE`
    /// 2xx, before the part is sent again. Deliberately longer than TR1M
    /// (45 s, which still bounds the wait for the SIP answer itself): the SC
    /// already has the part, and a copy resent after it delivered the first
    /// reaches the recipient twice, since TP-RD only stops a duplicate the SC
    /// still holds. A live service centre answered 52 s after its `202`.
    /// `30..=3600`; see `ims::agent::sms_outbound`.
    #[serde(default = "default_sms_rp_ack_timeout_sec")]
    pub sms_rp_ack_timeout_sec: u64,
    /// Whether a line may carry a second call while it has one answered
    /// (specs/166, issue #217): a carrier call to the line rings the
    /// phone/PBX as a separate, waiting call, and a dial-out may use the
    /// line's second slot. At most two calls; a third is refused `486`.
    /// Off by default, which keeps one call per line. Per line via
    /// `[[vowifi.line]]`.
    #[serde(default)]
    pub call_waiting: bool,
    /// Whether a hold from the phone/PBX on a bridged call is passed on to
    /// the carrier as a hold re-INVITE (specs/166 FR-008), for every IMS
    /// call whether or not `call_waiting` is on. On by default; turn it off
    /// for a carrier that mishandles it, and a phone hold then stays local
    /// as before. Per line via `[[vowifi.line]]`.
    #[serde(default = "default_true")]
    pub propagate_hold: bool,
    /// Extra originating (INVITE) headers a carrier's TAS may want before it
    /// will treat the request as an MMTel voice call.
    ///
    /// Empty (the default) keeps the minimal header set every carrier in
    /// production originates on today — see
    /// `ims::call::the_originating_header_set_is_pinned`. Each entry opts one
    /// group in; see [`OriginatingHeaders`] for what each does and
    /// `docs/plans/jio-vowifi-outbound-480.md` for why they exist.
    pub originating_headers: OriginatingHeaders,
    /// Base path Agent A reads the tunnel-assigned P-CSCF address from, written
    /// by `supervise::orchestrate` once this line's tunnel is up.
    ///
    /// This is a *base*: per-line resolution appends `-{index}`, so the
    /// configured `/tmp/pcscf` becomes `/tmp/pcscf-0`, `/tmp/pcscf-1`, ... Each
    /// line's tunnel is assigned its own P-CSCF by its own carrier, so a single
    /// shared file makes concurrently-establishing lines overwrite each other.
    pub pcscf_source_path: String,
    /// Agent A's address on the dedicated veth link (the `ims`-netns end).
    /// Pure per-line infrastructure, always derived from the line's index —
    /// not a `[vowifi]` TOML key.
    pub veth_local_addr: String,
    /// Agent B's address on the dedicated veth link (the default-netns end).
    /// Derived, not configurable — see `veth_local_addr`.
    pub veth_peer_addr: String,
    /// TCP port the Agent A↔B control channel listens on/connects to over
    /// the veth link (`contracts/agent-control-protocol.md`).
    pub control_port: u16,
    /// Carry the carrier's wideband audio all the way to the PBX instead of
    /// narrowing it to 8 kHz at the first hop.
    ///
    /// With this on, Agent A prefers the carrier's AMR-WB (16 kHz) over its
    /// PCMU, hands it to Agent B as `L16/16000` over the veth link, and Agent B
    /// runs a 16 kHz PJMEDIA conference bridge offering G.722 to the PBX. With
    /// it off, every leg is 8 kHz — the behavior before wideband existed.
    ///
    /// Narrowband calls are unaffected either way: a carrier that offers only
    /// PCMU or AMR-NB (both 8 kHz) is answered and bridged exactly as before,
    /// with the veth link staying on PCMU. Turn this off only if the PBX
    /// mishandles a G.722 offer.
    pub wideband: bool,
    /// Whether a confirmed stall terminates the agent so the supervisor
    /// restarts this line (specs/039-at-stall-watchdog, FR-034).
    ///
    /// On by default. Turn it off only to preserve a wedged line for live
    /// diagnosis: the stall is still detected, logged, and reported through
    /// `vowifi-status`, the metrics and the container healthcheck (FR-035) —
    /// the process simply is not exited. Leaving this off in production
    /// reinstates the multi-hour silent outage this feature exists to prevent.
    pub watchdog_recovery_enabled: bool,
    /// APN used by the `swu` engine's dialer (specs/011-vowifi-sip-bridge).
    pub apn: String,
    /// Network namespace the ePDG tunnel lives in — created by
    /// `supervise::epdg_iface`, used by both engines. Derived per line, not a
    /// `[vowifi]` TOML key.
    pub netns: String,
    /// Shared override forcing every line's ePDG FQDN, bypassing the
    /// per-line 3GPP-standard derivation from that line's own `mcc`/`mnc`
    /// (which `supervise::orchestrate` performs itself). Empty (the default)
    /// leaves that per-line derivation alone.
    pub epdg_fqdn: String,
    /// Skip DNS resolution and dial this ePDG IP directly. `None` (the
    /// default) means resolve `epdg_fqdn` at startup.
    pub epdg_ip: Option<String>,
    /// Force this as the tunnel's local source address instead of letting
    /// the kernel/charon pick one via routing to the ePDG. `None` (the
    /// default) means auto-select.
    pub src_addr: Option<String>,
    /// Whether each line runs the idle-tunnel keepalive (a TCP connect to
    /// the P-CSCF's SIP port every `keepalive_interval_sec`, result
    /// discarded). Off by default since #120: the line supervisor already
    /// probes the P-CSCF every 30s, and the extra traffic keeps strongSwan's
    /// own DPD and NAT-T keepalives from running. Turn on only for a carrier
    /// that drops an idle bearer (#106).
    pub idle_keepalive: bool,
    /// SIM-drop recovery for this line (specs/171); see [`SimDropConfig`].
    /// A resolved per-line config carries the line's own override here.
    #[serde(default)]
    pub sim_drop: SimDropConfig,
    /// Whether the line supervisor probes each line's P-CSCF every tick (a TCP
    /// connect to its unprotected SIP port) and rebuilds the tunnel after ~90s
    /// of failures. Off by default (#120, specs/119-supervisor-probe-flag): no
    /// handset does this, and the per-tick route repair, the rebuild when the
    /// agent has marked every P-CSCF, and tuned DPD cover what it caught.
    pub supervisor_pcscf_probe: bool,
    /// Whether the IMS agent sends a SIP OPTIONS to the P-CSCF every 120s on
    /// an otherwise idle Gm connection, and treats an unanswered one as a dead
    /// connection (#164). Off by default: SIP requires a UE to answer OPTIONS,
    /// not to send it on a timer, and we advertise no Via `keep` (RFC 6223), so
    /// no negotiated keepalive is owed. Off, a dead connection is still found
    /// by the reg-event SUBSCRIBE confirm probe, a failed send, the repair
    /// ladder and the registration renewal, just later than the ~130s bound
    /// the timer gave. Applies to both VoWiFi and VoLTE lines.
    pub gm_options_keepalive: bool,
    /// Forward AMR audio between the carrier and an AMR-capable client without
    /// decoding it (#111 option 2a, specs/120-amr-passthrough-forwarder).
    /// Inbound VoWiFi/VoLTE calls only, off by default; a call that does not
    /// qualify is transcoded exactly as before. Per deployment; takes effect
    /// when the container is recreated.
    pub amr_passthrough: bool,
    /// What to do when the carrier's AMR `mode-set` is narrower than what the
    /// client answered (Jio always offers `0,1,2,3`): `strict` (default)
    /// transcodes; `relax` forwards and counts client frames outside the set;
    /// `relax_drop` forwards and drops them. Either relaxed value also clamps
    /// the codec mode request sent to the client into the set. Only read when
    /// `amr_passthrough` is on.
    pub amr_mode_set: crate::amr_forward::ModeSetPolicy,
    /// Follow a forwarded call's client when its RTP comes from an address
    /// other than the one in its SDP (a client behind NAT), instead of
    /// dropping it. The first well-formed packet of the negotiated payload
    /// type wins, and only until a packet has been heard from the advertised
    /// address. Off by default: the strict source check is what keeps another
    /// host on the network from injecting audio or digits into the carrier
    /// call. Only read when `amr_passthrough` is on.
    pub amr_client_rtp_latch: bool,
    /// Idle-tunnel keepalive interval (seconds) — a TCP connect to the
    /// P-CSCF's SIP port, since operators commonly filter ICMP over the
    /// tunnel (confirmed on Vodafone India). Only applies when
    /// `idle_keepalive` is on; range-checked either way.
    pub keepalive_interval_sec: u64,
    /// Seconds without anything received from the ePDG before charon sends a
    /// DPD request on a strongSwan line; `0` turns charon-initiated DPD off
    /// (the line still answers the ePDG's own). Rendered as each connection's
    /// `dpd_delay`. 120 by default, the Android IWLAN default (specs/098 R1),
    /// where it was a hard-coded 30s: with the supervisor's P-CSCF probe gone,
    /// 30s DPD let one ignored request tear down a working tunnel (#120
    /// finding 2). No effect while that probe runs, since its traffic keeps
    /// DPD from ever firing. `0` or 10–3600.
    pub dpd_delay_sec: u64,
    /// Whether the underlay guard runs on every strongSwan line (specs/100).
    /// On by default: while the path from this host to a line's ePDG is down
    /// (no route, or the ePDG stopped answering), the supervisor stands back
    /// from the recoveries that are only inferred from the ePDG being
    /// unreachable, so an uplink outage no longer churns the tunnel, restarts
    /// the agent or raises a false flapping alert. Structural recoveries (a
    /// dead charon, a vanished interface, a missing namespace route) are never
    /// held, and a hold ends on its own after 15 minutes. `false` restores the
    /// pre-guard behaviour exactly, apart from the half-open IKE_SA fix, which
    /// always runs. Ignored by the swu engine. Per deployment, not per line.
    pub underlay_guard: bool,
    /// Whether a strongSwan line rekeys its IKE_SA as soon as the ePDG is seen
    /// restarting its own message IDs on it (charon logs `received message ID
    /// 0, expected N, ignored`). Unanswered, such an ePDG drops the SA about
    /// 40 s later without a DELETE, and the line is down for some 4 minutes
    /// while charon retransmits and the tunnel is rebuilt. An IKE rekey starts
    /// a new IKE_SA whose message IDs begin at 0 on both sides and keeps the
    /// CHILD_SAs, so the tunnel, its address and the registration survive if
    /// the ePDG accepts it. Off by default: an experiment. Ignored by the swu
    /// engine. Per deployment, not per line.
    pub epdg_msgid_reset_rekey: bool,
    /// Name of the veth interface end in the container's default netns
    /// (Agent B's side). Derived per line, not a `[vowifi]` TOML key.
    pub veth_sip_iface: String,
    /// Name of the veth interface end inside `netns` (Agent A's side).
    /// Derived, not configurable — see `veth_sip_iface`.
    pub veth_ims_iface: String,
    /// ePDG tunnel engine: `"strongswan"` (the default — proper IKE
    /// rekeying/re-auth/DPD/MOBIKE, netns survives reconnects) or `"swu"`
    /// (the original SWu-IKEv2 Python dialer, kept as an explicit fallback
    /// — see specs/012-strongswan-epdg).
    pub tunnel_engine: String,
    /// Inner address families this line's ePDG tunnel requests
    /// (specs/092-epdg-inner-address-family). The `[vowifi]` value until
    /// `vowifi::discovery::resolve_one_line` applies the line's override, so
    /// a resolved line carries its **effective** family. `#[serde(default)]`
    /// so a line-resolution file from an older build reads as `Dual`.
    #[serde(default)]
    pub tunnel_address_family: TunnelAddressFamily,
    /// XFRM interface name the strongswan engine creates inside `netns`.
    /// Derived per line, not a `[vowifi]` TOML key.
    pub strongswan_tun_iface: String,
    /// XFRM interface's `if_id`, pinned so it (and `netns`) survive
    /// reconnects (specs/012-strongswan-epdg FR-005/FR-011). Derived, not
    /// configurable — see `strongswan_tun_iface`.
    pub strongswan_if_id: u32,
    /// Host running the vpcd virtual smart-card reader (pcscd's vpcd
    /// driver) that `vowifi-usim-bridge` connects to. Shared across lines.
    pub vpcd_host: String,
    /// Base TCP port pcscd's shared vpcd reader listens on — one reader
    /// serves every line, at `base + index` per line (rendered into
    /// `/etc/reader.conf.d/vpcd` and dialled by `vowifi-usim-bridge`, so
    /// both ends move together). A genuine `[vowifi]` TOML key, unlike the
    /// other per-line infra fields: keep it below the kernel's ephemeral
    /// range (`net.ipv4.ip_local_port_range`) — under `network_mode: host`
    /// an unrelated outbound connection can otherwise grab the port first.
    pub vpcd_port: u16,
    /// Who runs pcscd — see [`PcscdMode`]. `#[serde(default)]` so a
    /// line-resolution file from an older build reads as `Auto`.
    #[serde(default)]
    pub pcscd: PcscdMode,
    /// Diagnostic escape hatch: use this IMSI instead of reading it from the
    /// SIM via `vowifi-imsi` (`AT+CIMI`). Not a `[vowifi]` TOML key — set it
    /// on a `[[vowifi.line]]` entry instead.
    pub imsi_override: Option<String>,
    /// Diagnostic escape hatch: use this IMEI instead of reading it from the
    /// modem via `AT+CGSN`. Not a `[vowifi]` TOML key — set it on a
    /// `[[vowifi.line]]` entry instead. Same rationale as `imsi_override`:
    /// both IMSI and IMEI are static for a given SIM/modem pair, so pinning
    /// them removes `ims::agent::run_inner`'s only two AT-command
    /// dependencies from the per-registration hot path (every
    /// `vowifi-ims-agent` restart, e.g. on a P-CSCF change) — the path where
    /// a modem AT channel wedged by concurrent circuit-switched/USIM traffic
    /// has caused hours-long registration outages that only a modem power
    /// cycle (`AT+CFUN=1,1`) could clear.
    pub imei_override: Option<String>,
    /// This line's SIM comes from a physical PC/SC reader, not a modem
    /// (specs/023-omnikey-pcsc-vowifi) — threaded through from the matching
    /// `VowifiLineOverride` by `vowifi::discovery::resolve_one_pcsc_line` so
    /// `ims::agent::run` (which only ever sees this derived `VowifiConfig`,
    /// not the raw override) knows to register via `PcscTransport` instead
    /// of opening `modem_port`.
    pub pcsc_reader: bool,
    /// Upper bound on concurrently supported VoWiFi lines
    /// (specs/013-multi-card-vowifi FR-016) — modems discovered beyond this
    /// count are reported and skipped rather than silently dropped. Same
    /// order of magnitude as `[modules].max_concurrent`, the circuit-switched
    /// equivalent.
    pub max_lines: u32,
    /// Explicit per-line overrides (specs/013-multi-card-vowifi FR-009):
    /// pins a specific modem to VoWiFi regardless of the default
    /// audio-capability-based role assignment, and/or fixes that line's
    /// mcc/mnc/imsi instead of auto-deriving them. Empty (the default) means
    /// every VoWiFi line is fully auto-discovered.
    pub line_overrides: Vec<VowifiLineOverride>,
}

/// One `[[vowifi.line]]` entry — see `VowifiConfig::line_overrides`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VowifiLineOverride {
    /// Match a modem by its USB hardware serial (`modules::discovery`'s
    /// `usb_serial`), the same identity `derive_module_id` hashes into a
    /// card id. Preferred over `modem_port` since a serial number survives
    /// the device path changing across reboots/USB re-enumeration.
    pub modem_serial: Option<String>,
    /// Match (or force) a modem by its AT serial device path directly —
    /// the escape hatch for a modem discovery can't identify by serial
    /// (e.g. it reports an empty `serial` sysfs attribute).
    pub modem_port: Option<String>,
    /// `[[vowifi.line]].sim_drop_recovery`: wins over `[vowifi]`'s value,
    /// whichever direction (specs/171 FR-003).
    #[serde(default)]
    pub sim_drop_recovery: Option<bool>,
    /// Fix this line's home network identity instead of auto-deriving it
    /// from the SIM. Must be set together with `mnc`.
    pub mcc: Option<String>,
    pub mnc: Option<String>,
    /// Diagnostic escape hatch: use this IMSI instead of reading it from the
    /// SIM via `vowifi-imsi` (`AT+CIMI`), scoped to this one line.
    pub imsi_override: Option<String>,
    /// Diagnostic escape hatch: use this IMEI instead of reading it from the
    /// modem via `AT+CGSN`, scoped to this one line.
    pub imei_override: Option<String>,
    /// This line's SIM comes from a physical PC/SC reader (e.g. OmniKey
    /// AG 3x21) rather than a modem (specs/023-omnikey-pcsc-vowifi). When
    /// `true`, `modem_serial`/`modem_port` are not modem matchers (and must
    /// be unset), and `mcc`/`mnc`/`imsi_override` are mandatory — there is no
    /// modem to derive them from. Only meaningful with
    /// `[vowifi].tunnel_engine = "strongswan"`, whose `eap-sim-pcsc` plugin
    /// talks to `pcscd` directly; the `swu` engine has no PC/SC support and
    /// `supervise` fails fast at startup if this is set under it.
    pub pcsc_reader: bool,
    /// specs/034-alert-identity: this line's phone number, shown in its alert
    /// notifications. Mirrors `VolteLineOverride::msisdn`. Optional; unset ⇒
    /// alerts for this line show `unknown` in the phone field.
    pub msisdn: Option<String>,
    /// specs/168-line-did: this line's DID. An inbound call is sent to the PBX
    /// with it as the Request-URI user (ahead of `[bridge].sip_destination`),
    /// and a dial-out whose caller ID is this DID is placed on this line. An
    /// optional leading `+`, then digits; matched ignoring the `+`.
    #[serde(default)]
    pub did: Option<String>,
    /// Overrides `VowifiConfig::reg_rejected_cooldown_sec` for this line.
    #[serde(default)]
    pub reg_rejected_cooldown_sec: Option<u64>,
    /// Overrides `VowifiConfig::call_waiting` for this line.
    #[serde(default)]
    pub call_waiting: Option<bool>,
    /// Overrides `VowifiConfig::propagate_hold` for this line.
    #[serde(default)]
    pub propagate_hold: Option<bool>,
    /// Overrides `VowifiConfig::tunnel_address_family` for this line
    /// (specs/092-epdg-inner-address-family). `None` inherits `[vowifi]`.
    #[serde(default)]
    pub tunnel_address_family: Option<TunnelAddressFamily>,
}

impl Default for VowifiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mcc: String::new(),
            mnc: String::new(),
            modem_port: String::new(),
            use_tcp: true,
            sec_agree: true,
            register_request_uri: "home-domain".to_string(),
            gm_auth_alg: String::new(),
            gm_cipher_alg: String::new(),
            respond_on_client: false,
            sms_delivery_report: true,
            sms_report_pcscf_route: true,
            reg_rejected_cooldown_sec: DEFAULT_REG_REJECTED_COOLDOWN_SEC,
            sms_rp_ack_timeout_sec: DEFAULT_SMS_RP_ACK_TIMEOUT_SEC,
            call_waiting: false,
            propagate_hold: true,
            respect_caller_privacy: true,
            originating_headers: OriginatingHeaders::default(),
            pcscf_source_path: "/tmp/pcscf".to_string(),
            veth_local_addr: "10.99.0.1".to_string(),
            veth_peer_addr: "10.99.0.2".to_string(),
            control_port: 7050,
            wideband: true,
            watchdog_recovery_enabled: true,
            apn: "ims".to_string(),
            netns: "ims".to_string(),
            epdg_fqdn: String::new(),
            epdg_ip: None,
            src_addr: None,
            idle_keepalive: false,
            sim_drop: SimDropConfig::default(),
            supervisor_pcscf_probe: false,
            gm_options_keepalive: false,
            amr_passthrough: false,
            amr_mode_set: crate::amr_forward::ModeSetPolicy::Strict,
            amr_client_rtp_latch: false,
            keepalive_interval_sec: 30,
            dpd_delay_sec: DEFAULT_DPD_DELAY_SEC,
            underlay_guard: true,
            epdg_msgid_reset_rekey: false,
            veth_sip_iface: "veth-sip".to_string(),
            veth_ims_iface: "veth-ims".to_string(),
            tunnel_engine: "strongswan".to_string(),
            tunnel_address_family: TunnelAddressFamily::Dual,
            strongswan_tun_iface: "tun23".to_string(),
            strongswan_if_id: 23,
            vpcd_host: "127.0.0.1".to_string(),
            vpcd_port: 15963,
            pcscd: PcscdMode::Auto,
            imsi_override: None,
            imei_override: None,
            pcsc_reader: false,
            max_lines: 8,
            line_overrides: Vec::new(),
        }
    }
}

/// `[volte]` — host-side IMS over LTE (specs/015-volte-host-ims).
///
/// Enabling it always bridges: every discovered line answers calls and hands
/// them to the PBX/SIP-server leg, its LTE interface isolated in a namespace
/// of its own (specs/020-volte-line-netns). There is no registration-only
/// mode, the same as `[vowifi]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolteConfig {
    pub enabled: bool,
    /// File a VoWiFi line wrote its tunnel-assigned P-CSCF to, reused here so
    /// an LTE line can borrow it — this carrier publishes none over LTE.
    ///
    /// Names **one specific VoWiFi line** (`/tmp/pcscf-0` by default, i.e.
    /// line 0). It must: each VoWiFi line's P-CSCF comes from its own carrier,
    /// so with more than one line there is no single "the" address to pick up,
    /// and silently taking whichever was written last is a real bug this
    /// project has already paid for. Point it at another line's file to use
    /// that carrier's address instead.
    pub pcscf_source_path: String,
    /// Upper bound on concurrently bridged LTE lines (specs/018-volte-multi-
    /// modem) — the counterpart to `[vowifi].max_lines`. Modems discovered
    /// beyond this count are reported and skipped rather than silently
    /// dropped.
    pub max_lines: u32,
    /// Explicit per-line overrides (specs/018-volte-multi-modem), the LTE
    /// counterpart to `[[vowifi.line]]`: pins a specific modem to the bridge
    /// and/or fixes that line's `cid`/`apn`/`pcscf`/`iface`/`msisdn` instead
    /// of inheriting them from the `[volte]` base. Empty (the default) means
    /// every line is fully auto-discovered with the base settings.
    pub line_overrides: Vec<VolteLineOverride>,
    /// Which URI goes in the REGISTER request line, over the LTE access —
    /// the counterpart to `VowifiConfig::register_request_uri`, same accepted
    /// values and same underlying network behaviour (it is the same P-CSCF,
    /// reached over a different bearer). Jio rejects the P-CSCF-address form
    /// pre-challenge on VoWiFi and over LTE alike.
    ///
    /// Defaults to `"home-domain"` (2026-09-17), matching `[vowifi]`'s
    /// default and TS 24.229 §5.1.1.2 — confirmed working on both Jio (where
    /// it's required) and Vodafone (where it was merely verified harmless).
    /// Set `"pcscf"` for a deployment that needs the old address form.
    pub register_request_uri: String,
    /// Answer network-initiated requests over the Gm client leg — the LTE
    /// counterpart to `VowifiConfig::respond_on_client`, same carrier quirk.
    /// The host-side LTE path installs its own Gm IPsec SAs exactly as the
    /// ePDG path does, so Jio drops responses from `port_us` here too: without
    /// this, Jio retransmits the INVITE, never sees our 200 OK, keeps the
    /// caller ringing, answers our BYE with 481, and never sends media.
    /// Defaults to `true` (2026-09-16): confirmed required on Jio and
    /// harmless on Vodafone. Set `false` for a carrier proven to need
    /// RFC 3261 §18.2.2's normal behaviour instead.
    pub respond_on_client: bool,
    /// Acknowledge an SMS delivered over this registration at the RP layer —
    /// the LTE counterpart to `VowifiConfig::sms_delivery_report`, same
    /// TS 24.341 §5.3.2.4 procedure: the access bearer is irrelevant to an
    /// SMS-over-IP delivery report. Settable independently as its own
    /// `[volte]` key, but when that key is absent this **inherits
    /// `[vowifi].sms_delivery_report`** rather than defaulting to `true` on
    /// its own — a config written before `[volte]` had this key already
    /// relied on the `[vowifi]` value governing VoLTE too (both paths read
    /// the same shared dispatcher), so an upgrade must not silently flip
    /// VoLTE's behaviour back to the default. See `build::build_volte`.
    pub sms_delivery_report: bool,
    /// The LTE counterpart to `VowifiConfig::sms_report_pcscf_route`.
    /// Inherits `[vowifi]`'s value when the `[volte]` key is absent, like
    /// `sms_delivery_report` above.
    pub sms_report_pcscf_route: bool,
    /// Whether an inbound `Privacy: id`/`user` withholds the caller's CNAP
    /// name from the PBX/SIP-server leg — the LTE counterpart to
    /// `VowifiConfig::respect_caller_privacy`, same RFC 3325 §9.1 obligation.
    /// Inherits `[vowifi].respect_caller_privacy` when the `[volte]` key is
    /// absent, for the same upgrade-compatibility reason as
    /// `sms_delivery_report` above.
    pub respect_caller_privacy: bool,
    /// The LTE counterpart to `VowifiConfig::reg_rejected_cooldown_sec`.
    /// Inherits `[vowifi]`'s value when the `[volte]` key is absent, like
    /// `sms_delivery_report` above; per line via `[[volte.line]]`.
    pub reg_rejected_cooldown_sec: u64,
    /// The LTE counterpart to `VowifiConfig::sms_rp_ack_timeout_sec`.
    /// Inherits `[vowifi]`'s value when the `[volte]` key is absent, like
    /// `sms_delivery_report` above.
    pub sms_rp_ack_timeout_sec: u64,
    /// The LTE counterpart to `VowifiConfig::call_waiting`. Inherits
    /// `[vowifi]`'s value when the `[volte]` key is absent; per line via
    /// `[[volte.line]]`.
    pub call_waiting: bool,
    /// The LTE counterpart to `VowifiConfig::propagate_hold`. Inherits like
    /// `call_waiting`.
    pub propagate_hold: bool,
    /// Base network namespace name for a line's carrier-facing half
    /// (specs/020-volte-line-netns). Line 0 uses this unindexed; later lines
    /// append their index — the LTE analogue of `[vowifi].netns`, on a
    /// distinct default ("volte" vs "ims") so the two subsystems' namespaces
    /// can never collide when both are enabled in the same container
    /// (FR-004a). Pure per-line infrastructure, always derived — not a
    /// `[volte]` TOML key, same as `[vowifi]`'s equivalent fields.
    pub netns: String,
    /// Base name for the veth end inside a line's namespace (the carrier
    /// agent's side) — the LTE analogue of `[vowifi].veth_ims_iface`.
    /// Derived, not configurable — see `netns`.
    pub veth_carrier_iface: String,
    /// Base name for the veth end in the default namespace (the shared
    /// telephony half's side) — the LTE analogue of `[vowifi].veth_sip_iface`.
    /// Derived, not configurable — see `netns`.
    pub veth_telephony_iface: String,
    /// Base `/30` address for the carrier-agent side of the veth link — the
    /// LTE analogue of `[vowifi].veth_local_addr`, on a distinct default
    /// block from `[vowifi]`'s so the two subsystems' veth addressing cannot
    /// collide either. Derived, not configurable — see `netns`.
    pub veth_carrier_addr: String,
    /// Base `/30` address for the telephony-half side of the veth link — the
    /// LTE analogue of `[vowifi].veth_peer_addr`. Derived, not configurable
    /// — see `netns`.
    pub veth_telephony_addr: String,
}

/// One `[[volte.line]]` entry — see `VolteConfig::line_overrides`.
/// The LTE analogue of [`VowifiLineOverride`]: there is no netns/veth/vpcd to
/// carry here, so the per-line fields are the modem's own PDN/P-CSCF settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolteLineOverride {
    /// Match a modem by its USB hardware serial (`modules::discovery`'s
    /// `usb_serial`) — preferred over `modem_port`, since a serial survives
    /// the device path changing across reboots/USB re-enumeration.
    pub modem_serial: Option<String>,
    /// Match (or pin) a modem by its AT serial device path directly — the
    /// escape hatch for a modem discovery can't identify by serial.
    pub modem_port: Option<String>,
    /// This line's PDP context id. Absent means the default (3).
    pub cid: Option<u8>,
    /// This line's APN. Absent means the default (`"ims"`).
    pub apn: Option<String>,
    /// This line's explicit P-CSCF. Absent means fall back to
    /// `[volte].pcscf_source_path`, then to on-modem discovery — which does
    /// not work on every carrier (see the feature's research notes).
    pub pcscf: Option<String>,
    /// Host data interface bound to this modem's IMS PDN. Empty/absent means
    /// auto-detect from the modem's USB device (see `volte::discovery`).
    pub iface: Option<String>,
    /// This line's own MSISDN, advertised in the P-Preferred-Identity.
    pub msisdn: Option<String>,
    /// specs/168-line-did: this line's DID. An inbound call is sent to the PBX
    /// with it as the Request-URI user (ahead of `[bridge].sip_destination`),
    /// and a dial-out whose caller ID is this DID is placed on this line. An
    /// optional leading `+`, then digits; matched ignoring the `+`.
    pub did: Option<String>,
    /// Overrides `VolteConfig::reg_rejected_cooldown_sec` for this line.
    pub reg_rejected_cooldown_sec: Option<u64>,
    /// Overrides `VolteConfig::call_waiting` for this line.
    pub call_waiting: Option<bool>,
    /// Overrides `VolteConfig::propagate_hold` for this line.
    pub propagate_hold: Option<bool>,
}

impl Default for VolteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            // Same default the [vowifi] section uses, so a captured address is
            // found without configuring anything.
            pcscf_source_path: "/tmp/pcscf-0".to_string(),
            max_lines: 8,
            line_overrides: Vec::new(),
            register_request_uri: "home-domain".to_string(),
            respond_on_client: true,
            sms_delivery_report: true,
            sms_report_pcscf_route: true,
            reg_rejected_cooldown_sec: DEFAULT_REG_REJECTED_COOLDOWN_SEC,
            sms_rp_ack_timeout_sec: DEFAULT_SMS_RP_ACK_TIMEOUT_SEC,
            call_waiting: false,
            propagate_hold: true,
            respect_caller_privacy: true,
            netns: "volte".to_string(),
            veth_carrier_iface: "veth-volte-ims".to_string(),
            veth_telephony_iface: "veth-volte-sip".to_string(),
            veth_carrier_addr: "10.98.0.1".to_string(),
            veth_telephony_addr: "10.98.0.2".to_string(),
        }
    }
}

/// A single parsed `[discovery] excluded_ports` entry
/// (specs/030-bad-port-isolation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortMatcher {
    /// An exact `/dev/ttyUSB*` device path, matched by exact equality. Easy to
    /// copy from logs, but `ttyUSB` numbering is not stable across replug.
    DevicePath(String),
    /// A USB-topology fragment (e.g. `5-1.2.1.2:1.1`), matched against a port's
    /// sysfs interface path by exact-equality OR a boundary-aligned leading
    /// prefix, so a coarser fragment (`5-1.2.1.2`) excludes every interface on
    /// that device. Stable across replug/reboot.
    TopologyPrefix(String),
}

impl PortMatcher {
    /// Parses one `excluded_ports` entry. An empty/whitespace entry is dropped
    /// (returns `None`); a `/dev/...` entry is an exact device path, anything
    /// else is treated as a topology fragment.
    pub fn parse(entry: &str) -> Option<Self> {
        let entry = entry.trim();
        if entry.is_empty() {
            None
        } else if entry.starts_with("/dev/") {
            Some(Self::DevicePath(entry.to_string()))
        } else {
            Some(Self::TopologyPrefix(entry.to_string()))
        }
    }

    /// Whether this matcher excludes a port with the given device path and USB
    /// interface (sysfs) path.
    pub fn matches(&self, device_path: &Path, iface_path: &Path) -> bool {
        match self {
            Self::DevicePath(p) => device_path.to_string_lossy() == p.as_str(),
            Self::TopologyPrefix(frag) => {
                let iface = iface_path.to_string_lossy();
                // Compare against the interface directory name (the last path
                // component), which is the topology fragment, e.g.
                // `5-1.2.1.2:1.1`.
                let name = iface.rsplit('/').next().unwrap_or(&iface);
                topology_prefix_matches(frag, name)
            }
        }
    }
}

/// `frag` matches `name` when it equals it, or is a leading prefix aligned to a
/// topology/interface boundary (`:`, `.`, or `-`) — never an unanchored
/// substring. So `5-1.2.1.2` matches `5-1.2.1.2:1.1`, but `1.2` matches
/// nothing.
fn topology_prefix_matches(frag: &str, name: &str) -> bool {
    if name == frag {
        return true;
    }
    match name.strip_prefix(frag) {
        Some(rest) => rest.starts_with(':') || rest.starts_with('.') || rest.starts_with('-'),
        None => false,
    }
}

/// Runtime view of `[discovery]` (specs/030-bad-port-isolation). Empty
/// `excluded` + the default timeout reproduces pre-feature discovery behavior.
#[derive(Clone, Debug)]
pub struct DiscoveryConfig {
    pub excluded: Vec<PortMatcher>,
    pub probe_timeout: Duration,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            excluded: Vec::new(),
            probe_timeout: Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
        }
    }
}

/// Default per-port probe abandon budget. 5s (not 3s): the SIM-status probe
/// bounds an open plus `AT+CPIN?` and `AT+CIMI`, each of which can block up to
/// the per-line port read timeout, so the worst healthy case approaches this —
/// too tight a budget would falsely abandon a slow-but-working modem
/// (specs/030-bad-port-isolation).
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 5000;

/// Floor for `[discovery].probe_timeout_ms`. A value below this (notably `0`)
/// would abandon every port immediately and, after three scans, quarantine
/// every modem for the process lifetime — bricking discovery with no
/// diagnosable cause. It must also stay above the internal ~800ms AT-open
/// timeout. `build` clamps up to this and warns rather than failing.
pub const MIN_PROBE_TIMEOUT_MS: u64 = 1000;

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub sip: SipConfig,
    pub bridge: BridgeSection,
    pub sms: SmsConfig,
    pub metrics: MetricsConfig,
    pub webui: WebuiConfig,
    pub modules: ModulesConfig,
    pub resilience: ResilienceConfig,
    pub control: ControlConfig,
    pub audio: AudioConfig,
    pub modem_audio: ModemAudioConfig,
    pub scheduled_restart: ScheduledRestartConfig,
    pub vowifi: VowifiConfig,
    pub volte: VolteConfig,
    pub logging: LoggingConfig,
    pub alerts: AlertsConfig,
    pub sip_server: SipServerConfig,
    pub outbound: OutboundConfig,
    pub cs: CsConfig,
    pub discovery: DiscoveryConfig,
}

pub fn load_config(path: &Path) -> BridgeResult<AppConfig> {
    load_config_with_snapshot(path).map(|loaded| loaded.config)
}

/// The config as loaded, plus what the management web UI needs to show it
/// (specs/122-management-webui).
#[derive(Clone, Debug)]
pub struct LoadedConfig {
    pub config: AppConfig,
    /// The parsed document taken **before** `env:NAME` resolution, so it still
    /// holds `env:NAME` literals rather than the secrets they point at
    /// (research R11). Never serialise `config` for display instead.
    pub snapshot: Value,
    pub source_path: std::path::PathBuf,
    pub loaded_at: jiff::Timestamp,
}

/// [`load_config`], keeping the pre-resolution document.
pub fn load_config_with_snapshot(path: &Path) -> BridgeResult<LoadedConfig> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| BridgeError::Config(format!("config file {}: {e}", path.display())))?;

    // `toml::from_str`, not `str::parse` — since toml 0.9 the `FromStr` impl
    // parses a bare *value*, so a document starting with `[sip]` is read as an
    // array and rejected with "unexpected content, expected nothing".
    let mut root: Value = toml::from_str(&contents).map_err(BridgeError::from)?;
    if !root.is_table() {
        return Err(BridgeError::Config("config root must be a table".into()));
    }

    // `env:VAR` indirection is resolved over the whole document before serde
    // sees it, so it applies uniformly to every string field rather than
    // needing a wrapper type on each — see `config::env`.
    let snapshot = root.clone();
    env::resolve_in_place(&mut root, "")?;

    // A typo'd key is an error, not a warning nobody reads. This walk runs
    // first purely for the message: serde's `deny_unknown_fields` enforces
    // the same rule a line below, but reports only the first offender and
    // names neither the section nor the file.
    let unknown = raw::collect_unknown_keys(&root);
    if !unknown.is_empty() {
        return Err(BridgeError::Config(format!(
            "unknown config {} in {}: {}. Check for a typo, or a setting that \
             was renamed or removed — see docs/configuration.md. Nothing is \
             applied from an unrecognised line.",
            if unknown.len() == 1 { "key" } else { "keys" },
            path.display(),
            unknown.join(", "),
        )));
    }

    let raw: raw::RawConfig = root
        .try_into()
        .map_err(|e: toml::de::Error| BridgeError::Config(e.to_string()))?;

    Ok(LoadedConfig {
        config: build::build(raw)?,
        snapshot,
        source_path: path.to_path_buf(),
        loaded_at: jiff::Timestamp::now(),
    })
}

/// Best-effort read of `[logging].level`, used to pick the tracing filter
/// before `load_config` runs. Falls back to `"info"` for a missing file,
/// missing section/key, or any parse error — the full `load_config` call
/// (which may legitimately fail, e.g. an unset secret env var) still runs
/// afterwards and reports a real error for an invalid `level` value.
pub fn read_log_level(path: &Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| toml::from_str::<Value>(&contents).ok())
        .and_then(|root| {
            root.as_table()?
                .get("logging")?
                .as_table()?
                .get("level")?
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_else(|| LoggingConfig::default().level)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_keeps_the_literal_env_reference() {
        std::env::set_var("SNAPSHOT_TEST_PASSWORD", "sentinel-resolved-value");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[sip]\nserver = \"127.0.0.1\"\nusername = \"u\"\npassword = \"p\"\n\
             [webui]\nenabled = true\npassword = \"env:SNAPSHOT_TEST_PASSWORD\"\n",
        )
        .unwrap();
        let loaded = load_config_with_snapshot(&path).unwrap();
        assert_eq!(
            loaded.config.webui.password.expose_secret(),
            "sentinel-resolved-value"
        );
        assert_eq!(
            loaded.snapshot["webui"]["password"].as_str(),
            Some("env:SNAPSHOT_TEST_PASSWORD")
        );
        assert_eq!(loaded.source_path, path);
    }

    /// Parses a config fragment through the real pipeline (env resolution ->
    /// serde -> validation), panicking on failure. The whole-document path,
    /// not a per-section one: the old helper called each `parse_*` function
    /// directly, which meant these tests never exercised unknown-key
    /// rejection or cross-section seeding.
    fn parse(toml: &str) -> AppConfig {
        try_parse(toml).expect("fixture must parse")
    }

    fn try_parse(toml: &str) -> BridgeResult<AppConfig> {
        let mut root: Value = toml::from_str(toml).unwrap();
        env::resolve_in_place(&mut root, "")?;
        let unknown = raw::collect_unknown_keys(&root);
        if !unknown.is_empty() {
            return Err(BridgeError::Config(format!(
                "unknown config keys: {}",
                unknown.join(", ")
            )));
        }
        let raw: raw::RawConfig = root
            .try_into()
            .map_err(|e: toml::de::Error| BridgeError::Config(e.to_string()))?;
        build::build(raw)
    }

    #[test]
    fn outbound_disabled_by_default() {
        let c = parse(MINIMAL_TOML);
        assert!(!c.outbound.enabled, "must be opt-in (FR-001)");
    }

    #[test]
    fn sip_server_dial_mode_defaults_to_proxy_and_accepts_redirect() {
        let c = parse(MINIMAL_TOML);
        assert_eq!(c.outbound.sip_server_dial_mode, SipServerDialMode::Proxy);
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[outbound]\nsip_server_dial_mode = \"redirect\"\n"
        ));
        assert_eq!(c.outbound.sip_server_dial_mode, SipServerDialMode::Redirect);
    }

    #[test]
    fn an_unknown_sip_server_dial_mode_is_rejected() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[outbound]\nsip_server_dial_mode = \"bridge\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("sip_server_dial_mode"), "got: {err}");
    }

    #[test]
    fn outbound_can_be_enabled() {
        let c = parse(&format!("{MINIMAL_TOML}\n[outbound]\nenabled = true\n"));
        assert!(c.outbound.enabled);
    }

    /// On by default, unlike the carrier-quirk switches around it: TS 24.341
    /// §5.3.2.3 asks for the report, so a deployment has to opt *out*.
    #[test]
    fn sms_delivery_report_is_on_unless_switched_off() {
        assert!(parse(MINIMAL_TOML).vowifi.sms_delivery_report);
        let off = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsms_delivery_report = false\n"
        ));
        assert!(!off.vowifi.sms_delivery_report);
    }

    /// On by default (TS 24.341 Annex B.6); off restores Service-Route-only.
    #[test]
    fn sms_report_pcscf_route_is_on_unless_switched_off() {
        assert!(parse(MINIMAL_TOML).vowifi.sms_report_pcscf_route);
        let off = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsms_report_pcscf_route = false\n"
        ));
        assert!(!off.vowifi.sms_report_pcscf_route);
    }

    /// `[volte]` inherits `[vowifi]`'s value unless it sets its own.
    #[test]
    fn volte_sms_report_pcscf_route_inherits_and_overrides() {
        assert!(parse(MINIMAL_TOML).volte.sms_report_pcscf_route);
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsms_report_pcscf_route = false\n"
        ));
        assert!(!cfg.volte.sms_report_pcscf_route);
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsms_report_pcscf_route = false\n[volte]\nsms_report_pcscf_route = true\n"
        ));
        assert!(!cfg.vowifi.sms_report_pcscf_route);
        assert!(cfg.volte.sms_report_pcscf_route);
        let off = parse(&format!(
            "{MINIMAL_TOML}\n[volte]\nsms_report_pcscf_route = false\n"
        ));
        assert!(!off.volte.sms_report_pcscf_route);
        assert!(off.vowifi.sms_report_pcscf_route);
    }

    /// On by default: RFC 3325 §9.1's withholding obligation is the
    /// conservative default for a signal this bridge only just learned to
    /// forward at all.
    #[test]
    fn respect_caller_privacy_is_on_unless_switched_off() {
        assert!(parse(MINIMAL_TOML).vowifi.respect_caller_privacy);
        let off = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nrespect_caller_privacy = false\n"
        ));
        assert!(!off.vowifi.respect_caller_privacy);
    }

    // --- specs/034-alert-identity: instance name + per-line phone number ---

    #[test]
    fn alerts_instance_name_parses_and_defaults_to_none() {
        let set = parse(&format!(
            "{MINIMAL_TOML}\n[alerts]\ninstance_name = \"bridge-01\"\n"
        ));
        assert_eq!(set.alerts.instance_name.as_deref(), Some("bridge-01"));
        assert_eq!(parse(MINIMAL_TOML).alerts.instance_name, None);
    }

    #[test]
    fn vowifi_line_msisdn_parses() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[[vowifi.line]]\nmodem_serial = \"abc123def456\"\nmsisdn = \"+919000000001\"\n"
        ));
        assert_eq!(
            c.vowifi.line_overrides[0].msisdn.as_deref(),
            Some("+919000000001")
        );
    }

    /// specs/168-line-did: `did` on both kinds of IMS line, with or without a
    /// leading `+`; anything else is refused at load, naming the key.
    #[test]
    fn a_line_did_parses_and_must_be_digits() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[[vowifi.line]]\nmodem_serial = \"abc123def456\"\ndid = \"+919000000001\"\n\
             [[volte.line]]\nmodem_serial = \"def456abc123\"\ndid = \"919000000002\"\n"
        ));
        assert_eq!(
            c.vowifi.line_overrides[0].did.as_deref(),
            Some("+919000000001")
        );
        assert_eq!(
            c.volte.line_overrides[0].did.as_deref(),
            Some("919000000002")
        );

        for (section, did) in [
            ("vowifi", "line1"),
            ("vowifi", "+"),
            ("volte", ""),
            ("volte", "91900*0001"),
        ] {
            let err = try_parse(&format!(
                "{MINIMAL_TOML}\n[[{section}.line]]\nmodem_serial = \"abc123def456\"\ndid = \"{did}\"\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(&format!("{section}.line.did")),
                "{did:?}: {err}"
            );
        }
    }

    #[test]
    fn line_phone_map_keys_configured_lines_by_derived_card_id() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[[vowifi.line]]\nmodem_serial = \"abc123def456\"\nmsisdn = \"+919000000001\"\n"
        ));
        let card_id = crate::modules::discovery::derive_module_id("abc123def456");
        assert_eq!(
            crate::alerts::line_phone_map(&c)
                .get(&card_id)
                .map(String::as_str),
            Some("+919000000001"),
        );
        // A deployment with no configured msisdn yields an empty map.
        assert!(crate::alerts::line_phone_map(&parse(MINIMAL_TOML)).is_empty());
    }

    #[test]
    fn line_phone_map_drops_colliding_derived_card_ids() {
        // Two distinct serials sharing their last six alphanumerics collapse to
        // one derived card id. Showing either card the other's number is worse
        // than `unknown`, so both are dropped (specs/034-alert-identity review).
        let c = parse(&format!(
            "{MINIMAL_TOML}\n\
             [[vowifi.line]]\nmodem_serial = \"aaa111ABCDEF\"\nmsisdn = \"+919000000001\"\n\
             [[vowifi.line]]\nmodem_serial = \"bbb222ABCDEF\"\nmsisdn = \"+919000000002\"\n"
        ));
        let colliding = crate::modules::discovery::derive_module_id("aaa111ABCDEF");
        assert_eq!(
            crate::modules::discovery::derive_module_id("bbb222ABCDEF"),
            colliding,
            "fixture sanity: both serials must derive the same card id"
        );
        assert!(
            !crate::alerts::line_phone_map(&c).contains_key(&colliding),
            "a colliding card id must be dropped, not attributed to one card"
        );
    }

    // --- specs/030-bad-port-isolation: [discovery] parsing + PortMatcher ---

    #[test]
    fn discovery_defaults_when_section_absent() {
        let c = parse(MINIMAL_TOML);
        assert!(
            c.discovery.excluded.is_empty(),
            "nothing excluded by default (FR-008)"
        );
        assert_eq!(
            c.discovery.probe_timeout,
            Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS)
        );
    }

    #[test]
    fn discovery_clamps_a_too_low_probe_timeout() {
        // 0 (or any sub-floor value) would abandon every port and quarantine
        // all modems — clamp up instead of bricking discovery (finding 4).
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[discovery]\nprobe_timeout_ms = 0\n"
        ));
        assert_eq!(
            c.discovery.probe_timeout,
            Duration::from_millis(MIN_PROBE_TIMEOUT_MS)
        );
    }

    #[test]
    fn discovery_keeps_a_probe_timeout_at_or_above_the_floor() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[discovery]\nprobe_timeout_ms = 8000\n"
        ));
        assert_eq!(c.discovery.probe_timeout, Duration::from_millis(8000));
    }

    #[test]
    fn discovery_parses_excluded_ports_and_timeout() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[discovery]\n\
             excluded_ports = [\"5-1.2.1.2:1.1\", \"/dev/ttyUSB9\"]\n\
             probe_timeout_ms = 4500\n"
        ));
        assert_eq!(c.discovery.excluded.len(), 2);
        assert_eq!(c.discovery.probe_timeout, Duration::from_millis(4500));
    }

    #[test]
    fn discovery_drops_blank_excluded_entries() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[discovery]\nexcluded_ports = [\"\", \"  \", \"/dev/ttyUSB1\"]\n"
        ));
        assert_eq!(c.discovery.excluded.len(), 1, "blank entries are dropped");
    }

    #[test]
    fn port_matcher_parse_classifies_entries() {
        assert_eq!(
            PortMatcher::parse("/dev/ttyUSB1"),
            Some(PortMatcher::DevicePath("/dev/ttyUSB1".to_string()))
        );
        assert_eq!(
            PortMatcher::parse("5-1.2.1.2:1.1"),
            Some(PortMatcher::TopologyPrefix("5-1.2.1.2:1.1".to_string()))
        );
        assert_eq!(PortMatcher::parse("   "), None);
        assert_eq!(PortMatcher::parse(""), None);
    }

    #[test]
    fn port_matcher_device_path_is_exact() {
        let m = PortMatcher::parse("/dev/ttyUSB1").unwrap();
        let iface = Path::new("/sys/bus/usb/devices/5-1.2.1.2:1.1");
        assert!(m.matches(Path::new("/dev/ttyUSB1"), iface));
        assert!(!m.matches(Path::new("/dev/ttyUSB10"), iface));
    }

    #[test]
    fn port_matcher_topology_exact_and_whole_device_prefix() {
        let dev = Path::new("/dev/ttyUSB1");
        let iface = Path::new("/sys/bus/usb/devices/5-1.2.1.2:1.1");
        assert!(
            PortMatcher::parse("5-1.2.1.2:1.1")
                .unwrap()
                .matches(dev, iface),
            "exact interface fragment matches"
        );
        assert!(
            PortMatcher::parse("5-1.2.1.2").unwrap().matches(dev, iface),
            "whole-device prefix matches every interface under it"
        );
    }

    #[test]
    fn port_matcher_topology_rejects_unanchored_substring() {
        let dev = Path::new("/dev/ttyUSB1");
        let iface = Path::new("/sys/bus/usb/devices/5-1.2.1.2:1.1");
        assert!(
            !PortMatcher::parse("1.2").unwrap().matches(dev, iface),
            "a mid-token substring must not match"
        );
        assert!(
            !PortMatcher::parse("1.2.1.2:1.1")
                .unwrap()
                .matches(dev, iface),
            "a fragment must be anchored at the start of the interface name"
        );
    }

    #[test]
    fn volte_section_defaults_when_absent() {
        let c = parse(MINIMAL_TOML);

        assert!(!c.volte.enabled, "must be opt-in");
        // Names VoWiFi line 0's file specifically. The VoWiFi path writes
        // `<base>-<index>`, so the pre-per-line `/tmp/pcscf` would never
        // exist and this handoff would silently fall through to on-modem
        // discovery, which does not work on this carrier.
        assert_eq!(c.volte.pcscf_source_path, "/tmp/pcscf-0");
        assert_eq!(c.volte.netns, "volte");
        assert_eq!(c.volte.veth_carrier_iface, "veth-volte-ims");
        assert_eq!(c.volte.veth_telephony_iface, "veth-volte-sip");
        assert_eq!(c.volte.veth_carrier_addr, "10.98.0.1");
        assert_eq!(c.volte.veth_telephony_addr, "10.98.0.2");
    }

    /// specs/020-volte-line-netns FR-004a: VoLTE's and VoWiFi's per-line
    /// namespace/veth identifiers must never collide by default — both
    /// subsystems can run in the same container (docker-compose.yml).
    #[test]
    fn volte_and_vowifi_default_netns_and_veth_identifiers_never_collide() {
        let c = parse(MINIMAL_TOML);

        assert_ne!(c.volte.netns, c.vowifi.netns);
        assert_ne!(c.volte.veth_carrier_iface, c.vowifi.veth_ims_iface);
        assert_ne!(c.volte.veth_telephony_iface, c.vowifi.veth_sip_iface);
        assert_ne!(c.volte.veth_carrier_addr, c.vowifi.veth_local_addr);
        assert_ne!(c.volte.veth_telephony_addr, c.vowifi.veth_peer_addr);
    }

    #[test]
    fn volte_netns_and_veth_fields_are_not_settable_via_toml() {
        // Pure per-line infrastructure — always internally derived from a
        // line's index, no config knob at either the top level or per-line,
        // same as [vowifi]'s equivalent fields (specs config reorg).
        let src = format!(
            "{MINIMAL_TOML}\n[volte]\nnetns = \"volte-custom\"\n\
             veth_carrier_iface = \"veth-c\"\nveth_telephony_iface = \"veth-t\"\n\
             veth_carrier_addr = \"10.5.0.1\"\nveth_telephony_addr = \"10.5.0.2\"\n"
        );
        // Setting one is now refused outright rather than ignored. That
        // matters more here than elsewhere: a hand-set netns or veth address
        // would be silently overwritten per line, or would collide with
        // another line's, and the operator would have no way to tell.
        let err = try_parse(&src).unwrap_err().to_string();
        for key in [
            "volte.netns",
            "volte.veth_carrier_iface",
            "volte.veth_telephony_iface",
            "volte.veth_carrier_addr",
            "volte.veth_telephony_addr",
        ] {
            assert!(err.contains(key), "{key} missing from: {err}");
        }
    }

    #[test]
    fn volte_top_level_line_fields_are_no_longer_settable() {
        // modem_port/iface/cid/apn/pcscf/pcscf_port moved to [[volte.line]]
        // only (specs config reorg) — a stray top-level key is an
        // unknown-key warning, not a config value.
        let src = format!(
            "{MINIMAL_TOML}\n[volte]\nenabled = true\niface = \"wwan0\"\ncid = 4\n\
             pcscf = \"2400:5200:a100:819::6\"\n"
        );

        let err = try_parse(&src).unwrap_err().to_string();
        for key in ["volte.iface", "volte.cid", "volte.pcscf"] {
            assert!(err.contains(key), "{key} missing from: {err}");
        }
    }

    #[test]
    fn volte_max_lines_defaults_to_eight() {
        let c = parse(MINIMAL_TOML);
        assert_eq!(c.volte.max_lines, 8);
        assert!(c.volte.line_overrides.is_empty());
    }

    #[test]
    fn volte_max_lines_custom_value_parses() {
        let src = format!("{MINIMAL_TOML}\n[volte]\nmax_lines = 4\n");
        let c = parse(&src);
        assert_eq!(c.volte.max_lines, 4);
    }

    #[test]
    fn volte_max_lines_rejects_zero() {
        let src = format!("{MINIMAL_TOML}\n[volte]\nmax_lines = 0\n");
        assert!(try_parse(&src).map(|c| c.volte).is_err());
    }

    #[test]
    fn volte_line_overrides_absent_is_empty() {
        let c = parse(MINIMAL_TOML);
        assert!(c.volte.line_overrides.is_empty());
    }

    #[test]
    fn volte_line_overrides_multiple_entries_parse_in_order() {
        let src = format!(
            "{MINIMAL_TOML}\n[volte]\nenabled = true\n\
             [[volte.line]]\nmodem_port = \"/dev/ttyUSB2\"\ncid = 4\n\
             [[volte.line]]\nmodem_serial = \"abc123\"\niface = \"wwan1\"\n\
             pcscf = \"2400:5200:a100:819::6\"\nmsisdn = \"919000000001\"\n"
        );
        let c = parse(&src);
        assert_eq!(c.volte.line_overrides.len(), 2);
        let l0 = &c.volte.line_overrides[0];
        assert_eq!(l0.modem_port.as_deref(), Some("/dev/ttyUSB2"));
        assert_eq!(l0.cid, Some(4));
        let l1 = &c.volte.line_overrides[1];
        assert_eq!(l1.modem_serial.as_deref(), Some("abc123"));
        assert_eq!(l1.iface.as_deref(), Some("wwan1"));
        assert_eq!(l1.pcscf.as_deref(), Some("2400:5200:a100:819::6"));
        assert_eq!(l1.msisdn.as_deref(), Some("919000000001"));
    }

    #[test]
    fn volte_line_rejects_a_malformed_pcscf() {
        let src = format!("{MINIMAL_TOML}\n[volte]\n[[volte.line]]\npcscf = \"not-an-address\"\n");
        let err = try_parse(&src).map(|c| c.volte).unwrap_err();
        assert!(err.to_string().contains("not a valid IP address"));
    }

    #[test]
    fn volte_line_rejects_a_zero_context_id() {
        let src = format!("{MINIMAL_TOML}\n[volte]\n[[volte.line]]\ncid = 0\n");
        assert!(try_parse(&src).map(|c| c.volte).is_err());
    }

    const MINIMAL_TOML: &str = r#"
[sip]
server = "sip.example.com"
username = "user"
password = "pass"
"#;

    #[test]
    fn resilience_defaults_when_section_absent() {
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.resilience.initial_backoff_sec, 5);
        assert_eq!(cfg.resilience.max_backoff_sec, 120);
        assert_eq!(cfg.resilience.max_retries, 10);
        assert_eq!(cfg.resilience.network_loss_timeout_sec, 60);
        assert_eq!(cfg.resilience.network_poll_interval_sec, 30);
    }

    #[test]
    fn resilience_overrides_applied() {
        let src = format!(
            "{}\n[resilience]\ninitial_backoff_sec = 10\nmax_retries = 3\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.resilience.initial_backoff_sec, 10);
        assert_eq!(cfg.resilience.max_retries, 3);
        assert_eq!(cfg.resilience.max_backoff_sec, 120); // default preserved
    }

    #[test]
    fn control_default_socket_path() {
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.control.socket_path, "/tmp/gsm-sip-bridge.sock");
    }

    #[test]
    fn control_custom_socket_path() {
        let src = format!(
            "{}\n[control]\nsocket_path = \"/run/gsm/ctrl.sock\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.control.socket_path, "/run/gsm/ctrl.sock");
    }

    #[test]
    fn audio_defaults_to_lan_when_section_absent() {
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.audio.profile, AudioProfile::Lan);
        assert_eq!(cfg.audio.settings.ring_capacity, 4);
        assert_eq!(cfg.audio.settings.jb_init_ms, 20);
        assert_eq!(cfg.audio.settings.jb_min_pre, 1);
        assert_eq!(cfg.audio.settings.jb_max_ms, 40);
        assert!(cfg.audio.vad, "VAD must default to enabled");
    }

    #[test]
    fn audio_vad_can_be_disabled() {
        let src = format!("{}\n[audio]\nvad = false\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert!(!cfg.audio.vad);
    }

    #[test]
    fn audio_vad_defaults_true_when_key_absent() {
        let src = format!("{}\n[audio]\nprofile = \"lan\"\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert!(cfg.audio.vad);
    }

    #[test]
    fn audio_lan_profile_explicit() {
        let src = format!("{}\n[audio]\nprofile = \"lan\"\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert_eq!(cfg.audio.profile, AudioProfile::Lan);
        assert_eq!(cfg.audio.settings.ring_capacity, 4);
    }

    #[test]
    fn audio_wan_profile() {
        let src = format!("{}\n[audio]\nprofile = \"wan\"\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert_eq!(cfg.audio.profile, AudioProfile::Wan);
        assert_eq!(cfg.audio.settings.ring_capacity, 16);
        assert_eq!(cfg.audio.settings.jb_init_ms, 60);
        assert_eq!(cfg.audio.settings.jb_min_pre, 2);
        assert_eq!(cfg.audio.settings.jb_max_ms, 200);
    }

    #[test]
    fn scheduled_restart_defaults_when_section_absent() {
        let cfg = parse(MINIMAL_TOML);
        assert!(cfg.scheduled_restart.enabled);
        assert_eq!(cfg.scheduled_restart.cron, "0 1 * * *");
        assert_eq!(cfg.scheduled_restart.start_jitter_seconds, 600);
        assert_eq!(cfg.scheduled_restart.inter_card_gap_seconds, 30);
        assert_eq!(cfg.scheduled_restart.inter_card_gap_jitter_seconds, 15);
        assert_eq!(cfg.scheduled_restart.restart_mode, "full");
    }

    #[test]
    fn scheduled_restart_radio_mode_applied() {
        let src = format!(
            "{}\n[scheduled_restart]\nrestart_mode = \"radio\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.scheduled_restart.restart_mode, "radio");
        assert!(cfg.scheduled_restart.enabled);
    }

    #[test]
    fn scheduled_restart_invalid_restart_mode_disables_feature() {
        let src = format!(
            "{}\n[scheduled_restart]\nrestart_mode = \"nuke-from-orbit\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert!(
            !cfg.scheduled_restart.enabled,
            "invalid restart_mode must disable the feature, same as an invalid cron"
        );
    }

    #[test]
    fn scheduled_restart_disabled_via_flag() {
        let src = format!("{}\n[scheduled_restart]\nenabled = false\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert!(!cfg.scheduled_restart.enabled);
    }

    #[test]
    fn scheduled_restart_custom_cron_applied() {
        let src = format!(
            "{}\n[scheduled_restart]\ncron = \"30 2 * * 1-5\"\nstart_jitter_seconds = 0\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.scheduled_restart.cron, "30 2 * * 1-5");
        assert_eq!(cfg.scheduled_restart.start_jitter_seconds, 0);
        assert!(cfg.scheduled_restart.enabled);
    }

    #[test]
    fn scheduled_restart_invalid_cron_disables_feature() {
        let src = format!(
            "{}\n[scheduled_restart]\ncron = \"0 25 * * *\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert!(
            !cfg.scheduled_restart.enabled,
            "invalid cron must disable the feature"
        );
    }

    #[test]
    fn scheduled_restart_jitter_greater_than_gap_disables() {
        let src = format!(
            "{}\n[scheduled_restart]\ninter_card_gap_seconds = 10\ninter_card_gap_jitter_seconds = 20\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert!(!cfg.scheduled_restart.enabled);
    }

    #[test]
    fn scheduled_restart_jitter_out_of_range_disables() {
        let src = format!(
            "{}\n[scheduled_restart]\nstart_jitter_seconds = 999999\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert!(!cfg.scheduled_restart.enabled);
    }

    #[test]
    fn scheduled_restart_empty_cron_disables() {
        let src = format!("{}\n[scheduled_restart]\ncron = \"\"\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert!(!cfg.scheduled_restart.enabled);
    }

    #[test]
    fn audio_unknown_profile_returns_error() {
        let src = format!("{}\n[audio]\nprofile = \"fiber\"\n", MINIMAL_TOML);
        let result = try_parse(&src).map(|c| c.audio);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("audio.profile must be"));
    }

    #[test]
    fn audio_rtp_reorder_wait_defaults_and_accepts_zero_or_a_custom_wait() {
        assert_eq!(parse(MINIMAL_TOML).audio.rtp_reorder_wait_ms, 40);
        assert_eq!(AudioConfig::default().rtp_reorder_wait_ms, 40);
        for wait_ms in [0, 125] {
            let cfg = parse(&format!(
                "{MINIMAL_TOML}\n[audio]\nrtp_reorder_wait_ms = {wait_ms}\n"
            ));
            assert_eq!(cfg.audio.rtp_reorder_wait_ms, wait_ms);
        }
    }

    #[test]
    fn audio_rtp_reorder_wait_rejects_invalid_values_and_other_sections() {
        for value in ["-1", "1.5", "\"40\""] {
            let err = try_parse(&format!(
                "{MINIMAL_TOML}\n[audio]\nrtp_reorder_wait_ms = {value}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("rtp_reorder_wait_ms"), "{err}");
        }
        for section in ["[vowifi]", "[volte]", "[[vowifi.line]]"] {
            let err = try_parse(&format!(
                "{MINIMAL_TOML}\n{section}\nrtp_reorder_wait_ms = 40\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("rtp_reorder_wait_ms"), "{err}");
        }
    }

    #[test]
    fn audio_rtp_reorder_wait_does_not_depend_on_latency_profile() {
        for profile in ["lan", "wan"] {
            let src = format!("{MINIMAL_TOML}\n[audio]\nprofile = \"{profile}\"\n");
            assert_eq!(parse(&src).audio.rtp_reorder_wait_ms, 40);
            let custom = format!("{src}rtp_reorder_wait_ms = 125\n");
            assert_eq!(parse(&custom).audio.rtp_reorder_wait_ms, 125);
        }
    }

    #[test]
    fn audio_snd_latency_defaults_when_omitted() {
        let src = format!("{}\n[audio]\nprofile = \"lan\"\n", MINIMAL_TOML);
        let audio = try_parse(&src).map(|c| c.audio).unwrap();
        assert_eq!(audio.snd_rec_latency_ms, DEFAULT_SND_REC_LATENCY_MS);
        assert_eq!(audio.snd_play_latency_ms, DEFAULT_SND_PLAY_LATENCY_MS);
    }

    #[test]
    fn audio_snd_latency_custom_values_parsed() {
        let src = format!(
            "{}\n[audio]\nsnd_rec_latency_ms = 300\nsnd_play_latency_ms = 250\n",
            MINIMAL_TOML
        );
        let audio = try_parse(&src).map(|c| c.audio).unwrap();
        assert_eq!(audio.snd_rec_latency_ms, 300);
        assert_eq!(audio.snd_play_latency_ms, 250);
    }

    #[test]
    fn audio_snd_latency_out_of_range_returns_error() {
        let src = format!("{}\n[audio]\nsnd_rec_latency_ms = 5\n", MINIMAL_TOML);
        let result = try_parse(&src).map(|c| c.audio);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("audio.snd_rec_latency_ms must be 20–2000"));
    }

    #[test]
    fn modem_audio_rt_audio_prio_defaults_off() {
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.modem_audio.rt_audio_prio, 0);
    }

    #[test]
    fn modem_audio_rt_audio_prio_valid_value_parsed() {
        let src = format!("{}\n[modem_audio]\nrt_audio_prio = 20\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert_eq!(cfg.modem_audio.rt_audio_prio, 20);
    }

    #[test]
    fn modem_audio_rt_audio_prio_out_of_range_returns_error() {
        let src = format!("{}\n[modem_audio]\nrt_audio_prio = 150\n", MINIMAL_TOML);
        let result = try_parse(&src).map(|c| c.modem_audio);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("modem_audio.rt_audio_prio must be 0 (off) or 1–99"));
    }

    #[test]
    fn logging_defaults_to_info_when_section_absent() {
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.logging.level, "info");
    }

    #[test]
    fn logging_level_override_applied() {
        let src = format!("{}\n[logging]\nlevel = \"debug\"\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert_eq!(cfg.logging.level, "debug");
    }

    #[test]
    fn logging_level_is_case_insensitive() {
        let src = format!("{}\n[logging]\nlevel = \"WARN\"\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert_eq!(cfg.logging.level, "warn");
    }

    #[test]
    fn logging_level_rejects_unknown_value() {
        let src = format!("{}\n[logging]\nlevel = \"verbose\"\n", MINIMAL_TOML);
        let result = try_parse(&src).map(|c| c.logging);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("logging.level must be one of"));
    }

    #[test]
    fn read_log_level_defaults_to_info_for_missing_file() {
        let level = read_log_level(Path::new("/nonexistent/config.toml"));
        assert_eq!(level, "info");
    }

    #[test]
    fn read_log_level_reads_configured_value() {
        let dir = std::env::temp_dir().join(format!("gsm-sip-bridge-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!("{}\n[logging]\nlevel = \"trace\"\n", MINIMAL_TOML),
        )
        .unwrap();
        assert_eq!(read_log_level(&path), "trace");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn vowifi_disabled_by_default_when_section_absent() {
        let cfg = parse(MINIMAL_TOML);
        assert!(!cfg.vowifi.enabled);
        assert_eq!(cfg.vowifi.modem_port, "");
        assert!(cfg.vowifi.use_tcp);
        assert!(cfg.vowifi.sec_agree);
        assert_eq!(cfg.vowifi.control_port, 7050);
    }

    #[test]
    fn vowifi_enabled_without_line_means_auto_derive() {
        let src = format!("{}\n[vowifi]\nenabled = true\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert!(cfg.vowifi.enabled);
        assert!(cfg.vowifi.mcc.is_empty());
        assert!(cfg.vowifi.mnc.is_empty());
        assert!(cfg.vowifi.epdg_fqdn.is_empty());
    }

    #[test]
    fn vowifi_top_level_mcc_mnc_are_no_longer_settable() {
        // mcc/mnc are per-line identity, settable only on a
        // `[[vowifi.line]]` entry. They used to be tolerated (and silently
        // ignored) at the top level; a key that looks like it works but does
        // nothing is worse than one that is refused, so this now fails.
        let src = format!(
            "{}\n[vowifi]\nenabled = true\nmcc = \"404\"\nmnc = \"094\"\n",
            MINIMAL_TOML
        );
        let err = try_parse(&src).unwrap_err().to_string();
        assert!(err.contains("vowifi.mcc"), "{err}");
        assert!(err.contains("vowifi.mnc"), "{err}");
    }

    #[test]
    fn vowifi_epdg_fqdn_override_respected() {
        let src = format!(
            "{}\n[vowifi]\nenabled = true\nepdg_fqdn = \"epdg.example.org\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.epdg_fqdn, "epdg.example.org");
    }

    #[test]
    fn vowifi_veth_and_infra_fields_are_not_settable_via_toml() {
        // Pure per-line infrastructure — always internally derived from a
        // line's index, no config knob at either the top level or per-line.
        let src = format!(
            "{}\n[vowifi]\nveth_local_addr = \"10.1.1.1\"\nveth_peer_addr = \"10.1.1.2\"\ncontrol_port = 9999\n",
            MINIMAL_TOML
        );
        // veth addresses are derived per line and are now refused outright
        // rather than silently ignored. `control_port` is the one genuinely
        // global field of the three, so it remains settable.
        let err = try_parse(&src).unwrap_err().to_string();
        assert!(err.contains("vowifi.veth_local_addr"), "{err}");
        assert!(err.contains("vowifi.veth_peer_addr"), "{err}");
        assert!(
            !err.contains("vowifi.control_port"),
            "control_port is a real key: {err}"
        );

        let cfg = parse(&format!("{MINIMAL_TOML}\n[vowifi]\ncontrol_port = 9999\n"));
        assert_eq!(cfg.vowifi.control_port, 9999);
        assert_eq!(cfg.vowifi.veth_local_addr, "10.99.0.1");
    }

    #[test]
    fn vowifi_vpcd_port_base_is_settable() {
        // Unlike the other per-line infra fields, vpcd_port is a genuine
        // global TOML key — the base of pcscd's shared reader range, which
        // operators sometimes must move to avoid an ephemeral-port collision.
        let src = format!("{}\n[vowifi]\nvpcd_port = 20000\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.vpcd_port, 20000);
    }

    #[test]
    fn vowifi_pcscd_defaults_to_auto_and_accepts_each_mode() {
        assert_eq!(parse(MINIMAL_TOML).vowifi.pcscd, PcscdMode::Auto);
        for (spelling, mode) in [
            ("auto", PcscdMode::Auto),
            ("managed", PcscdMode::Managed),
            ("external", PcscdMode::External),
        ] {
            let cfg = parse(&format!(
                "{MINIMAL_TOML}\n[vowifi]\npcscd = \"{spelling}\"\n"
            ));
            assert_eq!(cfg.vowifi.pcscd, mode);
            assert_eq!(mode.to_string(), spelling);
        }
    }

    #[test]
    fn vowifi_pcscd_rejects_other_spellings_listing_the_accepted_ones() {
        let err = try_parse(&format!("{MINIMAL_TOML}\n[vowifi]\npcscd = \"host\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("vowifi.pcscd"), "{err}");
        assert!(err.contains("\"managed\""), "{err}");
    }

    #[test]
    fn vowifi_pcscd_external_is_accepted_for_any_strongswan_line_table() {
        let pcsc_line =
            "[[vowifi.line]]\npcsc_reader = true\nimsi_override = \"404940123456789\"\n";
        let ok = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nenabled = true\npcscd = \"external\"\n{pcsc_line}"
        ));
        assert_eq!(ok.vowifi.pcscd, PcscdMode::External);

        // Discovered modems and modem-backed lines are served through the
        // vpcd reader the host's pcscd loads from the same reader config.
        let no_lines = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nenabled = true\npcscd = \"external\"\n"
        ));
        assert_eq!(no_lines.vowifi.pcscd, PcscdMode::External);
        let modem_line = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nenabled = true\npcscd = \"external\"\n{pcsc_line}\
             [[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\n"
        ));
        assert_eq!(modem_line.vowifi.pcscd, PcscdMode::External);

        let swu = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nenabled = true\ntunnel_engine = \"swu\"\npcscd = \"external\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(swu.contains("strongswan"), "{swu}");

        // VoWiFi off: nothing will start, so nothing to object to.
        parse(&format!("{MINIMAL_TOML}\n[vowifi]\npcscd = \"external\"\n"));
    }

    #[test]
    fn vowifi_tunnel_engine_defaults_to_strongswan() {
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.vowifi.tunnel_engine, "strongswan");
        assert_eq!(cfg.vowifi.strongswan_tun_iface, "tun23");
        assert_eq!(cfg.vowifi.strongswan_if_id, 23);
        assert_eq!(cfg.vowifi.netns, "ims");
        assert_eq!(cfg.vowifi.apn, "ims");
        assert_eq!(cfg.vowifi.keepalive_interval_sec, 30);
        assert_eq!(cfg.vowifi.vpcd_host, "127.0.0.1");
        assert_eq!(cfg.vowifi.vpcd_port, 15963);
        assert_eq!(cfg.vowifi.epdg_ip, None);
        assert_eq!(cfg.vowifi.src_addr, None);
        assert_eq!(cfg.vowifi.imsi_override, None);
        assert_eq!(cfg.vowifi.imei_override, None);
    }

    #[test]
    fn vowifi_idle_keepalive_is_off_by_default() {
        // #120: the supervisor already probes the P-CSCF; the extra traffic
        // suppresses strongSwan's own DPD/NAT-T keepalives.
        let cfg = parse(&format!("{MINIMAL_TOML}\n[vowifi]\n"));
        assert!(!cfg.vowifi.idle_keepalive);
    }

    #[test]
    fn vowifi_idle_keepalive_can_be_turned_on() {
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nidle_keepalive = true\n"
        ));
        assert!(cfg.vowifi.idle_keepalive);
    }

    #[test]
    fn vowifi_idle_keepalive_rejects_a_non_boolean() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nidle_keepalive = \"yes\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("idle_keepalive"), "{err}");
    }

    #[test]
    fn vowifi_supervisor_pcscf_probe_is_off_by_default() {
        // #120 / specs/119: no handset probes the P-CSCF's unprotected port.
        let cfg = parse(&format!("{MINIMAL_TOML}\n[vowifi]\n"));
        assert!(!cfg.vowifi.supervisor_pcscf_probe);
    }

    #[test]
    fn vowifi_supervisor_pcscf_probe_can_be_turned_on() {
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsupervisor_pcscf_probe = true\n"
        ));
        assert!(cfg.vowifi.supervisor_pcscf_probe);
    }

    #[test]
    fn vowifi_supervisor_pcscf_probe_rejects_a_non_boolean() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsupervisor_pcscf_probe = \"yes\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("supervisor_pcscf_probe"), "{err}");
    }

    #[test]
    fn vowifi_gm_options_keepalive_is_off_by_default() {
        // #164: the periodic idle OPTIONS is a product-specific availability
        // check, not something SIP or IMS requires of a UE.
        let cfg = parse(&format!("{MINIMAL_TOML}\n[vowifi]\n"));
        assert!(!cfg.vowifi.gm_options_keepalive);
    }

    #[test]
    fn vowifi_gm_options_keepalive_can_be_turned_on() {
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\ngm_options_keepalive = true\n"
        ));
        assert!(cfg.vowifi.gm_options_keepalive);
    }

    #[test]
    fn vowifi_gm_options_keepalive_rejects_a_non_boolean() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\ngm_options_keepalive = \"yes\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("gm_options_keepalive"), "{err}");
    }

    #[test]
    fn vowifi_amr_passthrough_is_off_by_default() {
        // #111 / specs/120: forwarding is opt-in.
        let cfg = parse(&format!("{MINIMAL_TOML}\n[vowifi]\n"));
        assert!(!cfg.vowifi.amr_passthrough);
    }

    #[test]
    fn vowifi_amr_passthrough_can_be_turned_on() {
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\namr_passthrough = true\n"
        ));
        assert!(cfg.vowifi.amr_passthrough);
    }

    #[test]
    fn vowifi_amr_mode_set_defaults_to_strict_and_parses_the_relaxed_values() {
        use crate::amr_forward::ModeSetPolicy;
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.vowifi.amr_mode_set, ModeSetPolicy::Strict);
        for (text, want) in [
            ("relax", ModeSetPolicy::Relax),
            ("relax_drop", ModeSetPolicy::RelaxDrop),
        ] {
            let cfg = parse(&format!(
                "{MINIMAL_TOML}\n[vowifi]\namr_mode_set = \"{text}\"\n"
            ));
            assert_eq!(cfg.vowifi.amr_mode_set, want);
        }
    }

    #[test]
    fn vowifi_amr_client_rtp_latch_is_off_by_default_and_a_boolean() {
        assert!(!parse(MINIMAL_TOML).vowifi.amr_client_rtp_latch);
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\namr_client_rtp_latch = true\n"
        ));
        assert!(cfg.vowifi.amr_client_rtp_latch);
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\namr_client_rtp_latch = \"yes\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("amr_client_rtp_latch"), "{err}");
    }

    #[test]
    fn vowifi_amr_passthrough_rejects_a_non_boolean() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\namr_passthrough = \"yes\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("amr_passthrough"), "{err}");
    }

    #[test]
    fn vowifi_amr_passthrough_is_not_a_per_line_key() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[[vowifi.line]]\nmodem_serial = \"abc123def456\"\namr_passthrough = true\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("amr_passthrough"), "{err}");
    }

    #[test]
    fn vowifi_idle_keepalive_is_not_a_per_line_key() {
        // Per deployment only: under a line entry it is an unknown key.
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\nidle_keepalive = true\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("idle_keepalive"), "{err}");
    }

    #[test]
    fn vowifi_dpd_delay_defaults_to_a_handsets_120s() {
        // specs/098 R1: Android's IWLAN `KEY_DPD_TIMER_SEC_INT` default.
        let cfg = parse(&format!("{MINIMAL_TOML}\n[vowifi]\n"));
        assert_eq!(cfg.vowifi.dpd_delay_sec, 120);
    }

    #[test]
    fn vowifi_dpd_delay_accepts_zero_and_the_range_ends() {
        for secs in [0, 10, 300, 3600] {
            let cfg = parse(&format!(
                "{MINIMAL_TOML}\n[vowifi]\ndpd_delay_sec = {secs}\n"
            ));
            assert_eq!(cfg.vowifi.dpd_delay_sec, secs);
        }
    }

    #[test]
    fn vowifi_dpd_delay_rejects_values_outside_zero_or_10_to_3600() {
        for bad in ["1", "9", "3601", "-1", "\"120\""] {
            let err = try_parse(&format!(
                "{MINIMAL_TOML}\n[vowifi]\ndpd_delay_sec = {bad}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("dpd_delay_sec"), "{bad}: {err}");
        }
        let err = try_parse(&format!("{MINIMAL_TOML}\n[vowifi]\ndpd_delay_sec = 5\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("0 or between 10 and 3600"), "{err}");
    }

    #[test]
    fn vowifi_dpd_delay_is_not_a_per_line_key() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\ndpd_delay_sec = 60\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("dpd_delay_sec"), "{err}");
    }

    #[test]
    fn vowifi_underlay_guard_defaults_on_and_accepts_false() {
        // specs/100 FR-025.
        let cfg = parse(&format!("{MINIMAL_TOML}\n[vowifi]\n"));
        assert!(cfg.vowifi.underlay_guard);
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nunderlay_guard = false\n"
        ));
        assert!(!cfg.vowifi.underlay_guard);
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nunderlay_guard = true\n"
        ));
        assert!(cfg.vowifi.underlay_guard);
    }

    #[test]
    fn vowifi_epdg_msgid_reset_rekey_defaults_off_and_accepts_true() {
        let cfg = parse(&format!("{MINIMAL_TOML}\n[vowifi]\n"));
        assert!(!cfg.vowifi.epdg_msgid_reset_rekey);
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nepdg_msgid_reset_rekey = true\n"
        ));
        assert!(cfg.vowifi.epdg_msgid_reset_rekey);
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nepdg_msgid_reset_rekey = false\n"
        ));
        assert!(!cfg.vowifi.epdg_msgid_reset_rekey);
    }

    #[test]
    fn vowifi_epdg_msgid_reset_rekey_rejects_anything_that_is_not_a_boolean() {
        for bad in ["\"yes\"", "1", "\"true\""] {
            let err = try_parse(&format!(
                "{MINIMAL_TOML}\n[vowifi]\nepdg_msgid_reset_rekey = {bad}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("epdg_msgid_reset_rekey"), "{bad}: {err}");
        }
    }

    #[test]
    fn vowifi_epdg_msgid_reset_rekey_is_not_a_per_line_key() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\nepdg_msgid_reset_rekey = true\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("epdg_msgid_reset_rekey"), "{err}");
    }

    #[test]
    fn vowifi_underlay_guard_rejects_anything_that_is_not_a_boolean() {
        for bad in ["\"yes\"", "1", "\"true\"", "0", "\"off\""] {
            let err = try_parse(&format!(
                "{MINIMAL_TOML}\n[vowifi]\nunderlay_guard = {bad}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("underlay_guard"), "{bad}: {err}");
        }
    }

    #[test]
    fn vowifi_underlay_guard_is_not_a_per_line_key() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\nunderlay_guard = false\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("underlay_guard"), "{err}");
    }

    #[test]
    fn vowifi_keepalive_interval_is_range_checked_even_with_the_keepalive_off() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nkeepalive_interval_sec = 0\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("vowifi.keepalive_interval_sec"), "{err}");
    }

    #[test]
    fn vowifi_tunnel_engine_rejects_unknown_value() {
        let src = format!("{}\n[vowifi]\ntunnel_engine = \"bogus\"\n", MINIMAL_TOML);
        let result = try_parse(&src).map(|c| c.vowifi);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("vowifi.tunnel_engine must be"));
    }

    #[test]
    fn vowifi_register_request_uri_defaults_to_home_domain() {
        // TS 24.229 §5.1.1.2 mandates the home domain and every real handset
        // sends it. Jio rejects the P-CSCF-address form before it will even
        // issue an authentication challenge (483/403 across four P-CSCFs and
        // two SIMs), and Vodafone was verified on the realm form too.
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.vowifi.register_request_uri, "home-domain");
    }

    #[test]
    fn vowifi_register_request_uri_still_accepts_pcscf() {
        // The escape hatch for the one unverified counter-example: Airtel is
        // recorded — unreproduced — as answering `406 User Unknown` to the
        // realm form.
        let src = format!(
            "{}\n[vowifi]\nregister_request_uri = \"pcscf\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.register_request_uri, "pcscf");
    }

    #[test]
    fn vowifi_register_request_uri_rejects_unknown_value() {
        let src = format!(
            "{}\n[vowifi]\nregister_request_uri = \"realm\"\n",
            MINIMAL_TOML
        );
        let result = try_parse(&src).map(|c| c.vowifi);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("vowifi.register_request_uri must be"));
    }

    #[test]
    fn originating_headers_are_empty_unless_named() {
        assert_eq!(
            parse(MINIMAL_TOML).vowifi.originating_headers,
            OriginatingHeaders::default()
        );
        assert!(!parse(MINIMAL_TOML).vowifi.originating_headers.any());

        let src =
            format!("{MINIMAL_TOML}\n[vowifi]\noriginating_headers = [\"icsi\", \"allow\"]\n");
        let set = parse(&src).vowifi.originating_headers;
        assert_eq!(
            set,
            OriginatingHeaders {
                icsi: true,
                allow: true,
                ..Default::default()
            }
        );
    }

    /// A typo here silently disables the experiment it was meant to run, so
    /// it has to fail startup rather than parse to "nothing on".
    #[test]
    fn an_unknown_originating_header_entry_is_rejected() {
        let src = format!("{MINIMAL_TOML}\n[vowifi]\noriginating_headers = [\"icsi\", \"typo\"]\n");
        let err = try_parse(&src).unwrap_err().to_string();
        assert!(err.contains("originating_headers"), "{err}");
        assert!(err.contains("typo"), "{err}");
    }

    #[test]
    fn vowifi_respond_on_client_is_off_unless_asked_for() {
        // RFC 3261 §18.2.2 puts a response on the transport its request came
        // in over, and Airtel and Vi read it there. Only a carrier measured to
        // ignore that — Jio — gets the other leg, and only by saying so.
        let cfg = parse(MINIMAL_TOML);
        assert!(!cfg.vowifi.respond_on_client);

        let src = format!("{}\n[vowifi]\nrespond_on_client = true\n", MINIMAL_TOML);
        assert!(parse(&src).vowifi.respond_on_client);
    }

    #[test]
    fn volte_respond_on_client_is_on_by_default() {
        // Confirmed required on Jio and harmless on Vodafone (2026-09-16) —
        // unlike [vowifi], where only Jio needs it, this one defaults on.
        let cfg = parse(MINIMAL_TOML);
        assert!(cfg.volte.respond_on_client);

        let src = format!("{}\n[volte]\nrespond_on_client = false\n", MINIMAL_TOML);
        assert!(!parse(&src).volte.respond_on_client);
    }

    /// [volte]'s own copy of `[vowifi].sms_delivery_report` — same default
    /// when neither section says anything, independently switchable when set.
    #[test]
    fn volte_sms_delivery_report_is_on_unless_switched_off() {
        assert!(parse(MINIMAL_TOML).volte.sms_delivery_report);
        let off = parse(&format!(
            "{MINIMAL_TOML}\n[volte]\nsms_delivery_report = false\n"
        ));
        assert!(!off.volte.sms_delivery_report);
        // Setting it under [volte] does not touch [vowifi]'s own copy.
        assert!(off.vowifi.sms_delivery_report);
    }

    /// Upgrade compatibility (code review finding, greptile 2026-09-23): a
    /// config written before `[volte]` had this key already relied on
    /// `[vowifi].sms_delivery_report` governing VoLTE too (both paths shared
    /// one dispatcher reading it). An absent `[volte]` key must keep meaning
    /// that, not silently revert to `VolteConfig::default()`'s `true`.
    #[test]
    fn volte_sms_delivery_report_inherits_vowifis_value_when_unset() {
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsms_delivery_report = false\n"
        ));
        assert!(!cfg.vowifi.sms_delivery_report);
        assert!(!cfg.volte.sms_delivery_report);

        // An explicit [volte] key still overrides the inherited value.
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsms_delivery_report = false\n[volte]\nsms_delivery_report = true\n"
        ));
        assert!(!cfg.vowifi.sms_delivery_report);
        assert!(cfg.volte.sms_delivery_report);
    }

    /// [volte]'s own copy of `[vowifi].respect_caller_privacy` — same
    /// default when neither section says anything, independently switchable
    /// when set.
    #[test]
    fn volte_respect_caller_privacy_is_on_unless_switched_off() {
        assert!(parse(MINIMAL_TOML).volte.respect_caller_privacy);
        let off = parse(&format!(
            "{MINIMAL_TOML}\n[volte]\nrespect_caller_privacy = false\n"
        ));
        assert!(!off.volte.respect_caller_privacy);
        // Setting it under [volte] does not touch [vowifi]'s own copy.
        assert!(off.vowifi.respect_caller_privacy);
    }

    /// Upgrade compatibility — same reasoning as
    /// `volte_sms_delivery_report_inherits_vowifis_value_when_unset`.
    #[test]
    fn volte_respect_caller_privacy_inherits_vowifis_value_when_unset() {
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nrespect_caller_privacy = false\n"
        ));
        assert!(!cfg.vowifi.respect_caller_privacy);
        assert!(!cfg.volte.respect_caller_privacy);

        // An explicit [volte] key still overrides the inherited value.
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nrespect_caller_privacy = false\n[volte]\nrespect_caller_privacy = true\n"
        ));
        assert!(!cfg.vowifi.respect_caller_privacy);
        assert!(cfg.volte.respect_caller_privacy);
    }

    #[test]
    fn volte_register_request_uri_defaults_to_home_domain() {
        // Matches [vowifi]'s default — TS 24.229 §5.1.1.2's mandated form,
        // confirmed working on both Jio (required) and Vodafone (verified
        // harmless) over the LTE access.
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.volte.register_request_uri, "home-domain");

        let src = format!(
            "{}\n[volte]\nregister_request_uri = \"pcscf\"\n",
            MINIMAL_TOML
        );
        assert_eq!(parse(&src).volte.register_request_uri, "pcscf");
    }

    #[test]
    fn volte_register_request_uri_rejects_unknown_value() {
        let src = format!(
            "{}\n[volte]\nregister_request_uri = \"realm\"\n",
            MINIMAL_TOML
        );
        let result = try_parse(&src).map(|c| c.volte);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("volte.register_request_uri must be"));
    }

    #[test]
    fn vowifi_optional_overrides_parsed() {
        let src = format!(
            "{}\n[vowifi]\nepdg_ip = \"1.2.3.4\"\nsrc_addr = \"9.9.9.9\"\ntunnel_engine = \"swu\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.epdg_ip.as_deref(), Some("1.2.3.4"));
        assert_eq!(cfg.vowifi.src_addr.as_deref(), Some("9.9.9.9"));
        assert_eq!(cfg.vowifi.tunnel_engine, "swu");
    }

    #[test]
    fn vowifi_max_lines_defaults_to_eight() {
        let cfg = parse(MINIMAL_TOML);
        assert_eq!(cfg.vowifi.max_lines, 8);
        assert!(cfg.vowifi.line_overrides.is_empty());
    }

    #[test]
    fn vowifi_max_lines_custom_value_parses() {
        let src = format!("{}\n[vowifi]\nmax_lines = 4\n", MINIMAL_TOML);
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.max_lines, 4);
    }

    #[test]
    fn vowifi_max_lines_rejects_zero() {
        let src = format!("{}\n[vowifi]\nmax_lines = 0\n", MINIMAL_TOML);
        assert!(try_parse(&src).map(|c| c.vowifi).is_err());
    }

    #[test]
    fn vowifi_line_overrides_absent_is_empty() {
        let cfg = parse(MINIMAL_TOML);
        assert!(cfg.vowifi.line_overrides.is_empty());
    }

    #[test]
    fn vowifi_line_overrides_single_entry_parses() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\nmcc = \"404\"\nmnc = \"094\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.line_overrides.len(), 1);
        let line = &cfg.vowifi.line_overrides[0];
        assert_eq!(line.modem_serial.as_deref(), Some("ABC123"));
        assert_eq!(line.mcc.as_deref(), Some("404"));
        assert_eq!(line.mnc.as_deref(), Some("094"));
        assert_eq!(line.modem_port, None);
        assert_eq!(line.imsi_override, None);
        assert_eq!(line.imei_override, None);
    }

    #[test]
    fn vowifi_line_override_imei_override_parses_and_resolves() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\nimsi_override = \"404400975938075\"\nimei_override = \"864650053414154\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        let line = &cfg.vowifi.line_overrides[0];
        assert_eq!(line.imsi_override.as_deref(), Some("404400975938075"));
        assert_eq!(line.imei_override.as_deref(), Some("864650053414154"));
    }

    #[test]
    fn vowifi_line_override_rejects_non_digit_imsi_override() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\nimsi_override = \"40440097593807x\"\n",
            MINIMAL_TOML
        );
        let err = try_parse(&src).map(|c| c.vowifi).unwrap_err().to_string();
        assert!(err.contains("imsi_override"), "unexpected error: {err}");
    }

    #[test]
    fn vowifi_line_override_rejects_wrong_length_imei_override() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\nimei_override = \"12345\"\n",
            MINIMAL_TOML
        );
        let err = try_parse(&src).map(|c| c.vowifi).unwrap_err().to_string();
        assert!(err.contains("imei_override"), "unexpected error: {err}");
    }

    #[test]
    fn vowifi_line_overrides_multiple_entries_parse_in_order() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB6\"\n[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB10\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.line_overrides.len(), 2);
        assert_eq!(
            cfg.vowifi.line_overrides[0].modem_port.as_deref(),
            Some("/dev/ttyUSB6")
        );
        assert_eq!(
            cfg.vowifi.line_overrides[1].modem_port.as_deref(),
            Some("/dev/ttyUSB10")
        );
    }

    #[test]
    fn vowifi_line_override_rejects_mcc_without_mnc() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB6\"\nmcc = \"404\"\n",
            MINIMAL_TOML
        );
        let result = try_parse(&src).map(|c| c.vowifi);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("mcc and mnc must be set together"));
    }

    #[test]
    fn vowifi_pcsc_reader_line_parses_with_an_explicit_plmn() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\npcsc_reader = true\nimsi_override = \"404940123456789\"\nmcc = \"404\"\nmnc = \"043\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.line_overrides.len(), 1);
        let line = &cfg.vowifi.line_overrides[0];
        assert!(line.pcsc_reader);
        assert_eq!(line.imsi_override.as_deref(), Some("404940123456789"));
        assert_eq!(line.mcc.as_deref(), Some("404"));
        assert_eq!(line.mnc.as_deref(), Some("043"));
    }

    #[test]
    fn vowifi_pcsc_reader_defaults_to_false() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\nmodem_serial = \"ABC123\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert!(!cfg.vowifi.line_overrides[0].pcsc_reader);
    }

    #[test]
    fn vowifi_pcsc_reader_rejects_missing_imsi_override() {
        // Mandatory not because the IMSI is unreadable (PcscTransport reads
        // EF_IMSI off every candidate reader) but because it is the key that
        // binds this line to one physical card, needed before any card
        // session exists.
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\npcsc_reader = true\nmcc = \"404\"\nmnc = \"043\"\n",
            MINIMAL_TOML
        );
        let err = try_parse(&src).map(|c| c.vowifi).unwrap_err().to_string();
        assert!(err.contains("imsi_override"), "unexpected error: {err}");
    }

    #[test]
    fn vowifi_pcsc_reader_allows_omitted_mcc_mnc() {
        // Both derive from files on the card itself — EF_IMSI for the digits,
        // EF_AD for the MNC length — read over PC/SC with no modem involved
        // (`vowifi-plmn --pcsc-imsi`). Requiring them by hand was the older
        // behavior, and a mistyped 2-vs-3-digit MNC silently produced the
        // wrong ePDG FQDN and IMS realm, so leaving them out is now the
        // better default.
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\npcsc_reader = true\nimsi_override = \"404940123456789\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        let line = &cfg.vowifi.line_overrides[0];
        assert!(line.pcsc_reader);
        assert_eq!(line.mcc, None);
        assert_eq!(line.mnc, None);
    }

    #[test]
    fn vowifi_pcsc_reader_rejects_modem_matcher_combination() {
        let src = format!(
            "{}\n[vowifi]\n[[vowifi.line]]\npcsc_reader = true\nmodem_serial = \"ABC123\"\nimsi_override = \"404940123456789\"\nmcc = \"404\"\nmnc = \"043\"\n",
            MINIMAL_TOML
        );
        let err = try_parse(&src).map(|c| c.vowifi).unwrap_err().to_string();
        assert!(err.contains("pcsc_reader"), "unexpected error: {err}");
    }

    #[test]
    fn vowifi_pcsc_reader_rejects_duplicate_imsi_across_lines() {
        // Caught in review: two pcsc_reader lines sharing an imsi_override
        // would both resolve to the same physical reader (connect()
        // disambiguates by IMSI), so one SIM would authenticate two
        // conflicting registrations while any other configured SIM sits
        // unused. Rejected at config time rather than left as a runtime
        // surprise.
        let src = format!(
            "{}\n[vowifi]\n\
             [[vowifi.line]]\npcsc_reader = true\nimsi_override = \"404940123456789\"\nmcc = \"404\"\nmnc = \"043\"\n\
             [[vowifi.line]]\npcsc_reader = true\nimsi_override = \"404940123456789\"\nmcc = \"404\"\nmnc = \"094\"\n",
            MINIMAL_TOML
        );
        let err = try_parse(&src).map(|c| c.vowifi).unwrap_err().to_string();
        assert!(err.contains("404940123456789"), "unexpected error: {err}");
        assert!(err.contains("pcsc_reader"), "unexpected error: {err}");
    }

    #[test]
    fn vowifi_pcsc_reader_allows_distinct_imsi_across_lines() {
        let src = format!(
            "{}\n[vowifi]\n\
             [[vowifi.line]]\npcsc_reader = true\nimsi_override = \"404940123456789\"\nmcc = \"404\"\nmnc = \"043\"\n\
             [[vowifi.line]]\npcsc_reader = true\nimsi_override = \"404011111111111\"\nmcc = \"404\"\nmnc = \"094\"\n",
            MINIMAL_TOML
        );
        let cfg = parse(&src);
        assert_eq!(cfg.vowifi.line_overrides.len(), 2);
    }

    /// `[volte]` always bridges now (#165), so the registration-only mode's
    /// keys are gone. A leftover one is an error naming it, not a silent no-op:
    /// `bridge_inbound = false` in particular no longer means what it says.
    #[test]
    fn the_retired_registration_only_keys_are_rejected() {
        for key in [
            "bridge_inbound = true",
            "status_path = \"/tmp/s\"",
            "lock_path = \"/tmp/l\"",
        ] {
            let err = try_parse(&format!("{MINIMAL_TOML}\n[volte]\nenabled = true\n{key}\n"))
                .unwrap_err()
                .to_string();
            let name = key.split(' ').next().unwrap();
            assert!(err.contains(&format!("volte.{name}")), "got: {err}");
        }
    }

    /// A bridge needs somewhere to bridge to: with neither `[sip].server` nor
    /// `[sip_server]`, enabling VoLTE is refused rather than taking the card
    /// exclusively and declining every call.
    #[test]
    fn volte_without_a_pbx_or_sip_server_is_refused() {
        let err = try_parse("[volte]\nenabled = true\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("sip.server"), "got: {err}");
    }

    // ------------------------------------------------------- [sip_server] ---

    /// A complete, valid server-mode document. Note what is *absent*: no
    /// `[sip].server`/`username`/`password`, because in this mode they are
    /// errors rather than requirements.
    const SERVER_MODE_TOML: &str = r#"
[sip]
local_port = 5062

[sip_server]
enabled = true
ring_aor = "1001"

[[sip_server.account]]
username = "1001"
password = "s3cret"
"#;

    /// A valid server-mode document with `extra` spliced in *inside*
    /// `[sip_server]` — i.e. ahead of the account table, so appended keys
    /// belong to the section and not to the last `[[sip_server.account]]`.
    fn server_mode_with(extra: &str) -> BridgeResult<AppConfig> {
        try_parse(&format!(
            "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\nring_aor = \"1001\"\n\
             {extra}\n[[sip_server.account]]\nusername = \"1001\"\npassword = \"s3cret\"\n"
        ))
    }

    #[test]
    fn sip_server_is_off_and_harmless_when_the_section_is_absent() {
        let c = parse(MINIMAL_TOML);
        assert!(!c.sip_server.enabled, "must be opt-in");
        assert_eq!(c.sip_server.listen_addr, "0.0.0.0");
        assert_eq!(c.sip_server.listen_port, 5060);
        assert_eq!(c.sip_server.realm, "gsm-sip-bridge");
        assert_eq!(c.sip_server.min_expires, 60);
        assert_eq!(c.sip_server.max_expires, 3600);
        assert_eq!(c.sip_server.nonce_lifetime_sec, 120);
        assert!(c.sip_server.accounts.is_empty());
    }

    /// A disabled section full of nonsense must not block startup — the same
    /// courtesy `[vowifi]` and `[volte]` extend to an operator who turned a
    /// mode off without cleaning up after it.
    #[test]
    fn a_disabled_sip_server_section_is_not_validated() {
        let c = try_parse(&format!(
            "{MINIMAL_TOML}\n[sip_server]\nenabled = false\nring_aor = \"nobody\"\n\
             listen_addr = \"not-an-ip\"\n"
        ))
        .expect("a disabled section must not be validated");
        assert!(!c.sip_server.enabled);
    }

    #[test]
    fn a_valid_server_mode_document_parses() {
        let c = try_parse(SERVER_MODE_TOML).expect("fixture must parse");
        assert!(c.sip_server.enabled);
        assert_eq!(c.sip_server.ring_aor, "1001");
        assert_eq!(c.sip_server.accounts.len(), 1);
        assert_eq!(c.sip_server.password_for("1001"), Some("s3cret"));
        assert_eq!(c.sip_server.password_for("nobody"), None);
        // The ringing account stands in for the absent `sip.username`, so the
        // phone sees calls arrive from an identity it recognises.
        assert_eq!(c.sip.display_name, "1001");
    }

    #[test]
    fn server_mode_requires_a_realm_and_a_ring_aor() {
        let err = try_parse(
            "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\n\
             [[sip_server.account]]\nusername = \"1001\"\npassword = \"p\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("sip_server.ring_aor"), "got: {err}");

        let err = server_mode_with("realm = \"\"\n").unwrap_err().to_string();
        assert!(err.contains("sip_server.realm"), "got: {err}");
    }

    #[test]
    fn server_mode_requires_at_least_one_account() {
        let err = try_parse(
            "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\nring_aor = \"1001\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("at least one [[sip_server.account]]"),
            "got: {err}"
        );
    }

    #[test]
    fn server_mode_rejects_an_empty_account_username_or_password() {
        let err = try_parse(
            "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\nring_aor = \"1001\"\n\
             [[sip_server.account]]\nusername = \"\"\npassword = \"p\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("account[0]: username"), "got: {err}");

        let err = try_parse(
            "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\nring_aor = \"1001\"\n\
             [[sip_server.account]]\nusername = \"1001\"\npassword = \"\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("account[0]: password"), "got: {err}");
    }

    /// Two accounts sharing a name leaves it undefined which one
    /// authenticates.
    #[test]
    fn server_mode_rejects_duplicate_account_usernames() {
        let err = server_mode_with(
            "\n[[sip_server.account]]\nusername = \"1001\"\npassword = \"other\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("duplicate username"), "got: {err}");
        assert!(
            err.contains("account[0]"),
            "must name the earlier entry: {err}"
        );
    }

    /// Without this the mode starts cleanly and silently never rings — the
    /// hardest failure for an operator to diagnose.
    #[test]
    fn server_mode_rejects_a_ring_aor_matching_no_account() {
        let err = try_parse(
            "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\nring_aor = \"9999\"\n\
             [[sip_server.account]]\nusername = \"1001\"\npassword = \"p\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("matches no configured account"), "got: {err}");
        assert!(err.contains("1001"), "must list what is available: {err}");
    }

    #[test]
    fn server_mode_validates_expiry_bounds_and_nonce_lifetime() {
        for (extra, needle) in [
            ("min_expires = 10\n", "sip_server.min_expires"),
            ("max_expires = 999999\n", "sip_server.max_expires"),
            ("nonce_lifetime_sec = 5\n", "sip_server.nonce_lifetime_sec"),
        ] {
            let err = server_mode_with(extra).unwrap_err().to_string();
            assert!(err.contains(needle), "{extra} -> {err}");
        }

        let err = server_mode_with("min_expires = 3600\nmax_expires = 120\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not exceed"), "got: {err}");
    }

    /// Observed in the containerised run (spec 024 T071): the calling identity
    /// was logged as `sip:1001@0.0.0.0:5060`, which is what the handset would
    /// have seen in the `From` of every call.
    #[test]
    fn the_calling_identity_never_carries_a_wildcard_address() {
        let c = try_parse(SERVER_MODE_TOML).expect("parses");
        assert_eq!(
            c.sip_server.identity_uri(),
            "sip:1001@gsm-sip-bridge:5060",
            "a wildcard listen_addr must not reach the From header"
        );

        // `::` is the same situation in IPv6 clothing.
        let c = server_mode_with("listen_addr = \"::\"\n").expect("parses");
        assert!(
            !c.sip_server.identity_uri().contains("::"),
            "got: {}",
            c.sip_server.identity_uri()
        );
    }

    /// A concrete address *is* an identity, so it is used as given.
    #[test]
    fn a_concrete_listen_addr_is_used_as_the_calling_identity() {
        let c = server_mode_with("listen_addr = \"192.168.1.10\"\n").expect("parses");
        assert_eq!(c.sip_server.identity_uri(), "sip:1001@192.168.1.10:5060");
    }

    /// The whole point of `caller_identity_uri`: a phone in server mode has
    /// no PBX to translate `P-Asserted-Identity` into a displayed caller ID,
    /// so the mobile number must appear in what becomes the `From` itself.
    #[test]
    fn the_caller_identity_uri_carries_the_mobile_number_not_the_ring_aor() {
        let c = try_parse(SERVER_MODE_TOML).expect("parses");
        assert_eq!(
            c.sip_server.caller_identity_uri("+15551234567"),
            "sip:+15551234567@gsm-sip-bridge:5060"
        );
    }

    /// An unavailable CLIP (withheld or not provided by the network) falls
    /// back to the bridge's own identity, exactly as every call did before
    /// per-call identities existed — no call should end up with an empty
    /// user part in its `From`.
    #[test]
    fn an_empty_caller_id_falls_back_to_the_ring_aor_identity() {
        let c = try_parse(SERVER_MODE_TOML).expect("parses");
        assert_eq!(
            c.sip_server.caller_identity_uri(""),
            c.sip_server.identity_uri()
        );
    }

    /// The realm can become the `From` host and is quoted into the challenge,
    /// so characters that would malform either are refused as settings.
    #[test]
    fn a_realm_that_would_malform_a_header_is_refused() {
        for realm in ["my realm", "bad\"quote", "a<b", "x@y", "a,b", "a;b"] {
            let err = server_mode_with(&format!("realm = {realm:?}\n"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("sip_server.realm"), "{realm:?} -> {err}");
        }
        // A plain hostname-shaped realm remains fine.
        assert!(server_mode_with("realm = \"pbx.example.com\"\n").is_ok());
    }

    #[test]
    fn server_mode_rejects_a_non_ip_listen_addr() {
        let err = server_mode_with("listen_addr = \"phones.local\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("sip_server.listen_addr"), "got: {err}");
    }

    /// A key that silently does nothing is the failure strict parsing exists
    /// to prevent — so a leftover PBX address is an error, not a warning.
    #[test]
    fn server_mode_forbids_settings_that_would_have_no_effect() {
        const TAIL: &str = "\n[sip_server]\nenabled = true\nring_aor = \"1001\"\n\n\
                            [[sip_server.account]]\nusername = \"1001\"\npassword = \"s3cret\"\n";
        for (key, doc) in [
            (
                "sip.server",
                format!("[sip]\nlocal_port = 5062\nserver = \"pbx.example.com\"\n{TAIL}"),
            ),
            (
                "sip.username",
                format!("[sip]\nlocal_port = 5062\nusername = \"trunk\"\n{TAIL}"),
            ),
            (
                "sip.password",
                format!("[sip]\nlocal_port = 5062\npassword = \"p\"\n{TAIL}"),
            ),
            (
                "bridge.sip_destination",
                format!("[sip]\nlocal_port = 5062\n\n[bridge]\nsip_destination = \"200\"\n{TAIL}"),
            ),
        ] {
            let err = try_parse(&doc).unwrap_err().to_string();
            assert!(err.contains(key), "{key} must be refused, got: {err}");
            assert!(err.contains("no effect"), "{key} -> {err}");
        }
    }

    /// Both keys default to 5060, so every operator enabling the mode meets
    /// this once. The message must therefore carry the remedy.
    #[test]
    fn server_mode_rejects_a_port_collision_and_names_the_remedy() {
        let err = try_parse(
            "[sip_server]\nenabled = true\nring_aor = \"1001\"\n\
             [[sip_server.account]]\nusername = \"1001\"\npassword = \"p\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("cannot share one UDP port"), "got: {err}");
        assert!(
            err.contains("local_port = 5062"),
            "must name the fix: {err}"
        );
    }

    /// PR #21 review: 5072 and 5073 are the VoWiFi and VoLTE telephony sides'
    /// own SIP ports, and both live in the host namespace alongside the
    /// registrar. Validation compared `listen_port` only against
    /// `[sip].local_port`, so these passed and then failed at `bind` — inside a
    /// supervised child, which restarts while that path carries no calls.
    #[test]
    fn server_mode_rejects_a_listen_port_a_telephony_agent_already_claims() {
        for (port, inbound) in [
            (5072u16, "[vowifi]\nenabled = true\n"),
            (5073, "[volte]\nenabled = true\n"),
        ] {
            let err = try_parse(&format!(
                "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\n\
                 listen_port = {port}\nring_aor = \"1001\"\n\n[[sip_server.account]]\n\
                 username = \"1001\"\npassword = \"p\"\n\n{inbound}"
            ))
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(&port.to_string()),
                "must name the port {port}: {err}"
            );
            assert!(
                err.contains("sip_server.listen_port"),
                "must name what to move: {err}"
            );
        }
    }

    /// The VoLTE loopback ports are strided per line, so the whole span up to
    /// `max_lines` is claimed — not just the first three.
    #[test]
    fn server_mode_rejects_a_listen_port_inside_the_volte_loopback_span() {
        // 5074 is line 0's; 5078 is line 1's, only reachable via the stride.
        for port in [5074u16, 5078] {
            let err = try_parse(&format!(
                "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\n\
                 listen_port = {port}\nring_aor = \"1001\"\n\n[[sip_server.account]]\n\
                 username = \"1001\"\npassword = \"p\"\n\n\
                 [volte]\nenabled = true\nmax_lines = 4\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("loopback"), "port {port} -> {err}");
        }
    }

    /// Those ports are only claimed when the subsystem that owns them is on,
    /// so a plain deployment must still be free to use them.
    #[test]
    fn a_reserved_port_is_free_when_its_subsystem_is_disabled() {
        for port in [5072u16, 5073, 5074] {
            let c = try_parse(&format!(
                "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\n\
                 listen_port = {port}\nring_aor = \"1001\"\n\n[[sip_server.account]]\n\
                 username = \"1001\"\npassword = \"p\"\n"
            ))
            .unwrap_or_else(|e| panic!("port {port} must be free with no agents: {e}"));
            assert_eq!(c.sip_server.listen_port, port);
        }
    }

    /// PR #21 review: only one process may host the registrar, so a config in
    /// which both telephony sides would try to is refused rather than left to
    /// lose the race at `bind`.
    #[test]
    fn server_mode_refuses_two_telephony_sides_that_would_both_host_a_registrar() {
        let err = try_parse(
            "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\nring_aor = \"1001\"\n\n\
             [[sip_server.account]]\nusername = \"1001\"\npassword = \"p\"\n\n\
             [vowifi]\nenabled = true\n\n[volte]\nenabled = true\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("only one can bind it"), "got: {err}");
        assert!(err.contains("exactly one"), "must say what to do: {err}");
    }

    /// The same pairing without server mode is the pre-existing arbitration's
    /// business, not this check's — it must stay parseable (FR-024).
    #[test]
    fn two_inbound_paths_without_server_mode_are_left_alone() {
        try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nenabled = true\n\n\
             [volte]\nenabled = true\n"
        ))
        .expect("unchanged from before this feature");
    }

    #[test]
    fn server_mode_requires_udp() {
        let err = try_parse(
            "[sip]\nlocal_port = 5062\ntransport = \"tcp\"\n\n[sip_server]\nenabled = true\n\
             ring_aor = \"1001\"\n\n[[sip_server.account]]\n\
             username = \"1001\"\npassword = \"p\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("sip.transport"), "got: {err}");
        assert!(err.contains("UDP-only"), "got: {err}");
    }

    /// With the mode off, `[sip]` keeps its existing requirements untouched —
    /// the no-regression guarantee behind FR-024.
    #[test]
    fn disabling_server_mode_leaves_the_sip_section_requirements_intact() {
        let err = try_parse("[sip]\nlocal_port = 5062\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("sip.server"), "got: {err}");
    }

    // ------------------------------------------------- [sip].public_addr ----
    // specs/050-sip-public-addr

    #[test]
    fn public_addr_absent_by_default() {
        assert_eq!(parse(MINIMAL_TOML).sip.public_addr, None);
    }

    #[test]
    fn public_addr_accepts_an_ip_literal_with_no_resolution() {
        let cfg = parse(&format!(
            "{MINIMAL_TOML}\npublic_addr = \"100.111.26.23\"\n"
        ));
        assert_eq!(
            cfg.sip.public_addr,
            Some("100.111.26.23".parse::<std::net::IpAddr>().unwrap())
        );
    }

    /// The SIP transport `pjsua-safe::Endpoint::create` builds is IPv4-only
    /// (`PJSIP_TRANSPORT_UDP`/`_TCP`/`_TLS`, never the `_UDP6`/`_TCP6`/`_TLS6`
    /// variants) — an IPv6 `public_addr` would be advertised in
    /// Contact/Via/SDP with no matching IPv6 socket actually listening,
    /// breaking registration and every call rather than fixing anything.
    #[test]
    fn public_addr_rejects_an_ipv6_literal() {
        let err = try_parse(&format!("{MINIMAL_TOML}\npublic_addr = \"::1\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sip.public_addr"), "got: {err}");
        assert!(err.contains("IPv4-only"), "got: {err}");
    }

    #[test]
    fn public_addr_empty_string_fails_fast_naming_the_field() {
        let err = try_parse(&format!("{MINIMAL_TOML}\npublic_addr = \"\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sip.public_addr"), "got: {err}");
    }

    /// A hostname that cannot possibly resolve (`.invalid` is reserved by
    /// RFC 2606 for exactly this) must fail config load the same way a
    /// syntactically malformed value does — never silently fall back to
    /// unset addressing (FR-006, SC-005). If sandbox/CI DNS behavior ever
    /// makes `.invalid` resolve (some captive-portal resolvers hijack
    /// NXDOMAIN), this test's premise breaks along with it — see
    /// `research.md` Decision 5.
    #[test]
    fn public_addr_hostname_that_cannot_resolve_fails_fast_naming_the_field() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\npublic_addr = \"not-a-real-host.invalid\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("sip.public_addr"), "got: {err}");
    }

    #[test]
    fn an_account_password_resolves_from_the_environment() {
        std::env::set_var("TEST_PHONE_PW_024", "from-env");
        let c = try_parse(
            "[sip]\nlocal_port = 5062\n\n[sip_server]\nenabled = true\nring_aor = \"1001\"\n\
             [[sip_server.account]]\nusername = \"1001\"\npassword = \"env:TEST_PHONE_PW_024\"\n",
        )
        .expect("parses");
        assert_eq!(c.sip_server.password_for("1001"), Some("from-env"));
        std::env::remove_var("TEST_PHONE_PW_024");
    }

    #[test]
    fn an_unknown_sip_server_key_is_rejected() {
        let err = server_mode_with("ring_all = true\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("sip_server.ring_all"), "got: {err}");
    }

    #[test]
    fn an_unknown_sip_server_account_key_is_rejected() {
        let err = server_mode_with(
            "\n[[sip_server.account]]\nusername = \"1002\"\npassword = \"p\"\nrealm = \"x\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("sip_server.account.realm"), "got: {err}");
    }

    /// specs/089 FR-010: the reg-event `rejected` cooldown defaults to 30
    /// minutes on both paths.
    #[test]
    fn reg_rejected_cooldown_defaults_to_thirty_minutes() {
        let c = parse(MINIMAL_TOML);
        assert_eq!(c.vowifi.reg_rejected_cooldown_sec, 1800);
        assert_eq!(c.volte.reg_rejected_cooldown_sec, 1800);
    }

    #[test]
    fn reg_rejected_cooldown_is_settable_per_section_and_per_line() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nreg_rejected_cooldown_sec = 600\n\
             [[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\nreg_rejected_cooldown_sec = 120\n"
        ));
        assert_eq!(c.vowifi.reg_rejected_cooldown_sec, 600);
        assert_eq!(
            c.vowifi.line_overrides[0].reg_rejected_cooldown_sec,
            Some(120)
        );
        // [volte] absent inherits [vowifi].
        assert_eq!(c.volte.reg_rejected_cooldown_sec, 600);

        let c = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nreg_rejected_cooldown_sec = 600\n\
             [volte]\nreg_rejected_cooldown_sec = 900\n\
             [[volte.line]]\nmodem_port = \"/dev/ttyUSB2\"\nreg_rejected_cooldown_sec = 300\n"
        ));
        assert_eq!(c.volte.reg_rejected_cooldown_sec, 900);
        assert_eq!(
            c.volte.line_overrides[0].reg_rejected_cooldown_sec,
            Some(300)
        );
    }

    /// specs/171 FR-001: nothing is on unless asked for, and the tuning keys
    /// default to the contract's values.
    #[test]
    fn sim_drop_recovery_is_off_with_documented_defaults() {
        let c = parse(MINIMAL_TOML);
        assert_eq!(c.vowifi.sim_drop, SimDropConfig::default());
        let d = c.vowifi.sim_drop;
        assert!(!d.enabled);
        assert_eq!(
            (
                d.fail_threshold,
                d.radio_off_sec,
                d.ready_timeout_sec,
                d.max_attempts,
                d.window_sec,
                d.backoff_sec,
                d.idle_wait_sec
            ),
            (3, 4, 60, 3, 3600, 60, 120)
        );
    }

    #[test]
    fn sim_drop_recovery_global_and_per_line_override_both_directions() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsim_drop_recovery = true\n\
             [[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\nsim_drop_recovery = false\n\
             [[vowifi.line]]\nmodem_port = \"/dev/ttyUSB7\"\n"
        ));
        assert!(c.vowifi.sim_drop.enabled);
        assert_eq!(c.vowifi.line_overrides[0].sim_drop_recovery, Some(false));
        assert_eq!(c.vowifi.line_overrides[1].sim_drop_recovery, None);
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\n\
             sim_drop_recovery = true\n"
        ));
        assert!(!c.vowifi.sim_drop.enabled);
        assert_eq!(c.vowifi.line_overrides[0].sim_drop_recovery, Some(true));
    }

    #[test]
    fn a_card_reader_line_may_set_sim_drop_recovery() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[[vowifi.line]]\npcsc_reader = true\n\
             imsi_override = \"404000000000000\"\nsim_drop_recovery = true\n"
        ));
        assert_eq!(c.vowifi.line_overrides[0].sim_drop_recovery, Some(true));
    }

    #[test]
    fn sim_drop_tuning_keys_reject_values_outside_their_range() {
        for (key, low, high) in [
            ("sim_drop_fail_threshold", 0u64, 21u64),
            ("sim_drop_radio_off_sec", 0, 31),
            ("sim_drop_ready_timeout_sec", 9, 301),
            ("sim_drop_max_attempts", 0, 11),
            ("sim_drop_window_sec", 59, 86401),
            ("sim_drop_backoff_sec", 4, 3601),
            ("sim_drop_idle_wait_sec", u64::MAX, 1801),
        ] {
            for v in [low, high] {
                if v == u64::MAX {
                    continue; // idle_wait has no lower bound above zero
                }
                let err = try_parse(&format!("{MINIMAL_TOML}\n[vowifi]\n{key} = {v}\n"))
                    .unwrap_err()
                    .to_string();
                assert!(err.contains(key), "{key}={v}: {err}");
            }
        }
        // The boundaries themselves load.
        parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsim_drop_fail_threshold = 20\nsim_drop_idle_wait_sec = 0\n"
        ));
    }

    #[test]
    fn an_unknown_sim_drop_key_is_rejected() {
        let err = try_parse(&format!("{MINIMAL_TOML}\n[vowifi]\nsim_drop_bogus = 1\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sim_drop_bogus"), "{err}");
    }

    /// The floor keeps an operator from configuring the #124 loop back in.
    #[test]
    fn an_out_of_range_reg_rejected_cooldown_is_rejected_naming_the_key() {
        for (section, value) in [
            ("[vowifi]", 59),
            ("[vowifi]", 86401),
            ("[volte]", 59),
            ("[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"", 86401),
            ("[[volte.line]]\nmodem_port = \"/dev/ttyUSB2\"", 59),
        ] {
            let err = try_parse(&format!(
                "{MINIMAL_TOML}\n{section}\nreg_rejected_cooldown_sec = {value}\n"
            ))
            .expect_err("out of range")
            .to_string();
            assert!(
                err.contains("reg_rejected_cooldown_sec"),
                "{section}: {err}"
            );
            assert!(err.contains("60..=86400"), "{section}: {err}");
        }
    }

    #[test]
    fn a_misspelt_reg_rejected_cooldown_is_still_an_unknown_key() {
        let err = try_parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nreg_rejected_cooldown_secs = 600\n"
        ))
        .expect_err("strict parsing")
        .to_string();
        assert!(err.contains("reg_rejected_cooldown_secs"), "{err}");
    }

    #[test]
    fn sms_rp_ack_timeout_defaults_to_three_minutes_and_volte_inherits_it() {
        let c = parse(MINIMAL_TOML);
        assert_eq!(c.vowifi.sms_rp_ack_timeout_sec, 180);
        assert_eq!(c.volte.sms_rp_ack_timeout_sec, 180);

        let c = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsms_rp_ack_timeout_sec = 300\n"
        ));
        assert_eq!(c.vowifi.sms_rp_ack_timeout_sec, 300);
        assert_eq!(c.volte.sms_rp_ack_timeout_sec, 300, "[volte] inherits");

        let c = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\nsms_rp_ack_timeout_sec = 300\n\
             [volte]\nsms_rp_ack_timeout_sec = 120\n"
        ));
        assert_eq!(c.vowifi.sms_rp_ack_timeout_sec, 300);
        assert_eq!(c.volte.sms_rp_ack_timeout_sec, 120);
    }

    #[test]
    fn an_out_of_range_sms_rp_ack_timeout_is_rejected_naming_the_key() {
        for (section, value) in [
            ("[vowifi]", 29),
            ("[vowifi]", 3601),
            ("[volte]", 3),
            ("[volte]", 3601),
        ] {
            let err = try_parse(&format!(
                "{MINIMAL_TOML}\n{section}\nsms_rp_ack_timeout_sec = {value}\n"
            ))
            .expect_err("out of range")
            .to_string();
            assert!(err.contains("sms_rp_ack_timeout_sec"), "{section}: {err}");
            assert!(err.contains("30..=3600"), "{section}: {err}");
        }
    }

    // ---- specs/166-ims-call-waiting (FR-001, FR-008, FR-021) ----

    #[test]
    fn vowifi_call_waiting_is_off_by_default() {
        let c = parse(MINIMAL_TOML);
        assert!(!c.vowifi.call_waiting);
        assert!(!c.volte.call_waiting);
    }

    #[test]
    fn vowifi_propagate_hold_is_on_by_default() {
        let c = parse(MINIMAL_TOML);
        assert!(c.vowifi.propagate_hold);
        assert!(c.volte.propagate_hold);
    }

    #[test]
    fn volte_call_waiting_inherits_vowifi_when_absent() {
        let c = parse(&format!("{MINIMAL_TOML}\n[vowifi]\ncall_waiting = true\n"));
        assert!(c.vowifi.call_waiting);
        assert!(
            c.volte.call_waiting,
            "an absent [volte] key inherits [vowifi]"
        );
    }

    #[test]
    fn volte_propagate_hold_overrides_vowifi() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\npropagate_hold = true\n[volte]\npropagate_hold = false\n"
        ));
        assert!(c.vowifi.propagate_hold);
        assert!(!c.volte.propagate_hold);
    }

    #[test]
    fn a_vowifi_line_overrides_call_waiting() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\ncall_waiting = true\n\
             [[vowifi.line]]\nmodem_port = \"/dev/ttyUSB3\"\n"
        ));
        assert!(!c.vowifi.call_waiting);
        assert_eq!(c.vowifi.line_overrides[0].call_waiting, Some(true));
        assert_eq!(c.vowifi.line_overrides[1].call_waiting, None);
    }

    #[test]
    fn a_volte_line_overrides_propagate_hold() {
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[[volte.line]]\nmodem_port = \"/dev/ttyUSB2\"\npropagate_hold = false\n"
        ));
        assert!(c.volte.propagate_hold);
        assert_eq!(c.volte.line_overrides[0].propagate_hold, Some(false));
    }

    #[test]
    fn call_waiting_rejects_a_non_boolean() {
        for section in [
            "[vowifi]",
            "[volte]",
            "[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"",
            "[[volte.line]]\nmodem_port = \"/dev/ttyUSB2\"",
        ] {
            for key in ["call_waiting", "propagate_hold"] {
                let err = try_parse(&format!("{MINIMAL_TOML}\n{section}\n{key} = \"yes\"\n"))
                    .expect_err("a string is not a boolean")
                    .to_string();
                assert!(err.contains(key), "{section} {key}: {err}");
            }
        }
    }

    // ---- specs/092-epdg-inner-address-family ----

    #[test]
    fn tunnel_address_family_spellings_round_trip() {
        use std::str::FromStr;
        for (text, family) in [
            ("dual", TunnelAddressFamily::Dual),
            ("ipv4", TunnelAddressFamily::Ipv4),
            ("ipv6", TunnelAddressFamily::Ipv6),
        ] {
            assert_eq!(TunnelAddressFamily::from_str(text), Ok(family));
            assert_eq!(family.to_string(), text);
        }
        assert_eq!(TunnelAddressFamily::default(), TunnelAddressFamily::Dual);
    }

    #[test]
    fn tunnel_address_family_rejects_other_spellings_listing_the_accepted_ones() {
        use std::str::FromStr;
        for bad in ["IPv4", "ip4", "", "both"] {
            let err = TunnelAddressFamily::from_str(bad).expect_err(bad);
            for accepted in ["\"dual\"", "\"ipv4\"", "\"ipv6\""] {
                assert!(err.contains(accepted), "{bad:?}: {err}");
            }
        }
    }

    #[test]
    fn tunnel_address_family_vips_and_remote_ts_match_the_data_model() {
        use TunnelAddressFamily::*;
        assert_eq!(Dual.vips(), "0.0.0.0, ::");
        assert_eq!(Dual.remote_ts(), "0.0.0.0/0, ::/0");
        assert_eq!(Ipv4.vips(), "0.0.0.0");
        assert_eq!(Ipv4.remote_ts(), "0.0.0.0/0");
        assert_eq!(Ipv6.vips(), "::");
        assert_eq!(Ipv6.remote_ts(), "::/0");
    }

    #[test]
    fn tunnel_address_family_admits_only_its_own_family() {
        use TunnelAddressFamily::*;
        for (family, v4, v6, junk) in [
            (Dual, true, true, true),
            (Ipv4, true, false, false),
            (Ipv6, false, true, false),
        ] {
            assert_eq!(family.admits("10.0.0.10"), v4, "{family} 10.0.0.10");
            assert_eq!(family.admits("2402:8100::10"), v6, "{family} v6");
            assert_eq!(family.admits("not-an-address"), junk, "{family} junk");
        }
    }

    #[test]
    fn tunnel_address_family_defaults_to_dual_and_parses_the_section_value() {
        assert_eq!(
            parse(MINIMAL_TOML).vowifi.tunnel_address_family,
            TunnelAddressFamily::Dual
        );
        let c = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\ntunnel_address_family = \"ipv4\"\n"
        ));
        assert_eq!(c.vowifi.tunnel_address_family, TunnelAddressFamily::Ipv4);
    }

    #[test]
    fn absent_and_explicit_dual_resolve_identically() {
        let absent = parse(&format!(
            "{MINIMAL_TOML}\n[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\n"
        ));
        let explicit = parse(&format!(
            "{MINIMAL_TOML}\n[vowifi]\ntunnel_address_family = \"dual\"\n"
        ));
        assert_eq!(
            absent.vowifi.tunnel_address_family,
            explicit.vowifi.tunnel_address_family
        );
        assert_eq!(absent.vowifi.line_overrides[0].tunnel_address_family, None);
    }

    #[test]
    fn line_override_beats_the_section_default_both_ways() {
        use TunnelAddressFamily::{Dual, Ipv4};
        let two_lines = |section: &str, line0: &str| {
            parse(&format!(
                "{MINIMAL_TOML}\n{section}\n\
                 [[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\n{line0}\n\
                 [[vowifi.line]]\nmodem_port = \"/dev/ttyUSB6\"\n"
            ))
            .vowifi
        };
        let v = two_lines("", "tunnel_address_family = \"ipv4\"");
        assert_eq!(v.tunnel_address_family, Dual);
        let overrides: Vec<_> = v
            .line_overrides
            .iter()
            .map(|o| o.tunnel_address_family)
            .collect();
        assert_eq!(overrides, [Some(Ipv4), None]);

        let v = two_lines(
            "[vowifi]\ntunnel_address_family = \"ipv4\"",
            "tunnel_address_family = \"dual\"",
        );
        assert_eq!(v.tunnel_address_family, Ipv4);
        let overrides: Vec<_> = v
            .line_overrides
            .iter()
            .map(|o| o.tunnel_address_family)
            .collect();
        assert_eq!(overrides, [Some(Dual), None]);
    }

    #[test]
    fn unknown_tunnel_address_family_is_a_config_error() {
        for value in ["ip4", "IPv4", "both"] {
            for (toml, key) in [
                (
                    format!("[vowifi]\ntunnel_address_family = \"{value}\"\n"),
                    "vowifi.tunnel_address_family",
                ),
                (
                    format!(
                        "[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\n\
                         [[vowifi.line]]\nmodem_port = \"/dev/ttyUSB6\"\n\
                         tunnel_address_family = \"{value}\"\n"
                    ),
                    "vowifi.line[1].tunnel_address_family",
                ),
            ] {
                let err = try_parse(&format!("{MINIMAL_TOML}\n{toml}"))
                    .expect_err(value)
                    .to_string();
                assert!(err.contains(key), "{value}: {err}");
                assert!(err.contains(&format!("{value:?}")), "{value}: {err}");
                for accepted in ["\"dual\"", "\"ipv4\"", "\"ipv6\""] {
                    assert!(err.contains(accepted), "{value}: {err}");
                }
            }
        }
    }

    #[test]
    fn swu_refuses_a_non_dual_family() {
        let swu = |extra: &str| {
            try_parse(&format!(
                "{MINIMAL_TOML}\n[vowifi]\ntunnel_engine = \"swu\"\n{extra}"
            ))
        };
        let err = swu("tunnel_address_family = \"ipv4\"\n")
            .expect_err("section ipv4 under swu")
            .to_string();
        assert!(err.contains("vowifi.tunnel_address_family"), "{err}");
        assert!(err.contains("strongswan"), "{err}");

        let err = swu(
            "[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\ntunnel_address_family = \"ipv6\"\n",
        )
        .expect_err("line ipv6 under swu")
        .to_string();
        assert!(err.contains("vowifi.line[0]"), "{err}");
        assert!(err.contains("strongswan"), "{err}");

        swu("").expect("no value under swu");
        swu("tunnel_address_family = \"dual\"\n").expect("section dual under swu");
        swu("[[vowifi.line]]\nmodem_port = \"/dev/ttyUSB2\"\ntunnel_address_family = \"dual\"\n")
            .expect("line dual under swu");
    }
}
