# Release Notes

<!-- Rename this "## Unreleased" heading to the real "## vX.Y.Z" at release
     time — publish.yml's notes extractor matches ^## v${TAG}$ exactly, so an
     "Unreleased" heading is not picked up for the GitHub release. -->
## Unreleased

- **A VoWiFi line moves off an ePDG that stops answering** -- A line's ePDG address was resolved once when the line started, so an address that never answered IKE kept the line down until the container was restarted: 7.5 hours on Jio on 2026-12-15. The supervisor also counted charon's own retransmits as the ePDG being busy, so it never declared such an attempt stuck. Now only messages from the ePDG count, a half-open IKE_SA with nothing from it for 200 seconds is rebuilt, and the rebuild resolves the ePDG name again and moves the line to an address that has not gone silent (`ePDG <old> is not answering; moved to <new>`). Once the line has been up, the underlay guard still holds that rebuild for up to 15 minutes while the ePDG is silent. A configured `[vowifi].epdg_ip` is never moved. See `docs/operations.md`. Verified live on the Jio Pi: started on an ePDG address that never answers, the line moved to the working one 210 seconds in and registered 4 minutes after start, with no restart. The steady-state path (behind the underlay hold) is covered by tests only (#278).
- **Optional: a VoWiFi line rekeys its IKE_SA when the ePDG restarts its message IDs** -- Some ePDGs start numbering their requests on a live IKE_SA from 0 again; charon ignores them, the ePDG drops the SA about 40 seconds later without telling us, and the line was down for some 4 minutes while charon retransmitted and the tunnel was rebuilt. With the new `[vowifi].epdg_msgid_reset_rekey = true` (off by default, strongSwan engine only) the supervisor follows charon's log every 2 seconds and asks for an IKE rekey at the first such request, while the ePDG still answers; a completed rekey keeps the tunnel, its address and the registration. The attempt and its outcome are logged, and a rekey the ePDG does not take is followed by the ordinary recovery.

## v8.28.0

- **VoWiFi modem SIM-drop recovery** -- When a modem-backed VoWiFi line's SIM falls off the modem's bus, its agent exits with `did not answer its sync` (or, when the modem still answers, `AT+CIMI failed`) in a 5-second loop that nothing ended, because the existing `AT+CSIM` recovery does not count those exits. With the new `sim_drop_recovery` option on (globally under `[vowifi]`, or per `[[vowifi.line]]`, which wins either way), the supervisor now stops the line's `vowifi-usim-bridge`, confirms with `AT+CPIN?` that the SIM is not ready, cycles the radio (`AT+CFUN=0`, then `1`), waits for SIM ready and a network attach, and lets the bridge and agent restart. It waits for a call to end first, never cycles a modem whose USB node is gone, spaces attempts by a doubling backoff, caps them per window, and raises a `module_lifecycle` alert (unit `<line>:sim-drop`) on a failed attempt or at the cap, cleared when the line registers. Off by default, per deployment, taking effect when the container is recreated; the always-on `AT+CSIM` / stall recovery is unchanged. Tuning keys `sim_drop_fail_threshold`, `sim_drop_radio_off_sec`, `sim_drop_ready_timeout_sec`, `sim_drop_max_attempts`, `sim_drop_window_sec`, `sim_drop_backoff_sec` and `sim_drop_idle_wait_sec` are in `docs/configuration.md`. Covered by tests only; not yet verified on hardware (#272).
- **The web UI's "Active alerts" banner clears when the line recovers** -- When an alert's Discord notice was not sent (the category is off, as `registration_loss` and `tunnel_failure` are by default, no webhook is configured, or the send failed), the banner and `gsm_sip_bridge_critical_event_active` stayed up until the bridge restarted, although the event timeline showed the alert resolved. Both now follow the line's condition, whatever became of the notice. Covered by tests (#262).
- **A modem line keeps taking calls while it waits for its port before a full registration** -- A full registration on a modem-backed line waits up to 30 seconds for the modem's port when `vowifi-usim-bridge` or the SMS sweep holds it or it is missing. That wait blocked the agent, so calls arriving meanwhile were refused with `503`. It now runs in the background, and the line keeps serving calls and reports itself registered meanwhile; a port taken again just before the registration opens it sends the line back to waiting, and a failed wait counts as before. The registration itself still takes its few seconds, and still waits for a call to end. Card-reader lines are unchanged. Covered by tests (#261).
- **A line whose own AT worker is stuck on the modem port restarts at its next full registration** -- An AT command that hung in `read(2)` after a modem was re-plugged left its worker holding the port's lock until the process ended. The agent took that lock for `vowifi-usim-bridge`'s, waited it out 30 seconds at a time, and exited only after six failed registrations: about 5 minutes without service. Now, once such a worker of the agent itself has been given up on for 32 seconds, an open it blocks fails at once with `an AT worker of this process is stuck on the port and holds its lock; this line needs to be restarted`, and the first full registration that meets it ends the agent, so the supervisor restarts it. Until a registration needs the modem (a refresh the carrier does not challenge does not), the line is not restarted and the port stays locked, so the SMS sweep, signal polls and `vowifi-usim-bridge` cannot use it. The `vowifi-usim-bridge is probably mid-EAP` warning now appears only for another process's lock. Covered by tests (#261).
- **A modem line rides out a modem that is briefly out of reach** -- When the carrier challenged a refresh while a modem-backed line's modem could not be reached (unplugged, re-enumerating, not answering, or its SIM not ready yet), the line dropped a registration that still held and registered in full, refusing calls while it waited for the port. It now does what a card-reader line has done since #233: it retries the challenge for up to 30 seconds, then keeps the registration and its calls, checks the modem every 5 seconds to a minute, and refreshes in place once the modem is back. It registers in full only when the registration is about to end with no call up. The log lines and `vowifi-status` (`last_refresh: awaiting-card`) are the card-reader line's. A SIM error (`AT+CSIM failed`) still registers in full at once, and six failed full registrations still restart the agent. Verified live with the modem unplugged for about 4 minutes across a challenged refresh: the line kept its registration, carried two calls, and re-authenticated in place 5 seconds after the modem was back; a busy port, a SIM not ready yet and VoLTE lines are covered by tests only.
- **Keypresses on transcoded IMS calls are marked as new events** -- On a VoWiFi or VoLTE call that the bridge transcodes, the first RTP packet of each DTMF keypress sent on now carries the RTP marker bit, as RFC 4733 describes, so a carrier IVR can tell two presses of the same digit apart. Before, no keypress packet was marked, and a carrier IVR rejected a code the bridge had forwarded digit for digit. Calls the bridge forwards without transcoding already kept the PBX's own marking and are unchanged. Covered by unit tests, and seen on the wire on a live VoWiFi call; whether this changes how a carrier IVR reads a code is not yet shown.

## v8.27.0

- **A DID per VoWiFi or VoLTE line, for inbound routing and for choosing the line of a dial-out** -- A new per-line `did` key in `[[vowifi.line]]` and `[[volte.line]]` (an optional `+`, then digits) works in both directions. Inbound, the line's calls reach the PBX with that DID as the Request-URI user, ahead of `[bridge].sip_destination`, so FreePBX can route each line to its own destination; without one, the destination is chosen as before (`sip_destination`, then the line's own number, then the caller's). Outbound, a dial-out whose caller ID (the `From` user) equals a line's DID is placed only on the lines with that DID, ignoring a leading `+`; with FreePBX, set the DID as the outbound caller ID of an extension, route or trunk. If no line has that DID, every line is tried as before. When every line with the DID is busy or out of service, the call is refused `503` and no other line is tried, so FreePBX can try the route's next trunk. The web UI shows each line's DID on its tile. Circuit-switched lines have no per-line settings and no `did`, and SIP server mode ignores `did`. Verified live with FreePBX on two VoWiFi lines: inbound calls reached the PBX on each line's DID, and on `sip_destination` for a line without one; dial-outs with each DID as caller ID went out on that line, and one without a matching DID used the usual line choice. The `503` fallback and VoLTE lines are covered by unit tests only.
- **An EC25's SIM no longer wedges after registering** -- Since SMS over IMS, a Quectel EC25 lost its SIM and AT port within about 30 seconds of a modem-backed line registering, while the health check still said `healthy`. The line's two SIM reads of SMS settings are now separated by a fresh USIM select, and the watchdog's startup allowance rises from 630 to 640 seconds to cover it. Verified live on an EC25 on Jio for one 10-minute run, with an SMS sent afterwards; the health check still does not notice a dead modem port (#254).
- **Send SMS over IMS** -- VoWiFi and VoLTE lines can now send SMS from a box on each line's card in the web UI, resending each part until the service centre confirms it, and `[sms].enabled = false` switches sending off too (new keys `[sms].outbox_capacity` and `sms_rp_ack_timeout_sec`, see `docs/configuration.md`).
- **Breaking (storage and output): sent SMS are stored, shown and reported** -- Every SMS sent is kept in a new `sms_outbox` table, listed on a new **SMS Outbox** page and its outcome posted to the `[sms]` Discord webhook like a received text; **upgrade:** the received-SMS table `sms` becomes `sms_inbox`, the `recent_sms` view lists both directions with renamed columns, the SMS page moves to `#/sms-inbox`, and two SMS metrics gain a `direction` label (see `docs/operations.md` and `docs/observability.md`).
- **Delivery reports for sent SMS** -- With `[sms].request_status_reports = true` (off by default), each SMS sent over IMS asks for delivery reports, and the SMS Outbox and a second Discord notification show whether it was delivered, partially delivered, undelivered or unknown; **upgrade:** the store moves to schema v9 on start.
- **Call waiting on VoWiFi and VoLTE lines** -- With the new `call_waiting` setting on (globally under `[vowifi]`, inherited by `[volte]`, or per line), a line carries two calls: a second carrier call to a line with an answered call rings the phone or PBX as a separate call, with `Alert-Info: <urn:alert:service:call-waiting>` in the carrier's `180`, and a dial-out may use a busy line's second slot once no line is idle. A third call, or one offered while the line's call is still ringing, gets `486 Busy Here`. The phone or PBX holds, swaps and mixes the calls itself. Off by default; with it off a line keeps one call, as before. Needs this release's image: PJSIP is now built with room for 64 calls, and the bridge refuses to start a line with call waiting on a PJSIP that cannot hold its calls (#217).
- **A hold from the phone or PBX reaches the carrier** -- When the phone or PBX holds a bridged VoWiFi or VoLTE call, the bridge now holds the carrier leg the same way with a re-INVITE (`sendonly` keeps the PBX's hold music flowing to the far party, `inactive` stops both) and resumes it with the phone; before, the far party kept a live path to the phone's microphone. It applies to every IMS call, with or without call waiting, and is on by default; `propagate_hold = false` keeps a phone hold local, as before. A carrier that refuses the hold leaves the call up, with the phone's hold still applied to what is sent. Status and the web UI mark a held call (#217).
- **A carrier's session-refresh UPDATE is accepted** -- About a minute into an answered inbound call, Vodafone sends a body-less `UPDATE` with `Session-Expires: 7200;refresher=uac` to put the call on a session timer, and the bridge refused it `405 Method Not Allowed`, contradicting the `Allow` its own `200 OK` had sent. Such an `UPDATE` is now answered `200 OK` on the same terms as a session-refresh re-INVITE: it starts, re-arms, hands over or drops the call's session timer, and later requests on the call go to the `UPDATE`'s `Contact`. A call the carrier then stops refreshing is ended at the agreed interval (about 2 hours at Vodafone's 7200 s), as one whose timer a re-INVITE started already was. An interval below 90 s gets `422` with `Min-SE: 90`, an `UPDATE` with SDP gets `488`, and one naming no answered call gets `481`; one naming an outbound call still being set up keeps `405`. A retransmitted `UPDATE` or re-INVITE gets the answer it got before. An older one arriving late is refused `500`, so it cannot undo a newer refresh. Verified live on a Vodafone VoWiFi inbound call: the `UPDATE` 55 s after answer was answered `200 OK` with `Session-Expires: 7200;refresher=uac` and `Require: timer`, and the call ran its full 2 minutes with audio both ways. A Jio inbound call on this build was answered as before, with the same `Allow`. The refusals, a later refresh, and the call ending when the carrier stops refreshing are covered by tests only (#250).
- **A stopping bridge ends its VoWiFi calls and de-registers** -- A line's IMS agent had no `SIGTERM` handler, so stopping the bridge (or the supervisor restarting the agent after a tunnel recovery) killed it on the spot: no call got a `BYE`, no de-REGISTER went out, and the carrier kept the old binding for up to an hour next to the one the restarted bridge registered. The shutdown plan also terminated each line's IKE_SA before stopping its agent, so a de-REGISTER would have had no tunnel left to go out on. The agent now ends its calls with a `BYE`, stops a call still ringing with `480`, and de-registers (`de-registered` in its log, or a warning saying why the binding is left to expire) within 15 seconds. An outbound call still being placed is cancelled, and an answer that crosses the `CANCEL` is still acknowledged and hung up before the de-REGISTER. The supervisor stops the agents before it terminates the IKE_SAs, waiting up to 16 seconds for all of them together, and before it exits it waits for the circuit-switched daemon's own shutdown (up to 13 seconds) and the SIP agent's (up to 5 seconds). Those waits are outside its teardown budget, so a deployment with many lines cannot use their time up, and the budget goes from 60 to 130 seconds, so that the default 8 lines' device deletes and IKE_SA terminates fit in it even if every one of them hangs to its timeout (a normal teardown takes well under a second). A stop can therefore take up to 164 seconds; **upgrade:** `stop_grace_period` in the compose files and `TimeoutStopSec` in the sample systemd unit go from 90 to 180 seconds, and a deployment that copied one of them should raise its own. The de-REGISTER now carries what an in-place refresh carries: the next REGISTER `CSeq`, the cached `Authorization`, the refresh's Request-URI and `P-Access-Network-Info`. Before, it took its `CSeq` from the counter the registration's other requests share, and its answer was taken by the connection's reader, so it always waited out a 5-second timeout. A network that challenges the de-REGISTER with a `401` gets the SIM's answer, or first its AUTS, on the same connection, as TS 24.229 §5.1.1.6.1 asks; T2 challenges every de-REGISTER, and left unanswered the binding stayed. A stop can take up to about 10 seconds longer, because the daemon's own drain is no longer cut short when the supervisor exits. A child the stop ended is now logged as `exited; the bridge is stopping, not restarting` instead of `exited; restarting in 5s`, and the supervisor waits up to 2 seconds for those lines before its `teardown: complete` summary, so the daemon's is no longer lost; an IMS agent's exit during a stop no longer counts toward a SIM reset or an alert. A sample systemd unit, `etc/systemd/gsm-sip-bridge.service`, runs the bridge on the host without Docker, with `KillMode=mixed` so that only the supervisor gets the `SIGTERM` and the stop runs in this order; a unit with systemd's default `control-group` signals charon and the agents at once, and the tunnel is gone before the agents can de-register. See `docs/operations.md`. The supervisor now runs its subcommands from its own executable (`GSM_SIP_BRIDGE_BIN` still overrides it) instead of `/usr/local/bin/gsm-sip-bridge` and, for `volte-cleanup`, the bare name looked up on `PATH`, so a host install needs neither the variable nor `PATH` set. VoLTE lines' carrier agents are still killed outright at stop. Verified live on two T2 VoWiFi lines (a modem SIM and a card-reader SIM), stopped with `systemctl stop` under a unit built from the sample: both de-REGISTERs were challenged, each SIM answered in about 3 seconds and both were accepted with a `200` (the binding returned with `expires=0`). Every child, the daemon included, logged `exited; the bridge is stopping, not restarting` before `teardown: complete`. All 30 teardown steps completed with nothing left unreleased, and the stop took about 15 seconds with no `SIGKILL` (#256).
- **A phone dialling out with every line busy now gets busy, not "service unavailable"** -- In SIP server mode, a registered phone dialling out while every VoWiFi/VoLTE line already had a call was answered `503 Service Unavailable`, which many phones show as "service not available". It is now answered `486 Busy Here`, whether or not call waiting is on. A PBX trunk still gets `503` in that case, so the PBX can try its next trunk. In both modes the refusal is now counted as `refused_all_lines_busy`; `503` and `refused_no_idle_line` remain for no line registered or reachable (#217).
- **A BYE after a session-timer refresh no longer reuses its CSeq** -- On a call where the bridge sent its own RFC 4028 session-timer `UPDATE`, the `BYE` that later ended the call carried the same CSeq number as that `UPDATE`, which RFC 3261 forbids and a strict carrier may refuse. The bridge's requests on a call now always carry increasing numbers. Found while adding hold re-INVITEs; covered by tests (#217).
- **A modem that hangs no longer costs a modem line its registration** -- When a modem stays attached but stops answering, such as one behind a stalled USB/IP link, opening its AT port now gives up after a few seconds instead of hanging until the stall watchdog restarts the line's IMS agent, so the line stays registered as long as nothing needs the SIM. To count that bounded open, the SMS sweep's budgets rise from 35 to 40 seconds per message and from 72 to 80 seconds per pass, and the watchdog's SMS sweep budget from 90 to 100 seconds. See `docs/operations.md` (#239).
- **The reason an IMS agent was restarted is no longer lost** -- When a line's IMS agent exits, the supervisor keeps that run's log and writes the stall watchdog's report and the agent's last error to its own log, so the next start no longer erases why the line was restarted. See `docs/operations.md` (#239).
- **A modem line no longer loses its registration to a slow SIM or a stale AT reply** -- A modem SIM had only the port's 5 seconds to answer an AKA challenge, so a SIM that took longer made a registration refresh fail and the line register in full. The command that timed out was also abandoned on the port, and the modem delivered its late reply to the next program to open it (the line's next challenge, `vowifi-usim-bridge` or the SMS sweep). That program read the reply as the answer to its own first command, and every reply after it was off by one, seen as `SELECT 3F00 failed: SW=6A83`. Now every open of a modem AT port, and the next command after any AT timeout, first sends two read-only queries (`AT+CMEE?`, `AT+CSCS?`) and throws away anything that arrives before their replies. When it throws something away, it logs `discarded stale bytes before the AT channel was in step` with the byte count. A modem that does not answer them fails at open with `<port> did not answer its sync`, and the open-retry loops no longer retry it. The CS pool's fallback restart is not sent to such a modem: it logs `could not open modem port for fallback restart`, and the next restart cycle tries again. A modem SIM now gets 20 seconds for AUTHENTICATE and its GET RESPONSE, on registration, refresh and the VoWiFi EAP-AKA relay in `vowifi-usim-bridge`; every other command keeps 5 seconds. With `RUST_LOG=info,gsm_sip_bridge::ims=debug`, each AKA run logs a `SIM challenge timings` line with the time taken to open the port and to answer. To leave room for the sync, the SMS sweep's per-message budget goes from 30 to 35 seconds and its per-pass budget from 60 to 72 seconds. The stall watchdog now allows a registration renewal 9 minutes instead of 6, and an agent's startup 10 minutes instead of 7, because a full registration can answer three challenges (two resyncs and the one that succeeds), each with the longer AKA budget; a wedged line is therefore restarted that much later. Card-reader lines are unchanged. Verified live on an EC200U. A stale CSIM reply was left on the modem port, then a modem-backed VoWiFi line's IMS agent was restarted. The previous build failed `SELECT 3F00 failed: SW=6A83` and the line was back only 36 seconds later. This build discarded the reply on open and registered 8 seconds after the restart, in 2 out of 2 runs. With a stale reply left before `vowifi-plmn`, the previous build failed 3 out of 3 times with `no IMSI in response`, and this one read the right network each time. EAP-AKA through `vowifi-usim-bridge` brought the ePDG tunnel up as before, and the sync adds about 2 ms to an open. The 20-second AKA budget is covered by tests only, because no local SIM takes longer than 5 seconds to answer (#237).
- **A card-reader line's supervisor slows down while its SIM is out of reach** -- While the card in a PC/SC reader could not be reached, the supervisor restarted the line's IMS agent every 5 seconds and re-initiated the ePDG tunnel about every 50 seconds, each attempt failing on the card: about 600 restarts and 70 failed carrier logins an hour. A rebuild could also tear down a tunnel that was still up, which then could not be built again without the card. Now agent restarts back off from 5 seconds to 2 minutes, a missing tunnel is tried at once, then after a minute, then every 2 minutes, and a rebuild that would tear down an established tunnel waits for the card. The supervisor checks the card every 5 seconds, so an agent waiting to be restarted starts again as soon as the card is back, and one that kept running unregistered is restarted then. It logs one line when the outage begins and one when it ends, and the tunnel-failure alert names the card while it lasts (`SIM card out of reach, tunnel attempts slowed until it is back`). For this, `vowifi-plmn` now exits `3` when the card cannot be reached. Modem-backed lines are unchanged. Verified live with the reader unplugged for about 9.5 minutes: the agent was restarted 9 times, at 5, 10, 20, 40 and 80 seconds and then every 2 minutes, and the line registered again 9 seconds after the reader came back. With the card out and the line's only P-CSCF unreachable, the rebuild was held and the tunnel kept for 10 minutes with no new IKE_SA attempted; when the reader came back, the supervisor restarted the agent, which had kept running through the outage unregistered, and the line registered again 11 seconds later. Paced tunnel initiations for a missing IKE_SA are covered by tests only (#233 follow-up).
- **A card-reader line rides out a SIM that is briefly out of reach** -- When the carrier challenged a registration refresh and the card in the PC/SC reader could not be reached at that moment (reset by another program, pulled, the reader dropping off USB, or pcscd stopping), the line gave up a registration that still held and registered in full, and a full registration that kept failing for the same reason restarted the agent after six tries. The line now asks the card the same challenge again for up to 30 seconds. If the card is still out of reach, it keeps the registration, checks the card locally, refreshes in place once the card is back, and registers in full only when the registration is about to end with no call up. A full registration that fails only because the card is out of reach is retried on the usual backoff and no longer counts toward the agent's exit after six failures, since a restart cannot bring the card back; the line still shows as unregistered and the registration-loss alert still fires. The ePDG tunnel needs the card too: if it has to be rebuilt while the card is out, that fails, and the line stays down until the card is back. `vowifi-status` shows `last_refresh: awaiting-card` while the line waits. Modem-backed lines are unchanged. Verified live with the reader unplugged: the full registration failed as `SIM card unreachable` and was retried uncounted, and the line registered again 7 seconds after the reader came back. The agent was not seen running past six such failures live, because the test's way of forcing a full registration also made the tunnel rebuild; that part, and the challenged refresh (the local carrier does not challenge refreshes), are covered by tests only (#233, completing #232).
- **A card-reader line no longer breaks its own SIM answers** -- Every time the bridge finished with the card in a PC/SC reader (a registration, a challenge answer, the start-up MCC/MNC read, `pcsc-list`, or another card-reader line looking for its own card) it reset the card, so whatever else was using it failed with `The smart card has been reset`. On a registration refresh that made the line drop a registration that still held and register again in full. The bridge now leaves the card as it found it, and answers a challenge in one exclusive exchange with the card, so another program on the same card can no longer come between the bridge's commands. Modem-backed lines are unchanged. Verified with a two-process reproduction on a real reader; a challenged refresh is covered by tests only, because the local carrier does not challenge refreshes (#232; the rest of #232 is #233).
- **Modem-backed VoWiFi lines can use the host's pcscd** -- On a host whose own pcscd runs (such as systemd's `pcscd.socket`), a modem-backed line made `[vowifi].pcscd = "auto"` start the bridge's own pcscd, which refused to start next to the host's, so the bridge exited after four attempts with an error that blamed the vpcd port. `auto` now uses the host's pcscd whenever it answers, and `external` is no longer limited to card-reader lines: the host's pcscd loads the vpcd reader from `/etc/reader.conf.d/vpcd`. pcscd reads that file only when it starts, so a host pcscd already running before the bridge first wrote it needs one `systemctl restart pcscd.service`; until then startup fails with an error that says so. The distributions' vpcd driver has 2 slots, so the host's pcscd serves at most 2 modem-backed lines; card-reader lines take none. Startup now checks every modem-backed line's vpcd port, with either pcscd, and fails naming the first line without a slot, where before that line's `vowifi-usim-bridge` retried `Connection refused` forever. While the host's pcscd is used, the bridge holds a PC/SC context open so that a socket-activated pcscd does not exit between registrations. When the bridge's own pcscd fails to start, the error now quotes pcscd's last log line (#227).
- **A second call to a line whose call is still ringing gets busy at once** -- While an incoming VoWiFi or VoLTE call was ringing the phone or PBX, or answered without SDP and waiting for the carrier's ACK, an INVITE for another call to the same line was ignored without any response. Over the TCP signaling connection the network does not resend it, so the second caller heard ringback until the network's own timeout, and the call never reached the busy check. It is now refused `486 Busy Here` straight away, the same as a call offered during a connected call, recorded in the call history as not answered, and the ringing call is not affected. With `vowifi.respond_on_client`, everything the bridge answers while a call rings or waits for its ACK, including the `200 OK` to the caller's `CANCEL`, now goes over the client connection like its other answers; before, it went to the socket the request arrived on. On T2 the network itself returns busy to a second caller and never sends the bridge the INVITE, and `respond_on_client` is off there, so this is covered by unit tests only (#224).
- **`siptest` answers a far-end hang-up and refuses mid-call renegotiation** -- While a call was connected, `siptest` never read the SIP socket for requests: a `BYE` from the far end went unanswered (the peer retransmitted it for about 32 seconds) and the call ran out its full configured length, and an inbound call's `BYE` sat unread until the call was over. It now answers the `BYE` with `200`, ends the media at once, sends no `BYE` of its own, and records the call as `remote_bye` with the media it carried so far, on outbound and inbound calls alike. A `re-INVITE` during a call is refused with `488`, and an `UPDATE`, which `siptest` does not advertise, with `405`; the call carries on either way; `OPTIONS` keepalives are still answered. A `BYE` for a dialog that has just ended, whether retransmitted or crossing siptest's own hang-up, is answered for 32 seconds, and any other in-dialog request gets `405` instead of silence. An INVITE for a dialog siptest no longer has (a re-INVITE that crossed its hang-up) is refused with `481` instead of being taken for a new inbound call, and a duplicate of the INVITE that set a call up is ignored. Fixes the media wait, which ignored an external stop and slept for the whole duration, and the tone report, which expected symbols for the configured length instead of the time the call actually ran. Requests are now accepted only from the bridge's address everywhere siptest reads them, including while an inbound call rings or is connected: before, only the listener checked, so another host could answer-probe a ringing call with `OPTIONS` or `CANCEL` it. Covered by tests against a scripted peer in both directions; not run against a live carrier.
- **`url` 2.5.9 for RUSTSEC-2026-0592** -- The `url` crate, which the bridge only reaches through `reqwest` (and `wiremock` in tests), is updated past a stack overflow in `Url::origin()` on deeply nested `blob:` URLs. Neither the bridge nor `reqwest` calls `Url::origin()`, so no running bridge was exposed; the update unblocks `cargo deny`. The FFI bindings `pjsua-sys` generates with bindgen are byte-identical to before.
- **`serde_json` 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650** -- `serde_json` is updated past two flaws in its `RawValue` handling, which `axum` turns on: crafted JSON could skip validation or overflow the stack.

## v8.26.0

- **Carrier hold and resume are followed on bridged calls** -- When the far party puts a VoWiFi or VoLTE call on hold or takes it off hold, the bridge now accepts the carrier's re-INVITE instead of declining it `488`: while held it sends no audio to the carrier, and after the resume the far party is heard again, even when the carrier goes back to the RTP stream it used before the hold. The phone or PBX is not told about the hold. A hold no longer counts as thousands of lost packets in the call's figures and RTCP reports. Still declined: a re-INVITE that moves the media address or drops the running codec, a hold sent as `UPDATE`, and any change on a forwarded AMR call. Verified live on T2 VoWiFi, outbound and inbound (#221).
- **Transcoded AMR calls keep to the carrier's `mode-set`** -- The bridge always encoded AMR-WB at 12.65 kbit/s and AMR at 12.2 kbit/s, even when the carrier's SDP allowed only other modes, which a carrier may discard. It now encodes in the highest allowed mode up to those rates, or else the lowest one above, both at call setup and after a carrier re-INVITE that narrows the set. Covered by unit tests.
- **A card-reader line no longer drops out after a restart, and can use the host's pcscd** -- With only physical card readers, the supervisor treated its freshly started pcscd as ready straight away, and read the line's MCC/MNC from the card about 50 ms later. pcscd's socket did not exist yet, the read failed, and the line was skipped until the next restart; the SIP agent then logged `control channel not bindable yet` every 30 s. The supervisor now waits until pcscd accepts connections, retries the card read every 5 seconds for about 70 seconds, and logs `vowifi-plmn`'s own error on each failure, with IMSIs in it masked. The new `[vowifi].pcscd` setting (`auto`, the default; `managed`; `external`) chooses who runs pcscd: on a host that runs its own, such as systemd's `pcscd.socket`, a deployment with only card-reader lines now uses it instead of starting a second pcscd on the same socket. Modem-backed lines and the Docker image keep the bridge's own pcscd. Found live on 2026-11-18 after a restart; verified live in all three modes on a host with `pcscd.socket` (#218).
- **Breaking: numeric day-of-week in `scheduled_restart.cron` now follows standard cron** -- `1` was Sunday and is now Monday, `0` and `7` are Sunday, matching `docs/configuration.md`. A schedule written with weekday names (`MON-FRI`) or with no weekday restriction, such as the default `0 1 * * *`, is unaffected. A schedule that is rejected at startup is now the same one the scheduler would reject, so a 4-field expression no longer passes validation and then never arms.
- **Breaking (API): the web UI's "Today" is the browser's day** -- The calls summary counted "today" from the bridge host's midnight and labelled the tile with the host's UTC offset. It now counts from the browser's own midnight, like every other time the UI shows, and the label is just "Today". `GET /api/calls/summary` takes the start as `?since=<RFC 3339>` (the last 24 hours without it) and no longer returns `today_start` or `host_utc_offset`.
- **Breaking (output): date and cron libraries replaced** -- `chrono`, reported unmaintained (RUSTSEC-2026-0543) with no fixed release, and `cron`, which depended on it, are replaced by `jiff` and `croner`; this unblocks `cargo deny`. Timestamps the bridge stores and sends (call and SMS records, the web UI API, Discord alerts, status output) now end in `Z` rather than `+00:00`; rows written before still read and filter correctly, and sort correctly except against a new row from the same second. The event timeline's stored format is unchanged. A very large `alerts.event_retention_days` no longer panics the prune task. Scheduled-restart timing across daylight-saving changes is unchanged and now tested.

- **Keypresses reach the far end on outbound VoWiFi and VoLTE calls** -- The bridge's SDP offer to the carrier had no RFC 4733 `telephone-event`, so the carrier's answer had none either, and every DTMF digit the phone sent on a call it placed through the bridge was dropped at the IMS agent: a voice menu on the far side heard nothing. Found on a live outbound T2 call. The offer now includes `telephone-event` at 16 kHz (payload type 105) and 8 kHz (100), the relay sends keypresses with the payload type the carrier's answer accepted, and a keypress that still has nowhere to go is logged as `dropping a DTMF keypress` instead of vanishing silently. A keypress also keeps its length when the two legs' `telephone-event` clocks differ, for example a 16 kHz phone side facing an 8 kHz carrier: its duration is re-counted in the receiving leg's clock instead of being halved or doubled. The offer the bridge sends when it answers an INVITE that has no SDP gets the same change; the `ims-call` and `volte-call` test calls offer exactly what they did before. Verified live on T2: an outbound VoWiFi call's answer accepted `telephone-event/16000` and the far end recognised the digits pressed. Other carriers have not been called with the new offer, and the offerless-INVITE path is covered by unit tests only (#215).
- **A VoWiFi line no longer stays deaf after an uplink outage** -- When a tunnel lost during an uplink hold came back, the supervisor restarted the IMS agent only if the carrier had also moved the P-CSCF. With the same P-CSCF the agent kept the registration it had made from the old tunnel's address, which no longer existed: the web UI and metrics showed the line registered, outgoing calls failed with `RTP socket bind failed: Cannot assign requested address`, and incoming calls did not arrive until the next scheduled registration refresh, up to 50 minutes later. The supervisor now restarts the agent once when such a tunnel is up and the hold is over, logged as `IKE_SA re-established after an uplink hold`. Found live on T2, where a line was unreachable for 18 minutes; covered by supervisor unit tests, live verification of the fix is pending (#212).
- **A newly sent SMS with identical text is no longer mistaken for an old delivery** -- IMS and modem reception now preserve the original seven TP-SCTS timestamp bytes and include them in the shared deduplication key. Multipart completion and expiry retries retain each part's original key, including when parts have different timestamps. This prevents old modem copies from suppressing parts of a later identical SMS. Verified by parser, modem and loopback IMS regression tests and repeated identical three-part SMS on a live line (#206).
- **Multipart SMS copies no longer get stuck in modem storage after IMS delivery** -- After relaying a complete SMS, the bridge now confirms the deduplication claims for every received part. Earlier parts previously remained unconfirmed, so reading their modem copies repeatedly consumed the sweep budget and left the records in storage. Pending parts and failed relays keep their existing retry behavior. Local regression tests pass, and no modem fragments reappeared after a subsequent live restart. The carrier's rejection of RP-ACK reports remains a separate issue (#206).
- **Long calls survive a carrier's session-refresh re-INVITE** -- A carrier that keeps a call alive by refreshing its session timer with a re-INVITE had every refresh declined, and ended the call when the timer ran out; on T2 that cut an outbound call after about 17 minutes. The bridge now answers such a refresh without touching the audio path, on outbound and inbound calls alike, and still declines a re-INVITE that really changes the media. The reason a carrier gives when it ends a call is now logged as `carrier_reason`. Verified live on T2: a 22-minute outbound VoWiFi call survived the carrier's refresh at 15 minutes, which came without SDP, with audio both ways; a refresh with SDP is covered by tests only (#208).
- **Web UI learns the line's number from IMS** -- VoWiFi and VoLTE lines now show the telephone identity from `P-Associated-URI` after an accepted registration or renewal, using the existing REGISTER response with no additional network or modem query. A configured `msisdn` mapped to the line takes priority. A renewal that omits the identity keeps the previous number; a replacement identity or full registration updates or clears it. Loopback registration and Web UI tests cover the data path; live carrier verification is pending (#203).

- **The web UI has a favicon and Bridge logos** -- The management web UI now shows the Bridge favicon and logos, so its browser tab is recognisable among others.

## v8.25.0

- **Dependency updates** -- PJSIP 2.17 (fixes 14 published security issues; upstream also changes SIP timing: INVITE transactions linger briefly to absorb retransmissions and 200 OK retransmissions are off), Alpine 3.24 for the bridge and cellular-internet sidecar images, Rust 1.99.1, reqwest 0.13, rusqlite 0.41 (SQLite 3.54.1), prometheus 0.14, rand 0.10, toml 1.x, alsa 0.12, bindgen 0.73, and about 100 locked packages refreshed within their version ranges. reqwest now validates HTTPS certificates against the operating system's trust store, so a host running the binary directly needs its system CA bundle present (the Docker image already has it). `store.db` files, `/metrics` output and config parsing are unchanged. The images build and the bridge starts in them, but a live call and tunnel check on a real SIM is still pending for PJSIP and Alpine.
- **Carrier AMR packets are reordered before decoding** -- Agent A now waits up to `[audio].rtp_reorder_wait_ms` (default 40 ms, `0` disables waiting) for a missing packet on the carrier AMR-to-SIP/PBX transcoding path, for both VoWiFi and VoLTE. Receiving it or reaching the deadline releases all buffered packets in sequence order, skipping missing packets. Transcoding retains the carrier RTP sequence numbers and media timeline for Agent B's PJMEDIA, including loss and silence gaps; timestamps are scaled only when the codec clock rate changes. The reverse direction and AMR passthrough are unchanged. Verified with loopback RTP and real AMR codecs; live carrier verification is pending.
- **Gm state recovers when the IMS agent restarts** -- A restarted agent never told the daemon its Gm signaling connection was up, so a line could keep showing `Gm down` on the web UI and `gsm_sip_bridge_vowifi_gm_connection_up 0` while calls worked. If the previous agent had reported Gm down, the new agent could also trigger a false `gm_connection_lost` Discord alert that never cleared. The agent now reports Gm up as soon as it starts serving a registration, which also clears an open alert, and a fresh start shows the Gm chip and gauge straight away. A successful in-place registration refresh now also ends a Gm reconnect whose confirming probe was lost.
- **A VoWiFi line no longer sticks when charon is slow to start** -- The bridge waited a fixed 2 seconds for strongSwan's charon daemon, then loaded the connections and ignored the result. If charon was not ready yet, the line retried forever with `CHILD_SA config 'ims0' not found` until someone ran `swanctl --load-all` by hand. The load now waits until charon answers, failures are logged with swanctl's own error, and a line whose connection is missing reloads it on its own.
- **A hung-up GSM line is not reused until the modem drops the call** -- When the bridge ends a circuit-switched call itself (the SIP side hung up, or a call could not be bridged), it used to treat the line as free the moment it sent `AT+CHUP`. The modem often reports nothing after a local hang-up, so a new incoming or outgoing call could be put on a line that still had a call up. The line now stays busy until the modem confirms the call is gone, either by `NO CARRIER` or by an empty `AT+CLCC` call list, which on an EC20 is normally immediate. If the call is still listed after 10 s, a module alert is sent; after 60 s the radio is cycled, and if the call is still listed the module is reset. A modem that refuses the reset keeps the line busy and is retried, and a line is never put back into service while the modem still lists a call: initialisation now checks `AT+CLCC` first and retries later if a call is up or the check fails. The module alert's recovery is sent when the line is back in service, including after a restart. A new `gsm_sip_bridge_cs_hangup_cleanup_total` counter records how each hang-up was confirmed (#160).
- **The GSM module rescan leaves running modems alone** -- Once a minute the bridge rescans USB for newly plugged GSM modules. It used to open every serial port of every modem, including the ones already in service. The worker holds its own AT port, so the scan moved on to the same modem's next port that answers `AT` (ttyUSB3 on an EC20) and took it for a new module. It then initialised that module, sending AT commands to the modem in service, and could replace the running line's slot and start a second worker on the same modem; during a call it added a phantom slot that kept retrying. Modems in service are now recognised by their USB position and their ports are not opened, and a module is never started over a slot that is in service. Based on a fix by @yecaoi (#159).
- **A resolved incident stays resolved on the web UI timeline** -- An alert's raise was filed on the timeline by its Discord delivery task, which runs after the report that decided it, while its resolve was filed at once when the condition cleared. A delivery still in flight when the line recovered, or a repeated one after a delivery that failed or was skipped (as it always is with that category's Discord alert off, the default for registration loss), could file its raise after the resolve and reopen the incident, so the line showed an open alert until its next recovery. Raises are now filed when the transition is decided, in report order, and the Discord send no longer touches the timeline; module-lifecycle and line-discovery alerts are filed the same way (#179).

## v8.24.0

- **The idle OPTIONS keepalive is off by default** -- The IMS agent no longer sends a SIP `OPTIONS` to the P-CSCF every 120 s on an idle line. `[vowifi].gm_options_keepalive = true` restores it, for both VoWiFi and VoLTE lines. A dead Gm connection is still found by the reg-event `SUBSCRIBE` confirm probe, a failed send, the repair ladder or the registration renewal, and `gm_connection: up` now means no failure has been seen rather than a recent answer (#164).
- **IMS registration refreshes during calls, in place** -- A scheduled renewal is now an ordinary protected `REGISTER` on the connection already in use, so it no longer waits for a call to end or replaces the connection, subscription and security associations. A call can no longer outlast its registration, even while it rings, and `vowifi-status`/`volte-status` show the refresh state. A Gm connection the network closes while idle, which Jio does within minutes, is noticed and rebuilt before an outgoing call or a refresh uses it. Details in `docs/vowifi-bridge.md`. Reported by @mironovlab (#163).
- **IMS re-authentication during calls** -- When the network answers a registration refresh with a fresh authentication challenge, the SIM now answers it in the background and the new Gm security associations are installed beside the working ones, with the protected server port unchanged. Calls, notifications and the registration-event subscription carry on throughout, and the old connection drains before it is removed. Any failure rolls the new associations back and falls back to a full re-registration, as before. Reported by @mironovlab (#163).
- **IMS registration renews on the standard schedule** -- Renewal now starts 600 seconds before expiry (halfway through a grant of 1200 seconds or less), per 3GPP TS 24.229 section 5.1.1.4.1, so a one-hour grant renews after 50 minutes instead of 55. Reported by @mironovlab (#163).
- **VoLTE always bridges, each line in its own network namespace** -- On a host with a second uplink, the default registration-only VoLTE mode could send its IMS traffic out of the wrong interface. It ran in the host's network namespace, so the kernel routed the connection to the P-CSCF over whichever IPv6 default route had the lower metric: Wi-Fi (600 under NetworkManager) beat the cellular route (1024), registration timed out and the line restarted in a loop. That mode is gone. `[volte].enabled = true` now always bridges incoming calls to the PBX or `[sip_server]`, and every VoLTE line runs in its own network namespace holding only its LTE interface, where no other uplink exists. **Upgrade note:** remove `[volte].bridge_inbound`, `[volte].status_path` and `[volte].lock_path` from `config.toml`; they are now rejected as unknown keys and the bridge will not start. A container with VoLTE enabled no longer bridges circuit-switched cards, as was already the case with VoWiFi. The `volte-register` command is removed (use `volte-listen` for manual diagnostics), `volte-status` no longer reads a status file, and the `gsm_sip_bridge_volte_registrations_total` metric is dropped. On first start each line primes its own P-CSCF cache unless `[[volte.line]].pcscf` is set. Reported by @munendra-kondeti (#165).
- **VoLTE keeps its LTE interface in the line's namespace** -- A VoLTE line whose interface could not be moved into its namespace used to start anyway, with no LTE link and no log saying why. And if the interface was re-created in the host after a USB re-enumeration or modem reset, the line stayed down until the container was recreated, because the carrier agent only backed off its renewals and never exited. The move is now verified, and a refused move is logged and the line skipped. The supervisor checks every 15 s that a running line's interface is still in its namespace; if it is gone, it stops the carrier agent and moves the new interface in before restarting it. The agent reports a missing interface by name instead of as a PDN or route failure (#165).
- **VoLTE on raw-IP modem links, and P-CSCFs of the wrong address family** -- A VoLTE line whose interface is a point-to-point, raw-IP modem link (rmnet, qmimux) could attach its IMS PDN and still have no route: no router advertisement was accepted in the line's namespace, and every registration failed with "Network unreachable". When no RA route appears on such a link, the bridge now installs a default route through the interface itself, at a metric a later RA route still beats; Ethernet-style ECM adapters are unchanged. The carrier agent also checks that the P-CSCF's address family is one the IMS PDN carries. On Jio, VoWiFi priming captured an IPv4 P-CSCF while the LTE PDN was IPv6-only; such a line now logs that mismatch and says to set `[[volte.line]].pcscf`, instead of failing every registration with "Network unreachable" (#165).

## v8.23.0

- **Read-only web UI** -- New `[webui]` section (off by default; set `enabled = true` and a `password`, then recreate the container). The daemon serves a password-protected status page on its own port, 8080 by default: one card per line with registration, tunnel and signal state, call history in both directions with per-call quality, received SMS with a copy button for one-time codes, a timeline of alerts and recoveries, and the loaded configuration with secrets redacted. It changes nothing on the bridge. Serves plain HTTP, so put a reverse proxy with TLS in front of it off a trusted LAN. Signal strength is read from each modem once a minute when no call is up (`[metrics].signal_poll_interval_seconds`, `0` to turn it off) and exported as `gsm_sip_bridge_signal_*` gauges. Outbound calls now appear in call history, and calls recorded before this release show direction as unknown, and the timeline is kept for `[alerts].event_retention_days` (default 30). The store upgrades itself to schema v6 on first start; an older bridge cannot read it afterwards.

- **VoWiFi underlay guard** -- While the path from the host to a VoWiFi line's ePDG is down, because there is no route to it or it has stopped answering, the supervisor no longer tears the tunnel down and restarts the IMS agent about every 80 s for recoveries that are only inferred from the ePDG being unreachable. Before it acts on one, it sends a single on-demand liveness check, so a real carrier fault is still repaired. A dead charon, a vanished interface or a missing namespace route is never held, and a hold ends after 15 minutes at the latest. A half-open IKE_SA negotiation is also left to charon to finish, instead of being terminated as a missing CHILD_SA. `vowifi-status` shows `uplink:` per line, the `gsm_sip_bridge_vowifi_uplink_*` metrics count holds, and `[vowifi].underlay_guard = false` turns it off. The container's strongSwan gains `swanctl --dpd`; takes effect when the container is recreated (#141).
- **SMS Discord retry** -- A text whose Discord notification fails is no longer lost. It is kept and posted again, oldest first, after the next text arrives and once an hour, marked `[Late]` with the time it was received; after 7 days it is given up on. On by default (`[sms].retry_enabled`, `retry_interval_sec`, `retry_max_age_sec`). The new `sms-status` command and the `gsm_sip_bridge_sms_undelivered` / `_abandoned` / `_oldest_undelivered_age_seconds` metrics show what is stuck. The store upgrades itself to schema v6 on first start and cannot be opened by an older release afterwards; texts that failed before the upgrade are not retried.
- **AMR passthrough** -- New `[vowifi].amr_passthrough` (off by default; turn it on and recreate the container). When an inbound call's carrier and phone legs both use AMR-WB (or both AMR-NB) with compatible parameters, the speech frames cross the bridge without being decoded and re-encoded, saving CPU and delay and keeping the carrier's audio bit-exact. Everything else, and all outbound calls, is transcoded exactly as before. `vowifi-status` shows how each call went in `media_path=`. The phone side must pass AMR through (the built-in SIP server does; stock Asterisk does not).
- **AMR passthrough on Jio** -- New `[vowifi].amr_mode_set` (`strict` by default, or `relax` / `relax_drop`; only read when `amr_passthrough` is on). Jio restricts AMR-WB to `mode-set=0,1,2,3` and phones answer without a restriction, so Jio calls were always transcoded. With `relax` they are forwarded: the codec mode request towards the phone is clamped into Jio's set, and phone frames outside it are counted in a `mode-set guard summary` log line (`relax_drop` discards them). Live on Jio, a phone sending 23.85 kbps frames outside the set had working audio both ways.
- **AMR passthrough: phones behind NAT, and renegotiation** -- A phone that re-INVITEs a forwarded call to parameters the call could no longer be forwarded under (a restricted `mode-set`, CRC, redundancy, a longer packet time, a telephone-event mismatch) now gets a `488` and the call carries on; before, the relay followed it or stopped media. New `[vowifi].amr_client_rtp_latch` (default `false`; only read when `amr_passthrough` is on): a phone behind NAT sends RTP from an address other than the one in its SDP, which the forwarder's strict source check drops, so the caller hears nothing. With the flag on, the first well-formed RTP packet of the negotiated payload type from another address re-points the call at its sender, until a packet has been heard from the advertised address. Leave it off for phones on the bridge's own network.
- **The supervisor no longer probes the P-CSCF by default** -- The line supervisor used to open a TCP connection to each P-CSCF's unprotected SIP port every tick, which no handset does, and rebuilt the tunnel after about 90 s of failures. It is now off. A new `[vowifi].supervisor_pcscf_probe` (default `false`) turns it back on. A lost default route, an exhausted P-CSCF pool and a dead peer are repaired from their own signals as before, and strongSwan's DPD now fires at `dpd_delay_sec` because the probe's traffic no longer masks it. The cost: a dead single P-CSCF, such as Vodafone IN's, is detected through the IMS agent in about 115 s plus one supervisor poll instead of about 97 s; set `supervisor_pcscf_probe = true` for the old timing. Applies when the container is recreated (#120).
- **SMS delivery reports follow TS 24.341 more closely** -- The report the bridge sends after an inbound IMS SMS now carries `In-Reply-To` naming the SMS it acknowledges (TS 24.341 §5.3.2.4), and is routed through the P-CSCF first, ahead of the registrar's `Service-Route` entries (Annex B.6). New `sms_report_pcscf_route` under `[vowifi]` and `[volte]` (default `true`; `[volte]` inherits `[vowifi]`) turns the P-CSCF `Route` off to restore the old routing. A report the network answers with a final error now logs one warning with the status, reason and any `Warning` text. This closes two conformance gaps found while investigating #140; it is not a claimed fix for the T2 report (#140).
- **A silent ePDG can no longer freeze charon** -- Every `swanctl --initiate` is now bounded by a deadline and runs as one tracked client per line, so an ePDG that stops answering cannot wedge the shared charon for every line. A client still running at shutdown is reaped before the IKE teardown, and one started while shutdown was under way is refused. In a live rig, unbounded initiates froze charon at the 12th call; the bounded form answered all 72 probes over six minutes of silence (#139, #118).
- **A registration or Gm alert always gets its all-clear** -- If a line recovered while its `registration_loss` or `gm_connection_lost` alert was still being sent, the alert was left pending forever: no all-clear was posted, and later outages on that line went unalerted. Both categories now track the same in-flight state as `tunnel_failure` (#138).

## v8.22.0

- **A PBX reject is recognised by its reason, not only its status** -- The v8.20.0 fix answered the carrier `486 Busy Here` only when the phone side ended with `486`, `600` or `603`. FreePBX turns a rejected extension into `403` or `503` instead, so the carrier still got `480`, read it as "try again", and rang the phone a second time. The bridge now reads the `Reason: Q.850;cause=N` header on the PBX's final failure response: cause 21 (call rejected) or 17 (user busy) is a reject whatever the status, and the carrier gets `486`. Without that header nothing changes. New optional `[sip].reject_statuses` lists extra statuses (400-699) to treat as a reject for a PBX that rejects with a bare status, for example `reject_statuses = [403]`; it adds to `486`, `600` and `603` and cannot remove them. `403` is deliberately not a default, because it can also mean the bridge is not authorised on the PBX. Call history appends the cause, e.g. `declined:pbx_rejected:403:q850=21`, and the log line `PBX leg ended before answer` shows the status, the cause and whether a response was available. Reported by @mironovlab (#110).
- **VoWiFi dead-peer detection now waits 120 s, not 30 s** -- A new `[vowifi].dpd_delay_sec` sets how long charon waits with nothing from the ePDG before it sends a dead-peer-detection request. The old fixed 30 s gave the ePDG an exchange every 30 s to ignore, and on both Vodafone and Jio one ignored request tore down a working tunnel. The default is now 120 s, the Android IWLAN value; `0` turns DPD off. No effect while the supervisor's P-CSCF probe runs, because its traffic keeps DPD from firing. Applies when the container is recreated. A new `gsm_sip_bridge_vowifi_dead_peer_losses_total` counter, labelled by `verdict`, records each IKE_SA loss to an unresponsive ePDG: `false` when inbound ESP was still arriving, `real` when it was not, `unknown` when the supervisor could not tell.
- **One P-CSCF probe per line, and no idle keepalive by default** -- The idle-tunnel keepalive is now behind `[vowifi].idle_keepalive`, which defaults to off; `keepalive_interval_sec` (default 30) applies when it is on. The container HEALTHCHECK reads each line's IMS agent status instead of connecting to the P-CSCF, and reports `IMS agent ... not responding` or `Gm connection failed`. About two thirds fewer connects to the P-CSCF on an idle tunnel.
- **A tunnel whose P-CSCF pool is exhausted is rebuilt** -- When a line's IMS agent has marked every P-CSCF it was given as unavailable since the tunnel was last negotiated, the supervisor rebuilds the tunnel to get a new one. A carrier with a single P-CSCF, such as Vodafone IN, used to stay down indefinitely once the supervisor's probe was out of the picture. A call in progress defers the rebuild until it ends. A new `[alerts.pcscf_pool_exhausted]` Discord alert, with an all-clear, fires when a line keeps rebuilding onto a dead pool for longer than `unhealthy_sec` (default 300 s). **Upgrade note:** the alert is enabled by default, like `gm_connection_lost`; set `enabled = false` under `[alerts.pcscf_pool_exhausted]` to silence it.
- **A lost default route is put back on the next tick** -- The supervisor checked a line's default route only after its P-CSCF probe had failed, so without that probe a deleted route was never reinstated. It is now checked on every steady-state tick, ahead of the probe, and reinstated within 30 s without touching the tunnel. On IPv6 lines the check follows the P-CSCF's address family; before, it looked at IPv4 only, so a missing IPv6 route waited out about 90 s of unreachable strikes and then rebuilt the tunnel, dropping any call in progress. A new `gsm_sip_bridge_vowifi_tunnel_recoveries_total` counter, labelled by `module` and `reason`, counts every steady-state recovery the supervisor performs.
- **A dead P-CSCF is given up on about 110 s sooner** -- When the IMS agent's Gm keepalive went unanswered and reconnecting failed, nothing was tried again until the next keepalive was due, a full 120 s after the dead one was sent. The second and third attempts, and the escalation that marks the P-CSCF unavailable, now follow 10 s apart. On Vodafone, losing the only P-CSCF took 225 s to rebuild the tunnel; it now takes about 115 s, plus up to 30 s for the supervisor's next check (#137).

## v8.21.0

- **A failing tunnel rekey is repaired before it drops the line** -- When a carrier's ePDG kept refusing a VoWiFi line's hourly CHILD_SA rekey, the bridge did nothing until the old CHILD_SA expired about 11 minutes later, at a moment nobody chose and possibly mid-call, and then needed another minute to notice and rebuild. Now a CHILD_SA still in place with under 5 minutes of its lifetime left is treated as a failed rekey and the tunnel is rebuilt then, while the old one still works: a few seconds without service instead of a minute or more. A call in progress is left alone until it ends or 90 seconds remain. The log shows `rekey overdue` with the carrier's last refusal (for example `N(INVAL_SEL)`) and the recovery `ChildSaRekeyStuck`, which counts toward `[alerts.tunnel_failure]` like other rebuilds. A healthy rekey never triggers it. Strongswan engine only; no configuration change (#127).
- **Per-line tunnel address family for ePDGs that reject rekeys** -- An ePDG that assigns only an IPv4 inner address can reject every hourly CHILD_SA rekey that still proposes `::/0` with `INVALID_SELECTORS`, leaving the line without service for about a minute every hour. New `tunnel_address_family` under `[vowifi]` and `[[vowifi.line]]` (`dual`, the default, `ipv4` or `ipv6`) sets which inner address families a line's tunnel requests and carries; `ipv4` fixes the rejection reported in #107. It is opt-in: with the key unset or `dual`, every line negotiates exactly as before. A `dual` line now logs a hint pointing at the setting the first time a rekey is rejected that way in a tunnel session, and each line logs its effective family at startup. On an `ipv4` or `ipv6` line, P-CSCFs of the excluded family are ignored and logged. The `swu` engine refuses any value other than `dual`. Strongswan engine only; takes effect when the container is recreated (#126; #107).
- **A dead P-CSCF no longer takes a VoWiFi line down with it** -- A line used to keep registering through the one P-CSCF the supervisor picked, retrying until its budget ran out and then restarting against the same address. When that P-CSCF stops answering while the tunnel is up, the line now marks it unavailable and registers straight away through another P-CSCF the tunnel advertised, and stays there while it works. The failures that count: REGISTER timeout, connect refused or timed out, the reg-event and keepalive checks, and a `503` with a `Retry-After` over 128 s. Tunnel loss, refusals and deregistrations never move a line. A mark lasts the RFC 5626 retry delay plus 5 minutes and survives an agent restart. The supervisor no longer rebuilds the tunnel while any advertised P-CSCF still answers. `vowifi-status` and `volte-status` show the line's P-CSCF, its pool and any marks; see `docs/observability.md`. VoLTE gets the same bookkeeping over its single P-CSCF. No configuration change (#124).
- **A dead signalling path is now detected, not hidden behind `Registered`** -- On VoWiFi and VoLTE, an unanswered reg-event subscription now triggers a Gm path check. If that fails too, the line reports `Failed` and re-registers at once; during a call it waits for the call to end. Notifications from an old subscription are no longer acted on. `vowifi-status` and `volte-status` show the subscription's health as `reg_subscription`; see `docs/observability.md`. No configuration change (#124).
- **A renewal no longer makes the line re-register in a loop** -- After a VoWiFi or VoLTE renewal registers on a new port, the network retires the previous binding with a reg-event NOTIFY that still carries the line's IMEI. The bridge took that as its current binding being lost and re-registered, which retired the binding it had just made, roughly once per renewal. The bridge now identifies its current binding by the address it registered and treats an entry carrying its IMEI at another address as a replaced binding: logged as `replaced binding retired`, never acted on. An entry carrying the IMEI with no address to check is still treated as current. Every reg-event NOTIFY now logs one line with `attribution`, `contact_addr`, `own_entries`, `retired_entries`, `applied` and the body. No configuration change (#124).
- **Each network deregistration gets the response the standard asks for** -- A deregistration of the current binding used to trigger the same immediate re-registration whatever the reason. It now follows TS 24.229 §5.1.1.7. `deactivated` re-registers at once. `unregistered` and `probation` wait on the retry backoff, and never less than the network's `retry-after`. `rejected` ends any call in progress (reason `registration_rejected`), reports the line Failed, and holds registration off for a cooldown before one more attempt. During the cooldown the line refuses outbound calls up front, so they go out on another line. The cooldown never counts against the renewal-failure budget, so a network that keeps rejecting the line no longer restarts it. New `reg_rejected_cooldown_sec` (default 1800, `60..=86400`) under `[vowifi]`, `[[vowifi.line]]`, `[volte]` and `[[volte.line]]`; `[volte]` inherits `[vowifi]` when unset. `vowifi-status` and `volte-status` show a running cooldown as `rejection_cooldown` (#124).
- **Inbound calls with multipart INVITE bodies are answered again** -- Since v8.15.0 the bridge declined every inbound VoWiFi or VoLTE INVITE whose body was not bare SDP with `415 Unsupported Media Type`. T2 sends its SDP inside a `multipart/mixed` body next to an optional location (PIDF-LO) part, so every inbound T2 call failed. SIP bodies are now decoded as MIME (RFC 5621): the one session description is taken from any `multipart/mixed`, `multipart/alternative` or nested body, and other parts are skipped and logged by content type only. A body with no usable SDP is still refused `415`, now with `Accept: application/sdp, multipart/mixed, multipart/alternative`, and a broken or ambiguous multipart body gets `400`. The `OPTIONS` answer advertises the same `Accept`. The answer in an offerless call's `ACK` and the `200 OK` to an outbound call are decoded the same way. The SDP answer to an offer with QoS preconditions (RFC 3312, which T2 is the first carrier seen to send) now states the desired status back, no longer asks the carrier to confirm a reservation that is already in place (which would have drawn an `UPDATE` the bridge answers `405`), and reports end-to-end status only as far as the caller does. An SMS whose `application/vnd.3gpp.sms` content type carries parameters is now decoded as SMS instead of forwarded as garbled text. Calls with bare SDP and no preconditions get byte-identical answers. Reported by @mironovlab (#103).

## v8.20.0

- **A carrier-deleted ePDG session now recovers cleanly** -- When the carrier deleted a VoWiFi line's whole IKE session (not just its data tunnel), the line stayed unreachable for minutes and was then restarted a second time by its own supervisor. Now: a lost session is told apart from a lost tunnel, rebuilt, and the IMS agent restarted once, with the log naming the cause (`carrier DELETE`, `dead-peer timeout` or `unknown`). After any rebuild that restarts the agent, the supervisor waits up to 20 seconds for the new negotiation and takes the P-CSCF from it, so the old session's address is no longer mistaken for a change. A tunnel teardown now waits for the ePDG to acknowledge the delete (5 seconds) before forcing it, with no fixed delay. Leaked Gm IPsec state is cleared before each agent start, so repeated restarts no longer accumulate stale SAs (strongSwan engine only). `[alerts.tunnel_failure]` also fires when a line's tunnel is rebuilt 3 or more times within `unhealthy_sec`, and its text names the last loss cause. No configuration change (#106; the extra delay on a not-yet-acknowledged teardown is #120).
- **AMR and Opus toward the phone** -- The phone or PBX leg of a VoWiFi or VoLTE call can now use AMR-WB, AMR-NB or Opus, which cuts the audio bandwidth to the phone (AMR-WB is about 12.65 kbit/s against G.722's 64). With no config change, a phone or PBX that prefers AMR or Opus can now negotiate it; one that does not still gets G.722 or PCMU. New `[sip].codecs` sets the order explicitly (`PCMU` is required), and `[sip].amr_octet_align` (default `true`) chooses octet-aligned or bandwidth-efficient AMR for calls the bridge offers. The bridge still decodes and re-encodes the audio; passthrough is #111. Call history shows the phone's codec. Circuit-switched calls are unchanged (#109).
- **A rejected inbound call no longer rings the phone again** -- When the phone or PBX rejected an incoming VoWiFi or VoLTE call, the bridge answered the carrier `480 Temporarily Unavailable`. Some networks (T2) read that as "try again", and about 11 seconds later offered the same call again, so the phone rang a second time. A reject (`486`, `600` or `603` from the phone side) is now answered `486 Busy Here`. No answer, an unreachable PBX and any other phone-side failure still get `480`, so a broken PBX is never reported to callers as a busy line; an unreachable PBX used to get `486`. Every final response now keeps the `180 Ringing`'s To-tag, the ACK after a reject is no longer logged as unmatched, and the `bridge_failed` metric now separates rejects (`pbx_declined`), no-answers (`ring_timeout`) and other phone-side failures (new `pbx_failed`). Call history records the phone's status, e.g. `declined:pbx_rejected:603`. Reported by @mironovlab (#108).
- **Network-initiated deregistration on carriers that list a line under several numbers** -- When the carrier's registration notification listed the line's binding more than once (under both its SIP and its `tel:` number, as T2 does) without repeating the line's IMEI, the bridge did not recognise the binding as its own. A network-side deregistration was ignored and the line kept reporting itself registered while it could no longer receive calls. The bridge now also recognises its binding by the address it registered, and reads every entry for it rather than only the first. A notification about another device on the same subscription is no longer mistaken for the line's own. If the network drops a registration within a minute of accepting it, re-registration now backs off and, after repeated failures, restarts the line through the supervisor, never during a call. Checked live on Vodafone and Jio, which both list the binding twice and repeat the IMEI; recognition by address alone has not been seen on a live carrier. Reported by @mironovlab (#117).
- **ePDG tunnel loss detected and recovered** -- When the carrier's ePDG dropped the VoWiFi data tunnel (the CHILD_SA) while keeping the IKE session, the line went dead for about three minutes with nothing reported. The loss is now detected; the tunnel is re-initiated, and rebuilt along with the IMS agent if it is still missing about a minute later. The tunnel teardown that delayed this is bounded at 10 seconds. A new per-line gauge, `gsm_sip_bridge_vowifi_child_sa_up`, shows the tunnel state, and the `[alerts.tunnel_failure]` alert now also fires on it, once per outage. No configuration change (#107).
- **Keypad digits from the caller reach the phone** -- Digits pressed by the far end of a VoWiFi or VoLTE call (RFC 4733) were dropped between the carrier leg and the phone or PBX leg, so menus and PIN entry on the phone side never saw them. They are now relayed to the phone leg. Checked live on Vodafone with a PCMU phone leg; digits sent from the phone toward the carrier are unchanged and untested (#113).

## v8.19.2

- **Caller ID from `tel:` numbers** -- Incoming calls and SMS now show the caller when the carrier names them with a `tel:` URI (T2), instead of `caller=unknown`. The network-asserted identity (`P-Asserted-Identity`) is now honoured on every carrier, including when it is a `tel:` URI, and SMS delivery reports go to the SMS gateway's `sip:` address. When no caller can be read, one warning logs the raw headers. Reported by @mironovlab (#104).
- **Hang-up, session refresh, keepalive and subscription are no longer sent bare to P-CSCFs that enforce Security Agreement.** Follow-up to the outbound `INVITE`/`MESSAGE` fix: every other request sent over the negotiated Gm security association now also carries `Require: sec-agree`, `Proxy-Require: sec-agree` and the P-CSCF's full `Security-Server` list in `Security-Verify` (RFC 3329 §2.3.1, TS 24.229 §5.1.1.5.1). That covers `BYE`, `UPDATE`, `PRACK`, `ACK`, `CANCEL`, the reg-event `SUBSCRIBE`, the `OPTIONS` keepalive and the un-`REGISTER`. A strict P-CSCF (MEO) was expected to answer these with `494`, which would show up as a call that connects but cannot be hung up or refreshed. With no Gm security association nothing changes. Not yet confirmed on an enforcing carrier (#100).

## v8.19.1

- **Outbound VoWiFi calls and SMS delivery acknowledgements are no longer rejected by P-CSCFs that enforce Security Agreement.** Every request sent over the negotiated Gm security association must echo the P-CSCF's `Security-Server` list in `Security-Verify`, alongside `Require` and `Proxy-Require: sec-agree` (RFC 3329 §2.3.1, TS 24.229 §5.1.1.5.1). The bridge only did this on the post-IPsec `REGISTER`, so a strict P-CSCF (reported on MEO, Portugal) answered outbound `INVITE`s and the SMS `RP-ACK` `MESSAGE` with `494 Security Agreement Required`. The registered session now keeps the echoed list, and outbound `INVITE` and `MESSAGE` add the three headers whenever a Gm security association was negotiated; with no association nothing changes. Live-checked on Vodafone and Jio: outbound calls connect with audio both ways. In-dialog requests (`BYE`, `UPDATE`, `PRACK`, ...) do not carry the headers yet. Reported by @mironovlab (#95).
- **A VoWiFi line whose per-line veth pair failed to set up no longer sits on "control channel not bindable yet" forever.** The veth was built once, right after the tunnel first came up, with every command's result discarded, and nothing looked at it again, so one failed setup left the bind retrying indefinitely with the supervisor unaware. Each setup step is now checked (a failure is logged with its stderr), the steady-state loop re-verifies the pair every tick, including its `UP` flag, and rebuilds it with `veth missing; rebuilt`. A bind still failing after about five minutes now logs an `error` instead of another routine warning. The reported trigger (a reboot inside the carrier's stale-session window) is unconfirmed. Reported in #96.
- **Outbound Jio VoWiFi calls no longer drop after about 32 seconds.** The bridge sent the `ACK` to the carrier's `200 OK` to the dialled number via the registration's `Service-Route`, instead of to the `Contact` the carrier answered with via its `Record-Route`. Jio's P-CSCF could not match that `ACK` to the call, retransmitted the `200 OK` at 2 s, 4 s, 8 s and 16 s, then tore the call down when its 32 s timer expired. The `ACK`, the call's later `BYE` and session-refresh `UPDATE`, and the `ACK`/`BYE` for an answer that races a cancelled call now all follow RFC 3261 §12.1.2 and §13.2.2.4: `Contact` as the target, `Record-Route` reversed as the route set (falling back to the `Service-Route` when the response records none). An answer that races a cancel also gets its own `ACK` branch, a `Contact` without angle brackets is now parsed, and inbound calls keep `Record-Route` in the order received, including comma-joined and quoted entries. Reported, diagnosed and verified on a live Jio line by @munendra-kondeti (#97); the merged version has unit and answer-path tests but has not itself been re-run on a live call.

## v8.19.0

- **SIP server mode now proxies a phone's dial-out call instead of redirecting it** -- A handset registered in `[sip_server]` mode used to get a `302 Moved Temporarily` pointing at the dial-out port and was expected to re-`INVITE` there. Many handsets, notably PJSIP-based softphones such as Telephone.app, treat a `302` as a failed call. The registrar now relays the phone's `INVITE` itself (plus its `CANCEL` and the ACK for a non-2xx final response) to the dial-out account, with no `Record-Route`, so once answered the `BYE` and media go straight between phone and bridge. New `[outbound].sip_server_dial_mode = "proxy" | "redirect"`, defaulting to `"proxy"`; set `"redirect"` to keep the old behaviour for handsets known to follow redirects. Ignored in PBX trunk mode. See `docs/configuration.md`.
- **`siptest` call lifecycle, registration and inbound hardening** -- A round of correctness fixes to the SIP test client, so its results can be trusted when diagnosing a bridge: outbound and inbound calls are admitted atomically, with a guard that ends the call and hangs up on any exit path (no leaked call slots); a codec mismatch between offer and answer is detected; registration failure counts and backoff are fixed; deregistration answers the digest challenge, and registration is serialised under a single lock; inbound calls send realistic `180`/`200` timings and handle a retransmitted `INVITE`; a late `200 OK` after a `CANCEL` is handled, `Contact` parsing is stricter, and responses are matched by method so a `CANCEL`'s reply is never mistaken for the `INVITE`'s; `max_calls_per_hour = 0` now fails closed instead of meaning unlimited; and the expected DTMF tone-symbol count it reports is now honest.
- **A SIP-mode call that ends unexpectedly now says why.** A call dropped about 36 seconds in was logged only as "phone leg hung up", which cannot tell the phone sending a `BYE` apart from PJSIP ending the dialog itself (missed ACK, session timer, transport timeout). The log now records a `SIP call disconnected` line with the final status, connect and total seconds, and the exact event and SIP message that triggered it (e.g. `rx_msg BYE`).
- **PJSIP's own RFC 4028 session timers are now off on the phone-facing side.** They are disabled on the endpoint and on every account (including the per-inbound-call identity rewrite). A peer sending `Require: timer` is therefore now refused with `420 Bad Extension` rather than accepted. The carrier leg's own session-refresh handling (v8.16.0) is unaffected.
- **`[volte]` has its own `sms_delivery_report` and `respect_caller_privacy`** -- Previously only `[vowifi]` carried these, though the shared inbound path applied them to VoLTE too. Both now exist under `[volte]`; when the `[volte]` key is absent it inherits `[vowifi]`'s value, so no existing deployment changes behaviour on upgrade.
- **Multi-carrier VoLTE P-CSCF priming** -- A `bridge_inbound` deployment with modems on different carriers no longer shares one P-CSCF cache across every line. Each VoLTE line now captures and resolves its own carrier's address, keyed by that modem's stable `card_id`, primed concurrently with every other line that needs it — no manual per-carrier step, and one line's failure never blocks or delays another that already succeeded. Single-line and already-pinned deployments are unaffected. See `docs/operations.md`.

## v8.18.0

- **Automatic VoLTE P-CSCF priming** -- VoLTE registration no longer needs the manual "priming dance" (temporarily enabling `[vowifi]`, restarting, copying the captured address into `[[volte.line]].pcscf`, then restarting again) to obtain a P-CSCF address. When no cached or explicitly-configured P-CSCF is available, the bridge now opens a transient VoWiFi tunnel in-process, captures the address from the IKE_AUTH exchange, tears the tunnel back down, and proceeds with VoLTE registration — all within one boot, with no manual `[vowifi]` toggling or container restart. An existing cache or `pcscf` override still skips this entirely, at no extra startup cost. Live-verified on real Vodafone (EC20) and Jio (EC25) hardware. See `docs/operations.md`.

- **Inbound Jio VoWiFi calls still failed after the `Supported` header fix below: most rang, got answered, and were torn down by the network within milliseconds of the `ACK` with `BYE Reason:SIP;cause=503;text="IO: SIP SDP Protocol Error."`** The teardown was not about the SDP body at all — Jio's Alcatel-Lucent border elements validate the method set this bridge advertises in the `Allow` header of its `200 OK`, and reject an answer that does not claim `UPDATE`. Only calls routed through one of those elements were affected, which made the failure look carrier-random and led an earlier investigation to conclude, wrongly, that nothing on this side could fix it. Bisected on a live Jio line down to that single method: 0 of 12 such calls connected without `UPDATE`, 12 of 12 connected with it, and substituting `PRACK` for `UPDATE` (the same number of methods) failed again. Responses to an inbound INVITE now advertise `UPDATE`; every other response, including the `405` this UAS sends for a method it genuinely does not serve, still states only what it really implements. Jio never sends an `UPDATE` — it checks the claim without ever using it. See `docs/jio-lucent-sbc-sdp-protocol-error.md`.

- **An inbound Jio VoWiFi call could ring, get answered, and then be torn down by the network within a second or two, every time.** A prior cleanup (`5277765`) dropped the `Supported` header from this bridge's `200 OK` to an inbound INVITE on RFC-purism grounds ("don't claim capabilities you don't implement"), verified only against Vi/Vodafone. Jio's network requires that header regardless of whether any real behaviour backs it — its absence reliably produced `BYE Reason:SIP;cause=503;text="IO: SIP SDP Protocol Error."` moments after the answer. Restored on all three places this bridge builds a successful response to an inbound INVITE (the normal path, the offerless-INVITE path, and the retransmitted-original-INVITE resend of a cached answer). Live-verified against a real Jio line. See `docs/jio-lucent-sbc-sdp-protocol-error.md` for the fuller investigation, including a separate, still-open carrier-side failure mode this fix does not address.

- **Inbound VoLTE calls on Jio now connect instead of ringing forever on the caller's side.** The LTE path always answered network-initiated requests on the wrong Gm leg for Jio — the same quirk `[vowifi].respond_on_client` already fixed, now ported to VoLTE as `[volte].respond_on_client` (default `true`, confirmed required on Jio and harmless on Vodafone). Also added `[volte].register_request_uri`, now defaulting to `"home-domain"` like `[vowifi]` (confirmed working on Jio and Vodafone), for Jio's identical P-CSCF loop-detection rejection of the REGISTER Request-URI's address form. Live-verified end-to-end on a real Jio line.

- **VoLTE now works on carriers whose IMS PDN comes up IPv4-only** (confirmed: Jio) **instead of only the IPv6 this bridge previously assumed.** `attach()` now also configures the host interface via DHCP when the PDN hands out an IPv4 address, alongside the existing IPv6 path, so a dual-stack PDN gets both and teardown releases whichever family was actually used. Live-verified on Jio (IPv4-only) and Vodafone (IPv6-only).

## v8.17.1

- **Every outbound (MO) VoWiFi call on Jio was intercepted by a carrier announcement server and torn down after about 13 seconds, regardless of destination.** The call was routed to Jio's MSML system ("your call cannot be completed at the moment, please try again later") and ended with `480 Temporarily Unavailable` — a subscriber-service decision made by Jio's network, not a protocol gap on this bridge's side, and independent of every other INVITE header this bridge could vary. Reported in [#81](https://github.com/selvakn/gsm-sip-bridge/issues/81). The intercept turned out to key on the `P-Access-Network-Info` header's access-type token: this bridge always sent `3GPP-WLAN`, and Jio's network only routes the call through when it instead sees `IEEE-802.11` — no other parameter on that header matters. Every outbound INVITE now sends `IEEE-802.11`; verified against real Jio and Vodafone lines, both placing full, answered, two-way-audio calls.
- **In SIP server mode, dialing a second call while one is already answered and bridged could silently drop the active call instead of just refusing the second one.** A softphone attempt to place a second call while busy is correctly refused, but the refusal itself made that (unrelated) call disconnect on PJSIP's side — and the bridge's "hang up the GSM leg when the SIP peer disconnects" signal was a single process-wide flag with no notion of *which* call disconnected, so the refused call's own teardown was indistinguishable from the real, active call's peer hanging up. The real call's GSM leg was hung up in its place. Reported in [#79](https://github.com/selvakn/gsm-sip-bridge/issues/79). The signal is now scoped to the specific call actually being watched, so an unrelated call ending (a refusal, or anything else) no longer affects a real, still-live call.

## v8.17.0

- **A SIP client reachable only over a routed network (Tailscale, or any VPN/mesh) got complete silence in both directions on every call, even though registration, ringing, and answering all worked normally.** Neither the SIP transport nor any account's RTP media config ever set PJSIP's `public_addr`, so `create_rtp_rtcp_sock()` fell back to `pj_gethostip()`'s default-route candidate — a private, host-internal address under `network_mode: host` — for both the SDP `c=` line and the Contact/Via headers. A remote softphone was told to send its RTP to an address it couldn't route to, so its outbound audio never arrived; with no inbound RTP, PJSIP's symmetric-RTP latching never triggered either. Reported in [#77](https://github.com/selvakn/gsm-sip-bridge/issues/77). A new optional `[sip].public_addr` setting (an IPv4 literal or hostname, resolved once at startup, never in the call path) now flows into the SIP transport and every PJSIP account-config rebuild this bridge performs — including `Account::set_identity`'s inbound caller-ID rewrite in SIP-server mode, which previously reset any address not re-applied there on every single inbound call. IPv6 is rejected at config load rather than silently mismatched, since this bridge's SIP transport is IPv4-only. Deployments that leave the setting unset are unaffected. Verified against real linked PJSIP (SDP/Contact carry the configured address, including across the `set_identity` rewrite); not yet exercised against a live Tailscale-reachable softphone — see `specs/050-sip-public-addr/quickstart.md`.

## v8.16.1

- **A line whose SIM drops off the modem bus mid-run is now recovered automatically, instead of staying dead until a human restarts it.** The supervisor has always known the remedy for a dropped USIM (a soft radio cycle, `AT+CFUN=0` -> `AT+CFUN=1`), but it is driven by agent *exits* — and only the startup path ever produced one. A SIM that was already gone at boot was therefore recovered, while a SIM present at startup and lost later was not: the renewal path logged the same `AT+CSIM failed` and retried on backoff indefinitely, invisible to the supervisor. Observed on a live line on 2026-09-11, where the SIM dropped at 16:59 and the line stayed unreachable for 10h12m across 309 identical failed renewals, with the remedy about three minutes away throughout. A renewal that keeps failing now gives up after six consecutive attempts — the whole existing backoff ladder, about 155 seconds, so an ordinary carrier or attachment blip is still ridden out in place — and exits so the supervisor can apply it. A call in progress still defers renewal exactly as before, so no live call is cut short by this. No configuration change.
- **A dead Gm signalling connection no longer floods the log while its re-registration is already pending.** The liveness probe re-escalated on every one-second idle tick for as long as the fault lasted, because its attempt counter is cleared only by a *successful* renewal. The same incident above logged 36,588 escalations of a re-registration that was already queued — roughly 36 MB of log a day for one fault — and reported an attempt count in the tens of thousands in `vowifi-status`. The probe now stands down once an escalation is pending, since the re-registration replaces that transport wholesale anyway.

## v8.16.0

- **Caller ID name (CNAP) on inbound calls** -- An inbound VoWiFi/VoLTE call now carries the caller's network-supplied display name to the PBX and SIP-server legs, not just their number. Indian carriers already send the TRAI-mandated CNAP name unprompted on the inbound INVITE's `From`/`P-Asserted-Identity`; this bridge now forwards it via `P-Asserted-Identity`'s display name and a new `X-GSM-Caller-Name` header on the PBX trunk leg, and as the `From` display name for a SIP-server-mode handset. A caller's `Privacy: id`/`user` request withholds the name from the onward leg by default (`[vowifi].respect_caller_privacy`, RFC 3325); falls back to today's number-only behavior when a carrier sends no name. Circuit-switched calls are unaffected (`+CLIP` carries no network name).
- **RFC 4028 session-timer refresh** -- An outbound call whose carrier requires session-timer refresh on a call that connects is now kept alive instead of silently dropping. This bridge still never advertises `Supported: timer` on its own outbound INVITEs (`[vowifi] originating_headers` unchanged) — but a carrier's `200 OK` carrying `Session-Expires`, unprompted, is now honoured: this bridge sends its own periodic refresh when the carrier assigns it that role, or accepts the carrier's own in-dialog refresh when the carrier keeps it. A refresh that fails, in either direction, now ends the call cleanly with a distinct, diagnosable reason instead of the call silently dropping at the session interval with no explanation. No carrier reachable during development has ever been observed requiring this on a call that connects, so verification is unit-tested only — see `specs/049-session-timer-refresh`.
- **Circuit-switched SMS decoding** -- A text message received on the plain circuit-switched line (no VoWiFi/VoLTE) now decodes correctly instead of showing raw hex for non-ASCII text and a garbled sender, by switching that route to the same PDU-mode decoder v8.15.0 already gave the IMS/VoWiFi and VoLTE routes.

## v8.15.1

- **An inbound call routed to a PBX/trunk with no fixed extension configured now identifies which line it came in on, not who called.** `[bridge].sip_destination` empty used to dial the *external caller's own number* at the PBX as its DID-passthrough fallback — useless for telling lines apart on a deployment where several GSM lines share one SIP trunk. It now dials *this line's own* SIM-read number instead (falling back to the caller's DID only when no SIM number is known yet); the caller's identity is unaffected, since it already reaches the PBX separately via `P-Asserted-Identity`/`X-GSM-Caller-ID`. SIP server mode has no per-line Request-URI to repurpose this way (the destination there must stay the registered phone's real contact), so it instead gets a new `P-Called-Party-ID` header carrying the line's number. Applies to both the circuit-switched and VoWiFi/VoLTE inbound paths. No configuration change.

## v8.15.0

- **An inbound call requiring SDP QoS preconditions on its own segment now connects instead of being refused outright.** `Require: precondition` used to get an unconditional `420 Bad Extension` before its SDP was even read. This bridge's own media relay has no real resource-reservation delay, so a precondition naming only its own segment is now confirmed inline, in the same `200 OK`, with no protocol machinery added. A precondition genuinely requiring end-to-end confirmation this bridge cannot honestly attest to (no way to learn the caller's own segment status) is still declined — now with `580 Precondition Failure` (RFC 3312's own response for exactly this case) instead of the old blanket `420`. No configuration change. Hardware round is regression-only: no carrier reachable here has ever sent `Require: precondition`, so the new logic is verified by unit tests only — see `docs/plans/mt-conformance-findings.md` MT-06.
- **The bridge now actually sends and reads the RTCP it has always claimed it would.** Every SDP answer on the carrier leg of an answered call has long stated `b=RS:`/`b=RR:` — a promise of RTCP reports — while sending or reading none at all. It now sends periodic RFC 3550 sender reports at the rate that declaration implies, reads what the carrier sends back, and sends a leaving-source indication on hangup. The loss, jitter, and round-trip figures the carrier reports about us now show up in the call's own log line and in three new operator metrics (`gsm_sip_bridge_rtp_loss_percent`, `..._jitter_seconds`, `..._round_trip_seconds`), alongside this bridge's own measurement of what it received — the same evidence past one-way-audio investigations have had to reconstruct by hand from packet counters. Scoped to the carrier-facing leg of answered calls only; the internal link to this bridge's own telephone-side software and originated calls are unaffected and keep their existing (unbacked) declaration, unchanged. Live-verified on a real Vi India line: the carrier returned RTCP on the very first call, with a correctly-derived round-trip time. No configuration change. See `docs/plans/mt-conformance-findings.md` batch 7.
- **Responses and SMS decoding now say and read a few more things correctly.** Caller identity now prefers a network-asserted identity (`P-Asserted-Identity`) over the caller-supplied `From` when both are present, since a real network's `From` on SMS/calls can name an internal relay element instead of the actual caller. A VoLTE line's SUBSCRIBE and the `200 OK` to an answered call now state that line's real access network instead of a hardcoded Wi-Fi value. A response now correctly annotates the caller's address (`received`/`rport`) when it differs from what the request's own header claimed. On the SMS side: a delivery report or status report is no longer misread as a deliverable text message; a message that fails to decode now gets an explicit failure report instead of being silently relayed as garbled text; a message-waiting notification using UCS-2 text now decodes correctly instead of coming through as gibberish; and an INVITE whose body isn't actually SDP is now declined instead of scanned as if it were. Not yet exercised on real carrier traffic beyond the ordinary case — see `docs/plans/mt-conformance-findings.md` batch 6.
- **A DTMF keypress on a bridged call now always arrives on the payload type the receiving side actually agreed to.** When both legs of a call already spoke the same audio codec, the relay forwarded every RTP packet untouched, including DTMF — but each leg's own SDP answer picks its telephone-event payload type independently, so a keypress could arrive labeled as something the receiver never negotiated. It's now relabeled to the receiving leg's own payload type when the two differ; the audio payload itself is never touched. Separately, a stream's SSRC changing mid-call (a legitimate signal that the source restarted) is now logged instead of passing unnoticed — it never affects whether the call continues. Not yet exercised on real carrier traffic beyond the ordinary case (matching payload types, no SSRC change) — see `docs/plans/mt-conformance-findings.md` batch 5.
- **An inbound call's answer now honestly describes what the offer actually asked for, instead of a fixed default.** An offer with more than one media section (a second audio line, or a video/text/application section) used to have every section but one silently dropped, with the answer never acknowledging the rest at all; every extra section is now explicitly declined in the answer, in the offer's own order. An offer stating it will only send, only receive, or send nothing (`sendonly`/`recvonly`/`inactive`) used to always be answered as if it had said two-way media regardless; the answer now states the correct counterpart. An offer naming a transport this bridge doesn't implement (anything other than plain RTP) used to be accepted as if it had asked for the one transport this bridge does support; it's now declined with a response distinct from an ordinary successful answer and from the existing "no acceptable codec" decline. Not yet exercised on real carrier traffic beyond the ordinary case — see `docs/plans/mt-conformance-findings.md` batch 4.
- **A hangup or a repeated call setup message is now checked against which call it actually names, instead of being applied to whatever call happens to be active.** A `BYE` naming a call other than the one in progress used to end the live call anyway; it's now refused rather than silently misapplied, and a `BYE` with no call active at all is now refused too, instead of getting an unconditional `200 OK` that implied a dialog existed. A retransmitted call-setup message for a call already answered or still ringing now gets the exact response already given, instead of being reprocessed or silently dropped; a late cancellation for a call already answered now gets an explicit acknowledgement. A second call-setup message for the call already in progress is no longer refused as "busy" when it's actually about that same call — it's declined honestly as unsupported instead, while a genuinely separate second call is still refused busy exactly as before. Not yet exercised on real carrier traffic — see `docs/plans/mt-conformance-findings.md` batch 3.
- **A network-side deregistration is now noticed and recovered from immediately, instead of leaving the line silently unreachable for up to an hour.** The reg-event `NOTIFY` a registrar sends when it drops our own binding (`state="terminated"`, `event` one of `deactivated`/`probation`/`rejected`/`unregistered`) was only logged before; the line kept reporting itself `Registered` and answering nothing until its next scheduled renewal. It now forces an immediate re-registration via the same escalation path a dead Gm connection already used. No configuration change.
- **DTMF now survives a transcoded call.** The relay between a wideband carrier leg and the telephone-side leg was feeding RFC 4733 `telephone-event` packets straight into the audio decoder — every digit a caller pressed on an AMR-WB call became an audible artefact and never reached the far leg at all. Digits are now recognized and forwarded on their own RTP stream, re-stamped onto the far leg's own negotiated event payload type. Live-verified: real keypresses on a real inbound AMR-WB VoWiFi call now arrive as clean, correctly-decoded events.
- **Inbound SMS decoding is now shared between the IMS registration and the modem's own storage, fixing several real gaps.** The modem-storage sweep read text mode (`AT+CMGF=1`), which cannot represent UCS-2 or expose a concatenation UDH, and decoded differently from messages delivered over the IMS registration — defeating de-duplication for exactly the messages most likely to arrive twice. Both routes now decode through the same TPDU parser. Also fixed along the way: an RP-ACK/RP-ERROR (meant to acknowledge an SMS this bridge never actually submits over IMS) could previously be misread as a delivered message and forwarded as text nobody sent; and UCS-2 decoding now reassembles UTF-16 surrogate pairs, so emoji outside the Basic Multilingual Plane no longer come through as `U+FFFD`. Live-verified: a real carrier billing SMS and real user-sent texts (including emoji) all decoded correctly through both routes.
- **The bridge no longer claims SIP capabilities it doesn't have, and now refuses cleanly when a caller requires one it can't honour.** `REGISTER`'s `Allow` and the `200 OK` to an inbound `INVITE`'s `Supported` used to claim methods and extensions (`PUBLISH`/`UPDATE`/`PRACK`/`INFO`/`REFER`, `timer`/`100rel`/`replaces`/`path`/`gruu`) with no implementation behind any of them. A caller's `Require` naming an unimplemented extension was also previously ignored rather than refused. Both are now driven from one list of what's actually implemented (empty today), and an unmet `Require` gets `420 Bad Extension` instead of being silently accepted. Live-verified: real inbound calls on the Vi India line still connect and bridge normally after this landed.
- **A codec mismatch on an inbound call is now reported accurately, and an SMS body this UAS can't render is refused rather than forwarded as garbage.** A carrier offer with no codec this bridge can answer with used to be declined `486 Busy Here`, which drives call-forward-on-busy/busy-tone treatment for the wrong reason — it's now `488 Not Acceptable Here` with a `Warning: 304` stating the real cause. An inbound `MESSAGE` whose `Content-Type` this bridge can't interpret is now refused `415 Unsupported Media Type` instead of being accepted and forwarded as whatever a lossy text conversion produces; a message with no `Content-Type` at all is still treated as plain text, unchanged.

## v8.14.0

- **SMS delivered over IMS is now acknowledged at the 3GPP layer, not just the SIP one — which is what makes a carrier actually deliver it.** TS 24.341 §5.3.2.3 asks a receiver for two answers to an inbound `MESSAGE`: the SIP response, and a *delivery report* sent as a **new `MESSAGE` request** back to the IP-SM-GW carrying an RP-ACK (§5.3.2.4). The bridge only ever sent the first, so the RP layer — the one the short message itself rides on, and the only one that tells the network the text was taken — was never acknowledged at all. Measured by A/B on a live Jio line: with the report off, a submitted SMS is *never* delivered, because the message centre sends only silent Type 0 reachability probes and holds the text (and `[cs].enabled` does not rescue it); turning it on released a message stranded twelve minutes earlier within 40 seconds, along with real traffic queued behind it. Both stranded messages did eventually arrive once acknowledgement resumed, so the failure mode is indefinite delay rather than loss. Controlled end-to-end: a tagged SMS sent from a Vi line arrived on the Jio line 173 ms later, decoded byte-exact, reported, `202 Accepted`, forwarded. Vodafone/Vi delivers real SMS having never received a report, so this is not a precondition everywhere — `[vowifi].sms_delivery_report = false` restores the old behaviour, but no carrier is known to need that. Also fixed alongside it: **silent Type 0 probes are no longer shown to the operator** (TS 23.040 §9.2.3.9 says acknowledge and discard — Jio probes every couple of minutes, and each one had been posting a bogus notification), and **a gateway that mislabels raw unpacked ASCII as packed GSM7 no longer renders as gibberish** (`welcome` had been arriving as `wJ1 -Ä`).
- **Inbound carrier calls now always answer with their capabilities stated.** The `200 OK` to a network-initiated `INVITE` always carries `Allow`/`Supported`, matching the fix that made inbound Jio calling work — previously conditional on the undocumented `GM_UAS_FULL_HEADERS` env var, which existed only in one deployment's container environment and was lost on any redeploy from the repo. The bridge also now answers every method it advertises: `OPTIONS` gets `200 OK`, a stray `CANCEL` gets `481`, and anything else outside `INVITE`/`ACK`/`CANCEL`/`BYE`/`OPTIONS`/`MESSAGE`/`NOTIFY` gets an explicit `405 Method Not Allowed` instead of being silently dropped. No configuration change.
- **`vowifi.respond_on_client` answers network-initiated requests over the Gm client leg instead of the socket they arrived on.** Replaces the undocumented `GM_RESPOND_ON_CLIENT` env var with a per-line config setting, default `false`. Needed for carriers (measured on Jio) that ignore responses sent from the protected server port; leave it off elsewhere — it contradicts RFC 3261 §18.2.2, and Airtel/Vi answer correctly on the arrival socket. See `docs/configuration.md`.
- **Three experimental `GM_*` env vars are gone.** `GM_UAS_CONTACT_NO_TRANSPORT`, `GM_ANSWER_OFFER_FRAMING` and `GM_SDP_MATCH_CARRIER` were never enabled in any working deployment and are not needed by the carrier they were written for; a deployment's `.env` that still sets them can drop those lines with no effect on behavior.
- **`siptest` can play a prerecorded message into a call.** `[media].play_file` names a 16-bit mono PCM WAV transmitted from the start of the call, resampled to whatever codec was negotiated, with the measurement tone plan resuming once the clip ends — so a call that opens with a spoken message is still measurable for the rest of its duration. Validated at daemon startup, so a bad path fails fast rather than mid-call. Also: `siptest call --wait` no longer reports failure on a call that rang, was answered, and completed within a normal duration — its HTTP client previously carried reqwest's 30s default timeout against a request that blocks for ring time plus call duration.

## v8.13.1

- **A backlog of texts in the modem's own storage no longer wedges the SMS sweep permanently.** `AT+CMGL="ALL"` over a full store returns far more than the AT layer's default response bounds allow — a live line with 208 stored messages returned 461 lines / 46,717 bytes — so every sweep aborted with `AT response exceeded 256 lines without terminating` and read nothing. That failure was self-locking: the sweep can only delete messages it first managed to list, so once roughly 128 accumulated the listing always overflowed, storage could never drain, and it grew until the network could no longer deliver to the card at all (the affected line reached 211 of 255 before this was caught). Each abandoned pass also left the rest of the reply still arriving, holding the modem's exclusive port lock for ~20s out of every 40 — well past `vowifi-usim-bridge`'s retry budget for EAP-SIM APDUs, so a stuck sweep could take VoWiFi registration down with it. The line cap and the command deadline are now a per-command budget, raised only for bulk listings and unchanged for every other AT command; both needed raising, since the deadline bounds *wire time* and a full store is ~56 KB, close to five seconds at 115200 baud on a perfectly healthy line. No configuration change. Affects any line whose modem storage has accumulated messages, on both the VoWiFi and VoLTE paths; a regression introduced in v8.13.0 by the AT stall watchdog's response cap.

- **A force-killed container now recovers on the next start instead of failing FATAL on a startup race.** The old container's `pcscd` can still hold the vpcd reader's host-shared port for a brief window after `docker kill` returns, because that teardown is asynchronous relative to the command returning. A single readiness attempt could not tell that race apart from a genuinely misconfigured port, so it failed immediately — and since `pcscd`/vpcd startup ran *before* leftover reclamation, that one hiccup also meant the force-killed run's own leftover namespaces and interfaces were never reclaimed, defeating the shutdown/resource-cleanup work on exactly the case it exists for. Startup now retries the spawn-and-wait cycle, reaping the failed `pcscd` between attempts and on the final give-up, and reclamation runs first so even a startup that ultimately fails leaves a clean slate for whatever tries next. No configuration change. Fixes #53.

## v8.13.0

- **Restarting the container no longer costs every line ~2.5 minutes of silence.** A graceful stop used to only signal every process and remove each line's namespace *name* — never the tunnel interface itself, which is the only thing that actually releases the XFRM `if_id` a line's `tun23-N` device claims. The next start would then find that `if_id` still held by a leftover interface inside a namespace nothing could address, and fail to recreate it until the kernel reaped the old container's mount namespace on its own. Stop now waits for every child (confirming even a SIGKILL, with a settle-and-retry on the device delete for a child still being reaped), terminates each line's IKE_SA, flushes this deployment's own XFRM state, and explicitly deletes each line's tunnel interface and veth pair before its namespace — in that order, bounded, with a fallback that still reaches the releasing steps if the stop allowance runs low. Live-verified on real Vodafone/Vi hardware: 167s down to 8s per restart, zero `if_id` conflicts across 10 consecutive restarts. VoLTE lines get the same veth cleanup, which they never had either. A force-killed run's leftovers can now be reclaimed on the next start too, via a namespace directory shared with the host (`docker-compose.yml`'s new `/var/run/netns` bind mount and `stop_grace_period: 90s`) — **opt-in**, off by default: set `GSM_SIP_BRIDGE_RECLAIM_LEFTOVER_NETNS=1` only when you're certain no second instance of this deployment is running on the host, since nothing the container can check from inside its own PID namespace can rule that out. No configuration change otherwise. See specs/041-shutdown-resource-cleanup.

- **A modem that stops answering can no longer take a line off the air silently.** A re-registration that blocked forever in a serial read used to freeze the very thread that answers calls, and nothing noticed — the supervisor only restarts a line whose process has *exited*. Every modem command is now bounded by a deadline the caller controls, and a watchdog restarts a line that has stopped making progress, including the background message sweep. A lapsed registration is now visible in `vowifi-status`, in a new `gsm_sip_bridge_vowifi_registration_expires_in_seconds` metric, and in the container healthcheck. Renewal follows the lifetime the network granted rather than assuming an hour. A line whose tunnel loses its default route — which a brief internet outage causes — now recovers in seconds instead of staying unreachable. Repeated failures escalate through the existing SIM-recovery ladder. `[vowifi].watchdog_recovery_enabled = false` preserves a wedged line for diagnosis. See specs/039-at-stall-watchdog.
- **The container no longer accumulates dead processes.** The tunnel keepalive shelled out to `timeout 3 bash -c '>/dev/tcp/...'` every 30 seconds, and the inner process was orphaned and never reaped — 462 zombies had built up in under four hours, which given enough uptime exhausts the process table and breaks something unrelated and hard to trace back. It now uses the built-in probe, which has the same 3-second timeout and waits for its child.

- **VoWiFi lines no longer lose SMS the carrier delivers through the modem's own storage.** A VoWiFi registration advertises voice capability, not messaging, so a carrier can deliver a text into the modem's own SIM storage instead of over the IMS registration — confirmed live: 6 of 7 parts of a real multi-part message sat unread because nothing on the VoWiFi path ever read that storage. The line's modem storage is now swept periodically (independent of `[cs].enabled`), reusing the same mechanism already shipped for VoLTE (specs/017). When a carrier delivers the same text over both the registration and the modem — which does happen — the operator now sees it exactly once instead of twice; VoLTE gains this same duplicate-suppression fix too, closing a latent gap that predated this change and affected it as well. The modem-storage sweep coexists safely with `vowifi-usim-bridge`'s own use of the same AT port (brief per-command sessions with a bounded retry, rather than one long hold), so it does not risk destabilizing EAP-SIM/registration. No configuration change. See specs/038-reliable-sms-delivery.

## v8.12.0

- **Inbound VoWiFi calls on Jio now connect instead of failing with a misleading `SDP Protocol Error`.** Jio's network was rejecting the bridge's `200 OK` because it never declared its own SIP capabilities (`Allow`/`Supported`) — the carrier's `cause=503 "SDP Protocol Error"` was boilerplate and had nothing to do with the SDP body itself, which sent five different SDP variants down a dead end before this was found. No configuration change; live-verified with a real inbound call on a Jio line (`media="both-ways"`, zero SDP-protocol-error `BYE`s).
- **SMS over IMS is now decoded and forwarded as readable text, not dropped or forwarded as raw bytes.** Three fixes together close this out: the bridge now declares `+g.3gpp.smsip` in its REGISTER `Contact`, which Jio requires before it will even attempt SMS delivery; the SIP parser was rewritten to frame messages on the actual wire bytes instead of a lossy copy, fixing a crash (and subsequent message corruption) on any binary-body `MESSAGE` — a bug affecting 3GPP SMS-over-IP on any carrier; and a new TS 23.040/24.011 TPDU decoder turns the delivered payload into an actual sender and message body. Live-verified end-to-end on a Vodafone/Vi SIM.
- **Outbound call signalling is now protocol-conformant end to end.** Fixes PRACK handling for reliable provisional responses, a `CSeq`-method dispatch bug, per-dialog identity (previously shared across dialogs), a provisional response that carries the SDP answer, and a malformed `BYE`. Also fixes an IPv4 XFRM `disable_policy` gap that was silently dropping decrypted Gm traffic (previously IPv6-only), spurious reinitiation triggered by ordinary P-CSCF churn, an origination retry spin loop, and compact SIP header parsing that could kill the reader on Jio's `183`. Jio itself still refuses every outbound origination at the network/provisioning level (announcement server, no `180`, vague reason codes) — that is carrier-side, not a protocol defect, and is not fixed by this change. Live-verified: outbound Vodafone/Vi calls place and connect.
- **Outbound calls now play the carrier's pre-answer audio instead of silence.** A carrier that sends an announcement before answering (or rejecting) an outbound call — e.g. Jio playing ~13.7s of message audio before a `480` — is now relayed live to the caller, the same way any other SIP client would render early media. Previously that audio was discarded until the real `200 OK`, so a caller heard nothing at all and a carrier-side rejection read as "no call is being placed." No configuration change; applies to every outbound call automatically. Live-verified against a real Jio line with a real phone call (specs/037-p-early-media).
- **New `siptest` daemon for agent-driven end-to-end testing of the bridge.** A standalone SIP softphone, driven over an HTTP control API, that registers to the bridge like an ordinary handset, places and receives real calls, and verifies audio in both directions with tone generation and Goertzel detection rather than just packet counts — closing the long-standing gap where `MediaReport::round_trip_delay` was always `None`. Supports PCMU and G.722 (`--codec {auto,pcmu,g722}`), records both directions to WAV, and rejects an inbound `INVITE` from anywhere but the configured bridge host outright, with no reply, so it cannot be made to send RTP at an arbitrary third-party destination. Ships as a separate binary (`siptest`); no change to the bridge's own runtime behavior. See `specs/037-siptest-softphone/quickstart.md`.

## v8.11.1

- **The cellular-internet sidecar now self-heals a wedged QMI control endpoint instead of deadlocking with the internet down.** When the carrier drops the modem's data session, the modem's QMI control channel can hang up — the `/dev/cdc-wdm0` node stays present but every `qmicli` open returns `endpoint hangup`, and the libqmi `qmi-proxy` keeps serving the dead handle, so the channel stays wedged even after the modem itself recovers. The sidecar's teardown previously treated only a *vanished* device node as recoverable, so in this state it retried the WDS stop forever, kept the session identity, and refused to dial again — leaving internet down until a manual container restart or USB reset. Teardown now diagnoses why the stop failed: if QMI is unreachable it recycles the stale `qmi-proxy` (so the next command re-opens the current device) and drops the stale identity; if the session has already ended it drops the identity — in both cases the supervise loop redials on its own. Observed live on an EC20F recovering a dropped session with no operator action. Also fixes a `session_connected` probe that matched `'disconnected'` as a substring of `connected`, so a torn-down session is no longer misread as still up. QMI-only and unchanged for the bridge; no configuration change (specs/032).

- **Every alert now names the SIM and the host it came from.** Both SMS forwards and critical-event alerts carry the card's phone number and an instance identity, so an operator watching a shared alert channel can triage without cross-referencing machine-shaped card ids against a spreadsheet or the logs (specs/034). The phone number reuses the per-line `msisdn` (VoLTE) and a new `msisdn` on `[[vowifi.line]]`, falling back to the live `AT+CNUM` value for circuit-switched cards; when no number resolves the Phone field renders the literal `unknown` rather than a fabricated value. The instance identity is a new optional `[alerts].instance_name`, shown in every embed footer as `gsm-sip-bridge · <name>`, falling back to the system hostname when unset. No configuration change is required — existing alerts simply gain the two fields.
- **The published bridge image is now ~60% smaller, and the legacy SWu tunnel engine is opt-in.** The default image (`ghcr.io/selvakn/gsm-sip-bridge:<version>` and `:latest`) is now a **slim** image built without the SWu/Python tunnel engine — no Python interpreter, no Python dependency tree, no vendored SWu-IKEv2 dialer (~72 MB, over 60% of the old image). It runs the default `strongswan` VoWiFi engine exactly as before. The bridge also no longer installs the `bind-tools` (the ePDG DNS lookup now resolves in-process, so `dig` is gone), `wget`, or — on the slim image — `net-tools` apk packages; the Alpine base still provides busybox `wget`/`route` applets, so this is a package trim, not a capability change. **Action required only if you set `[vowifi].tunnel_engine = "swu"`:** the slim image no longer contains that engine and the bridge now fails fast at startup with a message telling you so. Pull the **full** image instead — same name, `-swu` tag suffix (`ghcr.io/selvakn/gsm-sip-bridge:<version>-swu`), published on demand via the new "Publish SWu (full) Docker Image" workflow. Deployments on the default `strongswan` engine need no change; floating tags simply resolve to the slim image. The SWu engine's code and tests remain in the tree and in CI unchanged (specs/033).

## v8.10.0

- **One cellular card can now carry both the internet and the calls, with the bridge waiting for the uplink before it starts.** On a site with no wired or Wi-Fi uplink, the same SIM that handles VoWiFi can also provide the internet: VoWiFi uses the modem only as a SIM/APDU reader (`AT+CSIM`) and its ePDG tunnel rides the host's ordinary default route, so the modem's data bearer is free to carry traffic at the same time. Bringing that data connection up is now a separate, opt-in **cellular-internet sidecar container** (specs/032) that dials over the modem's **QMI** interface — deliberately QMI-only, so the modem's AT port stays free for the bridge and the two never contend. It reports healthy only once a DNS probe actually resolves through the cellular link (not merely that the interface has an address), and the bridge is gated on that with `depends_on: condition: service_healthy`, so it never starts registering against an uplink that does not exist yet. The sidecar owns the session lifecycle independently: it self-heals a dropped connection, survives a modem re-enumeration, and can be restarted without touching the bridge.
- **Opt-in and off by default — existing deployments are unaffected.** The base `docker-compose.yml` is unchanged and contains no reference to the sidecar, so nothing new runs and no startup dependency is added unless you explicitly include the overlay:

  ```
  docker compose -f docker/docker-compose.yml \
    -f docker/docker-compose.cellular-internet.yml up -d
  ```

  Configure it with `INTERNET_APN` (required — the carrier's *internet* APN, never an IMS one) and, if your modem's QMI node is not `/dev/cdc-wdm0`, `INTERNET_QMI_DEV`. See [docs/ec20-internet-plus-vowifi.md](docs/ec20-internet-plus-vowifi.md).
- **Start both services together from a clean state.** The ePDG tunnel runs with `mobike = no`, because the carrier's ePDG advertises MOBIKE support and then never answers — which means an already-established tunnel cannot migrate to a new source address. Switching the host's default route underneath a running bridge will therefore strand its tunnel until it is restarted; bringing the uplink up first and letting the bridge bind to it is exactly what the readiness gate arranges. Validated on an EC20F with a Vi India SIM carrying internet and VoWiFi calls simultaneously.
- **Requires a QMI-capable modem.** The sidecar drives data over QMI (EC20/EC25 and other Qualcomm-based Quectel modules). A non-QMI module — notably the UNISOC-based EC200U, which exposes no `/dev/cdc-wdm*` at all — is out of scope, and the sidecar fails fast at startup with an explicit message rather than silently degrading or reaching for the AT port. A modem that already brought a session up by itself (autoconnect is enabled out of the box on some units) is adopted rather than fought.
- **New published image.** Tagged releases now also publish `ghcr.io/selvakn/gsm-sip-bridge-internet` (multi-arch, amd64 + arm64, same version tags as the bridge), so a same-card-internet deployment can pull the sidecar instead of building it from a repo checkout. The bridge image itself is unchanged in content and size — the internet tooling ships only in the sidecar.

## v8.9.1

- **Fixed a hostname lookup in the PJSIP build that could stall every call by 5 seconds and get it rejected.** PJSIP resolves the local hostname as the first candidate when working out which address to advertise for media, and — with no STUN server configured, which is this project's default — it does so *per call*, while building the media transport, before the SDP answer and so before the `200 OK`. On a host where the container's hostname isn't in `/etc/hosts` and the nameserver drops rather than answers the query, that lookup blocks for the full resolver timeout (5s by default) on every call, which is long enough for the carrier or PBX to give up on the `INVITE` and reject the call; the inbound VoWiFi path pays it twice per bridged call. The build now sets `PJ_GETHOSTIP_DISABLE_LOCAL_RESOLUTION`, which skips the hostname candidate and leaves address selection to the default route plus a full interface enumeration — which is what actually got picked anyway, since the hostname typically resolves to a loopback address that PJSIP then ranks below the default route. No configuration change, and no behaviour change on hosts that were already resolving their hostname quickly. Reported by a user hitting the 5s stall.

- **A serial port that hangs the kernel driver no longer wedges the whole discovery scan (or daemon startup with it).** A specific modem interface can hang the kernel `option` USB-serial driver on any operation — even a bare open — in a way no userspace read-timeout can break; probing it during the startup/rescan scan used to block the entire daemon, and had already taken the deployed VoWiFi service down once on an unrelated restart (specs/030). Each per-port probe now runs on an abandonable worker bounded by a timeout (default 5s): a port that doesn't respond is abandoned and the scan moves on, and an interface that times out three times in a row is quarantined in memory for the rest of the process's life (logged once, at `WARN`, when it crosses that threshold). This is automatic and needs no configuration. Applies to startup discovery, the ongoing circuit-switched rescans, and the VoLTE `volte-discover-lines` startup scan.
- **New `[discovery]` config — an operator escape hatch for a known-bad port.** `excluded_ports` lists ports to never open or probe, by exact `/dev/ttyUSB*` path or (preferred, since it survives replug/reboot) a USB-topology fragment: `5-1.2.1.2:1.1` for one interface, `5-1.2.1.2` for a whole device. The abandon-on-timeout log prints the interface path so it can be copied straight into the list. `probe_timeout_ms` (default 5000, clamped up from a 1000ms floor) tunes the abandon budget. The section is optional; absent, discovery behaves exactly as before.
- **Outbound call origination no longer blocks the line's dispatch loop, so a mid-ring caller hangup is relayed and an inbound call isn't dropped.** Placing an outbound carrier call used to park the agent's dispatch loop in a blocking wait for up to ~80s (specs/029). During that window a caller who hung up mid-ring was never noticed — so **no `CANCEL`** reached the carrier (it kept ringing the destination and could connect a phantom call) — and an inbound call arriving in the meantime got silence until its own timer expired. The origination wait is now interruptible: the loop keeps watching the caller's line, sends a `CANCEL` within ~100ms of a caller hangup, and stays responsive to inbound work throughout. CANCEL/INVITE responses are correlated by `CSeq`, and a CANCEL that fails to send is retried rather than dropping a live INVITE.

## v8.8.0

- **A silently-dropped carrier signaling (Gm) connection is now detected and reconnected automatically, instead of leaving a line dead until the next renewal or a restart.** A registered VoWiFi/VoLTE line whose Gm TCP connection was reset without notice used to keep reporting itself `Registered` while being unable to place or receive a call — for up to ~55 minutes, until a scheduled renewal happened to rebuild it, or indefinitely (found live during specs/025 T072). The line's dispatch loop now sends a lightweight SIP `OPTIONS` keepalive on a 2-minute idle timer; a failed or unanswered probe triggers a proactive reconnect (confirmed by a follow-up probe before the line is reported healthy again), and repeated failure escalates to a full re-registration — all deferred around any call in progress. Both halves of the Gm association are covered (the connection the line registered over and the carrier-facing inbound listener). Health is visible in `vowifi-status`/`volte-status` (`gm_connection: up | reconnecting … | failed …`) and on the metrics endpoint (`gsm_sip_bridge_vowifi_gm_connection_up`).
- **Upgrade note — new alert defaults enabled.** A new `[alerts.gm_connection_lost]` category fires when a line's Gm connection stays unrecoverable past `unhealthy_sec` (default 300s), with a paired recovery notice. Unlike the other alert categories it defaults **enabled**, since a registered line that cannot restore its connection is unambiguously an incident. An existing `config.toml` with no such section gets it on automatically at the 300s threshold and the global `[alerts]` webhook; set `enabled = false` under `[alerts.gm_connection_lost]` to silence it.

## v8.7.1

- **Fixed a startup/re-registration race that could leave a VoWiFi line stuck "unreachable" for minutes.** A modem line's `vowifi-ims-agent` used to independently reopen the modem's AT port at its own startup and on every re-registration to derive MCC/MNC/IMSI/IMEI whenever they weren't explicitly pinned in config — the default case. That raced `vowifi-usim-bridge`, which starts around the same moment and holds the same port open indefinitely for AT+CSIM proxying; the two processes writing to the same serial port concurrently could garble each other's AT command/response bytes (`AT+CIMI failed: 3`), and since `vowifi-usim-bridge` never releases the port, the agent kept failing every 5s restart until it happened to land in a moment usim-bridge was briefly idle. `discover` already reads the modem's IMSI once during its own probe; it now also derives whatever else is missing (IMEI, MCC/MNC) in that same one-shot pass, before any long-running process exists to race against — closing the gap instead of just narrowing it.

## v8.7.0

- **A configured VoWiFi line that never comes up at startup is now retried, self-heals, and is reported instead of silently missing.** A `[[vowifi.line]]` pin (`modem_port`/`modem_serial`) that raced a slow-enumerating modem at boot used to just be absent from `vowifi-status` with no indication anything was wrong. `discover` now keeps retrying in the background when no VoWiFi line resolved at startup, and starts the subsystem automatically the moment the pinned line is found — no restart needed. If it's still missing, `vowifi-status` and `healthcheck` now report it explicitly (`Configured line ... NOT RUNNING`), and an opt-in Discord alert (`[alerts.line_discovery_failed]`) fires after a grace window, with a matching recovery notice if it comes up later.
- **`discover`'s SIM probe now retries a transiently-unreadable card instead of giving up immediately.** A SIM that answers `AT+CPIN?` with an error right at boot (found live on real EC20 hardware) used to be reported as unusable for the rest of that run. `discover` now attempts one `AT+CFUN=0` -> `AT+CFUN=1` radio cycle and re-probes before giving up — scoped to the one-shot startup scan only, never the ongoing background rescan, so a modem that's already registered or mid-call is never touched.

## v8.6.0

- **`[scheduled_restart].restart_mode`: choose a soft radio cycle instead of a full modem reset.**
  The nightly preventive restart has always sent `AT+CFUN=1,1` to every card — a complete module
  reset that can move the card's ttyUSB path. Setting `restart_mode = "radio"` sends `AT+CFUN=0` ->
  `AT+CFUN=1` instead: it drops and re-acquires network registration without power-cycling the
  module or re-enumerating USB. Default (`"full"`) is unchanged; manual `card restart` is
  unaffected either way.

## v8.5.1

- **VoWiFi USIM bridge now self-heals a SIM that drops off the modem bus.**
  A physically/electrically dropped SIM used to surface only as a repeating
  `AT+CSIM failed` warning with no automatic recovery — the existing
  auto-recovery (power-cycle via `AT+CFUN=0` -> `1` after 3 consecutive
  failures) was wired to a different process than the one that now actually
  talks to the SIM, so it never fired. The recovery is now wired into the
  process that owns the modem connection, so a dropped SIM reconnects on its
  own within seconds instead of requiring a manual container restart.

## v8.5.0

- **`gsm-sip-bridge pcsc-list`: enumerate every PC/SC reader's card without
  hand-decoding `EF_IMSI`.** A multi-reader `pcsc_reader` deployment
  (specs/023-omnikey-pcsc-vowifi) needs each line's `imsi_override` to name
  which physical reader's card it owns — previously that meant running
  `pySim-read.py`/`opensc-tool` and decoding the SIM's BCD-encoded `EF_IMSI`
  by hand. This lists every real (non-vpcd) reader with whatever card it
  holds — IMSI, MCC/MNC (from the same `EF_IMSI`/`EF_AD` read `vowifi-plmn
  --pcsc-imsi` uses), and a carrier name looked up against
  `mcc-mnc-lookup.com` — in one table. A reader with no card, or a card whose
  identity can't be fully read, still gets a row with a status note instead
  of aborting the whole listing; a failed carrier lookup (offline, API
  unreachable) just leaves that column blank. Diagnostic-only, same category
  as `vowifi-imsi`/`vowifi-plmn` — no effect on any running line.

## v8.4.0

- **Circuit-switched call handling can now be turned off entirely.**
  `[cs].enabled` (default `true`) stops the circuit-switched daemon's modem
  discovery, periodic rescan, AT traffic, and call handling outright — for a
  deployment where every call already goes over VoWiFi or VoLTE, there is no
  more background probing of a path that will never carry a call. A
  deployment that does not set it is byte-for-byte unaffected.

  **Upgrade-visible behaviour**: if this deployment previously registered a
  trunk with a PBX and you set `[cs].enabled = false` without also enabling
  VoWiFi or VoLTE, that trunk registration stops — with nothing behind it,
  keeping it up would advertise capacity that no longer exists, so the PBX
  will mark it down. The startup log names `[cs].enabled` as the reason. If
  VoWiFi or VoLTE is enabled, this has no effect: that subsystem already
  owns the telephone-facing side and is untouched.

  A voice-capable modem with no `[[vowifi.line]]` override, which the
  circuit-switched path reserves for itself while enabled, becomes
  available to VoWiFi once the flag is off — so a VoWiFi-only deployment
  needs no `[[vowifi.line]]` entries even on hardware VoWiFi alone would not
  have claimed by default. The metrics/control/message-store services this
  process hosts alongside the circuit-switched path keep running unchanged.
  See `docs/configuration.md#cs`.

- **Outbound calling.** `[outbound].enabled` lets the PBX — or, in SIP server
  mode, a registered phone — dial out through the mobile network, on
  whichever line (circuit-switched, VoWiFi, or VoLTE) is idle. Off by
  default, and a deployment that does not enable it is unaffected.

  A PBX INVITE to the bridge's trunk account, or a registered phone's own
  INVITE (302-redirected back to the bridge's dial-out port instead of the
  `403` it always got before), picks the first idle line with no path
  preference and dials it. The destination is the Request-URI's user part,
  dialed verbatim — no allow-list. Refused with `503` if every line is busy,
  `484` for an invalid destination; a carrier rejection is relayed with its
  own status where the path can determine it, distinguishing "unanswered"
  from "refused" in both logs and the `gsm_sip_bridge_outbound_attempts_total`
  metric.

  Circuit-switched and VoWiFi/VoLTE lines each live in their own process
  with their own line pool — there is no cross-process fallback between
  them, and no cross-process audio bridge exists for the circuit-switched
  case, so a line pool with nothing idle refuses outright rather than
  reaching into the other process's lines.

  Two known limitations, tracked in `docs/todo.md`: circuit-switched call
  progress is coarse (accepted once dialing is confirmed, not once
  genuinely answered — the modem's `ATD` response doesn't distinguish the
  two), and the VoWiFi/VoLTE dispatch loop blocks for up to ~80 seconds
  while a call is in flight, during which a caller hanging up mid-ring can't
  trigger a CANCEL and an unrelated inbound call is dropped.

## v8.3.0

- **The bridge can now be the SIP server itself, so a small deployment needs no
  PBX at all.** Set `[sip_server].enabled` and IP phones REGISTER directly to
  the bridge; inbound calls from any of the three carrier paths — circuit-
  switched, VoWiFi, VoLTE — ring one configured account. Off by default, and a
  deployment that does not enable it is byte-for-byte unaffected.

  Previously a PBX was a hard dependency however small the site: the bridge
  could only deliver a call by registering to a telephone system as a trunk and
  INVITEing it. For one SIM and one desk phone, standing up and maintaining
  that PBX was the larger half of the work.

  Phones authenticate with digest credentials from
  `[[sip_server.account]]`, and the registrar handles the full registration
  lifecycle: challenge, refresh, expiry negotiation, explicit
  un-registration, replay rejection, and a handset that moves to a new
  address. Inbound only — a phone cannot dial out over the mobile network,
  which the bridge has never been able to do, and the attempt is refused
  explicitly rather than left to time out.

  **Enabling it requires moving one port.** `[sip_server].listen_port` and
  `[sip].local_port` are two separate SIP endpoints and cannot share one UDP
  socket, and both default to 5060 — so leave 5060 for the phones and set
  `[sip].local_port = 5062`. The mismatch is refused at startup with the fix in
  the message, as is a leftover `[sip].server`, a `ring_aor` matching no
  configured account, and duplicate account names, a `listen_port` colliding
  with a running VoWiFi/VoLTE telephony agent's fixed internal ports or
  per-line loopback span, and `[vowifi].enabled` alongside a running VoLTE
  telephony side (both would try to host the registrar). None of those fail
  silently at call time.

  Digest authentication is replay-safe: a nonce-count is only accepted after
  the credential that goes with it is verified, so a captured or guessed
  request can no longer advance — and thereby lock out — another account's
  counter, and a legacy request that claims `qop=auth` without the `nc`/
  `cnonce` RFC 2617 requires it to carry can no longer skip the replay check
  meant for it. The wildcard `listen_addr` (the default) no longer appears
  verbatim as the calling identity in a handset's From header; the realm
  stands in for it instead.

  Five `gsm_sip_bridge_sip_server_*` metrics; see
  `docs/operations.md#sip-server-mode` for the runbook, including the one
  handset setting ("accept SIP only from proxy") that interacts with the
  two-port design. On the VoWiFi/VoLTE paths the registrar is hosted by the
  telephony agent, which serves no `/metrics` of its own — those gauges are
  now reported over the agent's existing control channel and exported by the
  daemon that actually serves `/metrics`, rather than silently reading zero.

- **A line whose tunnel interface cannot be recreated no longer tears down its
  SA — or kills its agent — every 30 seconds while it waits.** The steady-state
  `TunVanished` branch recreated the line's XFRM interface and then terminated +
  reinitiated its IKE_SA unconditionally, including when the recreation had just
  failed, and the caller restarted the line's `vowifi-ims-agent` on top of that.
  A failed recreation is now its own outcome (`DegradeReason::TunUnavailable`)
  and does neither.

  Measured live 2026-07-31, across nine container restarts on two Airtel lines:
  when the container is replaced, the *previous* run's `ims<N>` namespaces
  survive it, and with them the `tun23-<N>` devices holding this deployment's
  `if_id`s — so for about two and a half minutes no tunnel interface can exist
  at all. Both lines came up in 163–195s on immediate replacement, against 11s
  when the same restart followed a three-minute stop, which is what identifies
  the wait rather than the startup as the cost. Over two startups through that
  window:

  | | before | after |
  |---|---|---|
  | IKE_SA setups, line 0 | 8 | 2 |
  | IKE_SA setups, line 1 | 6 | 2 |
  | time to both lines up | 195s, 195s | 166s, 166s |

  Two per line over two startups is the floor — one apiece. None of the extra
  setups could produce a data path, and all of them were visible to the carrier
  as connection churn. Waiting costs nothing by comparison: a line with no
  interface carries no traffic either way, and the first tick after the id
  frees recreates it and recovers normally.

  The agent-restart half of this changed nothing measurable — 48 restarts over
  two startups, before and after. Nearly all of them are the agent's own
  crash-loop (it starts, cannot reach its P-CSCF without an interface, exits,
  and is restarted 5s later), which this does not address; suppressing that
  would mean not starting the agent until its line has an interface, which is
  not attempted here. The tick-driven kills are gone because killing a process
  over a condition it cannot affect is wrong on its own terms.
- **The `if_id`-claimed diagnostics no longer send you after a leak that isn't
  there.** The interface-creation failure message stated as fact that
  `ip xfrm state flush && ip xfrm policy flush` releases a claimed `if_id`. It
  does not, and the reason is now understood: an XFRM interface registers its
  `if_id` in the namespace it was *created* in rather than the one it is moved
  to, so `tun23-N` holds the id against the host namespace while being
  invisible to `ip link show` there — no XFRM state is involved and nothing
  flushes a netdev. Neither `reclaim_stale_xfrm`, nor the shutdown plan's
  `ip netns del`, nor a clean exit 0 shortened the wait; a fully stopped
  deployment still held both ids 2m29s later. `docs/operations.md` now leads
  with that measurement, explains why a *healthy* deployment also refuses its
  own ids, and keeps the unfiltered flush only for the genuinely different case
  of foreign XFRM state that `supervise` declines to touch.

## v8.2.0

One correction, to a claim this project had been repeating in config
validation, docs, and its own code comments: that a card-reader line's
network identity cannot be read from the card. It can. Everything that
identifies a SIM — the IMSI, and the MCC/MNC derived from it — lives on the
card and is now read from it, leaving `imei_override` as the only identity
field a `pcsc_reader` line genuinely cannot obtain that way, because an IMEI
belongs to a device rather than a card.

### Upgrading — no action required

Nothing here needs a config edit. A `[[vowifi.line]]` that pins `mcc`/`mnc`
keeps working exactly as before; an explicit pair still wins over the derived
one. Removing them is now the better default, and the reason is below.

- **A `pcsc_reader` line no longer needs `mcc`/`mnc` configured.** v8.1.0
  required them "because there is no modem to derive them from", which was the
  wrong reason: both live on the card. The MCC is the first three IMSI digits,
  and whether the MNC is 2 or 3 digits long is stated by the card's own `EF_AD`
  (`6FAD`, TS 31.102 §4.2.18 byte 4) — the modem path had simply been reading
  that byte via `AT+CRSM`, and the derivation was never ported to
  `modules::usim::ApduTransport` when the rest of the SELECT/READ/AUTHENTICATE
  logic was. It is now: `usim::read_mnc_length` and
  `plmn::derive_plmn_from_card` work over either transport, `vowifi-plmn` takes
  `--pcsc-imsi <IMSI>` alongside `--modem <port>`, and both consumers
  (`supervise` for the ePDG FQDN, `vowifi-ims-agent` for the IMS realm) use the
  card path for a card-reader line. Existing configs that set `mcc`/`mnc`
  keep working unchanged — an explicit pair still wins — but **omitting them is
  now preferred**, since a hand-written pair with the wrong MNC length silently
  builds both the wrong ePDG FQDN and the wrong IMS realm. The one card that
  still needs them pinned is one whose `EF_AD` omits the MNC-length byte (some
  legacy 2G SIMs): the modem path falls back to the serving PLMN from
  `AT+COPS`, but a reader has no radio, so that line fails at startup with an
  error saying to set them explicitly.
- `imsi_override` remains mandatory on a `pcsc_reader` line, with its rationale
  corrected in the error message and docs: it is the reader-to-line binding key
  (which physical card this line owns must be known before any card session
  exists, and `eap-sim-pcsc` needs it in the rendered NAI), not a workaround
  for an unreadable IMSI — `PcscTransport::connect` reads `EF_IMSI` off every
  candidate reader. `imei_override` also stays optional and auto-generated; an
  IMEI is a device identity and genuinely is not on the card.

## v8.1.0

Repository maintenance, one structural fix, and a run of VoWiFi fixes found
by getting two lines up simultaneously for the first time. CLI help text and
every `*-shell-env` output were verified byte-identical across the refactors.

### Upgrading — one config change needs action

**If you set `pcscf_source_path` by hand, update it.** `[vowifi]`'s value is
now a *base* with the line index appended, so a config still saying
`/tmp/pcscf` produces `/tmp/pcscf-0`, `/tmp/pcscf-1`, ... and the literal
`/tmp/pcscf` is never written again. `[volte].pcscf_source_path` must
therefore name one specific line — it defaults to `/tmp/pcscf-0`. Both VoLTE
failure paths now say so explicitly rather than reporting a bare "no P-CSCF
available", so a stale setting diagnoses itself.

Deployments that never set either key need no edit. Nothing else requires
one: the per-line charon assets and the healthcheck start period below both
change under the container, not in your config.

### Multi-line VoWiFi now actually works

Two lines had never both established at once before, and four separate
defects were hiding behind that. All were found on real hardware (an EC200
with a Vodafone SIM plus an OmniKey PC/SC reader with a second), and both
numbers now register with their carriers and answer inbound calls.

- **Breaking (operational): one shared charon serves every line.** Each line
  used to spawn its own. charon's socket-default plugin sets `SO_REUSEADDR`
  but never `SO_REUSEPORT`, so N daemons in one network namespace all
  wildcard-bind `0.0.0.0:500`/`:4500` and exactly **one** receives every
  reply; the losers retransmit into the void and give up, which the carrier
  reports to callers as the line being *"switched off"*. Demonstrated rather
  than deduced: on one boot line 0 established and line 1 timed out, and on
  the very next restart of the same image the two swapped.

  Per-line isolation never depended on per-line processes — a CHILD_SA is
  bound to its line by the `if_id` in its own connection block and by the
  pre-created `tunN` XFRM interface in that line's netns, and the kernel keys
  SA lookup on `if_id` regardless of which daemon installed it. Connections
  are now named per line (`ims0`, `ims1`, ...); the template's
  `remote { id = ims }` stays literal, since that is a protocol identity the
  ePDG matches to select the IMS APN. Recovery stays scoped: the daemon is
  restarted only when genuinely dead (atomically, so two lines noticing the
  same death cannot restart it twice), and every other fault is repaired per
  connection, leaving other lines' tunnels up. Rendered assets move from
  `/etc/strongswan-line-N.conf`, `/tmp/charon-N.log`, `/var/run/charon-N.vici`
  and `/etc/swanctl/conf.d-N/` to single shared paths plus one connection file
  per line in `/etc/swanctl/conf.d/`.
- **MOBIKE is off.** charon defaults it on and, on a multi-homed host,
  promptly sends an INFORMATIONAL carrying `ADD_4_ADDR`/`ADD_6_ADDR`.
  Vodafone India's ePDG advertises `MOBIKE_SUP` and then never answers it, so
  charon retransmits five times, concludes the peer is dead, and tears down a
  completely healthy tunnel (observed: established 03:21:55, gone 03:24:45).
  MOBIKE exists so a *client* can survive its own address changing; a bridge
  on a fixed host can only ever lose by it.
- **The P-CSCF plugin config is generated, not shipped fixed.** The osmocom
  fork's plugin keys its `enable` block by *connection name*, so naming
  connections per line silently disabled it everywhere. The failure looks
  nothing like its cause: charon simply omits `PCSCF4`/`PCSCF6` from its
  `CPRQ`, no carrier ever returns a P-CSCF, and every line establishes a good
  tunnel then tears it down for lacking one — about every 30s, forever.
- **Agent A waits for a busy modem serial instead of failing.** A modem line's
  serial has two legitimate claimants — the usim bridge (while charon has the
  virtual card powered on for EAP-AKA) and the IMS-AKA registration — and
  `serialport` opens exclusively. Losing the race failed the agent outright and
  the supervisor rebuilt the whole IMS session five seconds later, over a
  conflict that clears in seconds. Neither side holds the port for long: the
  bridge drops it on Power Off, and the registration transport is dropped when
  the REGISTER exchange returns, so a bounded wait resolves it. (Verified on a
  live two-line deployment: with both lines registered, nothing held the port
  at all.)
- **Agent B retries a control-channel bind instead of giving up.** The veth it
  binds to only exists once that line's tunnel is up, so `EADDRNOTAVAIL` is a
  normal startup condition — but the bind was one-shot, permanently dropping
  whichever line was slower, with a single already-scrolled-past ERROR to say
  so. Lines come up in whatever order their carriers answer, so which line was
  lost varied run to run.
- **Breaking: `[vowifi].pcscf_source_path` is a base, not a file.** The line
  index is appended (`/tmp/pcscf-0`, `/tmp/pcscf-1`, ...). Each line's
  supervisor writes its own tunnel-assigned P-CSCF there and each line's Agent
  A reads it back, so one shared file had concurrently establishing lines
  overwriting each other — the loser registered against the *other* carrier's
  proxy, unreachable from its own netns, and crash-looped. Observed live
  holding an address belonging to neither line.

  `[volte].pcscf_source_path` consequently defaults to `/tmp/pcscf-0`, naming
  one VoWiFi line explicitly: with several lines there is no single "the"
  address to borrow. **If you set either key by hand, update it** — a config
  still saying `/tmp/pcscf` will now find nothing, and both VoLTE failure
  paths say so explicitly rather than reporting a bare "no P-CSCF available".
- **Fixed: a line could re-establish its tunnel every ~30s, forever.** The
  line's XFRM `if_id` stays claimed by leftover kernel state from an earlier
  container run — XFRM policies/states and leaked default-namespace veth ends
  that all outlive the container — so its tunnel interface cannot be
  recreated. The supervisor detected it missing, recreated it, failed, and
  tore down a healthy CHILD_SA to retry. Every step of the interface setup
  discarded its result, so nothing said why; the kernel had been answering
  `RTNETLINK answers: File exists` for a name that existed nowhere. The
  outcome is now checked and reported, with the remedy, and
  `docs/operations.md` documents the cleanup. Deliberately not automatic:
  flushing XFRM state would destroy an unrelated IPsec deployment sharing the
  host, and iproute2 offers no way to delete selectively by if_id.
- **Fixed: the container's `HEALTHCHECK` called working deployments
  unhealthy.** A line's P-CSCF is reachable only inside that line's ePDG
  tunnel namespace, and the probe ran in the default namespace, so it could
  never succeed. This was a regression in the bash-to-Rust port above: the
  original ran the probe under `ip netns exec`, and the port kept the
  namespace for the interface-address check directly above it while dropping
  it here. Entering a namespace in-process would need `setns` — the only
  `unsafe` this binary would contain — so the probe re-executes the binary
  under `ip netns exec` via a hidden `tcp-probe` subcommand, adding no
  runtime dependency.

- **The healthcheck's start period is 180s, not 15s.** A line is healthy only
  once its ePDG tunnel is up and has been assigned a P-CSCF, which is carrier
  round-trips, not process startup: measured 30-60s to establish, with one
  line churning ~2min before settling. The old 15s declared the container
  unhealthy at 105s, mid-startup. This only became visible once the probe
  above started reporting true state.

### Maintenance

- **The `CommandRunner` handle-lifecycle bug class is now a compile error.**
  The same defect shipped seven times across the supervision loops; none was
  caught by the 650+ mock-based tests covering that code. `ChildHandle` is no
  longer `Copy`, `wait` consumes it, a new `reap` replaces every
  `signal(Term); wait()` pair with signal-poll-escalate, and genuinely shared
  claims are `Arc<ChildHandle>`. A new `conformance` module asserts every
  handle invariant against **both** the mock and real runners, so the
  mock/real divergence that hid the bug fails in CI instead of in production.
- **`docker/healthcheck.sh` is now `gsm-sip-bridge healthcheck`** — the last
  orchestration left in bash after specs/021. Its per-line checks go through
  the same tested `CommandRunner` seam as the rest of `supervise`, with nine
  tests covering the cases the bash had none for (per-line fault reporting,
  the engine-specific tunnel interface that once made every strongswan
  container report unhealthy, and zero-lines degrading rather than failing).
  The image no longer needs `bash` arrays, `/dev/tcp`, or `eval` of a
  shell-env dump.
- **A shared `line` module** now holds what VoWiFi and VoLTE had each
  reinvented: candidate classification, stable card-id ordering, the
  `max_lines` cap, per-index resource derivation, and manifest read/write.
  `shift_ipv4` existed twice byte-identical; `volte::discovery` imported
  `FailedLine` *from `vowifi::discovery`* (the LTE path depending on the
  Wi-Fi path); and `modules::discovery` kept private copies of VoLTE's
  manifest path constants with a comment saying to keep them in sync by
  hand. All three are gone — `line` sits below both subsystems, so the
  layering dilemma is removed rather than documented.
- **Breaking: a VoLTE line's index-0 namespace and veth interfaces are now
  suffixed** (`volte0`, not `volte`), matching VoWiFi. VoLTE special-cased
  index 0 to keep the unindexed base for single-line back-compat, so the two
  subsystems had two rules for the same derivation and line 0 was the one
  line whose names could not be predicted from its index. Teardown reads the
  names back out of the manifest, so a restart picks up the new ones cleanly.
- **Line manifests carry a `schema_version` and refuse a mismatch.** They are
  contracts between processes that may be different builds (a rolling update,
  or a `volte-status` from another binary), and both previously used
  `#[serde(default)]` — so a renamed field deserialised to its default and a
  line came up with, say, an empty APN. That exact failure is documented in
  `volte::discovery` as having attached the network's default bearer instead
  of the IMS one, looking fully configured while the P-CSCF was unreachable.
- **Dependencies refreshed**: `rand` 0.8 -> 0.9 (`thread_rng`/`gen_range`
  renamed), `rusqlite` 0.32 -> 0.37, `toml` 0.8 -> 0.9, `cron` 0.12 -> 0.17,
  `socket2` 0.5 -> 0.6, `base64` 0.22 -> 0.23, `md-5` 0.10 -> 0.11, plus every
  semver-compatible update. `toml` 0.9 changed `str::parse::<Value>()` to
  parse a bare *value* rather than a document, so the config loader now uses
  `toml::from_str`. **`prometheus` deliberately stays on 0.13**: 0.14 changes
  `with_label_values` to take `&[&String]`, which is 30+ call sites of churn
  for no fix and no feature.
- **Fixed: pjlib aborted on every container shutdown.** `Endpoint::drop`
  called `pjsua_destroy()` without registering the calling thread, unlike
  every other method on the type. `Drop` runs on whoever owns the value at the
  end — a Tokio worker, once `pool_handle.abort()` tears the CardPool down —
  and pjlib refuses to be called from a thread it has never seen. The
  assertion fired *after* the clean-shutdown log lines and the exit code
  stayed 0, which is why it read as cosmetic noise. Thread registration is now
  applied at every pjlib entry point rather than reasoned about per caller.
  Verified on hardware: the assertion is gone and shutdown ends with a proper
  "SIP account unregistered".
- **`config.toml` is now parsed by serde**, replacing ~1400 lines of
  hand-written `toml::Value` walking with declarative structs. The file format
  is unchanged — every key, default and range is preserved field by field —
  but the parsed shape is now split from the runtime shape, which is what
  makes `deny_unknown_fields` safe: `VowifiConfig`/`VolteConfig` carry
  per-line *derived* fields (`netns`, `veth_*`, `strongswan_if_id`) that are
  not settings, and deriving strictness on them directly would have started
  *accepting* them as settable. Each section's key list is now generated by
  the same macro that generates its struct, so the parser, the docs test and
  serde cannot disagree. See
  [docs/migrating-config-to-strict-parsing.md](docs/migrating-config-to-strict-parsing.md).
- **Breaking: an unknown key in `config.toml` now fails startup** instead of
  emitting a `tracing::warn!` and continuing. A typo silently did nothing:
  `max_line = 2` (missing the `s`) left the real setting at its default, and
  the one WARN was buried in a container's modem-probing startup noise —
  often emitted before the configured log level had even been applied. In a
  system where a wrong value has produced a line that attaches to the wrong
  bearer and looks healthy while being unreachable, a setting the operator
  believes they wrote and the bridge silently ignored is not a warning. Every
  offending key is reported in one error, qualified by section, so several
  typos are learned in one run rather than one per restart.
- **New `tests/test_config_docs.rs`** asserts `docs/configuration.md` and
  `config.toml.example` actually cover what the parser accepts, in both
  directions. Now that an unknown key is fatal, an undocumented key is one an
  operator can only find by reading the source, and a stale key in the
  example would fail every fresh deployment on first start.
- **Breaking: the three VoLTE metrics using the pre-v5 `gsm_bridge_` prefix
  are renamed** to `gsm_sip_bridge_volte_registered` / `_pdn_up` /
  `_registrations_total`. Every other metric moved to `gsm_sip_bridge_` in
  v5; these three were added later and reintroduced the old prefix, so all 31
  metrics now share one. Update any dashboard or alert rule referencing them.
- **An I/O failure no longer reports as a configuration error.**
  `From<io::Error>` mapped *every* I/O error to `BridgeError::Config`, so a
  serial port that vanished mid-call, a refused socket, and an unwritable log
  all told the operator to check config.toml. There is now an `Io` variant
  that retains the source, so callers can match on `ErrorKind`.
- **Store migrations are a table** rather than a chain of near-identical
  `if version == "N"` blocks; adding one is a single entry instead of ~10
  lines with a hand-copied version number in the `UPDATE`.
- **~100 stale references to `docker/entrypoint.sh`** across the source and
  docs claimed it still supervises agents, creates veth pairs, and runs
  cleanup traps. It has been a 28-line exec shim since specs/021; they now
  point at the `supervise::` module that actually does the work, and
  `supervise/mod.rs` carries a table mapping each concern to its module.

- **The CLI handlers moved out of `src/main.rs` into
  `gsm_sip_bridge::commands`** (2099 lines → 28). A binary crate's items
  cannot be imported from `tests/`, so all 40 handlers — line resolution,
  call reporting, and the `*-shell-env` printers whose output
  `docker/healthcheck.sh` `eval`s — had no tests at all, for a purely
  structural reason. `main.rs` is now argument parsing, logging setup, and a
  dispatch call; the 24-arm `if let Some(Commands::X(..))` chain became a
  `match`, so a new subcommand that is not wired up is a build error rather
  than one that silently falls through and starts the daemon.
- **The three `*-shell-env` printers now return a `String`** rather than
  writing to stdout (`render_vowifi_shell_env`, `render_discover_shell_env`,
  `render_volte_discover_lines_shell_env`), which is what makes them
  assertable. Six new tests in `tests/test_shell_env_contracts.rs` pin the
  contract: array element counts matching `LINE_COUNT` (which
  `healthcheck.sh` indexes in a `seq` loop), every key still emitted when
  zero lines resolve, and `shell_quote` escaping against injection.
- **`make lint` now lints the whole workspace** (`cargo clippy --workspace
  --all-targets -- -D warnings`). It previously covered only the
  `gsm-sip-bridge` and `pjsua-safe` crates' default targets, so `amr-safe`,
  `amr-sys`, `pjsua-sys`, every integration test, and every `#[cfg(test)]`
  module were never linted — hiding ~15 warnings including genuinely dead
  test-support code. All of them are now fixed and the gate is clean.
- **`deny.toml` no longer hard-errors.** It used `[advisories]
  vulnerability`/`notice` and `[licenses] unlicensed`, all removed from
  cargo-deny and now rejected outright — so `cargo deny check` failed for
  anyone who had the tool installed, which `make lint`'s `if command -v`
  guard quietly hid. Rewritten against the current schema, and CI now
  installs cargo-deny so the dependency policy is actually enforced.
- **`make test` prefers `cargo nextest`** when installed, which applies the
  20s per-test timeout `.config/nextest.toml` has always described but
  nothing ever ran; falls back to `cargo test` otherwise. CI installs it.
- **Removed dead weight**: `docker/grafana/dashboards/gsm-bridge.json` (an
  orphaned 28-panel dashboard mounted nowhere — `docker-compose.yml` only
  mounts `grafana/provisioning` — and querying the pre-v5 `gsm_bridge_*`
  metric names that no longer exist), the entirely unused
  `gsm-sip-bridge/tests/common/` harnesses (`PtyHarness`, `PbxHarness`,
  `temp_store`, `null_alsa_device`) along with the 25 `mod common;`
  declarations that existed only to satisfy them, and the vestigial no-op
  `make test-bash` target.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:8.1.0
```

## v8.0.0

A VoWiFi line's SIM no longer needs a modem at all — it can sit directly in
a physical PC/SC smart-card reader instead.

- **PC/SC card-reader-backed VoWiFi lines** (`specs/023-omnikey-pcsc-vowifi`) — validated against a real OmniKey AG 3x21 reader — cover **both** halves of a line: the ePDG tunnel (strongSwan's `eap-sim-pcsc` talking to `pcscd` directly) and, new in this release, IMS-AKA SIP registration itself. Until now only the tunnel had a PC/SC path; `ims::register_session` (used by `vowifi-ims-agent`) talked to the SIM exclusively over a modem's `AT+CSIM`, so a genuinely card-reader-only deployment's tunnel came up but the line never registered or answered a call. A new `modules::usim::ApduTransport` trait generalizes the existing SELECT/READ RECORD/AUTHENTICATE logic over either transport (`AtCommander`'s `AT+CSIM` or the new `modules::pcsc_card::PcscTransport`), so both paths share one implementation. Opt in with `[[vowifi.line]] pcsc_reader = true` plus mandatory `imsi_override`/`mcc`/`mnc` (no modem to derive them from); coexists with modem-backed lines in the same deployment, sharing `[vowifi].max_lines`. Requires `[vowifi].tunnel_engine = "strongswan"` (the default) — the `swu` engine has no PC/SC support and refuses to start with a `pcsc_reader` line configured. See [docs/omnikey-pcsc-vowifi.md](docs/omnikey-pcsc-vowifi.md).
- **New [docs/supported-hardware.md](docs/supported-hardware.md)** — a compatibility matrix of every modem/reader model this project runs against (Quectel EC20, EC200/EC200U, and now the OmniKey AG 3x21 reader) crossed with the three call modes (circuit-switched, VoWiFi, VoLTE), distinguishing what's actually been live-tested from what the code merely doesn't prevent.
- No modem means no `AT+CGSN` IMEI either — a stable, Luhn-valid one (TS 23.003 Annex A) is auto-generated per line from its own IMSI unless `imei_override` is set explicitly.
- With more than one `pcsc_reader` line configured, each connects to *its own* physical reader — matched by reading each candidate reader's own `EF_IMSI` and comparing it to the line's configured IMSI (the same disambiguation `eap-sim-pcsc` already does for the tunnel side), with each candidate's probe held inside a PC/SC transaction so two lines' concurrent probes at startup can't interleave and corrupt each other's reads. Config now also rejects two `pcsc_reader` lines sharing the same `imsi_override` outright, since that would let both resolve to the same physical card while whatever SIM the other line actually meant went unused.
- **Fixed: `pcscd`'s virtual `vpcd` reader was required even in a deployment with no modem-backed lines at all**, so a genuinely card-reader-only setup failed to start on a virtual reader nothing would ever use. Now provisioned only when at least one modem-backed line exists.
- **Fixed: `READ RECORD` against a real PC/SC reader silently returned nothing.** `AT+CSIM` over a modem resolves a `Le=00` ("give me whatever's there") request transparently; a real PC/SC reader instead answers with `SW=6C1A` ("wrong length; here's the real one") and no data, which — undetected — made every `EF_DIR` record look empty and USIM AID discovery fail outright.
- **Live-verified end to end** with the modem physically removed (a genuinely card-reader-only deployment, not just mixed): ePDG tunnel established, IMS-AKA `REGISTER` got `200 OK`, the network's own `NOTIFY` confirmed an active registration for the MSISDN, and a real inbound call was signaled and dialed into the PBX. Earlier, in a mixed modem + card-reader deployment, `eap-sim-pcsc`'s reader/card discrimination was proven correct in production code — it found the live card but correctly refused to use it for the modem line's own, different IMSI.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:8.0.0
```

## v7.2.0

Discord alerts now cover every critical operational failure, not just
inbound SMS — plus four IMS reconnect bugs and a zombie-process leak found
while hardening the v7.1.0 supervise migration before it fully landed on
`main`.

- **Discord alerting generalized beyond SMS** (`specs/022-discord-critical-alerts`) — a new `[alerts]` config section covers five categories: SMS (existing), module/modem lifecycle failure (SIM absent/unreadable, discovery failure, AT-worker unresponsive), IMS/SIP registration loss, VoWiFi tunnel failure, and PBX missed calls. Registration-loss and tunnel-failure only alert once a condition survives a continuous 5-minute unhealthy streak (configurable), evaluated at real report-arrival time rather than at `/metrics` scrape time, and each sends a distinct recovery notice once healthy again. One shared default webhook, per-category enable/disable (SMS on by default, the four new categories off), and per-category webhook overrides. New `gsm_sip_bridge_critical_alerts_total{category,outcome}` and `gsm_sip_bridge_critical_event_active{category,module}` metrics with matching Grafana panels. Live-validated end to end against real EC20 + Airtel hardware.
- **Fixed: a failed Discord delivery could permanently suppress an incident.** Alert state now moves `Pending` → `Alerted` only on confirmed delivery, retrying on the next unhealthy report instead of the operator never being told.
- **Fixed: a line with no Prometheus scraper could miss its own alert transition entirely** — evaluation moved from the `/metrics` scrape handler into the report-ingestion path itself, so it runs on the real report cadence regardless of who scrapes.
- **Fixed: recovery from a "given up" module/modem slot could require a manual restart** — the retry-loop success path now clears stale given-up state the same way the rescan path already did; previously only one of the two recovery paths did.
- **Four IMS reconnect fixes**, found live-testing the `021-entrypoint-supervise-rust` migration after v7.1.0 was tagged: a PBX-initiated hangup whose BYE failed on a silently-dead carrier transport could leave the GSM leg connected forever (now reconnects and retries the BYE); the reconnect itself could then fail permanently by trying to rebind a port the dead socket still held open, or by rebinding the independent Gm server (now only the client-reader thread restarts), or by falling back to a plain connection that violated the already-installed IPsec policy.
- **Fixed: helper processes' `timeout` grandchildren leaked as zombies under the new Rust `supervise` PID-1 process** (~1 every 30s, from the idle-tunnel keepalive and healthcheck probe). `tini` now sits as PID 1 ahead of it, reaping orphans without racing `supervise`'s own tracked-child `wait()`.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:7.2.0
```

## v7.1.0

The container's own supervision logic moves from bash into the Rust binary itself, as a tested `gsm-sip-bridge supervise` subcommand.

- **`docker/entrypoint.sh` shrinks from ~1350 lines to a 28-line shim** (`specs/021-entrypoint-supervise-rust`) — a strangler-fig migration, done in independently-shippable phases: config/asset rendering (strongswan.conf, swanctl.conf, updown scripts, vpcd reader.conf) as pure, snapshot-tested Rust functions; container teardown as a typed, ordered `ShutdownPlan` replacing a trap over ~15 hand-tracked PID arrays; one generic per-line `LineSupervisor` state machine (over a `TunnelEngine` trait) replacing three duplicated bash supervision loops (strongswan, SWu, circuit-switched); and finally wiring all of it into the real `supervise` subcommand entrypoint.sh now just execs into.
- **Live-validated end to end on real hardware** — cold start, warm restart, forced degraded-state recovery (a killed `charon` process, a vanished tunnel interface, a broken vici connection), and clean shutdown, for both VoWiFi (strongSwan) and VoLTE (`bridge_inbound`) — not just unit-tested against mocks.
- **Fixed: a warm container restart could leave the tunnel silently, permanently broken.** If the kernel's XFRM interface for a line's tunnel vanished while strongSwan still believed the CHILD_SA was established, the old script recreated the interface before reinitiating; the port had detected the vanished interface but never actually recreated it, so the tunnel renegotiated a fresh IKE_SA every ~30 seconds forever without ever installing a working data path.
- **Fixed: recovering from a dead/broken charon could get permanently stuck after a kill.** The vici socket needs a moment to come up after charon respawns before `swanctl --load-all` can talk to it; missing that delay on the recovery path (present on the original cold-start path) let `--load-all` silently fail and every subsequent re-initiate fail with "CHILD_SA config not found" — invisible to the healthcheck, since it only checks whether the tunnel interface has an address, and a stale pre-kill address doesn't reveal it.
- **Fixed: a container shutdown could race an in-flight tunnel recovery or a line still starting up for the first time**, leaving a freshly (re)spawned charon/SWu-dialer process unsignaled and still running after the container was "done" shutting down. Every supervision loop that can spawn a long-lived process now coordinates with shutdown through a reader-writer lock, so no new process can be created once shutdown has begun, and shutdown can't proceed until every in-flight spawn has finished registering.
- **Fixed: real charon log output was never actually being read correctly** — a P-CSCF-extraction regex expected the marker at the start of a log line, but charon prefixes every line with a facility tag (`[CFG] `), so a freshly established, fully working tunnel was indistinguishable from one stuck without a P-CSCF, and got torn down and renegotiated every steady-state tick regardless of actually working.
- Fifteen real bugs total were found and fixed this way across the whole migration — none caught by the (extensive) mock-based unit test suite alone, each one found either by testing directly against the real EC20 + Airtel hardware or by an unusually thorough review cycle. Full write-up of every one, and the reasoning behind every judgment call made along the way, in `specs/021-entrypoint-supervise-rust/DECISIONS-LOG.md`.

## v7.0.0

The VoLTE release. Alongside the circuit-switched GSM bridge and the VoWiFi bridge, the system now performs **its own IMS registration and call bridging over the LTE data path** — a third inbound call path, on par with VoWiFi rather than a hand-off to the modem's own (often poor-quality) internal VoLTE audio.

- **Host-side VoLTE-to-SIP bridge** (`specs/015-volte-host-ims` through `017-volte-inbound-bridge`) — the bridge registers to the operator's IMS core over the modem's LTE *data* PDN using the same registration/IMS-AKA/Gm IPsec machinery the VoWiFi path already proved out (both now implement a shared `ImsTransport`), then answers and bridges inbound calls to the same SIP/PBX destination. Opt in with `[volte].enabled` + `[volte].bridge_inbound`; the modem's own internal VoLTE (`docs/ec20-volte-setup.md`) is unaffected when this is off, and `volte-discover`/`volte-register`/`volte-call`/`volte-status` remain available as standalone diagnostics without enabling call bridging at all.
- **Multi-modem VoLTE with per-line network isolation** (`specs/018-volte-multi-modem`, `specs/020-volte-line-netns`) — auto-discovers every SIM-ready LTE modem (bounded by `[volte].max_lines`, default 8) and runs each as its own line with its own persistent registration, sharing one PBX trunk registration — the same multi-line model VoWiFi uses. Each line's carrier-facing half now runs as its own process inside its own network namespace and veth pair (`volte-carrier-agent --line N`, supervised by `docker/entrypoint.sh`), so one line's SIP/RTP can never egress on another line's LTE interface.
- **SMS over VoLTE**, plus a store-schema fix to actually persist it — incoming SMS on a VoLTE line is read from modem storage and recorded like the other paths. Schema bumped to v4: v3's `CHECK (transport IN ('cs','vowifi'))` silently rejected every VoLTE call/SMS row; existing databases migrate automatically.
- **New `transport="volte"`** everywhere `cs`/`vowifi` already appear (`gsm_sip_bridge_active_calls`, the `calls`/`sms` tables), plus VoLTE-specific gauges: `gsm_bridge_volte_registered`, `gsm_bridge_volte_pdn_up`, `gsm_bridge_volte_registrations_total{outcome}`.
- **Fixed: double PBX trunk registration.** The circuit-switched daemon, VoWiFi's outbound leg, and VoLTE's inbound bridge could all try to register the same `[sip]` account when more than one path was enabled, and the loser churned the PBX with a REGISTER 408 loop forever (observed live). Registration is now confirmed against live PJSUA state instead of assumed on send, and exactly one path owns the trunk registration at a time.
- **Fixed: multi-card VoWiFi** — five bugs latent since `specs/013-multi-card-vowifi`, found running two concurrent lines for real for the first time: a hardcoded charon pidfile guard that blocked every line but the first from starting, a hardcoded XFRM `if_id` that bound every line's CHILD_SA to line 0's interface, an updown hook that silently fell back to line 0's namespace/interface name when its per-line environment didn't propagate, incomplete circuit-switched exclusion of a role-assigned-but-unresolved modem, and an IMEI reader that could return an `AT+CGSN` command echo instead of the modem's real IMEI. Verified against two real SIMs on two carriers, concurrent registration and calls.
- **Breaking: config restructuring** — `[audio]` split into `[audio]` (profile/vad/
  latency, shared by every call path) and `[modem_audio]` (rx_gain/eec_mode/
  tx_level/rt_audio_prio, circuit-switched USB audio only — VoWiFi/VoLTE never
  touched these). `[vowifi]`/`[volte]` top-level sections now hold only fields
  genuinely global across every line; per-line settings (mcc/mnc/modem matcher/
  imsi_override for VoWiFi, modem matcher/cid/apn/pcscf/iface/msisdn for VoLTE)
  live only in `[[vowifi.line]]`/`[[volte.line]]` now, each with a sane default
  when omitted. Pure per-line infrastructure that was always mechanically derived
  (veth names/addresses, the ePDG netns name, the strongswan XFRM interface name/
  id) is no longer configurable at all. `[volte].use_tcp`/`.sec_agree` are removed
  outright — they were parsed but never actually consumed by `volte::bridge`
  (already hard-coded to `true`). Review `config.toml.example` and
  `docs/migrating-config-reorg.md` when upgrading.
- **Documentation** — README, `docs/architecture.md`, and the docs index now cover all three call flows (CS, VoWiFi, VoLTE) end-to-end, including the VoLTE call-flow diagram and the distinction from the modem-internal VoLTE setting.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:7.0.0
```

## v6.3.0

Multi-card VoWiFi, and Grafana call/SMS metrics restored on that path.

- **VoWiFi now supports multiple SIMs concurrently** (`specs/013-multi-card-vowifi`), matching the capability the circuit-switched USB-audio path has had since feature 004. Attach several VoWiFi-capable modems and the system auto-discovers each one's AT-command interface, runs one ePDG tunnel/IMS registration per SIM (a "line"), and bridges inbound calls and SMS from all of them concurrently — no more hand-typing a single serial port in config. A new `discover` CLI subcommand scans once and writes the resolved line list; `vowifi-ims-agent` takes a `--line N` flag to run a specific one. `[vowifi].max_lines` caps how many the scanner will bring up (default 8), and `[[vowifi.line]]` entries let an operator pin or override individual lines. If VoWiFi is enabled but discovery finds no usable modem, the subsystem now degrades and logs loudly instead of crash-looping the whole container.
- **Grafana's call and SMS panels stopped updating for VoWiFi traffic when the v6.0.0 split moved calls onto two separate agent processes** (`specs/014-vowifi-metrics-restore`) — only the main daemon's registry was ever scraped, and neither agent exported metrics or wrote to the `calls`/`sms` tables, so VoWiFi activity was invisible to both Grafana and sqlite-web call history even though the bridge itself worked. Both agents now forward call/SMS/registration events over the existing control socket to the daemon's single Prometheus registry and SQLite store, tagged per-line via the same card identifier `discover` assigns. Existing circuit-switched metrics are unchanged in value, gaining only a `transport="cs"|"vowifi"` label. New: per-line IMS registration and ePDG tunnel-state gauges, bridge-failure-reason counters (ring timeout, PBX decline, caller cancel, agent unreachable), and an `agent_up`/`agent_last_report_seconds` liveness pair so a crashed or silent agent is visible before its next supervised restart, without ever double-counting across a restart.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:6.3.0
```

## v6.2.0

VoWiFi on a VoLTE-capable modem, and two failures that made it look like the SIM or the modem was at fault.

- **The modem's own IMS/VoLTE stack is now disabled while VoWiFi is enabled.** Our `REGISTER` carries `+sip.instance="<urn:gsma:imei:$IMEI>"` — the modem's own IMEI — so a VoLTE-registered modem claims the same IMPU with the same instance-id. Per RFC 5626 the network does not see two devices: it treats whichever registration arrives second as a re-registration of the first and deactivates the older binding. Against Airtel the tunnel came up, EAP-AKA authenticated and `REGISTER` returned `200 OK` — then ~0.7s later a reg-event `NOTIFY` arrived carrying `state="terminated" event="deactivated" reason=noresource` for our own contact, the modem's VoLTE registration won, and no terminating call could ever reach the bridge. The entrypoint now reconciles `AT+QCFG="ims"` against `[vowifi].enabled` on boot (2 = forcibly disabled for VoWiFi, 1 = forcibly enabled otherwise, so VoLTE keeps working when the bridge is off), rebooting the module only when it is in the wrong mode. **Note:** the modem persists this setting across power cycles, and correcting it costs one ~30s module reboot on the boot that fixes it. With VoLTE off, circuit-switched calls fall back to 2G/3G via CSFB.
- **vpcd's port moved off the kernel's ephemeral range** (35963 → 15963, `[vowifi].vpcd_port`). vsmartcard's upstream default sits inside `net.ipv4.ip_local_port_range` (32768-60999), and under `network_mode: host` the container shares that namespace — so an unrelated outbound connection can already hold the port when pcscd starts. The driver's `bind()` then fails with `EADDRINUSE`, the virtual reader is never registered, and VoWiFi dies with two symptoms that name neither the port nor each other: charon reports `no smart card reader` and `vowifi-usim-bridge` spins forever on `Connection refused`. Found in the field with a redis client parked on 35964. The port is now rendered into `/etc/reader.conf.d/vpcd` from config, so the driver's listener and the bridge's dial target always agree.
- **The entrypoint fails loudly when the vpcd reader does not come up**, and pcscd's log is surfaced in `docker logs` as `[pcscd]`, instead of leaving an unexplained reconnect loop.
- **Docs:** `network_mode: host` is *not* what grants USB/ALSA access (that is `privileged` + the `/dev` mount) — a false rationale that hid the port collision above. New `operations.md` entries for the two failures above, and for the host-firewall rule VoWiFi needs when running with host networking (a default-deny ufw drops Agent A's control channel and RTP across the veth, so calls arrive and then fail).

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:6.2.0
```

## v6.1.0

Vodafone India VoWiFi interop, plus automatic MCC/MNC.

- **VoWiFi now works on Vodafone India** — two independent fixes were needed to get from "tunnel won't establish" to a stable `200 OK` registration:
  - The strongSwan `ims` connection now pins its IKE and CHILD_SA proposals to the classic 3GPP baseline (matching the known-good SWu dialer). charon's default proposal set made the `IKE_SA_INIT` request 852 bytes, which Vodafone's ePDG rejected outright with `INVALID_SYNTAX` before any SIM interaction happened.
  - The `Security-Client` header now offers `ealg=aes-cbc` (encrypted Gm IPsec) alongside the existing `ealg=null`. Vodafone's P-CSCF blanket-refuses integrity-only offers with an instant `403 Forbidden` and no challenge — a response so uninformative it initially looked like a network-side subscriber block. `gm_ipsec.rs` already implemented AES-CBC end-to-end; it had just never been exercised against a network that requires it.
  - See `docs/vowifi-epdg-research-notes.md` for the full bisection story.
- **Automatic MCC/MNC** — `vowifi.mcc`/`vowifi.mnc` are now optional. Left unset, they're derived from the SIM at startup: MCC from the IMSI (`AT+CIMI`), and the MNC's 2-vs-3-digit length from the SIM's EF_AD file (`AT+CRSM`), falling back to the registered PLMN (`AT+COPS`) when EF_AD is unreadable. Explicit config values still take precedence.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:6.1.0
```

## v6.0.0

The VoWiFi release. Alongside the existing circuit-switched GSM bridge, the system now answers calls the carrier delivers over Wi-Fi Calling (VoWiFi/IMS) and bridges them to the same SIP/PBX destination — the carrier decides which path delivers a given call. Built on the foundation work of the [Osmocom foss-ims-client project](https://osmocom.org/projects/foss-ims-client/wiki/VoWiFi_with_Asterisk).

- **Inbound VoWiFi-to-SIP bridge** (`specs/011-vowifi-sip-bridge`) — an IKEv2/IPsec ePDG tunnel to the carrier, IMS-AKA registration with real Gm IPsec (kernel XFRM), and two supervised agent processes (one inside the tunnel's `ims` network namespace, one PBX-facing) joined by a veth pair. Enabled via the new `[vowifi]` section in `config.toml`; disabled by default. Live-validated end-to-end against Airtel India. See `docs/vowifi-bridge.md`.
- **Wideband audio end-to-end** — a carrier's AMR-WB (16 kHz) call stays wideband all the way to the PBX (AMR-WB → L16/16000 over the veth link → G.722), instead of narrowing to 8 kHz. Narrowband carriers (PCMU/AMR-NB) bridge exactly as before.
- **strongSwan ePDG engine, now the default** (`specs/012-strongswan-epdg`) — proper IKE rekeying, re-authentication, and dead-peer detection; the network namespace and veth link survive reconnects. Includes a vpcd/pcscd USIM bridge (`vowifi-usim-bridge`) that runs EAP-AKA against the SIM inside the modem via `AT+CSIM`, with no physical smart-card reader. The original SWu dialer remains available as `tunnel_engine = "swu"`.
- **SMS over VoWiFi** — SMS delivered via IMS is captured and forwarded to Discord like modem SMS.
- **Breaking: config consolidation** — all non-secret settings moved from `.env`/environment variables into `config.toml` (`MCC`/`MNC`/`APN`/`TUNNEL_ENGINE`/veth names/keepalive → `[vowifi]`; log level → `[logging].level`). `.env` now holds secrets only. Review `config.toml.example` when upgrading.
- **Breaking: Alpine/musl image** — the Docker image was rebuilt on Alpine, dropping from 629 MB to ~116 MB, and the CS-GSM and VoWiFi/ePDG images were unified into one (`docker compose up --build` from `docker/` runs both paths).
- **EC200 support** — USB discovery now recognizes the Quectel EC200 series alongside the EC20.
- **Documentation overhaul** — restructured README, a docs index (`docs/README.md`), and new architecture, hardware-setup, observability, and development guides.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:6.0.0
```

## v5.6.4

- **Fix: timezone support in Alpine container** — Alpine's musl libc requires the `tzdata` package to read timezone information from `/usr/share/zoneinfo`. Without it, the `TZ` environment variable has no effect and the container reports all times in UTC, making logs hard to correlate with local events. Added `tzdata` to the runtime stage so `TZ=Asia/Kolkata` (or any other timezone in `.env`) now correctly converts timestamps.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:5.6.4
```

## v5.6.3

- **Fix: module permanently stuck after scheduled restart** — When the modem's `AT+CFUN=1,1` reboot caused a two-phase USB re-enumeration, the `NetworkLost` event would transition the slot to `Recovering` without setting `next_retry_at`. The retry loop requires a non-None `next_retry_at` to fire, so the slot was permanently invisible to recovery — staying stuck in `Recovering` with no worker and no scheduled retry. All subsequent hourly scheduled restart cycles skipped the slot (non-Ready), requiring a manual container restart to recover. Fix: `NetworkLost` now resets `retry_count = 0` and sets `next_retry_at` with the configured initial backoff, matching the behavior of all other `Recovering` transitions.

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:5.6.3
```

## v5.6.2

Makes the `rt_audio_prio` real-time scheduling from v5.6.1 actually take effect (it was a no-op on the musl release binary).

- **Fix: RT scheduling was a no-op on musl** -- musl's `sched_setscheduler()` libc wrapper is a stub that always returns `ENOSYS`, so the promotion silently failed (`errno=38`). Now invokes the `sched_setscheduler` syscall directly, which works on both glibc and musl.
- **Fix: targeted the wrong threads** -- promotion looked for a thread named `media`, but the threads that actually drive ALSA I/O are `alsasound_captu` (capture / GSM→SIP) and `alsasound_playb` (playback). Now prefix-matches `alsasound`, `media`, and `clock`, so the capture thread that matters for overruns is promoted. Log wording also distinguishes "no thread matched" from "matched but promotion failed".

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:5.6.2
```

## v5.6.1

Same scope as the v5.6.0 tag, which failed to publish (musl build error in the new
real-time scheduling code); v5.6.1 is the first image-producing release of this work.

Audio-quality release targeting the noisy/choppy GSM-leg audio traced to ALSA capture-layer corruption (XRUNs, frozen/repeated frames) on the EC20 USB-audio path — not network noise, so gain/echo tuning could not fix it.

- **Larger, configurable ALSA sound-device buffers** -- New `[audio] snd_rec_latency_ms` and `snd_play_latency_ms` keys (range 20–2000, default 150 ms vs PJSUA's 100/140) size the capture/playback ring buffers, absorbing scheduling jitter that caused XRUNs. Raise these if the logs report `alsa_capture_overrun` / `alsa_playback_underrun`.
- **Real-time audio thread scheduling** -- New `[audio] rt_audio_prio` key (0 = off, 1–99 = `SCHED_FIFO` priority) promotes PJMEDIA's `media` sound-device thread to real-time once a call's audio device opens, so the ALSA buffer is serviced ahead of best-effort work. Requires `CAP_SYS_NICE` (privileged container); best-effort and logged, never fails the call.
- **XRUN visibility** -- PJMEDIA overrun/underrun log lines are now detected, counted, and surfaced as structured `WARN` events (`kind`, `direction`, running `total`) for log-based alerting.
- **Native sample-rate verification** -- On call setup the EC20 capture device is probed and a `WARN` is logged if it cannot run natively at PJMEDIA's 8 kHz clock (silent resampling injects high-frequency artefacts on the GSM leg).

```
docker pull ghcr.io/selvakn/gsm-sip-bridge:5.6.1
```

## v5.5.3

- **Fix: AT+QRXGAIN range corrected to 0–65535** -- Per the Quectel EC20 AT manual, `<rxgain>` is a 16-bit downlink digital gain value (0–65535), not 0–100. The config key `rx_gain` now accepts the full range as a `u32`. Typical tuning value: `rx_gain = 35000`.

## v5.5.2

- **Fix: SIP→GSM audio muted by AT+QRXGAIN** -- v5.5.1 incorrectly sent `AT+QRXGAIN=50` unconditionally during module init. `AT+QRXGAIN` controls the earpiece/playback gain (SIP→GSM direction), not the receive-from-network direction. Setting it to 50 overrode the modem's firmware default (~80–100), near-muting what the GSM caller hears from SIP. The command is now only sent when `rx_gain` is explicitly set in `config.toml`; the modem firmware default is left untouched otherwise.

## v5.5.1

- **GSM Receive Gain Control** -- New `[audio] rx_gain` key (integer 0–100, default 50) sends `AT+QRXGAIN=<val>` to the EC20 modem during module init. Controls the hardware gain on audio arriving from the GSM network before it reaches the ALSA interface — i.e. how loud the remote GSM caller sounds on the SIP side. Lower this if the GSM audio sounds too loud or distorted.
- **SIP Conference Bridge Gain** -- New `[audio] tx_level` key (float 0.0–2.0, default 1.0) applies a software gain on the GSM→SIP path via `pjsua_conf_adjust_tx_level` on every call start. 1.0 = unity, 0.7 ≈ −3 dB, 0.5 ≈ −6 dB. Use `rx_gain` first (hardware attenuation); `tx_level` is a post-ALSA digital trim.

## v5.5.0

- **Scheduled Card Auto-Restart** -- Cards are now automatically restarted via `AT+CFUN=1,1` on a configurable cron schedule (default: `0 1 * * *`, 1 AM nightly). Restarts happen one card at a time in slot order. A random jitter is applied to the start time and to the gap between cards to avoid synchronised reboots. Cards with active calls are deferred and retried once after all other cards have been processed. Manual restarts during a scheduled cycle are serialised to prevent double-restarts. Adds `gsm_scheduled_restart_total{slot, outcome}` Prometheus counter for observability.

  Configure via `config.toml`:
  ```toml
  [scheduled_restart]
  enabled           = true
  cron              = "0 1 * * *"
  start_jitter_secs = 300
  gap_secs          = 30
  gap_jitter_secs   = 15
  ```

## v5.3.1

- **Fix SIGABRT on Call Start** -- Audio monitor thread called `pjsua_conf_get_signal_level` without registering with pjlib, triggering the `pj_thread_this` assertion and crashing with exit code 139. Fixed by calling `ensure_pjsip_thread()` at the start of the spawned thread.

## v5.3.0

- **Card Restart Reboots Modem** -- `card restart` now issues `AT+CFUN=1,1` to perform a hardware modem reboot before re-initializing. Re-initialization is delayed 10 seconds to allow the EC20 to fully boot. Previously only the software state was reset without touching the modem hardware.
- **Audio Level Logging at Call End** -- At the end of every bridged call, logs per-direction signal levels sampled once per second via `pjsua_conf_get_signal_level`. Fields `gsm_to_sip_avg`, `sip_to_gsm_avg`, `gsm_to_sip_total`, and `sip_to_gsm_total` (scale 0=silence, 255=max) appear in the call-end log line to help diagnose no-audio issues.

## v5.2.0

- **Fix Repeated Discovery Log** -- `discovered EC20 module` was logged at INFO every 5 seconds for already-managed modules due to the hotplug rescan. Downgraded to DEBUG; startup visibility is provided by `module initialized` and new hotplug cards by `new module detected`.
- **Hotplug Rescan Interval** -- Increased USB rescan interval from 5 seconds to 60 seconds. Hot-plugging cards is rare and the frequent scan was unnecessary.
- **`--config` Optional for Card Commands** -- `gsm-sip-bridge card <subcommand>` no longer requires `--config`. clap 4.6 did not accept an empty-string default for `PathBuf`, causing a spurious error. The argument is now `Option<PathBuf>`; card commands fall back to the default socket path (`/tmp/gsm-sip-bridge.sock`) when omitted.

## v5.1.0

- **Auto-Recovery** -- Cards automatically reload on USB disconnect or network loss with exponential backoff and per-slot give-up tracking (IMEI-keyed persistence).
- **Startup Diagnostics** -- Phone number and network type logged per card at startup.
- **Unix Socket Control API** -- On-demand daemon management via Unix socket.
- **CLI Card Subcommands** -- `card restart`, `card set-mode`, `card get-mode`, `card list` for runtime card management.
- **SQLite Schema v2** -- `card_slots` and `card_mode_prefs` tables with automatic v1→v2 migration.
- **Network Mode Preferences** -- 2G/4G preferences persisted and re-applied on card initialization.

## v5.0.4

- **gsm-echo ALSA Audio Loopback** -- Added real ALSA capture/playback to `gsm-echo`. Previously, `AT+QPCMV=1,2` routed audio to USB but nothing read or wrote the ALSA device, resulting in silence. Now spawns a dedicated loopback thread (8kHz, S16_LE, mono) on call answer and stops it on hangup, with overrun/underrun recovery.
- **VoLTE Detection** -- `gsm-echo` now queries `AT+QNWINFO` on each incoming call and logs `volte=true/false` based on whether the active RAT is LTE.
- **Docker Build DNS Fix** -- Added `network: host` to docker-compose build config to resolve BuildKit DNS failures reaching package mirrors.
- **EC20 VoLTE Setup Guide** -- Added `docs/ec20-volte-setup.md` documenting the procedure to enable VoLTE on the EC20 module (deactivate MBN profile, force IMS, LTE-only mode).

## v5.0.3

- **Fix Missing USB Audio Routing** -- Added `AT+QPCMV=1,2` to module initialization, routing voice audio through the USB Audio Class interface. Without this command, audio went to the EC20's analog PCM pins instead of the USB ALSA device, resulting in silence on both GSM echo and SIP-bridged calls.
- **Wire gsm-echo Debug Binary** -- Replaced the placeholder stub with a working implementation that auto-discovers an EC20 module (or accepts `--serial`/`--audio` overrides), configures AT commands, and monitors for incoming calls with auto-answer and call lifecycle logging.
- **Wire sip-echo Debug Binary** -- Replaced the placeholder stub with a working implementation that loads config, registers with the SIP PBX, and waits for incoming calls with graceful shutdown via SIGINT/SIGTERM.

## v5.0.2

- **Docker Image Size Reduction** -- Migrated to Alpine-based runtime with static PJSIP linking. Image reduced from 129MB to 25MB (81% smaller). Uses a 4-stage build: PJSIP static on Alpine, bindgen on Debian, Rust build on Alpine, minimal Alpine runtime.
- **Static PJSIP Linking** -- All PJSIP libraries statically compiled into the binary; no `.so` files needed at runtime. Added `PJSUA_SYS_BINDINGS` and `PJSUA_SYS_STATIC` env vars to `pjsua-sys` build script for pre-generated bindings and static link control.
- **Call Stability Fix** -- Fixed stale `SIP_PEER_DISCONNECTED` flag causing subsequent calls to immediately hang up. The flag from a previous call's BYE was not consumed when the module was in Idle state.
- **Audio Quality Tuning** -- Disabled echo cancellation (`ec_tail_len=0`), set max quality, explicit 20ms ptime, and auto jitter buffer for improved audio on musl runtime.
- **Removed `alsa` Crate** -- Dropped unused direct ALSA dependency from `gsm-sip-bridge`.
- **Release Binary Optimization** -- Added `strip=true` and `lto="thin"` to workspace release profile.
- **Healthcheck** -- Switched from `curl` to `wget` in both Dockerfile and docker-compose.

## v5.0.1

- **Ringback Tone Fix** -- The tonegen was playing the 400 Hz ringback only once instead of looping. Now uses `PJMEDIA_TONEGEN_LOOP` so the GSM caller hears continuous ringing until the SIP extension answers.
- **Uptime Metric Fix** -- `gsm_sip_bridge_uptime_seconds` was defined but never set. Now computed on each Prometheus scrape.
- **Call Duration Histogram Fix** -- `gsm_sip_bridge_call_duration_seconds` was never observed. Now recorded at end of each call.
- **SIP Call Rate Metric Fix** -- `gsm_sip_bridge_sip_calls_total` was never incremented. Now tracks initiated/error outcomes.
- **Audio Errors Metric Fix** -- `gsm_sip_bridge_audio_errors_total` was never incremented. Now tracks sound device failures.
- **README Refresh** -- Full rewrite with Mermaid diagrams, TOML config examples, and architecture documentation.
- **Grafana Dashboard Screenshot** -- Added fresh capture from the running instance.

## v5.0.0

- **Complete Rust Rewrite** -- Replaced the C++17 implementation with a Rust workspace for memory safety, eliminating all manual memory management.
- **Three-Crate Architecture** -- `pjsua-sys` (bindgen FFI), `pjsua-safe` (safe wrappers with `// SAFETY:` comments), `gsm-sip-bridge` (zero `unsafe` binary).
- **Async Runtime** -- Tokio-based event loop with `crossbeam_channel` for the DB writer thread.
- **TOML Configuration** -- Replaced INI format with TOML; secrets support `env:VAR_NAME` syntax.
- **DID Passthrough via Headers** -- Outbound SIP INVITE carries `P-Asserted-Identity` and `X-GSM-Caller-ID` headers; leading `+` stripped from request URI.
- **PJSIP Conference Bridge Audio** -- Bidirectional audio via `pjsua_conf_connect` in `on_call_media_state` callback; ALSA device matched by card name from `/proc/asound/`.
- **SMS Text Mode** -- Switched from PDU to text mode (`AT+CMGF=1`) for simpler parsing and more reliable extraction.
- **SQLite Store Thread** -- Dedicated writer thread with `StoreCommand` enum; WAL mode for concurrent access.
- **Discord SMS Forwarding** -- Async webhook posting with DB status tracking (`pending`/`sent`/`failed`).
- **Multi-Arch Docker Image** -- Published to GHCR for linux/amd64 and linux/arm64.
- **CI Pipeline** -- GitHub Actions with clippy, rustfmt, cargo-deny, and full test suite.
- **Prometheus Metrics** -- All v4.x metrics carried forward with `gsm_sip_bridge_` prefix, plus new `store_writes_total`, `store_queue_depth`, and `build_info`.
- **Thread Registration** -- All PJSIP API calls preceded by `pj_thread_register()` to prevent assertion crashes from async threads.
- **Graceful Shutdown** -- SIGTERM/SIGINT handling with proper PJSIP cleanup and DB flush.

## v4.1.1

- **SIP Registration Retry** -- PJSIP now automatically retries registration after 5 minutes when the server rejects with a permanent failure (e.g. 403 Forbidden), preventing the bridge from silently going offline.
- **Database Rename** -- SMS and call database renamed from `sms.db` to `data.db` to reflect its broader scope; update `db_path` in `config.ini` if overridden.
- **sqlite-web Browser** -- Docker Compose stack now includes an optional read-only web UI (`sqlite-web`) for browsing call and SMS records at `http://localhost:8088`.

## v4.1.0

- **Call Logging** -- Every incoming GSM call is recorded in a local SQLite database with caller ID, module ID, timestamp, duration, SIP destination, and outcome (answered/missed/failed).
- **SMS Persistence** -- All received SMS messages are stored in SQLite with sender, body, timestamp, module, and Discord forwarding status, surviving restarts and Discord outages.
- **sqlite-web UI** -- Docker Compose stack now includes a read-only web interface for browsing call and SMS records at `http://localhost:8088`.

## v4.0.0

- **SMS-to-Discord Forwarding** -- Captures incoming SMS from all modules, persists to a local SQLite database, and posts rich embed notifications to a configurable Discord webhook.
- **SMS Monitoring** -- Independent SMS polling on all modules via AT commands (`AT+CMGL`), with automatic SIM cleanup after read.
- **Configurable via `[sms]` section** -- Enable/disable SMS, set Discord webhook URL, and configure database path in `config.ini`.

## v3.0.1

- **Build Performance** -- PJSIP Docker build layer is now cached across branches and tags, significantly reducing CI build times.
- **CMake FetchContent** -- Replaced vendored mINI header with CMake FetchContent for cleaner dependency management.
- **License** -- Added GNU GPL v3 license.

## v3.0.0

- **Prometheus Metrics** -- Exposes call counts, SIP registration state, module health, audio errors, and call duration histograms on a `/metrics` endpoint (default port 9091).
- **Grafana Dashboard** -- Ships a pre-provisioned dashboard with panels for system overview, call rates, active calls, duration percentiles, module health, and error rates.
- **Docker Compose Monitoring Stack** -- One-command deployment of the bridge with Prometheus and Grafana in host network mode.

## v2.0.0

- **Multi-Card Support** -- Detects all connected EC20 modules at startup, assigns stable hardware IDs derived from USB serial numbers, and handles concurrent calls across modules independently.
- **Automatic Module Recovery** -- Failed modules (SIM issues, serial errors) are retried every 30 seconds and rejoin the active pool when functional.
- **Single-Card Override** -- Explicit `--serial` and `--audio` flags bypass auto-detection for single-module setups.

## v1.1.0

- **DID Passthrough** -- `sip_destination` is now optional. When empty, the GSM caller's number is used as the SIP DID, letting the PBX inbound route decide the destination extension.
- **SIP Media Renegotiation Fix** -- Audio bridge now reconnects correctly after SIP re-INVITE (media hold/resume scenarios).
- **SIP TCP Transport Fix** -- Fixed connection type when using TCP transport.

## v1.0.0

- **GSM-to-SIP Call Bridging** -- Auto-answers incoming GSM calls on a Quectel EC20 module and bridges audio bidirectionally to a SIP extension via a PBX.
- **SIP Audio Echo** -- Standalone SIP echo server for testing (echoes audio back to caller).
- **GSM Audio Echo** -- Standalone GSM echo tool for hardware validation (echoes modem audio back to caller).
- **Caller ID Forwarding** -- GSM caller's number is forwarded to SIP via P-Asserted-Identity header for DID routing.
- **Lock-Free Audio Pipeline** -- SPSC ring buffers connect ALSA capture/playback to the PJSIP conference bridge with minimal latency.
- **USB Auto-Discovery** -- Detects EC20 modules by scanning the USB bus for vendor/product ID `2c7c:0125`.
- **Docker + CI** -- Multi-platform Docker image (amd64/arm64) with GitHub Actions CI pipeline.
