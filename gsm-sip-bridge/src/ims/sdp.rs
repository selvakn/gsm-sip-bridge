//! Minimal SDP (RFC 4566) build/parse — just enough for a two-codec
//! (PCMU, AMR-WB) audio offer/answer, not a general-purpose SDP library.

use crate::amr_forward::params::{AmrLegParams, SdpLeg};
use crate::error::{BridgeError, BridgeResult};
use crate::ims::amr_rtp::AmrKind;
use std::net::{IpAddr, SocketAddr};

/// The RTCP bandwidth this bridge's answer declares for active senders
/// (`b=RS:`) and other receivers (`b=RR:`) — TS 26.114 §6.2.10's customary
/// 3GPP defaults, in **bits per second** (RFC 3556 §2: unlike `b=AS:`,
/// these two are not in kilobits/second). specs/046-rtcp-reporting's
/// report cadence (`ims::rtcp::ReportSchedule`) derives its interval from
/// [`RTCP_SR_BANDWIDTH_BPS`] so the declaration and the actual send rate
/// agree by construction (FR-004).
pub(crate) const RTCP_SR_BANDWIDTH_BPS: u32 = 800;
pub(crate) const RTCP_RR_BANDWIDTH_BPS: u32 = 2400;

const PCMU_PAYLOAD_TYPE: u8 = 0;
/// Dynamic payload type (RFC 3551 §6: 96-127 range) chosen for AMR-WB —
/// arbitrary but must match between the `a=rtpmap`/`a=fmtp` lines here and
/// whatever `parse_answer` compares the answer's payload type against.
const AMR_WB_PAYLOAD_TYPE: u8 = 96;
/// RFC 4733 `telephone-event` payload types `build_offer` offers, one per
/// audio clock rate (RFC 4733 §2.1 ties the event clock to the audio it
/// accompanies). The dynamic numbers Jio itself uses; neither collides with the
/// audio payload types above. `parse_answer` recognises an answer's DTMF by
/// these numbers, the same way it recognises the codec by its own.
const DTMF_WB_PAYLOAD_TYPE: u8 = 105;
const DTMF_NB_PAYLOAD_TYPE: u8 = 100;

/// The clock rate `build_offer` gave `telephone-event` payload type `pt`, or
/// `None` when `pt` is not one of its DTMF payload types.
fn offered_dtmf_rate(pt: u8) -> Option<u32> {
    match pt {
        DTMF_WB_PAYLOAD_TYPE => Some(16000),
        DTMF_NB_PAYLOAD_TYPE => Some(8000),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegotiatedCodec {
    Pcmu,
    /// AMR narrowband (`AMR/8000`). Offered by carriers on mobile-terminating
    /// calls where the originating leg is narrowband — Airtel was observed
    /// offering it *alone*, with no AMR-WB and no PCMU, so it is not optional
    /// if inbound calls are to be answerable in general.
    AmrNb,
    AmrWb,
    /// Uncompressed 16-bit PCM at 16 kHz (`L16/16000`, RFC 3551 §4.5.11:
    /// big-endian samples, no header). Only ever used on the **veth link**
    /// between Agent A and Agent B, never toward a carrier.
    ///
    /// It exists to carry a carrier's AMR-WB call to Agent B's PJSIP leg
    /// without first squeezing it through 8 kHz µ-law. Compression would be
    /// pointless there: the veth is a point-to-point link inside one host, so
    /// its 256 kbit/s costs nothing, and being uncompressed it is both lossless
    /// and free of any codec to implement — Agent A already holds 16 kHz PCM
    /// the moment it has decoded the carrier's AMR-WB frame.
    L16,
}

impl NegotiatedCodec {
    /// The codec's own sample rate — the rate its PCM is decoded to and
    /// encoded from, and the rate its RTP timestamps tick at.
    pub fn sample_rate(&self) -> u32 {
        match self {
            Self::Pcmu | Self::AmrNb => 8000,
            Self::AmrWb | Self::L16 => 16000,
        }
    }

    /// Samples in one 20 ms frame at this codec's rate (the ptime every leg
    /// here uses: 160 at 8 kHz, 320 at 16 kHz).
    pub fn frame_samples(&self) -> usize {
        self.sample_rate() as usize / 50
    }

    /// The name as it appears in an `a=rtpmap` line.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Pcmu => "PCMU",
            Self::AmrNb => "AMR",
            Self::AmrWb => "AMR-WB",
            Self::L16 => "L16",
        }
    }
}

/// The codec `build_answer` selected, with everything the media path needs to
/// actually speak it: the offer's payload-type number (dynamic for both AMR
/// flavours — never assume 96) and its RTP framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChosenCodec {
    pub codec: NegotiatedCodec,
    pub payload_type: u8,
    /// True for RFC 4867 octet-aligned framing, false for bandwidth-efficient
    /// (bit-packed). Not a preference we get to make — it is declared by the
    /// offer's `a=fmtp` for this payload type. Meaningless for PCMU.
    pub octet_aligned: bool,
    /// The RFC 4733 `telephone-event` payload type this leg negotiated: the
    /// one our answer echoed back from the far end's offer, or, on a leg where
    /// we made the offer (`offered_chosen_codec`), the one the far end's
    /// answer accepted. `None` when the offer or the answer carried no
    /// `telephone-event` at all — nowhere a DTMF relay can put an event even
    /// if the far leg sends one.
    pub dtmf_payload_type: Option<u8>,
    /// The clock rate of that `telephone-event`, from the same `a=rtpmap`.
    /// RFC 4733 counts an event's duration in it, and it need not match
    /// either the audio codec or the other leg: an answer falls back to
    /// another rate's event when there is none at the codec's, and a
    /// wideband veth leg can face a narrowband carrier. A relay between legs
    /// whose event clocks differ rescales each event's duration. `Some`
    /// exactly when `dtmf_payload_type` is.
    pub dtmf_clock_rate: Option<u32>,
    /// The AMR modes this leg agreed on (RFC 4867 §8.1 `mode-set`), bit `n`
    /// for mode `n`: the offer's own on a leg we answered, which the answer
    /// echoes, or the far end's answer's on a leg we offered. `None` when no
    /// `mode-set` was stated, or it could not be read, and for PCMU and L16.
    /// The transcoder encodes only in a mode this set includes.
    pub mode_set: Option<u16>,
}

impl ChosenCodec {
    /// This leg's `telephone-event` as `(payload type, clock rate)`, or
    /// `None` when it negotiated none.
    pub fn telephone_event(&self) -> Option<(u8, u32)> {
        self.dtmf_payload_type.zip(self.dtmf_clock_rate)
    }
}

fn ip_addrtype(ip: IpAddr) -> &'static str {
    if ip.is_ipv6() {
        "IP6"
    } else {
        "IP4"
    }
}

/// Build an SDP offer, `session_id` as the `o=` origin id (any
/// stable-enough number; a random one is fine, this isn't a re-INVITE that
/// needs monotonic versioning). Always offers PCMU (payload type 0, no
/// negotiation needed, universally supported); additionally offers AMR-WB
/// (dynamic payload type 96, `octet-align=1` — RFC 4867's *default* is the
/// bit-packed "bandwidth-efficient" mode, which this client doesn't
/// implement, so this must be explicit) when `offer_amr_wb` is true — the
/// caller's job to only pass `true` when a real AMR-WB codec is actually
/// linked in (see `amr_safe::is_available()`), since offering a codec we
/// can't actually encode/decode would be worse than not offering it.
/// Which formats to offer, and in what order.
///
/// Order is not cosmetic: a carrier picks the first payload type it also
/// supports, so listing narrowband first gets narrowband. A live VoLTE call to
/// Vodafone India negotiated PCMU purely because it led the list — the offer
/// did include AMR-WB — which made the call's audio narrowband and any quality
/// judgement from it meaningless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecOffer {
    /// Narrowband only — the build has no wideband codec linked.
    PcmuOnly,
    /// Narrowband first, wideband second. **The historical order**, kept for
    /// the VoWiFi path so its offer stays byte-identical (FR-020). Carriers on
    /// that path require wideband and reject a PCMU-only offer anyway, so the
    /// ordering never mattered there.
    PcmuThenWideband,
    /// Wideband first. What a call wants when the audio quality is the point.
    WidebandThenPcmu,
}

impl CodecOffer {
    /// Picks the best offer this build can make.
    pub fn preferring_wideband(wideband_available: bool) -> Self {
        if wideband_available {
            CodecOffer::WidebandThenPcmu
        } else {
            CodecOffer::PcmuOnly
        }
    }

    /// The historical VoWiFi ordering.
    pub fn legacy(wideband_available: bool) -> Self {
        if wideband_available {
            CodecOffer::PcmuThenWideband
        } else {
            CodecOffer::PcmuOnly
        }
    }
}

/// Build our own SDP offer for `offer`'s formats (see [`CodecOffer`]).
///
/// `offer_dtmf` adds RFC 4733 `telephone-event` at each clock rate the audio
/// is offered at (`DTMF_WB_PAYLOAD_TYPE` at 16 kHz with AMR-WB,
/// `DTMF_NB_PAYLOAD_TYPE` at 8 kHz). A call whose offer has none cannot carry
/// a keypress to the carrier at all: the answer has no event payload type to
/// send it with, and the phone's DTMF arrives as events, not as tones in the
/// audio. Only a caller that relays DTMF should pass `true`; one that decodes
/// every packet it receives as audio would decode the events as noise.
pub fn build_offer(
    local_ip: IpAddr,
    rtp_port: u16,
    session_id: u64,
    offer: CodecOffer,
    offer_dtmf: bool,
) -> String {
    let addrtype = ip_addrtype(local_ip);
    let dtmf: &[(u8, u32)] = match (offer_dtmf, offer) {
        (false, _) => &[],
        (true, CodecOffer::PcmuOnly) => &[(DTMF_NB_PAYLOAD_TYPE, 8000)],
        (true, CodecOffer::PcmuThenWideband | CodecOffer::WidebandThenPcmu) => {
            &[(DTMF_WB_PAYLOAD_TYPE, 16000), (DTMF_NB_PAYLOAD_TYPE, 8000)]
        }
    };
    let mut payload_types = match offer {
        CodecOffer::PcmuOnly => PCMU_PAYLOAD_TYPE.to_string(),
        CodecOffer::PcmuThenWideband => {
            format!("{PCMU_PAYLOAD_TYPE} {AMR_WB_PAYLOAD_TYPE}")
        }
        CodecOffer::WidebandThenPcmu => {
            format!("{AMR_WB_PAYLOAD_TYPE} {PCMU_PAYLOAD_TYPE}")
        }
    };
    for (pt, _) in dtmf {
        payload_types.push_str(&format!(" {pt}"));
    }

    let mut sdp = format!(
        "v=0\r\n\
         o=- {session_id} {session_id} IN {addrtype} {local_ip}\r\n\
         s=gsm-sip-bridge test call\r\n\
         c=IN {addrtype} {local_ip}\r\n\
         t=0 0\r\n\
         m=audio {rtp_port} RTP/AVP {payload_types}\r\n",
    );
    // rtpmap lines follow the same order as the m= line, so the preference is
    // stated consistently rather than only in the payload-type list.
    let wideband_rtpmap = format!(
        "a=rtpmap:{AMR_WB_PAYLOAD_TYPE} AMR-WB/16000\r\n\
         a=fmtp:{AMR_WB_PAYLOAD_TYPE} octet-align=1\r\n",
    );
    let pcmu_rtpmap = format!("a=rtpmap:{PCMU_PAYLOAD_TYPE} PCMU/8000\r\n");
    match offer {
        CodecOffer::PcmuOnly => sdp.push_str(&pcmu_rtpmap),
        CodecOffer::PcmuThenWideband => {
            sdp.push_str(&pcmu_rtpmap);
            sdp.push_str(&wideband_rtpmap);
        }
        CodecOffer::WidebandThenPcmu => {
            sdp.push_str(&wideband_rtpmap);
            sdp.push_str(&pcmu_rtpmap);
        }
    }
    for (pt, rate) in dtmf {
        sdp.push_str(&format!(
            "a=rtpmap:{pt} telephone-event/{rate}\r\na=fmtp:{pt} 0-15\r\n"
        ));
    }
    sdp.push_str("a=sendrecv\r\n");
    sdp
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdpAnswer {
    pub remote_rtp: SocketAddr,
    pub codec: NegotiatedCodec,
    /// The `telephone-event` payload type the answer accepted from those
    /// `build_offer` offered, preferring the one at `codec`'s clock rate.
    /// `None` when the answer lists none, which it always does to an offer
    /// built without DTMF.
    pub dtmf_payload_type: Option<u8>,
    /// The `mode-set` the answer states for `codec` ([`amr_mode_set`]). An
    /// answerer may restrict the modes when the offer left them open, as
    /// `build_offer` does (RFC 4867 §8.3.1).
    pub mode_set: Option<u16>,
}

/// Parse an SDP answer body down to just what's needed to send/receive
/// RTP: the connection address (`c=`), the `m=audio` port, and which codec
/// the answer selected (identified by comparing its payload type against
/// the ones we offered — RFC 3264 requires the answer's payload type on a
/// re-used dynamic number to mean what the offer said it meant, so this
/// doesn't need to re-parse the answer's own `a=rtpmap`). DTMF is recognised
/// the same way, by the `telephone-event` numbers `build_offer` uses — unless
/// the answer's own `a=rtpmap` maps that number to something else.
pub fn parse_answer(body: &str) -> BridgeResult<SdpAnswer> {
    let mut conn_ip: Option<IpAddr> = None;
    let mut rtp_port: Option<u16> = None;
    let mut payload_type: Option<u8> = None;
    // The payload types after the selected one, and the audio section's own
    // `a=rtpmap` encoding names — only for telling which is DTMF.
    let mut other_pts: Vec<u8> = Vec::new();
    let mut rtpmap_names: std::collections::HashMap<u8, String> = std::collections::HashMap::new();
    let mut fmtps: std::collections::HashMap<u8, String> = std::collections::HashMap::new();
    let mut in_audio = false;

    for line in body.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("c=IN ") {
            // "IP4 1.2.3.4" or "IP6 2001:db8::1". Only *replace* a value we
            // already have when this line actually parses — RFC 4566 allows a
            // `c=` per media section as well as one at session level, and
            // assigning `.ok()` unconditionally let a later unparseable one
            // (a hostname, say) discard a perfectly good address and fail the
            // call with "missing c= connection address".
            if let Some(addr) = rest
                .split_whitespace()
                .nth(1)
                .and_then(|a| a.parse::<IpAddr>().ok())
            {
                conn_ip = Some(addr);
            }
        } else if let Some(rest) = line.strip_prefix("m=audio ") {
            // "<port> RTP/AVP <pt> [<pt> ...]" — take the first payload type.
            let mut fields = rest.split_whitespace();
            rtp_port = fields.next().and_then(|p| p.parse().ok());
            payload_type = fields.nth(1).and_then(|pt| pt.parse().ok());
            other_pts = fields.filter_map(|pt| pt.parse().ok()).collect();
            rtpmap_names.clear();
            fmtps.clear();
            in_audio = true;
        } else if line.starts_with("m=") {
            in_audio = false;
        } else if let (true, Some(rest)) = (in_audio, line.strip_prefix("a=rtpmap:")) {
            // "<pt> <name>/<rate>[/<params>]"
            let mut parts = rest.splitn(2, ' ');
            if let (Some(pt), Some(name)) = (
                parts.next().and_then(|p| p.parse::<u8>().ok()),
                parts.next().and_then(|nr| nr.split('/').next()),
            ) {
                rtpmap_names.insert(pt, name.trim().to_ascii_uppercase());
            }
        } else if let (true, Some(rest)) = (in_audio, line.strip_prefix("a=fmtp:")) {
            // "<pt> <parameters>"
            if let Some((pt, parameters)) = rest.split_once(' ') {
                if let Ok(pt) = pt.parse::<u8>() {
                    fmtps.insert(pt, parameters.trim().to_string());
                }
            }
        }
    }

    let conn_ip = conn_ip
        .ok_or_else(|| BridgeError::Ims("SDP answer missing c= connection address".into()))?;
    let rtp_port =
        rtp_port.ok_or_else(|| BridgeError::Ims("SDP answer missing m=audio port".into()))?;
    let payload_type = payload_type
        .ok_or_else(|| BridgeError::Ims("SDP answer's m=audio line has no payload type".into()))?;

    let codec = match payload_type {
        PCMU_PAYLOAD_TYPE => NegotiatedCodec::Pcmu,
        AMR_WB_PAYLOAD_TYPE => NegotiatedCodec::AmrWb,
        other => {
            return Err(BridgeError::Ims(format!(
                "SDP answer selected an unoffered/unsupported payload type: {other}"
            )))
        }
    };

    let dtmf: Vec<(u8, u32)> = other_pts
        .iter()
        .filter_map(|&pt| Some((pt, offered_dtmf_rate(pt)?)))
        .filter(|(pt, _)| {
            rtpmap_names
                .get(pt)
                .is_none_or(|name| name == "TELEPHONE-EVENT")
        })
        .collect();
    // RFC 4733 §2.1: the event stream's clock is the audio's. Fall back to the
    // other rate rather than none, as `build_answer_for` does.
    let dtmf_payload_type = dtmf
        .iter()
        .find(|(_, rate)| *rate == codec.sample_rate())
        .or_else(|| dtmf.first())
        .map(|(pt, _)| *pt);

    Ok(SdpAnswer {
        remote_rtp: SocketAddr::new(conn_ip, rtp_port),
        codec,
        dtmf_payload_type,
        mode_set: fmtps
            .get(&payload_type)
            .and_then(|fmtp| amr_mode_set(codec, fmtp)),
    })
}

/// The session description's `o=` origin line (RFC 4566 §5.2), trimmed —
/// `None` when the body has none.
///
/// RFC 3264 §8 ties a session description's identity to this line: a party
/// that changes anything in its SDP must increment the version on it, and one
/// that changes nothing must keep it byte-for-byte. Comparing it is how
/// `agent::reinvite` tells a carrier's session-refresh re-INVITE (same origin
/// line) from a real media modification (a new version).
pub fn origin_line(body: &str) -> Option<&str> {
    body.lines()
        .map(str::trim)
        .find(|line| line.starts_with("o="))
}

/// The `<sess-version>` of the body's `o=` line (RFC 4566 §5.2).
pub fn origin_version(body: &str) -> Option<u64> {
    origin_line(body)?
        .split_whitespace()
        .nth(2)
        .and_then(|version| version.parse().ok())
}

/// `body` with its `o=` line's `<sess-version>` set to `version`, every
/// other byte as it was. `None` when it has no `o=` line of six fields.
pub fn with_origin_version(body: &str, version: u64) -> Option<String> {
    let origin = origin_line(body)?;
    let mut fields: Vec<&str> = origin.split_whitespace().collect();
    if fields.len() != 6 {
        return None;
    }
    let version = version.to_string();
    fields[2] = &version;
    Some(body.replacen(origin, &fields.join(" "), 1))
}

/// The first payload type on the `m=audio` line — the format an answer
/// selected (RFC 3264 §6.1: the answerer lists what it will send, preferred
/// first). `None` when there is no `m=audio` line or it lists none.
pub fn first_audio_payload_type(body: &str) -> Option<u8> {
    body.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("m=audio "))
        .and_then(|rest| rest.split_whitespace().nth(2))
        .and_then(|pt| pt.parse().ok())
}

/// Every payload type on the first `m=audio` line, recognised or not, in
/// order. [`SdpOffer::offered`] keeps only the codecs this bridge knows, so it
/// cannot tell a number the offer left out from one it gave to, say, EVS.
pub fn audio_payload_types(body: &str) -> Vec<u8> {
    body.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("m=audio "))
        .map(|rest| {
            rest.split_whitespace()
                .skip(2)
                .filter_map(|pt| pt.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The `ChosenCodec` for an answer to `build_offer`'s offer that selected
/// `codec` and accepted `dtmf_payload_type` (an [`SdpAnswer`]'s two fields),
/// when `codec` is one `build_offer` actually offers (PCMU or AMR-WB) — `None`
/// for anything else (`AmrNb`, `L16`), which an answer can only select by
/// carrier/handset misbehavior, not a codec we'd ever have agreed to.
///
/// Originally private to `agent::origination` (shared there between
/// `finish_origination`'s codec resolution and
/// `tick_pending_origination`'s early-media relay start,
/// specs/037-p-early-media); promoted here (specs/047-offerless-invite-sms-
/// reassembly, SDP-04) once `agent::inbound`'s offerless-INVITE path needed
/// the identical mapping — it belongs beside `build_offer` because it is
/// `build_offer`'s own contract (what it offers, and at which fixed payload
/// type), not any one caller's.
pub(crate) fn offered_chosen_codec(
    codec: NegotiatedCodec,
    dtmf_payload_type: Option<u8>,
    mode_set: Option<u16>,
) -> Option<ChosenCodec> {
    let (payload_type, octet_aligned) = match codec {
        NegotiatedCodec::Pcmu => (PCMU_PAYLOAD_TYPE, false),
        NegotiatedCodec::AmrWb => (AMR_WB_PAYLOAD_TYPE, true),
        _ => return None,
    };
    // The answer must use the offer's numbering (RFC 3264 §6.1), so the
    // clock is the one `build_offer` gave that number.
    let dtmf = dtmf_payload_type.and_then(|pt| Some((pt, offered_dtmf_rate(pt)?)));
    Some(ChosenCodec {
        codec,
        payload_type,
        octet_aligned,
        dtmf_payload_type: dtmf.map(|(pt, _)| pt),
        dtmf_clock_rate: dtmf.map(|(_, rate)| rate),
        mode_set,
    })
}

/// One codec offered in an inbound SDP offer, in the order its payload type
/// appeared on the `m=audio` line — the payload type is whatever number the
/// offerer chose (unlike `build_offer`'s own fixed `PCMU_PAYLOAD_TYPE`/
/// `AMR_WB_PAYLOAD_TYPE`, an inbound offer's dynamic payload type for AMR-WB
/// isn't guaranteed to be 96), which `build_answer` must echo back verbatim
/// per RFC 3264 §6.1 (the answer reuses the offer's own payload type
/// numbers, it doesn't renumber them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedCodec {
    pub payload_type: u8,
    pub codec: NegotiatedCodec,
    /// The offer's own `a=fmtp` parameters for this payload type, verbatim
    /// (empty when it had none).
    ///
    /// These must be *echoed*, not invented: AMR's `octet-align` is a
    /// declarative parameter (RFC 4867 §8.1) — the answerer may not flip it,
    /// it only states which framing the sender uses for that payload type. A
    /// carrier commonly offers AMR twice, once bandwidth-efficient and once
    /// octet-aligned, on two different payload types; answering the
    /// bandwidth-efficient one with `octet-align=1` is self-contradictory and
    /// gets the call torn down immediately (observed on Airtel: BYE ~250ms
    /// after our 200 OK).
    pub fmtp: String,
}

/// The `mode-set` an AMR `a=fmtp` states for `codec` (RFC 4867 §8.1), as a
/// bit per mode: `None` when there is none, `codec` is not AMR, or it names
/// no mode, or one the codec does not have (AMR has modes 0 to 7, AMR-WB 0 to
/// 8), which leaves nothing this side could keep to.
pub fn amr_mode_set(codec: NegotiatedCodec, fmtp: &str) -> Option<u16> {
    let modes = match codec {
        NegotiatedCodec::AmrNb => 8,
        NegotiatedCodec::AmrWb => 9,
        NegotiatedCodec::Pcmu | NegotiatedCodec::L16 => return None,
    };
    let value = fmtp.split(';').find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("mode-set")
            .then_some(value)
    })?;
    value
        .split(',')
        .try_fold(0u16, |set, mode| {
            let mode: u16 = mode.trim().parse().ok()?;
            // `then`, not `then_some`: the shift must wait for the range
            // check, as `1 << 16` on a `u16` panics in a debug build.
            (mode < modes).then(|| set | 1 << mode)
        })
        .filter(|&set| set != 0)
}

