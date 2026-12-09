//! IMS-AKA SIP REGISTER — an alternate mode alongside the existing GSM->SIP
//! voice flow, for registering to a mobile operator's IMS core over a
//! VoWiFi/ePDG tunnel (see `docker/`) using the SIM inside the modem.
//!
//! ## Why this doesn't go through the existing PJSIP-backed `SipBridge`
//!
//! IMS-AKA (RFC 3310) authenticates SIP REGISTER using the AKA `RES` value
//! (computed by the real SIM in response to a RAND/AUTN challenge) as the
//! digest "password" — a fundamentally different credential source than the
//! plain username/password `SipBridge`/`pjsua-safe::Account` supports today.
//! PJSIP does define an extensibility hook for this (`pjsip_cred_info.ext.aka`
//! / `pjsip_cred_cb`), but the system `libpjproject` this project links
//! against is compiled with `PJSIP_HAS_DIGEST_AKA_AUTH=0`, so that hook is
//! entirely absent from the linked library — using it would mean vendoring
//! and patch-rebuilding PJSIP itself. `pjsua-safe::Account::register` also
//! has no parameter for a callback or a pre-computed response, and offers no
//! way to intercept a 401 before PJSIP auto-responds to it.
//!
//! Since the actual protocol exchange is small (REGISTER -> 401 -> REGISTER
//! with an `Authorization` header) and this project already has everything
//! else needed (AT+CSIM access to the SIM via `modules::usim`, and now RFC
//! 2617/3310 digest math in `ims::digest`), this module handles the SIP
//! request/response transaction directly instead.

pub mod agent;
pub(crate) mod amr_rtp;
/// The MIME body decoder every SDP consumer goes through (specs/088): a SIP
/// body may be `multipart/*` (RFC 5621 §4.2), never assume bare SDP.
pub(crate) mod body;
pub mod call;
pub(crate) mod carrier_leg;
/// `pub` rather than `pub(crate)`: `sip::server`'s registrar verifies inbound
/// REGISTER credentials with the same RFC 2617 math this module computes
/// outbound IMS-AKA responses with — a second MD5 digest implementation in the
/// same binary is exactly the duplication the constitution's simplicity
/// principle targets (spec 024, research.md R-007). Widened again to `pub`
/// for the `siptest` crate (specs/037-siptest-softphone, research.md R1),
/// which needs the same digest math to REGISTER as a plain handset — the
/// same rationale, one crate further out.
pub mod digest;
pub mod echo;
mod gm_ipsec;
pub(crate) mod identity;
pub mod lifecycle;
pub mod media_stats;
pub mod observability;
pub mod pcscf_files;
pub(crate) mod registration_auth;
pub(crate) mod rtcp;
/// `pub` rather than private: `siptest` (specs/037-siptest-softphone,
/// research.md R1) reuses RTP framing, the μ-law codec and the WAV writer
/// rather than re-implementing them — the reasoning `digest` and
/// `sip_client` below already carry, extended one module further.
pub mod rtp;
mod rtp_reorder;
pub mod sdp;
pub mod session;
/// `pub` rather than `pub(crate)`: `sip::server`'s registrar reuses this
/// module's request parser and UAS response builder to serve IP phones (spec
/// 024, research.md R-007). Widened again to `pub` for `siptest`
/// (specs/037-siptest-softphone, research.md R1), which builds a plain RFC
/// 3261 handset on the same message model and UAS response builders — see
/// `digest` above for the same rationale one crate further out. The
/// IMS-specific builders (`build_register`, `build_invite`) are visible too,
/// but `siptest` deliberately does not call them; its own REGISTER/INVITE are
/// plain RFC 3261, not IMS.
pub mod sip_client;
pub(crate) mod sms_codec;
pub(crate) mod sms_pdu;
pub(crate) mod sms_submit;
mod transcode;
pub mod transport;

use crate::error::{BridgeError, BridgeResult};
use crate::modules::at_commander::AtCommander;
use crate::modules::pcsc_card::PcscTransport;
use crate::modules::usim::{self, AkaResult, ApduTransport};
use gm_ipsec::GmEndpoints;
use sip_client::{
    build_options, build_register, extract_challenge, format_sip_addr, parse_digest_challenge,
    random_hex, sec_agree_headers, OptionsRequest, RegisterRequest, SipResponse, SipTransport,
};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

pub const DEFAULT_EXPIRES: u32 = 3600;
/// RFC 3310 §4.4: on a sync failure the client re-sends with an empty
/// password and an `auts` parameter; the server then issues a fresh
/// challenge. Cap resync attempts so a persistently out-of-sync SIM (or a
/// server that never accepts the resync) can't loop forever.
pub(crate) const MAX_RESYNC_ATTEMPTS: u32 = 2;

/// `P-Access-Network-Info` value for the ePDG/VoWiFi access leg. This is the
/// value the registration path hard-coded before the field was configurable,
/// so it remains the VoWiFi default (FR-019: no behavioural change).
pub const ACCESS_NETWORK_WLAN: &str = "3GPP-WLAN";

/// Every method this UAS's `dispatch_loop` actually serves — the single
/// source of truth `agent::mod`'s own `ALLOW` re-exports, and what
/// `sip_client::build_register`'s `Allow` header is built from, so a
/// REGISTER can no longer claim more than the dispatch loop delivers
/// (specs/041 conformance review, MT-10). Lives here, one level up from
/// both, because `agent::mod` (which owns the dispatch loop this describes)
/// already imports from `sip_client` (which needs this to build REGISTER) —
/// putting it in either would make the other reach across a boundary it
/// doesn't otherwise cross.
pub(crate) const UAS_ALLOW: &str = "INVITE, ACK, CANCEL, BYE, OPTIONS, MESSAGE, NOTIFY";

/// The `Allow` on a response to a **network-initiated INVITE** — [`UAS_ALLOW`]
/// plus `UPDATE`, which this UAS does not implement.
///
/// The one deliberate lie in this bridge's signaling, and it is load-bearing:
/// Jio's Alcatel-Lucent border elements validate the advertised method set on
/// the `200 OK` and tear the answered call down within milliseconds of the
/// `ACK` when `UPDATE` is absent, reporting it as
/// `Reason: SIP;cause=503;text="IO: SIP SDP Protocol Error."` — a text that has
/// nothing to do with the SDP body.
///
/// Bisected on a live Jio line, 2026-09-15 — 13 calls without `UPDATE` and 12
/// with it, every one of them routed through a Lucent element:
///
/// | `Allow` sent | outcome |
/// |---|---|
/// | [`UAS_ALLOW`] | 0/12 — all `503 "SDP Protocol Error"` |
/// | `UAS_ALLOW` + `PRACK, UPDATE, INFO, REFER` | 4/4 answered |
/// | `UAS_ALLOW` + `PRACK, UPDATE` | 3/3 answered |
/// | `UAS_ALLOW` + `UPDATE` | 3/3 answered |
/// | `UAS_ALLOW` + `PRACK` (same length, one token different) | 0/1 — failed |
/// | `UAS_INVITE_ALLOW`, as shipped | 2/2 answered |
///
/// So it is `UPDATE` specifically, not the list's length and not MMTel methods
/// in general. Jio never actually *sends* an `UPDATE` — the whole capture
/// contains only INVITE/ACK/BYE. Vodafone does: a body-less session-refresh
/// `UPDATE` about a minute into an answered call, which drew the honest `405`
/// (with [`UAS_ALLOW`]) until specs/167 (#250). An `UPDATE` on an answered call
/// is now served on a session-refresh re-INVITE's terms (`agent::mod`'s
/// `handle_carrier_update`): `200 OK`, or `488` for one with a body, `422`
/// below the minimum interval, `481` for no such dialog. Only one on an
/// outbound call still being set up still gets that `405`.
///
/// **Do not "clean this up" to match what the dispatch loop serves.** That is
/// exactly what `5277765` did to the `Supported` header on RFC-purism grounds,
/// on a change verified only against Vi/Vodafone, and it cost three weeks of
/// every inbound Jio call failing (`a38f725`). This is the third capability
/// header on this carrier found to be checked but never exercised. See
/// `docs/jio-lucent-sbc-sdp-protocol-error.md`.
pub(crate) const UAS_INVITE_ALLOW: &str =
    "INVITE, ACK, CANCEL, BYE, OPTIONS, UPDATE, MESSAGE, NOTIFY";

#[derive(Clone)]
pub struct ImsRegisterConfig {
    pub modem_port: PathBuf,
    /// This line's SIM comes from a physical PC/SC reader
    /// (specs/023-omnikey-pcsc-vowifi), not the modem at `modem_port` —
    /// `register_session` connects to it via `PcscTransport` instead of
    /// opening `modem_port` over AT+CSIM. `imsi`/`imei` must both be `Some`
    /// in that case; there is no modem to fall back to `AT+CIMI`/`AT+CGSN`.
    pub pcsc_reader: bool,
    pub pcscf_addr: IpAddr,
    pub pcscf_port: u16,
    pub mcc: String,
    pub mnc: String,
    /// Overrides the IMSI read from the SIM via AT+CIMI, if set.
    pub imsi: Option<String>,
    /// Overrides the IMEI read from the modem via AT+CGSN, if set. Sent as
    /// the Contact header's `+sip.instance` — see `sip_client::RegisterRequest::imei`.
    pub imei: Option<String>,
    pub use_tcp: bool,
    /// Advertise `Supported: sec-agree` and a `Security-Client: ipsec-3gpp`
    /// proposal (RFC 3329 / TS 24.229 Annex H) on every REGISTER. Some
    /// networks (confirmed: Vodafone India's P-CSCF, which rejects a plain
    /// digest REGISTER with `421 Extension Required` / `Require: sec-agree`)
    /// require this before accepting REGISTER at all. This does **not**
    /// implement the actual Gm IPsec SA (no kernel XFRM/ESP setup) — it only
    /// tests whether the network will proceed on the strength of the header
    /// proposal alone, in case it's lenient about actually enforcing it.
    pub sec_agree: bool,
    /// Use this MSISDN (E.164) as the Public User Identity in
    /// To/From/Contact instead of the IMSI-derived temporary IMPU. The
    /// Authorization header's username (IMPI) is unaffected — see the CLI
    /// help text in `cli.rs` for the rationale.
    pub msisdn: Option<String>,
    /// Value for the `P-Access-Network-Info` header, describing the access
    /// network this registration is arriving over (TS 24.229 §7.2A.4).
    ///
    /// `ACCESS_NETWORK_WLAN` for the ePDG/VoWiFi path — which is what every
    /// caller sent before this field existed, so it is what they still send.
    /// The LTE path supplies an E-UTRAN value instead; see
    /// `crate::volte::pani::access_network_info`.
    pub access_network_info: String,
    /// Put the home-network domain in the REGISTER request line instead of the
    /// literal P-CSCF address. See `register_session`'s `request_uri`.
    pub register_uri_home_domain: bool,
    /// Pin the Gm IPsec auth / cipher algorithm instead of taking the
    /// network's highest-`q` offer. `None` = follow the offered preference.
    /// See `gm_ipsec::select_security_server`.
    pub gm_auth_alg: Option<String>,
    pub gm_cipher_alg: Option<String>,
}

impl ImsRegisterConfig {
    /// This configuration aimed at another P-CSCF (specs/091): one registration
    /// attempt through a chosen candidate, everything else unchanged.
    pub fn with_pcscf(&self, addr: IpAddr) -> Self {
        Self {
            pcscf_addr: addr,
            ..self.clone()
        }
    }
}

/// What a failed registration attempt says about the P-CSCF it went to
/// (specs/091 research R4). Only [`Self::Timeout`] and [`Self::Transport`] are
/// the P-CSCF's own fault; everything else never marks it (FR-009).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// The REGISTER transaction timed out: no response at all.
    Timeout,
    /// The P-CSCF could not be reached over a working route: connect refused
    /// or timed out, or a send on the new connection failed.
    Transport,
    /// No route to the P-CSCF: the tunnel or attachment is down, which every
    /// P-CSCF sits behind alike (#124's `Network is unreachable`).
    NoRoute,
    /// The P-CSCF closed the connection. A reconnect, not a mark, is the
    /// remedy (clarification Q2).
    PeerClosed,
    /// Anything else: the SIM, AKA, a malformed response.
    NotPcscf,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureClass::Timeout => "timeout",
            FailureClass::Transport => "transport",
            FailureClass::NoRoute => "no-route",
            FailureClass::PeerClosed => "peer-closed",
            FailureClass::NotPcscf => "not-pcscf",
        }
    }
}

/// Classifies a registration failure from its error text, in the manner of
/// `session::map_registration_error`: `register_session` reports every
/// transport failure as a string carrying the `io::Error`'s own text, which
/// ends `(os error N)`. The errno is matched first so a localized libc message
/// still classifies; the English text covers errors with no errno (a connect
/// timeout).
pub fn classify_register_failure(e: &crate::error::BridgeError) -> FailureClass {
    let msg = e.to_string().to_ascii_lowercase();
    if msg.contains("os error 101")
        || msg.contains("os error 113")
        || msg.contains("network is unreachable")
        || msg.contains("no route to host")
    {
        FailureClass::NoRoute
    } else if (msg.contains("connect to ") && msg.contains(" failed"))
        || msg.contains("tcp send failed")
        || msg.contains("udp send failed")
    {
        FailureClass::Transport
    } else if msg.contains("timed out waiting for a sip response") {
        FailureClass::Timeout
    } else if msg.contains("connection closed by peer") || msg.contains("recv failed") {
        FailureClass::PeerClosed
    } else {
        FailureClass::NotPcscf
    }
}

/// Whether the kernel has a route to `addr` right now (specs/091 R5). A UDP
/// `connect()` only performs the route lookup — nothing is sent — and fails
/// with `ENETUNREACH`/`EHOSTUNREACH` when the tunnel or attachment underneath
/// is gone. A P-CSCF failure seen without a route is the access's fault, never
/// the P-CSCF's.
pub fn route_to(addr: IpAddr, port: u16) -> std::io::Result<()> {
    let bind: SocketAddr = match addr {
        IpAddr::V4(_) => "0.0.0.0:0".parse().expect("literal"),
        IpAddr::V6(_) => "[::]:0".parse().expect("literal"),
    };
    let sock = std::net::UdpSocket::bind(bind)?;
    sock.connect(SocketAddr::new(addr, port))
}

/// A `Retry-After` header's delay in seconds (RFC 3261 §20.33), ignoring any
/// comment or parameters after it.
pub fn retry_after(headers: &[(String, String)]) -> Option<std::time::Duration> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Retry-After"))
        .and_then(|(_, v)| {
            v.trim()
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|n| n.parse().ok())
        })
        .map(std::time::Duration::from_secs)
}

#[derive(Debug)]
pub enum RegisterOutcome {
    Success {
        status: u16,
        headers: Vec<(String, String)>,
    },
    Rejected {
        status: u16,
        reason: String,
    },
}

