# Live verification log: call waiting and hold propagation (#217)

One row per run. Synthetic identifiers only: no real numbers, IMSI or ICCID. Callers are "A" and "B", two handsets on other networks.
Times are IST.

Rig: the local Vodafone line (VoWiFi over the ePDG, IPv6, TCP to the P-CSCF), `[sip_server]` mode. The phone is a softphone registered as `1002`, which has its own call waiting, hold, swap and merge.
Config: `call_waiting = true`, `propagate_hold = true`.
Build: image `gsm-sip-bridge:166-cw-us4`, from `e75175d`. The two later commits (`2517f07`, `b46b44b`) change only tests and docs, so the runtime matches the branch head.

| Date | Line | Check | Outcome |
|---|---|---|---|
| 2026-11-29 | Vodafone | B calls while A is answered, with call waiting **off on the SIM** | The carrier never sent B's INVITE to the bridge. B heard the network's busy message. Call waiting is a subscriber service in the carrier, so it has to be on for the SIM as well as in the bridge. |
| 2026-11-29 21:13 | Vodafone | B calls while A is answered, with call waiting on for the SIM (SC-001) | B's INVITE arrived. Agent A logged `offering a waiting call` behind A and sent `180` with `Alert-Info: <urn:alert:service:call-waiting>`. Agent B rang the phone. Caller B cancelled 4 s later (Q.850 cause 16), during the network's "the number is busy on another call" announcement. |
| 2026-11-30 08:04 | Vodafone | B calls while A is answered; the phone answers B with plain **Answer** | Ringing as above. At 08:05:31.213 the phone sent a `BYE` for A (PJSIP `trigger=rx_msg BYE`), and answered B 53 ms later. The bridge passed the BYE to the carrier (`pbx_hangup`). The softphone ended A itself; no hold re-INVITE came from it. |
| 2026-11-30 08:21 | Vodafone | A answered, B waiting, answered with **Hold & Answer**, then 4 swaps (SC-001, SC-003, SC-006) | B rang as a waiting call. Answering B held A at the carrier: `sendonly` re-INVITE, `200` with `recvonly`, ACK; 0.38 s from the phone's hold to the carrier's `200`. Swaps at 08:21:25, :27, :30 and :35: on each, the bridge sent a resume for one call and a hold for the other at the same time, and the carrier accepted every one within 0.5 s. No `491`, `481` or Timer B in the trace. Both calls ended by the callers (B 08:22:14, A 08:22:16). |
| 2026-11-30 08:48 | Vodafone | A answered, B waiting, Hold & Answer (SC-001, SC-002) | B rang as a waiting call. Answering B held A at the carrier (accepted in 0.42 s). B ended at 08:50:01, A at 08:50:11. Both media verdicts `both-ways`. User reports audio fine both ways on both calls. |
| 2026-11-30 08:50 | Vodafone | A answered, B waiting, Hold & Answer, swap, then **merge** on the phone (SC-001, SC-003, SC-006) | B rang as a waiting call. Answering B held A (accepted in 0.54 s). A swap at 08:50:57: resume A and hold B, both accepted. Merge at 08:51:05: the phone resumed B, so both calls ran `sendrecv` at the carrier and the phone mixed them. Both calls ended at 08:51:48. Both media verdicts `both-ways`, with 709 to 1803 packets each way. User reports audio fine at all three ends while merged. |
| 2026-11-30 08:57 | Vodafone | B answered; the phone dials out to a third number while B is up (US4, SC-006) | Agent B relayed the dial-out (`relaying a registered phone's dial-out attempt`) and took the new control connection while B's was up. The phone held B, and the carrier accepted the hold (0.38 s). Agent A sent the outgoing INVITE on the same line (`out-22`) at 08:57:48. The carrier answered `183`, `180`, then `200` at 08:57:54, and the call was bridged. Five seconds later the phone resumed B (accepted, 0.42 s). Both calls carried audio both ways (B: 333 / 576 packets, outgoing call: 492 / 617). B ended at 08:58:06, the outgoing call at 08:58:07. User reports both fine. |

## Findings

- **The carrier refreshes the session after every hold change.** After each hold or resume we send, Vodafone's call server (`RTAS100`) sends its own re-INVITE without SDP. The bridge answers it with the direction it last sent (`sendonly` while held, `sendrecv` once resumed). It does not fall back to `sendrecv`, so the held call stays held. Each one completed with its ACK.
- **The carrier changes the RTP source around holds.** The carrier-to-veth stream changes SSRC a few times during swaps, and once goes back to a source it had retired. The relay follows each change (`a retired source is sending again`), and the user heard no gap.
- **Answer versus Hold & Answer is the phone's choice.** With plain Answer, this softphone ends the first call itself (`BYE` 53 ms before the `200` for B). The bridge has no part in that. The docs should tell users to use Hold & Answer.
- **Low phone-side packet count, not reproduced.** In the 08:04 and 08:20 to 08:22 runs, call A's verdict was `receive-only`. Agent A saw only 33 to 142 packets from the phone against 607 to 2306 from the carrier, and logged the call as failed. In the 08:48 and 08:50 runs, with the same callers and phone, the verdict was `both-ways` on every call, and the user confirmed audio both ways. The carrier's AMR-WB packing (compact or octet-aligned) is not the cause: both packings appear on each side of the change. The phone re-registered from a new port between the runs (41282, then 37059, then 56269), so the earlier counts may be from the softphone's previous session. Not investigated further.

## Not run

- **Jio Pi:** not run. This rig only. SC-001 asks for each tested carrier, so Jio is still open.
- **Third call while two are up (FR-002):** not run. It is covered by the admission tests.
- **Dial-out while every line is busy (SC-005):** not run. The one-line rig has a second slot, so a dial-out with one call up goes out (row 08:57). Getting `486` needs two calls already up on the line. It is covered by the `choose_and_place` tests.
- **Five consecutive swaps (SC-003):** four were run in one call pair (08:21), and one more plus a merge at 08:50. The 2 s audio limit was not timed: each carrier `200` came within 0.6 s, and the user heard no problem.
- **No gap over 500 ms (SC-002):** not measured. The user reported no gap on the first call while B rang, was answered and was ended.
- **Hold on a single call with `call_waiting = false` (US2), and both settings off (SC-004):** not run live. Both are covered by the automated tests.
- **Web UI held marker:** not checked during the calls.
