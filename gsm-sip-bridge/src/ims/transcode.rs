//! Transcoding RTP relay between the carrier leg and the veth leg of an
//! inbound VoWiFi call — terminating the codec on each side and re-encoding,
//! rather than forwarding opaque payloads.
//!
//! `ims::agent`'s plain `relay_rtp` forwards RTP packets untouched, which is
//! all that's needed when both legs agreed on PCMU. But a real carrier
//! commonly offers **no PCMU at all** on a mobile-terminating VoWiFi INVITE —
//! Airtel was observed offering AMR-WB+AMR-NB on some calls and AMR-NB alone
//! on others — so without transcoding those calls can only be declined.
//!
//! Either leg can be narrowband or wideband, and the two need not match:
//!
//! | carrier leg | veth leg     | what happens here                        |
//! |-------------|--------------|------------------------------------------|
//! | AMR-WB 16k  | L16 16k      | decode/encode only — **no resampling**   |
//! | AMR-WB 16k  | PCMU 8k      | decode, downsample, µ-law                |
//! | AMR-NB 8k   | PCMU 8k      | decode, µ-law — no resampling            |
//! | PCMU 8k     | PCMU 8k      | not here: `agent::relay_rtp` passes bytes |
//!
//! The first row is the one worth having: the carrier's AMR-WB *is* real
//! 16 kHz audio, and L16 carries it to Agent B's PJSIP leg (whose conference
//! bridge also runs at 16 kHz) without ever passing through 8 kHz. The second
//! row is the fallback when Agent B's PJSIP has no L16 codec to offer, and is
//! what every wideband call did before L16 existed.
//!
//! RTP framing for either AMR flavour is handled by `super::amr_rtp`, which
//! supports both the octet-aligned and the bandwidth-efficient payload
//! formats — the carrier's offer decides which, and it is not ours to choose.

use super::amr_rtp::{self, AmrKind};
use super::carrier_leg::{CarrierEnd, CarrierLabels, CarrierLeg, Relabel};
use super::rtp;
use super::sdp::{ChosenCodec, NegotiatedCodec};
use crate::error::{BridgeError, BridgeResult};
use std::io;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often a blocking `recv` wakes to re-check `stop`, bounding how
/// quickly a hangup silences the relay. Matches `agent::RELAY_POLL_INTERVAL`.
const RELAY_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// The AMR mode we prefer to encode in, one per flavour: AMR-WB mode 2
/// (12.65 kbit/s) and AMR mode 7 (12.2 kbit/s), the usual VoLTE operating
/// points. A leg whose `mode-set` leaves the preferred mode out is encoded in
/// another mode the set allows ([`encode_mode`]). The far end signals its own
/// mode per frame and we decode whatever it sends, so these only govern our
/// own encoding.
const WB_PREFERRED_MODE: u8 = 2;
const NB_PREFERRED_MODE: u8 = 7;

/// The mode to encode in on a leg that agreed `mode_set` (bit `n` for mode
/// `n`, `None` for every mode): `preferred` when the set includes it, or
/// else the highest mode below it, or else the lowest above it. RFC 4867
/// §8.1 has a sender keep to the agreed set; a carrier may discard frames
/// outside it. A re-offer can narrow the set mid-call (code review finding),
/// so the relay picks the mode again whenever the carrier leg's labels change.
fn encode_mode(preferred: u8, mode_set: Option<u16>) -> u8 {
    let Some(set) = mode_set.filter(|&set| set != 0) else {
        return preferred;
    };
    let allowed = |mode: u8| set & (1 << mode) != 0;
    if allowed(preferred) {
        return preferred;
    }
    (0..preferred)
        .rev()
        .find(|&mode| allowed(mode))
        .or_else(|| (preferred + 1..16).find(|&mode| allowed(mode)))
        .unwrap_or(preferred)
}

/// The mode `kind` prefers to encode in.
fn preferred_mode(kind: AmrKind) -> u8 {
    match kind {
        AmrKind::Nb => NB_PREFERRED_MODE,
        AmrKind::Wb => WB_PREFERRED_MODE,
    }
}

/// AMR-WB mode `mode` (0 to 8); anything higher is mode 8.
fn wb_mode(mode: u8) -> amr_safe::Mode {
    use amr_safe::Mode::*;
    match mode {
        0 => R660,
        1 => R885,
        2 => R1265,
        3 => R1425,
        4 => R1585,
        5 => R1825,
        6 => R1985,
        7 => R2305,
        _ => R2385,
    }
}

/// AMR mode `mode` (0 to 7); anything higher is mode 7.
fn nb_mode(mode: u8) -> amr_safe::NbMode {
    use amr_safe::NbMode::*;
    match mode {
        0 => R475,
        1 => R515,
        2 => R590,
        3 => R670,
        4 => R740,
        5 => R795,
        6 => R1020,
        _ => R1220,
    }
}
/// Big enough for any payload either leg can send: the largest is one 20 ms
/// L16/16000 frame, 320 samples × 2 bytes + RTP header.
const RECV_BUF: usize = 2048;

/// Halves the sample rate with a 3-tap `(1,2,1)/4` FIR to suppress the
/// aliasing a bare drop-every-other-sample would fold back into the band —
/// AMR-WB carries real energy above 4kHz, so decimating without it makes
/// speech sound harsh and metallic rather than merely dull.
#[derive(Default)]
struct Downsampler {
    /// The last input sample of the previous block, so the filter window can
    /// straddle block boundaries instead of resetting (which would tick
    /// audibly every 20ms).
    prev: i16,
}

impl Downsampler {
    fn process(&mut self, input: &[i16]) -> Vec<i16> {
        let mut out = Vec::with_capacity(input.len() / 2);
        for &[a, b] in input.as_chunks::<2>().0 {
            let filtered = (self.prev as i32 + 2 * a as i32 + b as i32) / 4;
            out.push(filtered.clamp(i16::MIN as i32, i16::MAX as i32) as i16);
            self.prev = b;
        }
        out
    }
}

/// Doubles the sample rate by linear interpolation. Cheap, and adequate
/// here: the source is 8kHz telephony audio, so there is genuinely no
/// content above 4kHz to reconstruct — a fancier filter would invent detail
/// that was never in the signal.
#[derive(Default)]
struct Upsampler {
    prev: i16,
}

impl Upsampler {
    fn process(&mut self, input: &[i16]) -> Vec<i16> {
        let mut out = Vec::with_capacity(input.len() * 2);
        for &s in input {
            out.push(((self.prev as i32 + s as i32) / 2) as i16);
            out.push(s);
            self.prev = s;
        }
        out
    }
}

/// Rate conversion for one direction of the relay. Every codec here is either
/// 8 kHz or 16 kHz, so the only ratios that can arise are 1:1, 2:1 and 1:2 —
/// and 1:1 is the interesting one, since that is what an AMR-WB carrier leg
/// bridged to an L16 veth leg gets: no resampling at all.
enum Resampler {
    Passthrough,
    Down(Downsampler),
    Up(Upsampler),
}

impl Resampler {
    fn between(from_rate: u32, to_rate: u32) -> BridgeResult<Self> {
        match (from_rate, to_rate) {
            (a, b) if a == b => Ok(Self::Passthrough),
            (16000, 8000) => Ok(Self::Down(Downsampler::default())),
            (8000, 16000) => Ok(Self::Up(Upsampler::default())),
            (a, b) => Err(BridgeError::Ims(format!("no resampler for {a}Hz -> {b}Hz"))),
        }
    }

    fn process(&mut self, pcm: Vec<i16>) -> Vec<i16> {
        match self {
            Self::Passthrough => pcm,
            Self::Down(d) => d.process(&pcm),
            Self::Up(u) => u.process(&pcm),
        }
    }
}

/// Either AMR flavour's decoder. An enum rather than a trait object: there are
/// exactly two, they are chosen once per call, and the frame sizes differ.
enum AmrDecoder {
    Nb(amr_safe::NbDecoder),
    Wb(amr_safe::WbDecoder),
}

impl AmrDecoder {
    /// Decode one MIME-layout frame to PCM *at the codec's own rate*
    /// (8kHz narrowband, 16kHz wideband).
    fn decode(&mut self, frame: &[u8]) -> Vec<i16> {
        match self {
            Self::Nb(d) => d.decode(frame).to_vec(),
            Self::Wb(d) => d.decode(frame).to_vec(),
        }
    }
}

enum AmrEncoder {
    Nb(amr_safe::NbEncoder),
    Wb(amr_safe::WbEncoder),
}

impl AmrEncoder {
    /// Encode exactly one frame's worth of PCM (already at the codec's own
    /// rate) in mode `mode`, returning the MIME-layout frame.
    fn encode(&mut self, pcm: &[i16], mode: u8) -> Option<Vec<u8>> {
        match self {
            Self::Nb(e) => {
                let frame: [i16; amr_safe::NB_FRAME_SAMPLES] = pcm.try_into().ok()?;
                Some(e.encode(nb_mode(mode), &frame))
            }
            Self::Wb(e) => {
                let frame: [i16; amr_safe::FRAME_SAMPLES] = pcm.try_into().ok()?;
                Some(e.encode(wb_mode(mode), &frame))
            }
        }
    }