/// A REGISTER transaction's outcome plus everything needed to send further
/// requests (e.g. INVITE, in `ims::call`) over the *same* session — reusing
/// the live transport (which, once Gm IPsec is set up, is the *only* place
/// the negotiated XFRM policy's selector matches) rather than reconnecting.
pub(crate) struct RegisteredSession {
    /// `None` only transiently inside `reconnect_transport` — the old
    /// socket must be actually dropped (not just marked for an abortive
    /// close) before the replacement can rebind its exact local port, so
    /// there is no valid `SipTransport` to hold in between. See
    /// `transport()`/`transport_mut()`.
    transport: Option<SipTransport>,
    realm: String,
    public_uri: String,
    local_addr: SocketAddr,
    /// The address the network reaches us on — our Gm protected *server*
    /// port (`port-s`), not `local_addr` (the *client* port we send from).
    /// Every `Contact` we advertise must carry this, or nothing
    /// network-initiated can ever be delivered. See
    /// `sip_client::RegisterRequest::contact_addr`.
    contact_addr: SocketAddr,
    use_tcp: bool,
    /// Next `CSeq` to use for a request on this session (already advanced
    /// past whatever REGISTER used).
    cseq: u32,
    /// `None` when no Gm SA was negotiated (`--sec-agree` off).
    gm_state: Option<GmSa>,
    xfrm_proto: &'static str,
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
    call_id: String,
    from_tag: String,
    pcscf_addr: SocketAddr,
    imei: String,
    /// Next `CSeq` for a REGISTER on this registration. Separate from `cseq`
    /// (OPTIONS probes, SUBSCRIBE and call requests share the registration
    /// Call-ID and advance that one) so REGISTERs stay strictly consecutive,
    /// as RFC 3261 §10.2 asks of a reused Call-ID.
    registration_cseq: u32,
    /// The `Authorization` of the REGISTER the registrar accepted, replayed
    /// verbatim by a protected refresh (TS 24.229 §5.1.1.4.2 a): the last
    /// received nonce and the last calculated response. `None` for a
    /// registration that carried no credentials.
    registration_auth: Option<RegistrationAuth>,
    /// The SMS service centre this SIM submits through, read from EF_SMSP at
    /// registration (`read_smsc`). `None` when the card has none or could
    /// not be read: submitting an SMS then fails with that reason, since the
    /// RP-DATA cannot be addressed without it (TS 24.011 §8.2.5.2).
    smsc: Option<sms_codec::PhoneNumber>,
    /// The USIM application's AID, as this registration selected it: what
    /// a later write to the SIM selects again without walking EF_DIR.
    usim_aid: Vec<u8>,
    /// The SIM's SMS counter (EF_SMSS), read only by the registration that
    /// asked for it ([`register_session_with`]): the line's first.
    sms_counter: SimSmsCounter,
}

/// The SIM's SMS counter as a registration found it: byte 1 of EF_SMSS, the
/// TP-MR of the last SMS-SUBMIT sent with this SIM (TS 31.102 §4.2.28,
/// TS 23.040 §9.2.3.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SimSmsCounter {
    /// Not asked for: only the line's first registration reads it.
    NotRead,
    /// The last TP-MR used.
    Last(u8),
    /// The card has no EF_SMSS: there is no counter to continue or save.
    Missing,
    /// The card could not be read; it may still be written later.
    Unreadable,
}

/// The cached `Authorization` header value of an accepted REGISTER. Holds
/// credential material, so it deliberately has no `Debug` and is never logged.
pub(crate) struct RegistrationAuth {
    pub(crate) authorization: String,
}

/// A de-REGISTER built by [`RegisteredSession::build_deregister`], with what
/// its answer is matched on.
#[derive(Debug, Clone)]
pub(crate) struct Deregister {
    pub(crate) message: String,
    call_id: String,
    cseq: u32,
    branch: String,
}

impl Deregister {
    /// Whether `resp` answers this very request: same Call-ID, this `CSeq`
    /// number with method REGISTER, and this `branch` in the top `Via`. The
    /// registration's other requests share its Call-ID, so the `CSeq` alone
    /// would let an OPTIONS or SUBSCRIBE answer stand in for it.
    pub(crate) fn answers(&self, resp: &SipResponse) -> bool {
        resp.header("Call-ID") == Some(self.call_id.as_str())
            && resp.header("CSeq").is_some_and(|value| {
                let mut parts = value.split_whitespace();
                parts.next().and_then(|n| n.parse::<u32>().ok()) == Some(self.cseq)
                    && parts
                        .next()
                        .is_some_and(|method| method.eq_ignore_ascii_case("REGISTER"))
                    && parts.next().is_none()
            })
            && resp.header("Via").is_some_and(|via| {
                via.split(',')
                    .next()
                    .unwrap_or("")
                    .split(';')
                    .skip(1)
                    .filter_map(|parameter| parameter.split_once('='))
                    .any(|(name, value)| {
                        name.trim().eq_ignore_ascii_case("branch") && value.trim() == self.branch
                    })
            })
    }

    /// The `CSeq` number it went out with.
    pub(crate) fn cseq(&self) -> u32 {
        self.cseq
    }

    /// Logs the registrar's final answer: whether the binding is gone, or is
    /// left to expire on its own.
    pub(crate) fn log_answer(&self, resp: &SipResponse) {
        if (200..300).contains(&resp.status) {
            tracing::info!(status = resp.status, cseq = self.cseq, "de-registered");
        } else {
            tracing::warn!(
                status = resp.status,
                reason = %resp.reason,
                cseq = self.cseq,
                "the registrar refused the de-registration; the binding is left to expire"
            );
        }
    }
}

/// The Gm security association a registration negotiated, kept together so
/// the echo below can neither outlive nor precede the SA it belongs to.
pub(crate) struct GmSa {
    pub(crate) endpoints: GmEndpoints,
    pub(crate) proposal: SaProposal,
    pub(crate) theirs: gm_ipsec::SecurityServerParams,
    /// The P-CSCF's `Security-Server` list, echoed verbatim. RFC 3329 §2.3.1
    /// has the client repeat it as `Security-Verify` on *every* request sent
    /// over the negotiated SA, not just the REGISTER that set it up; some
    /// P-CSCFs (MEO) answer `494 Security Agreement Required` otherwise.
    pub(crate) security_verify: String,
}

impl RegisteredSession {
    /// The lifetime the registrar granted this binding, in seconds.
    ///
    /// Falls back to `requested` when the response says nothing, which keeps
    /// behaviour identical on the networks in use today — every current
    /// carrier grants the hour that was asked for.
    pub(crate) fn granted_expires(&self, requested: u32) -> u32 {
        granted_expires(&self.headers, requested)
    }

    /// The identity to originate requests from, as a bare `user@host` (every
    /// caller wraps it as `sip:{}`).
    ///
    /// TS 24.229 requires an originating request to use a **registered public
    /// user identity**. We register with the IMSI-derived identity, which is
    /// legitimate for REGISTER but is not one of the IMPUs the network
    /// actually provisions for calls. Jio accepts it at registration and then
    /// fails anything it originates with `Q.850;cause=41 "temporary
    /// failure"`, routing the caller to an MSML announcement server for ~13s
    /// before answering `480` — a rejection that looks nothing like an
    /// identity problem (measured 2026-08-14).
    ///
    /// The registrar tells us the right identities in `P-Associated-URI` on
    /// the REGISTER `200 OK`; prefer the first `sip:` one. Falls back to the
    /// registration identity for networks that return none, which is what
    /// every carrier before this one did.
    pub(crate) fn origination_identity(&self) -> String {
        self.default_impu()
            .map(|impu| impu.trim_start_matches("sip:").to_string())
            .unwrap_or_else(|| self.public_uri.clone())
    }

    /// The SMS service centre read from the SIM at registration.
    pub(crate) fn smsc(&self) -> Option<&sms_codec::PhoneNumber> {
        self.smsc.as_ref()
    }

    /// The SIM's SMS counter, if this registration read it.
    pub(crate) fn sms_counter(&self) -> SimSmsCounter {
        self.sms_counter
    }

    /// The USIM application's AID this registration selected.
    pub(crate) fn usim_aid(&self) -> &[u8] {
        &self.usim_aid
    }

    /// `Security-Verify` to attach to requests sent over the Gm SA.
    pub(crate) fn security_verify(&self) -> Option<&str> {
        self.gm_state.as_ref().map(|g| g.security_verify.as_str())
    }

    /// First `sip:` `P-Associated-URI` from the REGISTER `200 OK`, scheme
    /// included (`sip:+1555…@ims…`). `None` if the registrar returned none.
    pub(crate) fn default_impu(&self) -> Option<String> {
        self.headers
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case("P-Associated-URI") && v.contains("sip:"))
            .and_then(|(_, v)| {
                let start = v.find('<')? + 1;
                let end = v.find('>')?;
                Some(v[start..end].to_string())
            })
    }

    /// The telephone identity the registrar returned for this binding.
    /// Never falls back to the IMSI-derived registration identity.
    pub(crate) fn associated_msisdn(&self) -> Option<String> {
        identity::associated_msisdn(&self.headers)
    }

    /// Our Gm **protected server port** (`port-s`) endpoint — where the
    /// network opens connections to deliver everything it originates
    /// (reg-event `NOTIFY`s, mobile-terminating `INVITE`s). `None` when the
    /// registration negotiated no Gm SA at all (`--sec-agree` off), in which
    /// case there is no such port and nothing can be delivered to us.
    /// See `sip_client::spawn_gm_server`.
    fn gm_server_addr(&self) -> Option<SocketAddr> {
        self.gm_state.as_ref().map(|g| g.endpoints.local_s)
    }

    /// The live client transport. `Err` only in the brief window inside
    /// `reconnect_transport`, or lastingly if a Gm-protected rebind there
    /// failed and was left failed rather than falling back to an unprotected
    /// connection — every caller here already treats that like any other
    /// transport failure (log and move on, or propagate via `?`).
    pub(crate) fn transport(&self) -> BridgeResult<&SipTransport> {
        self.transport
            .as_ref()
            .ok_or_else(|| BridgeError::Ims("client transport is not connected".into()))
    }

    pub(crate) fn transport_mut(&mut self) -> BridgeResult<&mut SipTransport> {
        self.transport
            .as_mut()
            .ok_or_else(|| BridgeError::Ims("client transport is not connected".into()))
    }

    /// Tear down any installed Gm IPsec state — a one-shot diagnostic CLI
    /// isn't a persistent registration, so kernel XFRM state would
    /// otherwise leak across repeated invocations.
    fn cleanup(&mut self) {
        if let Some(sa) = self.gm_state.take() {
            gm_ipsec::remove_gm_sas(&sa.endpoints, &sa.proposal, &sa.theirs, self.xfrm_proto);
        }
    }

    /// Re-establishes the client transport (the connection the initial
    /// REGISTER went out on) after it dies mid-registration — e.g. a NAT or
    /// the P-CSCF itself silently drops an idle TCP connection during a long
    /// call, where no SIP traffic crosses this leg until the closing `BYE`
    /// (media is a separate RTP path). Rebinds to the exact `port-c` local
    /// port and reconnects to the exact Gm-protected `remote_s` peer the
    /// original registration negotiated — the same recipe `register_session`
    /// uses right after installing the Gm SAs — so the still-live IPsec SA
    /// (its lifetime is independent of any one TCP connection) still applies
    /// to the new socket.
    ///
    /// Drops the old socket (after an abortive `force_close`) *before*
    /// attempting the rebind: the replacement reuses the exact same (local
    /// port, remote peer) pair, and TCP will not let two live sockets share
    /// one 4-tuple — `SO_REUSEADDR` only helps past `TIME_WAIT`, not a peer
    /// that is still open. This is why `transport` is briefly `None` here,
    /// and why the field is an `Option` at all.
    ///
    /// Connects plainly to `pcscf_addr` only if there is no Gm SA to reuse
    /// in the first place (`--sec-agree` off). If a Gm SA *is* active and
    /// the protected rebind itself fails, this returns `Err` rather than
    /// falling back to a plain connection — unlike `register_session`'s
    /// equivalent step, where that fallback is sound because the network
    /// hasn't committed to requiring protection yet. Once a Gm SA is
    /// active, a plain reconnect wouldn't match the installed XFRM policy's
    /// selector, so the P-CSCF would reject or silently drop whatever went
    /// out on it — worse than a clean, visible failure. `transport` stays
    /// `None` in that case; every caller already treats that identically to
    /// any other transport error, and the next scheduled renewal replaces
    /// the whole session (and its transport) with a fresh one anyway.
    ///
    /// Does not touch `inbound`'s reader threads — the caller must restart
    /// the client-reader half (`session::restart_client_reader`) once this
    /// returns `Ok`; the Gm protected-server-port listener is untouched by
    /// any of this; it is an independent socket the client transport dying
    /// does not affect.
    pub(crate) fn reconnect_transport(&mut self) -> BridgeResult<()> {
        if let Some(old) = self.transport.take() {
            old.force_close();
        }
        // No plain-connect fallback here if the Gm-protected rebind fails,
        // unlike `register_session`'s equivalent step: that fallback is only
        // sound *before* the network has committed to requiring protection
        // for this registration. Once a Gm SA is active, the P-CSCF expects
        // further requests protected under it — a plain reconnect to
        // `pcscf_addr` wouldn't match the installed XFRM policy's selector,
        // so it would either go out unprotected (a downgrade the network may
        // reject or silently drop) or simply not be delivered as intended.
        // Leaving `transport` `None` and propagating the error is honest:
        // every caller already treats it exactly like any other transport
        // failure, and the next scheduled renewal negotiates a fresh SA and
        // replaces this session (and its transport) wholesale.
        let new_transport = match self.gm_state.as_ref() {
            Some(sa) => SipTransport::connect_from(
                sa.endpoints.local_c.port(),
                sa.endpoints.remote_s,
                self.use_tcp,
            )?,
            None => SipTransport::connect(self.pcscf_addr, self.use_tcp)?,
        };
        self.local_addr = new_transport.local_addr()?;
        self.transport = Some(new_transport);
        Ok(())
    }

    /// Builds the REGISTER that ends this registration (`Expires: 0`, TS
    /// 24.229 §5.1.1.6), and takes the next REGISTER `CSeq` for it.
    ///
    /// It is the in-place refresh with a zero lifetime, and carries what that
    /// refresh carries: the same Request-URI, the cached `Authorization` (the
    /// last received nonce and the last calculated response, §5.1.1.6.1, as
    /// §5.1.1.4.2 a asks of a refresh), `P-Access-Network-Info`, and the
    /// `Security-Verify` echo of the SA it is sent under. It takes its `CSeq`
    /// from `registration_cseq`, not the shared `cseq`: a REGISTER that does
    /// not follow the last one on this Call-ID is out of order to the
    /// registrar (RFC 3261 §10.3 step 7).
    ///
    /// `answer` replaces the cached `Authorization` when the network
    /// challenged the first de-REGISTER: the SIM's answer, or its AUTS
    /// (§5.1.1.6.1 sends the UE back to §5.1.1.5.1).
    pub(crate) fn build_deregister(
        &mut self,
        cfg: &ImsRegisterConfig,
        answer: Option<&str>,
    ) -> Deregister {
        let cseq = self.registration_cseq;
        self.registration_cseq = self.registration_cseq.wrapping_add(1);
        let mut extra = vec![format!(
            "P-Access-Network-Info: {}",
            cfg.access_network_info
        )];
        extra.extend(
            sec_agree_headers(self.security_verify())
                .lines()
                .map(str::to_string),
        );
        let authorization = match answer {
            Some(answer) => Some(answer.to_string()),
            None => self
                .registration_auth
                .as_ref()
                .map(|auth| auth.authorization.clone()),
        };
        let branch = format!("z9hG4bK{}", random_hex(6));
        let message = build_register(&RegisterRequest {
            registrar_uri: &register_request_uri(
                self.pcscf_addr,
                &self.realm,
                cfg.register_uri_home_domain,
            ),
            public_uri: &self.public_uri,
            local_addr: self.local_addr,
            contact_addr: self.contact_addr,
            call_id: &self.call_id,
            from_tag: &self.from_tag,
            branch: &branch,
            cseq,
            expires: 0,
            transport: if self.use_tcp { "TCP" } else { "UDP" },
            authorization: authorization.as_deref(),
            extra_headers: &extra,
            imei: &self.imei,
        });
        Deregister {
            message,
            call_id: self.call_id.clone(),
            cseq,
            branch,
        }
    }

    /// Send the de-REGISTER ([`Self::build_deregister`]) and wait for its
    /// answer on this session's own connection. Best-effort: a failure is
    /// logged and the binding is left to expire.
    ///
    /// Only for a session with **no client reader** running (the inbound
    /// probe drops its readers first): a reader would take the answer off the
    /// connection, and this would wait out the transport's 5 s timeout for
    /// nothing. The agent's dispatch loop has one, and de-registers through
    /// its queue instead (`agent::stop::deregister`).
    pub(crate) fn unregister(&mut self, cfg: &ImsRegisterConfig) {
        let dereg = self.build_deregister(cfg, None);
        let Ok(transport) = self.transport_mut() else {
            tracing::warn!("cannot de-register: the client transport is not connected");
            return;
        };
        match transport.send_and_recv(&dereg.message) {
            Ok(resp) => dereg.log_answer(&resp),
            Err(e) => {
                tracing::warn!(error = %e, "de-registration failed; the binding is left to expire");
            }
        }
    }

    /// Send an out-of-dialog `OPTIONS` keepalive on the client connection and
    /// return the `CSeq` it went out with, so the caller can correlate the
    /// response back to it.
    ///
    /// **Fire-and-forget**: this uses `send`, not `send_and_recv`. The reader
    /// thread (`session::spawn_client_reader`) owns the read half of this
    /// socket; a second reader here would race it and corrupt SIP framing. The
    /// response is delivered through that thread to the dispatch loop's
    /// response arm, which matches it by `CSeq`. See specs/028-gm-tcp-reconnect
    /// R1 — this constraint is the whole reason the probe is asynchronous.
    pub(crate) fn send_gm_ping(&mut self) -> BridgeResult<u32> {
        let via_transport = if self.use_tcp { "TCP" } else { "UDP" };
        let request_uri = format_sip_addr(self.pcscf_addr);
        self.cseq = self.cseq.wrapping_add(1);
        let cseq = self.cseq;
        let branch = format!("z9hG4bK{}", random_hex(6));
        let options = build_options(&OptionsRequest {
            request_uri: &request_uri,
            local_addr: self.local_addr,
            transport: via_transport,
            public_uri: &self.public_uri,
            from_tag: &self.from_tag,
            call_id: &self.call_id,
            cseq,
            branch: &branch,
            security_verify: self.security_verify(),
        });
        self.transport_mut()?.send(&options)?;
        Ok(cseq)
    }
}

