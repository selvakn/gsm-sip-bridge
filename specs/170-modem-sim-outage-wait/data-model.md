# Data Model: specs/170

No persisted data changes. The feature adds three error variants, one predicate, one opener and one internal open-failure type, and widens an existing state machine to modem lines.

## `BridgeError` (src/error.rs): new variants

| Variant | Built only by | Display (unchanged from what it replaces) | Replaces |
|---|---|---|---|
| `PortMissing(String)` | `AtCommander::open_session_deciding`, from `OpenFailure::Missing` | `discovery error: failed to open serial <port>: No such file or directory` | `Discovery(..)` with the same text |
| `PortBusy(String)` | `AtCommander::open_session_deciding`, from `OpenFailure::Busy` | `discovery error: failed to open serial <port>: Unable to acquire exclusive lock on serial port` (or the `EBUSY` text) | `Discovery(..)` with the same text |
| `SimNotReady(String)` | `ims::open_card_for_reauth` only | `discovery error: the modem's SIM is not ready: <AT+CPIN? status or error>` | new (D3) |

## `BridgeError::is_sim_out_of_reach()`

True for `CardUnreachable`, `PortMissing`, `PortBusy`, `PortOpenStalled`, `PortOutOfStep` and `SimNotReady`. False for everything else, including `Ims("AT+CSIM failed: …")`, `Ims("unexpected +CSIM reply: …")` and AKA results.

The existing predicates are unchanged:
- `is_card_unreachable()`: `CardUnreachable` only. It still decides the renewal-budget exemption and the supervisor's card-reader exit marker.
- `is_port_out_of_step()`: `PortOutOfStep | PortOpenStalled`. `open_modem_waiting` still waits out `PortMissing` and `PortBusy` at registration.

## `OpenFailure` (src/modules/at_commander.rs, private)

`{ kind: Missing | Busy | Other, text: String }`, the error half of `OpenResult`.
- The real opener builds it from `serialport::Error`: `Io(NotFound)` → `Missing`; `NoDevice` → `Busy`; anything else → `Other`. `text` is the `serialport` message, as before.
- `From<&str>` and `From<String>` give `Other`, so injected test openers keep their meaning.

## `ims::open_card_for_reauth(&ImsRegisterConfig) -> BridgeResult<OpenedCard>`

- Card-reader line: `open_card`.
- Modem line: `AtCommander::open(port)` once, with no waiting loop → `AT+CPIN?` must be `READY`, else `SimNotReady` → the same IMSI/IMEI reads and USIM selection as `open_card`, through a shared helper.

It is the default `ReauthEnv.open_card`: the challenge retry and the local checks. The de-registration on stop gets `ims::open_card` instead.

## Waiting state (unchanged structure)

`LoopState.challenged`, `LoopState.awaiting_card: Option<AwaitingCard>` and `LoopState.last_refresh = "awaiting-card"` work as in specs/162. The only change is who can enter them: any line whose SIM is out of reach, not only a card-reader line.

```
refresh challenged ──► Challenged (spawn_retrying, every line)
   │ answer ──────────────────────────► switch association / resync (unchanged)
   │ error && !is_sim_out_of_reach ───► fall_back_to_full (unchanged)
   │ error && is_sim_out_of_reach,
   │ or overdue ──────────────────────► AwaitingCard (every line)
AwaitingCard
   │ check Ok ────────────────────────► one in-place refresh
   │ check out of reach / overdue ────► next check on backoff
   │ check other error ───────────────► fall_back_to_full
   │ margin or lapse, idle ───────────► force_renewal
   │ force_renewal / refresh_fallback ► leaves (full registration owns the line)
```