    /// The mode this flavour prefers to encode in.
    fn preferred_mode(&self) -> u8 {
        preferred_mode(match self {
            Self::Nb(_) => AmrKind::Nb,
            Self::Wb(_) => AmrKind::Wb,
        })
    }
}

/// The AMR flavour a `NegotiatedCodec` names, or `None` if it isn't AMR.
fn amr_kind(codec: NegotiatedCodec) -> Option<AmrKind> {
    match codec {
        NegotiatedCodec::AmrNb => Some(AmrKind::Nb),
        NegotiatedCodec::AmrWb => Some(AmrKind::Wb),
        NegotiatedCodec::Pcmu | NegotiatedCodec::L16 => None,
    }
}

/// Turns one leg's RTP payloads into PCM at that leg's own sample rate.
enum Decoder {
    Pcmu,
    L16,
    Amr {
        decoder: AmrDecoder,
        kind: AmrKind,
        octet_aligned: bool,
    },
}

impl Decoder {
    fn new(leg: ChosenCodec) -> BridgeResult<Self> {
        Ok(match amr_kind(leg.codec) {
            None if leg.codec == NegotiatedCodec::L16 => Self::L16,
            None => Self::Pcmu,
            Some(kind) => Self::Amr {
                decoder: match kind {
                    AmrKind::Nb => AmrDecoder::Nb(amr_safe::NbDecoder::new().map_err(|e| {
                        BridgeError::Ims(format!("AMR-NB decoder init failed: {e}"))
                    })?),
                    AmrKind::Wb => AmrDecoder::Wb(amr_safe::WbDecoder::new().map_err(|e| {
                        BridgeError::Ims(format!("AMR-WB decoder init failed: {e}"))
                    })?),
                },
                kind,
                octet_aligned: leg.octet_aligned,
            },
        })
    }

    /// Reads AMR payloads in this framing from now on (a carrier re-INVITE
    /// can change it, `ims::carrier_leg`). Nothing else has a framing.
    fn set_octet_aligned(&mut self, framing: bool) {
        if let Self::Amr { octet_aligned, .. } = self {
            *octet_aligned = framing;
        }
    }

    /// `None` for a payload carrying no speech (comfort noise, AMR `NO_DATA`,
    /// or a garbled packet) — those occur routinely on a live call and are
    /// simply skipped.
    fn decode(&mut self, payload: &[u8]) -> Option<Vec<i16>> {
        match self {
            Self::Pcmu => Some(payload.iter().map(|&b| rtp::ulaw_to_linear(b)).collect()),
            // RFC 3551 §4.5.11: L16 samples are 16-bit two's complement, in
            // network (big-endian) byte order, with no payload header.
            Self::L16 => Some(
                payload
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&s| i16::from_be_bytes(s))
                    .collect(),
            ),
            Self::Amr {
                decoder,
                kind,
                octet_aligned,
            } => {
                let frame = amr_rtp::payload_to_frame(payload, *kind, *octet_aligned)?;
                Some(decoder.decode(&frame))
            }
        }
    }
}

/// Turns PCM at one leg's own sample rate back into that leg's RTP payloads.
enum Encoder {
    Pcmu,
    L16,
    Amr {
        encoder: AmrEncoder,
        kind: AmrKind,
        octet_aligned: bool,
        /// The mode every frame is encoded in ([`encode_mode`]).
        mode: u8,
    },
}

impl Encoder {
    fn new(leg: ChosenCodec) -> BridgeResult<Self> {
        Ok(match amr_kind(leg.codec) {
            None if leg.codec == NegotiatedCodec::L16 => Self::L16,
            None => Self::Pcmu,
            Some(kind) => {
                let encoder = match kind {
                    AmrKind::Nb => AmrEncoder::Nb(amr_safe::NbEncoder::new().map_err(|e| {
                        BridgeError::Ims(format!("AMR-NB encoder init failed: {e}"))
                    })?),
                    AmrKind::Wb => AmrEncoder::Wb(amr_safe::WbEncoder::new().map_err(|e| {
                        BridgeError::Ims(format!("AMR-WB encoder init failed: {e}"))
                    })?),
                };
                Self::Amr {
                    mode: encode_mode(encoder.preferred_mode(), leg.mode_set),
                    encoder,
                    kind,
                    octet_aligned: leg.octet_aligned,
                }
            }
        })
    }

    /// Frames AMR payloads this way from now on, as [`Decoder::set_octet_aligned`].
    fn set_octet_aligned(&mut self, framing: bool) {
        if let Self::Amr { octet_aligned, .. } = self {
            *octet_aligned = framing;
        }
    }

    /// Encodes in a mode `mode_set` allows from now on (a carrier re-INVITE
    /// can narrow it, `ims::carrier_leg`).
    fn set_mode_set(&mut self, mode_set: Option<u16>) {
        if let Self::Amr { encoder, mode, .. } = self {
            *mode = encode_mode(encoder.preferred_mode(), mode_set);
        }
    }

    /// The AMR mode frames are encoded in; `None` for PCMU and L16.
    fn mode(&self) -> Option<u8> {
        match self {
            Self::Amr { mode, .. } => Some(*mode),
            Self::Pcmu | Self::L16 => None,
        }
    }

    /// `pcm` is exactly one frame at this leg's rate.
    fn encode(&mut self, pcm: &[i16]) -> Option<Vec<u8>> {
        match self {
            Self::Pcmu => Some(pcm.iter().map(|&s| rtp::linear_to_ulaw(s)).collect()),
            Self::L16 => Some(pcm.iter().flat_map(|s| s.to_be_bytes()).collect()),
            Self::Amr {
                encoder,
                kind,
                octet_aligned,
                mode,
            } => {
                let frame = encoder.encode(pcm, *mode)?;
                amr_rtp::frame_to_payload(&frame, *kind, *octet_aligned)
            }
        }
    }
}

/// Generated RTP identity for uplink audio, non-AMR audio and DTMF.
/// Carrier AMR downlink retains its source identity through transcoding.
struct RtpSender {
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    payload_type: u8,
}

impl RtpSender {
    fn new(payload_type: u8) -> Self {
        Self {
            seq: rand::random(),
            timestamp: rand::random(),
            ssrc: rand::random(),
            payload_type,
        }
    }

    /// Emit one packet, advancing the timestamp by the number of samples it
    /// represents *at that packet's own clock rate* (8kHz for PCMU and
    /// AMR-NB, 16kHz for AMR-WB and L16) — the two directions can therefore
    /// step by different amounts.
    fn send(&mut self, socket: &UdpSocket, payload: &[u8], samples: u32) -> io::Result<()> {
        self.send_marked(socket, payload, samples, false)
    }

    /// [`Self::send`] with the RTP marker bit set when `marker` is true:
    /// RFC 4733 §2.2.2 marks the first packet of a new event with it, and
    /// a far end that keys event starts on it may otherwise merge or miss
    /// digits.
    fn send_marked(
        &mut self,
        socket: &UdpSocket,
        payload: &[u8],
        samples: u32,
        marker: bool,
    ) -> io::Result<()> {
        let mut pkt = rtp::build_packet(
            self.seq,
            self.timestamp,
            self.ssrc,
            self.payload_type,
            payload,
        );
        if marker {
            pkt[1] |= 0x80;
        }
        self.seq = self.seq.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(samples);
        socket.send(&pkt).map(|_| ())
    }

    /// Account for `samples` of media time this side did not send (the
    /// carrier leg is on hold): the timestamp still follows the sampling
    /// clock (RFC 3550 §5.1), but no sequence number is used, so the far end
    /// sees a pause rather than lost packets when sending resumes.
    fn skip(&mut self, samples: u32) {
        self.timestamp = self.timestamp.wrapping_add(samples);
    }
}

/// Translate source media time into the destination's RTP clock. Extending
/// timestamp deltas before scaling keeps a 16kHz -> 8kHz stream continuous
/// across source timestamp rollover. Equal-rate timestamps are unchanged.
struct SourceClock {
    source_rate: u32,
    destination_rate: u32,
    previous: Option<(u32, u32)>,
    extended_timestamp: i64,
}

impl SourceClock {
    fn new(source_rate: u32, destination_rate: u32) -> Self {
        Self {
            source_rate,
            destination_rate,
            previous: None,
            extended_timestamp: 0,
        }
    }

    fn timestamp(&mut self, ssrc: u32, timestamp: u32) -> u32 {
        self.extended_timestamp = match self.previous {
            Some((previous_ssrc, previous_ts)) if previous_ssrc == ssrc => {
                self.extended_timestamp + timestamp.wrapping_sub(previous_ts) as i32 as i64
            }
            _ => i64::from(timestamp),
        };
        self.previous = Some((ssrc, timestamp));
        (self.extended_timestamp * i64::from(self.destination_rate))
            .div_euclid(i64::from(self.source_rate)) as u32
    }
}

