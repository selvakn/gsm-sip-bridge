//! Agent A's *second* SIP front: the plain, unauthenticated point-to-point
//! link to Agent B over the veth, plus the RTP relay that joins it to the
//! carrier leg.
//!
//! Split out of `agent::mod` because this half needs none of the IMS-AKA/Gm
//! machinery the carrier-facing half is built on — it is a tiny UAS on a
//! trusted link, and a byte pump. Both call directions (inbound `handle_invite`
//! and outbound `finish_origination`) use it identically.

use crate::error::{BridgeError, BridgeResult};
use crate::ims::carrier_leg::{CarrierEnd, CarrierLeg, Relabel};
use crate::ims::sdp;
use crate::ims::sip_client::{build_200_ok_invite, build_uas_response, random_hex, SipRequest};
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// How long Agent A waits for Agent B's veth-side `INVITE` to arrive after
/// signaling `IncomingCall` — Agent B places its veth call as part of
/// reaching `BridgeReady`, so this should resolve well within
/// `CONTROL_TIMEOUT` in the success case; this is the ceiling for the
/// separate thread that's listening for it.
pub(super) const VETH_INVITE_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the RTP relay's blocking `recv` wakes up to check whether it
/// should stop — bounds how quickly a hangup actually silences the relay.
const RELAY_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Result of Agent A's veth-facing UAS answering Agent B's inbound call.
pub(super) struct VethUasResult {
    pub(super) rtp_socket: UdpSocket,
    /// The codec this UAS answered Agent B's offer with — `L16/16000` when the
    /// carrier leg is wideband and PJSIP offered it, PCMU otherwise. The media
    /// path must speak exactly this.
    pub(super) codec: sdp::ChosenCodec,
}

/// Starts a background thread listening for Agent B's veth-side `INVITE`
/// (one UDP datagram — PJSIP's default offer is well under any MTU), answers
/// it, and delivers the resulting RTP socket (already `connect()`-ed to Agent
/// B's advertised RTP address) over the returned channel. Only an initial
/// INVITE is taken: with call waiting (specs/166 D12) another call's PJSIP
/// veth leg can send an in-dialog request (its `BYE` at hangup) to this same
/// port while it listens, and that is answered `481` instead of failing this
/// call's setup. Started *before* signaling Agent B over the control channel so
/// the listener is guaranteed to be up by the time Agent B's `Call::make`
/// actually reaches it.
pub(super) fn spawn_veth_uas_listener(
    veth_local_ip: IpAddr,
    veth_sip_port: u16,
    wideband: bool,
) -> BridgeResult<mpsc::Receiver<BridgeResult<VethUasResult>>> {
    let sip_socket = UdpSocket::bind((veth_local_ip, veth_sip_port))
        .map_err(|e| BridgeError::Ims(format!("veth SIP socket bind failed: {e}")))?;
    let deadline = Instant::now() + VETH_INVITE_TIMEOUT;

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(accept_veth_invite(
            &sip_socket,
            veth_local_ip,
            veth_sip_port,
            wideband,
            deadline,
        ));
    });
    Ok(rx)
}

/// Waits for an initial INVITE on `sip_socket` until `deadline`, answering
/// any other request `481` and dropping anything unreadable. The deadline is
/// measured on the clock, not as a count of read timeouts, so a stream of
/// stray datagrams cannot stretch it (learnings, #236).
fn receive_initial_invite(
    sip_socket: &UdpSocket,
    deadline: Instant,
) -> BridgeResult<(SipRequest, SocketAddr)> {
    let mut buf = [0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(BridgeError::Ims(
                "veth INVITE recv failed: no INVITE before the deadline".into(),
            ));
        }
        sip_socket.set_read_timeout(Some(remaining)).map_err(|e| {
            BridgeError::Ims(format!("veth SIP socket set_read_timeout failed: {e}"))
        })?;
        let (n, peer) = match sip_socket.recv_from(&mut buf) {
            Ok(received) => received,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(e) => return Err(BridgeError::Ims(format!("veth INVITE recv failed: {e}"))),
        };
        let req = match SipRequest::try_parse(&buf[..n]) {
            Ok(Some((req, _))) => req,
            // A response, or a datagram that is not a whole request: nothing
            // to answer, and not ours.
            Ok(None) | Err(_) => {
                tracing::debug!(%peer, "ignoring a non-request datagram on the veth SIP link");
                continue;
            }
        };
        let initial = req.method == "INVITE"
            && req
                .header("To")
                .is_none_or(|to| header_tag_of(to).is_none());
        if initial {
            return Ok((req, peer));
        }
        if req.method != "ACK" {
            // RFC 3261 §12.2.2: a request for a dialog this listener does not
            // have. Another call's veth leg is served on its own dialog.
            tracing::info!(
                method = %req.method,
                call_id = ?req.header("Call-ID"),
                "veth SIP link: answering a request that is not this call's INVITE 481"
            );
            let response = build_uas_response(
                481,
                "Call/Transaction Does Not Exist",
                &req,
                Some(&random_hex(4)),
                None,
                None,
            );
            let _ = sip_socket.send_to(response.as_bytes(), peer);
        }
    }
}