impl OfferedCodec {
    /// Whether this payload type is framed octet-aligned (RFC 4867 §4.4)
    /// rather than bandwidth-efficient (§4.3). Both are supported — see
    /// `ims::amr_rtp` — so this selects which framing the media path must use,
    /// and is never something we get to choose for ourselves.
    pub fn is_octet_aligned(&self) -> bool {
        self.fmtp
            .split(';')
            .map(|p| p.trim().replace(' ', ""))
            .any(|p| p == "octet-align=1")
    }
}

impl SdpOffer {
    /// The negotiated parameters of the AMR leg `chosen` selected from this
    /// offer, for the passthrough compatibility check (specs/120). `None`
    /// when `chosen` is not an AMR codec of this offer, or its parameters are
    /// malformed (the call is then simply not forwarded).
    pub fn amr_leg_params(&self, chosen: &ChosenCodec) -> Option<AmrLegParams> {
        let flavour = match chosen.codec {
            NegotiatedCodec::AmrNb => AmrKind::Nb,
            NegotiatedCodec::AmrWb => AmrKind::Wb,
            _ => return None,
        };
        let offered = self
            .offered
            .iter()
            .find(|o| o.payload_type == chosen.payload_type)?;
        // The forwarder relabels events between the legs but never touches
        // their durations, and the client leg's event is always at the
        // codec's rate (`vowifi::forward`). A carrier event at another rate
        // is left out, so a client with DTMF declines forwarding
        // (`Reason::Dtmf`) and the call is transcoded, which rescales them.
        let dtmf_payload_type = chosen
            .telephone_event()
            .filter(|&(_, clock)| clock == chosen.codec.sample_rate())
            .map(|(pt, _)| pt);
        AmrLegParams::from_sdp(&SdpLeg {
            flavour,
            fmtp: &offered.fmtp,
            payload_type: chosen.payload_type,
            dtmf_payload_type,
            // The offer states no `ptime` of its own that we keep: the answer
            // asks for 20 ms, which is what the carrier then sends.
            ptime_ms: None,
            maxptime_ms: self.maxptime,
        })
        .ok()
    }
}

/// What an offer's audio section stated about which way media will flow
/// (RFC 3264 §6.1). `SendRecv` is both the default when no `a=`-level
/// direction attribute is present, and this bridge's own long-standing
/// unconditional answer — this type exists so the answer can start saying
/// something else when the offer actually did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaDirection {
    #[default]
    SendRecv,
    SendOnly,
    RecvOnly,
    Inactive,
}

impl MediaDirection {
    /// What an answer that is willing to send and receive states for a
    /// stream offered with this direction (RFC 3264 §6.1): a `sendonly`
    /// offer is answered `recvonly`, a `recvonly` one `sendonly`, and the
    /// others in kind.
    pub fn answered(self) -> Self {
        match self {
            Self::SendOnly => Self::RecvOnly,
            Self::RecvOnly => Self::SendOnly,
            Self::Inactive => Self::Inactive,
            Self::SendRecv => Self::SendRecv,
        }
    }

    /// The SDP attribute stating this direction (RFC 4566 §6), without its
    /// line ending.
    pub fn attribute(self) -> &'static str {
        match self {
            Self::SendRecv => "a=sendrecv",
            Self::SendOnly => "a=sendonly",
            Self::RecvOnly => "a=recvonly",
            Self::Inactive => "a=inactive",
        }
    }

    /// Whether the party whose SDP states this direction sends media.
    pub fn sends(self) -> bool {
        matches!(self, Self::SendRecv | Self::SendOnly)
    }

    /// Whether the party whose SDP states this direction receives media.
    pub fn receives(self) -> bool {
        matches!(self, Self::SendRecv | Self::RecvOnly)
    }

    /// The direction that sends and receives exactly as stated.
    pub fn from_flags(sends: bool, receives: bool) -> Self {
        match (sends, receives) {
            (true, true) => Self::SendRecv,
            (true, false) => Self::SendOnly,
            (false, true) => Self::RecvOnly,
            (false, false) => Self::Inactive,
        }
    }

    /// This direction limited to what `other` also allows: it sends only if
    /// both send, and receives only if both receive. How an answer to the
    /// carrier is narrowed by the phone/PBX's own hold (specs/166
    /// contracts/sip-behaviour.md): a `sendrecv` answer while the phone holds
    /// with `sendonly` is `sendonly`.
    pub fn narrowed_by(self, other: Self) -> Self {
        Self::from_flags(
            self.sends() && other.sends(),
            self.receives() && other.receives(),
        )
    }

    /// The direction a `phone_hold` control message names (specs/166), or
    /// `None` for one this build does not know.
    pub fn from_phone_hold(direction: &str) -> Option<Self> {
        match direction {
            "sendrecv" => Some(Self::SendRecv),
            "sendonly" => Some(Self::SendOnly),
            "recvonly" => Some(Self::RecvOnly),
            "inactive" => Some(Self::Inactive),
            _ => None,
        }
    }

    /// How a `phone_hold` control message names this direction.
    pub fn as_phone_hold(self) -> &'static str {
        match self {
            Self::SendRecv => "sendrecv",
            Self::SendOnly => "sendonly",
            Self::RecvOnly => "recvonly",
            Self::Inactive => "inactive",
        }
    }
}

/// One `m=` section from the offer this bridge will not negotiate — a
/// second audio line, video, text, application, anything (specs/043
/// SDP-01). Declined per RFC 3264 §6 by echoing it back with port `0`; no
/// `c=` line is needed since the session-level one already covers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclinedMedia {
    /// The media type word from the offer's `m=` line, e.g. `"video"`,
    /// `"text"`, or `"audio"` for a duplicate audio section.
    pub kind: String,
    /// That section's own transport token, echoed verbatim — a declined
    /// section's transport is not this bridge's concern.
    pub proto: String,
    /// That section's format-list, echoed verbatim; the port being `0` is
    /// what marks the section declined, not the format list.
    pub fmts: String,
    /// Whether this section appeared before the negotiated audio section
    /// in the offer, so the answer can reproduce the same relative order.
    pub before_audio: bool,
}

/// RFC 3312 §5's `status-type` — which segment of the call a QoS
/// precondition line describes. **Not** inverted at parse time: values
/// here are stored exactly as the offer wrote them (offer-relative).
/// RFC 3312 §4 defines these relative to whoever generated the SDP —
/// `Local` in the offer is the *offerer's* (caller's) own segment, and
/// `Remote` is what the offerer believes about the far end (this
/// bridge's segment); both invert when this bridge builds its answer
/// (specs/048 research.md Decision 1). Getting this backwards means
/// fabricating a confirmation for a segment this bridge doesn't control —
/// verified against the actual RFC text, not recalled from memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QosStatusType {
    E2e,
    Local,
    Remote,
}

/// RFC 3312 §5's `strength-tag` on an `a=des:qos` line — how firmly the
/// offerer wants this precondition met before the call may proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QosStrength {
    Mandatory,
    Optional,
    None,
    Failure,
    /// An unrecognized strength token — treated permissively, same posture
    /// as an unrecognized `m=` transport token (specs/043 SDP-03's
    /// research.md Decision 1), not a reason to fail the parse.
    Unknown,
}

/// RFC 3312 §5's `direction-tag` — the same four wire tokens
/// (`none`/`send`/`recv`/`sendrecv`) mean different things depending on
/// which line they appear on: on `a=des:qos` it names which direction(s)
/// of the media stream the desired strength applies to; on
/// `a=curr:qos`/`a=conf:qos` it is a *status* value (how much of the
/// resource is currently/confirmed ready), not a media direction
/// (specs/048 research.md Decision 6). Kept as one type since the wire
/// encoding is identical either way — the field name at each use site
/// carries the semantic difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QosDirection {
    None,
    Send,
    Recv,
    SendRecv,
}

/// One `a=des:qos <strength> <status-type> <direction>` line from the
/// offer's audio section, stored offer-relative (see [`QosStatusType`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QosDesired {
    pub strength: QosStrength,
    pub status_type: QosStatusType,
    pub direction: QosDirection,
}

/// One `a=curr:qos <status-type> <direction>` line from the offer's audio
/// section — the offerer's own self-reported current status, stored
/// offer-relative. Never used to synthesize a claim this bridge didn't
/// itself confirm; only ever mirrored through unaltered (specs/048 User
/// Story 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QosStatus {
    pub status_type: QosStatusType,
    pub met: QosDirection,
}

pub struct SdpOffer {
    pub remote_rtp: SocketAddr,
    /// Recognized codecs from the offer, in `m=audio` payload-type order.
    /// Payload types on the `m=audio` line with no matching `a=rtpmap` (or
    /// naming an unrecognized codec) are silently omitted rather than
    /// rejected outright — an offer can list codecs we don't support
    /// alongside ones we do, and that isn't itself an error.
    pub offered: Vec<OfferedCodec>,
    /// `telephone-event` payload types the offer carried, as
    /// `(payload_type, clock_rate)` in `m=audio` order.
    ///
    /// Not a codec — it is RFC 4733 DTMF — but TS 26.114 makes it mandatory for
    /// MMTEL voice, and an answer that drops it is rejected outright. Measured
    /// on Jio 2026-08-14: the dialog established, the ACK arrived, and 2ms
    /// later the carrier sent `BYE` with
    /// `Reason: SIP;cause=503;text="PO: SIP SDP Protocol Error."` — our answer
    /// had selected AMR-WB and silently omitted the two `telephone-event`
    /// payloads (16000 and 8000) the offer listed.
    pub dtmf: Vec<(u8, u32)>,
    /// The offer's `a=maxptime`, if it carried one.
    ///
    /// TS 26.114 §6.2.2 has the UE state both `ptime` and `maxptime` for
    /// AMR/AMR-WB; we only ever sent `ptime`. Echoed rather than asserted, so
    /// the answer never claims a longer packetisation than the offerer allows.
    pub maxptime: Option<u32>,
    /// What the audio section itself stated about direction (specs/043
    /// SDP-02) — mirrored, not copied, into the answer by `build_answer_for`.
    pub direction: MediaDirection,
    /// The audio section's raw `m=` transport token (e.g. `"RTP/AVP"`),
    /// captured but not validated here — see [`DeclinedMedia`] and
    /// specs/043 SDP-03's research.md Decision 1 for why this stays
    /// permissive: the caller decides what an unrecognized token means.
    pub proto: String,
    /// Every `m=` section in the offer other than the negotiated audio one,
    /// in original order (specs/043 SDP-01).
    pub other_media: Vec<DeclinedMedia>,
    /// The audio section's explicit RTCP port (RFC 3605 `a=rtcp:<port>`),
    /// when it names one. `None` on a missing, zero, or unparseable value —
    /// parsed permissively, in keeping with this module's established
    /// posture (see `proto` above): a bad value falls back to the RTP+1
    /// convention (specs/046-rtcp-reporting FR-016) rather than failing the
    /// offer. Only the port form is read; RFC 3605's optional address form
    /// is not — the peer address is already known from the media
    /// negotiation, and honouring a *different* address for RTCP would
    /// contradict this bridge's own RTCP source-trust boundary
    /// (`ims::rtcp::SourceGuard`).
    pub rtcp: Option<u16>,
    /// Every `a=des:qos` line in the selected audio section, in original
    /// order, offer-relative (specs/048 MT-06).
    pub preconditions: Vec<QosDesired>,
    /// Every `a=curr:qos` line in the selected audio section, in original
    /// order, offer-relative — the offerer's own self-report, read but
    /// never asserted over (specs/048 MT-06, User Story 3).
    pub offerer_curr: Vec<QosStatus>,
}

/// Parse an inbound SDP offer (the inverse of `build_offer`): the connection
/// address, the `m=audio` port, and which of the listed payload types are
/// codecs this client recognizes (by matching each payload type's
/// `a=rtpmap:<pt> <name>/<rate>` line against PCMU/8000 and AMR-WB/16000).
/// RFC 3312 §5's `status-type` token, offer-relative (not inverted here —
/// see [`QosStatusType`]'s doc comment).
fn parse_qos_status_type(token: &str) -> Option<QosStatusType> {
    match token {
        "e2e" => Some(QosStatusType::E2e),
        "local" => Some(QosStatusType::Local),
        "remote" => Some(QosStatusType::Remote),
        _ => None,
    }
}

/// RFC 3312 §5's `strength-tag` token. Unlike the status-type and
/// direction tokens (which gate whether the whole line is usable at all),
/// an unrecognized strength falls back to [`QosStrength::Unknown`] rather
/// than discarding the line — permissive, matching `proto`'s posture.
fn parse_qos_strength(token: &str) -> QosStrength {
    match token {
        "mandatory" => QosStrength::Mandatory,
        "optional" => QosStrength::Optional,
        "none" => QosStrength::None,
        "failure" => QosStrength::Failure,
        _ => QosStrength::Unknown,
    }
}

/// RFC 3312 §5's `direction-tag` token — shared wire encoding for both a
/// desired direction (`a=des`) and a current-status value (`a=curr`/
/// `a=conf`); see [`QosDirection`]'s doc comment.
fn parse_qos_direction(token: &str) -> Option<QosDirection> {
    match token {
        "none" => Some(QosDirection::None),
        "send" => Some(QosDirection::Send),
        "recv" => Some(QosDirection::Recv),
        "sendrecv" => Some(QosDirection::SendRecv),
        _ => None,
    }
}

pub fn parse_offer(body: &str) -> BridgeResult<SdpOffer> {
    let mut conn_ip: Option<IpAddr> = None;
    let mut rtp_port: Option<u16> = None;
    let mut listed_pts: Vec<u8> = Vec::new();
    let mut rtpmap: std::collections::HashMap<u8, (String, u32)> = std::collections::HashMap::new();
    let mut fmtp: std::collections::HashMap<u8, String> = std::collections::HashMap::new();
    let mut maxptime: Option<u32> = None;
    let mut proto = String::new();
    let mut rtcp_port: Option<u16> = None;
    let mut session_direction = MediaDirection::default();
    let mut audio_direction: Option<MediaDirection> = None;
    let mut other_media: Vec<DeclinedMedia> = Vec::new();
    let mut preconditions: Vec<QosDesired> = Vec::new();
    let mut offerer_curr: Vec<QosStatus> = Vec::new();

    // An SDP body can hold several media sections, and payload-type numbers are
    // scoped to the section they appear in — the *same* number can mean
    // different things in two sections. PJSIP's own offer does exactly this:
    // it puts `L16/16000` on payload type 100 under `m=audio`, then a T.140
    // text stream that reuses 100 for `red/1000` under `m=text`. Attributes are
    // therefore only collected while inside the audio section (RFC 4566 §5.14:
    // a media section runs until the next `m=` line), or a later section's
    // rtpmap would silently redefine an audio codec out of existence.
    //
    // Only the *first* `m=audio` section is ever negotiated — a later one
    // (another audio line, or a video/text/application section) is recorded
    // as `other_media` and declined in the answer (RFC 3264 §6) rather than
    // silently overwriting the first or being dropped with no trace
    // (specs/043 SDP-01).
    let mut in_audio = false;
    let mut audio_seen = false;
    let mut seen_media = false;

    for line in body.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("m=") {
            seen_media = true;
            if !audio_seen && rest.starts_with("audio ") {
                in_audio = true;
                audio_seen = true;
                let mut fields = rest["audio ".len()..].split_whitespace();
                rtp_port = fields.next().and_then(|p| p.parse().ok());
                proto = fields.next().unwrap_or_default().to_string();
                listed_pts = fields.filter_map(|pt| pt.parse().ok()).collect();
            } else {
                in_audio = false;
                // "<kind> <port> <proto> <fmt-list...>" — the port is
                // ignored: this section is declined regardless of what it
                // asked for.
                let mut fields = rest.split_whitespace();
                let kind = fields.next().unwrap_or_default().to_string();
                let _port = fields.next();
                let section_proto = fields.next().unwrap_or_default().to_string();
                let fmts: Vec<&str> = fields.collect();
                other_media.push(DeclinedMedia {
                    kind,
                    proto: section_proto,
                    fmts: fmts.join(" "),
                    before_audio: !audio_seen,
                });
            }
        } else if let Some(rest) = line.strip_prefix("c=IN ") {
            // Session-level (before any `m=`) or the audio section's own — but
            // never another section's, which may point somewhere else entirely.
            if in_audio || !seen_media {
                let addr_str = rest.split_whitespace().nth(1);
                if let Some(addr_str) = addr_str {
                    conn_ip = addr_str.parse().ok();
                }
            }
        } else if let Some(dir) = match line {
            "a=sendonly" => Some(MediaDirection::SendOnly),
            "a=recvonly" => Some(MediaDirection::RecvOnly),
            "a=inactive" => Some(MediaDirection::Inactive),
            "a=sendrecv" => Some(MediaDirection::SendRecv),
            _ => None,
        } {
            // RFC 4566 §5.14: a session-level direction attribute (before
            // any `m=` line) applies to every media section that doesn't
            // state its own — recognized here regardless of the `!in_audio`
            // guard below, which only gates attributes that are meaningless
            // outside a media section (rtpmap/fmtp/maxptime). A direction
            // attribute under some *other*, later media section is neither
            // session-level nor the audio section's own, and is correctly
            // ignored (specs/043 SDP-02, PR review 2026-08-27).
            if in_audio {
                audio_direction = Some(dir);
            } else if !seen_media {
                session_direction = dir;
            }
        } else if !in_audio {
            continue;
        } else if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            // "<pt> <name>/<rate>[/<params>]"
            let mut parts = rest.splitn(2, ' ');
            let Some(pt) = parts.next().and_then(|p| p.parse::<u8>().ok()) else {
                continue;
            };
            let Some(name_rate) = parts.next() else {
                continue;
            };
            let mut nr = name_rate.splitn(2, '/');
            let (Some(name), Some(rate_str)) = (nr.next(), nr.next()) else {
                continue;
            };
            let Some(rate) = rate_str.split('/').next().and_then(|r| r.parse().ok()) else {
                continue;
            };
            rtpmap.insert(pt, (name.to_ascii_uppercase(), rate));
        } else if let Some(rest) = line.strip_prefix("a=maxptime:") {
            maxptime = rest.trim().parse().ok();
        } else if let Some(rest) = line.strip_prefix("a=rtcp:") {
            // RFC 3605 §2.1: "<port>[ <nettype> <addrtype> <address>]" —
            // only the port is read (see `SdpOffer::rtcp`'s doc comment).
            // A missing, non-numeric, or zero value is not an error: it
            // just means there's nothing to override the RTP+1 convention
            // with (specs/046-rtcp-reporting FR-016).
            rtcp_port = rest
                .split_whitespace()
                .next()
                .and_then(|p| p.parse::<u16>().ok())
                .filter(|&p| p != 0);
        } else if let Some(rest) = line.strip_prefix("a=fmtp:") {
            // "<pt> <params>"
            let mut parts = rest.splitn(2, ' ');
            let Some(pt) = parts.next().and_then(|p| p.parse::<u8>().ok()) else {
                continue;
            };
            if let Some(params) = parts.next() {
                fmtp.insert(pt, params.trim().to_string());
            }
        } else if let Some(rest) = line.strip_prefix("a=des:qos ") {
            // RFC 3312 §5: "<strength> <status-type> <direction>". A line
            // whose tokens don't parse is skipped outright (permissive,
            // specs/048 research.md Decision 6) rather than failing the
            // whole offer over one malformed precondition line.
            let mut parts = rest.split_whitespace();
            if let (Some(strength), Some(status_type), Some(direction)) =
                (parts.next(), parts.next(), parts.next())
            {
                if let (Some(status_type), Some(direction)) = (
                    parse_qos_status_type(status_type),
                    parse_qos_direction(direction),
                ) {
                    preconditions.push(QosDesired {
                        strength: parse_qos_strength(strength),
                        status_type,
                        direction,
                    });
                }
            }
        } else if let Some(rest) = line.strip_prefix("a=curr:qos ") {
            // RFC 3312 §5: "<status-type> <direction>" (a status value on
            // this line, not a media direction — see `QosDirection`'s doc
            // comment).
            let mut parts = rest.split_whitespace();
            if let (Some(status_type), Some(met)) = (parts.next(), parts.next()) {
                if let (Some(status_type), Some(met)) =
                    (parse_qos_status_type(status_type), parse_qos_direction(met))
                {
                    offerer_curr.push(QosStatus { status_type, met });
                }
            }
        }
    }

    // The audio section's own direction attribute overrides the
    // session-level one if both are present (RFC 4566 §5.14); absent
    // either, the default is `SendRecv`.
    let direction = audio_direction.unwrap_or(session_direction);

    let conn_ip = conn_ip
        .ok_or_else(|| BridgeError::Ims("SDP offer missing c= connection address".into()))?;
    let rtp_port =
        rtp_port.ok_or_else(|| BridgeError::Ims("SDP offer missing m=audio port".into()))?;
    if listed_pts.is_empty() {
        return Err(BridgeError::Ims(
            "SDP offer's m=audio line lists no payload types".into(),
        ));
    }

    let mut dtmf = Vec::new();
    for pt in &listed_pts {
        if let Some((name, rate)) = rtpmap.get(pt) {
            if name == "TELEPHONE-EVENT" {
                dtmf.push((*pt, *rate));
            }
        }
    }

    let mut offered = Vec::new();
    for pt in listed_pts {
        let codec = if pt == PCMU_PAYLOAD_TYPE {
            // PCMU's payload type is statically assigned (RFC 3551 §6) —
            // recognized even without an explicit a=rtpmap line, same as a
            // real UA would.
            Some(NegotiatedCodec::Pcmu)
        } else if let Some((name, rate)) = rtpmap.get(&pt) {
            match (name.as_str(), *rate) {
                ("PCMU", 8000) => Some(NegotiatedCodec::Pcmu),
                ("AMR", 8000) => Some(NegotiatedCodec::AmrNb),
                ("AMR-WB", 16000) => Some(NegotiatedCodec::AmrWb),
                // Only ever seen on the veth link, where the offerer is Agent
                // B's PJSIP. A carrier offering L16 would be extraordinary,
                // and answering it would still be correct.
                ("L16", 16000) => Some(NegotiatedCodec::L16),
                _ => None,
            }
        } else {
            None
        };
        if let Some(codec) = codec {
            offered.push(OfferedCodec {
                payload_type: pt,
                codec,
                fmtp: fmtp.get(&pt).cloned().unwrap_or_default(),
            });
        }
    }

    Ok(SdpOffer {
        remote_rtp: SocketAddr::new(conn_ip, rtp_port),
        offered,
        dtmf,
        maxptime,
        direction,
        proto,
        other_media,
        rtcp: rtcp_port,
        preconditions,
        offerer_curr,
    })
}

