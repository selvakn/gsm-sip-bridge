# Live verification: move off a silent ePDG (#278)

**Date**: 2026-12-16 (times IST) · **Rig**: Jio Pi, EC25 modem line, one VoWiFi line
**Image**: `172-epdg-4e051fa-arm64` (branch HEAD `4e051fa`, native arm64 build)

## Setup

Jio's ePDG name resolved to one address that day, so a two-address answer
with a silent first address was made with compose `extra_hosts` for the real
3GPP name (derived from the SIM's PLMN; no `epdg_fqdn` or `epdg_ip` set):

```yaml
extra_hosts:
  - "epdg.epc.mnc869.mcc405.pub.3gppnetwork.org:192.0.2.1"      # TEST-NET, never answers
  - "epdg.epc.mnc869.mcc405.pub.3gppnetwork.org:49.44.190.250"  # working Jio ePDG
```

musl's `getaddrinfo` keeps the hosts-file order (checked in a throwaway
container first). `ip route get 192.0.2.1` succeeds via the default gateway,
so the bridge sees a routed ePDG that does not answer: the #278 shape, not
a no-route one.

## Result

Supervisor log after `docker-compose up -d` at 09:45:07:

```
09:45:09 [supervise] line 0: ePDG 192.0.2.1 (epdg.epc.mnc869.mcc405.pub.3gppnetwork.org)
09:45:09 [supervise] line 0: ims0 initiate started
09:45:37 [supervise] line 0: ims0 initiate client exited after 28s
09:45:37 [supervise] line 0: ims0 IKE_SA #1 still negotiating; leaving it to charon
09:49:08 [supervise] line 0: ims0 IKE_SA #1 half-open with nothing from the ePDG for 210s; terminating and re-initiating
09:49:08 [supervise] line 0: ims0 ePDG 192.0.2.1 is not answering; moved to 49.44.190.250 (epdg.epc.mnc869.mcc405.pub.3gppnetwork.org)
09:49:08 [supervise] line 0: ims0 initiate started
09:49:12 [supervise] line 0: tunnel UP. P-CSCF: 10.56.158.161
```

The IMS agent logged `registered, listening for inbound calls` at 09:49:13.
`vowifi-status` 30s later: `state: Registered`, `gm_connection: up`,
`uplink: up`, `can_answer: true`. The line's connection file read
`remote_addrs = 49.44.190.250`.

- **SC-001 met**: registered 4m04s after the container started, with no
  restart. On 8.28.0 the same start never comes up (#278: 7.5h).
- The silent attempt was declared stuck at 210s (200s threshold plus the 30s
  probe cadence), while charon was still retransmitting to it.
- The move, file rewrite and reload took under 0.2s.

Afterwards the Pi was put back on `8.28.0` with its original compose file
(`docker-compose.yaml.bak-pre-172-epdg`), and it registered again (ePDG `.250`).

## Not verified live

- The steady-state path (an ePDG that stops answering after the line was up,
  behind the underlay hold), a name with three or more addresses, a failed
  re-resolution, and a failed write or reload are covered by tests only.
- The full supervisor and agent logs of the run were not kept: copying them
  into the root-owned `data/` directory failed, and the container had already
  been replaced. The lines above were captured during the run.
