//! Multi-modem VoLTE line resolution (specs/018-volte-multi-modem,
//! specs/020-volte-line-netns): which discovered modems become host-side LTE
//! bridge lines, and each line's per-line-derived ports, namespace, veth
//! identifiers and PDN/P-CSCF settings. The LTE counterpart to
//! [`crate::vowifi::discovery`], and now shaped much more like it: every line
//! gets its own network namespace and veth pair, derived the same way
//! [`crate::vowifi::discovery`] derives its own — on a distinct (`volte`-
//! prefixed) base so the two subsystems' identifiers can never collide
//! (specs/020-volte-line-netns FR-004a) — alongside the loopback port trio
//! (the carrier half's status listener, the carrier↔telephony leg, and the
//! control channel) that predates it and still applies for the single-line
//! diagnostic path, which has no namespace (research.md R7).
//!
//! Resolution is a pure function over [`ProbedModem`]s (from the shared
//! [`crate::modules::discovery`] scan) and the `[volte]` base config, so the
//! whole role/port/namespace/settings derivation is unit-testable without a
//! modem.

use crate::config::{VolteConfig, VolteLineOverride};
use crate::line::resources::{self, shift_ipv4};
use crate::line::FailedLine;
use crate::modules::discovery::ProbedModem;
use crate::volte::bridge::{LOOPBACK_CONTROL_PORT, LOOPBACK_SIP_PORT, LOOPBACK_STATUS_PORT};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Port spacing between consecutive lines' loopback trios. Each line owns a
/// contiguous block of this many ports starting at its base; a stride of 4
/// leaves the three used ports (sip-leg / control / status) plus one spare,
/// so the blocks never overlap and there is headroom to add a fourth port
/// later without re-spacing everything.
pub const LINE_PORT_STRIDE: u16 = 4;

/// Loopback SIP-leg port for line `index` — line 0 is [`LOOPBACK_SIP_PORT`],
/// later lines step by [`LINE_PORT_STRIDE`].
pub fn sip_leg_port(index: u32) -> u16 {
    resources::strided_port(LOOPBACK_SIP_PORT, index, LINE_PORT_STRIDE)
}

/// Loopback control port for line `index` — line 0 is
/// [`LOOPBACK_CONTROL_PORT`].
pub fn control_port(index: u32) -> u16 {
    resources::strided_port(LOOPBACK_CONTROL_PORT, index, LINE_PORT_STRIDE)
}

/// Loopback registration-status port for line `index` — line 0 is
/// [`LOOPBACK_STATUS_PORT`].
pub fn status_port(index: u32) -> u16 {
    resources::strided_port(LOOPBACK_STATUS_PORT, index, LINE_PORT_STRIDE)
}

/// One resolved host-side LTE line — the LTE analogue of
/// [`crate::vowifi::discovery::ResolvedLine`]. Everything the bridge needs to
/// attach this modem's PDN, register over it, and join its two loopback
/// halves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVolteLine {
    pub index: u32,
    pub card_id: String,
    pub modem_port: PathBuf,
    pub cid: u8,
    pub apn: String,
    /// Explicitly-configured P-CSCF address for this line (`None` = fall back
    /// to the ePDG capture at runtime, as the single-line path already does).
    pub pcscf: Option<String>,
    /// Host data interface bound to this line's IMS PDN (`""` = manage the
    /// PDN only, skip host interface configuration — the base behaviour).
    pub iface: String,
    pub msisdn: Option<String>,
    /// specs/168-line-did: `[[volte.line]].did`, if set.
    pub did: Option<String>,
    /// `[[volte.line]].reg_rejected_cooldown_sec`, if this line's override
    /// set one; `None` falls back to `[volte]`'s value at runtime.
    pub reg_rejected_cooldown_sec: Option<u64>,
    /// `[[volte.line]].call_waiting` / `.propagate_hold`, if this line's
    /// override set them (specs/166); `None` falls back to `[volte]`'s.
    pub call_waiting: Option<bool>,
    pub propagate_hold: Option<bool>,
    pub sip_leg_port: u16,
    pub control_port: u16,
    pub status_port: u16,
    /// This line's network namespace, derived from `[volte].netns` by
    /// [`crate::line::resources::indexed`] — *every* line appends its index,
    /// including line 0, which is the same rule `vowifi::discovery` uses, on
    /// a distinct (`volte`-prefixed) base so the two subsystems' namespaces
    /// can never collide (specs/020-volte-line-netns FR-004a).
    pub netns: String,
    /// Veth end inside `netns` — the carrier agent's side.
    pub veth_carrier_iface: String,
    /// Veth end in the default namespace — the shared telephony half's side.
    pub veth_telephony_iface: String,
    /// `/30` address for the carrier-agent side of the veth link.
    pub veth_carrier_addr: String,
    /// `/30` address for the telephony-half side of the veth link.
    pub veth_telephony_addr: String,
}