/// One `a=curr:qos` line this bridge's answer will emit — already
/// answer-relative (i.e. already inverted from whatever the offer said, per
/// RFC 3312 §5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QosAnswerLine {
    pub status_type: QosStatusType,
    pub met: QosDirection,
}

/// The bridge's own accept/decline decision for an offer's precondition
/// content, computed once per inbound INVITE from the parsed offer (specs/048
/// MT-06). Mirrors the existing `unsupported_required_extensions`
/// outcome shape (proceed vs. decline), but decided from the SDP body
/// rather than the `Require` header alone — see research.md Decisions 1-2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreconditionVerdict {
    /// No precondition lines, or every one is honestly answerable. Both lists
    /// are answer-relative, in offer order: `current` renders as
    /// `a=curr:qos`, `desired` as `a=des:qos`.
    Proceed {
        current: Vec<QosAnswerLine>,
        desired: Vec<QosDesired>,
    },
    /// At least one `e2e`/`mandatory` line cannot be honestly confirmed
    /// without a synchronization mechanism (`UPDATE`/`100rel`) this bridge
    /// does not implement (research.md Decision 2).
    Decline,
}

/// RFC 3312 §4/§5.2: `send`/`recv` are relative to whoever generated the
/// SDP, exactly like `local`/`remote` (research.md Decision 1) — the
/// offerer's "send" (offerer→answerer) is the answerer's "recv", and vice
/// versa. `SendRecv`/`None` are direction-symmetric and pass through
/// unchanged. Every offer-relative direction this bridge carries into its
/// own answer must go through this, or the answer names the wrong half of
/// an asymmetric precondition (Greptile review, PR #68).
fn invert_qos_direction(direction: QosDirection) -> QosDirection {
    match direction {
        QosDirection::Send => QosDirection::Recv,
        QosDirection::Recv => QosDirection::Send,
        QosDirection::SendRecv => QosDirection::SendRecv,
        QosDirection::None => QosDirection::None,
    }
}

/// RFC 3312 §5.2 Table 4: the offer's `local` is the answer's `remote` and
/// vice versa; `e2e` is not relative.
fn invert_qos_status_type(status_type: QosStatusType) -> QosStatusType {
    match status_type {
        QosStatusType::Local => QosStatusType::Remote,
        QosStatusType::Remote => QosStatusType::Local,
        QosStatusType::E2e => QosStatusType::E2e,
    }
}

/// Decide whether `offer`'s precondition content (if any) can be honoured,
/// and what the answer should say about it. RFC 3312 §4's local/remote
/// tags are relative to whoever generated the SDP and invert between offer
/// and answer — see [`QosStatusType`]'s doc comment and research.md
/// Decision 1.
///
/// Current status (`a=curr:qos`):
/// - this bridge's own segment (the offer's `Remote`, inverted to `Local`)
///   is always met, in exactly the direction asked;
/// - the offerer's own segment (the offer's `Local`, inverted to `Remote`)
///   is mirrored from the offer's `a=curr:qos local`, never asserted;
/// - `e2e` is reported only as met as the offerer says it is (its
///   `a=curr:qos e2e`, else its `a=curr:qos local`), else `none` (specs/088
///   Clarification Q3) — this bridge can't vouch for the offerer's half. At
///   `mandatory` strength `e2e` cannot be unilaterally confirmed at all, so
///   the call is declined.
///
/// Desired status (`a=des:qos`): every offer line, inverted, at the same
/// strength — RFC 3312 §5.2 never lets the answer downgrade it (specs/088).
///
/// Never `a=conf:qos` (specs/088 research.md Decision 8): RFC 3312 §6 needs
/// it only from a UAS that cannot meet the mandatory preconditions on its
/// own, and receiving it obliges the carrier to send an `UPDATE` once they
/// are met — which this bridge would answer `405`.
pub fn precondition_verdict(offer: &SdpOffer) -> PreconditionVerdict {
    let mut current = Vec::new();

    // What the offerer itself says about the end-to-end status, inverted.
    let offerer_e2e = offer
        .offerer_curr
        .iter()
        .find(|s| s.status_type == QosStatusType::E2e)
        .or_else(|| {
            offer
                .offerer_curr
                .iter()
                .find(|s| s.status_type == QosStatusType::Local)
        })
        .map_or(QosDirection::None, |s| invert_qos_direction(s.met));

    for line in &offer.preconditions {
        match line.status_type {
            QosStatusType::Remote => {
                // This bridge's own segment (once inverted to `Local`).
                // There is no real reservation delay on this bridge's
                // media relay, so whatever direction(s) the offer asked
                // for are always already met — see spec.md "Why this
                // exists". Reported as exactly the requested direction,
                // not unconditionally `sendrecv`: the relay's own
                // capability is always full-duplex, but the answer
                // states what was asked, not more than was asked
                // (Greptile review, PR #68).
                current.push(QosAnswerLine {
                    status_type: QosStatusType::Local,
                    met: invert_qos_direction(line.direction),
                });
            }
            QosStatusType::E2e => {
                if line.strength == QosStrength::Mandatory {
                    // Cannot be honestly confirmed without hearing the
                    // offerer's own segment status back — no `UPDATE`,
                    // no `100rel` (research.md Decision 2).
                    return PreconditionVerdict::Decline;
                }
                current.push(QosAnswerLine {
                    status_type: QosStatusType::E2e,
                    met: offerer_e2e,
                });
            }
            QosStatusType::Local => {
                // The offerer's own segment (once inverted to `Remote`).
                // This bridge has no basis to confirm or deny it — handled
                // below, from `offer.offerer_curr`, not here.
            }
        }
    }

    // The offerer's own self-reported current status (specs/048 User Story
    // 3): mirrored through inverted — both the status-type (`Local`→`Remote`)
    // and the direction (`invert_qos_direction`) — never a value this
    // bridge computed itself.
    for status in &offer.offerer_curr {
        if status.status_type == QosStatusType::Local {
            current.push(QosAnswerLine {
                status_type: QosStatusType::Remote,
                met: invert_qos_direction(status.met),
            });
        }
    }

    let desired = offer
        .preconditions
        .iter()
        .map(|line| QosDesired {
            strength: line.strength,
            status_type: invert_qos_status_type(line.status_type),
            direction: invert_qos_direction(line.direction),
        })
        .collect();

    PreconditionVerdict::Proceed { current, desired }
}

/// The halves of `desired` that `met` does not cover.
fn qos_shortfall(desired: QosDirection, met: QosDirection) -> QosDirection {
    let has = |d: QosDirection, half: QosDirection| d == half || d == QosDirection::SendRecv;
    let send = has(desired, QosDirection::Send) && !has(met, QosDirection::Send);
    let recv = has(desired, QosDirection::Recv) && !has(met, QosDirection::Recv);
    match (send, recv) {
        (true, true) => QosDirection::SendRecv,
        (true, false) => QosDirection::Send,
        (false, true) => QosDirection::Recv,
        (false, false) => QosDirection::None,
    }
}

/// The offerer's own mandatory preconditions it says are not yet met: every
/// `a=des:qos mandatory local <dir>` whose `a=curr:qos local` (absent = none)
/// does not cover `<dir>`, as `(Local, <the missing halves>)`, offer-relative.
///
/// Diagnostic only (specs/088 FR-018a, Clarification Q2): the call proceeds
/// anyway — waiting for the offerer to finish its reservation would need the
/// `UPDATE` this bridge does not implement, and the carrier's own policy, not
/// ours, governs whether its segment is ready.
pub fn offerer_unmet_mandatory(offer: &SdpOffer) -> Vec<(QosStatusType, QosDirection)> {
    let met = offer
        .offerer_curr
        .iter()
        .find(|s| s.status_type == QosStatusType::Local)
        .map_or(QosDirection::None, |s| s.met);
    offer
        .preconditions
        .iter()
        .filter(|d| d.strength == QosStrength::Mandatory && d.status_type == QosStatusType::Local)
        .map(|d| qos_shortfall(d.direction, met))
        .filter(|missing| *missing != QosDirection::None)
        .map(|missing| (QosStatusType::Local, missing))
        .collect()
}

fn qos_status_type_token(status_type: QosStatusType) -> &'static str {
    match status_type {
        QosStatusType::E2e => "e2e",
        QosStatusType::Local => "local",
        QosStatusType::Remote => "remote",
    }
}

fn qos_direction_token(direction: QosDirection) -> &'static str {
    match direction {
        QosDirection::None => "none",
        QosDirection::Send => "send",
        QosDirection::Recv => "recv",
        QosDirection::SendRecv => "sendrecv",
    }
}

/// `None` for [`QosStrength::Unknown`]: there is no token to echo, so that
/// line is left out of the answer rather than invented.
fn qos_strength_token(strength: QosStrength) -> Option<&'static str> {
    match strength {
        QosStrength::Mandatory => Some("mandatory"),
        QosStrength::Optional => Some("optional"),
        QosStrength::None => Some("none"),
        QosStrength::Failure => Some("failure"),
        QosStrength::Unknown => None,
    }
}

/// Which codec of a **carrier's** offer we'd answer with, if any — the single
/// source of truth for that decision, so a caller deciding *whether* to accept
/// a call (`ims::agent`) can't drift out of sync with `build_answer`, which
/// decides what to actually answer.
///
/// Preference order depends on whether the bridge can carry wideband end to
/// end (`wideband`: Agent B's PJSIP leg runs a 16 kHz conference bridge, and
/// the veth link between the agents can carry `L16/16000`):
///
/// * **wideband** — AMR-WB, then PCMU, then AMR-NB. The carrier's AMR-WB is
///   real 16 kHz audio, so taking PCMU instead would throw away half the band
///   at the very first hop; transcoding AMR-WB to L16 costs a decode but loses
///   nothing.
/// * **narrowband** (`wideband = false`, or no AMR codec linked in) — PCMU,
///   then AMR-WB, then AMR-NB: the historical order, which prefers the codec
///   that relays straight through with no transcode at all, since with an
///   8 kHz bridge downstream there is no wideband left to preserve anyway.
///
/// Either way a carrier that offers only narrowband (PCMU and/or AMR-NB, which
/// Airtel does on some calls) is answered exactly as before.
///
/// Within an AMR flavour, octet-aligned framing is preferred over
/// bandwidth-efficient purely because it's the simpler path; both are
/// supported (`ims::amr_rtp`). Crucially the framing is *read from the offer*,
/// never asserted — `octet-align` is declarative (RFC 4867 §8.1), so
/// answering a bandwidth-efficient payload type with `octet-align=1` is a
/// contradiction rather than a negotiation, and gets the call torn down.
pub fn select_codec(
    offer: &SdpOffer,
    amr_available: bool,
    wideband: bool,
) -> Option<&OfferedCodec> {
    select_codec_with(offer, amr_available, wideband, AnswerPreference::Legacy)
}

/// Which codec to answer a mobile-terminating call with, when the fallback
/// order matters as much as the first choice.
///
/// # Why this exists (specs/017 T027, research R7)
///
/// Feature 016 measured what the equivalent *offer*-side decision costs:
/// putting narrowband first made the carrier select it and packet loss went
/// from 0.3% to 13.6% — a 45-fold difference — because the network grants the
/// conversational-voice bearer based on what was negotiated. Answering a call
/// carelessly reproduces that in the direction that matters more, since an
/// inbound call is a real conversation rather than a test.
///
/// The first choice is not where the risk is: both variants prefer AMR-WB.
/// **The risk is the fallback**, when the caller's offer has no AMR-WB — and
/// that is exactly where the two paths must diverge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerPreference {
    /// The Wi-Fi path's long-standing order: AMR-WB, then **PCMU**, then
    /// AMR-NB. Preserved byte-for-byte because that path is in production and
    /// must not change behaviour (specs/017 FR-020).
    Legacy,
    /// For calls arriving over the cellular registration: AMR-WB, then
    /// **AMR-NB**, then PCMU.
    ///
    /// The single difference from [`Legacy`](Self::Legacy) is that AMR-NB
    /// outranks PCMU. AMR is the 3GPP-native codec family the voice bearer is
    /// specified around; PCMU on a cellular IMS leg is the odd one out. When
    /// the caller offers AMR-NB and PCMU but no AMR-WB, answering with PCMU
    /// risks the network declining to treat the call as conversational voice
    /// — the same class of mistake feature 016 paid for, and the reason that
    /// decision is not left to whichever branch happened to be written first.
    Cellular,
}

impl AnswerPreference {
    /// The Wi-Fi path's preference. Named rather than defaulted so that
    /// choosing it is visible at the call site.
    pub fn legacy() -> Self {
        AnswerPreference::Legacy
    }

    /// The cellular path's preference — keeps 3GPP-native codecs ahead of
    /// PCMU so the voice bearer is not put at risk by the fallback.
    pub fn cellular() -> Self {
        AnswerPreference::Cellular
    }
}

/// [`select_codec`] with the fallback order stated explicitly.
///
/// `wideband == false` means the caller does not want AMR-WB at all, and both
/// preferences collapse to the historical narrowband-first order — that path
/// is unchanged for either transport.
pub fn select_codec_with(
    offer: &SdpOffer,
    amr_available: bool,
    wideband: bool,
    preference: AnswerPreference,
) -> Option<&OfferedCodec> {
    let pick = |codec: NegotiatedCodec| -> Option<&OfferedCodec> {
        if !amr_available && codec != NegotiatedCodec::Pcmu {
            return None;
        }
        pick_offered(offer, codec)
    };

    if wideband && amr_available {
        match preference {
            AnswerPreference::Legacy => pick(NegotiatedCodec::AmrWb)
                .or_else(|| pick(NegotiatedCodec::Pcmu))
                .or_else(|| pick(NegotiatedCodec::AmrNb)),
            AnswerPreference::Cellular => pick(NegotiatedCodec::AmrWb)
                .or_else(|| pick(NegotiatedCodec::AmrNb))
                .or_else(|| pick(NegotiatedCodec::Pcmu)),
        }
    } else {
        pick(NegotiatedCodec::Pcmu)
            .or_else(|| pick(NegotiatedCodec::AmrWb))
            .or_else(|| pick(NegotiatedCodec::AmrNb))
    }
}

/// Which codec of **Agent B's veth-link** offer Agent A answers with. A
/// different decision from `select_codec`'s: this peer is our own PJSIP, the
/// link is a lossless point-to-point one inside the host, and the only thing
/// that matters is not narrowing the carrier's audio on the way through.
///
/// So: `L16/16000` when the carrier leg is wideband and PJSIP offered L16,
/// otherwise PCMU — which keeps every narrowband call on exactly the path it
/// took before this existed, payload-for-payload. If PJSIP offered neither
/// (an L16-less build with PCMU disabled, say), there is nothing to answer
/// with and the call is declined rather than answered into silence.
pub fn select_veth_codec(offer: &SdpOffer, wideband: bool) -> Option<&OfferedCodec> {
    if wideband {
        if let Some(l16) = pick_offered(offer, NegotiatedCodec::L16) {
            return Some(l16);
        }
    }
    pick_offered(offer, NegotiatedCodec::Pcmu)
}

/// The offer's entry for `codec`, preferring an octet-aligned payload type
/// when the offer lists more than one (see `select_codec`).
fn pick_offered(offer: &SdpOffer, codec: NegotiatedCodec) -> Option<&OfferedCodec> {
    let of_codec = || offer.offered.iter().filter(|c| c.codec == codec);
    of_codec()
        .find(|c| c.is_octet_aligned())
        .or_else(|| of_codec().next())
}

/// Build an SDP answer to a carrier's `offer`, choosing one codec per
/// `select_codec` (see there for the preference order and what `wideband`
/// changes). Errors if the offer contains no codec we can answer with — an
/// offer we can neither decode nor pass through isn't answerable. Returns the
/// SDP body and the codec it selected, so the caller doesn't have to re-parse
/// its own answer to know which one won.
#[allow(clippy::too_many_arguments)]
pub fn build_answer(
    local_ip: IpAddr,
    rtp_port: u16,
    session_id: u64,
    offer: &SdpOffer,
    amr_available: bool,
    wideband: bool,
    preference: AnswerPreference,
    declared_rtcp_port: Option<u16>,
) -> BridgeResult<(String, ChosenCodec)> {
    let chosen =
        select_codec_with(offer, amr_available, wideband, preference).ok_or_else(|| {
            BridgeError::Ims("SDP offer has no codec this client can answer with".into())
        })?;
    Ok(build_answer_for(
        local_ip,
        rtp_port,
        session_id,
        chosen,
        offer,
        declared_rtcp_port,
    ))
}

/// Build an SDP answer to Agent B's veth-link `offer`, choosing one codec per
/// `select_veth_codec`. Never declares an `a=rtcp` port — RTCP reporting is
/// scoped to the carrier leg only (specs/046-rtcp-reporting FR-023); this
/// leg's `b=RS:`/`b=RR:` declaration stays unbacked, a deliberate residue
/// recorded there as FR-023a, not an oversight here.
pub fn build_veth_answer(
    local_ip: IpAddr,
    rtp_port: u16,
    session_id: u64,
    offer: &SdpOffer,
    wideband: bool,
) -> BridgeResult<(String, ChosenCodec)> {
    let chosen = select_veth_codec(offer, wideband).ok_or_else(|| {
        BridgeError::Ims("veth-link SDP offer has neither L16/16000 nor PCMU".into())
    })?;
    Ok(build_answer_for(
        local_ip, rtp_port, session_id, chosen, offer, None,
    ))
}

/// The answer to a carrier's re-offer on a call that is already up (RFC 3264
/// §8), accepting `chosen` from `offer`. It is rendered as [`build_answer`]
/// renders one, but as the next version of `previous`, the SDP this side last
/// sent the carrier: the same `o=` line with its version incremented by one
/// (§8: "the version in the origin field MUST increment by one from the
/// previous SDP"), and the same `s=` line, connection address, media port and
/// `a=rtcp`, since this side's media endpoint does not move. `Err` when
/// `previous` lacks any of them.
pub fn build_reanswer(
    previous: &str,
    chosen: &OfferedCodec,
    offer: &SdpOffer,
    phone: MediaDirection,
) -> BridgeResult<(String, ChosenCodec)> {
    let origin = origin_line(previous)
        .ok_or_else(|| BridgeError::Ims("our previous SDP has no o= line".into()))?;
    let next_origin = next_origin_version(origin)?;
    let session_name = previous
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("s="))
        .ok_or_else(|| BridgeError::Ims("our previous SDP has no s= line".into()))?;
    let ours = parse_offer(previous)?;
    let (body, chosen) = build_answer_for(
        ours.remote_rtp.ip(),
        ours.remote_rtp.port(),
        0,
        chosen,
        offer,
        ours.rtcp,
    );
    // The answer states what this side does: the RFC 3264 §6.1 answer to the
    // carrier's direction, narrowed by the phone/PBX's own hold (specs/166).
    let answered = offer.direction.answered().attribute();
    let narrowed = offer.direction.answered().narrowed_by(phone).attribute();
    let body = body
        .split_inclusive("\r\n")
        .map(|line| {
            if line.starts_with("o=") {
                format!("{next_origin}\r\n")
            } else if line.starts_with("s=") {
                format!("{session_name}\r\n")
            } else if line.trim_end() == answered {
                format!("{narrowed}\r\n")
            } else {
                line.to_string()
            }
        })
        .collect();
    Ok((body, chosen))
}

/// This side's hold or resume offer for a call's carrier leg (specs/166,
/// RFC 3264 §8.4): `local_sdp`, the SDP this side last sent, at its next
/// `o=` version, stating `direction` for the audio and nothing else changed.
pub fn build_hold_reoffer(local_sdp: &str, direction: MediaDirection) -> BridgeResult<String> {
    restate_direction(local_sdp, direction)
}

/// `previous`, an SDP this side sent, as its next version stating
/// `direction` for its audio and nothing else changed: the `o=` version plus
/// one (RFC 3264 §8), every direction attribute dropped, and `direction`
/// stated once in the audio section, where the old one stood or else at its
/// end.
///
/// For a same-version offer the SDP this side last sent does not answer. An
/// offerless refresh's `200 OK` carries this side's offer; when the carrier's
/// answer in the `ACK` holds the call (`sendonly`), that offer still says
/// `sendrecv`, and the carrier's next refresh re-offers its `sendonly` SDP
/// unchanged. RFC 3264 §8 allows the previous SDP to be resent only when it
/// is a valid answer, and §6.1 answers `sendonly` with `recvonly` or
/// `inactive`.
pub fn restate_direction(previous: &str, direction: MediaDirection) -> BridgeResult<String> {
    let origin = origin_line(previous)
        .ok_or_else(|| BridgeError::Ims("our previous SDP has no o= line".into()))?;
    let next_origin = next_origin_version(origin)?;
    let is_direction = |line: &str| {
        [
            MediaDirection::SendRecv,
            MediaDirection::SendOnly,
            MediaDirection::RecvOnly,
            MediaDirection::Inactive,
        ]
        .iter()
        .any(|d| d.attribute() == line)
    };
    let mut out = String::new();
    let mut in_audio = false;
    let mut seen_audio = false;
    let mut stated = false;
    for line in previous.lines().map(str::trim_end) {
        if line.starts_with("m=") {
            if in_audio && !stated {
                out.push_str(&format!("{}\r\n", direction.attribute()));
                stated = true;
            }
            in_audio = line.starts_with("m=audio");
            seen_audio |= in_audio;
        }
        if line.starts_with("o=") {
            out.push_str(&format!("{next_origin}\r\n"));
        } else if is_direction(line) {
            if in_audio && !stated {
                out.push_str(&format!("{}\r\n", direction.attribute()));
                stated = true;
            }
        } else if !line.is_empty() {
            out.push_str(&format!("{line}\r\n"));
        }
    }
    if in_audio && !stated {
        out.push_str(&format!("{}\r\n", direction.attribute()));
    } else if !seen_audio {
        return Err(BridgeError::Ims(
            "our previous SDP has no audio section".into(),
        ));
    }
    Ok(out)
}