/// Current lifecycle state of a *persistent* IMS-AKA registration
/// (`specs/011-vowifi-sip-bridge` User Story 2's Agent A, which keeps
/// re-registering indefinitely) — distinct from `RegisterOutcome`, which
/// only reports a one-shot CLI transaction's final result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationState {
    Unregistered,
    Registering,
    Registered,
    Renewing,
    Failed,
}

/// Health of a registered line's Gm signaling connection, independent of the
/// registration state above. A registration can read `Registered` while its
/// Gm connection is silently dead — the exact failure
/// specs/028-gm-tcp-reconnect addresses.
///
/// `Up` is the default (not an `Unknown` variant): a registration that just
/// completed is itself a successful round trip, so treating a fresh line as
/// unknown would report a false degradation on every startup. `Failed` is
/// **not** terminal — the loop keeps retrying on backoff so a line can still
/// self-heal when the network recovers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GmConnectionState {
    /// The last liveness probe round-tripped, including the confirming probe
    /// after a reconnect.
    Up,
    /// A drop was detected; repair is in progress. `attempts` counts
    /// *consecutive* failures, reset to zero on any confirmed recovery.
    Reconnecting {
        since: std::time::SystemTime,
        attempts: u32,
    },
    /// Repair has been escalated to re-registration and that is also failing.
    Failed { since: std::time::SystemTime },
}

/// RFC 3339 in UTC for a log line or a status render, range-checked: a
/// hostile `Retry-After` can push a `SystemTime` past the last date jiff
/// represents (year 9999) without overflowing `SystemTime` itself (Greptile,
/// PR #130). Out of range, the raw unix seconds are shown instead.
pub(crate) fn rfc3339(t: std::time::SystemTime) -> String {
    jiff::Timestamp::try_from(t).map_or_else(
        |_| match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => format!("unix:{}", d.as_secs()),
            Err(e) => format!("unix:-{}", e.duration().as_secs()),
        },
        |ts| ts.to_string(),
    )
}

impl GmConnectionState {
    /// Whether the connection is currently healthy — the input `can_answer`
    /// and the metrics gauge both read.
    pub fn is_up(&self) -> bool {
        matches!(self, GmConnectionState::Up)
    }

    /// Wire/CLI rendering: `up`, `reconnecting since <ts> (attempt N)`, or
    /// `failed since <ts>`. Timestamps are RFC 3339 in UTC.
    pub fn render(&self) -> String {
        let ts = rfc3339;
        match self {
            GmConnectionState::Up => "up".to_string(),
            GmConnectionState::Reconnecting { since, attempts } => {
                format!("reconnecting since {} (attempt {})", ts(*since), attempts)
            }
            GmConnectionState::Failed { since } => {
                format!("failed since {}", ts(*since))
            }
        }
    }
}

/// Health of this line's reg-event subscription (specs/090 FR-020): reported
/// beside the registration and the Gm connection, and an input to neither —
/// a subscription can fail while the registration and transport are fine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SubscriptionHealth {
    /// No SUBSCRIBE has been sent yet.
    #[default]
    None,
    /// Sent, and possibly accepted, but no NOTIFY yet: only a NOTIFY confirms
    /// a subscription.
    Pending { since: std::time::SystemTime },
    /// A NOTIFY arrived in the subscription dialog. `expires_at` is `None`
    /// until the network states a lifetime.
    Confirmed {
        expires_at: Option<std::time::SystemTime>,
    },
    /// The last subscription failed; `retry_at` is when the next one goes out,
    /// if one is scheduled.
    Unconfirmed {
        since: std::time::SystemTime,
        retry_at: Option<std::time::SystemTime>,
    },
    /// The network refused the reg event package for this registration.
    Stopped { reason: String },
}

impl SubscriptionHealth {
    /// Wire/CLI rendering (`specs/090-reg-event-subscription-tracking/contracts/control.md`).
    /// Timestamps are RFC 3339 in UTC, as in [`GmConnectionState::render`].
    pub fn render(&self) -> String {
        let ts = rfc3339;
        match self {
            SubscriptionHealth::None => "none".to_string(),
            SubscriptionHealth::Pending { since } => format!("pending since {}", ts(*since)),
            SubscriptionHealth::Confirmed {
                expires_at: Some(e),
            } => format!("confirmed, expires {}", ts(*e)),
            SubscriptionHealth::Confirmed { expires_at: None } => "confirmed".to_string(),
            SubscriptionHealth::Unconfirmed { since, retry_at } => match retry_at {
                Some(r) => format!("unconfirmed since {}; retry at {}", ts(*since), ts(*r)),
                None => format!("unconfirmed since {}", ts(*since)),
            },
            SubscriptionHealth::Stopped { reason } => {
                format!("stopped until next registration ({reason})")
            }
        }
    }
}

/// Which P-CSCF a line is using and which it is avoiding (specs/091 FR-020),
/// as the status listener reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PcscfSnapshot {
    /// The P-CSCF the line is registered through, or is attempting.
    pub active: Option<std::net::IpAddr>,
    /// Candidates in selection order.
    pub pool: Vec<std::net::IpAddr>,
    /// Addresses currently marked unavailable, with the end of each mark.
    pub unavailable: Vec<(std::net::IpAddr, std::time::SystemTime)>,
}

/// Snapshot of Agent A's registration health, per
/// `specs/011-vowifi-sip-bridge/data-model.md`'s "VoWiFi Line Registration"
/// entity — what FR-008/User Story 3's status reporting needs.
#[derive(Debug, Clone)]
pub struct RegistrationStatus {
    pub state: RegistrationState,
    pub registered_at: Option<std::time::SystemTime>,
    pub expires_at: Option<std::time::SystemTime>,
    pub last_failure: Option<(std::time::SystemTime, String)>,
    /// Own telephone number from an accepted REGISTER's `P-Associated-URI`.
    /// In-memory only; exported to the web UI through agent details.
    pub msisdn: Option<String>,
    // The health inputs the dispatch loop keeps current so the status listener
    // can answer `can_answer`/`blocked_reason` (`ims::lifecycle::ServiceHealth`)
    // without touching the modem itself. In-memory only — `render_status`
    // persists just the four fields above, so these carry sensible defaults on
    // a status read from disk.
    /// Whether the network attachment underneath the registration is up. The
    /// Wi-Fi path has no such attachment, so it is left `true` (its default)
    /// and health then turns only on `registered`/`busy`.
    pub attached: bool,
    /// Whether a call is in progress.
    pub busy: bool,
    /// Whether the telephone-side half holds the PBX registration the outbound
    /// bridge leg needs. Left `true` on the Wi-Fi path (not tracked there).
    pub pbx_registered: bool,
    /// Maintenance currently held back for a call, if any — reported so a
    /// deferral reads as deliberate rather than as a stall.
    pub deferred_maintenance: Option<crate::ims::lifecycle::Maintenance>,
    /// Health of the Gm signaling connection underneath the registration.
    /// In-memory only, like the health inputs above — `render_status`
    /// persists only the first four fields, so a status read from disk
    /// carries the `Up` default. See [`GmConnectionState`].
    pub gm_connection: GmConnectionState,
    /// When a reg-event `rejected` cooldown ends and the next registration
    /// attempt goes out (specs/089 FR-017); `None` when none is running.
    /// In-memory only, like `gm_connection`.
    pub rejected_until: Option<std::time::SystemTime>,
    /// The reg-event subscription's health (specs/090 FR-020). In-memory only,
    /// like `gm_connection`, and not an input to [`Self::health`].
    pub reg_subscription: SubscriptionHealth,
    /// The most recent subscription failure and when it happened. Kept after a
    /// later success, so the last thing that went wrong stays visible.
    pub reg_subscription_last_failure: Option<(std::time::SystemTime, String)>,
    /// The line's P-CSCF choice (specs/091 FR-020). In-memory only, like
    /// `reg_subscription`, and not an input to [`Self::health`].
    pub pcscf: PcscfSnapshot,
    /// How the registration is being refreshed and how the last refresh went
    /// (specs/123). In-memory only, like `pcscf`.
    pub refresh: RefreshSnapshot,
}

/// What `vowifi-status` and `volte-status` show of the registration refresh.
#[derive(Debug, Clone, Default)]
pub struct RefreshSnapshot {
    /// The next cycle re-registers in full instead of refreshing in place,
    /// after repeated rejections of the in-place refresh.
    pub fallback: bool,
    /// Final error answers to in-place refreshes since the last accepted one.
    pub rejections: u32,
    /// The latest refresh outcome and when it happened: `ok`, `rejected 403`,
    /// `timeout`, `error`.
    pub last: Option<(std::time::SystemTime, String)>,
}

impl Default for RegistrationStatus {
    fn default() -> Self {
        Self {
            state: RegistrationState::Unregistered,
            registered_at: None,
            expires_at: None,
            last_failure: None,
            msisdn: None,
            attached: true,
            busy: false,
            pbx_registered: true,
            deferred_maintenance: None,
            gm_connection: GmConnectionState::Up,
            rejected_until: None,
            reg_subscription: SubscriptionHealth::None,
            reg_subscription_last_failure: None,
            pcscf: PcscfSnapshot::default(),
            refresh: RefreshSnapshot::default(),
        }
    }
}

impl RegistrationStatus {
    /// The [`ServiceHealth`](crate::ims::lifecycle::ServiceHealth) this snapshot
    /// implies — the single derivation the status listener answers a
    /// `can_answer`/`blocked_reason` query from, so what a `volte-status` caller
    /// reads agrees by construction with the admission the dispatch loop
    /// applies. `registered` is *only* the `Registered` state: `Renewing` or
    /// `Failed` cannot answer, which is the honest answer even mid-renewal.
    pub fn health(&self) -> crate::ims::lifecycle::ServiceHealth {
        self.health_at(std::time::SystemTime::now())
    }

    /// [`Self::health`] with the clock injected, so expiry is testable without
    /// waiting an hour.
    ///
    /// This is where `expires_at` finally gets *consulted*. It was recorded
    /// from the first release and read by nothing: the 2026-08-16 status output
    /// printed an expiry two and three-quarter hours in the past directly above
    /// `can_answer: true`, because no code compared the two.
    pub fn health_at(&self, now: std::time::SystemTime) -> crate::ims::lifecycle::ServiceHealth {
        crate::ims::lifecycle::ServiceHealth {
            registered: self.state == RegistrationState::Registered,
            registration_expired: self.expires_at.is_some_and(|e| now >= e),
            attached: self.attached,
            pbx_registered: self.pbx_registered,
            gm_connection_up: self.gm_connection.is_up(),
            busy: self.busy,
            deferred: self.deferred_maintenance,
        }
    }
}

/// The registration lifetime the network actually granted.
///
/// A registrar may grant less than was requested, and renewing on the requested
/// value would then leave a window where the binding has lapsed but we still
/// believe it is live. Prefers the `Expires` header, falls back to `Contact`'s
/// `expires=` parameter, then to what was asked for.
pub fn granted_expires(headers: &[(String, String)], requested: u32) -> u32 {
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("expires") {
            if let Ok(v) = value.trim().parse::<u32>() {
                return v;
            }
        }
    }
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("contact") {
            if let Some(rest) = value.to_ascii_lowercase().find("expires=").map(|i| i + 8) {
                let tail: String = value[rest..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(v) = tail.parse::<u32>() {
                    return v;
                }
            }
        }
    }
    requested
}

/// How far before expiry to refresh the registration-event subscription, for
/// a subscription of `granted` seconds: the preferred margin, scaled down to
/// half the lifetime so a short grant is not "due" on every idle poll.
///
/// The registration itself follows [`registration_refresh_offset`] instead.
/// Pure and clock-free so the schedule is testable.
pub fn renewal_headroom_for(
    granted: std::time::Duration,
    preferred: std::time::Duration,
) -> std::time::Duration {
    preferred.min(granted / 2)
}

/// Refresh starts are never closer together than this, whatever the grant.
pub const REFRESH_FLOOR: std::time::Duration = std::time::Duration::from_secs(60);

/// How long after a registration was granted its refresh falls due
/// (TS 24.229 5.1.1.4.1): 600s before expiry when the grant is longer than
/// 1200s, half the grant otherwise. Never earlier than [`REFRESH_FLOOR`], so a
/// registrar granting a few seconds cannot make the agent refresh in a loop;
/// such a binding may lapse before its refresh (see [`refresh_floor_applies`]).
///
/// Pure and clock-free so the schedule is testable.
pub fn registration_refresh_offset(granted: std::time::Duration) -> std::time::Duration {
    const LEAD: std::time::Duration = std::time::Duration::from_secs(600);
    const HALF_LIFE_LIMIT: std::time::Duration = std::time::Duration::from_secs(1200);
    let standard = if granted > HALF_LIFE_LIMIT {
        granted - LEAD
    } else {
        granted / 2
    };
    standard.max(REFRESH_FLOOR)
}

/// Whether [`REFRESH_FLOOR`] overrides the standard schedule for this grant,
/// i.e. half the grant would be under the floor. Callers log a warning.
pub fn refresh_floor_applies(granted: std::time::Duration) -> bool {
    granted < REFRESH_FLOOR * 2
}

/// Logs a warning when [`REFRESH_FLOOR`] overrides the standard schedule for
/// a freshly granted lifetime: the binding may lapse before its refresh.
pub fn warn_if_short_grant(granted_secs: u32) {
    let granted = std::time::Duration::from_secs(granted_secs as u64);
    if refresh_floor_applies(granted) {
        tracing::warn!(
            granted_secs,
            refresh_floor_secs = REFRESH_FLOOR.as_secs(),
            "registrar granted a very short lifetime; refreshing at the floor, the binding may lapse first"
        );
    }
}

/// Whether a registration granted at `registered_at` and expiring at
/// `expires_at` should be refreshed *now*. When `registered_at` is unknown the
/// grant is assumed to have been [`DEFAULT_EXPIRES`].
pub fn registration_refresh_due(
    now: std::time::SystemTime,
    registered_at: Option<std::time::SystemTime>,
    expires_at: std::time::SystemTime,
) -> bool {
    let assumed = std::time::Duration::from_secs(DEFAULT_EXPIRES as u64);
    let registered_at = registered_at
        .or_else(|| expires_at.checked_sub(assumed))
        .unwrap_or(std::time::UNIX_EPOCH);
    let granted = expires_at
        .duration_since(registered_at)
        .unwrap_or(std::time::Duration::ZERO);
    match registered_at.checked_add(registration_refresh_offset(granted)) {
        Some(refresh_at) => now >= refresh_at,
        None => true,
    }
}

/// Run the IMS-AKA REGISTER flow to completion (one challenge/response
/// round, plus up to `MAX_RESYNC_ATTEMPTS` AKA resyncs) and report the
/// final SIP status.
pub fn run_register(cfg: &ImsRegisterConfig) -> BridgeResult<RegisterOutcome> {
    let mut session = register_session(cfg)?;
    session.cleanup();
    match session.status {
        200 => Ok(RegisterOutcome::Success {
            status: session.status,
            headers: session.headers,
        }),
        _ => Ok(RegisterOutcome::Rejected {
            status: session.status,
            reason: session.reason,
        }),
    }
}

