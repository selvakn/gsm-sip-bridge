use thiserror::Error;

#[derive(Error, Debug)]
pub enum BridgeError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("SIP error: {0}")]
    Sip(String),
    #[error("audio error: {0}")]
    Audio(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("metrics error: {0}")]
    Metrics(String),
    #[error("discovery error: {0}")]
    Discovery(String),
    #[error("SMS error: {0}")]
    Sms(String),
    #[error("IMS error: {0}")]
    Ims(String),
    /// A card-reader SIM that the bridge cannot reach right now: reset by
    /// another program, pulled, unpowered, its reader gone, or pcscd itself
    /// down (#233). Built only by the PC/SC transport
    /// (`modules::pcsc_card::pcsc_failure` and `PcscTransport::connect`), so
    /// it never describes a modem line or an answer from the card itself.
    ///
    /// Recognise it with [`BridgeError::is_card_unreachable`], never by its
    /// text. The text keeps the `IMS error:` prefix and adds no word the
    /// existing text classifiers (`map_registration_error`,
    /// `classify_register_failure`) look for, so they classify it exactly as
    /// they did the untyped error it replaces.
    #[error("IMS error: SIM card unreachable: {0}")]
    CardUnreachable(String),
    /// A freshly opened modem AT port that did not complete its sync within
    /// the port's timeout (#237): the modem does not answer, or answers
    /// nothing the sync can prove is its own reply. Built only by
    /// `AtCommander::start_worker` (open and reopen), so it never describes a
    /// command that failed on a channel already in step.
    ///
    /// Recognise it with [`BridgeError::is_port_out_of_step`], never by its
    /// text. The open-retry loops use it to stop retrying: they wait out
    /// another holder of the port, not a modem that does not answer. The
    /// text keeps `discovery error:` and contains `AT command timeout`, so
    /// the `contains("timeout")` classifiers (`map_registration_error`,
    /// `modules::worker`, `gsm_echo`) read it as the timeout it is, and it
    /// does not contain `AT+CSIM failed`, so `sim_recovery` does not count it
    /// as a SIM fault.
    #[error("discovery error: AT command timeout: {0}")]
    PortOutOfStep(String),
    /// A modem AT port whose device open did not return within its bound, or
    /// that still has such an open outstanding in this process (#239): the
    /// device is attached but its `open(2)` does not return: the USB control
    /// transfer that raises DTR on open cannot be cancelled on the silent
    /// device, or the open waits for the tty's lock held by a close stuck the
    /// same way. Built only by
    /// `AtCommander::open_session_with`.
    ///
    /// The same failure as [`BridgeError::PortOutOfStep`] for every caller:
    /// [`BridgeError::is_port_out_of_step`] is true for it, so the open-retry
    /// loops do not retry it, and its text is the same, so the text
    /// classifiers read it as a timeout. It is a variant of its own only for
    /// discovery, whose probes have always counted a hung open as a probe
    /// timeout toward the port's quarantine (specs/030), and a port that opens
    /// but does not answer as not AT-capable; recognise it with
    /// [`BridgeError::is_port_open_stalled`].
    #[error("discovery error: AT command timeout: {0}")]
    PortOpenStalled(String),
    /// A modem AT port whose device node does not exist (`ENOENT`): the modem
    /// is unplugged, or its USB interface is being re-enumerated
    /// (specs/170). Built only by `AtCommander::open_session_deciding`.
    ///
    /// Recognise it with [`BridgeError::is_sim_out_of_reach`], never by its
    /// text. The text is exactly that of the `Discovery` error it replaces
    /// (`failed to open serial <port>: No such file or directory`), so
    /// `supervise::agent_exit` and every other text classifier read it as
    /// before, and the open-retry loops still wait it out at registration.
    #[error("discovery error: {0}")]
    PortMissing(String),
    /// A modem AT port held by another process: its `flock` or `TIOCEXCL`
    /// could not be taken (specs/170). Built only by
    /// `AtCommander::open_session_deciding`. The text is exactly that of the
    /// `Discovery` error it replaces, and the open-retry loops still wait it
    /// out (`vowifi-usim-bridge` mid-EAP holds the port for seconds).
    #[error("discovery error: {0}")]
    PortBusy(String),
    /// A modem AT port whose lock is held by this very process: an AT worker
    /// whose owner let go of it is stuck in `read(2)` past every bound a
    /// worker's command can take, and keeps the port and its `flock` until
    /// the process exits (`modules::at_worker`, #261). Built only by
    /// `AtCommander::open_session_deciding`, from a lock failure that would
    /// otherwise be [`BridgeError::PortBusy`].
    ///
    /// Waiting cannot free the port, so [`BridgeError::is_port_out_of_step`]
    /// is true for it and no open-retry loop waits it out, and it is not
    /// [`BridgeError::is_sim_out_of_reach`]. The agent exits when a
    /// registration meets it, so the supervisor restarts the line. Recognise
    /// it with [`BridgeError::is_port_stranded`].
    #[error("discovery error: {0}")]
    PortStranded(String),
    /// A modem whose port answers but whose SIM is not ready: `AT+CPIN?`
    /// reports anything but `READY`, or answers with an error (SIM busy or
    /// not inserted, typically for a few seconds after the modem has been
    /// re-attached). Built only by `ims::open_card_for_reauth`, the
    /// background opener of a refresh's re-authentication (specs/170), so
    /// the initial registration and `AT+CSIM failed`, which the supervisor
    /// counts as a SIM fault, are unchanged.
    #[error("discovery error: {0}")]
    SimNotReady(String),
    /// An I/O failure that is not attributable to a more specific subsystem.
    ///
    /// This variant exists because `From<std::io::Error>` used to map *every*
    /// I/O error to [`BridgeError::Config`]. A serial port that vanished
    /// mid-call, a socket that refused a connection, and a log file that
    /// could not be written were all reported to the operator as
    /// "configuration error: ..." — pointing at config.toml, which was fine.
    ///
    /// The source is retained rather than stringified, so a caller that cares
    /// can still match on [`std::io::ErrorKind`] instead of parsing a message.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<rusqlite::Error> for BridgeError {
    fn from(e: rusqlite::Error) -> Self {
        BridgeError::Store(e.to_string())
    }
}