/// `origin` (an `o=` line) with its `<sess-version>` field incremented by one.
fn next_origin_version(origin: &str) -> BridgeResult<String> {
    // "o=<username> <sess-id> <sess-version> <nettype> <addrtype> <address>"
    let mut fields: Vec<String> = origin.split_whitespace().map(str::to_string).collect();
    let next = fields
        .get(2)
        .filter(|_| fields.len() == 6)
        .and_then(|version| version.parse::<u64>().ok())
        .and_then(|version| version.checked_add(1))
        .ok_or_else(|| BridgeError::Ims(format!("cannot version the o= line {origin:?}")))?;
    fields[2] = next.to_string();
    Ok(fields.join(" "))
}

/// Render an answer that accepts exactly `chosen`, echoing the offer's own
/// payload-type number (RFC 3264 §6.1) and — for AMR — its own `a=fmtp`
/// parameters verbatim rather than asserting our own: they describe how the
/// *offerer* frames what it sends, which is not ours to change.
///
/// `declared_rtcp_port` states an explicit `a=rtcp:` (RFC 3605) only when
/// `Some` — the tier-2 case from `ims::rtcp::bind_rtp_and_rtcp` where the
/// RTP+1 convention wasn't available. `None` (tier 1's convention, or tier
/// 3's no-RTCP-at-all) leaves the answer exactly as it was before this
/// feature (specs/046-rtcp-reporting contract C-1.1/C-1.2/C-1.3) — the
/// `b=AS:`/`b=RS:`/`b=RR:` lines below are unconditional either way.
fn build_answer_for(
    local_ip: IpAddr,
    rtp_port: u16,
    session_id: u64,
    chosen: &OfferedCodec,
    offer: &SdpOffer,
    declared_rtcp_port: Option<u16>,
) -> (String, ChosenCodec) {
    let addrtype = ip_addrtype(local_ip);
    let pt = chosen.payload_type;
    let dtmf = &offer.dtmf;
    let maxptime = offer.maxptime;

    // Keep the offer's `telephone-event` — see `SdpOffer::dtmf` for why
    // dropping it is fatal. Prefer the one whose clock rate matches the codec
    // we picked (RFC 4733 §2.1 ties the event stream's rate to the audio it
    // accompanies); fall back to the first offered rather than none.
    let chosen_rate = match chosen.codec {
        NegotiatedCodec::AmrWb | NegotiatedCodec::L16 => 16000,
        NegotiatedCodec::AmrNb | NegotiatedCodec::Pcmu => 8000,
    };
    let dtmf_pick = dtmf
        .iter()
        .find(|(_, rate)| *rate == chosen_rate)
        .or_else(|| dtmf.first());
    let (dtmf_pts, dtmf_lines) = match dtmf_pick {
        Some((dpt, drate)) => (
            format!(" {dpt}"),
            format!("a=rtpmap:{dpt} telephone-event/{drate}\r\na=fmtp:{dpt} 0-15\r\n"),
        ),
        None => (String::new(), String::new()),
    };
    // An offer may list AMR with no `a=fmtp` at all (T2's hold re-INVITE did,
    // 2026-11-21), and RFC 4566 §9 gives `a=fmtp` no empty form, so the line
    // is left out rather than sent as `a=fmtp:<pt> `. Without one, RFC 4867
    // §8.1's defaults apply on both sides, as the offer already meant.
    let fmtp_line = if chosen.fmtp.trim().is_empty() {
        String::new()
    } else {
        format!("a=fmtp:{pt} {fmtp}\r\n", fmtp = chosen.fmtp)
    };
    let rtpmap_line = match chosen.codec {
        NegotiatedCodec::Pcmu => format!("a=rtpmap:{pt} PCMU/8000\r\n"),
        NegotiatedCodec::L16 => format!("a=rtpmap:{pt} L16/16000\r\n"),
        NegotiatedCodec::AmrNb => format!("a=rtpmap:{pt} AMR/8000\r\n{fmtp_line}"),
        NegotiatedCodec::AmrWb => format!("a=rtpmap:{pt} AMR-WB/16000\r\n{fmtp_line}"),
    };

    let maxptime_line = match maxptime {
        Some(mp) => format!("a=maxptime:{mp}\r\n"),
        None => String::new(),
    };

    // Media and RTCP bandwidth. TS 26.114 §6.2.10 requires an IMS UE to state
    // `b=AS:` and the RTCP `b=RS:`/`b=RR:` pair for a voice stream, and we sent
    // none at all. Jio does send them (its own media SDP carries `b=AS:32`,
    // `b=RR:2400`, `b=RS:800`), and after echoing `telephone-event` and
    // `maxptime` this was the last spec-mandated element our answer omitted.
    //
    // `AS` is the codec's payload rate plus IPv4/UDP/RTP framing at a 20 ms
    // ptime (40 bytes of header every 20 ms ≈ 16 kbit/s), rounded the way the
    // 3GPP tables do. The RTCP values are the customary 3GPP defaults.
    let as_kbps = match chosen.codec {
        NegotiatedCodec::AmrNb => 41,
        NegotiatedCodec::AmrWb => 49,
        NegotiatedCodec::Pcmu => 80,
        // Only ever on the internal veth link: 16-bit 16 kHz PCM is 256 kbit/s.
        NegotiatedCodec::L16 => 280,
    };

    // Every `m=` section the offer had other than the one negotiated above
    // gets an explicit RFC 3264 §6 decline (port `0`) in the same relative
    // position — never silently omitted (specs/043 SDP-01). No `c=` line is
    // needed per declined section: the session-level one above already
    // covers it.
    let (mut before_lines, mut after_lines) = (String::new(), String::new());
    for dm in &offer.other_media {
        let line = if dm.fmts.is_empty() {
            format!("m={} 0 {}\r\n", dm.kind, dm.proto)
        } else {
            format!("m={} 0 {} {}\r\n", dm.kind, dm.proto, dm.fmts)
        };
        if dm.before_audio {
            before_lines.push_str(&line);
        } else {
            after_lines.push_str(&line);
        }
    }

    // Mirror what the offer's audio section actually stated about
    // direction (RFC 3264 §6.1) instead of always claiming two-way media
    // (specs/043 SDP-02). The relay's own send/receive behavior is
    // unchanged either way — this only affects what the answer says.
    let direction_line = format!("{}\r\n", offer.direction.answered().attribute());

    let rtcp_line = match declared_rtcp_port {
        Some(port) => format!("a=rtcp:{port}\r\n"),
        None => String::new(),
    };

    // Precondition status lines (specs/048 MT-06, specs/088) — only ever
    // present when the offer itself carried `a=des:qos`/`a=curr:qos` lines;
    // an ordinary offer (no preconditions) produces none, so this is a
    // pure addition with no effect on any offer shape that predates them.
    // `Decline` never reaches here: `handle_invite` declines the call with
    // `580` before `build_answer`/`build_veth_answer` is called (see
    // `agent::inbound::handle_invite`), so it renders as no lines.
    let mut qos_lines = String::new();
    if let PreconditionVerdict::Proceed { current, desired } = precondition_verdict(offer) {
        for line in current {
            qos_lines.push_str(&format!(
                "a=curr:qos {} {}\r\n",
                qos_status_type_token(line.status_type),
                qos_direction_token(line.met)
            ));
        }
        for line in desired {
            if let Some(strength) = qos_strength_token(line.strength) {
                qos_lines.push_str(&format!(
                    "a=des:qos {strength} {} {}\r\n",
                    qos_status_type_token(line.status_type),
                    qos_direction_token(line.direction)
                ));
            }
        }
    }

    let sdp = format!(
        "v=0\r\n\
         o=- {session_id} {session_id} IN {addrtype} {local_ip}\r\n\
         s=gsm-sip-bridge vowifi bridge\r\n\
         c=IN {addrtype} {local_ip}\r\n\
         t=0 0\r\n\
         {before_lines}\
         m=audio {rtp_port} RTP/AVP {pt}{dtmf_pts}\r\n\
         {rtcp_line}\
         b=AS:{as_kbps}\r\n\
         b=RS:{RTCP_SR_BANDWIDTH_BPS}\r\n\
         b=RR:{RTCP_RR_BANDWIDTH_BPS}\r\n\
         {rtpmap_line}\
         {dtmf_lines}\
         a=ptime:20\r\n\
         {maxptime_line}\
         {direction_line}\
         {qos_lines}\
         {after_lines}",
    );

    (
        sdp,
        ChosenCodec {
            codec: chosen.codec,
            payload_type: pt,
            octet_aligned: chosen.is_octet_aligned(),
            dtmf_payload_type: dtmf_pick.map(|(dpt, _)| *dpt),
            dtmf_clock_rate: dtmf_pick.map(|(_, drate)| *drate),
            // The answer echoes the offer's `a=fmtp`, so both sides keep to
            // the offer's `mode-set`.
            mode_set: amr_mode_set(chosen.codec, &chosen.fmtp),
        },
    )
}

#[cfg(test)]
mod codec_offer_tests {
    use super::*;

    /// The defect a live call exposed: the offer *did* include wideband, but
    /// narrowband led the list, so the carrier took narrowband and the call's
    /// audio — and any quality judgement from it — was worthless.
    #[test]
    fn preferring_wideband_lists_it_first_in_both_places() {
        let sdp = build_offer(
            "1.2.3.4".parse().unwrap(),
            40000,
            1,
            CodecOffer::WidebandThenPcmu,
            false,
        );

        assert!(
            sdp.contains("m=audio 40000 RTP/AVP 96 0\r\n"),
            "wideband must lead the payload-type list, got: {sdp}"
        );
        let amr_at = sdp.find("a=rtpmap:96 AMR-WB").unwrap();
        let pcmu_at = sdp.find("a=rtpmap:0 PCMU").unwrap();
        assert!(
            amr_at < pcmu_at,
            "rtpmap order must agree with the m= line, or the preference is stated twice \
             and inconsistently"
        );
    }

    #[test]
    fn every_offer_still_includes_narrowband_as_a_fallback() {
        for offer in [
            CodecOffer::PcmuOnly,
            CodecOffer::PcmuThenWideband,
            CodecOffer::WidebandThenPcmu,
        ] {
            let sdp = build_offer("1.2.3.4".parse().unwrap(), 40000, 1, offer, true);
            assert!(
                sdp.contains("a=rtpmap:0 PCMU/8000"),
                "{offer:?} dropped the narrowband fallback"
            );
        }
    }

    #[test]
    fn a_build_without_the_wideband_codec_never_offers_it() {
        // Offering a codec this build cannot encode would negotiate a call we
        // could not then carry.
        assert_eq!(CodecOffer::preferring_wideband(false), CodecOffer::PcmuOnly);
        assert_eq!(CodecOffer::legacy(false), CodecOffer::PcmuOnly);

        let sdp = build_offer(
            "1.2.3.4".parse().unwrap(),
            40000,
            1,
            CodecOffer::PcmuOnly,
            false,
        );
        assert!(!sdp.contains("AMR-WB"));
        assert!(sdp.contains("m=audio 40000 RTP/AVP 0\r\n"));
    }

