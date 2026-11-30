//! `Call::remote_direction` against a real linked PJSIP and a real answered
//! call (specs/166 D8): the remote party holds the call and resumes it, and
//! the direction this side reads follows.
//!
//! PJSUA is a process-wide singleton, so the remote party is a *child
//! process* of this test binary (`peer_entry`, selected by `RD_ROLE`), as in
//! `passthrough_hooks.rs`.
#![cfg(feature = "pjsip-linked")]

use pjsua_safe::{
    Account, Call, CallState, Endpoint, EndpointConfig, RemoteDirection, TransportType,
};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const PARENT_PORT: u16 = 15090;
const PEER_PORT: u16 = 15091;

fn ep_config(local_port: u16) -> EndpointConfig {
    EndpointConfig {
        transport: TransportType::Udp,
        local_port,
        tls_verify: false,
        clock_rate: 8000,
        jb_init_ms: 20,
        jb_min_pre: 1,
        jb_max_ms: 40,
        vad_enabled: false,
        tx_level: 1.0,
        snd_rec_latency_ms: 150,
        snd_play_latency_ms: 150,
        public_addr: None,
        required_calls: 0,
    }
}

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if let Some(v) = f() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

/// The remote party: answers one call, then holds or resumes it on command.
#[test]
fn peer_entry() {
    let Ok(role) = std::env::var("RD_ROLE") else {
        return;
    };
    let ep = Endpoint::create(ep_config(PEER_PORT)).expect("peer endpoint");
    ep.set_null_sound_device().unwrap();
    let _acc = Account::local(&ep, &format!("sip:{role}@127.0.0.1:{PEER_PORT}"), &role).unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    println!("PEER|ready");
    let mut call: Option<Call> = None;
    loop {
        if call.is_none() {
            if let Some((_, call_id, _)) = ep.poll_incoming_call() {
                let mut c = Call::from_id(call_id, CallState::Incoming);
                c.answer(200).unwrap();
                call = Some(c);
                println!("PEER|answered");
            }
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(cmd) => match (cmd.as_str(), call.as_ref().map(Call::call_id)) {
                ("hold", Some(id)) => println!("PEER|hold {}", ep.hold_call(id).is_ok()),
                ("unhold", Some(id)) => println!("PEER|unhold {}", ep.unhold_call(id).is_ok()),
                ("quit", _) => break,
                _ => {}
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

struct Peer {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
}

impl Peer {
    fn spawn() -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "peer_entry", "--nocapture", "--test-threads=1"])
            .env("RD_ROLE", "phone")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn peer");
        let stdin = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some((_, rest)) = line.split_once("PEER|") {
                    if tx.send(rest.to_string()).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, cmd: &str) {
        writeln!(self.stdin, "{cmd}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn expect(&mut self, prefix: &str) -> String {
        wait_for(prefix, 10, || {
            self.lines
                .recv_timeout(Duration::from_millis(100))
                .ok()
                .filter(|l| l.starts_with(prefix))
        })
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn remote_direction_follows_a_hold_and_unhold() {
    if std::env::var("RD_ROLE").is_ok() {
        return;
    }
    let mut peer = Peer::spawn();
    peer.expect("ready");
    let ep = Endpoint::create(ep_config(PARENT_PORT)).expect("endpoint");
    ep.set_null_sound_device().unwrap();
    let acc = Account::local(
        &ep,
        &format!("sip:agent-b@127.0.0.1:{PARENT_PORT}"),
        "agent-b",
    )
    .unwrap();
    let mut call = Call::make(&acc, &format!("sip:phone@127.0.0.1:{PEER_PORT}"), None, &[])
        .expect("place the call");
    peer.expect("answered");
    wait_for("the call to connect", 10, || {
        (call.poll_state() == CallState::Confirmed).then_some(())
    });
    wait_for("sendrecv", 10, || {
        (call.remote_direction() == Some(RemoteDirection::SendRecv)).then_some(())
    });

    peer.send("hold");
    assert_eq!(peer.expect("hold"), "hold true");
    wait_for("the phone's hold to be seen", 10, || {
        call.remote_direction()
            .filter(|d| matches!(d, RemoteDirection::SendOnly | RemoteDirection::Inactive))
    });

    peer.send("unhold");
    assert_eq!(peer.expect("unhold"), "unhold true");
    wait_for("the phone's resume to be seen", 10, || {
        (call.remote_direction() == Some(RemoteDirection::SendRecv)).then_some(())
    });

    let _ = call.hangup();
    peer.send("quit");
}