impl From<toml::de::Error> for BridgeError {
    fn from(e: toml::de::Error) -> Self {
        BridgeError::Config(e.to_string())
    }
}

impl BridgeError {
    /// Whether this is a card-reader SIM the bridge cannot reach right now
    /// (#233), rather than a failure the card or the network reported.
    pub fn is_card_unreachable(&self) -> bool {
        matches!(self, BridgeError::CardUnreachable(_))
    }

    /// Whether this is a modem port that waiting will not free: its sync on
    /// open failed (#237), its device open did not return (#239), or a stuck
    /// worker of this process holds it (#261). The modem is not answering, or
    /// the lock is our own, rather than held for a while by another program,
    /// so an open-retry loop must not retry it.
    pub fn is_port_out_of_step(&self) -> bool {
        matches!(
            self,
            BridgeError::PortOutOfStep(_)
                | BridgeError::PortOpenStalled(_)
                | BridgeError::PortStranded(_)
        )
    }

    /// Whether a modem port is held by a stuck AT worker of this process
    /// (#261): nothing short of restarting the process frees it.
    pub fn is_port_stranded(&self) -> bool {
        matches!(self, BridgeError::PortStranded(_))
    }

    /// Whether this is a modem port whose device open did not return in time
    /// (#239), as opposed to one that opened but failed its sync.
    pub fn is_port_open_stalled(&self) -> bool {
        matches!(self, BridgeError::PortOpenStalled(_))
    }

