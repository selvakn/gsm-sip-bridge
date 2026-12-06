# Contract: What the PBX Sends and Receives

The bridge's PBX-facing SIP leg (`vowifi-sip-agent`, which also serves VoLTE lines). Placeholders: line A has `did = "901"`, line B has `did = "+919000000001"`, line C has none; `[bridge].sip_destination = "999"`.

## Inbound call (bridge → PBX)

| Line the call arrived on | Request-URI | `P-Asserted-Identity` / `X-GSM-Caller-ID` |
|---|---|---|
| A | `sip:901@<pbx>` | the caller's number, as before |
| B | `sip:919000000001@<pbx>` | the caller's number, as before |
| C | `sip:999@<pbx>` (unchanged rule) | the caller's number, as before |
| C, with `sip_destination = ""` | the line's configured `msisdn`, else the caller's number (unchanged) | as before |

FreePBX: one inbound route per DID (`901`, `919000000001`), or a catch-all for lines without a DID.

## Dial-out (PBX → bridge)

The PBX sends `INVITE sip:<dialled number>@<bridge>` with `From: <sip:<caller ID>@…>`.

| `From` user | Candidate lines | Placed on | All candidates busy | No candidate up |
|---|---|---|---|---|
| `901` or `+901` | A | A | `503` | `503` |
| `919000000001` or `+919000000001` | B | B | `503` | `503` |
| `9010`, `01`, an extension, empty | A, B, C | first idle, as before | `503` | `503` |

- The dialled number reaches the carrier unchanged. The carrier shows the SIM's own number to the called party.
- With call waiting on, a candidate with one answered call takes the dial-out on its second slot before any refusal.
- A CANCEL from the PBX before the answer abandons the attempt on the chosen line (`487` to the PBX, `CANCEL` to the carrier); no other line is tried.
- In SIP server mode there is no PBX, and the `From` user (a registered handset's account name) never chooses the lines: every row behaves like the last one.
- Refusals before line choice are unchanged: `403` (`[outbound]` off, or an unregistered phone in SIP server mode), `400` (no destination), `484` (invalid destination).

FreePBX: put the DID in an extension's **Outbound CID**, an outbound route's **Route CID**, or a trunk's **Outbound CallerID**. To fall back to another trunk when the line is busy, list that trunk after the bridge in the outbound route: `503` makes FreePBX try it. (A handset registered in SIP server mode gets `486 Busy Here` when every line is busy instead; there is no PBX and no other trunk.)