/// How long to wait between attempts to open a modem line's serial port.
const MODEM_OPEN_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// How long to keep waiting before giving up on it.
///
/// Bounded, unlike Agent B's control-channel bind: the conflict this waits out
/// is one EAP-AKA exchange, which takes seconds. A genuinely wrong or missing
/// port must still surface as an error rather than hanging the agent forever.
///
/// `pub(crate)` so `ims::agent::watchdog`'s budget-derivation test can recompute
/// the renewal worst case from the real constants rather than a copy of them.
pub(crate) const MODEM_OPEN_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Opens the modem's serial port, waiting out a transient exclusive-open
/// conflict with `vowifi-usim-bridge`.
///
/// `serialport` opens exclusively, so only one of the two can hold the port at
/// a time — but neither holds it for long, which is why waiting is the whole
/// fix and nothing more elaborate is warranted:
///
/// - the usim bridge opens it lazily on vpcd Power On and **drops it on Power
///   Off** (`SessionState::Unpowered` owns no `AtCommander`), so charon has it
///   only across an EAP-AKA exchange;
/// - this transport is a local of `register_session` and is **not** stored in
///   `RegisteredSession`, so it is dropped when the REGISTER exchange returns —
///   seconds, once per registration refresh, not for the session's lifetime.
///
/// Verified on a live two-line deployment: with both lines registered and
/// stable, nothing at all held `/dev/ttyUSB0`. So the contention is a brief,
/// occasional overlap and a bounded wait resolves it completely.
///
/// This matters because it rules out the tempting redesign of routing IMS-AKA
/// through pcscd's vpcd slot the way charon does. There is no long-lived hold
/// to eliminate, and sharing one virtual card between charon's EAP and this
/// registration would introduce genuinely concurrent access to card state
/// (selected AID), requiring every SELECT+AUTHENTICATE to become transactional
/// — real risk in the one path that must work, for no gain.
///
/// Losing the race used to fail the agent outright, whereupon the supervisor
/// restarted it five seconds later: the entire IMS session torn down and
/// rebuilt over a conflict that clears on its own in seconds. Observed live as
/// `failed to open serial /dev/ttyUSB0: Unable to acquire exclusive lock`,
/// crash-looping until it happened to win a race.
///
/// Only an error `wait_reason` gives a reason for is waited out, and the
/// reason is what the wait logs ([`modem_wait_reason`] in production). A port
/// whose modem did not answer its sync (#237, [`BridgeError::PortOutOfStep`])
/// is not another holder, and retrying it would cost a full sync bound per
/// attempt; nor is a port a stuck worker of this process holds (#261).
///
/// The wait is measured on the clock against a deadline, not as the sum of
/// its sleeps: an attempt can itself take up to the open's sync bound.
///
/// Generic over open, the clock and sleep so the policy is testable without a
/// serial port or a real clock.
fn open_modem_waiting<T, E: std::fmt::Display>(
    port: &str,
    max_wait: std::time::Duration,
    interval: std::time::Duration,
    mut open: impl FnMut() -> Result<T, E>,
    wait_reason: impl Fn(&E) -> Option<&'static str>,
    mut now: impl FnMut() -> std::time::Instant,
    mut sleep: impl FnMut(std::time::Duration),
) -> Result<T, E> {
    let started = now();
    let deadline = started + max_wait;
    let mut retried = false;
    loop {
        match open() {
            Ok(opened) => {
                if retried {
                    tracing::info!(
                        port = %port,
                        waited_secs = (now() - started).as_secs(),
                        "modem serial acquired after waiting out a conflicting holder"
                    );
                }
                return Ok(opened);
            }
            Err(e) => {
                let Some(reason) = wait_reason(&e) else {
                    return Err(e);
                };
                if now() >= deadline {
                    return Err(e);
                }
                if !retried {
                    tracing::warn!(port = %port, error = %e, "{reason}");
                }
                retried = true;
                sleep(interval);
            }
        }
    }
}

/// [`open_card`] with one bounded open of a modem's port instead of the wait
/// for a held or missing one: an agent's full registration, which waited for
/// the port off its loop first ([`wait_for_modem_port`], #261). A port taken
/// again in between fails at once, as `PortBusy` or `PortMissing`, and the
/// agent goes back to waiting in the background. A card-reader line opens its
/// card exactly as [`open_card`] does.
pub(crate) fn open_card_without_waiting(cfg: &ImsRegisterConfig) -> BridgeResult<OpenedCard> {
    open_card_with(cfg, || AtCommander::open(&cfg.modem_port))
}

/// Waits for a modem line's port to open, as [`open_card`] does, and closes
/// it again (#261 defect 3). Runs on a thread of its own before a full
/// registration, so the agent's loop keeps serving calls while the port is
/// held by `vowifi-usim-bridge`, the SMS sweep, or is missing for a moment;
/// the registration's own open, which does not wait
/// ([`open_card_without_waiting`]), then normally finds it free.
pub(crate) fn wait_for_modem_port(cfg: &ImsRegisterConfig) -> BridgeResult<()> {
    open_modem_waiting(
        &cfg.modem_port.to_string_lossy(),
        MODEM_OPEN_MAX_WAIT,
        MODEM_OPEN_RETRY_INTERVAL,
        || AtCommander::open(&cfg.modem_port),
        modem_wait_reason,
        std::time::Instant::now,
        std::thread::sleep,
    )
    .map(drop)
}

/// How long the loop waits for [`wait_for_modem_port`] before it gives up on
/// it: the whole wait, plus a last attempt begun just before its end, which
/// takes at most its bounded device open and its sync (#239, #237).
pub(crate) const MODEM_PORT_WAIT_BOUND: std::time::Duration = std::time::Duration::from_secs(
    MODEM_OPEN_MAX_WAIT.as_secs()
        + 2 * (crate::modules::at_commander::DEFAULT_TIMEOUT.as_secs()
            + crate::modules::at_commander::WORKER_GRACE.as_secs()),
);

/// Why a failed open of a modem port is worth waiting out, in the words the
/// wait logs, or `None` when waiting cannot free it: the modem did not come
/// into step (#237, #239), or a stuck worker of this process holds the port
/// (#261). Only a lock held by another process is blamed on
/// `vowifi-usim-bridge`.
fn modem_wait_reason(e: &BridgeError) -> Option<&'static str> {
    match e {
        e if e.is_port_out_of_step() => None,
        BridgeError::PortBusy(_) => {
            Some("modem serial busy (vowifi-usim-bridge is probably mid-EAP); waiting")
        }
        BridgeError::PortMissing(_) => Some("modem serial port is missing; waiting for it"),
        _ => Some("modem serial could not be opened; waiting"),
    }
}

/// The SIM, opened, plus the identities read alongside it. A modem line's USIM
/// application is selected at open. A card-reader line's is not: it selects
/// the USIM inside each AKA's own PC/SC transaction
/// (`PcscTransport::authenticate_usim`), because another program sharing the
/// card could re-select in between (#232).
pub(crate) struct OpenedCard {
    pub(crate) card: Box<dyn ApduTransport>,
    pub(crate) imsi: String,
    pub(crate) imei: String,
    /// How long opening the card took, for the AKA timing line.
    pub(crate) opened: OpenTimings,
    /// The USIM application's AID, read from EF_DIR (on a card-reader line
    /// by `PcscTransport::connect`'s probe).
    pub(crate) aid: Vec<u8>,
}

/// How long [`open_card`] took, logged with each AKA run's own time
/// ([`log_aka_timings`], #237).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OpenTimings {
    /// Opening the port or reader (a modem's includes its sync) and reading
    /// the identities.
    pub(crate) open: std::time::Duration,
    /// A modem's EF_DIR walk plus SELECT. `None` on a card-reader line, which
    /// selects inside each AKA.
    pub(crate) select: Option<std::time::Duration>,
}

/// One debug line per AKA run: how long the card took to open, to select the
/// USIM, and to answer the challenge, and how it answered. The data for
/// judging the AKA budget (`usim::AKA_RESPONSE_BUDGET`) on a real SIM.
pub(crate) fn log_aka_timings(
    opened: &OpenTimings,
    aka: std::time::Duration,
    outcome: &BridgeResult<AkaResult>,
) {
    let outcome = match outcome {
        Ok(AkaResult::Success { .. }) => "success",
        Ok(AkaResult::SyncFailure { .. }) => "sync-failure",
        Err(_) => "error",
    };
    tracing::debug!(
        open_ms = opened.open.as_millis() as u64,
        select_ms = opened.select.map(|d| d.as_millis() as u64),
        authenticate_ms = aka.as_millis() as u64,
        outcome,
        "SIM challenge timings"
    );
}

/// Opens the line's SIM, whichever way it is reached. On a modem line it also
/// selects the USIM; a card-reader line selects inside each AKA instead (see
/// [`OpenedCard`]). The initial registration and the de-registration on stop
/// start here; a refresh's re-authentication uses [`open_card_for_reauth`].
///
/// A modem's port is opened waiting out another holder for up to
/// [`MODEM_OPEN_MAX_WAIT`] (and a missing node with it).
pub(crate) fn open_card(cfg: &ImsRegisterConfig) -> BridgeResult<OpenedCard> {
    open_card_with(cfg, || {
        open_modem_waiting(
            &cfg.modem_port.to_string_lossy(),
            MODEM_OPEN_MAX_WAIT,
            MODEM_OPEN_RETRY_INTERVAL,
            || AtCommander::open(&cfg.modem_port),
            modem_wait_reason,
            std::time::Instant::now,
            std::thread::sleep,
        )
    })
}

/// [`open_card`] for a refresh's re-authentication, which runs off the
/// dispatch loop and does its own waiting (specs/170): the same challenge is
/// put to the SIM again every few seconds while it is out of reach, and the
/// line then checks it on a backoff. So a modem's port is opened once, with
/// no wait of its own, and a modem that answers but whose SIM is not ready yet
/// (typically for a few seconds after the modem was re-attached) is
/// [`BridgeError::SimNotReady`], out of reach like a missing port. A
/// card-reader line opens its card exactly as [`open_card`] does.
pub(crate) fn open_card_for_reauth(cfg: &ImsRegisterConfig) -> BridgeResult<OpenedCard> {
    open_card_with(cfg, || {
        let mut at = AtCommander::open(&cfg.modem_port)?;
        require_sim_ready(&mut at)?;
        Ok(at)
    })
}

/// `Err(SimNotReady)` unless the modem reports its SIM ready (`AT+CPIN?` is
/// `READY`). An error reply to the query (`+CME ERROR: 10`, SIM not inserted;
/// `14`, SIM busy) is the SIM not being ready too. A failure to talk to the
/// modem at all keeps its own error.
fn require_sim_ready(at: &mut AtCommander) -> BridgeResult<()> {
    let status = match at.send_command("AT+CPIN?")? {
        crate::modules::at_commander::AtResponse::Ok(lines) => lines
            .iter()
            .find_map(|l| l.strip_prefix("+CPIN:").map(|s| s.trim().to_string()))
            .unwrap_or_else(|| "no status in the reply".to_string()),
        crate::modules::at_commander::AtResponse::Error(e)
        | crate::modules::at_commander::AtResponse::CmeError(_, e) => e,
    };
    if status == "READY" {
        return Ok(());
    }
    Err(BridgeError::SimNotReady(format!(
        "the modem's SIM is not ready: {status}"
    )))
}

/// [`open_card`]'s body, with the modem line's port opened by `open_modem`.
fn open_card_with(
    cfg: &ImsRegisterConfig,
    open_modem: impl FnOnce() -> BridgeResult<AtCommander>,
) -> BridgeResult<OpenedCard> {
    let started = std::time::Instant::now();
    // A pcsc_reader line's SIM sits in a real PC/SC reader, not the modem at
    // `modem_port` (specs/023-omnikey-pcsc-vowifi). Only one `AtCommander` is
    // ever opened on `modem_port` per call — it must serve both the
    // AT+CIMI/AT+CGSN fallback reads below and the AUTHENTICATE/SELECT APDU
    // traffic later, since `serialport`'s exclusive-open means a second
    // handle on the same tty would fail outright.
    let mut card: Box<dyn ApduTransport>;
    let imsi: String;
    let imei: String;
    let reader_aid: Option<Vec<u8>>;
    if cfg.pcsc_reader {
        // Config validation guarantees both are set for a pcsc_reader
        // line — there is no modem to fall back to AT+CIMI/AT+CGSN, and
        // discovery auto-generates an imei when none is overridden.
        imsi = cfg.imsi.clone().ok_or_else(|| {
            BridgeError::Ims("pcsc_reader line has no imsi_override configured".into())
        })?;
        imei = cfg.imei.clone().ok_or_else(|| {
            BridgeError::Ims("pcsc_reader line has no imei (expected one to be auto-generated at discovery time)".into())
        })?;
        // Matches against the card's own EF_IMSI rather than picking "the
        // first reader" — with more than one pcsc_reader line configured,
        // that would authenticate every line as whichever subscriber
        // happened to be plugged into the first reader pcscd lists.
        let reader = PcscTransport::connect(&imsi)?;
        reader_aid = Some(reader.aid().to_vec());
        card = Box::new(reader);
    } else {
        let mut at = open_modem()?;
        imsi = match &cfg.imsi {
            Some(imsi) => imsi.clone(),
            None => at.query_imsi()?,
        };
        imei = match &cfg.imei {
            Some(imei) => imei.clone(),
            None => at.query_imei()?,
        };
        card = Box::new(at);
        reader_aid = None;
    }
    tracing::info!(imsi = %imsi, "read IMSI from SIM");
    tracing::info!(imei = %imei, "read IMEI from modem");

    let open = started.elapsed();

    let mut select = None;
    let aid = match reader_aid {
        // A card-reader line found its USIM AID while identifying the card
        // and selects it inside each transaction that needs it (AKA, the SMS
        // reads and writes); selecting it here, outside one, would protect
        // nothing.
        Some(aid) => aid,
        None => {
            let selecting = std::time::Instant::now();
            let aid = usim::discover_usim_aid(card.as_mut())?;
            usim::select_usim(card.as_mut(), &aid)?;
            select = Some(selecting.elapsed());
            tracing::info!(aid = %aid.iter().map(|b| format!("{b:02X}")).collect::<String>(), "selected USIM application");
            aid
        }
    };

    Ok(OpenedCard {
        card,
        imsi,
        imei,
        opened: OpenTimings { open, select },
        aid,
    })
}

/// The SIM's SMS service centre (EF_SMSP, see `usim::read_smsp_record`).
/// Best-effort: a card without one, or a read that fails, only costs this
/// line the ability to *send* SMS, so it is logged and registration goes on.
fn read_smsc(card: &mut dyn ApduTransport) -> Option<sms_codec::PhoneNumber> {
    match usim::read_smsp_record(card) {
        Ok(Some(record)) => {
            let smsc = sms_codec::smsc_from_smsp_record(&record);
            match &smsc {
                Some(number) => {
                    tracing::info!(smsc = %number, "read the SMS service centre from the SIM")
                }
                None => tracing::warn!(
                    "the SIM's EF_SMSP holds no service-centre address; this line cannot send SMS"
                ),
            }
            smsc
        }
        Ok(None) => {
            tracing::warn!("the SIM has no EF_SMSP record; this line cannot send SMS");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not read EF_SMSP from the SIM; this line cannot send SMS");
            None
        }
    }
}

/// Runs the SIM's AKA on a challenge: the nonce is RAND followed by AUTN,
/// base64-encoded (RFC 3310 §3.2).
pub(crate) fn run_aka(
    card: &mut dyn ApduTransport,
    challenge: &sip_client::DigestChallenge,
) -> BridgeResult<AkaResult> {
    let nonce_bytes =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &challenge.nonce)
            .map_err(|e| BridgeError::Ims(format!("nonce is not valid base64: {e}")))?;
    if nonce_bytes.len() < 32 {
        return Err(BridgeError::Ims(format!(
            "nonce too short for RAND+AUTN: {} bytes",
            nonce_bytes.len()
        )));
    }
    let mut rand_arr = [0u8; 16];
    let mut autn_arr = [0u8; 16];
    rand_arr.copy_from_slice(&nonce_bytes[0..16]);
    autn_arr.copy_from_slice(&nonce_bytes[16..32]);
    card.authenticate_usim(&rand_arr, &autn_arr)
}

