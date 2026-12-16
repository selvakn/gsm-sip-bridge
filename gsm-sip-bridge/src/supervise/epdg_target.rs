//! Which ePDG address a VoWiFi line's tunnel runs to, and moving it off one
//! that has stopped answering IKE (#278).
//!
//! The address is resolved when the line starts and written into the line's
//! swanctl connection file as `remote_addrs`. Until #278 that was the end of
//! it: on 2026-12-15 Jio's DNS handed out an ePDG that never answered
//! `IKE_SA_INIT`, charon retried it for 7.5 hours, and only a container
//! restart (which resolved the name again) brought the line back.
//!
//! Now, when the supervisor declares a half-open IKE_SA stuck (the ePDG has
//! said nothing for [`super::line_supervisor::HALF_OPEN_STUCK_AFTER`]), it
//! calls [`EpdgTarget::after_silence`] between the terminate and the
//! re-initiate. That resolves the name again and moves the line to an address
//! that has not gone silent, preferring ones never tried, then the one that
//! went silent longest ago. A configured `[vowifi].epdg_ip` pins the address
//! and is never moved.
//!
//! Everything here is a pure decision over its inputs; the engine does the DNS
//! lookup, the file write and the reload.

use super::runner::CommandRunner;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// The placeholder the connection template uses for the ePDG address. The
/// line's connection file is kept with it unsubstituted, so the address can be
/// changed without rendering the rest again.
pub const EPDG_IP_PLACEHOLDER: &str = "@EPDG_IP@";

/// The result of resolving a line's ePDG at start-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEpdg {
    /// Every distinct address the name gave, in resolver order; never empty.
    /// One address, and no name, when `[vowifi].epdg_ip` set it.
    pub addrs: Vec<String>,
    /// The name to resolve again on a move; `None` when the address was
    /// configured, which pins it.
    pub fqdn: Option<String>,
}

impl ResolvedEpdg {
    /// The address the line starts on: the first, as `dig +short | head -1`
    /// picked before the move to getaddrinfo (specs/033).
    pub fn first(&self) -> &str {
        &self.addrs[0]
    }
}

/// The ePDG name for a PLMN, or the configured override.
fn epdg_fqdn(fqdn_override: &str, mcc: &str, mnc: &str) -> String {
    if fqdn_override.is_empty() {
        format!("epdg.epc.mnc{mnc}.mcc{mcc}.pub.3gppnetwork.org")
    } else {
        fqdn_override.to_string()
    }
}