    #[test]
    fn the_two_paths_choose_different_orders() {
        // VoLTE wants quality; VoWiFi keeps the order it has always sent.
        assert_eq!(
            CodecOffer::preferring_wideband(true),
            CodecOffer::WidebandThenPcmu
        );
        assert_eq!(CodecOffer::legacy(true), CodecOffer::PcmuThenWideband);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_line_finds_the_o_line_and_trims_it() {
        let body = "v=0\r\no=- 71848567 71848567 IN IP4 192.0.2.7  \r\ns=SBC call\r\n";
        assert_eq!(
            origin_line(body),
            Some("o=- 71848567 71848567 IN IP4 192.0.2.7")
        );
        assert_eq!(origin_line("v=0\r\ns=-\r\n"), None);
    }

    #[test]
    fn first_audio_payload_type_reads_the_m_line() {
        assert_eq!(
            first_audio_payload_type("v=0\r\nm=audio 4000 RTP/AVP 102 97\r\n"),
            Some(102)
        );
        assert_eq!(
            first_audio_payload_type("v=0\r\nm=video 4000 RTP/AVP 96\r\n"),
            None
        );
        assert_eq!(
            first_audio_payload_type("v=0\r\nm=audio 4000 RTP/AVP\r\n"),
            None
        );
    }

    /// Every number on the first `m=audio` line counts, codecs this bridge
    /// does not know included; a `m=` line of another kind does not.
    #[test]
    fn audio_payload_types_lists_the_whole_m_line() {
        assert_eq!(
            audio_payload_types(
                "v=0\r\nm=audio 4000 RTP/AVP 96 101 102 112\r\na=rtpmap:96 telephone-event/8000\r\n\
                 m=audio 4002 RTP/AVP 97\r\n"
            ),
            vec![96, 101, 102, 112]
        );
        assert!(audio_payload_types("v=0\r\nm=video 4000 RTP/AVP 96\r\n").is_empty());
        assert!(audio_payload_types("v=0\r\nm=audio 4000 RTP/AVP\r\n").is_empty());
    }

    /// specs/088 (#103): the SDP part of T2's multipart INVITE parses as the
    /// offer it is — including the `/1` channel count on every AMR rtpmap.
    #[test]
    fn the_t2_sdp_part_parses_to_its_offer() {
        use crate::ims::body::fixtures::T2_SDP;
        let offer = parse_offer(T2_SDP).unwrap();
        assert_eq!(offer.remote_rtp, "203.0.113.30:21892".parse().unwrap());
        assert_eq!(offer.proto, "RTP/AVP");
        let codecs: Vec<_> = offer
            .offered
            .iter()
            .map(|c| (c.payload_type, c.codec))
            .collect();
        assert_eq!(
            codecs,
            vec![
                (104, NegotiatedCodec::AmrWb),
                (110, NegotiatedCodec::AmrWb),
                (102, NegotiatedCodec::AmrNb),
                (108, NegotiatedCodec::AmrNb),
            ]
        );
        assert_eq!(offer.dtmf, vec![(96, 16000), (97, 8000)]);
    }

    /// An inbound offer listing exactly `codecs`, e.g. `[(0, "PCMU/8000")]`.
    fn offer_of(codecs: &[(u8, &str)]) -> SdpOffer {
        let pts = codecs
            .iter()
            .map(|(pt, _)| pt.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let mut body = format!(
            "v=0\r\no=- 1 1 IN IP4 5.6.7.8\r\ns=-\r\nc=IN IP4 5.6.7.8\r\n\
             t=0 0\r\nm=audio 40000 RTP/AVP {pts}\r\n"
        );
        for (pt, rtpmap) in codecs {
            body.push_str(&format!("a=rtpmap:{pt} {rtpmap}\r\n"));
            if rtpmap.starts_with("AMR") {
                body.push_str(&format!("a=fmtp:{pt} octet-align=1\r\n"));
            }
        }
        parse_offer(&body).expect("test offer must parse")
    }

    /// Jio's real mobile-terminating offer, captured 2026-08-15. It lists
    /// AMR-WB twice — `104` bandwidth-efficient then `110` octet-aligned — and
    /// the framing choice is the whole point of the fixture. Carrier
    /// infrastructure addresses only; no subscriber identifiers.
    const JIO_MT_OFFER: &str = "v=0\r\n\
         o=JIO_ISBC 1764081157 1764081157 IN IP4 ims.mnc869.mcc405.3gppnetwork.org\r\n\
         s=-\r\nc=IN IP4 10.56.159.86\r\nt=0 0\r\na=sendrecv\r\n\
         m=audio 19730 RTP/AVP 109 104 110 102 108 105 100\r\n\
         a=rtpmap:109 EVS/16000\r\n\
         a=fmtp:109 br=5.9-24.4;bw=nb-swb;evs-mode-switch=0;cmr=-1;max-red=220\r\n\
         a=rtpmap:104 AMR-WB/16000\r\n\
         a=rtpmap:110 AMR-WB/16000\r\n\
         a=rtpmap:102 AMR/8000\r\n\
         a=fmtp:102 mode-change-capability=2\r\n\
         a=rtpmap:108 AMR/8000\r\n\
         a=fmtp:108 octet-align=1; mode-change-capability=2\r\n\
         a=rtpmap:105 telephone-event/16000\r\na=fmtp:105 0-15\r\n\
         a=rtpmap:100 telephone-event/8000\r\na=fmtp:100 0-15\r\n\
         a=sendrecv\r\na=ptime:20\r\na=maxptime:240\r\n\
         a=fmtp:104 mode-set=0,1,2,3;mode-change-capability=2\r\n\
         a=fmtp:110 mode-set=0,1,2,3;octet-align=1; mode-change-capability=2\r\n";

    /// specs/120: the carrier leg's parameters come out of the real Jio offer
    /// exactly as it states them.
    #[test]
    fn amr_leg_params_reads_the_chosen_payload_types_own_fmtp() {
        let offer = parse_offer(JIO_MT_OFFER).unwrap();
        let (_, chosen) = build_answer(
            "192.0.2.1".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            true,
            AnswerPreference::Cellular,
            None,
        )
        .unwrap();
        let leg = offer.amr_leg_params(&chosen).expect("AMR-WB was chosen");
        assert_eq!(leg.flavour, AmrKind::Wb);
        assert!(leg.octet_aligned, "answered on the octet-aligned type");
        assert_eq!(leg.payload_type, 110);
        assert_eq!(leg.mode_set, Some(0b1111), "mode-set=0,1,2,3");
        assert_eq!(leg.dtmf_payload_type, Some(105));
        assert_eq!((leg.frames_per_packet, leg.max_frames_per_packet), (1, 12));
        assert!(!leg.crc && !leg.robust_sorting && !leg.interleaving && !leg.redundancy);
    }

    /// The forwarder cannot rescale an event's duration, so a carrier event
    /// at another rate than the AMR codec's is not handed to it: the leg
    /// reads as having none, and a client with DTMF declines forwarding.
    #[test]
    fn amr_leg_params_leaves_out_a_carrier_event_at_another_clock() {
        let offer = parse_offer(JIO_MT_OFFER).unwrap();
        let (_, chosen) = build_answer(
            "192.0.2.1".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            true,
            AnswerPreference::Cellular,
            None,
        )
        .unwrap();
        let at_8k = ChosenCodec {
            dtmf_payload_type: Some(100),
            dtmf_clock_rate: Some(8000),
            ..chosen
        };
        let leg = offer.amr_leg_params(&at_8k).expect("AMR-WB was chosen");
        assert_eq!(leg.dtmf_payload_type, None);
    }

    #[test]
    fn amr_leg_params_is_none_for_pcmu() {
        let offer = offer_of(&[(0, "PCMU/8000")]);
        let pcmu = ChosenCodec {
            codec: NegotiatedCodec::Pcmu,
            payload_type: 0,
            octet_aligned: false,
            dtmf_payload_type: None,
            dtmf_clock_rate: None,
            mode_set: None,
        };
        assert!(offer.amr_leg_params(&pcmu).is_none());
    }

    /// A carrier that offers one codec under two payload types differing only
    /// in framing is answered on the octet-aligned one — the simpler path
    /// through `ims::amr_rtp`, and the framing every deployment here runs on.
    /// Answering the offer's own first choice instead was tried against this
    /// exact offer and changed nothing (the teardown it was written for turned
    /// out to be a response with no `Allow`/`Supported`), so the preference
    /// stands and this locks it against a real offer rather than a synthetic
    /// one.
    #[test]
    fn a_doubly_offered_codec_is_answered_on_its_octet_aligned_payload_type() {
        let offer = parse_offer(JIO_MT_OFFER).expect("Jio's real offer must parse");

        let chosen = pick_offered(&offer, NegotiatedCodec::AmrWb).expect("AMR-WB is offered twice");
        assert_eq!(chosen.payload_type, 110, "the octet-aligned one");
        assert!(chosen.is_octet_aligned());
    }

    /// One flavour offered means there is nothing to prefer: take it as it is,
    /// framing and all — every Airtel/Vi offer seen so far.
    #[test]
    fn a_singly_offered_codec_is_taken_as_offered() {
        let offer = offer_of(&[(96, "AMR-WB/16000")]);
        let chosen = pick_offered(&offer, NegotiatedCodec::AmrWb).expect("AMR-WB is offered");
        assert_eq!(chosen.payload_type, 96);
        assert!(
            chosen.is_octet_aligned(),
            "the framing is read from the offer, never asserted: {:?}",
            chosen.fmtp
        );
    }

    // ---- answer-side codec preference (specs/017 T027/T035) ---------------

    #[test]
    fn both_preferences_answer_wideband_when_it_is_offered() {
        // The first choice is not where the risk lives; both must take AMR-WB.
        let offer = offer_of(&[(0, "PCMU/8000"), (96, "AMR-WB/16000")]);
        for pref in [AnswerPreference::legacy(), AnswerPreference::cellular()] {
            let chosen =
                select_codec_with(&offer, true, true, pref).expect("a codec is selectable");
            assert_eq!(chosen.codec, NegotiatedCodec::AmrWb, "{pref:?}");
        }
    }

    #[test]
    fn the_cellular_fallback_prefers_amr_nb_over_pcmu() {
        // The case that matters: no AMR-WB on offer. AMR is the 3GPP-native
        // family the voice bearer is specified around, so answering with PCMU
        // here risks the network declining conversational-voice treatment —
        // the same class of mistake feature 016 measured at 45x packet loss.
        let offer = offer_of(&[(0, "PCMU/8000"), (97, "AMR/8000")]);
        let chosen = select_codec_with(&offer, true, true, AnswerPreference::cellular())
            .expect("a codec is selectable");
        assert_eq!(chosen.codec, NegotiatedCodec::AmrNb);
    }

    #[test]
    fn the_legacy_fallback_is_unchanged_so_the_wifi_path_does_not_move() {
        // FR-020: the production Wi-Fi path must not change behaviour. Same
        // offer as the test above, opposite answer — that contrast is the
        // whole point of splitting the preference.
        let offer = offer_of(&[(0, "PCMU/8000"), (97, "AMR/8000")]);
        let chosen = select_codec_with(&offer, true, true, AnswerPreference::legacy())
            .expect("a codec is selectable");
        assert_eq!(chosen.codec, NegotiatedCodec::Pcmu);
    }

    #[test]
    fn select_codec_still_means_exactly_what_it_did() {
        // `select_codec` is the Wi-Fi path's call site. It must stay a pure
        // alias for the legacy order, or the non-regression claim is empty.
        for codecs in [
            &[(0u8, "PCMU/8000"), (97, "AMR/8000")][..],
            &[(0, "PCMU/8000"), (96, "AMR-WB/16000")][..],
            &[(96, "AMR-WB/16000"), (97, "AMR/8000")][..],
            &[(0, "PCMU/8000")][..],
        ] {
            let offer = offer_of(codecs);
            for amr in [true, false] {
                for wideband in [true, false] {
                    assert_eq!(
                        select_codec(&offer, amr, wideband).map(|c| c.codec),
                        select_codec_with(&offer, amr, wideband, AnswerPreference::Legacy)
                            .map(|c| c.codec),
                        "codecs={codecs:?} amr={amr} wideband={wideband}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_narrowband_only_offer_is_answered_the_same_way_by_both() {
        let offer = offer_of(&[(0, "PCMU/8000")]);
        for pref in [AnswerPreference::legacy(), AnswerPreference::cellular()] {
            let chosen = select_codec_with(&offer, true, true, pref).expect("PCMU is answerable");
            assert_eq!(chosen.codec, NegotiatedCodec::Pcmu);
        }
    }

    #[test]
    fn without_amr_linked_neither_preference_can_conjure_it() {
        // Answering with a codec we cannot decode would connect the call and
        // then deliver silence, which is worse than declining it.
        let offer = offer_of(&[(96, "AMR-WB/16000"), (97, "AMR/8000")]);
        for pref in [AnswerPreference::legacy(), AnswerPreference::cellular()] {
            assert!(
                select_codec_with(&offer, false, true, pref).is_none(),
                "{pref:?} must decline rather than answer into silence"
            );
        }
    }

    #[test]
    fn build_offer_includes_pcmu_only_when_amr_wb_not_offered() {
        let sdp = build_offer(
            "2402:8100::1".parse().unwrap(),
            40000,
            12345,
            CodecOffer::PcmuOnly,
            false,
        );
        assert!(sdp.contains("m=audio 40000 RTP/AVP 0\r\n"));
        assert!(sdp.contains("a=rtpmap:0 PCMU/8000"));
        assert!(!sdp.contains("AMR-WB"));
        assert!(sdp.contains("c=IN IP6 2402:8100::1"));
    }

    #[test]
    fn build_offer_includes_both_codecs_when_amr_wb_offered() {
        let sdp = build_offer(
            "1.2.3.4".parse().unwrap(),
            40000,
            12345,
            CodecOffer::PcmuThenWideband,
            false,
        );
        assert!(sdp.contains("m=audio 40000 RTP/AVP 0 96\r\n"));
        // The historical order, kept so the VoWiFi offer is byte-identical.
        let pcmu_at = sdp.find("a=rtpmap:0 PCMU").unwrap();
        let amr_at = sdp.find("a=rtpmap:96 AMR-WB").unwrap();
        assert!(pcmu_at < amr_at, "legacy order lists narrowband first");
        assert!(sdp.contains("a=rtpmap:0 PCMU/8000"));
        assert!(sdp.contains("a=rtpmap:96 AMR-WB/16000"));
        assert!(sdp.contains("a=fmtp:96 octet-align=1"));
    }

    #[test]
    fn parse_answer_extracts_remote_rtp_and_recognizes_pcmu() {
        let body = "v=0\r\n\
                     o=- 1 1 IN IP4 5.6.7.8\r\n\
                     s=-\r\n\
                     c=IN IP4 5.6.7.8\r\n\
                     t=0 0\r\n\
                     m=audio 50000 RTP/AVP 0\r\n\
                     a=rtpmap:0 PCMU/8000\r\n";
        let answer = parse_answer(body).unwrap();
        assert_eq!(answer.remote_rtp, "5.6.7.8:50000".parse().unwrap());
        assert_eq!(answer.codec, NegotiatedCodec::Pcmu);
    }

    #[test]
    fn parse_answer_recognizes_amr_wb() {
        let body = "v=0\r\n\
                     c=IN IP4 5.6.7.8\r\n\
                     t=0 0\r\n\
                     m=audio 50000 RTP/AVP 96\r\n\
                     a=rtpmap:96 AMR-WB/16000\r\n\
                     a=fmtp:96 octet-align=1\r\n";
        let answer = parse_answer(body).unwrap();
        assert_eq!(answer.codec, NegotiatedCodec::AmrWb);
        assert_eq!(answer.dtmf_payload_type, None, "the answer lists no DTMF");
    }

    /// The defect a live outbound T2 call exposed (2026-11-18): our offer had
    /// no `telephone-event`, so the carrier's answer had none either, and
    /// every keypress the phone sent was dropped at the relay. The carrier's
    /// own offers carry it at both rates, as TS 26.114 asks of every MTSI
    /// client.
    #[test]
    fn an_offer_with_dtmf_offers_telephone_event_at_each_audio_rate() {
        let sdp = build_offer(
            "1.2.3.4".parse().unwrap(),
            40000,
            7,
            CodecOffer::WidebandThenPcmu,
            true,
        );
        assert!(
            sdp.contains("m=audio 40000 RTP/AVP 96 0 105 100\r\n"),
            "the codecs keep leading, DTMF follows: {sdp}"
        );
        assert!(
            sdp.contains(
                "a=rtpmap:105 telephone-event/16000\r\na=fmtp:105 0-15\r\n\
                 a=rtpmap:100 telephone-event/8000\r\na=fmtp:100 0-15\r\n"
            ),
            "{sdp}"
        );
        assert!(
            sdp.find("a=rtpmap:0 PCMU").unwrap() < sdp.find("telephone-event").unwrap(),
            "rtpmap lines follow the m= line's order: {sdp}"
        );

        let narrowband = build_offer(
            "1.2.3.4".parse().unwrap(),
            40000,
            7,
            CodecOffer::PcmuOnly,
            true,
        );
        assert!(
            narrowband.contains("m=audio 40000 RTP/AVP 0 100\r\n"),
            "{narrowband}"
        );
        assert!(
            !narrowband.contains("telephone-event/16000"),
            "no wideband audio, so no wideband events: {narrowband}"
        );
    }

    #[test]
    fn an_offer_without_dtmf_has_no_telephone_event() {
        for offer in [
            CodecOffer::PcmuOnly,
            CodecOffer::PcmuThenWideband,
            CodecOffer::WidebandThenPcmu,
        ] {
            let sdp = build_offer("1.2.3.4".parse().unwrap(), 40000, 1, offer, false);
            assert!(!sdp.contains("telephone-event"), "{offer:?}: {sdp}");
        }
    }

    /// RFC 4733 §2.1: the event clock is the audio's, so of the two event
    /// types offered the answer's one at the codec's rate is taken.
    #[test]
    fn parse_answer_takes_the_telephone_event_at_the_codecs_rate() {
        let wideband = "v=0\r\nc=IN IP4 5.6.7.8\r\n\
                        m=audio 50000 RTP/AVP 96 100 105\r\n\
                        a=rtpmap:96 AMR-WB/16000\r\na=fmtp:96 octet-align=1\r\n\
                        a=rtpmap:100 telephone-event/8000\r\n\
                        a=rtpmap:105 telephone-event/16000\r\n";
        let answer = parse_answer(wideband).unwrap();
        assert_eq!(answer.codec, NegotiatedCodec::AmrWb);
        assert_eq!(answer.dtmf_payload_type, Some(105));

        let narrowband = "v=0\r\nc=IN IP4 5.6.7.8\r\n\
                          m=audio 50000 RTP/AVP 0 105 100\r\n\
                          a=rtpmap:0 PCMU/8000\r\n\
                          a=rtpmap:105 telephone-event/16000\r\n\
                          a=rtpmap:100 telephone-event/8000\r\n";
        let answer = parse_answer(narrowband).unwrap();
        assert_eq!(answer.codec, NegotiatedCodec::Pcmu);
        assert_eq!(answer.dtmf_payload_type, Some(100));
    }

    #[test]
    fn parse_answer_falls_back_to_the_other_rates_telephone_event() {
        // As `build_answer_for` does: a keypress at the wrong clock rate still
        // beats no keypress at all.
        let body = "v=0\r\nc=IN IP4 5.6.7.8\r\n\
                    m=audio 50000 RTP/AVP 96 100\r\n\
                    a=rtpmap:96 AMR-WB/16000\r\n\
                    a=rtpmap:100 telephone-event/8000\r\n";
        assert_eq!(parse_answer(body).unwrap().dtmf_payload_type, Some(100));
    }

    #[test]
    fn parse_answer_ignores_a_dtmf_number_the_answer_maps_to_something_else() {
        let body = "v=0\r\nc=IN IP4 5.6.7.8\r\n\
                    m=audio 50000 RTP/AVP 96 105\r\n\
                    a=rtpmap:96 AMR-WB/16000\r\n\
                    a=rtpmap:105 CN/16000\r\n";
        assert_eq!(parse_answer(body).unwrap().dtmf_payload_type, None);
    }

    #[test]
    fn parse_answer_reads_dtmf_from_the_audio_section_only() {
        // Payload-type numbers are scoped to their media section: another
        // section's rtpmap for 105 says nothing about the audio's 105, and a
        // telephone-event listed only there is not the audio's DTMF.
        let body = "v=0\r\nc=IN IP4 5.6.7.8\r\n\
                    m=audio 50000 RTP/AVP 96 105\r\n\
                    a=rtpmap:96 AMR-WB/16000\r\n\
                    a=rtpmap:105 telephone-event/16000\r\n\
                    m=video 0 RTP/AVP 105 100\r\n\
                    a=rtpmap:105 H264/90000\r\n\
                    a=rtpmap:100 telephone-event/8000\r\n";
        let answer = parse_answer(body).unwrap();
        assert_eq!(answer.codec, NegotiatedCodec::AmrWb);
        assert_eq!(answer.dtmf_payload_type, Some(105));
    }

    #[test]
    fn parse_answer_rejects_unrecognized_payload_type() {
        let body = "v=0\r\nc=IN IP4 5.6.7.8\r\nm=audio 50000 RTP/AVP 8\r\n";
        assert!(parse_answer(body).is_err());
    }

    #[test]
    fn parse_answer_rejects_missing_connection_line() {
        let body = "v=0\r\nm=audio 50000 RTP/AVP 0\r\n";
        assert!(parse_answer(body).is_err());
    }

    // ---- offered_chosen_codec / the offerless-INVITE round trip ----------
    // specs/047-offerless-invite-sms-reassembly (SDP-04): this is the exact
    // sequence `agent::inbound::handle_offerless_invite` runs — build our
    // own offer, a caller answers it, we parse that answer back into a
    // `ChosenCodec` — the one genuinely new composition this finding adds,
    // and fully testable without any socket (unlike the surrounding
    // ringing/control-channel machinery it's embedded in, which has no
    // unit-test seam in this codebase — see quickstart.md).

    #[test]
    fn offered_chosen_codec_maps_pcmu_to_the_fixed_payload_type_build_offer_uses() {
        let chosen = offered_chosen_codec(NegotiatedCodec::Pcmu, None, None).unwrap();
        assert_eq!(chosen.codec, NegotiatedCodec::Pcmu);
        assert_eq!(chosen.payload_type, PCMU_PAYLOAD_TYPE);
        assert!(!chosen.octet_aligned);
        assert_eq!(
            chosen.dtmf_payload_type, None,
            "the answer accepted no DTMF"
        );
    }

    #[test]
    fn offered_chosen_codec_maps_amr_wb_to_the_fixed_payload_type_build_offer_uses() {
        let chosen = offered_chosen_codec(NegotiatedCodec::AmrWb, None, None).unwrap();
        assert_eq!(chosen.codec, NegotiatedCodec::AmrWb);
        assert_eq!(chosen.payload_type, AMR_WB_PAYLOAD_TYPE);
        assert!(chosen.octet_aligned);
    }

    /// The relay forwards a keypress only to a leg whose `ChosenCodec` names
    /// an event payload type — the answer's, not a fixed one.
    #[test]
    fn offered_chosen_codec_carries_the_answers_dtmf_payload_type() {
        for (codec, dtmf) in [
            (NegotiatedCodec::AmrWb, DTMF_WB_PAYLOAD_TYPE),
            (NegotiatedCodec::Pcmu, DTMF_NB_PAYLOAD_TYPE),
        ] {
            let chosen = offered_chosen_codec(codec, Some(dtmf), None).unwrap();
            assert_eq!(chosen.dtmf_payload_type, Some(dtmf), "{codec:?}");
        }
    }

    /// The relay rescales each event's duration between the legs' event
    /// clocks, so the carrier leg's must be the clock `build_offer` gave the
    /// number the answer accepted, whatever the audio codec.
    #[test]
    fn offered_chosen_codec_carries_the_accepted_events_clock() {
        for (codec, dtmf, clock) in [
            (NegotiatedCodec::AmrWb, DTMF_WB_PAYLOAD_TYPE, 16000),
            (NegotiatedCodec::AmrWb, DTMF_NB_PAYLOAD_TYPE, 8000),
            (NegotiatedCodec::Pcmu, DTMF_NB_PAYLOAD_TYPE, 8000),
        ] {
            let chosen = offered_chosen_codec(codec, Some(dtmf), None).unwrap();
            assert_eq!(
                chosen.telephone_event(),
                Some((dtmf, clock)),
                "{codec:?} {dtmf}"
            );
        }
        let without = offered_chosen_codec(NegotiatedCodec::AmrWb, None, None).unwrap();
        assert_eq!(
            (without.dtmf_payload_type, without.dtmf_clock_rate),
            (None, None)
        );
    }

    #[test]
    fn offered_chosen_codec_ignores_an_event_number_build_offer_never_offered() {
        let chosen = offered_chosen_codec(NegotiatedCodec::AmrWb, Some(101), None).unwrap();
        assert_eq!(
            (chosen.dtmf_payload_type, chosen.dtmf_clock_rate),
            (None, None)
        );
    }

    #[test]
    fn offered_chosen_codec_rejects_a_codec_build_offer_never_offers() {
        assert_eq!(
            offered_chosen_codec(NegotiatedCodec::AmrNb, Some(100), None),
            None
        );
        assert_eq!(
            offered_chosen_codec(NegotiatedCodec::L16, Some(105), None),
            None
        );
    }

    #[test]
    fn build_offer_then_parse_answer_then_offered_chosen_codec_round_trips_for_each_offered_codec()
    {
        let offer_sdp = build_offer(
            "10.0.0.9".parse().unwrap(),
            40000,
            1,
            CodecOffer::WidebandThenPcmu,
            true,
        );
        assert!(offer_sdp.contains("m=audio 40000 RTP/AVP 96 0 105 100"));

        // The caller's device picks one and answers with it — a realistic
        // answer names only the chosen payload type on the `m=` line,
        // mirroring `parse_answer`'s own AMR-WB fixture above.
        let answer_sdp = "v=0\r\n\
                           c=IN IP4 172.16.5.5\r\n\
                           t=0 0\r\n\
                           m=audio 51000 RTP/AVP 96 105\r\n\
                           a=rtpmap:96 AMR-WB/16000\r\n\
                           a=fmtp:96 octet-align=1\r\n\
                           a=rtpmap:105 telephone-event/16000\r\n\
                           a=fmtp:105 0-15\r\n";
        let answer = parse_answer(answer_sdp).unwrap();
        assert_eq!(answer.remote_rtp, "172.16.5.5:51000".parse().unwrap());
        let chosen =
            offered_chosen_codec(answer.codec, answer.dtmf_payload_type, answer.mode_set).unwrap();
        assert_eq!(chosen.codec, NegotiatedCodec::AmrWb);
        assert_eq!(chosen.payload_type, AMR_WB_PAYLOAD_TYPE);
        assert_eq!(chosen.dtmf_payload_type, Some(DTMF_WB_PAYLOAD_TYPE));

        // Confirms the offer text actually used above is consistent with
        // this test's own fixture, not just coincidentally compatible.
        let _ = offer_sdp;
    }

    #[test]
    fn an_answer_naming_a_payload_type_build_offer_never_offered_is_rejected_outright() {
        // FR-005/SC-002: `handle_offerless_invite` must end the call
        // explicitly if the ACK's answer is incompatible. `parse_answer`
        // itself is the first line of defense — it only ever recognizes the
        // two fixed payload types `build_offer` actually offers (`0`,
        // `96`), so an answer naming anything else fails right here,
        // before `offered_chosen_codec` (whose own `None` arm exists as a
        // defensive second layer, should `parse_answer`'s recognized set
        // ever broaden independently of `build_offer`'s) is even reached.
        let answer_sdp = "v=0\r\nc=IN IP4 172.16.5.5\r\nm=audio 51000 RTP/AVP 8\r\n";
        assert!(parse_answer(answer_sdp).is_err());
    }

    /// Every carrier in production places calls on this exact offer, so its
    /// bytes must not move without a measurement to justify it.
    ///
    /// `telephone-event` moved them, on one: a live outbound call on T2
    /// (2026-11-18) lost every keypress, because an offer without it gets an
    /// answer without it and the relay has nowhere to put DTMF. Nothing else
    /// has been measured, so nothing else is added.
    #[test]
    fn the_offer_states_a_codec_dtmf_and_nothing_more() {
        let sdp = build_offer(
            "1.2.3.4".parse().unwrap(),
            40000,
            7,
            CodecOffer::WidebandThenPcmu,
            true,
        );

        assert_eq!(
            sdp,
            "v=0\r\n\
             o=- 7 7 IN IP4 1.2.3.4\r\n\
             s=gsm-sip-bridge test call\r\n\
             c=IN IP4 1.2.3.4\r\n\
             t=0 0\r\n\
             m=audio 40000 RTP/AVP 96 0 105 100\r\n\
             a=rtpmap:96 AMR-WB/16000\r\n\
             a=fmtp:96 octet-align=1\r\n\
             a=rtpmap:0 PCMU/8000\r\n\
             a=rtpmap:105 telephone-event/16000\r\n\
             a=fmtp:105 0-15\r\n\
             a=rtpmap:100 telephone-event/8000\r\n\
             a=fmtp:100 0-15\r\n\
             a=sendrecv\r\n",
            "no b=AS, a=ptime or a=maxptime either"
        );
    }

    /// Jio's real answer, captured 2026-08-15 from the `183` to one of our
    /// outbound INVITEs. Two things about it broke us: the `c=` sits at *media*
    /// level (RFC 4566 allows either), and `o=` names a **hostname** — so a
    /// parser that reassigns `conn_ip` on every `c=`-ish line, or only looks
    /// before the first `m=`, gets this wrong.
    #[test]
    fn parse_answer_takes_a_media_level_connection_address() {
        let body = "v=0\r\n\
                    o=- 1374049043 1374049043 IN IP4 ims.mnc869.mcc405.3gppnetwork.org\r\n\
                    s=media server session\r\nb=AS:32\r\nt=0 0\r\n\
                    m=audio 18160 RTP/AVP 96\r\n\
                    c=IN IP4 10.56.159.84\r\n\
                    b=AS:32\r\nb=RR:2400\r\nb=RS:800\r\n\
                    a=rtpmap:96 AMR-WB/16000\r\n\
                    a=fmtp:96 octet-align=1;mode-set=0,1,2,3;mode-change-capability=2\r\n\
                    a=rtcp-xr\r\na=ptime:20\r\na=maxptime:80\r\na=sendrecv\r\n";

        let answer = parse_answer(body).expect("a media-level c= is valid SDP");
        assert_eq!(
            answer.remote_rtp,
            "10.56.159.84:18160".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(answer.codec, NegotiatedCodec::AmrWb);
    }

    /// A realistic Airtel-shaped inbound INVITE offer: PCMU plus AMR-WB,
    /// PCMU listed first (matches how build_offer itself orders payload
    /// types, and how real VoWiFi/VoLTE offers were observed in
    /// ims::call's captured traces).
    const AIRTEL_LIKE_OFFER: &str = "v=0\r\n\
         o=- 1 1 IN IP4 10.0.0.5\r\n\
         s=-\r\n\
         c=IN IP4 10.0.0.5\r\n\
         t=0 0\r\n\
         m=audio 49170 RTP/AVP 0 96\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:96 AMR-WB/16000\r\n\
         a=fmtp:96 octet-align=1\r\n\
         a=sendrecv\r\n";

    #[test]
    fn parse_offer_extracts_remote_rtp_and_both_codecs_in_order() {
        let offer = parse_offer(AIRTEL_LIKE_OFFER).unwrap();
        assert_eq!(offer.remote_rtp, "10.0.0.5:49170".parse().unwrap());
        assert_eq!(offer.offered.len(), 2);
        assert_eq!(offer.offered[0].payload_type, 0);
        assert_eq!(offer.offered[0].codec, NegotiatedCodec::Pcmu);
        assert_eq!(offer.offered[1].payload_type, 96);
        assert_eq!(offer.offered[1].codec, NegotiatedCodec::AmrWb);
        assert_eq!(offer.proto, "RTP/AVP");
    }

    /// specs/043 SDP-03: `parse_offer` stays permissive on an unrecognized
    /// transport token — it's captured, not rejected, so the caller
    /// (`handle_invite`) can decide what an unsupported transport means,
    /// same as it already does for an unsupported codec list.
    #[test]
    fn parse_offer_captures_a_non_rtp_avp_transport_without_erroring() {
        let body =
            "v=0\r\nc=IN IP4 10.0.0.5\r\nm=audio 49170 RTP/SAVP 0\r\na=rtpmap:0 PCMU/8000\r\n";
        let offer = parse_offer(body).unwrap();
        assert_eq!(offer.proto, "RTP/SAVP");
        assert_eq!(
            offer.offered.len(),
            1,
            "codec parsing is unaffected by the transport token"
        );
    }

    #[test]
    fn parse_offer_recognizes_pcmu_without_explicit_rtpmap() {
        // PCMU (payload type 0) is a statically assigned RFC 3551 type — a
        // real UA doesn't have to send a=rtpmap:0 for it.
        let body = "v=0\r\nc=IN IP4 10.0.0.5\r\nm=audio 49170 RTP/AVP 0\r\n";
        let offer = parse_offer(body).unwrap();
        assert_eq!(
            offer.offered,
            vec![OfferedCodec {
                payload_type: 0,
                codec: NegotiatedCodec::Pcmu,
                fmtp: String::new(),
            }]
        );
    }

    /// The real Airtel mobile-terminating offer: AMR-WB on *two* payload
    /// types, 104 bandwidth-efficient and 110 octet-aligned. We must answer
    /// on 110 — answering 104 with `octet-align=1` contradicts the offer and
    /// got the call BYE'd ~250ms after our 200 OK on a live call.
    #[test]
    fn build_answer_picks_the_octet_aligned_amr_wb_payload_type() {
        let body = "v=0\r\nc=IN IP6 2401:4900:c4:4062::14\r\n\
                     m=audio 5482 RTP/AVP 104 110 102\r\n\
                     a=rtpmap:104 AMR-WB/16000\r\n\
                     a=fmtp:104 mode-set=0,1,2,3; mode-change-capability=2; max-red=0\r\n\
                     a=rtpmap:110 AMR-WB/16000\r\n\
                     a=fmtp:110 octet-align=1; mode-set=0,1,2,3; mode-change-capability=2; max-red=0\r\n\
                     a=rtpmap:102 AMR/8000\r\n";
        let offer = parse_offer(body).unwrap();

        let (sdp, codec) = build_answer(
            "2401:4900:1::2".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::AmrWb);
        assert!(
            sdp.contains("m=audio 40000 RTP/AVP 110\r\n"),
            "must answer on the octet-aligned payload type, got:\n{sdp}"
        );
        // The offer's own parameters, echoed rather than invented.
        assert!(sdp.contains(
            "a=fmtp:110 octet-align=1; mode-set=0,1,2,3; mode-change-capability=2; max-red=0\r\n"
        ));
        assert!(
            !sdp.contains("104"),
            "must not answer on the bandwidth-efficient type"
        );
    }

    /// An AMR-WB offer with no `octet-align=1` is bandwidth-efficient. That is
    /// answerable (`ims::amr_rtp` frames both), but the answer must *not*
    /// claim octet-alignment, and the media path must be told which framing it
    /// is committed to.
    #[test]
    fn build_answer_accepts_bandwidth_efficient_amr_without_claiming_octet_align() {
        let body = "v=0\r\nc=IN IP6 2401:4900:c4:4062::14\r\n\
                     m=audio 5482 RTP/AVP 104\r\n\
                     a=rtpmap:104 AMR-WB/16000\r\n\
                     a=fmtp:104 mode-set=0,1,2,3; max-red=0\r\n";
        let offer = parse_offer(body).unwrap();
        let (sdp, chosen) = build_answer(
            "2401:4900:1::2".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(chosen.codec, NegotiatedCodec::AmrWb);
        assert_eq!(chosen.payload_type, 104);
        assert!(!chosen.octet_aligned, "offer never declared octet-align");
        assert!(
            !sdp.contains("octet-align"),
            "answer must not assert a framing the offer didn't declare:\n{sdp}"
        );
    }

    /// An AMR codec offered with no `a=fmtp` at all (T2's hold re-INVITE,
    /// 2026-11-21) is answered with none either: RFC 4566 has no empty
    /// `a=fmtp`, and the answer used to send `a=fmtp:102 ` with nothing after
    /// it. Both AMR rates take the same path.
    #[test]
    fn build_answer_sends_no_empty_fmtp_for_an_amr_offer_without_one() {
        for (rtpmap, codec) in [
            ("AMR-WB/16000", NegotiatedCodec::AmrWb),
            ("AMR/8000", NegotiatedCodec::AmrNb),
        ] {
            let body = format!(
                "v=0\r\nc=IN IP4 198.51.100.49\r\n\
                 m=audio 57116 RTP/AVP 102 98\r\n\
                 a=rtpmap:102 {rtpmap}\r\n\
                 a=rtpmap:98 telephone-event/16000\r\n"
            );
            let offer = parse_offer(&body).unwrap();
            let (sdp, chosen) = build_answer(
                "192.0.2.67".parse().unwrap(),
                40000,
                1,
                &offer,
                true,
                true,
                AnswerPreference::legacy(),
                None,
            )
            .unwrap();
            assert_eq!(chosen.codec, codec);
            assert!(sdp.contains(&format!("a=rtpmap:102 {rtpmap}\r\n")), "{sdp}");
            assert!(!sdp.contains("a=fmtp:102"), "no empty fmtp in\n{sdp}");
            assert!(sdp.contains("a=fmtp:98 0-15\r\n"), "{sdp}");
        }
    }

    /// The real Airtel narrowband-only offer: `AMR/8000` and nothing else, no
    /// PCMU, no AMR-WB, and bandwidth-efficient on every payload type. This is
    /// the offer that was being declined outright.
    #[test]
    fn build_answer_handles_a_narrowband_only_bandwidth_efficient_offer() {
        let body = "v=0\r\nc=IN IP6 2401:4900:c4:4062::14\r\n\
                     m=audio 30870 RTP/AVP 108 100 116\r\n\
                     a=rtpmap:108 AMR/8000\r\n\
                     a=fmtp:108 mode-set=0,2,4,7; mode-change-period=2; max-red=0\r\n\
                     a=rtpmap:100 AMR/8000\r\n\
                     a=fmtp:100 max-red=0\r\n\
                     a=rtpmap:116 telephone-event/8000\r\n";
        let offer = parse_offer(body).unwrap();
        let (sdp, chosen) = build_answer(
            "2401:4900:1::2".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(chosen.codec, NegotiatedCodec::AmrNb);
        assert_eq!(chosen.payload_type, 108, "first listed AMR-NB payload type");
        assert!(!chosen.octet_aligned);
        // The offer's `telephone-event` rides along with the codec — dropping
        // it gets the whole answer rejected. See `SdpOffer::dtmf`.
        assert!(sdp.contains("m=audio 40000 RTP/AVP 108 116\r\n"));
        assert!(sdp.contains("a=rtpmap:108 AMR/8000\r\n"));
        assert!(sdp.contains("a=rtpmap:116 telephone-event/8000\r\n"));
        assert!(sdp.contains("a=fmtp:116 0-15\r\n"));
        // The offer's own parameters, echoed.
        assert!(sdp.contains("a=fmtp:108 mode-set=0,2,4,7; mode-change-period=2; max-red=0\r\n"));
    }

    #[test]
    fn amr_mode_set_reads_the_modes_an_fmtp_allows() {
        use NegotiatedCodec::{AmrNb, AmrWb, Pcmu};
        assert_eq!(
            amr_mode_set(AmrWb, "octet-align=1;mode-set=0,1,2"),
            Some(0b111)
        );
        assert_eq!(
            amr_mode_set(AmrWb, "mode-set=0, 1; octet-align=1"),
            Some(0b11)
        );
        assert_eq!(amr_mode_set(AmrWb, " Mode-Set = 8"), Some(1 << 8));
        assert_eq!(
            amr_mode_set(AmrNb, "mode-set=0,2,4,7; max-red=0"),
            Some(0b1001_0101)
        );
        // Nothing stated, nothing readable, or a mode the codec lacks.
        assert_eq!(amr_mode_set(AmrWb, "octet-align=1"), None);
        assert_eq!(amr_mode_set(AmrWb, ""), None);
        assert_eq!(amr_mode_set(AmrWb, "mode-set=x"), None);
        assert_eq!(amr_mode_set(AmrNb, "mode-set=8"), None);
        assert_eq!(amr_mode_set(Pcmu, "mode-set=0"), None);
        // Modes no `u16` bit can hold are refused before any shift, not
        // shifted out of range (code review finding).
        for set in ["16", "0,16", "65535", "2,15", "9"] {
            assert_eq!(
                amr_mode_set(AmrWb, &format!("mode-set={set}")),
                None,
                "{set}"
            );
        }
    }

    /// The answer echoes the offer's `a=fmtp`, so the chosen codec keeps to
    /// its `mode-set`, at setup and in a re-offer's answer alike.
    #[test]
    fn the_chosen_codec_carries_the_offers_mode_set() {
        let body = "v=0\r\no=- 1 1 IN IP4 198.51.100.36\r\ns=-\r\nc=IN IP4 198.51.100.36\r\n\
                    t=0 0\r\nm=audio 14592 RTP/AVP 96\r\n\
                    a=rtpmap:96 AMR-WB/16000\r\n\
                    a=fmtp:96 octet-align=1;mode-set=0,1\r\n";
        let offer = parse_offer(body).unwrap();
        let (_, chosen) = build_answer(
            "192.0.2.67".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            true,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(chosen.mode_set, Some(0b11));
        let ours = "v=0\r\no=- 7 7 IN IP4 192.0.2.67\r\ns=ours\r\nc=IN IP4 192.0.2.67\r\n\
                    t=0 0\r\nm=audio 40000 RTP/AVP 96\r\na=rtpmap:96 AMR-WB/16000\r\n";
        let (_, chosen) =
            build_reanswer(ours, &offer.offered[0], &offer, MediaDirection::SendRecv).unwrap();
        assert_eq!(chosen.mode_set, Some(0b11));
    }

    /// An answer to our offer may restrict the modes our offer left open.
    #[test]
    fn parse_answer_reads_the_answers_mode_set() {
        let answer = "v=0\r\nc=IN IP4 198.51.100.36\r\n\
                      m=audio 14592 RTP/AVP 96 105\r\n\
                      a=rtpmap:96 AMR-WB/16000\r\n\
                      a=fmtp:96 octet-align=1; mode-set=0,1,2\r\n\
                      a=rtpmap:105 telephone-event/16000\r\n\
                      a=fmtp:105 0-15\r\n";
        let parsed = parse_answer(answer).unwrap();
        assert_eq!(parsed.mode_set, Some(0b111));
        let chosen =
            offered_chosen_codec(parsed.codec, parsed.dtmf_payload_type, parsed.mode_set).unwrap();
        assert_eq!(chosen.mode_set, Some(0b111));
        let open = answer.replace("; mode-set=0,1,2", "");
        assert_eq!(parse_answer(&open).unwrap().mode_set, None);
    }

    #[test]
    fn the_origin_version_is_read_and_set_without_touching_anything_else() {
        let body = "v=0\r\no=- 7 41 IN IP4 192.0.2.1\r\ns=-\r\nm=audio 4000 RTP/AVP 0\r\n";
        assert_eq!(origin_version(body), Some(41));
        let set = with_origin_version(body, 45).unwrap();
        assert_eq!(set, body.replace("o=- 7 41 ", "o=- 7 45 "));
        assert_eq!(origin_version("v=0\r\n"), None);
        assert_eq!(with_origin_version("v=0\r\no=- 7\r\n", 3), None);
    }

    #[test]
    fn restate_direction_versions_the_sdp_and_replaces_only_the_direction() {
        let ours = "v=0\r\n\
                    o=- 2357052722 2357052722 IN IP4 192.0.2.67\r\n\
                    s=gsm-sip-bridge test call\r\n\
                    c=IN IP4 192.0.2.67\r\n\
                    t=0 0\r\n\
                    m=audio 36185 RTP/AVP 96 105\r\n\
                    a=rtpmap:96 AMR-WB/16000\r\n\
                    a=fmtp:96 octet-align=1\r\n\
                    a=sendrecv\r\n\
                    a=rtpmap:105 telephone-event/16000\r\n";
        let restated = restate_direction(ours, MediaDirection::RecvOnly).unwrap();
        assert_eq!(
            restated,
            ours.replace("2357052722 2357052722", "2357052722 2357052723")
                .replace("a=sendrecv", "a=recvonly")
        );
        // No direction stated (sendrecv by default): one is added to the
        // audio section, and a session-level one is dropped in its favour.
        let implicit = ours.replace("a=sendrecv\r\n", "");
        let restated = restate_direction(&implicit, MediaDirection::Inactive).unwrap();
        assert!(restated.ends_with("a=rtpmap:105 telephone-event/16000\r\na=inactive\r\n"));
        let session_level = implicit.replace("t=0 0\r\n", "t=0 0\r\na=sendonly\r\n");
        let restated = restate_direction(&session_level, MediaDirection::RecvOnly).unwrap();
        assert_eq!(restated.matches("a=").count(), 4, "{restated}");
        assert!(!restated.contains("a=sendonly"));
        assert_eq!(
            parse_offer(&restated).unwrap().direction,
            MediaDirection::RecvOnly
        );
        // A later media section gets nothing: the direction is the audio's.
        let with_video = format!("{ours}m=video 0 RTP/AVP 31\r\n");
        let restated = restate_direction(&with_video, MediaDirection::RecvOnly).unwrap();
        assert!(restated.contains("a=recvonly\r\na=rtpmap:105"));
        assert!(restated.ends_with("m=video 0 RTP/AVP 31\r\n"));
        assert!(restate_direction("v=0\r\ns=x\r\n", MediaDirection::RecvOnly).is_err());
    }

    #[test]
    fn the_answer_keeps_the_telephone_event_matching_the_chosen_codecs_rate() {
        // Jio offers both rates. Picking AMR-WB (16 kHz) must keep the 16 kHz
        // event stream, not the 8 kHz one — RFC 4733 §2.1 ties the event
        // stream's clock to the audio it accompanies.
        let body = "v=0\r\nc=IN IP4 10.56.153.59\r\n\
                     m=audio 50010 RTP/AVP 110 102 105 100\r\n\
                     a=rtpmap:110 AMR-WB/16000\r\n\
                     a=fmtp:110 mode-set=0,1,2,3;octet-align=1; mode-change-capability=2\r\n\
                     a=rtpmap:102 AMR/8000\r\n\
                     a=rtpmap:105 telephone-event/16000\r\n\
                     a=fmtp:105 0-15\r\n\
                     a=rtpmap:100 telephone-event/8000\r\n\
                     a=fmtp:100 0-15\r\n";
        let offer = parse_offer(body).unwrap();
        assert_eq!(offer.dtmf, vec![(105, 16000), (100, 8000)]);
        let (sdp, chosen) = build_answer(
            "10.6.170.49".parse().unwrap(),
            46179,
            1,
            &offer,
            true,
            true,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(chosen.codec, NegotiatedCodec::AmrWb);
        assert!(
            sdp.contains("m=audio 46179 RTP/AVP 110 105\r\n"),
            "want the 16 kHz event stream alongside AMR-WB, got: {sdp}"
        );
        assert!(sdp.contains("a=rtpmap:105 telephone-event/16000\r\n"));
        assert!(!sdp.contains("telephone-event/8000"), "wrong clock rate");
        assert_eq!(chosen.telephone_event(), Some((105, 16000)));
    }

    #[test]
    fn the_answer_states_media_and_rtcp_bandwidth_before_its_attributes() {
        // TS 26.114 §6.2.10 requires b=AS plus the RTCP b=RS/b=RR pair. RFC
        // 4566 §5 fixes the order within a media section (m=, i=, c=, b=, k=,
        // a=), so the bandwidth lines must precede every a= line or the whole
        // description is malformed.
        let body = "v=0\r\nc=IN IP4 10.0.0.1\r\n\
                    m=audio 5000 RTP/AVP 110\r\n\
                    a=rtpmap:110 AMR-WB/16000\r\na=fmtp:110 octet-align=1\r\n";
        let offer = parse_offer(body).unwrap();
        let (sdp, _) = build_answer(
            "10.0.0.2".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            true,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert!(sdp.contains("b=AS:49\r\n"), "AMR-WB rate, got: {sdp}");
        assert!(sdp.contains("b=RS:800\r\n"));
        assert!(sdp.contains("b=RR:2400\r\n"));
        let first_b = sdp.find("b=").expect("a bandwidth line");
        let first_a = sdp.find("a=").expect("an attribute line");
        assert!(
            first_b < first_a,
            "b= must precede a= per RFC 4566 §5, got: {sdp}"
        );
    }

    // ---- specs/046-rtcp-reporting ---------------------------------------

    #[test]
    fn a_tier_one_or_tier_three_answer_is_byte_identical_to_no_rtcp_at_all() {
        // Contract C-1.1/C-1.2/C-1.3: the answer must be exactly what it
        // was before this feature whenever `declared_rtcp_port` is `None`
        // (RTP+1 succeeded, or no RTCP endpoint could be obtained at all)
        // — this is the common-path regression guard, and this project has
        // already been burned once by a silent SDP answer change (see
        // `SdpOffer::dtmf`'s own doc comment).
        let offer = offer_of(&[(0, "PCMU/8000")]);
        let (with_none, _) = build_answer(
            "10.0.0.2".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert!(
            !with_none.contains("a=rtcp:"),
            "no a=rtcp line when no port is declared, got: {with_none}"
        );
        assert!(with_none.contains("b=RS:800\r\n"));
        assert!(with_none.contains("b=RR:2400\r\n"));
    }

    #[test]
    fn a_tier_two_answer_adds_exactly_one_declared_rtcp_line() {
        let offer = offer_of(&[(0, "PCMU/8000")]);
        let (with_declared, _) = build_answer(
            "10.0.0.2".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            false,
            AnswerPreference::legacy(),
            Some(40001),
        )
        .unwrap();
        assert_eq!(
            with_declared.matches("a=rtcp:").count(),
            1,
            "exactly one a=rtcp line, got: {with_declared}"
        );
        assert!(with_declared.contains("a=rtcp:40001\r\n"));
        // Still unconditional (FR-017/FR-022) regardless of tier.
        assert!(with_declared.contains("b=RS:800\r\n"));
        assert!(with_declared.contains("b=RR:2400\r\n"));
    }

    #[test]
    fn build_veth_answer_never_declares_an_rtcp_port() {
        // FR-023a: the internal veth leg keeps its own unbacked b=RS/b=RR
        // declaration and never gains an a=rtcp line — RTCP reporting is
        // scoped to the carrier leg only.
        let offer = offer_of(&[(0, "PCMU/8000")]);
        let (sdp, _) =
            build_veth_answer("10.0.0.2".parse().unwrap(), 40000, 1, &offer, false).unwrap();
        assert!(!sdp.contains("a=rtcp:"));
    }

    #[test]
    fn parse_offer_reads_an_explicit_rtcp_port() {
        let body = "v=0\r\nc=IN IP4 10.0.0.1\r\n\
                    m=audio 5000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n\
                    a=rtcp:30001\r\n";
        let offer = parse_offer(body).unwrap();
        assert_eq!(offer.rtcp, Some(30001));
    }

    #[test]
    fn parse_offer_treats_a_zero_or_unparseable_rtcp_port_as_absent() {
        for line in ["a=rtcp:0\r\n", "a=rtcp:notaport\r\n", "a=rtcp:\r\n"] {
            let body = format!(
                "v=0\r\nc=IN IP4 10.0.0.1\r\n\
                 m=audio 5000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n{line}"
            );
            let offer = parse_offer(&body).unwrap();
            assert_eq!(offer.rtcp, None, "line {line:?} must not yield a port");
        }
    }

    #[test]
    fn parse_offer_with_no_rtcp_line_leaves_it_absent() {
        let offer = offer_of(&[(0, "PCMU/8000")]);
        assert_eq!(offer.rtcp, None);
    }

    #[test]
    fn the_answer_echoes_the_offers_maxptime_and_omits_it_when_absent() {
        // TS 26.114 §6.2.2 has the UE state ptime *and* maxptime for AMR/AMR-WB;
        // we only sent ptime. Echoed, never asserted, so the answer cannot
        // claim a longer packetisation than the offerer permits.
        let with = "v=0\r\nc=IN IP4 10.0.0.1\r\n\
                    m=audio 5000 RTP/AVP 110\r\n\
                    a=rtpmap:110 AMR-WB/16000\r\n\
                    a=fmtp:110 octet-align=1\r\n\
                    a=ptime:20\r\na=maxptime:240\r\n";
        let offer = parse_offer(with).unwrap();
        assert_eq!(offer.maxptime, Some(240));
        let (sdp, _) = build_answer(
            "10.0.0.2".parse().unwrap(),
            40000,
            1,
            &offer,
            true,
            true,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert!(sdp.contains("a=maxptime:240\r\n"), "got: {sdp}");

        let without = "v=0\r\nc=IN IP4 10.0.0.1\r\n\
                       m=audio 5000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";
        let offer = parse_offer(without).unwrap();
        assert_eq!(offer.maxptime, None);
        let (sdp, _) = build_answer(
            "10.0.0.2".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert!(!sdp.contains("maxptime"));
    }

    /// specs/044 SDP-06: an offer's own `a=ptime` describes what *it*
    /// intends to send, not a request for what our answer should claim —
    /// unlike `maxptime` (a received-side upper bound this bridge already
    /// respects by always framing at 20ms, so echoing it is a true
    /// statement), always answering `a=ptime:20` is already honest: this
    /// bridge's own framing is fixed at 20ms
    /// (`NegotiatedCodec::frame_samples`'s own doc), not adjustable per
    /// offer. Echoing the offer's `ptime` into our own answer instead would
    /// be the opposite fix — claiming a packetisation we don't actually
    /// use. Confirmed here rather than changed: an offer requesting a
    /// non-default `ptime` must not change what our answer states.
    #[test]
    fn the_answer_always_states_its_own_true_20ms_ptime_regardless_of_the_offers() {
        let body = "v=0\r\nc=IN IP4 10.0.0.1\r\n\
                     m=audio 5000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=ptime:40\r\n";
        let offer = parse_offer(body).unwrap();
        let (sdp, _) = build_answer(
            "10.0.0.2".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert!(
            sdp.contains("a=ptime:20\r\n"),
            "must state our own true framing, not the offer's requested one: {sdp}"
        );
    }

    #[test]
    fn an_offer_without_telephone_event_is_answered_without_one() {
        let body = "v=0\r\nc=IN IP4 10.0.0.1\r\n\
                     m=audio 5000 RTP/AVP 0\r\n\
                     a=rtpmap:0 PCMU/8000\r\n";
        let offer = parse_offer(body).unwrap();
        assert!(offer.dtmf.is_empty());
        let (sdp, _) = build_answer(
            "10.0.0.2".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert!(sdp.contains("m=audio 40000 RTP/AVP 0\r\n"));
        assert!(!sdp.contains("telephone-event"));
    }

    /// Without a linked AMR codec there is genuinely nothing to answer such an
    /// offer with — decline rather than answer with a codec we can't encode.
    #[test]
    fn build_answer_declines_an_amr_only_offer_when_amr_is_not_linked() {
        let body = "v=0\r\nc=IN IP6 2401:4900:c4:4062::14\r\n\
                     m=audio 30870 RTP/AVP 108\r\n\
                     a=rtpmap:108 AMR/8000\r\n";
        let offer = parse_offer(body).unwrap();
        assert!(build_answer(
            "2401:4900:1::2".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .is_err());
    }

    #[test]
    fn parse_offer_omits_unrecognized_codecs_without_erroring() {
        // GSM/EFR (payload type 3) alongside PCMU — should just skip the
        // one we don't recognize rather than failing the whole offer.
        let body = "v=0\r\nc=IN IP4 10.0.0.5\r\nm=audio 49170 RTP/AVP 0 3\r\n\
                     a=rtpmap:3 GSM/8000\r\n";
        let offer = parse_offer(body).unwrap();
        assert_eq!(offer.offered.len(), 1);
        assert_eq!(offer.offered[0].codec, NegotiatedCodec::Pcmu);
    }

    #[test]
    fn parse_offer_rejects_missing_connection_line() {
        let body = "v=0\r\nm=audio 50000 RTP/AVP 0\r\n";
        assert!(parse_offer(body).is_err());
    }

    #[test]
    fn build_answer_prefers_pcmu_when_offered() {
        let offer = parse_offer(AIRTEL_LIKE_OFFER).unwrap();
        let (sdp, codec) = build_answer(
            "1.2.3.4".parse().unwrap(),
            40000,
            999,
            &offer,
            true,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::Pcmu);
        assert!(sdp.contains("m=audio 40000 RTP/AVP 0\r\n"));
        assert!(sdp.contains("a=rtpmap:0 PCMU/8000"));
        assert!(!sdp.contains("AMR-WB"));
    }

    #[test]
    fn build_answer_falls_back_to_amr_wb_when_pcmu_absent_and_amr_available() {
        // `octet-align=1` is required for the offer to be answerable at all —
        // it is the only AMR-WB framing this client can produce or consume.
        let body = "v=0\r\nc=IN IP4 10.0.0.5\r\nm=audio 49170 RTP/AVP 97\r\n\
                     a=rtpmap:97 AMR-WB/16000\r\na=fmtp:97 octet-align=1\r\n";
        let offer = parse_offer(body).unwrap();
        let (sdp, codec) = build_answer(
            "1.2.3.4".parse().unwrap(),
            40000,
            999,
            &offer,
            true,
            false,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::AmrWb);
        // Echoes the offer's own payload type (97), not the hardcoded 96.
        assert!(sdp.contains("m=audio 40000 RTP/AVP 97\r\n"));
        assert!(sdp.contains("a=rtpmap:97 AMR-WB/16000"));
    }

    #[test]
    fn build_answer_errors_when_amr_wb_only_offer_and_amr_unavailable() {
        let body = "v=0\r\nc=IN IP4 10.0.0.5\r\nm=audio 49170 RTP/AVP 96\r\n\
                     a=rtpmap:96 AMR-WB/16000\r\n";
        let offer = parse_offer(body).unwrap();
        let result = build_answer(
            "1.2.3.4".parse().unwrap(),
            40000,
            999,
            &offer,
            false,
            false,
            AnswerPreference::legacy(),
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn build_answer_errors_when_offer_has_no_recognized_codec() {
        let body = "v=0\r\nc=IN IP4 10.0.0.5\r\nm=audio 49170 RTP/AVP 3\r\n\
                     a=rtpmap:3 GSM/8000\r\n";
        let offer = parse_offer(body).unwrap();
        let result = build_answer(
            "1.2.3.4".parse().unwrap(),
            40000,
            999,
            &offer,
            true,
            false,
            AnswerPreference::legacy(),
            None,
        );
        assert!(result.is_err());
    }

    /// The whole point of wideband mode: when the bridge can carry 16 kHz all
    /// the way to the PBX, an offer of both PCMU and AMR-WB must take AMR-WB.
    /// Taking PCMU (the narrowband-mode choice) would make the carrier
    /// downsample to 8 kHz before we ever see the audio.
    #[test]
    fn build_answer_prefers_amr_wb_over_pcmu_in_wideband_mode() {
        let offer = parse_offer(AIRTEL_LIKE_OFFER).unwrap();
        let (sdp, codec) = build_answer(
            "1.2.3.4".parse().unwrap(),
            40000,
            999,
            &offer,
            true,
            true,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::AmrWb);
        assert!(sdp.contains("AMR-WB/16000"));
    }

    /// Wideband mode must not make a narrowband-only carrier unanswerable —
    /// a PCMU-only offer is still answered with PCMU, exactly as before.
    #[test]
    fn wideband_mode_still_answers_a_pcmu_only_offer_with_pcmu() {
        let body = "v=0\r\nc=IN IP4 10.0.0.5\r\nm=audio 49170 RTP/AVP 0\r\n";
        let offer = parse_offer(body).unwrap();
        let (_, codec) = build_answer(
            "1.2.3.4".parse().unwrap(),
            40000,
            999,
            &offer,
            true,
            true,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::Pcmu);
    }

    /// ...nor an AMR-NB-only one, which is the other narrowband shape Airtel
    /// actually sends.
    #[test]
    fn wideband_mode_still_answers_an_amr_nb_only_offer_with_amr_nb() {
        let body = "v=0\r\nc=IN IP4 10.0.0.5\r\nm=audio 49170 RTP/AVP 108\r\n\
                     a=rtpmap:108 AMR/8000\r\n";
        let offer = parse_offer(body).unwrap();
        let (_, codec) = build_answer(
            "1.2.3.4".parse().unwrap(),
            40000,
            999,
            &offer,
            true,
            true,
            AnswerPreference::legacy(),
            None,
        )
        .unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::AmrNb);
    }

    /// PJSIP's veth-link offer, roughly as Agent B sends it with a 16 kHz
    /// conference bridge: L16 alongside the usual narrowband codecs.
    const PJSIP_VETH_OFFER: &str = "v=0\r\nc=IN IP4 10.99.0.2\r\n\
         m=audio 4000 RTP/AVP 9 96 0 8\r\n\
         a=rtpmap:9 G722/8000\r\n\
         a=rtpmap:96 L16/16000\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:8 PCMA/8000\r\n";

    /// PJSIP's *real* veth offer, captured from a linked PJSIP running Agent
    /// B's media config. The trap is the trailing T.140 text section, which
    /// reuses payload type **100** — the very number the audio section gave to
    /// `L16/16000` — for `red/1000`. Parsing attributes across the whole body
    /// lets the text section redefine 100, L16 disappears from the audio
    /// codec list, and a wideband call silently drops to PCMU on the veth
    /// (observed on a live Airtel call: `veth_codec="PCMU"` despite
    /// `carrier_codec="AMR-WB"`).
    const PJSIP_REAL_VETH_OFFER: &str = "v=0\r\n\
         o=- 3992923331 3992923331 IN IP4 10.99.0.2\r\n\
         s=pjmedia\r\n\
         t=0 0\r\n\
         m=audio 4000 RTP/AVP 9 96 97 98 3 0 8 99 100 120 121 122\r\n\
         c=IN IP4 10.99.0.2\r\n\
         a=sendrecv\r\n\
         a=rtpmap:9 G722/8000\r\n\
         a=rtpmap:96 speex/16000\r\n\
         a=rtpmap:97 speex/8000\r\n\
         a=rtpmap:98 iLBC/8000\r\n\
         a=rtpmap:3 GSM/8000\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:8 PCMA/8000\r\n\
         a=rtpmap:99 speex/32000\r\n\
         a=rtpmap:100 L16/16000\r\n\
         a=rtpmap:120 telephone-event/8000\r\n\
         m=text 4002 RTP/AVP 100 98\r\n\
         c=IN IP4 10.99.0.2\r\n\
         a=rtpmap:100 red/1000\r\n\
         a=rtpmap:98 t140/1000\r\n";

    #[test]
    fn a_later_media_sections_payload_types_do_not_redefine_the_audio_ones() {
        let offer = parse_offer(PJSIP_REAL_VETH_OFFER).unwrap();
        let l16 = offer
            .offered
            .iter()
            .find(|c| c.codec == NegotiatedCodec::L16)
            .expect("L16 on pt 100 must survive the m=text section reusing pt 100");
        assert_eq!(l16.payload_type, 100);

        let (_, codec) =
            build_veth_answer("10.99.0.1".parse().unwrap(), 40000, 1, &offer, true).unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::L16);
        assert_eq!(codec.payload_type, 100);
    }

    /// Spec 085: Agent B now also offers AMR-WB, AMR and Opus (listed before
    /// L16 and PCMU, as PJSIP orders them by priority). Agent A must keep
    /// answering the veth link with L16 / PCMU by name and ignore the rest.
    const PJSIP_VETH_OFFER_WITH_AMR_OPUS: &str = "v=0\r\n\
         o=- 3992923331 3992923331 IN IP4 10.99.0.2\r\n\
         s=pjmedia\r\n\
         t=0 0\r\n\
         m=audio 4000 RTP/AVP 9 101 102 103 0 8 100 120\r\n\
         c=IN IP4 10.99.0.2\r\n\
         a=sendrecv\r\n\
         a=rtpmap:9 G722/8000\r\n\
         a=rtpmap:101 AMR-WB/16000\r\n\
         a=fmtp:101 octet-align=0\r\n\
         a=rtpmap:102 AMR/8000\r\n\
         a=fmtp:102 octet-align=0\r\n\
         a=rtpmap:103 opus/48000/2\r\n\
         a=fmtp:103 useinbandfec=1\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:8 PCMA/8000\r\n\
         a=rtpmap:100 L16/16000\r\n\
         a=rtpmap:120 telephone-event/8000\r\n";

    #[test]
    fn veth_codec_selection_ignores_the_phone_facing_amr_and_opus_offers() {
        let offer = parse_offer(PJSIP_VETH_OFFER_WITH_AMR_OPUS).unwrap();
        let wide = select_veth_codec(&offer, true).expect("a wideband pick");
        assert_eq!(wide.codec, NegotiatedCodec::L16);
        let narrow = select_veth_codec(&offer, false).expect("a narrowband pick");
        assert_eq!(narrow.codec, NegotiatedCodec::Pcmu);
    }

    /// An offer whose only `telephone-event` is at 8 kHz still gets one on a
    /// wideband L16 answer, and the answer's codec says it counts in 8 kHz:
    /// the 16 kHz carrier leg's relay has to rescale every duration.
    #[test]
    fn a_wideband_veth_answer_falling_back_to_an_8khz_event_reports_that_clock() {
        let offer = parse_offer(PJSIP_VETH_OFFER_WITH_AMR_OPUS).unwrap();
        let (sdp, codec) =
            build_veth_answer("10.99.0.1".parse().unwrap(), 40000, 1, &offer, true).unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::L16);
        assert!(
            sdp.contains("a=rtpmap:120 telephone-event/8000\r\n"),
            "{sdp}"
        );
        assert_eq!(codec.telephone_event(), Some((120, 8000)));
    }

    /// The audio stream's port and address must come from the audio section,
    /// not from whichever `m=` section happened to be parsed last.
    #[test]
    fn the_audio_sections_port_wins_over_a_later_sections() {
        let offer = parse_offer(PJSIP_REAL_VETH_OFFER).unwrap();
        assert_eq!(
            offer.remote_rtp.port(),
            4000,
            "m=audio's port, not m=text's"
        );
    }

    /// specs/043 SDP-01: the `m=text` section this fixture carries must not
    /// simply vanish from the answer — it gets an explicit RFC 3264 §6
    /// decline, in its original position after the negotiated audio line.
    #[test]
    fn a_trailing_non_audio_section_is_declined_not_silently_dropped() {
        let offer = parse_offer(PJSIP_REAL_VETH_OFFER).unwrap();
        let (sdp, _) =
            build_veth_answer("10.99.0.1".parse().unwrap(), 40000, 1, &offer, true).unwrap();
        assert!(
            sdp.contains("m=text 0 RTP/AVP 100 98\r\n"),
            "declined text section must echo its own proto/fmt-list with port 0: {sdp}"
        );
        let audio_pos = sdp.find("m=audio ").expect("negotiated audio line");
        let text_pos = sdp.find("m=text 0").expect("declined text line");
        assert!(
            text_pos > audio_pos,
            "the text section came after audio in the offer, so it must too in the answer: {sdp}"
        );
    }

    /// specs/043 SDP-01: a second `m=audio` section must not silently
    /// overwrite the first's port/codec list (the pre-fix behavior) — the
    /// first is what gets negotiated, and the second is declined.
    #[test]
    fn a_second_audio_section_is_declined_the_first_is_negotiated() {
        let offer_body = "v=0\r\no=- 1 1 IN IP4 5.6.7.8\r\ns=-\r\nc=IN IP4 5.6.7.8\r\n\
             t=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n\
             m=audio 40010 RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\n";
        let offer = parse_offer(offer_body).unwrap();
        assert_eq!(
            offer.remote_rtp.port(),
            40000,
            "the first m=audio section's port must win, not the second's"
        );
        assert_eq!(
            offer.offered.len(),
            1,
            "only the first section's codec list"
        );
        assert_eq!(offer.offered[0].codec, NegotiatedCodec::Pcmu);

        let (sdp, codec) = build_answer(
            "10.0.0.1".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::Legacy,
            None,
        )
        .unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::Pcmu);
        assert!(
            sdp.contains("m=audio 0 RTP/AVP 8\r\n"),
            "the second audio section must be declined (port 0), not negotiated: {sdp}"
        );
    }

    /// An offer with a direction attribute in its audio section (`_dir`,
    /// e.g. `"a=sendonly\r\n"`) that this bridge must answer with the RFC
    /// 3264 §6.1 mirror (`_expect`, e.g. `"a=recvonly\r\n"`).
    fn offer_with_direction(dir: &str) -> SdpOffer {
        let body = format!(
            "v=0\r\no=- 1 1 IN IP4 5.6.7.8\r\ns=-\r\nc=IN IP4 5.6.7.8\r\n\
             t=0 0\r\nm=audio 40000 RTP/AVP 0\r\n{dir}a=rtpmap:0 PCMU/8000\r\n"
        );
        parse_offer(&body).expect("test offer must parse")
    }

    /// specs/043 SDP-02: the answer must state the mirrored direction, not
    /// always claim two-way media regardless of what the offer said.
    #[test]
    fn the_answer_mirrors_a_sendonly_offer_as_recvonly() {
        let offer = offer_with_direction("a=sendonly\r\n");
        assert_eq!(offer.direction, MediaDirection::SendOnly);
        let (sdp, _) = build_answer(
            "10.0.0.1".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::Legacy,
            None,
        )
        .unwrap();
        assert!(sdp.contains("a=recvonly\r\n"), "{sdp}");
        assert!(!sdp.contains("a=sendrecv\r\n"), "{sdp}");
    }

    #[test]
    fn the_answer_mirrors_a_recvonly_offer_as_sendonly() {
        let offer = offer_with_direction("a=recvonly\r\n");
        assert_eq!(offer.direction, MediaDirection::RecvOnly);
        let (sdp, _) = build_answer(
            "10.0.0.1".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::Legacy,
            None,
        )
        .unwrap();
        assert!(sdp.contains("a=sendonly\r\n"), "{sdp}");
    }

    #[test]
    fn the_answer_mirrors_an_inactive_offer_as_inactive() {
        let offer = offer_with_direction("a=inactive\r\n");
        assert_eq!(offer.direction, MediaDirection::Inactive);
        let (sdp, _) = build_answer(
            "10.0.0.1".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::Legacy,
            None,
        )
        .unwrap();
        assert!(sdp.contains("a=inactive\r\n"), "{sdp}");
    }

    /// An offer stating `sendrecv` explicitly, or nothing at all, must still
    /// answer `sendrecv` — today's only real-world case, unchanged.
    #[test]
    fn an_ordinary_offer_still_answers_sendrecv() {
        for dir in ["a=sendrecv\r\n", ""] {
            let offer = offer_with_direction(dir);
            assert_eq!(offer.direction, MediaDirection::SendRecv);
            let (sdp, _) = build_answer(
                "10.0.0.1".parse().unwrap(),
                40000,
                1,
                &offer,
                false,
                false,
                AnswerPreference::Legacy,
                None,
            )
            .unwrap();
            assert!(sdp.contains("a=sendrecv\r\n"), "{sdp}");
        }
    }

    /// PR review, 2026-08-27: a direction attribute placed at *session*
    /// level (before any `m=` line, RFC 4566 §5.14) applies to the audio
    /// section too when the section states none of its own — the
    /// `!in_audio` guard must not skip it just because it comes before the
    /// first `m=` line.
    #[test]
    fn a_session_level_direction_applies_to_the_audio_section() {
        let body = "v=0\r\no=- 1 1 IN IP4 5.6.7.8\r\ns=-\r\nc=IN IP4 5.6.7.8\r\n\
             t=0 0\r\na=sendonly\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";
        let offer = parse_offer(body).unwrap();
        assert_eq!(offer.direction, MediaDirection::SendOnly);
        let (sdp, _) = build_answer(
            "10.0.0.1".parse().unwrap(),
            40000,
            1,
            &offer,
            false,
            false,
            AnswerPreference::Legacy,
            None,
        )
        .unwrap();
        assert!(sdp.contains("a=recvonly\r\n"), "{sdp}");
    }

    /// The audio section's own direction attribute overrides a session-level
    /// one when both are present (RFC 4566 §5.14).
    #[test]
    fn the_audio_sections_own_direction_overrides_the_session_level_one() {
        let body = "v=0\r\no=- 1 1 IN IP4 5.6.7.8\r\ns=-\r\nc=IN IP4 5.6.7.8\r\n\
             t=0 0\r\na=sendonly\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=inactive\r\n";
        let offer = parse_offer(body).unwrap();
        assert_eq!(offer.direction, MediaDirection::Inactive);
    }

    #[test]
    fn veth_answer_takes_l16_when_the_carrier_leg_is_wideband() {
        let offer = parse_offer(PJSIP_VETH_OFFER).unwrap();
        let (sdp, codec) =
            build_veth_answer("10.99.0.1".parse().unwrap(), 40000, 1, &offer, true).unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::L16);
        assert_eq!(codec.payload_type, 96, "echoes PJSIP's own payload type");
        assert!(sdp.contains("m=audio 40000 RTP/AVP 96\r\n"));
        assert!(sdp.contains("a=rtpmap:96 L16/16000\r\n"));
    }

    /// A narrowband carrier leg has no wideband to preserve, so the veth link
    /// stays on PCMU — the same payload-for-payload passthrough path it took
    /// before L16 existed, even though PJSIP offered L16.
    #[test]
    fn veth_answer_stays_on_pcmu_for_a_narrowband_carrier_leg() {
        let offer = parse_offer(PJSIP_VETH_OFFER).unwrap();
        let (_, codec) =
            build_veth_answer("10.99.0.1".parse().unwrap(), 40000, 1, &offer, false).unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::Pcmu);
        assert_eq!(codec.payload_type, 0);
    }

    /// A PJSIP build without L16 (or with it disabled) must still bridge — it
    /// just falls back to PCMU and transcodes the wideband carrier leg down,
    /// exactly as it did before this feature.
    #[test]
    fn veth_answer_falls_back_to_pcmu_when_pjsip_offers_no_l16() {
        let body = "v=0\r\nc=IN IP4 10.99.0.2\r\nm=audio 4000 RTP/AVP 0 8\r\n\
                     a=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\n";
        let offer = parse_offer(body).unwrap();
        let (_, codec) =
            build_veth_answer("10.99.0.1".parse().unwrap(), 40000, 1, &offer, true).unwrap();
        assert_eq!(codec.codec, NegotiatedCodec::Pcmu);
    }

    #[test]
    fn frame_samples_follow_each_codecs_own_rate() {
        assert_eq!(NegotiatedCodec::Pcmu.frame_samples(), 160);
        assert_eq!(NegotiatedCodec::AmrNb.frame_samples(), 160);
        assert_eq!(NegotiatedCodec::AmrWb.frame_samples(), 320);
        assert_eq!(NegotiatedCodec::L16.frame_samples(), 320);
    }

    // specs/048 MT-06: SDP QoS preconditions (RFC 3312). `remote` below is
    // offer-relative — this bridge's own segment, once inverted to `local`
    // in the answer (research.md Decision 1).

    /// An offer with one `a=des:qos` line naming the given `status_type`/
    /// `strength`/`direction` tokens verbatim, e.g.
    /// `offer_with_precondition("remote", "mandatory", "sendrecv")`.
    fn offer_with_precondition(status_type: &str, strength: &str, direction: &str) -> SdpOffer {
        offer_with_qos(&format!(
            "a=des:qos {strength} {status_type} {direction}\r\n"
        ))
    }

    /// A PCMU offer whose audio section ends with `qos_lines` verbatim.
    fn offer_with_qos(qos_lines: &str) -> SdpOffer {
        let body = format!(
            "v=0\r\no=- 1 1 IN IP4 5.6.7.8\r\ns=-\r\nc=IN IP4 5.6.7.8\r\n\
             t=0 0\r\nm=audio 40000 RTP/AVP 0\r\n\
             a=rtpmap:0 PCMU/8000\r\n{qos_lines}"
        );
        parse_offer(&body).expect("test offer must parse")
    }

    fn cur(status_type: QosStatusType, met: QosDirection) -> QosAnswerLine {
        QosAnswerLine { status_type, met }
    }

    fn des(
        strength: QosStrength,
        status_type: QosStatusType,
        direction: QosDirection,
    ) -> QosDesired {
        QosDesired {
            strength,
            status_type,
            direction,
        }
    }

    fn answer_to(offer: &SdpOffer, preference: AnswerPreference) -> String {
        build_answer(
            "10.0.0.1".parse().unwrap(),
            40000,
            1,
            offer,
            true,
            true,
            preference,
            None,
        )
        .unwrap()
        .0
    }

    /// Just the answer's `qos` lines, in order.
    fn qos_lines(sdp: &str) -> Vec<&str> {
        sdp.lines().filter(|l| l.contains(":qos ")).collect()
    }

    use QosDirection as Dir;
    use QosStatusType as Seg;
    use QosStrength as Str;

    #[test]
    fn a_remote_mandatory_precondition_is_met_local_in_the_answer() {
        let offer = offer_with_precondition("remote", "mandatory", "sendrecv");
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![cur(Seg::Local, Dir::SendRecv)],
                desired: vec![des(Str::Mandatory, Seg::Local, Dir::SendRecv)],
            }
        );
        let sdp = answer_to(&offer, AnswerPreference::Legacy);
        assert_eq!(
            qos_lines(&sdp),
            [
                "a=curr:qos local sendrecv",
                "a=des:qos mandatory local sendrecv"
            ]
        );
    }

    /// PR #68 Greptile review, round 1: a directional precondition
    /// (`recv` only) must be answered with a bounded direction, not
    /// unconditionally `sendrecv` — this bridge's relay is always
    /// full-duplex, but the answer must state what was asked, never
    /// claim more than was asked.
    ///
    /// PR #68 Greptile review, round 2: `send`/`recv` are relative to
    /// whoever generated the SDP, exactly like `local`/`remote` (RFC 3312
    /// §4/§5.2, research.md Decision 1) — the offer's `recv` (the
    /// offerer's own receive direction) is the *answerer's* `send`
    /// direction for that same physical flow, not the answerer's `recv`.
    #[test]
    fn a_recv_only_precondition_is_met_as_send_in_the_answer() {
        let offer = offer_with_precondition("remote", "mandatory", "recv");
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![cur(Seg::Local, Dir::Send)],
                desired: vec![des(Str::Mandatory, Seg::Local, Dir::Send)],
            }
        );
        let sdp = answer_to(&offer, AnswerPreference::Legacy);
        assert!(sdp.contains("a=curr:qos local send\r\n"));
        assert!(!sdp.contains("local sendrecv"), "must not overclaim: {sdp}");
        assert!(
            !sdp.contains("local recv"),
            "must invert, not copy, the offer's direction"
        );
    }

    /// The complementary case: the offer's `send` inverts to the
    /// answer's `recv`.
    #[test]
    fn a_send_only_precondition_is_met_as_recv_in_the_answer() {
        let offer = offer_with_precondition("remote", "mandatory", "send");
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![cur(Seg::Local, Dir::Recv)],
                desired: vec![des(Str::Mandatory, Seg::Local, Dir::Recv)],
            }
        );
    }

    /// User Story 3's mirroring must invert direction too, not just
    /// status-type: the offerer's own `a=curr:qos local send` becomes
    /// `a=curr:qos remote recv` in the answer, not `remote send`.
    #[test]
    fn the_offerers_own_segment_mirroring_inverts_direction_too() {
        let offer = offer_with_qos("a=des:qos mandatory local send\r\na=curr:qos local send\r\n");
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![cur(Seg::Remote, Dir::Recv)],
                desired: vec![des(Str::Mandatory, Seg::Remote, Dir::Recv)],
            }
        );
    }

    #[test]
    fn a_remote_optional_precondition_is_also_met() {
        let offer = offer_with_precondition("remote", "optional", "sendrecv");
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![cur(Seg::Local, Dir::SendRecv)],
                desired: vec![des(Str::Optional, Seg::Local, Dir::SendRecv)],
            }
        );
    }

    /// `none`/`failure` strengths are echoed as they came; an unrecognised
    /// strength has no token to echo, so its `des` line is left out rather
    /// than invented — and no strength ever produces `a=conf:qos`.
    #[test]
    fn other_strengths_are_echoed_and_an_unknown_one_is_left_out() {
        for (strength, echoed) in [("none", true), ("failure", true), ("unknown-token", false)] {
            let offer = offer_with_precondition("remote", strength, "sendrecv");
            let sdp = answer_to(&offer, AnswerPreference::Legacy);
            assert!(sdp.contains("a=curr:qos local sendrecv\r\n"), "{sdp}");
            assert_eq!(
                sdp.contains(&format!("a=des:qos {strength} local sendrecv\r\n")),
                echoed,
                "{strength}: {sdp}"
            );
            assert!(!sdp.contains("a=conf:qos"), "{strength}: {sdp}");
        }
    }

    #[test]
    fn no_precondition_lines_at_all_proceeds_with_no_answer_lines() {
        let offer = offer_of(&[(0, "PCMU/8000")]);
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![],
                desired: vec![]
            }
        );
        let sdp = answer_to(&offer, AnswerPreference::Legacy);
        assert!(
            !sdp.contains("qos"),
            "no precondition lines were offered: {sdp}"
        );
    }

    #[test]
    fn an_e2e_mandatory_precondition_declines_the_call() {
        let offer = offer_with_precondition("e2e", "mandatory", "sendrecv");
        assert_eq!(precondition_verdict(&offer), PreconditionVerdict::Decline);
    }

    /// specs/088 Clarification Q3: with no word from the offerer about its
    /// own half, `e2e` is `none`, never "met" on this bridge's say-so.
    #[test]
    fn an_e2e_optional_precondition_with_no_offerer_status_is_none() {
        let offer = offer_with_precondition("e2e", "optional", "sendrecv");
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![cur(Seg::E2e, Dir::None)],
                desired: vec![des(Str::Optional, Seg::E2e, Dir::SendRecv)],
            }
        );
    }