/// The last TP-MR used with this SIM (EF_SMSS, see `usim::read_last_tp_mr`).
/// Best-effort like [`read_smsc`]: without it the line numbers its SMS from a
/// random start.
fn read_sms_counter(card: &mut dyn ApduTransport) -> SimSmsCounter {
    match usim::read_last_tp_mr(card) {
        Ok(Some(last)) => {
            tracing::info!(
                last_tp_mr = last,
                "read the SMS counter (last TP-MR) from the SIM"
            );
            SimSmsCounter::Last(last)
        }
        Ok(None) => {
            tracing::warn!(
                "the SIM has no EF_SMSS; this line numbers its SMS from a random TP-MR and saves none"
            );
            SimSmsCounter::Missing
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "could not read the SMS counter (EF_SMSS) from the SIM; this line numbers its SMS \
                 from a random TP-MR"
            );
            SimSmsCounter::Unreadable
        }
    }
}

/// Writes `last_used` to this line's SIM as the last TP-MR used (EF_SMSS),
/// opening the card the way a registration does: the modem's `AT+CSIM`,
/// waiting out another holder of its port as [`open_card`] does, or the
/// line's PC/SC reader. `aid` is the USIM application to select (from
/// [`RegisteredSession::usim_aid`]). `Err` when the card could not be
/// reached; a refusal by the card is `CardWrite::Refused`.
pub(crate) fn write_sms_counter(
    cfg: &ImsRegisterConfig,
    aid: &[u8],
    last_used: u8,
) -> BridgeResult<usim::CardWrite> {
    let mut card: Box<dyn ApduTransport> = if cfg.pcsc_reader {
        let imsi = cfg.imsi.as_deref().ok_or_else(|| {
            BridgeError::Ims("pcsc_reader line has no imsi_override configured".into())
        })?;
        Box::new(PcscTransport::connect(imsi)?)
    } else {
        Box::new(open_modem_waiting(
            &cfg.modem_port.to_string_lossy(),
            MODEM_OPEN_MAX_WAIT,
            MODEM_OPEN_RETRY_INTERVAL,
            || AtCommander::open(&cfg.modem_port),
            modem_wait_reason,
            std::time::Instant::now,
            std::thread::sleep,
        )?)
    };
    let mut outcome = None;
    card.atomically(&mut |t| {
        usim::select_usim(t, aid)?;
        outcome = Some(usim::write_last_tp_mr(t, last_used)?);
        Ok(())
    })?;
    outcome.ok_or_else(|| BridgeError::Ims("the SIM write did not run".into()))
}

/// Reads the SIM's SMS service centre and, when `read_counter`, its SMS
/// counter, in one card transaction. Best-effort: a card that cannot be
/// reached leaves the line unable to send SMS, logged, and registration
/// goes on.
fn read_sim_sms_settings(
    card: &mut dyn ApduTransport,
    aid: &[u8],
    read_counter: bool,
) -> (Option<sms_codec::PhoneNumber>, SimSmsCounter) {
    // SELECT-then-READ: one card transaction on a shared PC/SC reader, so
    // charon's EAP cannot select another file in between. The USIM is
    // selected inside it too: a card-reader line does not keep it selected
    // between transactions (#232).
    let mut smsc = None;
    let mut sms_counter = SimSmsCounter::NotRead;
    let read = card.atomically(&mut |t| {
        usim::select_usim(t, aid)?;
        smsc = read_smsc(t);
        if read_counter {
            // Start the second read from a freshly selected USIM, as the
            // post-send write does: an EC25 wedges its SIM and AT port when
            // EF_SMSS is selected straight after the EF_SMSP READ RECORD
            // (#254).
            usim::select_usim(t, aid)?;
            sms_counter = read_sms_counter(t);
        }
        Ok(())
    });
    if let Err(e) = read {
        tracing::warn!(error = %e, "could not reach the SIM to read its SMS settings; this line cannot send SMS");
        if read_counter {
            sms_counter = SimSmsCounter::Unreadable;
        }
    }
    (smsc, sms_counter)
}

pub(crate) fn register_session(cfg: &ImsRegisterConfig) -> BridgeResult<RegisteredSession> {
    register_session_with(cfg, false)
}

/// [`register_session`], also reading the SIM's SMS counter (EF_SMSS) when
/// `read_sms_counter`: the line's first registration does, so the counter is
/// read once per line start and never again over the line's own writes.
pub(crate) fn register_session_with(
    cfg: &ImsRegisterConfig,
    read_sms_counter: bool,
) -> BridgeResult<RegisteredSession> {
    register_session_opening(cfg, read_sms_counter, open_card)
}

/// [`register_session_with`], opening the SIM with `open`: [`open_card`], or
/// [`open_card_without_waiting`] for a full registration whose port the agent
/// has already waited for off its loop (#261).
pub(crate) fn register_session_opening(
    cfg: &ImsRegisterConfig,
    read_sms_counter: bool,
    open: fn(&ImsRegisterConfig) -> BridgeResult<OpenedCard>,
) -> BridgeResult<RegisteredSession> {
    let OpenedCard {
        mut card,
        imsi,
        imei,
        opened,
        aid,
    } = open(cfg)?;
    let (smsc, sms_counter) = read_sim_sms_settings(card.as_mut(), &aid, read_sms_counter);

    let realm = format!("ims.mnc{}.mcc{}.3gppnetwork.org", cfg.mnc, cfg.mcc);
    // The IMPI (private identity) — always IMSI-based per TS 33.203,
    // regardless of --msisdn. Used only for the Authorization header's
    // username and the digest HA1 computation, never for To/From/Contact.
    let impi_uri = format!("{imsi}@{realm}");
    // The Public User Identity used in To/From/Contact: either the
    // IMSI-derived temporary IMPU (default, works on Airtel) or an
    // MSISDN-based IMPU if --msisdn is given (testing whether a network's
    // HSS is pickier about binding a Contact to the private identity).
    let public_uri = match &cfg.msisdn {
        Some(msisdn) => format!("{msisdn}@{realm}"),
        None => impi_uri.clone(),
    };
    let pcscf: SocketAddr = SocketAddr::new(cfg.pcscf_addr, cfg.pcscf_port);
    let request_uri = register_request_uri(pcscf, &realm, cfg.register_uri_home_domain);

    let call_id = random_hex(8);
    let from_tag = random_hex(4);
    let mut cseq: u32 = 1;

    // Open the connection first so Via/Contact in even the *first* REGISTER
    // carry our real tunnel-assigned address rather than a placeholder —
    // some P-CSCFs silently drop a REGISTER with an unspecified Contact.
    // The same connection is reused for the challenge-response retry too.
    // `Option` so the Gm IPsec reconnect below can explicitly drop (close)
    // this connection before rebinding its exact local port for the new one
    // — SO_REUSEADDR alone doesn't help while the old socket is still open.
    let mut transport = Some(SipTransport::connect(pcscf, cfg.use_tcp)?);
    let mut local_addr = transport.as_ref().unwrap().local_addr()?;
    tracing::info!(local = %local_addr, peer = %pcscf, "connected to P-CSCF");
    let via_transport = if cfg.use_tcp { "TCP" } else { "UDP" };

    // Mandated by TS 24.229 so the P-CSCF can attribute the request to the
    // right access leg; real UEs and Asterisk's Gm transport both always send
    // this. The value must describe the access actually in use — `3GPP-WLAN`
    // over an ePDG tunnel, `3GPP-E-UTRAN-FDD` (with a cell id) over LTE — and
    // getting it wrong is a plausible reason for a P-CSCF to reject a
    // registration that is otherwise perfectly reachable.
    let mut extra_headers = vec![format!(
        "P-Access-Network-Info: {}",
        cfg.access_network_info
    )];
    // A plain `Supported: sec-agree` (advertising the capability) was not
    // enough on Airtel — captured wire traffic from a working Asterisk
    // registration shows it sends `Require`/`Proxy-Require: sec-agree`
    // (mandating the extension) plus `Supported: path, sec-agree`, and
    // already attaches an empty placeholder `Authorization` header on the
    // very first, pre-challenge REGISTER.
    let placeholder_auth = format!(
        "Digest uri=\"sip:{realm}\",username=\"{impi_uri}\",response=\"\",realm=\"{realm}\",nonce=\"\""
    );
    let mut proposal: Option<SaProposal> = None;
    if cfg.sec_agree {
        extra_headers.push("Require: sec-agree".to_string());
        extra_headers.push("Proxy-Require: sec-agree".to_string());
        extra_headers.push("Supported: path, sec-agree".to_string());
        let p = SaProposal {
            spi_c: rand::random::<u32>() | 0x1,
            spi_s: rand::random::<u32>() | 0x1,
            port_c: local_addr.port(),
            port_s: local_addr.port().wrapping_add(2),
        };
        extra_headers.extend(build_security_client_headers(&p));
        proposal = Some(p);
    }
    // The port the network will deliver to. Chosen up front (it is part of
    // the Security-Client proposal) so even the first, pre-IPsec REGISTER
    // advertises it, exactly as a real UE does.
    let mut contact_addr = match &proposal {
        Some(p) => SocketAddr::new(local_addr.ip(), p.port_s),
        None => local_addr,
    };
    let xfrm_proto = if cfg.use_tcp { "tcp" } else { "udp" };
    // Populated once Gm IPsec SAs are installed, so they can be torn down
    // before this function returns rather than leaking kernel XFRM state
    // across repeated `ims-register` invocations.
    let mut gm_state: Option<GmSa> = None;

    // First REGISTER — no credentials; expect a 401 challenge.
    let branch = format!("z9hG4bK{}", random_hex(6));
    let initial = build_register(&RegisterRequest {
        registrar_uri: &request_uri,
        public_uri: &public_uri,
        local_addr,
        contact_addr,
        call_id: &call_id,
        from_tag: &from_tag,
        branch: &branch,
        cseq,
        expires: DEFAULT_EXPIRES,
        transport: via_transport,
        authorization: if cfg.sec_agree {
            Some(&placeholder_auth)
        } else {
            None
        },
        extra_headers: &extra_headers,
        imei: &imei,
    });

    let mut resp = transport.as_mut().unwrap().send_and_recv(&initial)?;
    tracing::info!(status = resp.status, reason = %resp.reason, "initial REGISTER response");
    if let Some(sec_server) = resp.header("Security-Server") {
        tracing::info!(security_server = %sec_server, "network proposed Gm IPsec parameters");
    }

    let mut resync_attempts = 0;
    // The `Authorization` of the most recent authenticated REGISTER; when that
    // request is the one answered 200, it is what a later refresh replays.
    let mut sent_authorization: Option<String> = None;
    loop {
        if resp.status != 401 {
            break;
        }
        let www_auth = resp
            .header("WWW-Authenticate")
            .ok_or_else(|| BridgeError::Ims("401 with no WWW-Authenticate header".into()))?
            .to_string();
        let params = parse_digest_challenge(&www_auth)?;
        let challenge = extract_challenge(&params)?;
        if challenge.algorithm.as_deref() != Some("AKAv1-MD5") {
            tracing::warn!(
                algorithm = ?challenge.algorithm,
                "challenge algorithm is not AKAv1-MD5 — RES-as-password digest math will not apply"
            );
        }

        let authenticating = std::time::Instant::now();
        let aka = run_aka(card.as_mut(), &challenge);
        log_aka_timings(&opened, authenticating.elapsed(), &aka);
        let aka = aka?;

        cseq += 1;
        // RFC 2617 requires this to match the Request-URI of the message it's
        // attached to (it feeds into the HA2 digest and the server checks it).
        let uri = format!("sip:{request_uri}");
        // Every offer, not just the first: the P-CSCF sends one header per
        // algorithm combination it accepts, and which one we commit to decides
        // whether its ESP replies will authenticate at all.
        let sec_selected = {
            let offers = resp.headers_all("Security-Server");
            if offers.is_empty() {
                None
            } else {
                match gm_ipsec::select_security_server(
                    &offers,
                    cfg.gm_auth_alg.as_deref(),
                    cfg.gm_cipher_alg.as_deref(),
                ) {
                    Ok((params, _selected_raw)) => {
                        tracing::info!(
                            alg = %params.alg,
                            ealg = %params.ealg,
                            q = params.q,
                            offered = offers.len(),
                            "selected Gm IPsec algorithm"
                        );
                        // The echo is the *whole* Security-Server list, not
                        // just the mechanism we committed to. Security-Verify
                        // is RFC 3329's downgrade check: the P-CSCF compares
                        // what we send back against everything it offered, so
                        // a partial echo reads as a tampered negotiation.
                        // Measured on Jio 2026-08-14 — it offers five
                        // mechanisms, we echoed the one we picked, and every
                        // protected REGISTER came back `494 Security
                        // Agreement Required`.
                        Some((params, security_verify_echo(&offers)))
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "no usable Security-Server offer");
                        None
                    }
                }
            }
        };
        let (auth_header, was_resync) = match aka {
            AkaResult::Success { res, ck, ik } => {
                tracing::info!("AKA success, building Authorization response");
                if let (Some(p), Some((theirs, sec_verify))) = (proposal.as_ref(), sec_selected) {
                    {
                        {
                            let endpoints =
                                GmEndpoints::new(local_addr.ip(), pcscf.ip(), p, &theirs);
                            match gm_ipsec::install_gm_sas(
                                &endpoints, p, &theirs, xfrm_proto, &ik, &ck,
                            ) {
                                Ok(()) => {
                                    tracing::info!("Gm IPsec SAs installed");
                                    let new_dst = SocketAddr::new(pcscf.ip(), theirs.port_s);
                                    // Must close the existing plaintext connection before
                                    // rebinding its exact local port (our proposed port-c)
                                    // for the Gm-protected one — SO_REUSEADDR alone doesn't
                                    // let a new socket claim a port an open one still holds.
                                    if let Some(t) = transport.as_ref() {
                                        t.force_close();
                                    }
                                    drop(transport.take());
                                    match SipTransport::connect_from(p.port_c, new_dst, cfg.use_tcp)
                                    {
                                        Ok(new_transport) => {
                                            local_addr = new_transport.local_addr()?;
                                            contact_addr = endpoints.local_s;
                                            transport = Some(new_transport);
                                            tracing::info!(local = %local_addr, peer = %new_dst, "reconnected over Gm IPsec transport");
                                            // RFC 3329 §2.4: echo the network's own
                                            // Security-Server value back in a Security-Verify
                                            // header on the request sent over the now-selected
                                            // SA, confirming which negotiated association is in
                                            // use (a captured working Asterisk registration
                                            // always includes this on the post-IPsec retry).
                                            extra_headers
                                                .push(format!("Security-Verify: {sec_verify}"));
                                            gm_state = Some(GmSa {
                                                endpoints,
                                                proposal: p.clone(),
                                                theirs,
                                                security_verify: sec_verify.clone(),
                                            });
                                        }
                                        Err(e) => {
                                            tracing::warn!(error = %e, "failed to reconnect over the negotiated Gm port; reopening the original connection");
                                            transport =
                                                Some(SipTransport::connect(pcscf, cfg.use_tcp)?);
                                            local_addr =
                                                transport.as_ref().unwrap().local_addr()?;
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "failed to install Gm IPsec SAs; resending on the original transport")
                                }
                            }
                        }
                    }
                }
                (
                    build_authorization(&impi_uri, &challenge, &uri, &res),
                    false,
                )
            }
            AkaResult::SyncFailure { auts } => {
                resync_attempts += 1;
                if resync_attempts > MAX_RESYNC_ATTEMPTS {
                    return Err(BridgeError::Ims(
                        "AKA sync failure persisted past max resync attempts".into(),
                    ));
                }
                tracing::warn!(
                    attempt = resync_attempts,
                    "AKA sync failure, sending AUTS resync"
                );
                (
                    build_resync_authorization(&impi_uri, &challenge, &uri, &auts),
                    true,
                )
            }
        };

        sent_authorization = Some(auth_header.clone());
        let branch = format!("z9hG4bK{}", random_hex(6));
        let retry = build_register(&RegisterRequest {
            registrar_uri: &request_uri,
            public_uri: &public_uri,
            local_addr,
            contact_addr,
            call_id: &call_id,
            from_tag: &from_tag,
            branch: &branch,
            cseq,
            expires: DEFAULT_EXPIRES,
            transport: via_transport,
            authorization: Some(&auth_header),
            extra_headers: &extra_headers,
            imei: &imei,
        });

        let next_resp = transport.as_mut().unwrap().send_and_recv(&retry)?;
        tracing::info!(status = next_resp.status, reason = %next_resp.reason, "REGISTER response");
        if let Some(sec_server) = next_resp.header("Security-Server") {
            tracing::info!(security_server = %sec_server, "network proposed Gm IPsec parameters");
        }
        resp = next_resp;

        // A 401 after a resync-only send (empty-password + auts) means the
        // server accepted the resync and issued a fresh challenge — loop
        // again, this time with real AKA credentials. A 401 after a request
        // that carried real credentials means auth was rejected outright;
        // stop rather than looping forever.
        if resp.status == 401 && was_resync {
            continue;
        }
        break;
    }

    let transport = transport
        .take()
        .ok_or_else(|| BridgeError::Ims("transport unexpectedly absent after REGISTER".into()))?;

    let status = resp.status;
    Ok(RegisteredSession {
        transport: Some(transport),
        realm,
        public_uri,
        local_addr,
        contact_addr,
        use_tcp: cfg.use_tcp,
        cseq: cseq + 1,
        gm_state,
        xfrm_proto,
        status,
        reason: resp.reason,
        headers: resp.headers,
        call_id,
        from_tag,
        pcscf_addr: pcscf,
        imei,
        registration_cseq: cseq + 1,
        registration_auth: sent_authorization
            .filter(|_| status == 200)
            .map(|authorization| RegistrationAuth { authorization }),
        smsc,
        usim_aid: aid,
        sms_counter,
    })
}

