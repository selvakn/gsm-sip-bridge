//! Sending an SMS from an IMS line (`POST /api/lines/{id}/sms`).
//!
//! The web UI runs in the daemon; the registration that can send lives in the
//! line's own IMS agent. So this only finds that agent and hands it the
//! message, naming the line, over the agent's status port
//! (`ControlMessage::SendSms`) — the
//! same port, reached the same way, as `vowifi-status`, `volte-status` and the
//! container healthcheck. The agent validates and splits the message, stores
//! it as one `sms_outbox` row and queues it, and answers with that row's id;
//! it then keeps the parts in memory and sends them until the network has
//! confirmed every one (`ims::agent::sms_outbound`).
//! An agent that serves another line refuses the message, so an address
//! that went stale (a line table rewritten under a running daemon) fails
//! loudly instead of sending from the wrong number.
//!
//! Lines are found by id in what supervision already wrote: the VoWiFi line
//! resolution (`discover`) and the VoLTE line manifest. A circuit-switched
//! line appears in neither, so it gets a 404: this path is IMS only.

use crate::vowifi::control::{read_msg, write_msg, ControlMessage};
use std::io::BufReader;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

/// How long to wait for the agent to accept the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to wait for its verdict. The agent answers without touching the
/// network, but only once the message is stored, and that write may wait up
/// to the store's 5 s busy timeout for the lock (another process writing). So
/// this is twice that: it only bounds an agent that is wedged.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest text accepted from the browser, in characters. Comfortably above
/// what 255 concatenated parts can hold (255 × 153), so the agent's own
/// split is what refuses an oversized message, with its own wording; this
/// only keeps an absurd request from reaching it.
pub const MAX_TEXT_CHARS: usize = 40_000;

/// Where a line's agent listens, or why there is none to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLookup {
    Found(SocketAddr),
    /// No IMS line with this id.
    NotAnImsLine,
}

/// The agent's verdict, or why there was none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// `id` is the message's `sms_outbox` row.
    Accepted {
        id: i64,
        parts: u32,
    },
    Rejected(String),
    Unreachable(String),
    /// The agent at that address serves another line, and queued nothing.
    WrongLine(String),
}

/// Finds `line_id`'s IMS agent from the files supervision wrote at startup.
pub fn find_agent(line_id: &str) -> AgentLookup {
    let vowifi = crate::vowifi::discovery::read_line_resolution(
        &crate::modules::discovery::lines_file_path(),
    )
    .unwrap_or_default();
    let volte = crate::volte::discovery::read_manifest(&crate::volte::discovery::manifest_path())
        .map(|m| m.lines)
        .unwrap_or_default();
    lookup(
        line_id,
        vowifi.lines.iter().map(|l| {
            (
                l.card_id.as_str(),
                l.veth_local_addr.as_str(),
                crate::vowifi::AGENT_A_STATUS_PORT,
            )
        }),
        volte.iter().map(|l| {
            (
                l.card_id.as_str(),
                l.veth_carrier_addr.as_str(),
                l.status_port,
            )
        }),
    )
}

/// [`find_agent`] over already-read `(card id, address, status port)` rows.
/// A VoWiFi agent listens on its veth address on the fixed
/// `AGENT_A_STATUS_PORT`; a VoLTE agent on its own derived port, on its veth
/// address or, when the line has no network namespace (empty address), on
/// loopback — the same rules `vowifi-status`/`volte-status` follow.
fn lookup<'a>(
    line_id: &str,
    vowifi: impl Iterator<Item = (&'a str, &'a str, u16)>,
    volte: impl Iterator<Item = (&'a str, &'a str, u16)>,
) -> AgentLookup {
    for (card_id, addr, port) in vowifi.chain(volte) {
        if card_id != line_id {
            continue;
        }
        let ip = if addr.is_empty() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            match addr.parse::<IpAddr>() {
                Ok(ip) => ip,
                Err(_) => continue,
            }
        };
        return AgentLookup::Found(SocketAddr::new(ip, port));
    }
    AgentLookup::NotAnImsLine
}