    /// specs/088 T019: the `e2e` current status is the offerer's own, inverted
    /// — from its `a=curr:qos e2e`, falling back to its `a=curr:qos local`.
    #[test]
    fn the_e2e_current_status_follows_what_the_offerer_says() {
        for (curr, expected) in [
            ("a=curr:qos e2e send\r\n", Dir::Recv),
            ("a=curr:qos e2e none\r\n", Dir::None),
            ("a=curr:qos local send\r\n", Dir::Recv),
            (
                "a=curr:qos e2e sendrecv\r\na=curr:qos local none\r\n",
                Dir::SendRecv,
            ),
        ] {
            let offer = offer_with_qos(&format!("a=des:qos optional e2e sendrecv\r\n{curr}"));
            let PreconditionVerdict::Proceed { current, .. } = precondition_verdict(&offer) else {
                panic!("{curr}: declined");
            };
            assert_eq!(current[0], cur(Seg::E2e, expected), "{curr}");
        }
    }

    #[test]
    fn a_remote_mandatory_line_combined_with_an_e2e_mandatory_line_still_declines() {
        let offer = offer_with_qos(
            "a=des:qos mandatory remote sendrecv\r\na=des:qos mandatory e2e sendrecv\r\n",
        );
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Decline,
            "the unconfirmable e2e line must govern, not be masked by the confirmable remote line"
        );
    }

    #[test]
    fn a_malformed_qos_line_is_skipped_and_the_rest_still_answered() {
        let offer = offer_with_qos(
            "a=des:qos mandatory remote sendrecv\r\n\
             a=des:qos optional remote recvonly-is-not-a-real-token\r\n",
        );
        // The second line's malformed direction token is simply skipped
        // (parse_qos_direction returns None) — only the first line
        // survives into `preconditions`, proving multiple lines are each
        // read independently rather than merged or short-circuited.
        assert_eq!(offer.preconditions.len(), 1);
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![cur(Seg::Local, Dir::SendRecv)],
                desired: vec![des(Str::Mandatory, Seg::Local, Dir::SendRecv)],
            }
        );
    }

    /// User Story 3: the offer's own `local`-status-type claim is mirrored
    /// through inverted (`local`→`remote`), never a value this bridge
    /// invents.
    #[test]
    fn the_offerers_own_segment_is_mirrored_not_invented() {
        let offer =
            offer_with_qos("a=des:qos mandatory local sendrecv\r\na=curr:qos local none\r\n");
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![cur(Seg::Remote, Dir::None)],
                desired: vec![des(Str::Mandatory, Seg::Remote, Dir::SendRecv)],
            },
            "a local-status-type a=des line must not itself produce a curr line; \
             only the offer's own a=curr:qos local claim, mirrored, may"
        );
    }

    #[test]
    fn a_local_status_type_line_with_no_matching_curr_line_states_no_current_status() {
        let offer = offer_with_precondition("local", "mandatory", "sendrecv");
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![],
                desired: vec![des(Str::Mandatory, Seg::Remote, Dir::SendRecv)],
            },
            "no a=curr:qos local line was offered, so nothing may be fabricated for it"
        );
    }

    /// FR-007 / spec Edge Cases: `Require: precondition` with no
    /// `a=des:qos` lines at all is not a reason to decline.
    #[test]
    fn require_precondition_with_no_qos_lines_is_treated_as_no_precondition() {
        let offer = offer_of(&[(0, "PCMU/8000")]);
        assert!(offer.preconditions.is_empty());
        assert_eq!(
            precondition_verdict(&offer),
            PreconditionVerdict::Proceed {
                current: vec![],
                desired: vec![]
            }
        );
    }

    /// specs/088 T018 golden: T2's offer is answered with exactly RFC 3312
    /// §13.2 SDP2's shape — our segment met, the offerer's mirrored, its
    /// desired status inverted at the same strength, and no `a=conf:qos`
    /// (which would invite an `UPDATE` with an offer, which this bridge
    /// refuses `488`).
    #[test]
    fn the_t2_offer_gets_the_rfc_3312_answer() {
        use crate::ims::body::fixtures::T2_SDP;
        let offer = parse_offer(T2_SDP).unwrap();
        for preference in [AnswerPreference::Cellular, AnswerPreference::Legacy] {
            let sdp = answer_to(&offer, preference);
            assert_eq!(
                qos_lines(&sdp),
                [
                    "a=curr:qos local sendrecv",
                    "a=curr:qos remote sendrecv",
                    "a=des:qos mandatory remote sendrecv",
                    "a=des:qos optional local sendrecv",
                ],
                "{preference:?}: {sdp}"
            );
            assert!(!sdp.contains("a=conf:qos"), "{sdp}");
            assert!(sdp.contains("m=audio 40000 RTP/AVP 110 96\r\n"), "{sdp}");
        }
        assert!(offerer_unmet_mandatory(&offer).is_empty());
    }

    /// specs/088 T019: RFC 3312 §13.2's SDP1 (both segments unreserved,
    /// both mandatory). The answer's desired lines match SDP2's; its current
    /// lines differ from SDP2 only where this bridge is better placed than
    /// the RFC's answerer — its own segment is already met — and it never
    /// asks the offerer to confirm (no `a=conf:qos remote`).
    #[test]
    fn rfc_3312_section_13_2_sdp1_is_answered_like_sdp2() {
        let offer = offer_with_qos(
            "a=curr:qos local none\r\n\
             a=curr:qos remote none\r\n\
             a=des:qos mandatory local sendrecv\r\n\
             a=des:qos mandatory remote sendrecv\r\n",
        );
        let sdp = answer_to(&offer, AnswerPreference::Legacy);
        assert_eq!(
            qos_lines(&sdp),
            [
                "a=curr:qos local sendrecv",
                "a=curr:qos remote none",
                "a=des:qos mandatory remote sendrecv",
                "a=des:qos mandatory local sendrecv",
            ]
        );
    }

    #[test]
    fn a_directional_desired_line_inverts_type_and_direction() {
        let offer = offer_with_precondition("local", "optional", "send");
        let sdp = answer_to(&offer, AnswerPreference::Legacy);
        assert_eq!(qos_lines(&sdp), ["a=des:qos optional remote recv"]);
    }

    /// specs/088 T020 (FR-018a): the offerer's mandatory segment it says
    /// is unmet, reported by the missing halves only.
    #[test]
    fn offerer_unmet_mandatory_names_the_missing_halves() {
        let none =
            offer_with_qos("a=curr:qos local none\r\na=des:qos mandatory local sendrecv\r\n");
        assert_eq!(
            offerer_unmet_mandatory(&none),
            [(Seg::Local, Dir::SendRecv)]
        );

        let send =
            offer_with_qos("a=curr:qos local send\r\na=des:qos mandatory local sendrecv\r\n");
        assert_eq!(offerer_unmet_mandatory(&send), [(Seg::Local, Dir::Recv)]);

        let absent = offer_with_precondition("local", "mandatory", "send");
        assert_eq!(offerer_unmet_mandatory(&absent), [(Seg::Local, Dir::Send)]);

        // Optional, or our own segment: never reported.
        let optional =
            offer_with_qos("a=curr:qos local none\r\na=des:qos optional local sendrecv\r\n");
        assert!(offerer_unmet_mandatory(&optional).is_empty());
        let ours = offer_with_precondition("remote", "mandatory", "sendrecv");
        assert!(offerer_unmet_mandatory(&ours).is_empty());
    }

    /// specs/088 T021: offers with no precondition lines are answered
    /// byte-for-byte as v8.20.0 answered them (captured before the change).
    #[test]
    fn answers_to_offers_without_preconditions_are_unchanged() {
        for (offer, expected) in [
            (
                JIO_MT_OFFER,
                "v=0\r\no=- 7 7 IN IP4 192.0.2.1\r\ns=gsm-sip-bridge vowifi bridge\r\n\
                 c=IN IP4 192.0.2.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 110 105\r\nb=AS:49\r\n\
                 b=RS:800\r\nb=RR:2400\r\na=rtpmap:110 AMR-WB/16000\r\n\
                 a=fmtp:110 mode-set=0,1,2,3;octet-align=1; mode-change-capability=2\r\n\
                 a=rtpmap:105 telephone-event/16000\r\na=fmtp:105 0-15\r\na=ptime:20\r\n\
                 a=maxptime:240\r\na=sendrecv\r\n",
            ),
            (
                AIRTEL_LIKE_OFFER,
                "v=0\r\no=- 7 7 IN IP4 192.0.2.1\r\ns=gsm-sip-bridge vowifi bridge\r\n\
                 c=IN IP4 192.0.2.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 96\r\nb=AS:49\r\n\
                 b=RS:800\r\nb=RR:2400\r\na=rtpmap:96 AMR-WB/16000\r\na=fmtp:96 octet-align=1\r\n\
                 a=ptime:20\r\na=sendrecv\r\n",
            ),
        ] {
            let offer = parse_offer(offer).unwrap();
            let (sdp, _) = build_answer(
                "192.0.2.1".parse().unwrap(),
                40000,
                7,
                &offer,
                true,
                true,
                AnswerPreference::Cellular,
                None,
            )
            .unwrap();
            assert_eq!(sdp, expected);
        }

        let offer = parse_offer(PJSIP_REAL_VETH_OFFER).unwrap();
        let (sdp, _) =
            build_veth_answer("10.99.0.1".parse().unwrap(), 40000, 7, &offer, true).unwrap();
        assert_eq!(
            sdp,
            "v=0\r\no=- 7 7 IN IP4 10.99.0.1\r\ns=gsm-sip-bridge vowifi bridge\r\n\
             c=IN IP4 10.99.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 100 120\r\nb=AS:280\r\n\
             b=RS:800\r\nb=RR:2400\r\na=rtpmap:100 L16/16000\r\n\
             a=rtpmap:120 telephone-event/8000\r\na=fmtp:120 0-15\r\na=ptime:20\r\n\
             a=sendrecv\r\nm=text 0 RTP/AVP 100 98\r\n"
        );
    }
}