/// Distinct addresses in the order given. getaddrinfo returns each address
/// once per socket type, so the same A record arrives two or three times.
fn distinct(addrs: Vec<Ipv4Addr>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in addrs.into_iter().map(|a| a.to_string()) {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

/// Resolves a line's ePDG: the configured `[vowifi].epdg_ip` if set, else
/// every A record of the configured `[vowifi].epdg_fqdn` or of the PLMN's
/// 3GPP name. `None` when there is no address at all.
pub fn resolve_epdg(
    runner: &dyn CommandRunner,
    fqdn_override: &str,
    ip_override: Option<&str>,
    mcc: &str,
    mnc: &str,
) -> Option<ResolvedEpdg> {
    if let Some(ip) = ip_override.filter(|ip| !ip.is_empty()) {
        return Some(ResolvedEpdg {
            addrs: vec![ip.to_string()],
            fqdn: None,
        });
    }
    let fqdn = epdg_fqdn(fqdn_override, mcc, mnc);
    let addrs = distinct(runner.resolve_host(&fqdn).ok()?);
    (!addrs.is_empty()).then_some(ResolvedEpdg {
        addrs,
        fqdn: Some(fqdn),
    })
}

/// What [`EpdgTarget::after_silence`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rotation {
    /// The line now runs to `to`; its connection file must be rewritten and
    /// reloaded before the re-initiate.
    Moved { from: String, to: String },
    /// `[vowifi].epdg_ip` set the address, so it stays.
    Pinned,
    /// The name gives no address but the silent one, so it is tried again.
    NoAlternative,
}

/// One line's ePDG address and what it knows about the others.
#[derive(Debug, Clone)]
pub struct EpdgTarget {
    /// The address the connection file names.
    current: String,
    /// The name to resolve again; `None` pins `current`.
    fqdn: Option<String>,
    /// The addresses the name gave the last time it resolved, in resolver
    /// order. Kept for when a later lookup fails.
    known: Vec<String>,
    /// Addresses that went silent, each with the sequence number of that
    /// silence, so the least recent can be tried first.
    silenced: Vec<(String, u64)>,
    silences: u64,
    /// The line's connection file.
    conf_path: PathBuf,
    /// Its contents with [`EPDG_IP_PLACEHOLDER`] left in.
    conf: String,
    /// Set when a move could not be confirmed against charon, so `current`
    /// may not be what charon runs to; every initiate waits until charon
    /// answers again.
    unconfirmed: bool,
}

impl EpdgTarget {
    /// `conf` is the line's rendered connection file with
    /// [`EPDG_IP_PLACEHOLDER`] still in it.
    pub fn new(resolved: ResolvedEpdg, conf_path: PathBuf, conf: String) -> Self {
        Self {
            current: resolved.first().to_string(),
            fqdn: resolved.fqdn,
            known: resolved.addrs,
            silenced: Vec::new(),
            silences: 0,
            conf_path,
            conf,
            unconfirmed: false,
        }
    }

    pub fn current(&self) -> &str {
        &self.current
    }

    /// The name to resolve again before [`Self::after_silence`]; `None` when
    /// the address is pinned.
    pub fn fqdn(&self) -> Option<&str> {
        self.fqdn.as_deref()
    }

    pub fn conf_path(&self) -> &Path {
        &self.conf_path
    }

    /// The connection file for the current address.
    pub fn conf_for_current(&self) -> String {
        self.conf.replace(EPDG_IP_PLACEHOLDER, &self.current)
    }

    /// Records that the current address stopped answering and picks the next
    /// one. `fresh` is the name resolved again just now; `None` (or no
    /// address) when that failed, in which case the addresses from the last
    /// lookup are used.
    ///
    /// Picks, in resolver order, the first address that has not gone silent;
    /// failing that, the one that went silent longest ago. The address that
    /// has just gone silent is picked only when the name gives no other.
    pub fn after_silence(&mut self, fresh: Option<Vec<Ipv4Addr>>) -> Rotation {
        if self.fqdn.is_none() {
            return Rotation::Pinned;
        }
        let from = self.current.clone();
        self.silences += 1;
        self.silenced.retain(|(a, _)| *a != from);
        self.silenced.push((from.clone(), self.silences));

        if let Some(fresh) = fresh.map(distinct).filter(|f| !f.is_empty()) {
            self.known = fresh;
        }
        // An address the name no longer gives is forgotten, so the list stays
        // as short as the name's.
        let known = &self.known;
        self.silenced
            .retain(|(a, _)| known.contains(a) || *a == from);

        let silenced_at = |addr: &str| {
            self.silenced
                .iter()
                .find(|(a, _)| a == addr)
                .map(|(_, at)| *at)
        };
        let never_silent = self.known.iter().find(|a| silenced_at(a).is_none());
        let least_recent = self
            .known
            .iter()
            .filter(|a| **a != from)
            .min_by_key(|a| silenced_at(a));
        match never_silent.or(least_recent) {
            Some(to) => {
                self.current = to.clone();
                Rotation::Moved {
                    from,
                    to: to.clone(),
                }
            }
            None => Rotation::NoAlternative,
        }
    }

    /// Puts the line back on `addr` after a move could not be applied (the
    /// file could not be written, or charon did not load it), so `current`
    /// still names what charon runs to.
    pub fn revert_to(&mut self, addr: &str) {
        self.current = addr.to_string();
    }

    /// Whether charon has to be asked which address it has before the next
    /// initiate.
    pub fn unconfirmed(&self) -> bool {
        self.unconfirmed
    }

    pub fn set_unconfirmed(&mut self, unconfirmed: bool) {
        self.unconfirmed = unconfirmed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::runner::MockCommandRunner;

    const FQDN: &str = "epdg.epc.mnc874.mcc405.pub.3gppnetwork.org";

    fn ip(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(192, 0, 2, last)
    }

    fn target(addrs: &[u8]) -> EpdgTarget {
        EpdgTarget::new(
            ResolvedEpdg {
                addrs: addrs.iter().map(|a| ip(*a).to_string()).collect(),
                fqdn: Some(FQDN.to_string()),
            },
            PathBuf::from("/etc/swanctl/conf.d/epdg-0.conf"),
            format!("remote_addrs = {EPDG_IP_PLACEHOLDER}\n"),
        )
    }

    fn moved(from: u8, to: u8) -> Rotation {
        Rotation::Moved {
            from: ip(from).to_string(),
            to: ip(to).to_string(),
        }
    }

    #[test]
    fn explicit_ip_override_short_circuits_before_dns() {
        let runner = MockCommandRunner::new();
        // No resolve_host seeding at all — the override must win regardless.
        let got = resolve_epdg(&runner, "", Some("198.51.100.7"), "404", "10").unwrap();
        assert_eq!(got.first(), "198.51.100.7");
        assert_eq!(got.fqdn, None, "a configured address is pinned");
    }

    #[test]
    fn empty_ip_override_falls_through_to_fqdn_override_resolution() {
        let runner = MockCommandRunner::new();
        runner.set_resolve_host(
            "epdg.example.net",
            vec![Ipv4Addr::new(203, 0, 113, 5), Ipv4Addr::new(203, 0, 113, 6)],
        );
        let got = resolve_epdg(&runner, "epdg.example.net", Some(""), "404", "10").unwrap();
        // First A record, matching the old `dig +short | first line`.
        assert_eq!(got.first(), "203.0.113.5");
        assert_eq!(got.addrs, vec!["203.0.113.5", "203.0.113.6"]);
        assert_eq!(got.fqdn.as_deref(), Some("epdg.example.net"));
    }

    #[test]
    fn derived_fqdn_is_resolved_when_no_overrides() {
        let runner = MockCommandRunner::new();
        runner.set_resolve_host(
            "epdg.epc.mnc10.mcc404.pub.3gppnetwork.org",
            vec![Ipv4Addr::new(192, 0, 2, 42)],
        );
        let got = resolve_epdg(&runner, "", None, "404", "10").unwrap();
        assert_eq!(got.first(), "192.0.2.42");
    }

    #[test]
    fn no_a_record_yields_none() {
        let runner = MockCommandRunner::new();
        // Host unseeded → empty address list → unresolved.
        assert_eq!(
            resolve_epdg(&runner, "unresolvable.example", None, "404", "10"),
            None
        );
    }

    #[test]
    fn an_address_repeated_per_socket_type_is_listed_once() {
        // getaddrinfo answers once per socket type (stream, datagram, raw).
        let runner = MockCommandRunner::new();
        runner.set_resolve_host(FQDN, vec![ip(1), ip(1), ip(1), ip(2), ip(2), ip(2)]);
        let got = resolve_epdg(&runner, FQDN, None, "405", "874").unwrap();
        assert_eq!(got.addrs, vec!["192.0.2.1", "192.0.2.2"]);
    }

    #[test]
    fn the_connection_file_names_the_current_address() {
        let mut t = target(&[1, 2]);
        assert_eq!(t.conf_for_current(), "remote_addrs = 192.0.2.1\n");
        t.after_silence(None);
        assert_eq!(t.conf_for_current(), "remote_addrs = 192.0.2.2\n");
    }

    #[test]
    fn the_2026_12_15_outage_moves_to_the_address_dns_now_gives() {
        // #278: started on .243, which never answered; DNS has since moved to .250.
        let mut t = target(&[243]);
        assert_eq!(t.after_silence(Some(vec![ip(250)])), moved(243, 250));
        assert_eq!(t.current(), "192.0.2.250");
    }

    #[test]
    fn a_silent_address_is_skipped_for_another_the_name_gives() {
        let mut t = target(&[1, 2, 3]);
        assert_eq!(
            t.after_silence(Some(vec![ip(1), ip(2), ip(3)])),
            moved(1, 2)
        );
        assert_eq!(
            t.after_silence(Some(vec![ip(1), ip(2), ip(3)])),
            moved(2, 3)
        );
    }

    #[test]
    fn once_every_address_has_gone_silent_the_least_recent_is_tried_again() {
        let mut t = target(&[1, 2, 3]);
        let all = || Some(vec![ip(1), ip(2), ip(3)]);
        t.after_silence(all()); // 1 → 2
        t.after_silence(all()); // 2 → 3
        assert_eq!(t.after_silence(all()), moved(3, 1));
        assert_eq!(t.after_silence(all()), moved(1, 2));
    }

    #[test]
    fn a_failed_lookup_rotates_over_the_addresses_last_known() {
        let mut t = target(&[1, 2]);
        assert_eq!(t.after_silence(None), moved(1, 2));
        assert_eq!(t.after_silence(Some(Vec::new())), moved(2, 1));
    }

    #[test]
    fn a_name_with_one_address_stays_on_it() {
        let mut t = target(&[1]);
        assert_eq!(t.after_silence(Some(vec![ip(1)])), Rotation::NoAlternative);
        assert_eq!(t.current(), "192.0.2.1");
    }

    #[test]
    fn a_configured_address_is_never_moved() {
        let mut t = EpdgTarget::new(
            ResolvedEpdg {
                addrs: vec!["198.51.100.7".to_string()],
                fqdn: None,
            },
            PathBuf::from("/x"),
            String::new(),
        );
        assert_eq!(t.after_silence(Some(vec![ip(9)])), Rotation::Pinned);
        assert_eq!(t.current(), "198.51.100.7");
    }

    #[test]
    fn an_address_the_name_no_longer_gives_is_not_returned_to() {
        let mut t = target(&[1, 2]);
        t.after_silence(Some(vec![ip(1), ip(2)])); // 1 → 2
                                                   // The name now gives 2 and 3 only: 1 is gone, 3 is new.
        assert_eq!(t.after_silence(Some(vec![ip(2), ip(3)])), moved(2, 3));
        assert_eq!(t.after_silence(Some(vec![ip(2), ip(3)])), moved(3, 2));
    }

    #[test]
    fn a_reverted_move_leaves_the_address_charon_runs_to() {
        let mut t = target(&[1, 2]);
        t.after_silence(None);
        t.revert_to("192.0.2.1");
        assert_eq!(t.current(), "192.0.2.1");
        assert_eq!(t.conf_for_current(), "remote_addrs = 192.0.2.1\n");
    }
}