/// Hands one message for line `line_id` to the agent at `addr` and returns
/// its verdict. Blocking: run it off the async runtime.
pub fn submit(addr: SocketAddr, line_id: &str, destination: &str, text: &str) -> SubmitOutcome {
    let unreachable = |what: &str, e: &dyn std::fmt::Display| {
        SubmitOutcome::Unreachable(format!("{what} the line's IMS agent at {addr}: {e}"))
    };
    let mut stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(e) => return unreachable("could not reach", &e),
    };
    if let Err(e) = stream.set_read_timeout(Some(REPLY_TIMEOUT)) {
        return unreachable("could not set a read timeout for", &e);
    }
    let request = ControlMessage::SendSms {
        line_id: line_id.to_string(),
        destination: destination.to_string(),
        text: text.to_string(),
    };
    if let Err(e) = write_msg(&mut stream, &request) {
        return unreachable("could not write to", &e);
    }
    match read_msg(&mut BufReader::new(stream)) {
        Ok(ControlMessage::SmsSubmitAccepted { id, parts }) => {
            SubmitOutcome::Accepted { id, parts }
        }
        Ok(ControlMessage::SmsSubmitRejected { reason }) => SubmitOutcome::Rejected(reason),
        Ok(ControlMessage::SmsSubmitWrongLine { serves }) => SubmitOutcome::WrongLine(format!(
            "the IMS agent at {addr} serves line {serves}, not {line_id}; nothing was sent"
        )),
        // An agent from before this feature ignores the request and closes.
        Ok(other) => SubmitOutcome::Unreachable(format!(
            "the line's IMS agent at {addr} answered something else: {other:?}"
        )),
        Err(e) => unreachable("no answer from", &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;

    #[test]
    fn vowifi_and_volte_lines_are_found_by_id() {
        let vowifi = [("card-1", "10.9.0.1", 5071)];
        let volte = [("volte-0", "", 5076), ("volte-1", "10.10.1.1", 5086)];
        let find = |id| lookup(id, vowifi.iter().copied(), volte.iter().copied());
        assert_eq!(
            find("card-1"),
            AgentLookup::Found("10.9.0.1:5071".parse().unwrap())
        );
        assert_eq!(
            find("volte-0"),
            AgentLookup::Found("127.0.0.1:5076".parse().unwrap())
        );
        assert_eq!(
            find("volte-1"),
            AgentLookup::Found("10.10.1.1:5086".parse().unwrap())
        );
        assert_eq!(find("ec20-AAAAAA"), AgentLookup::NotAnImsLine);
    }

    /// A stand-in agent: reads one request, checks it, sends `reply`.
    fn fake_agent(reply: ControlMessage) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: ControlMessage = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(
                request,
                ControlMessage::SendSms {
                    line_id: "card-1".into(),
                    destination: "+919000000001".into(),
                    text: "Hi".into(),
                }
            );
            write_msg(&mut stream, &reply).unwrap();
        });
        addr
    }

    #[test]
    fn the_agents_verdict_is_passed_through() {
        let addr = fake_agent(ControlMessage::SmsSubmitAccepted { id: 3, parts: 1 });
        assert_eq!(
            submit(addr, "card-1", "+919000000001", "Hi"),
            SubmitOutcome::Accepted { id: 3, parts: 1 }
        );
        let addr = fake_agent(ControlMessage::SmsSubmitRejected {
            reason: "full".into(),
        });
        assert_eq!(
            submit(addr, "card-1", "+919000000001", "Hi"),
            SubmitOutcome::Rejected("full".into())
        );
    }

    #[test]
    fn an_agent_serving_another_line_is_reported_as_such() {
        let addr = fake_agent(ControlMessage::SmsSubmitWrongLine {
            serves: "card-2".into(),
        });
        match submit(addr, "card-1", "+919000000001", "Hi") {
            SubmitOutcome::WrongLine(detail) => {
                assert!(
                    detail.contains("card-2") && detail.contains("card-1"),
                    "{detail}"
                );
            }
            other => panic!("expected WrongLine, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_agent_is_unreachable_not_rejected() {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(matches!(
            submit(addr, "card-1", "+919000000001", "Hi"),
            SubmitOutcome::Unreachable(_)
        ));
    }
}
