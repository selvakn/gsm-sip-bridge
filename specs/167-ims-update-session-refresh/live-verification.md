# Live verification: A Carrier's Session-Refresh UPDATE Is Served

All times are IST. Identifiers are scrubbed: subscriber numbers are `+919000000000`
(the bridge's line) and `+919000000001` (the caller), and the IMSI-based user
parts and UE addresses are `<imsi>` and `<ue-ipv6>`. The SBC host names and
`Contact` parameters are left as received, since they identify the carrier element and
not a subscriber.

## SC-001: Vodafone VoWiFi, inbound call past 70 s, no hold. **Verified.**

**Setup, 2026-12-03:**

- Image `gsm-sip-bridge:167-update-9d362f4` (amd64), built from `git archive` of `9d362f4`.
  It ran on the local rig in `test/`: a Vodafone SIM in the EC200U, `[vowifi]`, with
  `[sip_server]` ringing account 1002.
- The answering phone was siptest, registered as 1002 to the rig. It answered after
  1.5 s and never held.
- The caller was the Jio line on the remote Pi (image `main-d6a3f03-arm64`, so not
  this change), dialled by siptest registered as 1002 to the Pi's `[sip_server]`.
  The call ran for 120 s.

**Result.** The call was answered and carried audio both ways for the whole 120 s.
The caller sent 6000 packets and received 5999, with no loss. Agent A's media
verdict was `both-ways`, with `carrier_rx=5988` and `pbx_rx=6038`. The call ended
with a BYE from the PBX side, not a carrier teardown.

| IST | Event |
|---|---|
| 16:16:17 | INVITE from the carrier (Nokia SBC `pcgw-stdn.ims336-016…`) |
| 16:16:18 | ACK; dialog confirmed |
| 16:17:13 | Carrier `UPDATE`, CSeq 2, body-less: `Session-Expires: 7200;refresher=uac`, `Supported: timer`, `Min-SE: 90`. 55 s after the ACK. |
| 16:17:13 | Bridge `200 OK` (within 0.3 ms) |
| 16:18:18 | Bridge `BYE` (siptest hung up at 120 s); carrier `200 OK` at 16:18:19 |

The previous build answered this `UPDATE` with `405 Method Not Allowed` (#250).

The exchange as it went out (Agent A's `/tmp/ims-agent-0.out`, scrubbed):

```
UPDATE sip:<imsi>@[<ue-ipv6>]:35608;transport=tcp SIP/2.0
From: <sip:+919000000001@…;user=phone>;tag=6a19f778-…
To: <sip:+919000000000@ims.mnc043.mcc404.3gppnetwork.org;user=phone>;tag=759677a6
CSeq: 2 UPDATE
Contact: <sip:pcgw-stdn.ims336-016.tn.ims.sbc.nokia.com:6000;yop=00.00.09351E65.0000.704E;x-afi=020>;+g.3gpp.mid-call;…
Min-SE: 90
Session-Expires: 7200;refresher=uac
Supported: timer

SIP/2.0 200 OK
CSeq: 2 UPDATE
Contact: <sip:<imsi>@[<ue-ipv6>]:35608;transport=TCP>;+g.3gpp.icsi-ref="urn%3Aurn-7%3A3gpp-service.ims.icsi.mmtel";audio;+sip.instance="<urn:gsma:imei:…>"
Allow: INVITE, ACK, CANCEL, BYE, OPTIONS, UPDATE, MESSAGE, NOTIFY
Supported: timer, 100rel, replaces, path, gruu
Session-Expires: 7200;refresher=uac
Require: timer
```

Agent A's log line (FR-011):

```
INFO gsm_sip_bridge::ims::agent: accepted the carrier's session-refresh UPDATE call_id=LU-<imsi>-255448795@ims336-016.tn.ims.sbc.nokia.com session_expires="7200;refresher=uac" outcome="started"
```

The hang-up went to the dialog's remote target:

```
BYE sip:pcgw-stdn.ims336-016.tn.ims.sbc.nokia.com:6000;yop=00.00.09351E65.0000.704E;x-afi=020 SIP/2.0
```

**What this does and does not show:**

- FR-001, FR-003 (`Session-Expires`, `Require: timer`, `Contact`, `Supported`) and FR-011 hold
  on the live request. The carrier did not tear the call down after the `200 OK`.
- FR-003a (target refresh): Vodafone's `UPDATE` carried **the same `Contact` as the INVITE**.
  So the `BYE` going to `pcgw-stdn…:6000` only shows that the target refresh did no harm. It
  cannot show that the target moved. A changed `Contact` is covered by unit tests only
  (`an_update_starts_a_session_timer_on_a_call_without_one`, `an_update_touches_only_the_call_it_names`).
- The `200 OK` to the bridge's `BYE` was logged as `received response outside an active
  transaction`. That comes from existing code (the hang-up `BYE`'s response is not tracked)
  and is unrelated to this change.

## SC-003: Jio inbound call on this build. **Not run.**

The Jio line on the Pi still runs `main-d6a3f03-arm64`. This build was not deployed there,
so no Jio inbound call has been answered by it. On this run the Jio line was only the caller,
which does not exercise this change. The code path a Jio inbound call takes is unchanged
apart from the `UPDATE` handler, which Jio never reaches: Jio sends no `UPDATE`.
`UAS_INVITE_ALLOW` is byte-identical. Running SC-003 needs an arm64 build of this branch
(`arm-build-200`) and a cutover on the Pi.

Before the run, the Pi's modem had been absent from USB since the Pi booted (7 days). An
xhci unbind/bind did not bring it back; a physical replug did. Then the container's `ims0`
namespace was wedged ("setting the network namespace failed: Invalid argument"), and a
recreate fixed that. The first new container then got an ePDG address (49.44.190.243) that
never answered IKE_SA_INIT. A second recreate resolved 49.44.190.250 and the tunnel came up
at once. None of this involves this branch.

## Not checked live (Clarifications Q2)

- The carrier's second refresh, about 60 min in, and expiry at the interval if the carrier
  stops refreshing (FR-012): unit tests only (`a_later_update_re_arms_the_carriers_timer`,
  `the_carriers_missing_refresh_ends_a_call_whose_timer_an_update_started`).
- The `422`, `488` and `481` refusals, and the `405` for an outbound call being set up: unit
  tests only. Vodafone sent only the body-less, in-dialog `UPDATE`.