/// The `tag=` parameter of a `To`/`From` header value, if it has one.
fn header_tag_of(value: &str) -> Option<&str> {
    value.split(';').skip(1).find_map(|p| {
        let (name, val) = p.trim_start().split_once('=')?;
        name.eq_ignore_ascii_case("tag").then_some(val)
    })
}

fn accept_veth_invite(
    sip_socket: &UdpSocket,
    veth_local_ip: IpAddr,
    veth_sip_port: u16,
    wideband: bool,
    deadline: Instant,
) -> BridgeResult<VethUasResult> {
    let (req, peer) = receive_initial_invite(sip_socket, deadline)?;

    let offer = sdp::parse_offer(&req.body)?;
    let rtp_socket = UdpSocket::bind((veth_local_ip, 0))
        .map_err(|e| BridgeError::Ims(format!("veth RTP socket bind failed: {e}")))?;
    let rtp_port = rtp_socket
        .local_addr()
        .map_err(|e| BridgeError::Ims(format!("veth RTP local_addr failed: {e}")))?
        .port();

    let session_id: u64 = rand::random::<u32>() as u64;
    // No AMR on this internal leg — Agent B's PJSIP offers PCMU always and
    // (with its 16 kHz conference bridge) L16/16000, which `build_veth_answer`
    // takes whenever the carrier leg has wideband worth carrying.
    let (answer_sdp, codec) =
        sdp::build_veth_answer(veth_local_ip, rtp_port, session_id, &offer, wideband)?;
    let to_tag = random_hex(4);
    let contact = format!("<sip:agent-a@{veth_local_ip}:{veth_sip_port}>");
    let response = build_200_ok_invite(&req, &to_tag, &contact, &answer_sdp);
    sip_socket
        .send_to(response.as_bytes(), peer)
        .map_err(|e| BridgeError::Ims(format!("veth 200 OK send failed: {e}")))?;

    // Trust the datagram's source address over the SDP's `c=` line, and take
    // only the port from the offer. PJSIP binds media to 0.0.0.0 and
    // advertises the container's *default-route* (LAN) address, which does
    // not exist inside netns "ims" — its only IPv4 route is the veth /30, so
    // connecting to the advertised address fails outright with "Network is
    // unreachable" and the call dies after being answered. On a
    // point-to-point link the peer that just sent us this INVITE is by
    // definition reachable at its source address, which makes this both
    // correct and independent of however the container's LAN is addressed.
    let rtp_dst = SocketAddr::new(peer.ip(), offer.remote_rtp.port());
    if rtp_dst.ip() != offer.remote_rtp.ip() {
        tracing::debug!(
            advertised = %offer.remote_rtp,
            using = %rtp_dst,
            "Agent B advertised a non-veth RTP address; using its veth source address instead"
        );
    }
    rtp_socket
        .connect(rtp_dst)
        .map_err(|e| BridgeError::Ims(format!("veth RTP connect to {rtp_dst} failed: {e}")))?;

    Ok(VethUasResult { rtp_socket, codec })
}

/// Starts [`relay_rtp`] on its own thread. `carrier_codec` is what the carrier
/// leg's SDP selected. Returns the carrier leg's handle, through which a
/// carrier re-INVITE moves that leg's `telephone-event` payload type or holds
/// it while the relay runs; the audio payload type cannot move, since audio
/// crosses unchanged.
pub(super) fn spawn_relay(
    carrier: UdpSocket,
    veth: UdpSocket,
    stop: Arc<AtomicBool>,
    meter: &crate::ims::media_stats::MediaMeter,
    carrier_codec: sdp::ChosenCodec,
    veth_dtmf: Option<(u8, u32)>,
    rtcp: Option<crate::ims::rtcp::CarrierRtcpBundle>,
) -> Arc<CarrierLeg> {
    let carrier_rx = meter.carrier_rx_counter();
    let pbx_rx = meter.pbx_rx_counter();
    let carrier_leg = CarrierLeg::new(&carrier_codec, Relabel::DtmfOnly);
    let leg = carrier_leg.clone();
    std::thread::spawn(move || {
        relay_rtp(
            carrier, veth, stop, carrier_rx, pbx_rx, leg, veth_dtmf, rtcp,
        )
    });
    carrier_leg
}