    /// Whether the line's SIM could not be reached at all, on either kind of
    /// line (specs/170): a card-reader SIM that is unreachable (#233), or a
    /// modem whose port is missing, busy, stalled on open or out of step, or
    /// whose SIM is not ready. An answer from the SIM itself, and a reply out
    /// of step on a channel that was in step, are not.
    ///
    /// A challenged refresh that meets it keeps the registration and waits
    /// for the SIM. On a card-reader line it is true for exactly the errors
    /// [`BridgeError::is_card_unreachable`] is true for, because a reader's
    /// SIM access never opens a serial port.
    pub fn is_sim_out_of_reach(&self) -> bool {
        matches!(
            self,
            BridgeError::CardUnreachable(_)
                | BridgeError::PortMissing(_)
                | BridgeError::PortBusy(_)
                | BridgeError::PortOpenStalled(_)
                | BridgeError::PortOutOfStep(_)
                | BridgeError::SimNotReady(_)
        )
    }
}

pub type BridgeResult<T> = Result<T, BridgeError>;

#[cfg(test)]
mod tests {
    use super::*;

    /// #261: a port held by a stuck worker of this process is not retried by
    /// any open-retry loop, and is not a SIM to wait for.
    #[test]
    fn a_stranded_port_is_not_retried_and_not_waited_for() {
        let e = BridgeError::PortStranded("failed to open serial /dev/ttyUSB0: stuck".into());
        assert!(e.is_port_stranded());
        assert!(e.is_port_out_of_step());
        assert!(!e.is_sim_out_of_reach());
        assert!(!e.is_card_unreachable());
        assert!(!BridgeError::PortBusy("x".into()).is_port_stranded());
        assert!(!BridgeError::PortOutOfStep("x".into()).is_port_stranded());
    }

    /// The regression this encodes: an I/O failure must not tell the operator
    /// their configuration is wrong.
    #[test]
    fn an_io_error_is_reported_as_io_not_as_a_configuration_problem() {
        let e: BridgeError =
            std::io::Error::new(std::io::ErrorKind::NotFound, "/dev/ttyUSB2: No such device")
                .into();

        let msg = e.to_string();
        assert!(msg.starts_with("I/O error:"), "got: {msg}");
        assert!(
            !msg.contains("configuration"),
            "an absent serial device is not a config error: {msg}"
        );
    }

