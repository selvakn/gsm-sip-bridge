# Implementation Plan: Move a VoWiFi line off an ePDG that stopped answering

**Branch**: `172-epdg-silent-rotation` | **Date**: 2026-12-16 | **Spec**: [spec.md](spec.md)
**Input**: GitHub #278

## Summary

1. **Liveness** (`engines.rs`): `ike_activity` fingerprints only `parsed`
   lines (`is_ike_from_peer`), so a half-open IKE_SA with no reply ages to
   `HALF_OPEN_STUCK_AFTER` (200s) and is declared stuck.
2. **Selection** (new `supervise/epdg_target.rs`): `resolve_epdg` (moved from
   `orchestrate.rs::resolve_epdg_ip`) returns every distinct address and the
   name; `EpdgTarget` keeps the current address, the last known list, the
   silences, and the line's connection file with `@EPDG_IP@` unsubstituted.
   `after_silence` is pure and table-tested.
3. **Action** (`TunnelEngine::move_off_silent_epdg`, default no-op):
   strongswan resolves again, writes the file atomically, `load_all`, then
   reads back from `--list-conns` which `remote_addrs` charon has and follows
   it; if charon cannot be asked, the old file is written back and loaded,
   and if charon still cannot say, `initiate` is held (`epdg_confirmed`)
   until it can, and the line follows what it then reports.
   (Greptile on #279: a load that timed out may still have been applied, and
   a plain overwrite can be read half-written by a sibling's `--load-all`.) Called between `terminate` and `reinitiate` in the two
   stuck branches (`establish_cadence_tick`, `tick_half_open`).
4. **Plumbing** (`orchestrate.rs`): the connection is rendered with the
   placeholder and written through the target; `establish_line_tunnel` hands
   the target to steady state instead of an address string.

## Technical Context

Rust 1.100.1, no new crates. `make test`. Decision code has no I/O; the engine
is tested with `MockCommandRunner` (`set_resolve_host`, `failing_writes`,
seeded `--load-all` / `--list-conns`).

## Constitution Check

| Principle | Status |
|---|---|
| I. Integration-first testing | Pure selection tested directly; engine move tested through the mock runner, including the real template (`rendering_the_epdg_address_later_gives_the_same_file`). Live verification pending (tasks T010). |
| II. Green-on-commit | `make format`, `make lint`, `make test`. |
| III. Atomic commits | One commit: the liveness change alone would only make the line rebuild to the same silent address. |
| V. Simplicity | No extra backoff: each attempt already costs 200s of silence plus a probe, so a full rotation is paced by detection itself. |

## Blast Radius

`grep` output from 2026-12-16 against `origin/main` is in `tmp/172/blast.txt`
(git-ignored); the rows quote it.

### State and invariants inventory

| Changed item | Readers | Copies at construction | Decision |
|---|---|---|---|
| `StrongswanEngine.epdg_addr: Option<String>` → `epdg: Option<RefCell<EpdgTarget>>` | `epdg_addr()` (engines.rs:1557), `route_ok` (:1562), orchestrate.rs:2396 (`epdg_heard.record`), :2431 and :2516 (`hold_started_line`), :2859 (`epdg_heard.others`) | orchestrate.rs:2080 (establish engine), :2259 (steady engine, from the tuple), engines.rs:2494 (test) | `epdg_addr()` now returns the current address (owned), so every reader follows a move. The steady engine takes the establish engine's `EpdgTarget`, silences included. |
| `TunnelEngine::epdg_addr` returns `Option<String>` | as above | — | Call sites adapted with `as_deref()` / `&`. |
| `ike_activity` / `is_ike_traffic` | only `observe_half_open` (line_supervisor.rs:698), shared by establish and steady state | — | Narrowing applies to both, as intended. `ike_evidence` (underlay guard) is a separate function and unchanged. |
| `resolve_epdg_ip` → `epdg_target::resolve_epdg` | orchestrate.rs:1855 only; its 4 tests moved with it | — | Addresses deduplicated (getaddrinfo returns one per socket type); first address unchanged, so start-up picks what it did. |
| `establish_line_tunnel` return tuple | orchestrate.rs:2236, orchestrate_prime.rs:518 (ignores the address) | — | Third element is now `EpdgTarget`. |
| `@EPDG_IP@` | template line 64 and two comment lines (22, 26), render.rs:150 | — | Rendered with the placeholder and filled in by `EpdgTarget`; a test pins byte equality with the direct render on the real template. |

**Implicit contracts**
- Log text: the stuck line changed from `no IKE activity` to `nothing from the
  ePDG`. `git grep 'IKE activity\|half-open with' | grep 'contains(\|starts_with('`
  finds 0 consumers.
- Limits: `HALF_OPEN_STUCK_AFTER` reused; no new constant.

### Concurrency and ownership map

- One per-line supervision thread owns the engine; `RefCell` is enough (the
  engine already holds `Cell`/`RefCell` state and is not shared).
- `resolve_host` blocks that thread for at most the resolver timeout (~10s);
  `load_all` is bounded as on its other paths. No dispatch loop is involved.
- charon restart (`restart_process`, `recover_wedged_control`) reloads from the
  files, which name `current` after every move outcome.
- Every line's `--load-all` reads the whole shared `conf.d`, at startup
  concurrently. Both writes of a line's `epdg-N.conf` (startup in
  `establish_line_tunnel`, and the move) go through `write_file_atomic`
  (`<path>.tmp` + rename, outside the `*.conf` include glob). The other
  `write_file` sites in `supervise/` were checked: the shared strongSwan,
  swanctl and P-CSCF plugin confs (orchestrate.rs `run`, orchestrate_prime.rs
  `render_shared_charon_assets`) are written before any line starts, and the
  updown script is written before its line's first load.
- Shutdown terminates by connection name; the file path does not change.

### After the transition, what does the next request carry?

The stuck recovery already restarts the IMS agent (`recovery_restarts_agent`),
so the agent comes up on the new IKE_SA's VIP and P-CSCF. In the establish
loop the agent has not started yet.