/// The resolved LTE line table plus the modems that could not become lines,
/// each with a reason (mirrors [`crate::vowifi::discovery::LineTableResult`]).
#[derive(Debug, Clone, Default)]
pub struct VolteLineTableResult {
    pub lines: Vec<ResolvedVolteLine>,
    pub failed: Vec<FailedLine>,
}

/// Resolves every VoLTE-usable modem into an ordered, bounded line table.
///
/// Unlike VoWiFi there is no audio-capability split: the bridge carries a
/// call as IMS RTP over the LTE PDN, not the modem's ALSA device, so **every**
/// AT-reachable, SIM-ready modem is a candidate line. Candidates are ordered
/// by card id (stable across USB enumeration jitter), capped at
/// `base.max_lines` with the excess reported as `max_lines_exceeded` rather
/// than silently dropped, and each kept modem's per-line settings are derived
/// from the `[volte]` base with any matching `[[volte.line]]` override applied.
pub fn resolve_volte_lines(modems: &[ProbedModem], base: &VolteConfig) -> VolteLineTableResult {
    // Unlike VoWiFi, there is no prior role assignment here, so a `Ready`
    // SIM whose modem exposes no AT port has to be rejected explicitly.
    //
    // A modem an explicit [[volte.line]] override names by modem_serial/
    // modem_port is pinned ahead of every auto-discovered candidate — see
    // `line::select`'s own doc comment for why (an enlarged auto-discovered
    // pool must never bump an operator's explicit pin).
    let candidates = crate::line::select(
        modems,
        base.max_lines,
        crate::line::AtPortRequirement::Required,
        |modem| override_for(modem, &base.line_overrides).is_some(),
    );
    let failed = candidates.failed;

    let lines = candidates
        .kept
        .iter()
        .enumerate()
        .map(|(i, modem)| resolve_one_volte_line(i as u32, modem, base))
        .collect();

    VolteLineTableResult { lines, failed }
}

fn override_for<'a>(
    modem: &ProbedModem,
    overrides: &'a [VolteLineOverride],
) -> Option<&'a VolteLineOverride> {
    overrides.iter().find(|o| {
        o.modem_serial
            .as_deref()
            .is_some_and(|s| s == modem.usb_serial)
            || o.modem_port.as_deref().is_some_and(|p| {
                modem
                    .at_port
                    .as_deref()
                    .is_some_and(|port| port == Path::new(p))
            })
    })
}

fn resolve_one_volte_line(
    index: u32,
    modem: &ProbedModem,
    base: &VolteConfig,
) -> ResolvedVolteLine {
    let over = override_for(modem, &base.line_overrides);
    let cid = over
        .and_then(|o| o.cid)
        .unwrap_or(crate::volte::DEFAULT_IMS_CID);
    let apn = over
        .and_then(|o| o.apn.clone())
        .unwrap_or_else(|| crate::volte::DEFAULT_IMS_APN.to_string());
    let pcscf = over.and_then(|o| o.pcscf.clone());
    // Interface precedence: an explicit per-line override wins, else the
    // interface auto-detected from this modem's own USB device.
    let iface = over
        .and_then(|o| o.iface.clone())
        .or_else(|| modem.net_device.clone())
        .unwrap_or_default();
    let msisdn = over.and_then(|o| o.msisdn.clone());
    let did = over.and_then(|o| o.did.clone());
    let reg_rejected_cooldown_sec = over.and_then(|o| o.reg_rejected_cooldown_sec);
    let call_waiting = over.and_then(|o| o.call_waiting);
    let propagate_hold = over.and_then(|o| o.propagate_hold);

    // Namespace/veth derivation (specs/020-volte-line-netns research.md R4).
    // Isolation is unconditional (FR-004b): there is no "no netns" branch for
    // the single-line case.
    //
    // Index 0 used to keep the *unindexed* base here (`volte`, not `volte0`)
    // for back-compat with the single-line deployments that predated
    // multi-line support, while VoWiFi always suffixed. Two subsystems with
    // two rules for the same derivation, and line 0 — the line most likely to
    // exist — was the one whose names could not be predicted from its index.
    // Now uniform on both sides via `line::resources::indexed`.
    let netns = resources::indexed(&base.netns, index);
    let veth_carrier_iface = resources::indexed(&base.veth_carrier_iface, index);
    let veth_telephony_iface = resources::indexed(&base.veth_telephony_iface, index);
    let step = resources::veth_offset(index);
    let veth_carrier_addr =
        shift_ipv4(&base.veth_carrier_addr, step).unwrap_or_else(|| base.veth_carrier_addr.clone());
    let veth_telephony_addr = shift_ipv4(&base.veth_telephony_addr, step)
        .unwrap_or_else(|| base.veth_telephony_addr.clone());

    ResolvedVolteLine {
        index,
        card_id: modem.card_id.clone(),
        modem_port: modem
            .at_port
            .clone()
            .expect("a Ready line always has a working AT port"),
        cid,
        apn,
        pcscf,
        iface,
        msisdn,
        did,
        reg_rejected_cooldown_sec,
        call_waiting,
        propagate_hold,
        sip_leg_port: sip_leg_port(index),
        control_port: control_port(index),
        status_port: status_port(index),
        netns,
        veth_carrier_iface,
        veth_telephony_iface,
        veth_carrier_addr,
        veth_telephony_addr,
    }
}