#[cfg(test)]
mod reanswer_tests {
    use super::*;

    /// This side's SDP as a call placed it.
    const OURS: &str = "v=0\r\n\
        o=- 2357052722 2357052722 IN IP4 192.0.2.67\r\n\
        s=gsm-sip-bridge test call\r\n\
        c=IN IP4 192.0.2.67\r\n\
        t=0 0\r\n\
        m=audio 36185 RTP/AVP 96 0\r\n\
        a=rtpmap:96 AMR-WB/16000\r\n\
        a=fmtp:96 octet-align=1\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=sendrecv\r\n";

    /// A carrier's hold re-offer: AMR-WB bandwidth-efficient at 102.
    const HOLD: &str = "v=0\r\n\
        o=- 73193688 73193689 IN IP4 198.51.100.48\r\n\
        s=SBC call\r\n\
        c=IN IP4 198.51.100.48\r\n\
        t=0 0\r\n\
        m=audio 33694 RTP/AVP 100 102 103\r\n\
        a=rtpmap:100 telephone-event/8000\r\n\
        a=sendonly\r\n\
        a=rtpmap:102 AMR-WB/16000\r\n\
        a=fmtp:102 mode-change-capability=2;max-red=0\r\n\
        a=rtpmap:103 telephone-event/16000\r\n\
        a=fmtp:103 0-15\r\n";