    /// The source is preserved, so a caller can still branch on the kind.
    #[test]
    fn the_io_error_kind_survives_the_conversion() {
        let e: BridgeError =
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied").into();

        match e {
            BridgeError::Io(inner) => {
                assert_eq!(inner.kind(), std::io::ErrorKind::PermissionDenied)
            }
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn an_unreachable_card_keeps_the_ims_prefix_and_is_typed() {
        let e = BridgeError::CardUnreachable("x".to_string());
        assert_eq!(e.to_string(), "IMS error: SIM card unreachable: x");
        assert!(e.is_card_unreachable());
        assert!(!BridgeError::Ims("SIM card unreachable: x".to_string()).is_card_unreachable());
    }

    /// #239: a port whose open stalled is out of step for every caller, reads
    /// the same to every text classifier, and only discovery tells it apart.
    #[test]
    fn a_stalled_open_is_out_of_step_and_reads_the_same() {
        let stalled = BridgeError::PortOpenStalled("x".into());
        let unsynced = BridgeError::PortOutOfStep("x".into());
        assert!(stalled.is_port_out_of_step());
        assert_eq!(stalled.to_string(), unsynced.to_string());
        assert!(stalled.is_port_open_stalled());
        assert!(!unsynced.is_port_open_stalled());
        assert!(!BridgeError::Discovery("x".into()).is_port_open_stalled());
    }

    /// FR-008: a port that failed its sync reads as a timeout to every
    /// existing text classifier, and never as a SIM fault.
    #[test]
    fn port_out_of_step_reads_as_a_timeout_to_every_classifier() {
        let e = BridgeError::PortOutOfStep("x".into());
        assert_eq!(e.to_string(), "discovery error: AT command timeout: x");
        assert!(e.is_port_out_of_step());
        assert!(!BridgeError::Discovery("x".into()).is_port_out_of_step());
        assert_eq!(
            crate::ims::session::map_registration_error(&e),
            crate::control::protocol::RegistrationStatus::Timeout
        );
        assert!(!crate::supervise::sim_recovery::has_csim_failure(
            &e.to_string()
        ));
        // `modules/worker.rs` and `bin/gsm_echo.rs` test exactly this.
        assert!(e.to_string().contains("timeout"));
    }

    /// specs/170: a modem whose port is missing or busy, or whose SIM is not
    /// ready, is out of reach like a card-reader SIM, and nothing else is.
    #[test]
    fn a_sim_out_of_reach_is_told_by_type_on_either_kind_of_line() {
        let out_of_reach = [
            BridgeError::CardUnreachable("x".into()),
            BridgeError::PortMissing("x".into()),
            BridgeError::PortBusy("x".into()),
            BridgeError::PortOpenStalled("x".into()),
            BridgeError::PortOutOfStep("x".into()),
            BridgeError::SimNotReady("x".into()),
        ];
        for e in &out_of_reach {
            assert!(e.is_sim_out_of_reach(), "{e:?}");
        }
        for e in [
            BridgeError::Discovery("failed to open serial /dev/ttyUSB0: x".into()),
            BridgeError::Ims("AT+CSIM failed: 0".into()),
            BridgeError::Ims("unexpected +CSIM reply: []".into()),
            BridgeError::Ims("SIM card unreachable: x".into()),
        ] {
            assert!(!e.is_sim_out_of_reach(), "{e:?}");
        }
    }

    /// specs/170: the card-reader-only predicates do not see a modem's
    /// failures, and the open-retry loops still wait out a missing or busy
    /// port (they decline only a port that is out of step).
    #[test]
    fn modem_out_of_reach_is_neither_card_unreachable_nor_out_of_step() {
        for e in [
            BridgeError::PortMissing("x".into()),
            BridgeError::PortBusy("x".into()),
            BridgeError::SimNotReady("x".into()),
        ] {
            assert!(!e.is_card_unreachable(), "{e:?}");
            assert!(!e.is_port_out_of_step(), "{e:?}");
        }
    }

    /// specs/170: a missing or busy port reads exactly as the `Discovery` it
    /// replaces to every text classifier, and a SIM that is not ready reads
    /// as neither an authentication failure, a timeout nor a SIM fault.
    #[test]
    fn modem_out_of_reach_reads_as_before_to_every_classifier() {
        use crate::ims::session::map_registration_error;
        let missing = "failed to open serial /dev/ttyUSB0: No such file or directory";
        let busy =
            "failed to open serial /dev/ttyUSB0: Unable to acquire exclusive lock on serial port";
        for (typed, untyped) in [
            (
                BridgeError::PortMissing(missing.into()),
                BridgeError::Discovery(missing.into()),
            ),
            (
                BridgeError::PortBusy(busy.into()),
                BridgeError::Discovery(busy.into()),
            ),
        ] {
            assert_eq!(typed.to_string(), untyped.to_string());
            assert_eq!(
                map_registration_error(&typed),
                map_registration_error(&untyped)
            );
        }
        let not_ready = BridgeError::SimNotReady("the modem's SIM is not ready: SIM busy".into());
        assert_eq!(
            not_ready.to_string(),
            "discovery error: the modem's SIM is not ready: SIM busy"
        );
        assert_eq!(
            map_registration_error(&not_ready),
            map_registration_error(&BridgeError::Discovery("x".into()))
        );
        assert!(!crate::supervise::sim_recovery::has_csim_failure(
            &not_ready.to_string()
        ));
        // #261: reads as the busy lock it replaces.
        let stranded = BridgeError::PortStranded(
            "failed to open serial /dev/ttyUSB0: an AT worker of this process is stuck on the \
             port and holds its lock; this line needs to be restarted"
                .into(),
        );
        assert_eq!(
            map_registration_error(&stranded),
            map_registration_error(&BridgeError::Discovery(busy.into()))
        );
        assert!(!crate::supervise::sim_recovery::has_csim_failure(
            &stranded.to_string()
        ));
    }

    /// A genuine config parse failure still reports as one.
    #[test]
    fn a_toml_parse_failure_is_still_a_configuration_error() {
        let e: BridgeError = toml::from_str::<toml::Value>("not = = toml")
            .unwrap_err()
            .into();
        assert!(e.to_string().starts_with("configuration error:"));
    }
}