/// The on-disk manifest the running bridge writes so `supervise::shutdown`'s
/// cleanup can tear down every line's PDN (each modem's own displaced context
/// is restored) and `volte-status` can query every line's loopback ports —
/// the LTE counterpart to VoWiFi's line-resolution file. Written by the
/// bridge, never by `discover`: the LTE lines are resolved in-process at
/// startup, not by a separate command.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolteLineManifest {
    pub lines: Vec<VolteLineManifestEntry>,
}

/// One line as the cleanup/status consumers need it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolteLineManifestEntry {
    pub index: u32,
    pub card_id: String,
    pub modem_port: String,
    pub cid: u8,
    /// This line's requested APN. Found live to matter more than it looks:
    /// an empty APN here makes `AT+CGDCONT` request the network's *default*
    /// bearer instead of the dedicated IMS one — the network still attaches
    /// and assigns an address, but on the wrong APN (observed:
    /// `www.mnc043.mcc404.gprs` instead of the requested `ims....`), and the
    /// P-CSCF/IMS core is then unreachable from that bearer even though the
    /// interface looks fully configured. Must round-trip through the
    /// manifest for `volte-carrier-agent --line N` to request the right one.
    pub apn: String,
    pub iface: String,
    /// File this line's `attach` recorded its displaced context id in, so
    /// cleanup can `volte-pdn down --restore-cid` it.
    pub restore_cid_path: String,
    pub status_port: u16,
    pub control_port: u16,
    pub sip_leg_port: u16,
    /// This line's network namespace (specs/020-volte-line-netns). Read by
    /// `supervise::shutdown`'s teardown plan so it runs *inside* the
    /// namespace before it is deleted (research.md R6), without re-deriving
    /// it.
    pub netns: String,
    /// This line's carrier-agent-side veth address. Empty means "no netns for
    /// this line" (the single-`--modem` diagnostic path, `volte::bridge`'s
    /// in-process arrangement) — the carrier agent then binds `LOOPBACK`
    /// instead, exactly as before this feature.
    pub veth_carrier_addr: String,
    /// This line's telephony-half-side veth address, for the same reason.
    pub veth_telephony_addr: String,
    /// This line's explicitly-configured P-CSCF (from `[[volte.line]]` or
    /// `[volte].pcscf`), empty if none — `volte-carrier-agent --line N`
    /// resolves it the same way `volte-bridge` always has (an explicit
    /// address wins, else the ePDG capture file), just from this field
    /// instead of re-deriving the override (research.md R7).
    pub pcscf: String,
    /// This line's explicitly-configured MSISDN override (from
    /// `[[volte.line]]` or `[volte].msisdn`), empty if none — used as the
    /// IMS public identity instead of the IMSI-derived default. Must
    /// round-trip through the manifest for the same reason `apn` does: the
    /// split carrier-agent/bridge processes only ever see this line via the
    /// manifest, not the original config.
    pub msisdn: String,
    /// specs/168-line-did: this line's `[[volte.line]].did`, empty if none.
    /// Round-trips for the same reason as `msisdn`; `#[serde(default)]` so a
    /// manifest from an older build still reads (as no DID).
    #[serde(default)]
    pub did: String,
    /// This line's `[[volte.line]].reg_rejected_cooldown_sec` override, if
    /// any — round-trips for the same reason as `msisdn`. `#[serde(default)]`
    /// so a manifest from an older build still reads (as no override).
    #[serde(default)]
    pub reg_rejected_cooldown_sec: Option<u64>,
    /// This line's `[[volte.line]].call_waiting` / `.propagate_hold`
    /// overrides (specs/166), round-tripped for the same reason as
    /// `reg_rejected_cooldown_sec`.
    #[serde(default)]
    pub call_waiting: Option<bool>,
    #[serde(default)]
    pub propagate_hold: Option<bool>,
}