/// Relays raw UDP payloads bidirectionally between `a` and `b` (both
/// already `connect()`-ed to their remote peer) until `stop` is set.
/// Forwards bytes verbatim rather than decoding/re-encoding: both legs
/// speak the same codec by construction — `handle_invite` only reaches this
/// point once the carrier offer negotiated PCMU, and Agent B's PJSIP leg is
/// always PCMU too — so the wire bytes (RTP header included: SSRC,
/// sequence, timestamp all stay whatever the real source generated) are
/// already correct for the other side without modification.
///
/// The one exception is DTMF (specs/044 RTP-03): each leg's own SDP answer
/// picks its `telephone-event` independently, so "both legs agree" never
/// held for it the way it does for the audio codec — see `forward`'s own
/// relabeling and duration rescaling. `veth_dtmf` is the veth leg's
/// `(payload type, clock rate)`, from
/// [`ChosenCodec::telephone_event`](crate::ims::sdp::ChosenCodec::telephone_event).
/// The carrier's is read from `carrier_leg` for every packet, as is whether
/// this side may send toward the carrier at all (`ims::carrier_leg`: a
/// carrier re-INVITE can change both).
#[allow(clippy::too_many_arguments)]
pub fn relay_rtp(
    carrier: UdpSocket,
    veth: UdpSocket,
    stop: Arc<AtomicBool>,
    carrier_rx: Arc<std::sync::atomic::AtomicU64>,
    pbx_rx: Arc<std::sync::atomic::AtomicU64>,
    carrier_leg: Arc<CarrierLeg>,
    veth_dtmf: Option<(u8, u32)>,
    rtcp: Option<crate::ims::rtcp::CarrierRtcpBundle>,
) {
    let (carrier2, veth2, stop2) = match (carrier.try_clone(), veth.try_clone()) {
        (Ok(a2), Ok(b2)) => (a2, b2, stop.clone()),
        (Err(e), _) | (_, Err(e)) => {
            tracing::error!(error = %e, "RTP relay socket clone failed, aborting relay");
            return;
        }
    };
    let _ = carrier.set_read_timeout(Some(RELAY_POLL_INTERVAL));
    let _ = veth.set_read_timeout(Some(RELAY_POLL_INTERVAL));

    // Which role each direction plays for RTCP (specs/046-rtcp-reporting):
    // carrier→veth *receives* from the carrier, veth→carrier *sends*
    // toward it. `None` on a call outside RTCP's scope (FR-023) or one
    // that landed on tier 3 (no RTCP endpoint obtained).
    let receiver_role = rtcp.as_ref().map(|b| b.receiver_role());
    let sender_role = rtcp.as_ref().map(|b| b.sender_role());

    // Each direction counts what it *receives* at its source: the carrier→veth
    // thread counts downlink from the carrier, the veth→carrier thread counts
    // uplink from the telephone leg. Read together at teardown, they are the
    // FR-017 both-ways verdict.
    let from_carrier = CarrierEnd::Source(carrier_leg.clone());
    let h1 = std::thread::spawn(move || {
        forward(
            carrier,
            veth2,
            stop,
            carrier_rx,
            from_carrier,
            veth_dtmf,
            "carrier->veth",
            receiver_role,
        )
    });
    let h2 = std::thread::spawn(move || {
        forward(
            veth,
            carrier2,
            stop2,
            pbx_rx,
            CarrierEnd::Destination(carrier_leg),
            veth_dtmf,
            "veth->carrier",
            sender_role,
        )
    });
    let _ = h1.join();
    let _ = h2.join();
}

/// Relabels a DTMF packet from `src_dtmf_pt` to `dst_dtmf_pt` before
/// forwarding, when the two legs negotiated different payload types for
/// `telephone-event` (specs/044 RTP-03) — the receiving leg would
/// otherwise get a payload type it never agreed DTMF would use. Only the
/// payload-type byte (offset 1, low 7 bits — the marker bit in the high
/// bit is preserved) changes here; the RFC 4733 event payload is the same
/// for either leg's codec, apart from its duration when the legs' events
/// count in different clocks, which `forward` rescales separately. No
/// re-origination (fresh SSRC/timestamp run) is needed the way the
/// transcoding relay's DTMF path needs one.
fn relabel_dtmf_payload_type(buf: &mut [u8], dst_dtmf_pt: u8) {
    if buf.len() > 1 {
        buf[1] = (buf[1] & 0x80) | (dst_dtmf_pt & 0x7f);
    }
}