/// Bridge the carrier leg (`ims`) to Agent B's veth leg (`veth`), transcoding
/// in both directions until `stop` is set.
///
/// Both `carrier` and `veth_codec` must be the codecs the respective SDP
/// answers actually selected — their payload types and framing are read from
/// the offers, never assumed. Sending RTP marked with a payload type or framed
/// in a way the far end never agreed to gets the media discarded and the call
/// torn down.
///
/// Returns the carrier leg's handle, through which a carrier re-INVITE
/// relabels that leg (any payload type, framing or `telephone-event` payload
/// type for the same codec) or holds it, while the relay runs.
#[allow(clippy::too_many_arguments)]
pub fn spawn_transcoding_relay(
    ims: UdpSocket,
    veth: UdpSocket,
    carrier: ChosenCodec,
    veth_codec: ChosenCodec,
    stop: Arc<AtomicBool>,
    meter: &super::media_stats::MediaMeter,
    rtcp: Option<super::rtcp::CarrierRtcpBundle>,
    rtp_reorder_wait: Duration,
) -> BridgeResult<Arc<CarrierLeg>> {
    if carrier.codec == NegotiatedCodec::Pcmu && veth_codec.codec == NegotiatedCodec::Pcmu {
        return Err(BridgeError::Ims(
            "both legs are PCMU; use the passthrough relay".into(),
        ));
    }

    // Build every codec up front, so a missing library fails the call before
    // it is answered rather than leaving a live call with one silent
    // direction.
    let carrier_decoder = Decoder::new(carrier)?;
    let carrier_encoder = Encoder::new(carrier)?;
    let veth_decoder = Decoder::new(veth_codec)?;
    let veth_encoder = Encoder::new(veth_codec)?;

    let (carrier_rate, veth_rate) = (carrier.codec.sample_rate(), veth_codec.codec.sample_rate());
    let to_veth = Resampler::between(carrier_rate, veth_rate)?;
    let to_carrier = Resampler::between(veth_rate, carrier_rate)?;

    for socket in [&ims, &veth] {
        socket
            .set_read_timeout(Some(RELAY_POLL_INTERVAL))
            .map_err(|e| BridgeError::Ims(format!("relay set_read_timeout failed: {e}")))?;
    }

    let ims_tx = ims
        .try_clone()
        .map_err(|e| BridgeError::Ims(format!("IMS RTP socket clone failed: {e}")))?;
    let veth_tx = veth
        .try_clone()
        .map_err(|e| BridgeError::Ims(format!("veth RTP socket clone failed: {e}")))?;

    tracing::info!(
        carrier_codec = ?carrier.codec,
        carrier_payload_type = carrier.payload_type,
        carrier_octet_aligned = carrier.octet_aligned,
        carrier_mode_set = ?carrier.mode_set,
        carrier_encode_mode = ?amr_kind(carrier.codec)
            .map(|kind| encode_mode(preferred_mode(kind), carrier.mode_set)),
        veth_codec = ?veth_codec.codec,
        veth_payload_type = veth_codec.payload_type,
        resampling = carrier_rate != veth_rate,
        rtp_reorder_wait_ms = rtp_reorder_wait.as_millis(),
        "starting transcoding relay"
    );

    // Each direction counts what it receives from its source (FR-017): the
    // carrier→veth thread counts downlink from the carrier, the veth→carrier
    // thread counts uplink from the telephone leg.
    let carrier_rx = meter.carrier_rx_counter();
    let pbx_rx = meter.pbx_rx_counter();
    // Which role each direction plays for RTCP (specs/046-rtcp-reporting):
    // carrier→veth *receives* from the carrier, veth→carrier *sends*
    // toward it. `None` on a call outside RTCP's scope (FR-023) or one
    // that landed on tier 3 (no RTCP endpoint obtained).
    let receiver_role = rtcp.as_ref().map(|b| b.receiver_role());
    let sender_role = rtcp.as_ref().map(|b| b.sender_role());
    let carrier_leg = CarrierLeg::new(&carrier, Relabel::Any);
    let from_carrier = CarrierEnd::Source(carrier_leg.clone());
    let to_carrier_end = CarrierEnd::Destination(carrier_leg.clone());
    let stop_a = stop.clone();
    std::thread::spawn(move || {
        relay_direction(
            ims,
            veth_tx,
            carrier_decoder,
            veth_encoder,
            to_veth,
            carrier,
            veth_codec,
            "carrier->veth",
            stop_a,
            carrier_rx,
            receiver_role,
            amr_kind(carrier.codec).map(|_| rtp_reorder_wait),
            from_carrier,
        )
    });
    std::thread::spawn(move || {
        relay_direction(
            veth,
            ims_tx,
            veth_decoder,
            carrier_encoder,
            to_carrier,
            veth_codec,
            carrier,
            "veth->carrier",
            stop,
            pbx_rx,
            sender_role,
            None,
            to_carrier_end,
        )
    });
    Ok(carrier_leg)
}

/// How far apart (in the *destination* leg's own event clock) two separate
/// DTMF events' re-originated timestamps are placed. Real keypresses are spaced
/// well beyond this, and the exact value doesn't matter — it only has to be
/// nonzero so consecutive digits don't share a timestamp — so a fixed
/// quarter-second is simpler than deriving one from RFC 4733's duration
/// field.
const DTMF_EVENT_TIMESTAMP_GAP_DIVISOR: u32 = 4;