/// Default path for the running bridge's line manifest.
pub use crate::line::manifest::VOLTE_LINES_DEFAULT_PATH as DEFAULT_MANIFEST_PATH;
/// Env var overriding [`DEFAULT_MANIFEST_PATH`], read by both the writer (the
/// bridge) and the readers (`volte-status`, `supervise::orchestrate_volte`).
pub use crate::line::manifest::VOLTE_LINES_ENV as MANIFEST_PATH_ENV;

/// Resolves the manifest path every reader/writer should use: `MANIFEST_PATH_ENV`
/// if set, else [`DEFAULT_MANIFEST_PATH`].
pub fn manifest_path() -> PathBuf {
    crate::line::manifest::volte_lines_path()
}

/// Builds the manifest from a resolved line table and writes it to
/// [`manifest_path`] (specs/020-volte-line-netns). Called by
/// `volte-discover-lines` (the production, auto-discovered path) before any
/// per-line namespace/process is started — `volte-carrier-agent --line N`
/// and `volte-bridge` (Agent B) both read it back rather than re-deriving
/// (research.md R7's "discover once" principle, reused from specs/013 item
/// 3). Best-effort: a write failure degrades cleanup/status, not the calls
/// themselves — logged by the caller, not here.
pub fn write_manifest(
    lines: &[ResolvedVolteLine],
    restore_cid_base: Option<&Path>,
) -> Result<(), String> {
    let manifest = manifest_from(lines, restore_cid_base);
    let json = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    std::fs::write(manifest_path(), json).map_err(|e| e.to_string())
}

/// The manifest [`write_manifest`] writes for `lines`. Every field a reader
/// reconstructs a line from must be carried here.
fn manifest_from(
    lines: &[ResolvedVolteLine],
    restore_cid_base: Option<&Path>,
) -> VolteLineManifest {
    VolteLineManifest {
        lines: lines
            .iter()
            .map(|l| VolteLineManifestEntry {
                index: l.index,
                card_id: l.card_id.clone(),
                modem_port: l.modem_port.to_string_lossy().to_string(),
                cid: l.cid,
                apn: l.apn.clone(),
                iface: l.iface.clone(),
                restore_cid_path: restore_cid_base
                    .map(|b| format!("{}-{}", b.display(), l.index))
                    .unwrap_or_default(),
                status_port: l.status_port,
                control_port: l.control_port,
                sip_leg_port: l.sip_leg_port,
                netns: l.netns.clone(),
                veth_carrier_addr: l.veth_carrier_addr.clone(),
                veth_telephony_addr: l.veth_telephony_addr.clone(),
                pcscf: l.pcscf.clone().unwrap_or_default(),
                msisdn: l.msisdn.clone().unwrap_or_default(),
                did: l.did.clone().unwrap_or_default(),
                reg_rejected_cooldown_sec: l.reg_rejected_cooldown_sec,
                call_waiting: l.call_waiting,
                propagate_hold: l.propagate_hold,
            })
            .collect(),
    }
}

