# Tasks: Move a VoWiFi line off an ePDG that stopped answering (#278)

- [x] T001 Half-open liveness counts only `parsed` lines (`engines.rs::is_ike_from_peer`), tests rewritten for the inbound-only fingerprint (FR-001)
- [x] T002 `supervise/epdg_target.rs`: `resolve_epdg`, `EpdgTarget::after_silence`, pure tests incl. the 2026-12-15 case (FR-002, FR-004)
- [x] T003 `TunnelEngine::move_off_silent_epdg`; strongswan writes, reloads, undoes on failure; mock-runner tests (FR-003, FR-006)
- [x] T004 Called between terminate and reinitiate in `establish_cadence_tick` and `tick_half_open`; FakeEngine call-order tests in both (FR-002)
- [x] T005 `orchestrate.rs`: render with the placeholder, write through the target, hand the target to steady state (FR-005)
- [x] T006 Real-template equivalence test (`render.rs`)
- [x] T007 Docs: `operations.md` (new section), `configuration.md`, `observability.md`
- [x] T008 Release note under `## Unreleased`
- [x] T009 `make format`, `make lint`, `make test`
- [ ] T010 Live verification: on the Jio Pi, point a line at an address that does not answer IKE by black-holing the first resolved ePDG (nsenter + /32 route to the veth peer, never a blackhole route), and confirm the move and registration within ~5 min; record in `live-verification.md`

## Deviations from #278

- **No extra backoff once every address has been tried.** #278 asks for
  backoff; each attempt already waits out 200s of silence, so a rotation over
  N addresses takes about N × 230s. Adding more would only delay recovery when
  DNS changes. Agreed by the maintainer, 2026-12-16.
- **No new alert while the ePDG is silent** (#278: "optionally"). The existing
  `tunnel_failure` alert covers the line. Agreed by the maintainer, 2026-12-16.
- **Steady state still waits for the underlay hold** (at most 15 minutes)
  before moving, because a silent ePDG and a dead uplink look the same from one
  address. Startup, the #278 case, has no hold. Agreed by the maintainer,
  2026-12-16.