    fn reanswer(previous: &str) -> BridgeResult<(String, ChosenCodec)> {
        let offer = parse_offer(HOLD).unwrap();
        let entry = offer.offered[0].clone();
        build_reanswer(previous, &entry, &offer, MediaDirection::SendRecv)
    }

    fn direction_of(sdp: &str) -> MediaDirection {
        parse_offer(sdp).unwrap().direction
    }

    /// specs/166: the hold offer is this side's last SDP at the next `o=`
    /// version with the phone's direction, and nothing else different.
    #[test]
    fn a_hold_reoffer_is_the_last_sdp_at_the_next_version_with_the_direction() {
        for direction in [
            MediaDirection::SendOnly,
            MediaDirection::Inactive,
            MediaDirection::SendRecv,
        ] {
            let offer = build_hold_reoffer(OURS, direction).unwrap();
            assert!(
                offer.contains("o=- 2357052722 2357052723 IN IP4 192.0.2.67\r\n"),
                "{offer}"
            );
            assert_eq!(direction_of(&offer), direction, "{offer}");
            let strip = |sdp: &str| {
                sdp.lines()
                    .filter(|l| {
                        !l.starts_with("o=")
                            && !l.starts_with("a=send")
                            && !l.starts_with("a=recv")
                            && !l.starts_with("a=inactive")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            assert_eq!(
                strip(&offer),
                strip(OURS),
                "only o= and the direction change"
            );
        }
    }

    /// specs/166 contracts/sip-behaviour.md: the answer to a carrier
    /// re-INVITE while the phone holds the call, every cell of the table.
    #[test]
    fn build_reanswer_narrows_by_the_phone_direction() {
        use MediaDirection::{Inactive, RecvOnly, SendOnly, SendRecv};
        let table = [
            // (carrier offer, phone, answer)
            (SendRecv, SendRecv, SendRecv),
            (SendRecv, SendOnly, SendOnly),
            (SendRecv, Inactive, Inactive),
            (SendOnly, SendRecv, RecvOnly),
            (SendOnly, SendOnly, Inactive),
            (SendOnly, Inactive, Inactive),
            (RecvOnly, SendRecv, SendOnly),
            (RecvOnly, SendOnly, SendOnly),
            (RecvOnly, Inactive, Inactive),
            (Inactive, SendRecv, Inactive),
            (Inactive, SendOnly, Inactive),
            (Inactive, Inactive, Inactive),
        ];
        for (offered, phone, expected) in table {
            let body = restate_direction(HOLD, offered).unwrap();
            let offer = parse_offer(&body).unwrap();
            assert_eq!(offer.direction, offered);
            let entry = offer.offered[0].clone();
            let (answer, _) = build_reanswer(OURS, &entry, &offer, phone).unwrap();
            assert_eq!(
                direction_of(&answer),
                expected,
                "carrier {offered:?}, phone {phone:?}: {answer}"
            );
            assert_eq!(
                answer.matches("a=sendrecv").count()
                    + answer.matches("a=sendonly").count()
                    + answer.matches("a=recvonly").count()
                    + answer.matches("a=inactive").count(),
                1,
                "exactly one direction line: {answer}"
            );
        }
    }

    #[test]
    fn narrowing_is_the_intersection_of_both_directions() {
        use MediaDirection::{Inactive, RecvOnly, SendOnly, SendRecv};
        let all = [SendRecv, SendOnly, RecvOnly, Inactive];
        for a in all {
            for b in all {
                let n = a.narrowed_by(b);
                assert_eq!(n.sends(), a.sends() && b.sends(), "{a:?} {b:?}");
                assert_eq!(n.receives(), a.receives() && b.receives(), "{a:?} {b:?}");
            }
            assert_eq!(MediaDirection::from_phone_hold(a.as_phone_hold()), Some(a));
        }
        assert_eq!(MediaDirection::from_phone_hold("hold"), None);
    }

    #[test]
    fn a_reanswer_is_the_next_version_of_this_sides_sdp() {
        let (answer, chosen) = reanswer(OURS).unwrap();
        let lines: Vec<&str> = answer.split("\r\n").collect();
        assert_eq!(lines[0], "v=0");
        assert_eq!(lines[1], "o=- 2357052722 2357052723 IN IP4 192.0.2.67");
        assert_eq!(lines[2], "s=gsm-sip-bridge test call");
        assert_eq!(lines[3], "c=IN IP4 192.0.2.67");
        assert!(
            answer.contains("m=audio 36185 RTP/AVP 102 103\r\n"),
            "{answer}"
        );
        assert!(answer.contains("a=fmtp:102 mode-change-capability=2;max-red=0\r\n"));
        assert!(answer.contains("a=recvonly\r\n"));
        assert!(!answer.contains("a=rtcp:"), "none was declared before");
        assert_eq!(
            chosen,
            ChosenCodec {
                codec: NegotiatedCodec::AmrWb,
                payload_type: 102,
                octet_aligned: false,
                dtmf_payload_type: Some(103),
                dtmf_clock_rate: Some(16000),
                mode_set: None,
            }
        );
        // The answer is itself a valid previous SDP for the next one.
        let (next, _) = reanswer(&answer).unwrap();
        assert!(next.contains("o=- 2357052722 2357052724 IN IP4 192.0.2.67\r\n"));
    }

    /// An explicit RTCP port this side declared stays declared.
    #[test]
    fn a_reanswer_keeps_the_declared_rtcp_port() {
        let previous = OURS.replace("a=sendrecv\r\n", "a=rtcp:40001\r\na=sendrecv\r\n");
        let (answer, _) = reanswer(&previous).unwrap();
        assert!(answer.contains("a=rtcp:40001\r\n"), "{answer}");
    }

    #[test]
    fn a_previous_sdp_without_a_versionable_origin_has_no_reanswer() {
        for previous in [
            OURS.replace("o=- 2357052722 2357052722 IN IP4 192.0.2.67\r\n", ""),
            OURS.replace("2357052722 2357052722", "2357052722 next"),
            OURS.replace("2357052722 2357052722", &format!("2357052722 {}", u64::MAX)),
            OURS.replace(" IN IP4 192.0.2.67\r\ns=", " IN IP4\r\ns="),
            OURS.replace("s=gsm-sip-bridge test call\r\n", ""),
        ] {
            assert!(reanswer(&previous).is_err(), "{previous}");
        }
    }

    #[test]
    fn directions_answer_and_flow_as_rfc_3264_has_them() {
        use MediaDirection::{Inactive, RecvOnly, SendOnly, SendRecv};
        assert_eq!(SendOnly.answered(), RecvOnly);
        assert_eq!(RecvOnly.answered(), SendOnly);
        assert_eq!(Inactive.answered(), Inactive);
        assert_eq!(SendRecv.answered(), SendRecv);
        assert_eq!(
            [SendRecv, SendOnly, RecvOnly, Inactive].map(MediaDirection::sends),
            [true, true, false, false]
        );
        assert_eq!(
            [SendRecv, SendOnly, RecvOnly, Inactive].map(MediaDirection::receives),
            [true, false, true, false]
        );
    }
}