/// Proposed identifiers for our end of the Gm IPsec SA pair, sent in the
/// `Security-Client` header (TS 24.229 Annex H profile of RFC 3329).
///
/// Two logical SAs are negotiated: one carrying UE->P-CSCF traffic (a port
/// and SPI on the *P-CSCF*, called `port-c`/`spi-c` in both parties'
/// headers) and one carrying P-CSCF->UE traffic (a port and SPI on the
/// *UE*, called `port-s`/`spi-s`). Each party only truly controls the
/// identifiers for traffic it receives — the P-CSCF's response is
/// authoritative for `port-c`/`spi-c` (a port on itself), while our own
/// `port-s`/`spi-s` (a port on us) stands as proposed unless the response
/// says otherwise.
#[derive(Clone)]
pub struct SaProposal {
    pub spi_c: u32,
    pub spi_s: u32,
    pub port_c: u16,
    pub port_s: u16,
}

/// The `Security-Verify` value to echo: the P-CSCF's *whole* `Security-Server`
/// list, verbatim and in the order offered, not only the offer we selected.
/// See the measurement note at the call site: a partial echo is a `494`.
pub(crate) fn security_verify_echo(offers: &[&str]) -> String {
    offers.join(", ")
}

/// The URI for the REGISTER request line (`REGISTER sip:<this> SIP/2.0`).
///
/// Which form belongs here is carrier-specific, and each one is rejected
/// outright by some network, so it cannot be a constant.
///
/// `home_domain == false` (the default): PJSIP-based implementations (e.g.
/// Asterisk's res_pjsip_outbound_registration, via pjsip_regc_init's
/// `srv_url`) use the literal P-CSCF address from `server_uri` rather than
/// the home-network realm, and matching that is what gets past Airtel's
/// registrar — a realm Request-URI there draws an instant `406 User
/// Unknown`.
///
/// `home_domain == true`: what TS 24.229 §5.1.1.2 actually mandates, and what
/// Jio requires. Its P-CSCF finds its own address in the request line, routes
/// the REGISTER back to itself and trips loop detection — `483 Too Many Hops`
/// from one instance and a blanket `403 Forbidden` from another, both arriving
/// before any challenge, and both indistinguishable at a glance from "this
/// subscriber is not provisioned for VoWiFi" (which is exactly how they were
/// first misread). Bisected live 2026-08-14 with a raw-REGISTER prober:
/// byte-identical REGISTERs differing only in the request line, where the
/// home-domain form draws the real `401` + AKA challenge and a populated
/// `Security-Server` list.
///
/// The digest `uri` parameter follows this value (RFC 2617 requires the two to
/// match, and the server checks it) — see `register_session`'s `uri`.
pub(crate) fn register_request_uri(pcscf: SocketAddr, realm: &str, home_domain: bool) -> String {
    if home_domain {
        realm.to_string()
    } else {
        format_sip_addr(pcscf)
    }
}

/// Build the `Supported: sec-agree` + `Security-Client: ipsec-3gpp` header
/// pair (RFC 3329 / TS 24.229 Annex H) that some networks require even to
/// get past an initial `421 Extension Required`.
///
/// The wire format here matches sysmocom's `volte.c` as actually captured
/// from a real `200 OK` registration on Airtel India, not the generic RFC
/// 3329 grammar: one `Security-Client` header whose value is a comma-joined
/// list of `ipsec-3gpp;alg=<alg>;ealg=<ealg>;spi-c=..;spi-s=..;port-c=..;
/// port-s=..` tuples — no spaces around `;`, no `prot=`/`mod=`/`q=`.
///
/// Both `ealg=aes-cbc` and `ealg=null` are offered for each integrity
/// algorithm. The `null` tuples are what the captured working Airtel
/// REGISTER proposed; the `aes-cbc` tuples are REQUIRED by Vodafone India,
/// whose P-CSCF rejects any Security-Client offering only `ealg=null` with
/// an instant blanket `403 Forbidden` — no challenge, no Security-Server,
/// identical bytes regardless of every other header (bisected live with a
/// raw-REGISTER prober; the moment an `aes-cbc` tuple appears, the same
/// request gets the real `401` + AKA challenge and a populated
/// `Security-Server` selecting `alg=hmac-sha-1-96; ealg=aes-cbc`).
/// `des-ede3-cbc` is deliberately NOT offered: its 192-bit key needs the
/// TS 33.203 Annex I CK-expansion we don't implement, and a network could
/// legitimately select it if offered. `gm_ipsec` keys `aes-cbc` with the
/// AKA CK directly (TS 33.203 Annex H), same as it always did for IK.
pub(crate) fn build_security_client_headers(proposal: &SaProposal) -> Vec<String> {
    const ALGS: [&str; 2] = ["hmac-md5-96", "hmac-sha-1-96"];
    const EALGS: [&str; 2] = ["aes-cbc", "null"];

    let tuples: Vec<String> = ALGS
        .iter()
        .flat_map(|alg| EALGS.iter().map(move |ealg| (alg, ealg)))
        .map(|(alg, ealg)| {
            format!(
                "ipsec-3gpp;alg={alg};ealg={ealg};spi-c={};spi-s={};port-c={};port-s={}",
                proposal.spi_c, proposal.spi_s, proposal.port_c, proposal.port_s
            )
        })
        .collect();

    vec![
        "Supported: sec-agree".to_string(),
        format!("Security-Client: {}", tuples.join(", ")),
    ]
}

pub(crate) fn build_authorization(
    impi_uri: &str,
    challenge: &sip_client::DigestChallenge,
    uri: &str,
    res: &[u8],
) -> String {
    let ha1 = digest::ha1(impi_uri, &challenge.realm, res);
    let ha2 = digest::ha2("REGISTER", uri);

    let (response, qop_params) = match &challenge.qop {
        Some(qop) if qop.contains("auth") => {
            let nc = "00000001";
            let cnonce = random_hex(8);
            let resp = digest::response_qop(&ha1, &challenge.nonce, nc, &cnonce, "auth", &ha2);
            (resp, format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\""))
        }
        _ => (
            digest::response_simple(&ha1, &challenge.nonce, &ha2),
            String::new(),
        ),
    };

    let opaque_param = challenge
        .opaque
        .as_ref()
        .map(|o| format!(", opaque=\"{o}\""))
        .unwrap_or_default();

    format!(
        "Digest username=\"{impi_uri}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\", algorithm=AKAv1-MD5{qop_params}{opaque_param}",
        realm = challenge.realm,
        nonce = challenge.nonce,
    )
}

pub(crate) fn build_resync_authorization(
    impi_uri: &str,
    challenge: &sip_client::DigestChallenge,
    uri: &str,
    auts: &[u8],
) -> String {
    // RFC 3310 §4.4: use an empty password when the AKA run signaled a sync
    // failure; the resulting response value is not meant to authenticate,
    // it just satisfies the Authorization header's required fields.
    let ha1 = digest::ha1(impi_uri, &challenge.realm, b"");
    let ha2 = digest::ha2("REGISTER", uri);
    let response = digest::response_simple(&ha1, &challenge.nonce, &ha2);
    let auts_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, auts);

    format!(
        "Digest username=\"{impi_uri}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\", algorithm=AKAv1-MD5, auts=\"{auts_b64}\"",
        realm = challenge.realm,
        nonce = challenge.nonce,
    )
}

/// A registration configuration for tests that never reach a modem or a network.
#[cfg(test)]
pub(crate) fn test_register_config() -> ImsRegisterConfig {
    ImsRegisterConfig {
        modem_port: "/must-not-open-modem".into(),
        pcsc_reader: false,
        pcscf_addr: IpAddr::from([127, 0, 0, 1]),
        pcscf_port: 5060,
        mcc: "001".into(),
        mnc: "01".into(),
        imsi: None,
        imei: None,
        use_tcp: false,
        sec_agree: false,
        msisdn: None,
        access_network_info: "3GPP-WLAN".into(),
        register_uri_home_domain: true,
        gm_auth_alg: None,
        gm_cipher_alg: None,
    }
}