/// One direction: decode `src`'s audio payloads to PCM, resample to the far
/// leg's rate, and re-encode into `dst_codec` frames. Carrier AMR downlink
/// reorders packets before decoding and emits one packet per source frame,
/// retaining sequence number, SSRC, marker and media time (scaled only if
/// the RTP clock rates differ). Other paths accumulate PCM into whole frames.
///
/// Not every packet on this socket is audio for `decoder`, though: an RFC
/// 4733 `telephone-event` packet carries a DTMF digit, not audio, and a
/// comfort-noise or otherwise-unrecognised payload type is neither. Feeding
/// either to the audio decoder used to be exactly what happened — every DTMF
/// digit on a transcoded call came out as an audible artefact and never
/// reached the far leg at all (specs/041 conformance review, RTP-02). This
/// now switches on `pkt.payload_type` first: `src_codec.payload_type` goes to
/// the decoder as before; `src_codec.dtmf_payload_type` is forwarded to
/// whatever event payload type `dst_codec` negotiated (the two legs need not
/// agree on the number), its duration rescaled when the two legs' events
/// count in different clocks; anything else is dropped.
///
/// `carrier` says which end is the carrier leg. Its labels are read for every
/// packet, so a carrier re-INVITE that moves the running codec to another
/// payload type, framing or `telephone-event` payload type or clock rate
/// takes effect at once (`ims::carrier_leg`). Toward the carrier, nothing is
/// sent while the leg is held. From the carrier, the audio payload type it
/// used before the latest relabel is still read, in its own framing, in case
/// the carrier keeps sending it for a while, but only while the carrier's
/// latest offer has not given that number another meaning: the agent decides
/// that when it accepts the offer ([`CarrierLegState::previous_audio`]),
/// because T2 does reuse it, against RFC 3264 §8.3.2.
///
/// [`CarrierLegState::previous_audio`]: crate::ims::carrier_leg::CarrierLegState::previous_audio
#[allow(clippy::too_many_arguments)]
fn relay_direction(
    src: UdpSocket,
    dst: UdpSocket,
    mut decoder: Decoder,
    mut encoder: Encoder,
    mut resampler: Resampler,
    mut src_codec: ChosenCodec,
    mut dst_codec: ChosenCodec,
    direction: &'static str,
    stop: Arc<AtomicBool>,
    counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
    rtcp: Option<super::rtcp::RelayRtcpRole>,
    source_timing: Option<Duration>,
    carrier: CarrierEnd,
) {
    let frame_samples = dst_codec.codec.frame_samples();
    // Only meaningful when `rtcp` is `Receiver`.
    let media_start = std::time::Instant::now();
    let clock_rate = src_codec.codec.sample_rate();
    let mut sender = RtpSender::new(dst_codec.payload_type);
    // A DTMF event gets its own RtpSender (independent seq/timestamp run) —
    // see the loop body for why its timestamp cannot share the audio
    // sender's clock. `None` when this leg's own answer never negotiated
    // `telephone-event`, in which case there is nowhere to put an event even
    // if the far leg sends one.
    let mut dtmf_sender = dst_codec.dtmf_payload_type.map(RtpSender::new);
    // The clocks each leg's events count their duration in (RFC 4733 §2.3).
    // They differ whenever one leg's `telephone-event` is at another rate
    // than the other's — a 16 kHz veth leg facing an 8 kHz carrier, or an
    // answer that fell back to the other rate — and a duration forwarded
    // unscaled then halves or doubles the keypress.
    let event_clock = |codec: &ChosenCodec| {
        codec
            .dtmf_clock_rate
            .unwrap_or_else(|| codec.codec.sample_rate())
    };
    let (mut src_event_clock, mut dst_event_clock) =
        (event_clock(&src_codec), event_clock(&dst_codec));
    // The *source's* RTP timestamp of the DTMF event currently in progress,
    // so repeated packets for the same keypress (which RFC 4733 sends with a
    // fixed timestamp) reuse our own re-originated timestamp too, and only a
    // genuinely new source timestamp — a new keypress — advances it.
    let mut dtmf_event_source_ts: Option<u32> = None;
    let mut pending: Vec<i16> = Vec::new();
    let mut buf = [0u8; RECV_BUF];
    // Observability only (specs/044 RTP-04): an SSRC change is a legitimate
    // RFC 3550 signal (a source restart), not itself an error — logged so
    // it's visible after the fact, never a reason to drop a packet.
    // Rate-limited by `SsrcTracker` so a peer alternating SSRC every packet
    // can't turn this into a log line per packet (PR review, 2026-08-27).
    let mut ssrc_tracker = rtp::SsrcTracker::new();
    let mut reorder = source_timing.map(super::rtp_reorder::RtpReorderBuffer::new);
    let mut source_clock = SourceClock::new(clock_rate, dst_codec.codec.sample_rate());
    let mut read_timeout = RELAY_POLL_INTERVAL;
    let mut applied_labels = match &carrier {
        CarrierEnd::Source(_) => CarrierLabels::of(&src_codec),
        CarrierEnd::Destination(_) => CarrierLabels::of(&dst_codec),
    };
    let mut leg = carrier.state();
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let mut ready = reorder
            .as_mut()
            .map(|buffer| buffer.flush_expired(now))
            .unwrap_or_default();
        if ready.is_empty() {
            // A missing packet must expire even when the source stops sending.
            // Bound the socket wait by that gap's deadline, not the hangup poll.
            let timeout = reorder
                .as_ref()
                .and_then(|buffer| buffer.deadline())
                .map(|deadline| deadline.saturating_duration_since(now))
                .unwrap_or(RELAY_POLL_INTERVAL)
                .min(RELAY_POLL_INTERVAL)
                .max(Duration::from_micros(1));
            if timeout != read_timeout {
                if let Err(e) = src.set_read_timeout(Some(timeout)) {
                    tracing::warn!(error = %e, direction, "transcoding relay: set_read_timeout failed");
                    return;
                }
                read_timeout = timeout;
            }
            let Some(n) = recv(&src, &mut buf, direction) else {
                continue;
            };
            // Read after the wait, so that a change made while it blocked
            // already applies to this packet.
            leg = carrier.state();
            if leg.labels != applied_labels {
                let labels = leg.labels;
                match &carrier {
                    CarrierEnd::Source(_) => {
                        src_codec.payload_type = labels.payload_type;
                        src_codec.octet_aligned = labels.octet_aligned;
                        src_codec.dtmf_payload_type = labels.dtmf_payload_type;
                        src_codec.dtmf_clock_rate = labels.dtmf_clock_rate;
                        src_codec.mode_set = labels.mode_set;
                        src_event_clock = event_clock(&src_codec);
                    }
                    CarrierEnd::Destination(_) => {
                        dst_codec.payload_type = labels.payload_type;
                        dst_codec.octet_aligned = labels.octet_aligned;
                        dst_codec.dtmf_payload_type = labels.dtmf_payload_type;
                        dst_codec.dtmf_clock_rate = labels.dtmf_clock_rate;
                        dst_event_clock = event_clock(&dst_codec);
                        dst_codec.mode_set = labels.mode_set;
                        sender.payload_type = labels.payload_type;
                        encoder.set_octet_aligned(labels.octet_aligned);
                        encoder.set_mode_set(labels.mode_set);
                        dtmf_sender = match (dtmf_sender.take(), labels.dtmf_payload_type) {
                            (Some(mut events), Some(payload_type)) => {
                                events.payload_type = payload_type;
                                Some(events)
                            }
                            (None, Some(payload_type)) => Some(RtpSender::new(payload_type)),
                            (_, None) => None,
                        };
                    }
                }
                tracing::info!(
                    direction,
                    payload_type = labels.payload_type,
                    octet_aligned = labels.octet_aligned,
                    dtmf_payload_type = ?labels.dtmf_payload_type,
                    dtmf_clock_rate = ?labels.dtmf_clock_rate,
                    mode_set = ?labels.mode_set,
                    encode_mode = ?encoder.mode(),
                    "transcoding relay: the carrier leg's payload types changed"
                );
                applied_labels = labels;
            }
            let Some(pkt) = rtp::parse_packet(&buf[..n]) else {
                continue;
            };

            // specs/046-rtcp-reporting: every received packet counts toward
            // sequence continuity and jitter regardless of payload type — a
            // DTMF event legitimately shares the audio stream's sequence-number
            // space (RFC 4733), so excluding it here would read as a spurious
            // gap on every keypress.
            if let Some(super::rtcp::RelayRtcpRole::Receiver { tracker }) = &rtcp {
                if let Ok(mut t) = tracker.lock() {
                    t.on_packet(
                        pkt.ssrc,
                        pkt.seq,
                        pkt.timestamp,
                        media_start.elapsed(),
                        clock_rate,
                    );
                }
            }

            if let Some((previous, new)) = ssrc_tracker.note_and_should_log(pkt.ssrc) {
                tracing::info!(
                    direction,
                    previous_ssrc = previous,
                    new_ssrc = new,
                    "RTP source SSRC changed mid-call"
                );
            }

            // Only audio can establish or replace the reordered source.
            // DTMF and unknown payloads fill its sequence gaps only when they
            // share its SSRC. An independent event source must never retire
            // audio or discard its pending packets or restart probation.
            let previous_audio = carrier.previous_audio(&leg);
            let in_audio_sequence = reorder.as_ref().is_none_or(|buffer| {
                pkt.payload_type == src_codec.payload_type
                    || previous_audio.is_some_and(|(previous, _)| previous == pkt.payload_type)
                    || buffer.source_ssrc() == Some(pkt.ssrc)
            });
            let arrived_at = Instant::now();
            ready = match &mut reorder {
                Some(buffer) if in_audio_sequence => buffer.push(buf[..n].to_vec(), arrived_at),
                Some(buffer) => {
                    // Independent events still forward immediately, while an
                    // audio gap must expire even if only DTMF keeps arriving.
                    let mut ready = buffer.flush_expired(arrived_at);
                    ready.push(buf[..n].to_vec());
                    ready
                }
                None => vec![buf[..n].to_vec()],
            };
        }

        let may_send = carrier.may_send(&leg);
        let may_send_dtmf = carrier.may_send_dtmf(&leg);
        for packet in ready {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Some(pkt) = rtp::parse_packet(&packet) else {
                continue;
            };
            // Count the packet only once it parses as RTP and the reorder
            // buffer lets it through: a malformed datagram, or a packet from a
            // source the buffer no longer follows, is not audio that flowed,
            // and counting it would mask a one-way call. A carrier that went
            // back to a retired SSRC after a hold was once reported both-ways
            // while every packet it sent was dropped (2026-11-21).
            super::media_stats::bump(&counter);

            if Some(pkt.payload_type) == src_codec.dtmf_payload_type {
                if !may_send_dtmf {
                    // Held: this side agreed not to send toward the carrier,
                    // or the phone holds the call (specs/166 FR-008).
                    continue;
                }
                let new_keypress = dtmf_event_source_ts != Some(pkt.timestamp);
                dtmf_event_source_ts = Some(pkt.timestamp);
                let Some(dtmf_sender) = dtmf_sender.as_mut() else {
                    // Nothing this leg's own SDP negotiated to forward it on.
                    // Said once per keypress: dropped silently, a lost digit
                    // looked exactly like one never pressed.
                    if new_keypress {
                        tracing::warn!(
                            direction,
                            event = pkt.payload.first().copied(),
                            "dropping a DTMF keypress: the destination leg negotiated no telephone-event"
                        );
                    }
                    continue;
                };
                if new_keypress {
                    // A new keypress: give it a fresh timestamp on our own
                    // independent DTMF stream, clearly advanced from whatever the
                    // previous event used.
                    dtmf_sender.timestamp = dtmf_sender
                        .timestamp
                        .wrapping_add(dst_event_clock / DTMF_EVENT_TIMESTAMP_GAP_DIVISOR);
                    // Once per keypress, not per retransmitted packet — a DTMF
                    // digit that never reached the far leg used to be silently
                    // indistinguishable from one that was never pressed at all
                    // (specs/041 conformance review, RTP-02).
                    tracing::info!(
                        direction,
                        event = pkt.payload.first().copied(),
                        src_event_clock,
                        dst_event_clock,
                        "forwarding a DTMF keypress"
                    );
                }
                let mut event = pkt.payload.to_vec();
                rtp::rescale_event_duration(&mut event, src_event_clock, dst_event_clock);
                // 0 samples: repeated packets for one event share a timestamp: it
                // is only bumped, above, when a new event starts. The first
                // packet of a new event carries the marker bit (RFC 4733
                // §2.2.2); its repeats and end packets do not.
                if let Err(e) = dtmf_sender.send_marked(&dst, &event, 0, new_keypress) {
                    tracing::warn!(error = %e, direction, "transcoding relay: DTMF forward failed");
                    return;
                }
                continue;
            }
            let framing = if pkt.payload_type == src_codec.payload_type {
                src_codec.octet_aligned
            } else if let Some((_, framing)) = carrier
                .previous_audio(&leg)
                .filter(|(previous, _)| *previous == pkt.payload_type)
            {
                framing
            } else {
                // Comfort noise, or a payload type neither leg's answer named —
                // not audio this decoder was built for.
                continue;
            };
            decoder.set_octet_aligned(framing);
            let Some(pcm) = decoder.decode(pkt.payload) else {
                continue;
            };
            let pcm = resampler.process(pcm);
            if source_timing.is_some() {
                // Only ever the carrier's downlink, which no hold stops.
                if !may_send {
                    continue;
                }
                // AMR payload parsing produces exactly one 20ms frame. Both L16
                // and PCMU can encode the whole resampled frame without changing
                // packet boundaries or hiding gaps from Agent B's jitter buffer.
                let Some(payload) = encoder.encode(&pcm) else {
                    continue;
                };
                let mut output = rtp::build_packet(
                    pkt.seq,
                    source_clock.timestamp(pkt.ssrc, pkt.timestamp),
                    pkt.ssrc,
                    dst_codec.payload_type,
                    &payload,
                );
                output[1] |= packet[1] & 0x80;
                if let Err(e) = dst.send(&output) {
                    tracing::warn!(error = %e, direction, "transcoding relay: send failed");
                    return;
                }
                continue;
            }
            pending.extend_from_slice(&pcm);

            while pending.len() >= frame_samples {
                let frame: Vec<i16> = pending.drain(..frame_samples).collect();
                if !may_send {
                    sender.skip(frame_samples as u32);
                    continue;
                }
                let Some(payload) = encoder.encode(&frame) else {
                    continue;
                };
                // Captured before `send()` advances them — this is the identity
                // and RTP timestamp actually going out on this packet
                // (specs/046-rtcp-reporting FR-002b: the transcoding path
                // reports under its own minted SSRC).
                let (send_ssrc, send_ts) = (sender.ssrc, sender.timestamp);
                let payload_len = payload.len();
                if let Err(e) = sender.send(&dst, &payload, frame_samples as u32) {
                    tracing::warn!(error = %e, direction, "transcoding relay: send failed");
                    return;
                }
                if let Some(super::rtcp::RelayRtcpRole::Sender(acc)) = &rtcp {
                    acc.record_sent(send_ssrc, payload_len as u64, send_ts);
                }
            }
        }
    }
}

