# Live verification: a modem line keeps its registration while its modem is out of reach

All times are UTC, 2026-12-09. No subscriber identifiers are quoted. Card ids (`ec20-11`, `pcsc0`) are the bridge's own labels, and `901` is line 0's configured DID.

## Setup

- Host: bare-metal systemd deployment on the test host, two t2 VoWiFi lines over one ePDG.
  - Line 0: modem `ec20-11` (Quectel, USB/IP), `modem_port = "/dev/ttyUSB0"`.
  - Line 1: card reader `pcsc0` (USB/IP).
- Binary: a release build from `my-fixes` at `61f9a54`, which has this branch merged (`0f076d6`). It was built at 2026-12-08 19:28 and has been running since 19:31:49.
- Both lines had last answered a challenge at 05:32. The carrier challenges every sixth refresh, so the 10:32 refresh was expected to be challenged.
- Both USB/IP devices were detached together and attached again later. Kernel log:
  - 10:30:02: `usb 1-1: USB disconnect` (the modem, `ttyUSB0`–`ttyUSB6` gone) and `usb 1-2: USB disconnect` (the reader).
  - 10:33:53–10:33:56: the modem is attached again, `ttyUSB0` at 10:33:56.
  - 10:33:57–10:33:59: the reader is attached again.

The outage lasted about 3 min 54 s, longer than the 30 s retry window. So it ran through both phases: the retries, then the wait.

## SC-004 (modem line, line 0): replay of 2026-12-08. **Verified.**

From `/tmp/ims-agent-0.out`:

| UTC | Event |
|---|---|
| 10:30:20 onwards | SMS sweep: `failed to open serial /dev/ttyUSB0: No such file or directory` (unchanged behaviour) |
| 10:32:45.989 | `refreshing the registration in place cseq=22 in_call=false` |
| 10:32:46.265 | `the network challenged the refresh; answering in the background` |
| 10:32:46.265–10:33:12.269 | `the SIM is out of reach; asking it the same challenge again attempt=1` … `attempt=14`, every 2 s, each with `failed to open serial /dev/ttyUSB0: No such file or directory` |
| 10:33:15.268 | `the SIM stayed out of reach; keeping the registration and waiting for the card window_secs=30 expires_in_secs=570` |
| 10:33:20, 10:33:30, 10:33:50 | `the SIM is still out of reach` (checks 5, 10 and 20 s apart) |
| 10:34:31 | next check (40 s later): the port opens and the SIM answers (IMSI read, USIM selected) |
| 10:34:33.858 | `the SIM is reachable again; refreshing the registration in place waited_secs=78` |
| 10:34:33.858 | `refreshing the registration in place cseq=23 in_call=true` |
| 10:34:34.110 | `the network challenged the refresh; answering in the background` (a fresh challenge, because the first one was never answered) |
| 10:34:38.454 | `answered the challenge new_association=true` |
| 10:34:38.678 | `registration re-authenticated in place`, `registration refreshed in place granted_expires_secs=3600` |

- No `registering in full`, no initial REGISTER, and no `503` in the agent log.
- `journalctl -u gsm-sip-bridge` from 10:25 has no `vowifi-ims-agent exited` and no supervisor restart.
- After the re-plug, no WARN or ERROR lines appear in either agent log, and the SMS sweep's port errors stopped. The stranded AT worker (defect 2, out of scope here) did not recur.

### Calls on the modem line during the wait. **Verified.**

Two dial-outs from the PBX with caller ID `901` were placed on `ec20-11` while the line was waiting for its modem:

| UTC | Call | Result |
|---|---|---|
| 10:33:20 | `out-4` | answered 10:33:22, PBX hung up 10:33:31, media `both-ways` |
| 10:33:36 | `out-6` | answered 10:33:39, PBX hung up 10:35:17 (96 s), media `both-ways` |

`out-6` was up when the modem came back, so the in-place refresh ran during the call (`in_call=true`). The call carried on through it and the switch to the new Gm association.

## Card-reader line (line 1): unchanged behaviour. **Verified.**

From `/tmp/ims-agent-1.out`:

- 10:32:50: the refresh was challenged.
- 10:32:50–10:33:16: 14 retries with `SIM card unreachable: no real PC/SC reader found`.
- 10:33:19: `keeping the registration and waiting for the card … expires_in_secs=569`.
- Checks at 10:33:25, 10:33:36 and 10:33:57 failed. The one at 10:33:57 ran while the reader was still being attached.
- 10:34:41: the reader is connected.
- 10:34:42: `the SIM is reachable again; refreshing the registration in place waited_secs=83`. The refresh was challenged afresh.
- 10:34:48: `registration re-authenticated in place`, 3600 s.

## Not covered live

- **`vowifi-status`:** `last_refresh: awaiting-card` was not read during the wait.
- **Other ways the modem can be out of reach:** these were not produced live. They are covered by tests only:
  - a busy port;
  - an open that stalls;
  - a port that does not answer its sync on open;
  - a SIM not ready after the modem comes back.
- **The registration margin was never reached.** The wait lasted 78 s, well inside the ~570 s left on the registration. So these two endings are covered by tests only:
  - the margin fallback, used when no call is up;
  - the wait that continues past the margin during a call.
- **VoLTE lines:** covered by tests only.