/// A registered session for tests that need real Gm-negotiated state without a
/// SIM card: `verify` becomes the stored `Security-Server` echo (`None` = no Gm
/// SA negotiated), and `transport` a real connection when the test wants to read
/// what is sent.
#[cfg(test)]
pub(crate) fn test_session_with_sa(
    transport: Option<SipTransport>,
    pcscf_addr: SocketAddr,
    verify: Option<&str>,
) -> RegisteredSession {
    let ours = SaProposal {
        spi_c: 1,
        spi_s: 2,
        port_c: 5062,
        port_s: 5063,
    };
    let theirs = gm_ipsec::SecurityServerParams {
        alg: "hmac-sha-1-96".into(),
        ealg: "null".into(),
        spi_c: 3,
        spi_s: 4,
        port_c: 6000,
        port_s: 6001,
        q: 0.5,
    };
    let local = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 5062);
    RegisteredSession {
        transport,
        realm: "ims.example.test".to_string(),
        public_uri: "9000000000@ims.example.test".to_string(),
        local_addr: local,
        contact_addr: SocketAddr::new(local.ip(), 5063),
        use_tcp: true,
        cseq: 2,
        gm_state: verify.map(|v| GmSa {
            endpoints: GmEndpoints::new(local.ip(), pcscf_addr.ip(), &ours, &theirs),
            proposal: ours.clone(),
            theirs: theirs.clone(),
            security_verify: v.to_string(),
        }),
        xfrm_proto: "tcp",
        status: 200,
        reason: "OK".to_string(),
        headers: Vec::new(),
        call_id: "reg-1".to_string(),
        from_tag: "regtag".to_string(),
        pcscf_addr,
        imei: "000000000000000".to_string(),
        registration_cseq: 2,
        registration_auth: None,
        smsc: sms_codec::PhoneNumber::parse("+919000000009").ok(),
        usim_aid: Vec::new(),
        sms_counter: SimSmsCounter::NotRead,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn rfc3339_renders_utc_and_falls_back_out_of_range() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_779_271_200);
        assert_eq!(rfc3339(t), "2026-05-20T10:00:00Z");
        // Past year 9999 but a valid SystemTime: no panic, raw seconds.
        let far = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000_000_000_000);
        assert_eq!(rfc3339(far), "unix:10000000000000");
    }

    /// Answers every SELECT with success, READ RECORD with an empty-ish
    /// record and READ BINARY with one byte, recording the APDUs sent.
    struct SimLog(Vec<String>);

    impl ApduTransport for SimLog {
        fn transmit_apdu(&mut self, apdu_hex: &str) -> BridgeResult<String> {
            self.0.push(apdu_hex.to_string());
            Ok(match &apdu_hex[..4] {
                "00B2" => "FF9000".into(),
                "00B0" => "A19000".into(),
                _ => "9000".into(),
            })
        }
    }

    #[test]
    fn the_sms_counter_is_read_from_a_freshly_selected_usim() {
        // #254: an EC25 wedges its SIM when EF_SMSS is selected straight
        // after the EF_SMSP READ RECORD, so the USIM is re-selected between.
        let mut card = SimLog(Vec::new());
        let (_, counter) = read_sim_sms_settings(&mut card, &[0xA0, 0x00], true);
        assert!(matches!(counter, SimSmsCounter::Last(0xA1)));
        assert_eq!(
            card.0,
            [
                "00A4000C023F00",
                "00A4040C02A000",
                "00A4000C026F42",
                "00B2010400",
                "00A4000C023F00",
                "00A4040C02A000",
                "00A4000C026F43",
                "00B0000001",
            ]
        );
    }

    #[test]
    fn the_sms_counter_is_not_touched_when_not_asked_for() {
        let mut card = SimLog(Vec::new());
        let (_, counter) = read_sim_sms_settings(&mut card, &[0xA0, 0x00], false);
        assert!(matches!(counter, SimSmsCounter::NotRead));
        assert_eq!(card.0.len(), 4);
    }

    // --- specs/091 R4: classification on real socket errors ---

    fn closed_local_port() -> SocketAddr {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        addr
    }

    #[test]
    fn a_refused_connect_is_a_transport_failure() {
        let err = sip_client::SipTransport::connect(closed_local_port(), true)
            .err()
            .expect("nothing listens there");
        assert_eq!(classify_register_failure(&err), FailureClass::Transport);
    }

    #[test]
    fn an_unanswered_register_is_a_timeout() {
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut t = sip_client::SipTransport::connect(silent.local_addr().unwrap(), false).unwrap();
        let err = t
            .send_and_recv("REGISTER sip:x SIP/2.0\r\n\r\n")
            .unwrap_err();
        assert_eq!(classify_register_failure(&err), FailureClass::Timeout);
    }

    #[test]
    fn a_peer_close_is_not_the_pcscfs_fault() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let closer = std::thread::spawn(move || drop(l.accept().unwrap()));
        let mut t = sip_client::SipTransport::connect(addr, true).unwrap();
        closer.join().unwrap();
        let err = t
            .send_and_recv("REGISTER sip:x SIP/2.0\r\n\r\n")
            .unwrap_err();
        assert_eq!(classify_register_failure(&err), FailureClass::PeerClosed);
    }

    #[test]
    fn no_route_is_never_the_pcscfs_fault() {
        // ENETUNREACH/EHOSTUNREACH need CAP_NET_ADMIN to provoke for real, so
        // the errno is constructed; the formatting is register_session's own.
        for errno in [101, 113] {
            let io = std::io::Error::from_raw_os_error(errno);
            let err = crate::error::BridgeError::Ims(format!(
                "TCP connect to 10.0.0.10:5060 failed: {io}"
            ));
            assert_eq!(
                classify_register_failure(&err),
                FailureClass::NoRoute,
                "{io}"
            );
        }
    }

    #[test]
    fn sim_and_auth_failures_are_not_the_pcscfs_fault() {
        for text in [
            "AT+CSIM failed: 0",
            "nonce too short for RAND+AUTN: 3 bytes",
        ] {
            let err = crate::error::BridgeError::Ims(text.into());
            assert_eq!(classify_register_failure(&err), FailureClass::NotPcscf);
        }
    }

    #[test]
    fn a_routed_address_passes_the_route_probe() {
        assert!(route_to("127.0.0.1".parse().unwrap(), 5060).is_ok());
    }

    #[test]
    fn retry_after_reads_seconds_and_ignores_comments() {
        let h = |v: &str| vec![("Retry-After".to_string(), v.to_string())];
        assert_eq!(retry_after(&h("600")), Some(Duration::from_secs(600)));
        assert_eq!(
            retry_after(&h("600 (maintenance);duration=60")),
            Some(Duration::from_secs(600))
        );
        assert_eq!(retry_after(&h("soon")), None);
        assert_eq!(retry_after(&[]), None);
    }

    #[test]
    fn with_pcscf_changes_only_the_address() {
        let cfg = ImsRegisterConfig {
            modem_port: PathBuf::from("/dev/null"),
            pcsc_reader: false,
            pcscf_addr: "10.0.0.10".parse().unwrap(),
            pcscf_port: 5060,
            mcc: "001".into(),
            mnc: "01".into(),
            imsi: None,
            imei: None,
            use_tcp: true,
            sec_agree: true,
            msisdn: None,
            access_network_info: ACCESS_NETWORK_WLAN.into(),
            register_uri_home_domain: true,
            gm_auth_alg: None,
            gm_cipher_alg: None,
        };
        let other = cfg.with_pcscf("10.0.1.10".parse().unwrap());
        assert_eq!(other.pcscf_addr, "10.0.1.10".parse::<IpAddr>().unwrap());
        assert_eq!((other.pcscf_port, other.mcc.as_str()), (5060, "001"));
    }

    /// specs/090 contracts/control.md: every rendering.
    #[test]
    fn subscription_health_renders_every_variant() {
        let t = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let later = t + Duration::from_secs(128);
        assert_eq!(SubscriptionHealth::None.render(), "none");
        assert_eq!(
            SubscriptionHealth::Pending { since: t }.render(),
            "pending since 2023-11-14T22:13:20Z"
        );
        assert_eq!(
            SubscriptionHealth::Confirmed {
                expires_at: Some(later)
            }
            .render(),
            "confirmed, expires 2023-11-14T22:15:28Z"
        );
        assert_eq!(
            SubscriptionHealth::Confirmed { expires_at: None }.render(),
            "confirmed"
        );
        assert_eq!(
            SubscriptionHealth::Unconfirmed {
                since: t,
                retry_at: Some(later)
            }
            .render(),
            "unconfirmed since 2023-11-14T22:13:20Z; retry at 2023-11-14T22:15:28Z"
        );
        assert_eq!(
            SubscriptionHealth::Unconfirmed {
                since: t,
                retry_at: None
            }
            .render(),
            "unconfirmed since 2023-11-14T22:13:20Z"
        );
        assert_eq!(
            SubscriptionHealth::Stopped {
                reason: "489 Bad Event".into()
            }
            .render(),
            "stopped until next registration (489 Bad Event)"
        );
    }

    /// Research R11: subscription health is reported beside registration and
    /// transport health, never folded into whether the line can answer.
    #[test]
    fn subscription_health_never_changes_can_answer() {
        let base = RegistrationStatus {
            state: RegistrationState::Registered,
            ..Default::default()
        };
        assert_eq!(base.reg_subscription, SubscriptionHealth::None);
        assert_eq!(base.reg_subscription_last_failure, None);
        let t = std::time::SystemTime::now();
        for h in [
            SubscriptionHealth::Pending { since: t },
            SubscriptionHealth::Unconfirmed {
                since: t,
                retry_at: None,
            },
            SubscriptionHealth::Stopped {
                reason: "489 Bad Event".into(),
            },
        ] {
            let s = RegistrationStatus {
                reg_subscription: h,
                reg_subscription_last_failure: Some((t, "x".into())),
                ..base.clone()
            };
            assert_eq!(s.health().can_answer(), base.health().can_answer());
        }
    }

    #[test]
    fn health_is_can_answer_only_when_registered_attached_and_idle() {
        // The status a `volte-status` query reports is derived from exactly the
        // health this produces, so pin the mapping the dispatch loop relies on.
        let base = RegistrationStatus {
            state: RegistrationState::Registered,
            ..Default::default()
        };
        assert!(base.health().can_answer());
        assert_eq!(base.health().blocked_reason(), None);

        // Busy: blocked, but the attachment/registration are still up.
        let busy = RegistrationStatus {
            busy: true,
            ..base.clone()
        };
        assert!(!busy.health().can_answer());
        assert_eq!(
            busy.health().blocked_reason(),
            Some("a call is already in progress")
        );

        // Attachment down outranks everything — a card on this path has no
        // circuit-switched fallback, so it must never claim it can answer.
        let detached = RegistrationStatus {
            attached: false,
            ..base.clone()
        };
        assert!(!detached.health().can_answer());
        assert_eq!(
            detached.health().blocked_reason(),
            Some("the network attachment is down")
        );

        // Mid-renewal is not registered enough to answer.
        let renewing = RegistrationStatus {
            state: RegistrationState::Renewing,
            ..base
        };
        assert!(!renewing.health().can_answer());
    }

    #[test]
    fn an_elapsed_registration_cannot_answer_however_healthy_it_looks() {
        // The 2026-08-16 state, exactly: state still says Registered, the Gm
        // connection is up, the attachment is fine — and the binding lapsed
        // hours ago. `can_answer` said yes for 2h45m.
        let now = SystemTime::now();
        let status = RegistrationStatus {
            state: RegistrationState::Registered,
            registered_at: Some(now - Duration::from_secs(3600 + 9900)),
            expires_at: Some(now - Duration::from_secs(9900)),
            ..Default::default()
        };
        let health = status.health_at(now);
        assert!(!health.can_answer());
        assert_eq!(
            health.blocked_reason(),
            Some("the registration has expired"),
            "the reason must name expiry, not the generic 'not registered' that made \
             this take live forensics to diagnose"
        );
    }

    #[test]
    fn expiry_outranks_a_down_signalling_connection_in_the_reason() {
        // Ordering matters: expiry is the cause, a dead Gm connection is a
        // symptom, and reporting the symptom sends an operator to the wrong
        // place.
        let now = SystemTime::now();
        let status = RegistrationStatus {
            state: RegistrationState::Registered,
            expires_at: Some(now - Duration::from_secs(60)),
            gm_connection: GmConnectionState::Failed { since: now },
            ..Default::default()
        };
        assert_eq!(
            status.health_at(now).blocked_reason(),
            Some("the registration has expired")
        );
    }

    #[test]
    fn a_registration_still_inside_its_lifetime_is_unaffected() {
        let now = SystemTime::now();
        let status = RegistrationStatus {
            state: RegistrationState::Registered,
            registered_at: Some(now),
            expires_at: Some(now + Duration::from_secs(3600)),
            ..Default::default()
        };
        let health = status.health_at(now);
        assert!(health.can_answer());
        assert_eq!(health.blocked_reason(), None);
    }

    #[test]
    fn a_registration_with_no_recorded_expiry_is_never_treated_as_expired() {
        // `expires_at: None` means "not known", not "long past" — reading it as
        // expiry would take a healthy line out of service.
        let now = SystemTime::now();
        let status = RegistrationStatus {
            state: RegistrationState::Registered,
            expires_at: None,
            ..Default::default()
        };
        assert!(status.health_at(now).can_answer());
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn refresh_is_due_600s_before_expiry_for_a_grant_over_1200s() {
        // TS 24.229 5.1.1.4.1: a one-hour grant refreshes at 50 minutes.
        assert_eq!(registration_refresh_offset(secs(3600)), secs(3000));
        assert_eq!(registration_refresh_offset(secs(1201)), secs(601));
    }

    #[test]
    fn refresh_is_due_at_half_the_grant_for_1200s_or_less() {
        assert_eq!(registration_refresh_offset(secs(600)), secs(300));
        assert_eq!(registration_refresh_offset(secs(1200)), secs(600));
    }

    #[test]
    fn the_1200s_boundary_has_no_gap_or_double_fire() {
        // 1200 -> half (600); 1201 -> 600s before expiry (601). Monotonic.
        assert!(registration_refresh_offset(secs(1200)) < registration_refresh_offset(secs(1201)));
    }

    #[test]
    fn refresh_is_never_scheduled_closer_than_the_floor() {
        for granted in [1, 10, 100, 119] {
            assert_eq!(registration_refresh_offset(secs(granted)), REFRESH_FLOOR);
            assert!(refresh_floor_applies(secs(granted)), "{granted}s grant");
        }
        // 120s is exactly where half the grant equals the floor.
        assert_eq!(registration_refresh_offset(secs(120)), REFRESH_FLOOR);
        assert!(!refresh_floor_applies(secs(120)));
        assert!(!refresh_floor_applies(secs(3600)));
    }

    #[test]
    fn due_follows_the_grant_that_was_actually_made() {
        let registered_at = SystemTime::UNIX_EPOCH + secs(1_000_000);
        let expires_at = registered_at + secs(3600);
        assert!(!registration_refresh_due(
            registered_at + secs(2999),
            Some(registered_at),
            expires_at
        ));
        assert!(registration_refresh_due(
            registered_at + secs(3000),
            Some(registered_at),
            expires_at
        ));
        // A later renewal granted 600s: that grant, not the first, sets the pace.
        let expires_at = registered_at + secs(600);
        assert!(!registration_refresh_due(
            registered_at + secs(299),
            Some(registered_at),
            expires_at
        ));
        assert!(registration_refresh_due(
            registered_at + secs(300),
            Some(registered_at),
            expires_at
        ));
    }

    #[test]
    fn a_very_short_grant_does_not_refresh_on_every_poll() {
        let registered_at = SystemTime::UNIX_EPOCH + secs(1_000_000);
        let expires_at = registered_at + secs(10);
        assert!(!registration_refresh_due(
            registered_at + secs(59),
            Some(registered_at),
            expires_at
        ));
        assert!(registration_refresh_due(
            registered_at + secs(60),
            Some(registered_at),
            expires_at
        ));
    }

    #[test]
    fn an_unknown_registration_time_assumes_the_default_grant() {
        let expires_at = SystemTime::UNIX_EPOCH + secs(1_000_000);
        let start = expires_at - secs(DEFAULT_EXPIRES as u64);
        assert!(!registration_refresh_due(
            start + secs(2999),
            None,
            expires_at
        ));
        assert!(registration_refresh_due(
            start + secs(3000),
            None,
            expires_at
        ));
    }

    #[test]
    fn a_registration_already_past_expiry_is_due() {
        let now = SystemTime::UNIX_EPOCH + secs(2_000_000);
        let registered_at = now - secs(7200);
        assert!(registration_refresh_due(
            now,
            Some(registered_at),
            registered_at + secs(3600)
        ));
    }

    #[test]
    fn a_generous_granted_lifetime_keeps_the_preferred_headroom() {
        let preferred = Duration::from_secs(300);
        assert_eq!(
            renewal_headroom_for(Duration::from_secs(3600), preferred),
            preferred
        );
        // Exactly twice the headroom is the boundary where scaling starts.
        assert_eq!(
            renewal_headroom_for(Duration::from_secs(600), preferred),
            preferred
        );
    }

    #[test]
    fn a_response_without_an_expires_header_falls_back_to_what_was_requested() {
        // The current carriers all grant the hour asked for, so this is the
        // path in production today: behaviour must be unchanged.
        let headers = vec![("Via".to_string(), "SIP/2.0/TCP 10.0.0.1".to_string())];
        assert_eq!(granted_expires(&headers, DEFAULT_EXPIRES), DEFAULT_EXPIRES);
        assert_eq!(
            renewal_headroom_for(
                Duration::from_secs(DEFAULT_EXPIRES as u64),
                Duration::from_secs(300)
            ),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn registration_status_defaults_to_unregistered() {
        let status = RegistrationStatus::default();
        assert_eq!(status.state, RegistrationState::Unregistered);
        assert!(status.registered_at.is_none());
        assert!(status.expires_at.is_none());
        assert!(status.last_failure.is_none());
    }

    #[test]
    fn register_request_uri_uses_the_pcscf_address_when_home_domain_is_off() {
        // No longer the default (see `VowifiConfig::register_request_uri`), but
        // kept reachable as the escape hatch for Airtel, which is recorded —
        // unreproduced — as answering `406 User Unknown` to the realm form.
        let pcscf: SocketAddr = "56.2.134.134:5060".parse().unwrap();
        let uri = register_request_uri(pcscf, "ims.mnc869.mcc405.3gppnetwork.org", false);
        assert_eq!(uri, "56.2.134.134:5060");
    }

    #[test]
    fn register_request_uri_uses_the_realm_when_home_domain_is_set() {
        // Jio's P-CSCF answers 483/403 to the address form — see this
        // function's docs for the live bisection.
        let pcscf: SocketAddr = "56.2.134.134:5060".parse().unwrap();
        let uri = register_request_uri(pcscf, "ims.mnc869.mcc405.3gppnetwork.org", true);
        assert_eq!(uri, "ims.mnc869.mcc405.3gppnetwork.org");
        assert!(
            !uri.contains("56.2.134.134"),
            "the P-CSCF address must not leak into the request line"
        );
    }

    #[test]
    fn register_request_uri_wraps_ipv6_pcscf_addresses() {
        let pcscf: SocketAddr = "[2405:200:6ae::1e]:5060".parse().unwrap();
        let uri = register_request_uri(pcscf, "ims.mnc869.mcc405.3gppnetwork.org", false);
        assert_eq!(uri, "[2405:200:6ae::1e]:5060");
    }

    #[test]
    fn security_client_header_includes_proposal_values() {
        let proposal = SaProposal {
            spi_c: 111,
            spi_s: 222,
            port_c: 5062,
            port_s: 5064,
        };
        let headers = build_security_client_headers(&proposal);
        assert_eq!(headers[0], "Supported: sec-agree");
        let sc = &headers[1];
        assert!(sc.starts_with("Security-Client: ipsec-3gpp"));
        assert!(sc.contains("alg=hmac-md5-96"));
        assert!(sc.contains("alg=hmac-sha-1-96"));
        assert!(sc.contains("ealg=null"));
        // Vodafone India 403s any offer without an aes-cbc tuple — see
        // build_security_client_headers' docs.
        assert!(sc.contains("ealg=aes-cbc"));
        assert!(!sc.contains("des-ede3"));
        assert!(sc.contains("spi-c=111"));
        assert!(sc.contains("spi-s=222"));
        assert!(sc.contains("port-c=5062"));
        assert!(sc.contains("port-s=5064"));
        assert!(!sc.contains(" ;"));
        assert!(!sc.contains("prot="));
        assert!(!sc.contains("mod="));
        assert!(!sc.contains("q="));
    }

    #[test]
    fn build_authorization_uses_qop_when_offered() {
        let challenge = sip_client::DigestChallenge {
            realm: "ims.mnc043.mcc404.3gppnetwork.org".to_string(),
            nonce: "bm9uY2U=".to_string(),
            qop: Some("auth".to_string()),
            opaque: None,
            algorithm: Some("AKAv1-MD5".to_string()),
        };
        let auth = build_authorization(
            "404430000000000@ims.mnc043.mcc404.3gppnetwork.org",
            &challenge,
            "sip:ims.mnc043.mcc404.3gppnetwork.org",
            b"\x01\x02\x03\x04\x05\x06\x07\x08",
        );
        assert!(auth.contains("qop=auth"));
        assert!(auth.contains("nc=00000001"));
        assert!(auth.contains("cnonce="));
        assert!(auth.contains("algorithm=AKAv1-MD5"));
    }

    #[test]
    fn build_authorization_omits_qop_when_not_offered() {
        let challenge = sip_client::DigestChallenge {
            realm: "realm".to_string(),
            nonce: "bm9uY2U=".to_string(),
            qop: None,
            opaque: Some("op41234".to_string()),
            algorithm: Some("AKAv1-MD5".to_string()),
        };
        let auth = build_authorization("user@realm", &challenge, "sip:realm", b"12345678");
        assert!(!auth.contains("qop="));
        assert!(auth.contains("opaque=\"op41234\""));
    }

    #[test]
    fn build_resync_authorization_includes_auts_and_empty_password_digest() {
        let challenge = sip_client::DigestChallenge {
            realm: "realm".to_string(),
            nonce: "bm9uY2U=".to_string(),
            qop: None,
            opaque: None,
            algorithm: Some("AKAv1-MD5".to_string()),
        };
        let auts = [0xABu8; 14];
        let auth = build_resync_authorization("user@realm", &challenge, "sip:realm", &auts);
        let expected_auts_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, auts);
        assert!(auth.contains(&format!("auts=\"{expected_auts_b64}\"")));
        // response computed with an empty password, not the (absent) RES
        let expected_ha1 = digest::ha1("user@realm", "realm", b"");
        let expected_ha2 = digest::ha2("REGISTER", "sip:realm");
        let expected_response = digest::response_simple(&expected_ha1, "bm9uY2U=", &expected_ha2);
        assert!(auth.contains(&format!("response=\"{expected_response}\"")));
    }

    /// Regression test for a live crash-loop: `vowifi-usim-bridge` holds the
    /// modem's serial for as long as charon keeps the virtual card powered on,
    /// so Agent A losing that race is normal and transient. It used to fail the
    /// agent outright, tearing down and rebuilding the whole IMS session over a
    /// conflict that clears in seconds.
    #[test]
    fn a_busy_modem_serial_is_waited_out_rather_than_failing_the_session() {
        let mut attempts = 0;
        let mut slept = Vec::new();
        let opened = open_modem_waiting(
            "/dev/ttyUSB0",
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(2),
            || {
                attempts += 1;
                if attempts < 3 {
                    Err("Unable to acquire exclusive lock on serial port")
                } else {
                    Ok("commander")
                }
            },
            |_| Some("waiting"),
            std::time::Instant::now,
            |d| slept.push(d),
        );
        assert_eq!(opened, Ok("commander"));
        assert_eq!(attempts, 3);
        assert_eq!(slept.len(), 2);
    }

    /// Bounded on purpose: a genuinely wrong or missing port must still surface
    /// as an error instead of hanging the agent forever.
    #[test]
    fn a_permanently_unavailable_modem_serial_still_gives_up() {
        let mut attempts = 0;
        let clock = FakeClock::default();
        let mut slept = Vec::new();
        let opened: Result<&str, &str> = open_modem_waiting(
            "/dev/ttyUSB9",
            std::time::Duration::from_secs(6),
            std::time::Duration::from_secs(2),
            || {
                attempts += 1;
                Err("No such file or directory")
            },
            |_| Some("waiting"),
            || clock.now(),
            |d| {
                clock.advance(d);
                slept.push(d);
            },
        );
        assert_eq!(opened, Err("No such file or directory"));
        assert_eq!(slept.len(), 3, "waits the full budget, then reports");
    }

    #[test]
    fn an_available_modem_serial_is_opened_without_delay() {
        let mut slept = Vec::new();
        let opened = open_modem_waiting(
            "/dev/ttyUSB0",
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(2),
            || Ok::<_, String>("commander"),
            |_| Some("waiting"),
            std::time::Instant::now,
            |d| slept.push(d),
        );
        assert_eq!(opened, Ok("commander"));
        assert!(slept.is_empty(), "a free port must not delay registration");
    }

    /// #261 review: a full registration's own open does not wait for a
    /// missing port (`open_card` would, for 30 s); the agent hands that back
    /// to its background wait.
    #[test]
    fn a_full_registrations_open_does_not_wait_for_the_port() {
        let mut cfg = test_register_config();
        cfg.modem_port = "/nonexistent/at-open-test/no-wait".into();
        cfg.pcsc_reader = false;
        let started = std::time::Instant::now();
        let Err(e) = open_card_without_waiting(&cfg) else {
            panic!("a missing port opened");
        };
        assert!(matches!(e, BridgeError::PortMissing(_)), "{e:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// #261: only another process's lock is blamed on `vowifi-usim-bridge`,
    /// and a port only a restart frees is not waited for.
    #[test]
    fn a_modem_open_is_waited_for_with_the_reason_it_failed() {
        let mid_eap = "modem serial busy (vowifi-usim-bridge is probably mid-EAP); waiting";
        assert_eq!(
            modem_wait_reason(&BridgeError::PortBusy("x".into())),
            Some(mid_eap)
        );
        let missing = modem_wait_reason(&BridgeError::PortMissing("x".into()));
        assert!(
            missing.is_some_and(|r| !r.contains("mid-EAP")),
            "{missing:?}"
        );
        let other = modem_wait_reason(&BridgeError::Discovery("x".into()));
        assert!(other.is_some_and(|r| !r.contains("mid-EAP")), "{other:?}");
        for e in [
            BridgeError::PortStranded("x".into()),
            BridgeError::PortOutOfStep("x".into()),
            BridgeError::PortOpenStalled("x".into()),
        ] {
            assert_eq!(modem_wait_reason(&e), None, "{e:?}");
        }
    }

    /// A clock that moves only when a test moves it.
    struct FakeClock {
        start: std::time::Instant,
        elapsed: std::cell::Cell<std::time::Duration>,
    }

    impl Default for FakeClock {
        fn default() -> Self {
            Self {
                start: std::time::Instant::now(),
                elapsed: std::cell::Cell::new(std::time::Duration::ZERO),
            }
        }
    }

    impl FakeClock {
        fn now(&self) -> std::time::Instant {
            self.start + self.elapsed.get()
        }
        fn advance(&self, by: std::time::Duration) {
            self.elapsed.set(self.elapsed.get() + by);
        }
    }

    /// #237: a modem that does not answer its sync is not another holder.
    /// Retrying it would cost a full sync bound per attempt.
    #[test]
    fn open_modem_waiting_does_not_retry_an_out_of_step_port() {
        let mut attempts = 0;
        let mut slept = Vec::new();
        let opened: Result<&str, BridgeError> = open_modem_waiting(
            "/dev/ttyUSB0",
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(2),
            || {
                attempts += 1;
                Err(BridgeError::PortOutOfStep("x".into()))
            },
            modem_wait_reason,
            std::time::Instant::now,
            |d| slept.push(d),
        );
        assert!(opened.is_err_and(|e| e.is_port_out_of_step()));
        assert_eq!(attempts, 1);
        assert!(slept.is_empty());
    }

    /// Each attempt takes time of its own once the open syncs, so the wait
    /// is measured on the clock, not as the sum of its sleeps.
    #[test]
    fn open_modem_waiting_measures_its_wait_on_the_clock() {
        let clock = FakeClock::default();
        let mut attempts = 0;
        let max_wait = std::time::Duration::from_millis(200);
        let opened: Result<&str, &str> = open_modem_waiting(
            "/dev/ttyUSB0",
            max_wait,
            std::time::Duration::from_millis(10),
            || {
                attempts += 1;
                clock.advance(std::time::Duration::from_millis(50));
                Err("Unable to acquire exclusive lock on serial port")
            },
            |_| Some("waiting"),
            || clock.now(),
            |d| clock.advance(d),
        );
        assert!(opened.is_err());
        // 50, 110, 170, 230 ms: the fourth attempt ends past the deadline.
        // Summing only the sleeps would have made 21 attempts.
        assert_eq!(attempts, 4);
        assert!(clock.elapsed.get() < max_wait + std::time::Duration::from_millis(60));
    }

    // ---- Security-Verify wiring (specs/082) --------------------------------

    /// Three offers as a P-CSCF sends them: one header per mechanism.
    const OFFERS: [&str; 3] = [
        "ipsec-3gpp;q=0.5;alg=hmac-sha-1-96;ealg=null;spi-c=1;spi-s=2;port-c=6000;port-s=6001",
        "ipsec-3gpp;q=0.3;alg=hmac-md5-96;ealg=null;spi-c=1;spi-s=2;port-c=6000;port-s=6001",
        "ipsec-3gpp;q=0.1;alg=hmac-sha-1-96;ealg=aes-cbc;spi-c=1;spi-s=2;port-c=6000;port-s=6001",
    ];

    #[test]
    fn the_echo_is_the_whole_offer_list_not_the_selected_offer() {
        let echo = security_verify_echo(&OFFERS);
        for offer in OFFERS {
            assert!(echo.contains(offer), "echo is missing {offer}: {echo}");
        }
        // Selecting one offer must not narrow what is echoed.
        let (_, selected) = gm_ipsec::select_security_server(&OFFERS, None, None).unwrap();
        assert!(echo.len() > selected.len(), "{echo}");
    }

    /// Accepts one connection on a loopback listener, answers each request
    /// with `200 OK`, and returns everything the client sent until it closes
    /// or `want` requests have been read. Real sockets, no mock transport.
    fn capture_requests(
        listener: std::net::TcpListener,
        want: usize,
    ) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut seen = Vec::new();
            let mut buf = String::new();
            let mut chunk = [0u8; 4096];
            while seen.len() < want {
                let Ok(n) = conn.read(&mut chunk) else { break };
                if n == 0 {
                    break;
                }
                buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                while let Some(end) = buf.find("\r\n\r\n") {
                    let req: String = buf.drain(..end + 4).collect();
                    let _ = conn.write_all(b"SIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n");
                    seen.push(req);
                }
            }
            seen
        })
    }

    /// Sends a keepalive then an un-REGISTER from a session over a real loopback
    /// connection, and returns the two requests as they arrived on the wire.
    fn sent_by_session(verify: Option<&str>) -> Vec<String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = capture_requests(listener, 2);
        let transport = SipTransport::connect(addr, true).unwrap();
        let mut session = test_session_with_sa(Some(transport), addr, verify);
        session.send_gm_ping().unwrap();
        session.unregister(&test_register_config());
        drop(session);
        server.join().unwrap()
    }

    /// The de-REGISTER is the in-place refresh with a zero lifetime: the
    /// refresh's Request-URI, cached `Authorization`, access-network info and
    /// SA echo, and the next REGISTER `CSeq`, whatever the counter the
    /// registration's other requests share has reached.
    #[test]
    fn a_deregister_carries_what_the_refresh_carries() {
        let pcscf: SocketAddr = "192.0.2.10:5060".parse().unwrap();
        let echo = "ipsec-3gpp; alg=hmac-sha-1-96; spi-c=3; spi-s=4; port-c=6000; port-s=6001";
        let mut session = test_session_with_sa(None, pcscf, Some(echo));
        session.registration_auth = Some(RegistrationAuth {
            authorization: "Digest username=\"001010000000000@ims.example.test\", nonce=\"n1\", response=\"r1\"".into(),
        });
        session.cseq = 40;
        session.registration_cseq = 7;
        let cfg = test_register_config();
        let dereg = session.build_deregister(&cfg, None);
        let m = &dereg.message;
        assert!(
            m.starts_with("REGISTER sip:ims.example.test SIP/2.0\r\n"),
            "the refresh's home-domain Request-URI: {m}"
        );
        assert!(m.contains("CSeq: 7 REGISTER\r\n"), "{m}");
        assert_eq!(session.registration_cseq, 8, "the next REGISTER follows it");
        assert_eq!(session.cseq, 40, "the shared counter is not touched");
        assert!(m.contains("Expires: 0\r\n"), "{m}");
        assert!(
            m.contains("Authorization: Digest username=\"001010000000000@ims.example.test\", nonce=\"n1\", response=\"r1\"\r\n"),
            "{m}"
        );
        assert!(m.contains("P-Access-Network-Info: 3GPP-WLAN\r\n"), "{m}");
        assert!(m.contains(&format!("Security-Verify: {echo}\r\n")), "{m}");
    }

    /// Only this request's own final answer counts: the registration's other
    /// requests share its Call-ID, and an earlier REGISTER shares its method.
    #[test]
    fn a_deregister_is_answered_only_by_its_own_transaction() {
        let mut session = test_session_with_sa(None, "192.0.2.10:5060".parse().unwrap(), None);
        let dereg = session.build_deregister(&test_register_config(), None);
        let via = dereg
            .message
            .lines()
            .find(|l| l.starts_with("Via: "))
            .unwrap()
            .trim_start_matches("Via: ")
            .to_string();
        let answer = |via: &str, call_id: &str, cseq: &str| SipResponse {
            status: 200,
            reason: "OK".into(),
            headers: vec![
                ("Via".into(), via.into()),
                ("Call-ID".into(), call_id.into()),
                ("CSeq".into(), cseq.into()),
            ],
            body: String::new(),
        };
        assert!(dereg.answers(&answer(&via, "reg-1", "2 REGISTER")));
        assert!(!dereg.answers(&answer(&via, "reg-1", "2 OPTIONS")));
        assert!(!dereg.answers(&answer(&via, "reg-1", "1 REGISTER")));
        assert!(!dereg.answers(&answer(&via, "other", "2 REGISTER")));
        let other_branch = via.replace(";branch=z9hG4bK", ";branch=z9hG4bKx");
        assert!(!dereg.answers(&answer(&other_branch, "reg-1", "2 REGISTER")));
    }

    #[test]
    fn keepalive_and_unregister_echo_the_full_list_when_an_sa_is_negotiated() {
        let echo = security_verify_echo(&OFFERS);
        let sent = sent_by_session(Some(&echo));
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent[0].starts_with("OPTIONS "), "{}", sent[0]);
        assert!(sent[1].starts_with("REGISTER "), "{}", sent[1]);
        assert!(sent[1].contains("Expires: 0\r\n"), "{}", sent[1]);
        for req in &sent {
            assert!(req.contains("Require: sec-agree\r\n"), "{req}");
            assert!(req.contains("Proxy-Require: sec-agree\r\n"), "{req}");
            assert!(
                req.contains(&format!("Security-Verify: {echo}\r\n")),
                "full list expected in {req}"
            );
        }
    }

    #[test]
    fn keepalive_and_unregister_carry_no_sec_agree_without_an_sa() {
        let sent = sent_by_session(None);
        assert_eq!(sent.len(), 2, "{sent:?}");
        for req in &sent {
            assert!(
                !req.contains("sec-agree") && !req.contains("Security-Verify"),
                "{req}"
            );
        }
    }

    #[test]
    fn the_echo_exists_exactly_when_the_sa_does() {
        let addr: SocketAddr = "127.0.0.1:5060".parse().unwrap();
        let mut s = test_session_with_sa(None, addr, Some("v1"));
        assert_eq!(s.security_verify(), Some("v1"));
        // Not `cleanup()`: that would run `ip xfrm` against this fake SA.
        s.gm_state = None;
        assert_eq!(s.security_verify(), None, "no echo once the SA is gone");
        // A new registration that negotiated different offers replaces it.
        let fresh = test_session_with_sa(None, addr, Some("v2"));
        assert_eq!(fresh.security_verify(), Some("v2"));
    }

    // --- specs/170: a modem whose SIM is not ready is out of reach ----------

    /// A commander over a scripted modem that answers `AT+CPIN?` with `reply`.
    /// A socket stands in for the serial port, which CI does not have; the
    /// commander, its worker and its sync are the real ones.
    fn modem_answering_cpin(reply: &'static str) -> AtCommander {
        use crate::modules::at_worker::test_modem;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        ours.set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .expect("read timeout");
        test_modem::spawn(
            theirs,
            test_modem::Script::default().reply("AT+CPIN?", std::time::Duration::ZERO, reply),
        );
        AtCommander::start_for_test(ours, std::time::Duration::from_secs(2)).expect("open")
    }

    #[test]
    fn a_ready_sim_passes_the_check() {
        let mut at = modem_answering_cpin("\r\n+CPIN: READY\r\n\r\nOK\r\n");
        require_sim_ready(&mut at).expect("ready");
    }

    #[test]
    fn a_sim_that_is_not_ready_is_out_of_reach() {
        for (reply, status) in [
            ("\r\n+CPIN: SIM PIN\r\n\r\nOK\r\n", "SIM PIN"),
            ("\r\n+CME ERROR: 14\r\n", "14"),
            ("\r\n+CME ERROR: 10\r\n", "10"),
            ("\r\nERROR\r\n", "ERROR"),
        ] {
            let mut at = modem_answering_cpin(reply);
            let e = require_sim_ready(&mut at).expect_err(reply);
            assert!(matches!(e, BridgeError::SimNotReady(_)), "{reply}: {e:?}");
            assert!(e.is_sim_out_of_reach(), "{reply}");
            assert_eq!(
                e.to_string(),
                format!("discovery error: the modem's SIM is not ready: {status}")
            );
        }
    }
}