/// Reads a [`VolteLineManifest`] back from disk (used by `volte-status`).
pub fn read_manifest(path: &Path) -> Result<VolteLineManifest, String> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&contents).map_err(|e| format!("failed to parse {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::discovery::SimStatus;

    fn modem(card_id: &str, port: &str, sim: Option<SimStatus>) -> ProbedModem {
        ProbedModem {
            card_id: card_id.to_string(),
            model: "EC20",
            usb_serial: card_id.to_string(),
            usb_path: String::new(),
            has_audio_capability: true,
            audio_device: None,
            net_device: None,
            at_port: sim.as_ref().map(|_| PathBuf::from(port)),
            sim_status: sim,
        }
    }

    fn ready(card_id: &str, port: &str) -> ProbedModem {
        modem(card_id, port, Some(SimStatus::Ready { imsi: "1".into() }))
    }

    fn base() -> VolteConfig {
        VolteConfig {
            enabled: true,
            ..VolteConfig::default()
        }
    }

    #[test]
    fn single_line_gets_the_line_zero_port_trio() {
        let modems = vec![ready("ec20-AAAAAA", "/dev/ttyUSB0")];
        let result = resolve_volte_lines(&modems, &base());
        assert_eq!(result.lines.len(), 1);
        let l = &result.lines[0];
        assert_eq!(l.index, 0);
        assert_eq!(l.sip_leg_port, LOOPBACK_SIP_PORT);
        assert_eq!(l.control_port, LOOPBACK_CONTROL_PORT);
        assert_eq!(l.status_port, LOOPBACK_STATUS_PORT);
        assert_eq!(l.cid, crate::volte::DEFAULT_IMS_CID);
        assert_eq!(l.modem_port, PathBuf::from("/dev/ttyUSB0"));
    }

    #[test]
    fn lines_are_ordered_by_card_id_not_input_order() {
        let modems = vec![
            ready("ec20-ZZZZZZ", "/dev/ttyUSB1"),
            ready("ec20-AAAAAA", "/dev/ttyUSB0"),
        ];
        let result = resolve_volte_lines(&modems, &base());
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.lines[0].card_id, "ec20-AAAAAA");
        assert_eq!(result.lines[1].card_id, "ec20-ZZZZZZ");
    }

    /// specs/026-disable-circuit-switched, greptile P1 (second finding): a
    /// modem pinned by an explicit [[volte.line]] override must win a
    /// contested slot over an unpinned one (line::select's pin-priority
    /// membership rule), but when both fit comfortably under max_lines —
    /// no contention at all — pin status must not reorder them. A line's
    /// index drives its whole network identity (namespace, veth pair,
    /// SIP/control/status ports); reassigning it on every upgrade even
    /// where nothing was ever at risk of being excluded would needlessly
    /// tear down and rebuild a working line.
    #[test]
    fn pinned_modem_does_not_reorder_lines_when_both_fit_under_max_lines() {
        let mut b = base();
        // Pinned modem's card id sorts *after* the unpinned one's — under
        // the bug, pin priority alone would have put it first anyway.
        b.line_overrides = vec![VolteLineOverride {
            modem_serial: Some("ec20-ZZZZZZ".to_string()),
            ..Default::default()
        }];
        let modems = vec![
            ready("ec20-ZZZZZZ", "/dev/ttyUSB1"),
            ready("ec20-AAAAAA", "/dev/ttyUSB0"),
        ];
        let result = resolve_volte_lines(&modems, &b);

        assert_eq!(result.lines.len(), 2);
        assert_eq!(
            result.lines[0].card_id, "ec20-AAAAAA",
            "plain card-id order must be unchanged by pinning when nothing is excluded"
        );
        assert_eq!(result.lines[1].card_id, "ec20-ZZZZZZ");
    }

    #[test]
    fn multiple_lines_derive_distinct_non_overlapping_port_trios() {
        let modems: Vec<ProbedModem> = (0..4)
            .map(|i| ready(&format!("ec20-{i:06}"), &format!("/dev/ttyUSB{i}")))
            .collect();
        let result = resolve_volte_lines(&modems, &base());
        assert_eq!(result.lines.len(), 4);
        let mut all_ports: Vec<u16> = Vec::new();
        for l in &result.lines {
            all_ports.push(l.sip_leg_port);
            all_ports.push(l.control_port);
            all_ports.push(l.status_port);
        }
        let mut unique = all_ports.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), all_ports.len(), "every port must be unique");
        // Line 1 sits a full stride above line 0.
        assert_eq!(
            result.lines[1].sip_leg_port,
            LOOPBACK_SIP_PORT + LINE_PORT_STRIDE
        );
    }

    #[test]
    fn bounds_at_max_lines_and_reports_the_overflow() {
        let mut b = base();
        b.max_lines = 2;
        let modems: Vec<ProbedModem> = (0..4)
            .map(|i| ready(&format!("ec20-{i:06}"), &format!("/dev/ttyUSB{i}")))
            .collect();
        let result = resolve_volte_lines(&modems, &b);
        assert_eq!(result.lines.len(), 2);
        assert_eq!(
            result
                .failed
                .iter()
                .filter(|f| f.reason == "max_lines_exceeded")
                .count(),
            2
        );
    }

    #[test]
    fn unusable_sims_are_reported_and_skipped() {
        let modems = vec![
            ready("ec20-AAAAAA", "/dev/ttyUSB0"),
            modem("ec20-BBBBBB", "/dev/ttyUSB1", Some(SimStatus::Locked)),
            modem("ec20-CCCCCC", "/dev/ttyUSB2", Some(SimStatus::Absent)),
            modem("ec20-DDDDDD", "/dev/ttyUSB3", None),
        ];
        let result = resolve_volte_lines(&modems, &base());
        assert_eq!(result.lines.len(), 1);
        assert_eq!(result.lines[0].card_id, "ec20-AAAAAA");
        assert!(result
            .failed
            .iter()
            .any(|f| f.card_id == "ec20-BBBBBB" && f.reason == "sim_locked"));
        assert!(result
            .failed
            .iter()
            .any(|f| f.card_id == "ec20-CCCCCC" && f.reason == "sim_absent"));
        assert!(result
            .failed
            .iter()
            .any(|f| f.card_id == "ec20-DDDDDD" && f.reason == "no_at_port"));
    }

    #[test]
    fn override_fixes_cid_pcscf_and_iface_for_the_matched_modem() {
        let mut b = base();
        b.line_overrides = vec![VolteLineOverride {
            modem_serial: Some("ec20-AAAAAA".to_string()),
            cid: Some(5),
            pcscf: Some("2400:5200:a100:819::6".to_string()),
            iface: Some("wwan7".to_string()),
            msisdn: Some("919000000001".to_string()),
            did: Some("+919000000009".to_string()),
            reg_rejected_cooldown_sec: Some(300),
            ..Default::default()
        }];
        let modems = vec![ready("ec20-AAAAAA", "/dev/ttyUSB0")];
        let result = resolve_volte_lines(&modems, &b);
        let l = &result.lines[0];
        assert_eq!(l.did.as_deref(), Some("+919000000009"));
        assert_eq!(l.reg_rejected_cooldown_sec, Some(300));
        assert_eq!(l.cid, 5);
        assert_eq!(l.pcscf.as_deref(), Some("2400:5200:a100:819::6"));
        assert_eq!(l.iface, "wwan7");
        assert_eq!(l.msisdn.as_deref(), Some("919000000001"));
    }

    /// specs/166 FR-021: a `[[volte.line]]`'s call-waiting and hold overrides
    /// reach the resolved line and survive the manifest the split carrier
    /// agent reads its line back from (learnings: every manifest serializer
    /// round-trips every field its consumers read).
    #[test]
    fn the_volte_manifest_round_trips_call_waiting_and_propagate_hold() {
        let mut b = base();
        b.line_overrides = vec![
            VolteLineOverride {
                modem_serial: Some("ec20-AAAAAA".to_string()),
                call_waiting: Some(true),
                propagate_hold: Some(false),
                ..Default::default()
            },
            VolteLineOverride {
                modem_serial: Some("ec20-BBBBBB".to_string()),
                ..Default::default()
            },
        ];
        let modems = vec![
            ready("ec20-AAAAAA", "/dev/ttyUSB0"),
            ready("ec20-BBBBBB", "/dev/ttyUSB4"),
        ];
        let result = resolve_volte_lines(&modems, &b);
        let json = serde_json::to_string(&manifest_from(&result.lines, None)).unwrap();
        let parsed: VolteLineManifest = serde_json::from_str(&json).unwrap();
        let entry = |card: &str| {
            parsed
                .lines
                .iter()
                .find(|l| l.card_id == card)
                .map(|l| (l.call_waiting, l.propagate_hold))
                .expect("the line is in the manifest")
        };
        assert_eq!(entry("ec20-AAAAAA"), (Some(true), Some(false)));
        assert_eq!(entry("ec20-BBBBBB"), (None, None));

        // A manifest written before these keys existed reads as no override.
        let old = json.replace(",\"call_waiting\":true,\"propagate_hold\":false", "");
        assert_ne!(old, json, "the test must actually strip the keys");
        let parsed: VolteLineManifest = serde_json::from_str(&old).unwrap();
        assert!(parsed
            .lines
            .iter()
            .all(|l| l.call_waiting.is_none() && l.propagate_hold.is_none()));
    }

    #[test]
    fn iface_auto_detected_from_the_modem_when_not_overridden() {
        let mut m = ready("ec20-AAAAAA", "/dev/ttyUSB0");
        m.net_device = Some("wwan0".to_string());
        let result = resolve_volte_lines(&[m], &base());
        assert_eq!(result.lines[0].iface, "wwan0");
    }

    /// Line 0's names are derived from its index exactly like every other
    /// line's.
    ///
    /// This deliberately inverts the previous behaviour, which kept the
    /// *unindexed* base for index 0 (`volte`, not `volte0`) as back-compat
    /// for the single-line deployments that predated multi-line support.
    /// VoWiFi never had that carve-out, so the two subsystems had two rules
    /// for the same derivation, and line 0 — the line most likely to exist —
    /// was the one whose namespace could not be predicted from its index.
    ///
    /// Operationally this renames one namespace and two interfaces on an
    /// existing single-line VoLTE deployment; teardown reads the names back
    /// out of the manifest, so a restart picks up the new ones cleanly.
    #[test]
    fn index_zero_is_suffixed_like_every_other_line() {
        let modems = vec![ready("ec20-AAAAAA", "/dev/ttyUSB0")];
        let result = resolve_volte_lines(&modems, &base());
        let l = &result.lines[0];

        assert_eq!(l.netns, format!("{}0", base().netns));
        assert_eq!(
            l.veth_carrier_iface,
            format!("{}0", base().veth_carrier_iface)
        );
        assert_eq!(
            l.veth_telephony_iface,
            format!("{}0", base().veth_telephony_iface)
        );
        // Addresses are offset by index, so line 0 does keep the base block.
        assert_eq!(l.veth_carrier_addr, base().veth_carrier_addr);
        assert_eq!(l.veth_telephony_addr, base().veth_telephony_addr);
    }

    /// The same rule now holds on both sides, which is the point of moving
    /// the derivation into `line::resources`.
    #[test]
    fn volte_and_vowifi_derive_index_zero_names_by_the_same_rule() {
        use crate::line::resources::indexed;
        let modems = vec![ready("ec20-AAAAAA", "/dev/ttyUSB0")];
        let volte0 = &resolve_volte_lines(&modems, &base()).lines[0];

        assert_eq!(volte0.netns, indexed(&base().netns, 0));
        assert_eq!(
            crate::config::VowifiConfig::default().netns,
            "ims",
            "the vowifi base is unsuffixed; the *derived* name is not"
        );
    }

    #[test]
    fn later_lines_derive_distinct_netns_and_veth_identifiers() {
        let modems: Vec<ProbedModem> = (0..3)
            .map(|i| ready(&format!("ec20-{i:06}"), &format!("/dev/ttyUSB{i}")))
            .collect();
        let result = resolve_volte_lines(&modems, &base());
        assert_eq!(result.lines.len(), 3);

        let mut netns: Vec<&str> = result.lines.iter().map(|l| l.netns.as_str()).collect();
        netns.sort_unstable();
        netns.dedup();
        assert_eq!(netns.len(), 3, "every line's netns must be distinct");

        let mut carrier_addrs: Vec<&str> = result
            .lines
            .iter()
            .map(|l| l.veth_carrier_addr.as_str())
            .collect();
        carrier_addrs.sort_unstable();
        carrier_addrs.dedup();
        assert_eq!(carrier_addrs.len(), 3);

        assert_eq!(result.lines[1].netns, format!("{}1", base().netns));
        assert_eq!(result.lines[2].netns, format!("{}2", base().netns));
        // Each line's own carrier/telephony veth addresses must differ from
        // each other too, not just across lines.
        assert_ne!(
            result.lines[0].veth_carrier_addr,
            result.lines[0].veth_telephony_addr
        );
    }

    /// specs/020-volte-line-netns FR-004a: a VoLTE line's derived namespace
    /// must never equal a VoWiFi line's at the same index — both subsystems
    /// can run in the same container.
    #[test]
    fn derived_netns_never_collides_with_vowifi_at_the_same_index() {
        use crate::config::VowifiConfig;
        use crate::vowifi::discovery::resolve_lines as resolve_vowifi_lines;

        let volte_modems: Vec<ProbedModem> = (0..3)
            .map(|i| ready(&format!("volte-{i:06}"), &format!("/dev/ttyUSB{i}")))
            .collect();
        let volte_lines = resolve_volte_lines(&volte_modems, &base()).lines;

        let vowifi_modem = crate::modules::discovery::ProbedModem {
            card_id: "vowifi-000000".to_string(),
            model: "EC20",
            usb_serial: "vowifi-000000".to_string(),
            usb_path: String::new(),
            has_audio_capability: false,
            audio_device: None,
            net_device: None,
            at_port: Some(PathBuf::from("/dev/ttyUSB9")),
            sim_status: Some(SimStatus::Ready {
                imsi: "1".to_string(),
            }),
        };
        let vowifi_assignment = crate::vowifi::discovery::RoleAssignment {
            circuit_switched: Vec::new(),
            vowifi: vec![vowifi_modem; 3],
        };
        let vowifi_lines = resolve_vowifi_lines(&vowifi_assignment, &VowifiConfig::default()).lines;

        for v in &volte_lines {
            for w in &vowifi_lines {
                if v.index == w.index {
                    assert_ne!(
                        v.netns, w.config.netns,
                        "volte line {} and vowifi line {} share a namespace name",
                        v.index, w.index
                    );
                }
            }
        }
    }

    #[test]
    fn manifest_round_trips_through_json() {
        let manifest = VolteLineManifest {
            lines: vec![VolteLineManifestEntry {
                index: 0,
                card_id: "ec20-AAAAAA".to_string(),
                modem_port: "/dev/ttyUSB0".to_string(),
                cid: 3,
                apn: "ims".to_string(),
                iface: "wwan0".to_string(),
                restore_cid_path: "/run/volte-restore-cid-0".to_string(),
                status_port: LOOPBACK_STATUS_PORT,
                control_port: LOOPBACK_CONTROL_PORT,
                sip_leg_port: LOOPBACK_SIP_PORT,
                netns: "volte".to_string(),
                veth_carrier_addr: "10.98.0.1".to_string(),
                veth_telephony_addr: "10.98.0.2".to_string(),
                pcscf: String::new(),
                msisdn: String::new(),
                did: String::new(),
                reg_rejected_cooldown_sec: Some(600),
                call_waiting: Some(true),
                propagate_hold: Some(false),
            }],
        };
        let json = serde_json::to_string(&manifest).unwrap();
        let parsed: VolteLineManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, manifest);
    }

    /// Regression test for two bugs found live (specs/020-volte-line-netns,
    /// the second flagged in PR #8 review): the manifest silently dropped
    /// `apn` and `msisdn`.
    ///
    /// Dropping `apn` made `volte-carrier-agent --line N` request an
    /// *empty* APN, so the network assigned its general-purpose bearer
    /// (`www.mnc043.mcc404.gprs`) instead of the requested dedicated IMS one
    /// (`ims.mnc043.mcc404.gprs`) — attach still "succeeded" and the
    /// interface still got configured, but the P-CSCF was unreachable from
    /// that bearer.
    ///
    /// Dropping `msisdn` made both split processes (`volte-carrier-agent`
    /// and `volte-bridge`, which only ever see a line via this manifest)
    /// reconstruct it with `msisdn: None`, so IMS registration fell back to
    /// the IMSI-derived public identity instead of the explicitly
    /// configured one.
    ///
    /// Deliberately a single test: this is the only test in this module
    /// that mutates the process-global `MANIFEST_PATH_ENV`, and Rust runs
    /// unit tests in parallel threads by default — a second such test raced
    /// this one under CI's higher parallelism (Rust runs unit tests in
    /// parallel threads within one process, and `std::env::set_var` is
    /// unsynchronized process-global state), causing an intermittent
    /// "No such file or directory" failure. `write_manifest` must carry a
    /// non-default `apn`/`msisdn` through.
    #[test]
    fn write_manifest_preserves_non_default_apn_and_msisdn() {
        let dir = tempfile_dir_for_test();
        let path = dir.join("volte-lines-apn-msisdn-test.json");
        std::env::set_var(MANIFEST_PATH_ENV, &path);

        let line = ResolvedVolteLine {
            index: 0,
            card_id: "ec20-AAAAAA".to_string(),
            modem_port: PathBuf::from("/dev/ttyUSB0"),
            cid: 3,
            apn: "ims".to_string(),
            pcscf: None,
            iface: "wwan0".to_string(),
            msisdn: Some("919000000001".to_string()),
            did: Some("+919000000009".to_string()),
            reg_rejected_cooldown_sec: Some(300),
            call_waiting: None,
            propagate_hold: None,
            sip_leg_port: LOOPBACK_SIP_PORT,
            control_port: LOOPBACK_CONTROL_PORT,
            status_port: LOOPBACK_STATUS_PORT,
            netns: "volte".to_string(),
            veth_carrier_iface: "veth-volte-ims".to_string(),
            veth_telephony_iface: "veth-volte-sip".to_string(),
            veth_carrier_addr: "10.98.0.1".to_string(),
            veth_telephony_addr: "10.98.0.2".to_string(),
        };
        write_manifest(&[line], None).expect("write_manifest must succeed");
        let manifest = read_manifest(&path).expect("must read back");

        assert_eq!(manifest.lines[0].apn, "ims", "apn must not be dropped");
        assert_eq!(
            manifest.lines[0].msisdn, "919000000001",
            "msisdn must not be dropped"
        );
        assert_eq!(
            manifest.lines[0].did, "+919000000009",
            "did must not be dropped: the SIP agent routes calls by it"
        );
        assert_eq!(
            manifest.lines[0].reg_rejected_cooldown_sec,
            Some(300),
            "the per-line cooldown override must not be dropped"
        );
        std::env::remove_var(MANIFEST_PATH_ENV);
    }

    /// Minimal tempdir helper so this one test doesn't need the `tempfile`
    /// dev-dependency this module (a `src/` file) doesn't otherwise pull in.
    fn tempfile_dir_for_test() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gsm-sip-bridge-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
