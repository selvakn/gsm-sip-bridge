# Live verification: A DID per VoWiFi/VoLTE Line

All times are UTC, 2026-12-05. Identifiers are scrubbed:

| Placeholder | What it stands for |
|---|---|
| `+919000000000` | the modem line's own number |
| `+919000000001` | the card-reader line's own number |
| `+919000000002`, `+919000000003` | two outside phones |
| `<pbx>` | the FreePBX address |

Card ids (`ec20-11`, `pcsc0`) are the bridge's own labels and are kept.

## Setup

- Host: bare-metal systemd deployment on the test host, two t2 VoWiFi lines over one ePDG, strongswan engine.
  - Line 0: modem `ec20-11`, attached over USB/IP, with no USB serial. Matched by `modem_port = "/dev/ttyUSB0"`, with `did = "901"`. Before the restart it was `ec20-12`: the card id follows the USB path, and the entry still matched.
  - Line 1: card reader `pcsc0`, with `did = "902"`.
  - `[bridge].sip_destination = "999"` stayed set throughout, so a correct Request-URI proves that the line DID wins over it.
- Binary: a release build made at 17:51 with this feature, as committed in `1194727`, before the web UI amend. The service restarted at 17:58:10 with the new config. The line table showed `did` for both lines.
- FreePBX: one inbound route per DID, and an outbound CID of `901` or `902` set per test call by the maintainer.
- At 18:56:45 the service was restarted on a new build (`0d73313`, the web UI amend), with the card-reader line's `did` removed for the FR-004 check. The line table written at 18:56:51 showed `ec20-11` with `901` and `pcsc0` with no DID.

## SC-001: inbound calls reach the PBX on the line's DID. **Verified.**

| UTC | Line | Caller | SIP agent: PBX leg | Result |
|---|---|---|---|---|
| 18:03:42 | `pcsc0` | `+919000000000` | `dest=sip:902@<pbx>` | answered 18:03:55, 86 s, PBX hung up |
| 18:14:32 | `pcsc0` | `+919000000000` | `dest=sip:902@<pbx>` | answered 18:14:41, 191 s |
| 18:18:07 | `ec20-11` | `+919000000001` | `dest=sip:901@<pbx>` | answered 18:18:12, 82 s |

Each call reached the PBX with its own line's DID, not with `999`. Agent A's media verdict was read for the 18:18:07 call and was `both-ways`. The agent logs (`/tmp/ims-agent-N.out`) were truncated by the 18:56 restart before the other verdicts were read.

## SC-002: a dial-out with a line's DID as caller ID uses that line. **Verified.**

Each attempt logged `outbound: the caller ID is a line's DID; trying only the lines with it … lines=1`.

| UTC | Caller ID | Destination | Placed on | Result |
|---|---|---|---|---|
| 18:00:00 | `901` | `+919000000002` | `ec20-11` | answered 18:00:12, 22 s, `transcoded:outbound` |
| 18:01:08 | `902` | `+919000000002` | `pcsc0` | answered 18:01:13, 52 s |
| 18:03:39 | `901` | `+919000000001` | `ec20-11` | answered 18:03:55, 84 s, media `both-ways` (line-to-line, the inbound row 18:03:42 above) |
| 18:13:17 | `901` | `+919000000003` | `ec20-11` | answered 18:13:28, 21 s |
| 18:14:28 | `901` | `+919000000001` | `ec20-11` | answered 18:14:42, 202 s (line-to-line) |
| 18:18:05 | `902` | `+919000000000` | `pcsc0` | answered 18:18:13, 83 s (line-to-line) |
| 18:20:15 | `902` | `+919000000000` | `pcsc0` | the PBX cancelled after 0.5 s; see below |

At 18:20:15 the PBX sent `CANCEL` before any answer. The bridge answered `487` to the PBX, and Agent A abandoned the carrier leg:

```
outbound: caller abandoned the attempt; abandoning the carrier leg call_id=out-18
outbound: sent CANCEL for an abandoned INVITE call_id=out-18
SIP/2.0 200 OK          (to the CANCEL)
SIP/2.0 487 Request Terminated
outbound: caller abandoned the call during the attempt; not trying another line
```

The cancel came from the PBX side, and its cause is not in the bridge's logs. The bridge handled it correctly.

## FR-007: a dial-out without a matching DID uses the usual line choice. **Verified.**

| UTC | Destination | Placed on | Result |
|---|---|---|---|
| 18:48:06 | `611` (a carrier service number) | `ec20-11` | answered 18:48:10, 8 s, PBX hung up |

No `the caller ID is a line's DID` line was logged before the placement, so the caller ID matched no DID, and the first idle line carried the call, as before this feature.

## FR-004: a line without a DID falls back to `[bridge].sip_destination`. **Verified.**

From the 18:56 restart, `pcsc0` had no DID, and `sip_destination = "999"` was still set.

| UTC | Line | Caller | SIP agent: PBX leg | Result |
|---|---|---|---|---|
| 20:12:15 | `pcsc0` | `+919000000003` | `dest=sip:999@<pbx>` | answered 20:12:15, 9 s, media `both-ways`, PBX hung up |
| 20:13:21 | `pcsc0` | `+919000000003` | `dest=sip:999@<pbx>` | answered 20:13:27, 31 s, media `both-ways`, PBX hung up |

## Log review

Over the agents' logs and the journal from the restart to 18:42, there were no `503` or `486` refusals and no `WARN` or `ERROR` lines from the line-choice or routing code. Two things seen there are not caused by this feature:

- At the restart, the old supervisor could not release `ims0`/`ims1` (`registering for log failed: Connection reset by peer`). The modem line's first IKE_AUTH then got `EAP/FAIL N(10500)`, and the retry about 28 s later succeeded. `N(10500)` on the modem line's first attach was also logged on 2026-12-03 and 2026-12-04.
- `transcoding relay: recv failed … Connection refused` was logged 2–3 times at each bridged call's hang-up: the relay outlives the PBX leg's RTP socket by a few milliseconds.

## Not verified live

- **FR-008 / SC-003**: `503` to a PBX when every line is busy (with or without a DID), `486` in SIP server mode, and FreePBX moving to the next trunk. Covered by `every_line_busy_answers_a_trunk_503_and_a_registered_phone_486` and the `AllBusy` arm's unchanged structure.
- A DID written with `+`. Covered by `a_caller_id_matching_a_did_picks_only_the_lines_with_it` and `a_line_did_wins_over_every_other_destination`.
- **VoLTE lines**: `[volte].enabled = false` on this host. Covered by the manifest round-trip tests.
- **SC-005**: the web UI tile. The calls above ran on the first, masked form. At 18:56 the service was restarted on a build with the final form (`0d73313`, the DID in full; its embedded `app.js` has the plain row and no `maskNumber(line.did)`), but the tile itself was not checked from these logs. The FR-004 calls ran on that build.