/// One `recv`, treating a poll timeout as "nothing yet" (the relay is
/// expected to idle whenever the far end is silent) and any real error as
/// terminal for this direction.
fn recv(socket: &UdpSocket, buf: &mut [u8], what: &str) -> Option<usize> {
    match socket.recv(buf) {
        Ok(n) => Some(n),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, direction = %what, "transcoding relay: recv failed");
            None
        }
    }
}

#[cfg(test)]
#[path = "transcode_tests.rs"]
mod relay_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_clock_preserves_equal_rate_timestamps_and_rollover() {
        let mut clock = SourceClock::new(16000, 16000);
        for timestamp in [u32::MAX - 319, 0, 320, 1280] {
            assert_eq!(clock.timestamp(42, timestamp), timestamp);
        }
    }

    #[test]
    fn source_clock_scales_gaps_and_rollover_without_resetting() {
        let mut clock = SourceClock::new(16000, 8000);
        assert_eq!(clock.timestamp(42, u32::MAX - 319), 0x7fff_ff60);
        assert_eq!(clock.timestamp(42, 0), 0x8000_0000);
        assert_eq!(clock.timestamp(42, 960), 0x8000_01e0);
        // A new SSRC establishes a separate source clock.
        assert_eq!(clock.timestamp(43, 5000), 2500);
    }

    #[test]
    fn source_clock_scaling_keeps_fractional_ticks_and_late_timestamps() {
        let mut clock = SourceClock::new(16000, 8000);
        for timestamp in [101, 102, 103, 104, 103] {
            assert_eq!(clock.timestamp(42, timestamp), timestamp / 2);
        }
    }

    fn codec(codec: NegotiatedCodec, payload_type: u8) -> ChosenCodec {
        codec_with_dtmf(codec, payload_type, None)
    }

    /// A leg whose `telephone-event`, if any, is at its audio codec's rate.
    fn codec_with_dtmf(
        codec: NegotiatedCodec,
        payload_type: u8,
        dtmf_payload_type: Option<u8>,
    ) -> ChosenCodec {
        ChosenCodec {
            codec,
            payload_type,
            octet_aligned: true,
            dtmf_payload_type,
            dtmf_clock_rate: dtmf_payload_type.map(|_| codec.sample_rate()),
            mode_set: None,
        }
    }

    #[test]
    fn the_encode_mode_keeps_to_the_mode_set() {
        // No set, or one including the preferred mode: the preferred mode.
        assert_eq!(encode_mode(WB_PREFERRED_MODE, None), 2);
        assert_eq!(encode_mode(WB_PREFERRED_MODE, Some(0b1_1111_1111)), 2);
        assert_eq!(encode_mode(WB_PREFERRED_MODE, Some(0b100)), 2);
        // Otherwise the highest below it, then the lowest above it.
        assert_eq!(encode_mode(WB_PREFERRED_MODE, Some(0b011)), 1);
        assert_eq!(encode_mode(WB_PREFERRED_MODE, Some(0b001)), 0);
        assert_eq!(encode_mode(WB_PREFERRED_MODE, Some(0b1_1000_0000)), 7);
        assert_eq!(encode_mode(WB_PREFERRED_MODE, Some(1 << 8)), 8);
        // AMR prefers its top mode, so any set gives its highest mode.
        assert_eq!(encode_mode(NB_PREFERRED_MODE, Some(0b1001_0101)), 7);
        assert_eq!(encode_mode(NB_PREFERRED_MODE, Some(0b0001_0101)), 4);
        // An empty set (never produced by `sdp::amr_mode_set`) restricts nothing.
        assert_eq!(encode_mode(WB_PREFERRED_MODE, Some(0)), 2);
    }

    #[test]
    fn downsampler_halves_the_sample_count() {
        let mut d = Downsampler::default();
        assert_eq!(d.process(&[100; 320]).len(), 160);
    }

    #[test]
    fn upsampler_doubles_the_sample_count() {
        let mut u = Upsampler::default();
        assert_eq!(u.process(&[100; 160]).len(), 320);
    }

    /// A constant (DC) signal must survive both stages unchanged — any gain
    /// error or off-by-one in the filter windows shows up here immediately.
    #[test]
    fn resampling_a_constant_signal_preserves_its_level() {
        // `prev` is primed so the very first window isn't straddling the
        // initial zero, which legitimately ramps.
        let mut down = Downsampler { prev: 1000 };
        let halved = down.process(&[1000i16; 320]);
        assert!(halved.iter().all(|&s| s == 1000), "downsampled DC drifted");

        let mut up = Upsampler { prev: 1000 };
        let doubled = up.process(&[1000i16; 160]);
        assert!(doubled.iter().all(|&s| s == 1000), "upsampled DC drifted");
    }

    /// Two legs at the same rate must not be resampled at all — a stray
    /// resample would halve or double the pitch. This is the AMR-WB-to-L16
    /// path, the whole reason L16 exists on the veth link.
    #[test]
    fn equal_rates_resample_by_passing_through_untouched() {
        let mut r = Resampler::between(16000, 16000).unwrap();
        let pcm: Vec<i16> = (0..320).map(|i| i as i16 * 100).collect();
        assert_eq!(r.process(pcm.clone()), pcm);
    }

    /// Round-tripping through µ-law is lossy, but must stay close enough that
    /// speech survives — µ-law's worst-case relative error is ~8%.
    #[test]
    fn ulaw_round_trip_stays_within_companding_error() {
        for sample in [-20000i16, -8000, -1000, -100, 0, 100, 1000, 8000, 20000] {
            let back = rtp::ulaw_to_linear(rtp::linear_to_ulaw(sample));
            let tolerance = (sample.abs() / 10).max(64);
            assert!(
                (back as i32 - sample as i32).abs() <= tolerance as i32,
                "µ-law round trip of {sample} gave {back}, beyond tolerance {tolerance}"
            );
        }
    }

    /// L16 is uncompressed, so unlike µ-law its round trip must be *exact* —
    /// that losslessness is the reason it's worth 256 kbit/s on the veth.
    #[test]
    fn l16_round_trip_is_lossless_and_big_endian() {
        let pcm: Vec<i16> = vec![-32768, -1000, -1, 0, 1, 1000, 32767];
        let mut encoder = Encoder::new(codec(NegotiatedCodec::L16, 96)).unwrap();
        let payload = encoder.encode(&pcm).unwrap();
        assert_eq!(payload.len(), pcm.len() * 2);
        assert_eq!(&payload[..2], &(-32768i16).to_be_bytes());

        let mut decoder = Decoder::new(codec(NegotiatedCodec::L16, 96)).unwrap();
        assert_eq!(decoder.decode(&payload).unwrap(), pcm);
    }

    /// A live relay, driven over real sockets: 8 kHz µ-law in on the carrier
    /// side must come out the veth side as 16 kHz L16 — right payload type,
    /// one whole 20 ms frame, and a timestamp ticking at the *output* leg's
    /// clock. This is the wiring (decode → resample → re-encode → re-originate
    /// RTP) that a wideband call depends on; only the codec at the carrier end
    /// differs, and that one needs a linked AMR library to exercise.
    #[test]
    fn a_live_relay_converts_8k_pcmu_into_20ms_16k_l16_frames() {
        // Two connected socket pairs: one standing in for the carrier, one for
        // Agent B at the far end of the veth.
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        agent_b
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        spawn_transcoding_relay(
            ims,
            veth,
            codec(NegotiatedCodec::Pcmu, 0),
            codec(NegotiatedCodec::L16, 96),
            stop.clone(),
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .unwrap();

        // One 20 ms PCMU packet: 160 samples at 8 kHz.
        let payload: Vec<u8> = (0..160).map(|i| rtp::linear_to_ulaw(i * 100)).collect();
        carrier
            .send(&rtp::build_packet(1, 0, 0xdead_beef, 0, &payload))
            .unwrap();

        let mut buf = [0u8; RECV_BUF];
        let n = agent_b
            .recv(&mut buf)
            .expect("relay should emit an L16 packet");
        let (first_seq, first_ts) = {
            let pkt = rtp::parse_packet(&buf[..n]).expect("output should parse as RTP");
            assert_eq!(
                pkt.payload_type, 96,
                "must be marked with the L16 type Agent B offered"
            );
            assert_eq!(
                pkt.payload.len(),
                320 * 2,
                "160 samples at 8 kHz upsample to one 320-sample 16 kHz frame, 2 bytes each"
            );
            (pkt.seq, pkt.timestamp)
        };

        // A second packet must advance the timestamp by a 16 kHz frame, not an
        // 8 kHz one — getting this wrong plays the audio at half speed.
        carrier
            .send(&rtp::build_packet(2, 160, 0xdead_beef, 0, &payload))
            .unwrap();
        let n = agent_b.recv(&mut buf).unwrap();
        let next = rtp::parse_packet(&buf[..n]).unwrap();
        assert_eq!(next.timestamp.wrapping_sub(first_ts), 320);
        assert_eq!(next.seq.wrapping_sub(first_seq), 1);

        stop.store(true, Ordering::Relaxed);
    }

    /// specs/044 RTP-04: a source SSRC change mid-call is a legitimate RFC
    /// 3550 signal (a source restart), not a reason to drop anything — a
    /// packet on a new SSRC must still reach the far leg exactly like any
    /// other.
    #[test]
    fn a_source_ssrc_change_does_not_stop_packets_from_being_relayed() {
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        agent_b
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        spawn_transcoding_relay(
            ims,
            veth,
            codec(NegotiatedCodec::Pcmu, 0),
            codec(NegotiatedCodec::L16, 96),
            stop.clone(),
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .unwrap();

        let payload: Vec<u8> = (0..160).map(|i| rtp::linear_to_ulaw(i * 100)).collect();
        carrier
            .send(&rtp::build_packet(1, 0, 0x1111_1111, 0, &payload))
            .unwrap();
        let mut buf = [0u8; RECV_BUF];
        agent_b
            .recv(&mut buf)
            .expect("first SSRC's packet must be relayed");

        // A different SSRC — simulating a source restart.
        carrier
            .send(&rtp::build_packet(2, 160, 0x2222_2222, 0, &payload))
            .unwrap();
        let n = agent_b
            .recv(&mut buf)
            .expect("a packet on a new SSRC must still be relayed, not dropped");
        assert_eq!(rtp::parse_packet(&buf[..n]).unwrap().payload.len(), 320 * 2);

        stop.store(true, Ordering::Relaxed);
    }

    /// The same relay in the other direction: Agent B's 16 kHz L16 must reach
    /// the carrier as 8 kHz µ-law.
    #[test]
    fn a_live_relay_converts_16k_l16_back_into_8k_pcmu_frames() {
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        carrier
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        spawn_transcoding_relay(
            ims,
            veth,
            codec(NegotiatedCodec::Pcmu, 0),
            codec(NegotiatedCodec::L16, 96),
            stop.clone(),
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .unwrap();

        // One 20 ms L16 frame: 320 samples at 16 kHz, big-endian.
        let payload: Vec<u8> = (0..320i16).flat_map(|i| (i * 50).to_be_bytes()).collect();
        agent_b
            .send(&rtp::build_packet(1, 0, 0xfeed_face, 96, &payload))
            .unwrap();

        let mut buf = [0u8; RECV_BUF];
        let n = carrier
            .recv(&mut buf)
            .expect("relay should emit a PCMU packet");
        let pkt = rtp::parse_packet(&buf[..n]).unwrap();
        assert_eq!(pkt.payload_type, 0);
        assert_eq!(
            pkt.payload.len(),
            160,
            "320 samples at 16 kHz downsample to one 160-sample 8 kHz µ-law packet"
        );

        stop.store(true, Ordering::Relaxed);
    }

    /// Two sockets `connect`ed to each other, as both relay legs are in a real
    /// call.
    fn connected_pair() -> (UdpSocket, UdpSocket) {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        (a, b)
    }

    /// The relay re-originates RTP, so each packet must advance the sequence
    /// number by one and the timestamp by that packet's own sample count.
    #[test]
    fn rtp_sender_advances_sequence_and_timestamp_per_packet() {
        let mut sender = RtpSender::new(0);
        let (seq0, ts0) = (sender.seq, sender.timestamp);

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(peer.local_addr().unwrap()).unwrap();

        sender.send(&socket, &[0u8; 160], 160).unwrap();
        assert_eq!(sender.seq, seq0.wrapping_add(1));
        assert_eq!(sender.timestamp, ts0.wrapping_add(160));

        sender.send(&socket, &[0u8; 160], 160).unwrap();
        assert_eq!(sender.seq, seq0.wrapping_add(2));
        assert_eq!(sender.timestamp, ts0.wrapping_add(320));

        let mut buf = [0u8; 512];
        let n = peer.recv(&mut buf).unwrap();
        let pkt = rtp::parse_packet(&buf[..n]).expect("relayed packet should parse as RTP");
        assert_eq!(pkt.payload_type, 0);
        assert_eq!(pkt.payload.len(), 160);
    }

    /// Two PCMU legs need no transcoding at all — routing them here would be a
    /// bug in the caller (`agent::relay_rtp` forwards the bytes verbatim), so
    /// it must be rejected rather than silently burning CPU on a µ-law round
    /// trip that can only lose quality.
    #[test]
    fn two_pcmu_legs_are_rejected_by_the_transcoding_relay() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(spawn_transcoding_relay(
            a,
            b,
            codec(NegotiatedCodec::Pcmu, 0),
            codec(NegotiatedCodec::Pcmu, 0),
            Arc::new(AtomicBool::new(false)),
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .is_err());
    }

    /// A PCMU carrier leg bridged to an L16 veth leg is not a passthrough —
    /// it must be accepted and upsampled. (Agent A doesn't choose this pairing
    /// today, but nothing here may silently mangle it if it ever does.)
    #[test]
    fn a_pcmu_carrier_leg_with_an_l16_veth_leg_is_transcodable() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        let stop = Arc::new(AtomicBool::new(true)); // threads exit immediately
        spawn_transcoding_relay(
            a,
            b,
            codec(NegotiatedCodec::Pcmu, 0),
            codec(NegotiatedCodec::L16, 96),
            stop,
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .expect("8k carrier to 16k veth must resample rather than be refused");
    }

    /// RFC 4733: a `telephone-event` packet must be forwarded, re-stamped
    /// onto the far leg's own negotiated event payload type, never handed to
    /// the audio decoder. Before this existed every DTMF digit on a
    /// transcoded call was decoded as if it were AMR/PCMU audio and never
    /// reached the far leg at all (specs/041 conformance review, RTP-02).
    #[test]
    fn dtmf_events_are_forwarded_to_the_far_legs_own_event_payload_type() {
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        agent_b
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        spawn_transcoding_relay(
            ims,
            veth,
            codec_with_dtmf(NegotiatedCodec::Pcmu, 0, Some(100)),
            codec_with_dtmf(NegotiatedCodec::L16, 96, Some(101)),
            stop.clone(),
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .unwrap();

        // RFC 4733 §2.3: event=1 ('1'), E=0, volume=10, duration=160.
        let digit_1 = [1u8, 10, 0, 160];
        carrier
            .send(&rtp::build_packet(1, 5000, 0xaaaa, 100, &digit_1))
            .unwrap();

        let mut buf = [0u8; RECV_BUF];
        let n = agent_b
            .recv(&mut buf)
            .expect("the DTMF event must be forwarded, not silently dropped");
        let (first_pt, first_ts, first_payload) = {
            let pkt = rtp::parse_packet(&buf[..n]).unwrap();
            (pkt.payload_type, pkt.timestamp, pkt.payload.to_vec())
        };
        assert_eq!(
            first_pt, 101,
            "must carry the veth leg's own negotiated event PT, not the carrier's"
        );
        assert_eq!(
            first_payload,
            [1, 10, 1, 64],
            "the event is forwarded with its 8 kHz duration (160) re-counted \
             in the veth leg's 16 kHz event clock (320)"
        );
        assert_ne!(
            buf[1] & 0x80,
            0,
            "RFC 4733 §2.2.2: the first packet of a new event carries the marker bit"
        );

        // A retransmission of the same event (RFC 4733 §2.5.1.1: repeated
        // packets share one timestamp) must reuse the same output timestamp.
        let digit_1_repeat = [1u8, 10, 0, 240];
        carrier
            .send(&rtp::build_packet(2, 5000, 0xaaaa, 100, &digit_1_repeat))
            .unwrap();
        let n = agent_b.recv(&mut buf).unwrap();
        let repeat_ts = rtp::parse_packet(&buf[..n]).unwrap().timestamp;
        assert_eq!(
            repeat_ts, first_ts,
            "repeated packets for one keypress must keep a single output timestamp"
        );
        assert_eq!(
            buf[1] & 0x80,
            0,
            "a repeat of the same event must not be marked as a new one"
        );

        // A genuinely new keypress (a new source timestamp) must advance it.
        let digit_2 = [2u8, 10, 0, 160];
        carrier
            .send(&rtp::build_packet(3, 5320, 0xaaaa, 100, &digit_2))
            .unwrap();
        let n = agent_b.recv(&mut buf).unwrap();
        let second_ts = rtp::parse_packet(&buf[..n]).unwrap().timestamp;
        assert_ne!(
            second_ts, first_ts,
            "a new keypress must not reuse the previous one's timestamp"
        );
        assert_ne!(
            buf[1] & 0x80,
            0,
            "each new keypress starts with the marker bit"
        );

        stop.store(true, Ordering::Relaxed);
    }

    /// The reviewer's case: a wideband veth leg whose answer fell back to
    /// an 8 kHz event, facing a carrier whose event counts in 16 kHz. A
    /// 100 ms keypress (1600 at 16 kHz) must reach the veth leg as 800, and
    /// one between legs whose events share a clock must pass unchanged.
    #[test]
    fn a_keypress_keeps_its_length_whichever_event_clocks_the_legs_use() {
        for (carrier_clock, veth_clock, sent, expected) in
            [(16000, 8000, 1600u16, 800u16), (8000, 8000, 800, 800)]
        {
            let (ims, carrier) = connected_pair();
            let (veth, agent_b) = connected_pair();
            agent_b
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let carrier_codec = ChosenCodec {
                dtmf_clock_rate: Some(carrier_clock),
                ..codec_with_dtmf(NegotiatedCodec::Pcmu, 0, Some(100))
            };
            let veth_codec = ChosenCodec {
                dtmf_clock_rate: Some(veth_clock),
                ..codec_with_dtmf(NegotiatedCodec::L16, 96, Some(120))
            };
            let stop = Arc::new(AtomicBool::new(false));
            spawn_transcoding_relay(
                ims,
                veth,
                carrier_codec,
                veth_codec,
                stop.clone(),
                &crate::ims::media_stats::MediaMeter::new(),
                None,
                Duration::from_millis(40),
            )
            .unwrap();

            let [hi, lo] = sent.to_be_bytes();
            carrier
                .send(&rtp::build_packet(
                    1,
                    5000,
                    0xaaaa,
                    100,
                    &[5, 0x80 | 10, hi, lo],
                ))
                .unwrap();
            let mut buf = [0u8; RECV_BUF];
            let n = agent_b.recv(&mut buf).expect("the keypress is forwarded");
            let pkt = rtp::parse_packet(&buf[..n]).unwrap();
            assert_eq!(pkt.payload_type, 120);
            let [hi, lo] = expected.to_be_bytes();
            assert_eq!(
                pkt.payload,
                [5, 0x80 | 10, hi, lo],
                "{carrier_clock} Hz -> {veth_clock} Hz"
            );
            stop.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn auxiliary_sources_cannot_take_over_the_source_timed_audio_stream() {
        // Exercise the same source-timed receive path without requiring AMR
        // libraries in the default test suite. Real-AMR tests also check PCM
        // decoder state against an ordered reference stream.
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        ims.set_read_timeout(Some(RELAY_POLL_INTERVAL)).unwrap();
        agent_b
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let src_codec = codec_with_dtmf(NegotiatedCodec::Pcmu, 0, Some(100));
        let dst_codec = codec_with_dtmf(NegotiatedCodec::L16, 96, Some(101));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = std::thread::spawn(move || {
            relay_direction(
                ims,
                veth,
                Decoder::new(src_codec).unwrap(),
                Encoder::new(dst_codec).unwrap(),
                Resampler::between(8000, 16000).unwrap(),
                src_codec,
                dst_codec,
                "test source routing",
                worker_stop,
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
                None,
                Some(Duration::from_millis(500)),
                CarrierEnd::Source(CarrierLeg::new(&src_codec, Relabel::Any)),
            );
        });
        let receive = || {
            let mut buf = [0u8; RECV_BUF];
            let n = agent_b.recv(&mut buf).unwrap();
            let pkt = rtp::parse_packet(&buf[..n]).unwrap();
            (
                pkt.seq,
                pkt.timestamp,
                pkt.ssrc,
                pkt.payload_type,
                pkt.payload.to_vec(),
            )
        };
        let send = |seq, timestamp, ssrc, pt, payload: &[u8]| {
            carrier
                .send(&rtp::build_packet(seq, timestamp, ssrc, pt, payload))
                .unwrap();
        };
        let digit = [1u8, 10, 0, 160];
        // As forwarded: the 8 kHz duration re-counted in the 16 kHz veth
        // event clock.
        let forwarded_digit = vec![1u8, 10, 1, 64];
        let silence = [0xff; 160];

        // An independent event can arrive first, without owning audio's
        // sequence space. Unknown sources cannot claim that space either.
        send(7000, 5000, 99, 100, &digit);
        let first_event = receive();
        assert_eq!(
            (first_event.3, first_event.4),
            (101, forwarded_digit.clone())
        );
        send(8000, 6000, 77, 13, &[]);
        send(100, 1000, 42, 0, &silence);
        let audio = receive();
        assert_eq!((audio.0, audio.1, audio.2, audio.3), (100, 2000, 42, 96));
        assert_eq!(audio.4, vec![0; 640]);

        send(102, 1320, 42, 0, &silence);
        send(7001, 5000, 99, 100, &digit);
        let event = receive();
        assert_eq!((event.3, event.4), (101, forwarded_digit));
        assert_eq!(event.1, first_event.1);
        assert_eq!(event.0, first_event.0.wrapping_add(1));
        agent_b
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let error = agent_b.recv(&mut [0; RECV_BUF]).unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        agent_b
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();

        // Foreign unknown traffic also leaves the gap intact; an event in
        // audio's own SSRC fills it and releases the queued audio immediately.
        send(8001, 6160, 77, 13, &[]);
        send(101, 1000, 42, 100, &digit);
        assert_eq!(receive().3, 101);
        let audio = receive();
        assert_eq!((audio.0, audio.1, audio.2, audio.3), (102, 2640, 42, 96));
        assert_eq!(audio.4, vec![0; 640]);
        send(103, 1480, 42, 0, &silence);
        assert_eq!(receive().0, 103);

        // Seeing unknown payloads on 77 must not retire it as a future audio
        // source. Unknown payloads sharing its SSRC still fill sequence gaps.
        send(1, 2000, 77, 0, &silence);
        let audio = receive();
        assert_eq!((audio.0, audio.1, audio.2), (1, 4000, 77));
        send(3, 2320, 77, 0, &silence);
        send(2, 2160, 77, 13, &[]);
        let audio = receive();
        assert_eq!((audio.0, audio.1, audio.2), (3, 4640, 77));

        stop.store(true, Ordering::Relaxed);
        worker.join().unwrap();
    }

    /// The far party's stream comes back under its original SSRC after a
    /// hold stream replaced it, as on T2's resume (2026-11-21): it is relayed
    /// again, and only the packets the relay let through are counted toward
    /// the call's media verdict.
    #[test]
    fn the_far_party_returning_to_its_ssrc_after_a_hold_is_heard_and_counted() {
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        ims.set_read_timeout(Some(RELAY_POLL_INTERVAL)).unwrap();
        agent_b
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let src_codec = codec(NegotiatedCodec::Pcmu, 0);
        let dst_codec = codec(NegotiatedCodec::L16, 96);
        let stop = Arc::new(AtomicBool::new(false));
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker = {
            let (stop, counter) = (stop.clone(), counter.clone());
            std::thread::spawn(move || {
                relay_direction(
                    ims,
                    veth,
                    Decoder::new(src_codec).unwrap(),
                    Encoder::new(dst_codec).unwrap(),
                    Resampler::between(8000, 16000).unwrap(),
                    src_codec,
                    dst_codec,
                    "test returning source",
                    stop,
                    counter,
                    None,
                    Some(Duration::from_millis(40)),
                    CarrierEnd::Source(CarrierLeg::new(&src_codec, Relabel::Any)),
                );
            })
        };
        let silence = [0xff; 160];
        let send = |seq: u16, ssrc: u32| {
            carrier
                .send(&rtp::build_packet(
                    seq,
                    u32::from(seq) * 160,
                    ssrc,
                    0,
                    &silence,
                ))
                .unwrap();
        };
        let received = || {
            let mut buf = [0u8; RECV_BUF];
            let n = agent_b.recv(&mut buf).expect("a relayed packet");
            let pkt = rtp::parse_packet(&buf[..n]).unwrap();
            (pkt.seq, pkt.ssrc)
        };
        let far_party = 0x0A0A_0A0A;
        let hold = 0x0B0B_0B0B;

        send(1000, far_party);
        assert_eq!(received().0, 1000);
        send(50, hold);
        assert_eq!(received().0, 50);
        // The hold stream stops; the far party resumes in sequence.
        std::thread::sleep(Duration::from_millis(250));
        send(1100, far_party);
        send(1101, far_party);
        assert_eq!(
            received().0,
            1101,
            "the first returning packet only starts the run"
        );
        send(1102, far_party);
        assert_eq!(received().0, 1102);
        assert_eq!(
            counter.load(Ordering::Relaxed),
            4,
            "1100 was dropped, not counted"
        );

        stop.store(true, Ordering::Relaxed);
        worker.join().unwrap();
    }

    /// A leg whose own answer never negotiated `telephone-event` has nowhere
    /// to put an event even if the far leg sends one — it must be dropped,
    /// not fall through to the audio decoder either.
    #[test]
    fn dtmf_with_no_destination_event_payload_type_is_dropped_not_decoded() {
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        agent_b
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        spawn_transcoding_relay(
            ims,
            veth,
            codec_with_dtmf(NegotiatedCodec::Pcmu, 0, Some(100)),
            // The veth leg's own answer offered no telephone-event PT.
            codec(NegotiatedCodec::L16, 96),
            stop.clone(),
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .unwrap();

        let digit_1 = [1u8, 10, 0, 160];
        carrier
            .send(&rtp::build_packet(1, 5000, 0xaaaa, 100, &digit_1))
            .unwrap();

        let mut buf = [0u8; RECV_BUF];
        let err = agent_b.recv(&mut buf).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "nothing should have been forwarded: {err}"
        );

        stop.store(true, Ordering::Relaxed);
    }

    /// Comfort noise (or any payload type neither leg's answer named) is
    /// neither this decoder's audio PT nor the negotiated DTMF PT — it must
    /// be dropped rather than fed to the audio decoder as if it were speech.
    #[test]
    fn an_unrecognised_payload_type_is_dropped_not_decoded() {
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        agent_b
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        spawn_transcoding_relay(
            ims,
            veth,
            codec_with_dtmf(NegotiatedCodec::Pcmu, 0, Some(100)),
            codec_with_dtmf(NegotiatedCodec::L16, 96, Some(101)),
            stop.clone(),
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .unwrap();

        // Payload type 13 (a common comfort-noise convention) — not the
        // audio PT (0) or the DTMF PT (100) this leg negotiated.
        carrier
            .send(&rtp::build_packet(1, 0, 0xbeef, 13, &[0xFF]))
            .unwrap();

        let mut buf = [0u8; RECV_BUF];
        let err = agent_b.recv(&mut buf).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "nothing should have been forwarded: {err}"
        );

        stop.store(true, Ordering::Relaxed);
    }

    /// A PCMU carrier leg (DTMF at `dtmf`) relayed to an L16 veth leg (DTMF
    /// at 97), with the loopback peers and the carrier leg's handle. Needs no
    /// AMR library.
    fn pcmu_to_l16_relay(
        dtmf: Option<u8>,
    ) -> (UdpSocket, UdpSocket, Arc<CarrierLeg>, Arc<AtomicBool>) {
        let (ims, carrier) = connected_pair();
        let (veth, agent_b) = connected_pair();
        for peer in [&carrier, &agent_b] {
            peer.set_read_timeout(Some(Duration::from_millis(400)))
                .unwrap();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let leg = spawn_transcoding_relay(
            ims,
            veth,
            codec_with_dtmf(NegotiatedCodec::Pcmu, 0, dtmf),
            codec_with_dtmf(NegotiatedCodec::L16, 96, Some(97)),
            stop.clone(),
            &crate::ims::media_stats::MediaMeter::new(),
            None,
            Duration::from_millis(40),
        )
        .unwrap();
        (carrier, agent_b, leg, stop)
    }

    /// One 20 ms L16 frame from Agent B (320 samples at 16 kHz).
    fn l16_frame(seq: u16) -> Vec<u8> {
        rtp::build_packet(seq, u32::from(seq) * 320, 0xb0b0, 96, &[0u8; 640])
    }

    fn next_packet(socket: &UdpSocket) -> Option<(u16, u32, u8, Vec<u8>)> {
        let mut buf = [0u8; RECV_BUF];
        let n = socket.recv(&mut buf).ok()?;
        let pkt = rtp::parse_packet(&buf[..n]).unwrap();
        Some((
            pkt.seq,
            pkt.timestamp,
            pkt.payload_type,
            pkt.payload.to_vec(),
        ))
    }

    /// A carrier hold: while this side's answer is `recvonly` or `inactive`
    /// nothing goes toward the carrier, neither audio nor digits, while the
    /// carrier is still heard. On resume the timestamp has followed the
    /// sampling clock through the pause (RFC 3550 §5.1) and the sequence
    /// number has not: a pause, not lost packets.
    #[test]
    fn a_held_carrier_leg_gets_nothing_and_resumes_after_the_pause() {
        let (carrier, agent_b, leg, stop) = pcmu_to_l16_relay(Some(101));
        agent_b.send(&l16_frame(1)).unwrap();
        let (seq, ts, pt, _) = next_packet(&carrier).expect("sending before the hold");
        assert_eq!(pt, 0);

        assert!(leg.set(crate::ims::carrier_leg::CarrierLegState {
            sending: false,
            ..leg.state()
        }));
        for n in 2..=6 {
            agent_b.send(&l16_frame(n)).unwrap();
        }
        agent_b
            .send(&rtp::build_packet(7, 7 * 320, 0xb0b0, 97, &[5, 0, 0, 160]))
            .unwrap();
        assert_eq!(next_packet(&carrier), None, "held");
        let downlink: Vec<u8> = vec![0xff; 160];
        carrier
            .send(&rtp::build_packet(1, 0, 0xcafe, 0, &downlink))
            .unwrap();
        assert_eq!(
            next_packet(&agent_b).map(|(_, _, pt, _)| pt),
            Some(96),
            "the carrier is still heard"
        );

        assert!(leg.set(crate::ims::carrier_leg::CarrierLegState {
            sending: true,
            ..leg.state()
        }));
        agent_b.send(&l16_frame(8)).unwrap();
        let (resumed_seq, resumed_ts, _, _) = next_packet(&carrier).expect("resumed");
        assert_eq!(resumed_seq, seq.wrapping_add(1));
        assert_eq!(resumed_ts.wrapping_sub(ts), 6 * 160, "five held frames");
        stop.store(true, Ordering::Relaxed);
    }

    /// A carrier re-INVITE that moves the running codec to another payload
    /// type and `telephone-event` to another, at the carrier's 8 kHz event
    /// clock: from then on this side sends under the new numbers, reads the
    /// carrier's audio under the new one, and still reads the old one should
    /// the carrier keep using it.
    #[test]
    fn a_relabelled_carrier_leg_is_followed_both_ways() {
        let (carrier, agent_b, leg, stop) = pcmu_to_l16_relay(None);
        let relabelled = crate::ims::carrier_leg::CarrierLegState {
            labels: CarrierLabels {
                payload_type: 98,
                octet_aligned: false,
                dtmf_payload_type: Some(100),
                dtmf_clock_rate: Some(8000),
                mode_set: None,
            },
            sending: true,
            previous_audio: Some((0, false)),
            phone_direction: crate::ims::sdp::MediaDirection::SendRecv,
        };
        assert!(leg.set(relabelled));

        agent_b.send(&l16_frame(1)).unwrap();
        assert_eq!(next_packet(&carrier).map(|(_, _, pt, _)| pt), Some(98));
        agent_b
            .send(&rtp::build_packet(2, 640, 0xb0b0, 97, &[5, 0, 0, 160]))
            .unwrap();
        let digit = next_packet(&carrier).expect("a digit, now that DTMF exists");
        // 160 at Agent B's 16 kHz is 80 at the carrier's 8 kHz.
        assert_eq!((digit.2, digit.3), (100, vec![5, 0, 0, 80]));

        let downlink: Vec<u8> = vec![0xff; 160];
        for (seq, pt) in [(1, 98), (2, 0)] {
            carrier
                .send(&rtp::build_packet(
                    seq,
                    u32::from(seq) * 160,
                    0xcafe,
                    pt,
                    &downlink,
                ))
                .unwrap();
            assert_eq!(
                next_packet(&agent_b).map(|(_, _, pt, _)| pt),
                Some(96),
                "carrier audio under {pt}"
            );
        }
        carrier
            .send(&rtp::build_packet(3, 480, 0xcafe, 99, &downlink))
            .unwrap();
        assert_eq!(next_packet(&agent_b), None, "a payload type never agreed");
        stop.store(true, Ordering::Relaxed);
    }
}