/// One direction of [`relay_rtp`]. `carrier` says which end is the carrier
/// leg; nothing goes toward it while it is held.
#[allow(clippy::too_many_arguments)]
fn forward(
    src: UdpSocket,
    dst: UdpSocket,
    stop: Arc<AtomicBool>,
    counter: Arc<std::sync::atomic::AtomicU64>,
    carrier: CarrierEnd,
    veth_dtmf: Option<(u8, u32)>,
    direction: &'static str,
    rtcp: Option<crate::ims::rtcp::RelayRtcpRole>,
) {
    let mut buf = [0u8; 2048];
    // Observability only (specs/044 RTP-04): an SSRC change is a legitimate
    // RFC 3550 signal (a source restart), not itself an error — logged so
    // it's visible after the fact, never a reason to drop a packet or stop
    // relaying. Rate-limited by `SsrcTracker` so a peer alternating SSRC
    // every packet can't turn this into a log line per packet (PR review,
    // 2026-08-27).
    let mut ssrc_tracker = crate::ims::rtp::SsrcTracker::new();
    // Only meaningful when `rtcp` is `Receiver` — the pass-through relay
    // only ever carries PCMU (module doc above), so its clock rate is
    // fixed rather than threaded through as another parameter.
    let media_start = std::time::Instant::now();
    let clock_rate = crate::ims::sdp::NegotiatedCodec::Pcmu.sample_rate();
    while !stop.load(Ordering::Relaxed) {
        match src.recv(&mut buf) {
            Ok(n) => {
                crate::ims::media_stats::bump(&counter);
                let leg = carrier.state();
                if !carrier.may_send(&leg) {
                    // Held: this side agreed not to send toward the carrier.
                    continue;
                }
                let (src_dtmf, dst_dtmf) = match &carrier {
                    CarrierEnd::Source(_) => (leg.labels.telephone_event(), veth_dtmf),
                    CarrierEnd::Destination(_) => (veth_dtmf, leg.labels.telephone_event()),
                };
                if let Some(pkt) = crate::ims::rtp::parse_packet(&buf[..n]) {
                    let ssrc = pkt.ssrc;
                    let payload_type = pkt.payload_type;
                    if let Some((previous, new)) = ssrc_tracker.note_and_should_log(ssrc) {
                        tracing::info!(
                            direction,
                            previous_ssrc = previous,
                            new_ssrc = new,
                            "RTP source SSRC changed mid-call"
                        );
                    }
                    crate::ims::rtcp::note_rtcp(&rtcp, &pkt, media_start.elapsed(), clock_rate);
                    if let (Some((src_pt, src_clock)), Some((dst_pt, dst_clock))) =
                        (src_dtmf, dst_dtmf)
                    {
                        if payload_type == src_pt {
                            if !carrier.may_send_dtmf(&leg) {
                                // The phone holds the call: no digit goes
                                // toward the carrier (specs/166 FR-008).
                                continue;
                            }
                            if dst_pt != src_pt {
                                relabel_dtmf_payload_type(&mut buf[..n], dst_pt);
                            }
                            crate::ims::rtp::rescale_packet_event_duration(
                                &mut buf[..n],
                                src_clock,
                                dst_clock,
                            );
                        }
                    }
                }
                let _ = dst.send(&buf[..n]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn veth_request(method: &str, call_id: &str, to_tag: Option<&str>, body: &str) -> String {
        let to = match to_tag {
            Some(tag) => format!("<sip:agent-a@127.0.0.1>;tag={tag}"),
            None => "<sip:agent-a@127.0.0.1>".to_string(),
        };
        let content_type = if body.is_empty() {
            String::new()
        } else {
            "Content-Type: application/sdp\r\n".to_string()
        };
        format!(
            "{method} sip:agent-a@127.0.0.1 SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:5090;branch=z9hG4bK{call_id}{method}\r\n\
             From: <sip:agent-b@127.0.0.1>;tag=b1\r\n\
             To: {to}\r\n\
             Call-ID: {call_id}\r\n\
             CSeq: 1 {method}\r\n\
             {content_type}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    const VETH_OFFER: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";

    /// specs/166 D12: while one call is up, its veth leg's BYE can reach the
    /// listener set up for the next call. It is answered 481, and the next
    /// call's INVITE is still taken.
    #[test]
    fn a_stray_bye_before_the_invite_is_answered_481_and_the_invite_still_lands() {
        let listener = loopback_socket();
        let port = listener.local_addr().unwrap().port();
        let agent_b = loopback_socket();
        agent_b
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        agent_b
            .send_to(
                veth_request("BYE", "first-call", Some("a1"), "").as_bytes(),
                listener.local_addr().unwrap(),
            )
            .unwrap();
        agent_b
            .send_to(
                veth_request("INVITE", "second-call", None, VETH_OFFER).as_bytes(),
                listener.local_addr().unwrap(),
            )
            .unwrap();

        let result = accept_veth_invite(
            &listener,
            IpAddr::from(Ipv4Addr::LOCALHOST),
            port,
            false,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(result.is_ok(), "the INVITE still lands: {:?}", result.err());

        let mut buf = [0u8; 4096];
        let (n, _) = agent_b.recv_from(&mut buf).unwrap();
        let first = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(first.starts_with("SIP/2.0 481 "), "{first}");
        assert!(first.contains("Call-ID: first-call"), "{first}");
        let (n, _) = agent_b.recv_from(&mut buf).unwrap();
        let second = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(second.starts_with("SIP/2.0 200 OK"), "{second}");
        assert!(second.contains("Call-ID: second-call"), "{second}");
    }

    /// Stray datagrams that each arrive before a read timeout must not
    /// stretch the wait past its deadline (learnings, #236).
    #[test]
    fn the_listener_gives_up_at_its_deadline_not_after_n_timeouts() {
        let listener = loopback_socket();
        let port = listener.local_addr().unwrap().port();
        let target = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let spammer = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let agent_b = loopback_socket();
                while !stop.load(Ordering::Relaxed) {
                    let _ = agent_b.send_to(
                        veth_request("BYE", "first-call", Some("a1"), "").as_bytes(),
                        target,
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
        };
        let start = Instant::now();
        let deadline = start + Duration::from_millis(400);
        let result = accept_veth_invite(
            &listener,
            IpAddr::from(Ipv4Addr::LOCALHOST),
            port,
            false,
            deadline,
        );
        let waited = start.elapsed();
        stop.store(true, Ordering::Relaxed);
        spammer.join().unwrap();
        assert!(result.is_err(), "no INVITE ever came");
        assert!(
            waited < Duration::from_millis(1200),
            "gave up after {waited:?}, well past the 400 ms deadline"
        );
    }

    fn loopback_socket() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    /// specs/166 FR-007: two calls on one line each run their own relay, and
    /// a packet — audio or a DTMF event — reaches only its own call's other
    /// leg, never the other call's.
    #[test]
    fn two_calls_relays_keep_each_calls_media_and_digits_to_itself() {
        struct Call {
            carrier_peer: UdpSocket,
            veth_peer: UdpSocket,
            stop: Arc<AtomicBool>,
            handle: std::thread::JoinHandle<()>,
        }
        let start = |dtmf: Option<u8>| {
            let pair = || {
                let side = loopback_socket();
                let peer = loopback_socket();
                side.connect(peer.local_addr().unwrap()).unwrap();
                peer.connect(side.local_addr().unwrap()).unwrap();
                peer.set_read_timeout(Some(Duration::from_millis(400)))
                    .unwrap();
                (side, peer)
            };
            let (carrier, carrier_peer) = pair();
            let (veth, veth_peer) = pair();
            let stop = Arc::new(AtomicBool::new(false));
            let meter = crate::ims::media_stats::MediaMeter::new();
            let (crx, prx) = (meter.carrier_rx_counter(), meter.pbx_rx_counter());
            let leg = pcmu_leg(dtmf.map(|pt| (pt, 8000)));
            let s = stop.clone();
            let handle = std::thread::spawn(move || {
                relay_rtp(
                    carrier,
                    veth,
                    s,
                    crx,
                    prx,
                    leg,
                    dtmf.map(|pt| (pt, 8000)),
                    None,
                )
            });
            Call {
                carrier_peer,
                veth_peer,
                stop,
                handle,
            }
        };
        let one = start(Some(101));
        let two = start(Some(101));
        let rtp = |pt: u8, tag: u8| {
            crate::ims::rtp::build_packet(1, 160, 0x1111_0000 + u32::from(tag), pt, &[tag; 4])
        };
        let mut buf = [0u8; 256];

        for (from, to, other_to, tag) in [
            (&one.carrier_peer, &one.veth_peer, &two.veth_peer, 1u8),
            (&two.carrier_peer, &two.veth_peer, &one.veth_peer, 2),
            (&one.veth_peer, &one.carrier_peer, &two.carrier_peer, 3),
            (&two.veth_peer, &two.carrier_peer, &one.carrier_peer, 4),
        ] {
            for pt in [0u8, 101] {
                from.send(&rtp(pt, tag)).unwrap();
                let n = to.recv(&mut buf).expect("reaches its own call's other leg");
                assert_eq!(&buf[n - 4..n], &[tag; 4], "payload type {pt}");
                assert!(
                    other_to.recv(&mut buf).is_err(),
                    "never the other call's (payload type {pt})"
                );
            }
        }
        for call in [one, two] {
            call.stop.store(true, Ordering::Relaxed);
            call.handle.join().unwrap();
        }
    }

    #[test]
    fn relay_rtp_forwards_packets_in_both_directions_until_stopped() {
        // Simulate the two "legs": ims_side <-> veth_side, each with its own
        // peer socket standing in for the real remote endpoint.
        let ims_side = loopback_socket();
        let ims_peer = loopback_socket();
        ims_side.connect(ims_peer.local_addr().unwrap()).unwrap();
        ims_peer.connect(ims_side.local_addr().unwrap()).unwrap();

        let veth_side = loopback_socket();
        let veth_peer = loopback_socket();
        veth_side.connect(veth_peer.local_addr().unwrap()).unwrap();
        veth_peer.connect(veth_side.local_addr().unwrap()).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        let meter = crate::ims::media_stats::MediaMeter::new();
        let carrier_rx = meter.carrier_rx_counter();
        let pbx_rx = meter.pbx_rx_counter();
        let handle = std::thread::spawn(move || {
            relay_rtp(
                ims_side,
                veth_side,
                stop_clone,
                carrier_rx,
                pbx_rx,
                pcmu_leg(None),
                None,
                None,
            )
        });

        // ims_peer -> ims_side -> (relay) -> veth_side -> veth_peer
        ims_peer.send(b"hello-from-ims").unwrap();
        veth_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 64];
        let n = veth_peer.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello-from-ims");

        // veth_peer -> veth_side -> (relay) -> ims_side -> ims_peer
        veth_peer.send(b"hello-from-veth").unwrap();
        ims_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let n = ims_peer.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello-from-veth");

        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();

        // Each direction counted the one packet it carried — the input to the
        // FR-017 both-ways verdict.
        assert_eq!(meter.carrier_rx(), 1, "downlink packet should be counted");
        assert_eq!(meter.pbx_rx(), 1, "uplink packet should be counted");
        assert_eq!(
            meter.verdict(crate::ims::media_stats::DEFAULT_ONE_WAY_THRESHOLD_PERCENT),
            crate::ims::media_stats::DirectionVerdict::BothWays
        );
    }

    /// A connected loopback pair standing in for one relay direction's
    /// `src`/`dst`, plus the peer sockets that stand in for the real
    /// endpoints on either side of `forward`.
    fn connected_pair() -> (UdpSocket, UdpSocket) {
        let a = loopback_socket();
        let b = loopback_socket();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        (a, b)
    }

    /// A PCMU carrier leg, `telephone-event` at `dtmf` (payload type, clock).
    fn pcmu_leg(dtmf: Option<(u8, u32)>) -> Arc<CarrierLeg> {
        CarrierLeg::new(
            &sdp::ChosenCodec {
                codec: sdp::NegotiatedCodec::Pcmu,
                payload_type: 0,
                octet_aligned: false,
                dtmf_payload_type: dtmf.map(|(pt, _)| pt),
                dtmf_clock_rate: dtmf.map(|(_, clock)| clock),
                mode_set: None,
            },
            Relabel::DtmfOnly,
        )
    }

    /// One packet through the carrier→veth direction, the carrier's
    /// `telephone-event` at `src_dtmf` and the veth leg's at `dst_dtmf`, each
    /// `(payload type, clock rate)`.
    fn run_forward_once(
        src_dtmf: Option<(u8, u32)>,
        dst_dtmf: Option<(u8, u32)>,
        packet: &[u8],
    ) -> Vec<u8> {
        let (src_recv, src_send) = connected_pair();
        let (dst_send, dst_recv) = connected_pair();
        // Without a real relay_rtp() wrapping this call, nothing else sets a
        // read timeout — forward()'s own `while !stop.load(...)` re-check
        // only happens between recv() calls, so a src that never receives
        // another packet would otherwise block forever, past `stop` being set.
        src_recv
            .set_read_timeout(Some(RELAY_POLL_INTERVAL))
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let handle = std::thread::spawn(move || {
            forward(
                src_recv,
                dst_send,
                stop_clone,
                counter,
                CarrierEnd::Source(pcmu_leg(src_dtmf)),
                dst_dtmf,
                "test",
                None,
            )
        });
        src_send.send(packet).unwrap();
        dst_recv
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 2048];
        let n = dst_recv.recv(&mut buf).unwrap();
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        buf[..n].to_vec()
    }

    /// specs/044 RTP-03: a DTMF packet relayed toward a leg that negotiated
    /// a *different* telephone-event payload type must arrive relabeled to
    /// that leg's own — otherwise it names a payload type the receiver
    /// never agreed DTMF would use.
    #[test]
    fn a_dtmf_packet_is_relabeled_to_the_destination_legs_own_payload_type() {
        let packet = crate::ims::rtp::build_packet(1, 8000, 0xAAAA, 101, &[9, 0, 0, 160]);
        let forwarded = run_forward_once(Some((101, 8000)), Some((96, 8000)), &packet);
        assert_eq!(
            forwarded[1] & 0x7f,
            96,
            "must be relabeled to the destination's own DTMF payload type"
        );
        assert_eq!(
            forwarded[1] & 0x80,
            packet[1] & 0x80,
            "the marker bit must survive relabeling"
        );
        assert_eq!(
            &forwarded[12..],
            &packet[12..],
            "the DTMF payload itself is untouched"
        );
    }

    /// When both legs happen to negotiate the same DTMF payload type, there
    /// is nothing to relabel — the packet must pass through byte-for-byte.
    #[test]
    fn a_dtmf_packet_is_unchanged_when_both_legs_agree_on_the_payload_type() {
        let packet = crate::ims::rtp::build_packet(1, 8000, 0xAAAA, 101, &[9, 0, 0, 160]);
        let forwarded = run_forward_once(Some((101, 8000)), Some((101, 8000)), &packet);
        assert_eq!(forwarded, packet);
    }

    /// When the legs' events count in different clocks, the duration is
    /// re-counted in the destination's, so the keypress keeps its length:
    /// 160 at 8 kHz is 20 ms, which is 320 at 16 kHz.
    #[test]
    fn a_dtmf_packets_duration_is_rescaled_to_the_destination_legs_event_clock() {
        let packet = crate::ims::rtp::build_packet(1, 8000, 0xAAAA, 101, &[9, 0, 0, 160]);
        let forwarded = run_forward_once(Some((101, 8000)), Some((96, 16000)), &packet);
        assert_eq!(forwarded[1] & 0x7f, 96);
        assert_eq!(&forwarded[12..], &[9, 0, 1, 64], "320 at 16 kHz");
    }

    /// An ordinary audio packet must never be relabeled, regardless of what
    /// DTMF payload types either leg negotiated.
    #[test]
    fn an_audio_packet_is_never_relabeled() {
        let packet = crate::ims::rtp::build_packet(1, 8000, 0xAAAA, 0, &[0u8; 160]);
        let forwarded = run_forward_once(Some((101, 8000)), Some((96, 16000)), &packet);
        assert_eq!(forwarded, packet);
    }

    /// specs/044 RTP-04: an SSRC change mid-stream must never cause a
    /// packet to be dropped — only the DTMF-relabeling and (separately
    /// logged) SSRC-continuity checks read the packet; forwarding must be
    /// unaffected either way.
    #[test]
    fn a_packet_with_a_new_ssrc_is_still_forwarded() {
        let first = crate::ims::rtp::build_packet(1, 8000, 0x1111, 0, &[0u8; 160]);
        let second = crate::ims::rtp::build_packet(2, 8160, 0x2222, 0, &[1u8; 160]);

        let (src_recv, src_send) = connected_pair();
        let (dst_send, dst_recv) = connected_pair();
        src_recv
            .set_read_timeout(Some(RELAY_POLL_INTERVAL))
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let handle = std::thread::spawn(move || {
            forward(
                src_recv,
                dst_send,
                stop_clone,
                counter,
                CarrierEnd::Source(pcmu_leg(None)),
                None,
                "test",
                None,
            )
        });

        src_send.send(&first).unwrap();
        src_send.send(&second).unwrap();
        dst_recv
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 2048];
        let n1 = dst_recv.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n1], &first[..]);
        let n2 = dst_recv.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n2], &second[..]);

        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }

    /// The relay of a PCMU call, with the loopback peers standing in for the
    /// carrier and Agent B, and the carrier leg's handle.
    struct PassThrough {
        carrier: UdpSocket,
        pbx: UdpSocket,
        leg: Arc<CarrierLeg>,
        stop: Arc<AtomicBool>,
    }

    impl PassThrough {
        fn start(carrier_dtmf: Option<(u8, u32)>, veth_dtmf: Option<(u8, u32)>) -> Self {
            let (ims_side, carrier) = connected_pair();
            let (veth_side, pbx) = connected_pair();
            for peer in [&carrier, &pbx] {
                peer.set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
            }
            let stop = Arc::new(AtomicBool::new(false));
            let meter = crate::ims::media_stats::MediaMeter::new();
            let leg = spawn_relay(
                ims_side,
                veth_side,
                stop.clone(),
                &meter,
                sdp::ChosenCodec {
                    codec: sdp::NegotiatedCodec::Pcmu,
                    payload_type: 0,
                    octet_aligned: false,
                    dtmf_payload_type: carrier_dtmf.map(|(pt, _)| pt),
                    dtmf_clock_rate: carrier_dtmf.map(|(_, clock)| clock),
                    mode_set: None,
                },
                veth_dtmf,
                None,
            );
            Self {
                carrier,
                pbx,
                leg,
                stop,
            }
        }

        fn received(socket: &UdpSocket) -> Option<Vec<u8>> {
            let mut buf = [0u8; 2048];
            socket.recv(&mut buf).ok().map(|n| buf[..n].to_vec())
        }
    }

    impl Drop for PassThrough {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// A carrier hold (this side answered `recvonly` or `inactive`): nothing
    /// goes toward the carrier, what it sends still reaches the telephone leg,
    /// and sending resumes with the hold.
    #[test]
    fn a_held_carrier_leg_gets_nothing_but_is_still_heard() {
        let relay = PassThrough::start(None, None);
        let audio = crate::ims::rtp::build_packet(1, 160, 0xAAAA, 0, &[0u8; 160]);

        let held = crate::ims::carrier_leg::CarrierLegState {
            sending: false,
            ..relay.leg.state()
        };
        assert!(relay.leg.set(held));
        relay.pbx.send(&audio).unwrap();
        assert_eq!(PassThrough::received(&relay.carrier), None, "held");
        relay.carrier.send(&audio).unwrap();
        assert_eq!(PassThrough::received(&relay.pbx), Some(audio.clone()));

        let resumed = crate::ims::carrier_leg::CarrierLegState {
            sending: true,
            ..held
        };
        assert!(relay.leg.set(resumed));
        relay.pbx.send(&audio).unwrap();
        assert_eq!(PassThrough::received(&relay.carrier), Some(audio));
    }

    /// A carrier re-INVITE that moves `telephone-event` to another payload
    /// type and clock rate: digits cross under the new number both ways from
    /// then on, their durations re-counted in the new clock.
    #[test]
    fn a_relabelled_carrier_dtmf_payload_type_is_followed_both_ways() {
        let relay = PassThrough::start(Some((101, 8000)), Some((96, 8000)));
        let relabelled = crate::ims::carrier_leg::CarrierLegState {
            labels: crate::ims::carrier_leg::CarrierLabels {
                dtmf_payload_type: Some(100),
                dtmf_clock_rate: Some(16000),
                ..relay.leg.state().labels
            },
            sending: true,
            previous_audio: None,
            phone_direction: crate::ims::sdp::MediaDirection::SendRecv,
        };
        assert!(relay.leg.set(relabelled));

        let from_phone = crate::ims::rtp::build_packet(1, 160, 0xAAAA, 96, &[5, 0, 0, 160]);
        relay.pbx.send(&from_phone).unwrap();
        let to_carrier = PassThrough::received(&relay.carrier).unwrap();
        assert_eq!(to_carrier[1] & 0x7f, 100);
        assert_eq!(&to_carrier[12..], &[5, 0, 1, 64], "320 at 16 kHz");

        let from_carrier = crate::ims::rtp::build_packet(1, 160, 0xBBBB, 100, &[7, 0, 1, 64]);
        relay.carrier.send(&from_carrier).unwrap();
        let to_phone = PassThrough::received(&relay.pbx).unwrap();
        assert_eq!(to_phone[1] & 0x7f, 96);
        assert_eq!(&to_phone[12..], &[7, 0, 0, 160], "160 at 8 kHz");
    }
}
