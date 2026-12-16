# Observability

Prometheus metrics, the Grafana dashboard, and what gets persisted to the
call/SMS database.

## Metrics endpoint

Prometheus-compatible metrics are served at `http://<host>:9091/metrics`
(port configurable via `[metrics].port`).

| Metric | Type | Description |
|---|---|---|
| `gsm_sip_bridge_calls_total` | Counter | Inbound calls by module, status, and **transport** (`cs` or `vowifi`) |
| `gsm_sip_bridge_sip_calls_total` | Counter | Outbound SIP calls by module, status, and **transport** |
| `gsm_sip_bridge_call_duration_seconds` | Histogram | Call duration distribution by module and **transport** (1s to 30min buckets) |
| `gsm_sip_bridge_active_calls` | Gauge | Currently active bridged calls per module and **transport** |
| `gsm_sip_bridge_cs_hangup_cleanup_total` | Counter | How a circuit-switched line confirmed a local hang-up, by module and `outcome`: `confirmed_clcc`, `confirmed_no_carrier`, `stuck_alerted` (call still listed after 10 s), `radio_restart` (still listed at 60 s, radio cycled), `module_reset` (still listed, or unconfirmable, after the radio cycle, so `AT+CFUN=1,1` was sent) or `reset_refused` (the modem answered `ERROR` to the reset; the line stays busy and the restart is retried after another 60 s) |
| `gsm_sip_bridge_sip_registrations_total` | Counter | SIP registration attempts by status (circuit-switched daemon's own PBX registration) |
| `gsm_sip_bridge_sip_registered` | Gauge | SIP registration state (1=registered, 0=unregistered) |
| `gsm_sip_bridge_module_init_total` | Counter | Module initialization attempts by status |
| `gsm_sip_bridge_module_retries_total` | Counter | Module retry attempts |
| `gsm_sip_bridge_modules_active` | Gauge | Number of active modules |
| `gsm_sip_bridge_modules_failed` | Gauge | Number of failed modules pending retry |
| `gsm_sip_bridge_audio_errors_total` | Counter | Audio errors by module and type |
| `gsm_sip_bridge_sms_received_total` | Counter | SMS messages received per module and **transport** |
| `gsm_sip_bridge_sms_forwarded_total` | Counter | Discord forwarding outcomes per module, outcome, **transport** and **direction** (`inbound`: a received text; `outbound`: the outcome of an SMS sent from the web UI). Posts the supervisor makes for a send outcome nobody else did are counted too; they reach the daemon from the reporter `sms-delivery-sweep`, which also appears in `gsm_sip_bridge_agent_up` as `agent="supervisor"` and is not a line |
| `gsm_sip_bridge_sms_db_writes_total` | Counter | SMS database write outcomes |
| `gsm_sip_bridge_sms_undelivered` | Gauge | SMS Discord notifications not yet delivered, by `state` (`pending`, `failed`) and `direction` (`inbound`, `outbound`, as above); read from the store on each scrape. A sent SMS counts only once its outcome is known |
| `gsm_sip_bridge_sms_abandoned` | Gauge | Notifications, of received texts and sent SMS outcomes together, given up on after `[sms].retry_max_age_sec` |
| `gsm_sip_bridge_sms_oldest_undelivered_age_seconds` | Gauge | Age of the oldest undelivered notification of either kind; `0` when none. Suggested alert: `> 7200` |
| `gsm_sip_bridge_store_writes_total` | Counter | All store writes by table and outcome |
| `gsm_sip_bridge_store_queue_depth` | Gauge | Pending items for DB writer thread |
| `gsm_sip_bridge_uptime_seconds` | Gauge | Process uptime in seconds |
| `gsm_sip_bridge_build_info` | Gauge | Build metadata (version, git SHA) |
| `gsm_sip_bridge_vowifi_registered` | Gauge | 1 if the VoWiFi IMS registration is currently held |
| `gsm_sip_bridge_vowifi_registrations_total` | Counter | VoWiFi IMS registration attempts by outcome |
| `gsm_sip_bridge_vowifi_tunnel_up` | Gauge | 1 if Agent A has a P-CSCF assignment and a live transport to it — a liveness proxy, not raw IKE/ESP SA state |
| `gsm_sip_bridge_vowifi_child_sa_up` | Gauge | 1 if the supervisor's last check found a usable IPsec CHILD_SA for this VoWiFi line (`INSTALLED`, `REKEYING`, `REKEYED` or `UPDATING`), 0 otherwise. Unlike `vowifi_tunnel_up`, which is reported by the IMS agent and tracks registration liveness, this is the SA state as the supervisor sees it: it reads 0 from the start of supervision (while the tunnel is still establishing), and is zeroed when the supervisor's reports go stale (3× `[metrics].agent_report_interval_seconds`, 45s at the default 15s). Absent for swu-engine and VoLTE lines. Its reports also add an `agent_up{agent="supervisor"}` series per strongSwan line |
| `gsm_sip_bridge_vowifi_gm_connection_up` | Gauge | 1 if this line's Gm signaling connection is up, 0 while reconnecting or failed. Set to 1 as soon as an agent starts serving a registration, and when a registration refresh is answered during a reconnect. Also reads 0 while the agent is stale. Shared across VoWiFi and VoLTE lines, keyed by `module` (the `vowifi_` prefix is retained for VoLTE, matching `vowifi_tunnel_up`) |
| `gsm_sip_bridge_signal_rssi_dbm` | Gauge | Modem RSSI in dBm from `AT+CSQ`, by `module` and `transport`. The series is absent, not 0, while the reading is unknown. Polled every `[metrics].signal_poll_interval_seconds` and never during a call |
| `gsm_sip_bridge_signal_rsrp_dbm`, `_rsrq_db`, `_sinr_db` | Gauge | LTE serving-cell quality from `AT+QENG="servingcell"`, by `module` and `transport`. Absent off LTE |
| `gsm_sip_bridge_signal_last_read_seconds` | Gauge | Age of the last signal reading for this module, refreshed on scrape |
| `gsm_sip_bridge_events_recorded_total` | Counter | Rows added to the web UI's event timeline, by `kind_group` (`alert_raised`, `alert_resolved`, `tunnel_recovered`, `dead_peer_loss`, `uplink_hold_started`, `uplink_hold_ended`, `module_initialized`, `module_init_failed`, `scheduled_restart`, `sim_drop_recovery`) |
| `gsm_sip_bridge_webui_logins_total` | Counter | Web UI login attempts by `outcome` (`success`, `invalid`, `locked_out`). Present only when `[webui]` is enabled |
| `gsm_sip_bridge_vowifi_bridge_failures_total` | Counter | Inbound VoWiFi calls that failed to bridge, by reason |
| `gsm_sip_bridge_vowifi_tunnel_recoveries_total` | Counter | Steady-state recoveries the supervisor performed on a strongSwan VoWiFi line, by **module** and **reason** (`process_died`, `vici_broken`, `tun_vanished`, `tun_unavailable`, `child_sa_missing`, `ike_sa_lost`, `child_sa_stuck`, `child_sa_rekey_stuck`, `pcscf_unreachable`, `default_route_missing`, `pcscf_pool_exhausted`). A series appears on a line's first recovery for that reason. Reported as one event per recovery, so it survives a supervisor restart. A rising `default_route_missing` count is a route that keeps vanishing: each repair restarts the IMS agent, but none counts toward the `tunnel_failure` flapping rule. Absent for swu-engine and VoLTE lines |
| `gsm_sip_bridge_vowifi_dead_peer_losses_total` | Counter | IKE_SA losses to an unresponsive ePDG on a strongSwan VoWiFi line (`ike_sa_lost` with a dead-peer cause), by **module** and **verdict**: `false` when inbound ESP arrived while charon was still retransmitting its unanswered request (the path worked again before charon gave up: either the ePDG ignored one IKE request, or a short local outage ended after charon's last retransmit), `real` when nothing arrived after the request could have gone out, `unknown` when the supervisor could not tell. Each loss also counts in `vowifi_tunnel_recoveries_total{reason="ike_sa_lost"}`. One event per loss, so it survives a supervisor restart. Absent for swu-engine and VoLTE lines |
| `gsm_sip_bridge_agent_up` | Gauge | 1 if the named VoWiFi agent (`ims` or `sip`) has reported within the last 3 report intervals |
| `gsm_sip_bridge_agent_last_report_seconds` | Gauge | Age of the named agent's most recent report |
| `gsm_sip_bridge_observability_events_dropped_total` | Counter | Reports an agent's bounded buffer discarded on overflow |
| `gsm_sip_bridge_critical_alerts_total` | Counter | Discord critical-alert dispatch outcomes by **category** (`sms`, `module_lifecycle`, `registration_loss`, `tunnel_failure`, `missed_call`, `line_discovery_failed`, `gm_connection_lost`, `pcscf_pool_exhausted`) and **outcome** (`sent`, `suppressed`, `skipped`, `failed`) — see `[alerts]` in [configuration.md](configuration.md) |
| `gsm_sip_bridge_critical_event_active` | Gauge | 1 while a `module_lifecycle`/`registration_loss`/`tunnel_failure`/`line_discovery_failed`/`gm_connection_lost`/`pcscf_pool_exhausted` category is in an active (unresolved) incident for a given module/line, 0 once it has cleared, by **category** and **module**. Follows the condition, whether or not a Discord notice was sent. A module that has had no incident since the process started has no series. A VoWiFi line's SIM-drop recovery (`sim_drop_recovery`) uses `module_lifecycle` with module `<line>:sim-drop`, apart from the line's own `module_lifecycle` series; see [operations](operations.md#vowifi-modem-lost-its-sim) |
| `gsm_sip_bridge_sip_server_bindings` | Gauge | IP phones currently registered to the embedded registrar (`[sip_server]` mode) |
| `gsm_sip_bridge_sip_server_ring_aor_registered` | Gauge | 1 when `[sip_server].ring_aor` specifically has a live registration — the gauge that answers "will a call ring?" |
| `gsm_sip_bridge_sip_server_registrations_total` | Counter | Registration attempts by **outcome** (`accepted`, `challenged`, `rejected_auth`, `rejected_unknown_user`, `rejected_stale`, `rejected_interval`, `deregistered`) |
| `gsm_sip_bridge_sip_server_requests_total` | Counter | Every request the registrar answered, by **method** and response **status** |
| `gsm_sip_bridge_sip_server_ring_target_missing_total` | Counter | Inbound calls dropped because no phone was registered to ring |
| `gsm_sip_bridge_outbound_attempts_total` | Counter | Outbound call attempts (`[outbound]` mode) by **outcome** (`placed`, `refused_no_idle_line`, `refused_all_lines_busy` (answered `503` to a PBX, `486` to a phone registered in SIP server mode), `refused_invalid_destination`, `refused_network_failure`, `unanswered`, `caller_abandoned`) |

The `tunnel_failure` alert fires when **either** the IMS agent's tunnel signal or the CHILD_SA signal (`vowifi_child_sa_up`) has been unhealthy continuously for `unhealthy_sec`, once per outage, and recovers when both are healthy again.

**Lost default route** (strongswan engine, specs/096): on every healthy 30 s tick, before probing the P-CSCF, the supervisor checks that the line's namespace still has a default route through its tunnel in the current P-CSCF's address family. If it is gone, it reinstates it without renegotiating (`netns imsN has no IPv6 default route via tun23-N … reinstating it`, then `recovered from DefaultRouteMissing`) and restarts the line's IMS agent, which drops a call in progress. Each repair adds one to `vowifi_tunnel_recoveries_total{reason="default_route_missing"}`.

**Every P-CSCF given up on** (both engines, specs/097): right after the route check, and before the probe, the supervisor reads the IMS agent's P-CSCF state (`/tmp/pcscf-N.state`). If the agent has marked every P-CSCF in the line's pool unavailable since the tunnel was last negotiated — three unanswered Gm keepalives or a REGISTER that timed out, not a `503` `Retry-After` — the supervisor rebuilds the tunnel to get a new P-CSCF. It logs `the IMS agent marked every P-CSCF unavailable since the negotiation at …: <addr> (<cause>, marked …, until …)`, then `recovered from PcscfPoolExhausted`. This is what recovers a carrier with a single P-CSCF, where the agent has no sibling to fail over to. The agent's verdict wins over a passing probe. While a call is in progress the rebuild waits, however long the call lasts (`deferring the tunnel rebuild while a call is active`). A carrier that keeps handing out the same dead P-CSCF is rebuilt again on each new mark, with no backoff, and the `pcscf_pool_exhausted` alert fires once that has gone on for `unhealthy_sec` (see [configuration.md](configuration.md)). The counter and the alert are strongSwan only; the swu loop rebuilds without reporting.

**Dead-peer losses** (strongswan engine, specs/098): when charon gives up on an ePDG that stopped answering IKE (`giving up after 5 retransmits`, ~165s after the first unanswered request), the supervisor sees the IKE_SA gone on its next tick and re-initiates (`recovered from IkeSaLost (cause: dead-peer timeout)`). It then logs a verdict from the inbound ESP its previous healthy tick saw: `dead peer verdict: false (inbound ESP 42s before the loss, 1834 packets, snapshot 12s old; charon retransmits for 165s)`. `false` means traffic from the ePDG arrived again before charon gave up (the ePDG ignored the IKE exchange, or a short outage on this host's side ended); `real` means the path stayed dead. The DPD delay is `[vowifi].dpd_delay_sec` (default 120s); with `[vowifi].supervisor_pcscf_probe = true` the probe's traffic keeps DPD from firing at all.

**Uplink holds** (strongswan engine, specs/100): while the path from this host to a line's ePDG is down, the supervisor holds back the recoveries that are only inferred from the ePDG being unreachable. `gsm_sip_bridge_vowifi_uplink_holds_total{module,cause}` counts each hold by cause (`no_route`, `no_response`), `gsm_sip_bridge_vowifi_uplink_held_seconds_total{module,cause}` adds up the time spent held when each hold ends, and `gsm_sip_bridge_vowifi_uplink_held{module}` is 1 while one is in progress (it reads 0 once the supervisor goes quiet). The tunnel-failure alert is unchanged except that, if it fires on a held line, its text ends `; uplink down (no route), recovery on hold`. Two existing counters gain a label value: `gsm_sip_bridge_vowifi_tunnel_recoveries_total{reason="ike_sa_negotiation_stuck"}` for a half-open IKE_SA that heard nothing from the ePDG for 200s (rebuilt on another ePDG address when the name gives one, #278), and `gsm_sip_bridge_vowifi_dead_peer_losses_total{verdict="uplink"}` for a dead-peer loss seen while held, which is never counted as `real`. See [operations.md](operations.md#vowifi-uplink-down--holding-tunnel-recovery).

**Stuck CHILD_SA rekey** (strongswan engine, specs/093): a CHILD_SA is normally rekeyed with 6 to 12 minutes of its lifetime left. If the same CHILD_SA is still in place with under 5 minutes left, its rekey has failed (the ePDG refused or ignored it), and the supervisor rebuilds the tunnel then, while the old CHILD_SA still carries traffic, instead of letting it expire. The log shows `[supervise] line N: imsN CHILD_SA #M rekey overdue (expires in Ss[, last rejection N(...)]); rebuilding before the hard expiry`, then `recovered from ChildSaRekeyStuck`. While the line has a call in progress the rebuild waits (`deferring the rebuild while a call is active`) until the call ends or 90 seconds remain. Each rebuild counts toward the `tunnel_failure` flapping rule like any other. A line that logs this every hour has a carrier rejecting its rekeys; on an IPv4-only ePDG that logs `N(INVAL_SEL)`, set `tunnel_address_family = "ipv4"` (see [configuration.md](configuration.md)).

**SIP server mode gauges**: `sip_server_*` appear only when
`[sip_server].enabled` (see [configuration.md](configuration.md)).

The registrar is hosted by whichever process owns the SIP side, and on the
VoWiFi/VoLTE paths that is a telephony agent which serves no `/metrics` of its
own. `bindings` and `ring_aor_registered` therefore reach the daemon's endpoint
over the same agent-reporting channel the VoWiFi gauges use, so they lag by up
to `[metrics].agent_report_interval_seconds`. The two counters
(`registrations_total`, `requests_total`) are per-request and are **only
exported when the circuit-switched daemon hosts the registrar** — on a
VoWiFi/VoLTE deployment, read the refusal reasons from the agent's logs
(`sip_server: refusing a registration`) instead.

The gauges are deliberately separate series from `sip_registered` and
`volte_registered`, for the same reason those two are separate from each other:
an operator needs to see *which* registration is down, not an aggregate that
hides it.

`bindings` and `ring_aor_registered` answer different questions —
`bindings` can be nonzero while the *ringing* account specifically is absent, in
which case calls do not ring. Alert on `ring_aor_registered`, not on `bindings`.

One `registrations_total{outcome="challenged"}` per `accepted` is normal:
every REGISTER is challenged once and succeeds on the retry. A rising
`rejected_auth` means wrong credentials on a handset;
`rejected_unknown_user` means it is claiming an account that is not
configured. The two are answered identically on the wire, so that
distinction exists only here.

`ring_target_missing_total` is counted apart from
`sip_calls_total{status="error"}` because the remedy differs: the bridge is
healthy, the handset is not there.

**Transport label**: the six metrics marked **transport** above carry
`transport="cs"` for the circuit-switched daemon and `transport="vowifi"`
for the two VoWiFi agents (`ims::agent`, `vowifi::mod`) — one metric family
per call/SMS concept, with the two paths distinguishable rather than
invisible to each other. Existing dashboard queries that don't constrain
`transport` see the combined total, unchanged in value from before VoWiFi
existed on a circuit-switched-only deployment.

**Module identity across transports**: when the same physical modem serves
both circuit-switched voice and VoWiFi, its `module` label is identical on
both transports (resolved via `modules::discovery::derive_module_id`/
`resolve_module_id_for_port` from the modem's USB serial either way), so a
per-module panel shows that card's complete traffic. VoWiFi metrics fall
back to the literal `module="vowifi"` only if the card's USB serial can't be
resolved.

**How VoWiFi metrics reach this endpoint**: `ims::agent` and `vowifi::mod`
run in separate processes/network namespaces and serve no scrape endpoint
of their own. Each reports call/SMS/health events to the daemon over the
same Unix control socket the CLI uses (`ControlCmd::Observe`), buffered
locally (bounded, 1024 reports) if the daemon is briefly unreachable so a
routine daemon restart doesn't lose in-flight events. See
`specs/014-vowifi-metrics-restore/contracts/observability-protocol.md` for
the wire format.

## Reg-event NOTIFY logs

Every reg-event `NOTIFY` the IMS agent receives (VoWiFi and VoLTE alike) logs
one line saying what it meant for the line's current binding (specs/089). The
field names are stable; grep for them.

| Field | Example | Meaning |
|---|---|---|
| `attribution` | `contact-addr` | How the line's current entries were found: `contact-addr` (the address it registered), `imei` (IMEI echoed on an entry with no address), `sole-contact` or `none` |
| `contact_addr` | `10.0.0.1:5070` | The address the current registration advertised |
| `own_entries` | `2` | Entries for the current binding (one per public identity) |
| `retired_entries` | `1` | Entries echoing the IMEI at another address: a binding a renewal replaced |
| `contact_states` | `active/registered` | `state/event` of each current entry |
| `applied` | `rejected` | The event acted on, the most restrictive one (`deactivated`, `unregistered`, `probation`, `rejected`), or `none` |
| `retry_after_secs` | `600` | The longest `retry-after` the network gave, when present |
| `scope` | `binding-removed` | When an event is applied: `identity-deregistered` (the whole public identity) or `binding-removed` (only this binding) |
| `subscription_state` | `active;expires=600000` | The `Subscription-State` header, verbatim |
| `body` | reginfo XML | The full document |

Messages:

- `reg-event NOTIFY: our current binding was deregistered` (WARN): an event was applied.
- `reg-event NOTIFY for our binding` (INFO): the current binding is listed and nothing changed.
- `reg-event NOTIFY, nothing attributable to our current binding` (INFO): none of the entries is the current binding.
- `replaced binding retired` (INFO, one per entry, with `retired_addr`, `state`, `event` and `contact_addr`): the network retired a binding a renewal replaced. Expected about once per renewal on carriers that do this; never acted on.

What the agent then does is logged as one of:

- `re-registering now: the network deactivated our binding` (`registered_secs_ago`, `counted`)
- `the network dropped our binding; retrying on backoff` (`event`, `registered_secs_ago`, `retry_in_secs`)
- `the network rejected our registration; holding off` (`cooldown_secs`, `retry_after_secs`, `next_attempt_at`), then `ending call: the network rejected our registration` if a call was up, and `rejection cooldown over; trying to register once` when the cooldown ends

During a rejection cooldown, `vowifi-status`/`volte-status` read `state: Failed`,
`can_answer: false`, and `rejection_cooldown: until <time> (next attempt in <N>s)`;
otherwise `rejection_cooldown: none`.

## Registration refresh status and logs

A scheduled renewal is a protected `REGISTER` on the connection already in use, sent while a call is up
if that is when it falls due (specs/123). `vowifi-status` and `volte-status` show, under `registration:`:

- `refresh_mode: in-place` or `fallback`. `fallback` means the carrier rejected two in-place refreshes
  in a row, so the next cycle re-registers in full; it reads `in-place` again once that succeeds.
- `last_refresh:` the latest refresh outcome and its time:
  - `ok <time>`;
  - `rejected <status> <time>`;
  - `timeout <time>`;
  - `error <time>`, when re-authenticating for a challenged refresh failed and the line registers in full;
  - `awaiting-card <time>`, when a card-reader line's SIM was out of reach during a challenged refresh and the
    line is keeping its registration until the card is back (#233);
  - `none`.
- `next_refresh: <time>`, 600 s before expiry for a grant over 1200 s and half the grant otherwise.
- `refresh_rejections: <N>`, the consecutive rejections counted toward the fallback.

An agent older than these fields reads `refresh_mode: unknown`.

The agent logs `refreshing the registration in place` (`cseq`, `in_call`) and `registration refreshed in
place` (`granted_expires_secs`). A refresh that does not succeed logs `registration refresh failed; keeping
the existing session` (`status`, `in_call`, `binding_valid`): the earlier grant still holds until it expires.
`the connection did not carry the refresh; rebuilding it and sending it again` (`error`) is the one-time connection rebuild before a refresh is counted as failed; `in-place refresh keeps being rejected; the next cycle re-registers in full` marks the fallback. A very short
grant logs `registrar granted a very short lifetime`. A registration that expires during a call is reported as
`state: Failed`; the call is left running and the full re-registration starts when it ends.

A card-reader line whose SIM is out of reach (#233) logs:

- `the SIM is out of reach; asking it the same challenge again` (`attempt`, `error`), every 2 s for up to 30 s
  while the network waits for the answer to a challenge;
- `the SIM stayed out of reach; keeping the registration and waiting for the card` (`window_secs`,
  `expires_in_secs`, `error`), when it gives the challenge up and `last_refresh` reads `awaiting-card`. It then
  checks the card locally (no network traffic) after 5 s, 10 s, 20 s and so on, up to once a minute;
- `the SIM is reachable again; refreshing the registration in place` (`waited_secs`), followed by an ordinary
  in-place refresh;
- `the SIM is still out of reach and the registration is about to end; registering in full` (`reason` =
  `margin` with under 60 s left, or `lapsed`), only when no call is in progress;
- `the SIM is out of reach; retrying the registration without counting toward the restart budget`
  (`retry_in_secs`, `error`), when a full registration fails because the card is out of reach. The line shows
  `state: Failed` with `last_failure: … SIM card unreachable: …` and raises the registration-loss alert, but
  these failures do not count toward the agent's exit, because a restart cannot bring a card back. The ePDG
  tunnel needs the card too: see the supervisor's pacing below.

The supervisor stops retrying in a tight loop while a card-reader line's SIM is out of reach (specs/163). It
learns the card is out from the agent's exit, whose last error line carries `the SIM card is out of reach;
exiting`, or from its own card check (`timeout 5 … vowifi-plmn --pcsc-imsi <IMSI>`, which exits `3` for a card
out of reach), made just before a tunnel recovery that needs the SIM. While the card is out:

- the agent is restarted after 5 s, 10 s, 20 s and so on up to 120 s, instead of every 5 s;
- the card is checked every 5 s, and the agent restarts as soon as it answers;
- a missing IKE_SA is initiated at once, then after 60 s, then every 120 s, instead of every tick;
- a rebuild that would tear down an established IKE_SA (P-CSCF pool exhausted or unreachable, CHILD_SA stuck,
  CHILD_SA rekey stuck, tunnel interface vanished) is held until the card is back, because the new IKE_SA's
  EAP-AKA needs the card. An uplink hold takes precedence, and route repairs still run.

The supervisor's log lines (stdout, `docker logs`), none of which carries an IMSI:

| Event | Line |
|---|---|
| Outage begins | `[supervise] line N: SIM card out of reach; agent restarts and tunnel attempts are slowed until it is back` |
| Outage ends | `[supervise] line N: SIM card reachable again after Ns; resuming` |
| Paced agent restart | `[supervise] line N: vowifi-ims-agent exited (SIM card out of reach); restarting in Ns` |
| Paced tunnel initiation | `[supervise] line N: SIM card still out of reach; trying the tunnel once (next try in Ns)` |
| That initiation built an IKE_SA | `[supervise] line N: IKE_SA re-established after a SIM card hold (…); restarting the IMS agent on the new tunnel` |
| Card back, agent alive but not registered | `[supervise] line N: SIM card back but vowifi-ims-agent is not registered; restarting it now` |

A held rebuild logs nothing at the default level. The outage ends when a check finds the card or the agent
registers, and every delay starts again from its first value next time. An agent that rode the outage out
without exiting is asked for its registration state when it ends, and restarted if it is not registered, no
call is up and at least one P-CSCF in its pool is free of a mark, rather than left to its own retry (up to 2
minutes). With every P-CSCF marked a new agent would wait the marks out first, so it is left alone. While it lasts, the tunnel-failure
alert reads `…; SIM card out of reach, tunnel attempts slowed until it is back`. `vowifi-status`, the `uplink`
status file and the metrics are unchanged. The pacing starts once the line's tunnel has first come up; a card
that is out of reach when the bridge starts is handled by the start-up MCC/MNC read's own retries, as before.

Modem-backed lines are unchanged.

## IMS agent exits

The IMS agent writes its own log to `/tmp/ims-agent-N.out`, which is emptied each time the agent starts.
Each time an agent exits, the supervisor saves what the run left behind (#239):

| What | Where |
|---|---|
| Why it exited, and the restart delay | `[supervise] line N: vowifi-ims-agent exited[ (stalled on the modem) \| (AT+CSIM failure) \| (SIM card out of reach)]; restarting in Ns` |
| That it exited because the bridge is stopping (no restart, no SIM reset or alert; every supervised child says the same) | `[supervise] line N: vowifi-ims-agent exited; the bridge is stopping, not restarting` |
| The stall watchdog's report, when the watchdog stopped it | `[supervise] line N: watchdog report (run kept in /tmp/ims-agent-N.stall.out): … watchdog: the dispatch loop has made no progress activity=… phase=… stalled_secs=… budget_secs=… last_at_command=… last_at_command_age_secs=…` |
| The agent's closing error, when the run ended with one | `[supervise] line N: the agent's last error: …` |
| The run's log, whatever ended it | `/tmp/ims-agent-N.prev.out`, replaced at the next exit |
| The run's log, when the watchdog stopped it | `/tmp/ims-agent-N.stall.out`, replaced only at the next stall |
| A copy that could not be written | `[supervise] line N: could not keep the agent's log in <path>: <error>` |

The `[supervise]` lines go to the supervisor's stdout (`journalctl -u gsm-sip-bridge`, `docker logs`), so they
survive restarts. Quoted text is cut at 400 characters, and subscriber identifiers in it are masked. A copy
holds at most the last 4 MiB of the run's log, from a line start, after a line saying the start was not kept.
The copies are not masked: like the agent's own log, they carry IMSIs and numbers. A run that ended without
an `error: …` line, killed by a signal, say, gets only the copy. See [operations.md](operations.md#a-line-went-unreachable-and-something-restarted-it) for reading a
stall.

## Modem port opens that do not return

A modem that hangs while staying attached (a stalled USB/IP link, a wedged hub) no longer stops a modem line's
IMS agent through its SMS sweep (#239). Every open of a modem AT port is bounded at the port's timeout plus 2 s
(7 s by default). The agent's log (`/tmp/ims-agent-N.out`) then shows the sweep's existing warning with one of
two errors:

| Error in `modem SMS sweep failed …` | Meaning |
|---|---|
| `AT command timeout: <port> did not open within <N> ms` | This pass's open ran out of time; its thread is left to finish |
| `AT command timeout: an earlier open of <port> has not returned` | That open is still outstanding, so no other open of the port was started |

Any other program that opens the port (a refresh challenge, `vowifi-usim-bridge`, the start-up reads) reports
the same two errors through its own failure messages. The watchdog's SMS sweep budget is 100 s. See
[operations.md](operations.md#a-line-went-unreachable-and-something-restarted-it) for where such an open waits.

## Reg-event subscription logs

The reg-event `SUBSCRIBE` is tracked as a transaction and a dialog (specs/090),
identically on VoWiFi and VoLTE. Every SUBSCRIBE response and every NOTIFY
produces one line naming which subscription it belongs to: the current one, one
a renewal replaced (`superseded`), or none of ours (`unknown`).

| Message | Level | Fields |
|---|---|---|
| `sent reg-event SUBSCRIBE` | INFO | `impu`, `call_id`, `cseq`, `kind` (`initial`/`refresh`), `expires` |
| `failed to send reg-event SUBSCRIBE` | WARN | `error`, `call_id`, `kind` |
| `reg-event SUBSCRIBE accepted` | INFO | `call_id`, `cseq`, `status`, `granted_expires`, `kind` |
| `reg-event SUBSCRIBE interval too brief; resending` | INFO | `call_id`, `min_expires` |
| `the network does not support the reg event package; not subscribing again for this registration` | WARN | `call_id` |
| `reg-event SUBSCRIBE refused; retrying on backoff` | WARN | `call_id`, `status`, `reason`, `retry_in_secs`, `kind` |
| `response to a superseded reg-event SUBSCRIBE; ignored` / `response to an unknown reg-event SUBSCRIBE; ignored` | INFO | `call_id`, `cseq`, `status` |
| `reg-event subscription confirmed` | INFO | `call_id`, `expires_in_secs` |
| `reg-event subscription accepted but never confirmed; retrying on backoff` | WARN | `call_id`, `retry_in_secs` (no NOTIFY within 128 s) |
| `reg-event subscription terminated by the network` | WARN | `call_id`, `reason`, `retry_after_secs`, `next` (`now`/`backoff`/`after-retry-after`/`next-registration`), `retry_in_secs` |
| `reg-event subscription expired without a successful refresh; resubscribing` | WARN | `call_id` |
| `NOTIFY for a superseded reg-event subscription; acknowledged, not applied` | INFO | `call_id`, `subscription_state`, `attribution`, `own_entries`, `contact_states`, `body` |
| `NOTIFY for no subscription of ours; refused 481` | INFO | `call_id`, `to_tag`, `event`, `subscription_state`, `current_call_id`, `current_local_tag` |
| `NOTIFY without Subscription-State; treating as active` | WARN | `call_id` |

The NOTIFY lines in the section above apply to the current subscription only, and
carry `subscription=current`.

A SUBSCRIBE with no final response within 128 s (Timer F), or one that could not
be sent, is checked with one immediate Gm keepalive probe, even during a call:

| Message | Level | Fields |
|---|---|---|
| `reg-event SUBSCRIBE unanswered; probing the Gm path` | WARN | `call_id`, `cause` (`subscribe-timeout`/`subscribe-send-failed`), `in_call` |
| `Gm path answered; reg-event subscription failed, retrying on backoff` | WARN | `call_id`, `retry_in_secs` |
| `qualifying endpoint failure: re-registering` | WARN | `cause`, `call_id`, `in_call` |
| `qualifying endpoint failure while a re-registration is already pending` | INFO | `cause`, `call_id` |

A qualifying endpoint failure re-registers at once, skipping the transport
rebuild ladder; during a call the re-registration waits for the call to end, and
the call is not dropped. Status reads `state: Failed`, `gm_connection: failed
since <time>`, and `last_failure: reg-event SUBSCRIBE unanswered and the Gm
keepalive probe failed; re-registering`.

Subscription retries use their own backoff (5 s doubling to 600 s, never sooner
than a network `Retry-After`), separate from registration renewal's, and never
count against the renewal budget.

`vowifi-status`/`volte-status` print two lines after `gm_connection`:

```text
    reg_subscription: confirmed, expires 2026-10-14T11:02:11+00:00
    reg_subscription_last_failure: none
```

`reg_subscription` is one of `none`, `pending since <time>`, `confirmed, expires
<time>`, `unconfirmed since <time>[; retry at <time>]` or `stopped until next
registration (<reason>)`. `reg_subscription_last_failure` keeps the most recent
subscription failure even after a later success: `accepted but no NOTIFY within
128s`, `SUBSCRIBE unanswered within 128s (Gm path alive)`, `SUBSCRIBE could not be
sent (Gm path alive)`, `SUBSCRIBE refused: <status> <reason>`, `terminated by the
network: <reason>` or `expired without a successful refresh`. Neither line changes
`can_answer`. An older agent that does not report them prints `unknown`.

## P-CSCF selection and failover

A VoWiFi tunnel negotiation advertises several P-CSCFs, often two to four. The
supervisor still picks one of them deterministically into `/tmp/pcscf-N` (a
reorder of the same set never restarts a line). It also publishes the whole list
to `/tmp/pcscf-N.pool`, and rewrites that file alone when the set changes on a
healthy line (specs/091).

The IMS agent registers through one candidate at a time. The candidates are tried
in this order:

1. the last P-CSCF that registered successfully;
2. the supervisor's choice;
3. the rest of the pool, IPv4 before IPv6.

When the P-CSCF itself fails while the tunnel is up, the agent marks it
unavailable and registers through the next candidate straight away. These
failures count:

- a REGISTER that times out;
- a connect that is refused or times out;
- a send that fails on a new connection;
- a reg-event SUBSCRIBE that goes unanswered, followed by an unanswered Gm probe;
- the Gm keepalive escalation;
- a `503` whose `Retry-After` is longer than 128 s.

A mark lasts 330 s after the first failure, doubling up to 2100 s on repeated
failures. A `503` mark lasts the `Retry-After` period instead. A successful
registration through an address clears its mark and resets its failure count.

These never mark a P-CSCF:

- `Network is unreachable` or no route, which means the tunnel is down; the agent
  checks the route as well as the error;
- the P-CSCF closing a connection;
- any SIM or authentication failure;
- any other final response;
- a reg-event deregistration (including `rejected`);
- a failure on an address the line has already moved away from.

When every candidate is marked, the line uses its usual renewal backoff, each
step going to the address whose mark ends soonest, and the usual retry budget
still restarts the agent. The supervisor rebuilds the tunnel only when no pool
member answers at all; the new negotiation brings a new pool. Marks and the last
working P-CSCF are kept in `/tmp/pcscf-N.state`, so an agent restart honours them.
VoLTE lines run the same logic over their single configured P-CSCF, kept in
`/tmp/volte-pcscf-<card>.state`.

| Message | Level | Fields |
|---|---|---|
| `P-CSCF selected` | INFO | `pcscf`, `reason` (`startup`/`sticky`/`failover`/`pool-replaced`/`all-unavailable`), `cause`, `previous`, `candidates` |
| `registration through P-CSCF` | INFO / WARN | `pcscf`, `outcome` (`registered`/`failed`), `class` (`timeout`/`transport`/`no-route`/`peer-closed`/`not-pcscf`/`rejected`), `status`, `error` |
| `P-CSCF marked unavailable` | WARN | `pcscf`, `cause`, `failures`, `until`, `unavailable_secs`, `remaining` |
| `failing over to the next P-CSCF now` | WARN | `from`, `to`, `cause` |
| `every P-CSCF is unavailable; retrying on backoff` | WARN | `pcscf`, `pool`, `retry_in_secs` |
| `every P-CSCF is unavailable; waiting before the startup attempt` | WARN | `pcscf`, `wait_secs` |
| `failure not attributed to the P-CSCF; not marking` | INFO | `pcscf`, `cause`, `why` (`no-route`/`not-active`) |
| `P-CSCF pool replaced` | INFO | `pool`, `dropped_marks` |
| `P-CSCF state unreadable; starting clean` / `could not save P-CSCF state` | WARN | `path`, `error` |

The supervisor adds `P-CSCF pool: …` when it publishes a pool,
`P-CSCF pool changed (set): …; not restarting`,
`IKE_SA re-established after an uplink hold (…); restarting the IMS agent on the new tunnel`
when a tunnel rebuilt during an uplink hold comes up, and
`P-CSCF <a> unreachable; pool member <b> answers` when it holds off a tunnel
rebuild because another pool member still answers.

`vowifi-status`/`volte-status` print two lines after `reg_subscription_last_failure`:

```text
    pcscf: 10.0.1.10 (pool: 10.0.1.10, 10.0.0.10)
    pcscf_unavailable: 10.0.0.10 until 2026-10-14T10:08:41+00:00
```

To forget every mark on a line, delete `/tmp/pcscf-N.state` and restart its agent.

## Grafana dashboard

The "GSM-SIP Bridge" dashboard is auto-provisioned on first boot of the
Docker Compose stack (credentials: `admin` / `admin`).

![GSM-SIP Bridge Grafana Dashboard](../screenshots/grafana-dashboard.png)

Dashboard panels include:

- System overview (SIP registration, active modules, uptime, call counts)
- GSM and SIP call rates over time
- Active calls per module
- Call duration percentiles (p50/p95/p99)
- SIP registration state timeline
- Module health and retry counts
- Audio and SIP error rates
- SMS forwarding success/failure rates
- VoWiFi IMS registration and ePDG tunnel state
- VoWiFi bridge failures by reason
- VoWiFi agent liveness and dropped-event counts

## Call and SMS database

All incoming calls and SMS messages are persisted to the SQLite database
(WAL mode for concurrent access). In the Docker Compose stack, sqlite-web
serves a read-only browser for it at `http://localhost:8088`. For direct
`sqlite3` queries, pruning, and backup recipes see
[operations.md](operations.md).

**Calls table**:

| Column | Description |
|---|---|
| `module_id` | Card identifier (e.g., `ec20-A1B2C3`) |
| `caller_id` | Caller's phone number |
| `started_at` | ISO 8601 timestamp (UTC) — the moment of answer for an answered call, the moment the call arrived otherwise |
| `duration_seconds` | Call duration in seconds (0.0 for missed/failed calls) |
| `status` | `answered`, `missed`, or `failed` |
| `sip_destination` | SIP extension dialed (empty for missed/failed calls) |
| `transport` | `cs` (circuit-switched) or `vowifi`. Rows written before this column existed were backfilled as `cs` — accurate by construction, since the VoWiFi path had never written a row before it existed. |

**sms_inbox table** (received SMS; called `sms` before schema v7):

| Column | Description |
|---|---|
| `module_id` | Card identifier |
| `sender` | SMS sender number |
| `body` | Message text |
| `received_at` | ISO 8601 timestamp (UTC) |
| `forwarding_status` | `pending`, `sent`, `failed`, or `skipped` |
| `transport` | `cs` or `vowifi`, same semantics and backfill as the calls table |

**sms_outbox table** (SMS sent from the web UI over IMS; one row per message, however many parts it was split into):

| Column | Description |
|---|---|
| `id` | The message's id, returned by `POST /api/lines/{id}/sms` |
| `module_id` | Line the message was sent from |
| `destination` | Recipient number |
| `body` | Message text as typed |
| `created_at` | ISO 8601 timestamp (UTC) when the line queued it |
| `transport` | `vowifi` or `volte` |
| `parts_total` | Number of SMS parts it was split into |
| `parts_sent` | Parts the service centre has confirmed with an RP-ACK; a part resent along the way counts once |
| `send_status` | `queued` (held by the line's agent with no part sent yet: a line has at most 4 parts of all its messages out at once, so a message may wait behind earlier ones), `sending` (from its first part on), `sent` (every part confirmed) or `failed` (a part ran out of attempts, or the bridge or the line's agent restarted before the end: the bridge fails every message still `queued` or `sending` when it starts, so one on a line that does not come back is not left unfinished) |
| `send_error` | Why it failed |
| `completed_at` | ISO 8601 timestamp (UTC) of the outcome |
| `forwarding_status` | Discord notification of the outcome: `pending`, `sent`, `failed`, `skipped` or `abandoned`, with the same retry columns as the sms_inbox table |
| `delivery_status` | Delivery reports (`[sms].request_status_reports`): `NULL` when none was asked for, or when the service centre took no part of the message (set back once sending ends; the message shows its send outcome), `pending` until the first report on any part, `in_delivery` from it (also while later parts are still being sent; independent of `send_status`), then `delivered` (every part reported delivered), `undelivered` (no part delivered: every taken part reported a failure), `partially_delivered` (some parts delivered, the others failed or not reported in time) or `unknown` (no final report before every part's wait ran out) |
| `parts_delivered` | Parts reported delivered, once `delivery_status` settled |
| `delivery_settled_at` | ISO 8601 timestamp (UTC) when `delivery_status` settled; an unposted notification is `abandoned` counting from it |
| `delivery_notice_status` | Discord notification of the settled outcome, posted by the line's agent (settled by a report) or the supervisor (by timeout, after a restart, or left over): `NULL` until it settles, then `pending`, `sent`, `failed`, `skipped` (no webhook, or SMS off) or `abandoned` (not posted `[sms].retry_max_age_sec` after it settled, only while `retry_enabled`) |
| `delivery_notice_attempts` | Attempts to post it |
| `delivery_notice_last_attempt` | Unix seconds of the last attempt |
| `line_phone` | The sending line's own number as the carrier gave it at registration (`P-Associated-URI`) when the message was queued; the notifications' `Phone` field when the line has no configured `msisdn` |
| `delivery_notice_claimed_until` | Unix seconds until which one poster holds the notification (the line's agent when it settled it, or the supervisor); the other leaves it alone until then |

**sms_outbox_parts table** (one row per part of a sent SMS awaiting delivery reports, from when the part is first sent, so a report that overtakes its RP-ACK is still matched; only while its message's `delivery_status` is `pending` or `in_delivery`; the rows of a message are deleted when it settles):

| Column | Description |
|---|---|
| `outbox_id` | The message's `sms_outbox.id` |
| `part` | Part number, from 1 |
| `tp_mr` | TP-Message-Reference the part was sent with; its report names it by this and the recipient |
| `accepted_at` | Unix seconds when the service centre was known to have taken the part: its RP-ACK, or a report on it if that came first. `NULL` until then; a part never taken is not waited for |
| `waiting_since` | Unix seconds the part's wait for its final report counts from: when it was first sent, then `accepted_at`, then its latest interim report |
| `sent_at` | Unix seconds the part was first sent. A report whose service-centre timestamp is more than 2 hours before it is on an older message that used the same TP-MR, and is not matched to this part (this catches a first report that comes long after its message settled; a repeated report is caught by `sms_report_fingerprints`). `NULL` when not known (a row made by the RP-ACK, or a part taken before schema v9) |
| `status` | `pending`, `delivered` or `undelivered` |
| `tp_status` | TP-Status of the last report on the part (TS 23.040 §9.2.3.15), interim ones included |
| `reported_at` | Unix seconds of its final report |

**sms_report_fingerprints table** (schema v9; one row per final delivery report recorded, kept for `[sms].status_report_timeout_sec` after it was recorded, then deleted by the supervisor's pass). The service centre sends a report again when the bridge's RP-ACK to it is late or refused. A repeat is identical to the original in these four fields, while a report on a newer message that reused the TP-MR carries its own timestamp, so a report matching a row here is a repeat and is matched to no part, however much the line has sent since:

| Column | Description |
|---|---|
| `module_id`, `transport` | The line |
| `tp_mr` | TP-Message-Reference the report named |
| `recipient` | The recipient as the report gave it |
| `sc_timestamp` | The report's TP-SCTS (when the service centre took the part), Unix seconds |
| `recorded_at` | Unix seconds when the report was recorded |

**recent_sms view**: the 200 latest SMS of both tables, newest first.

| Column | Description |
|---|---|
| `direction` | `inbound` (a row of `sms_inbox`) or `outbound` (a row of `sms_outbox`); `id` is unique only within its table |
| `contact` | The sender of a received SMS, the recipient of a sent one |
| `timestamp` | When it was received, or when the line queued it |

The other columns (`id`, `module_id`, `body`, `transport` and the Discord notification columns) are those of the two tables.

**card_slots table** (IMEI→slot mapping, persisted across restarts):

| Column | Description |
|---|---|
| `slot` | Slot index (0-based, stable for the life of the hardware) |
| `imei` | 15-digit IMEI uniquely identifying the physical modem |
| `assigned_at` | ISO 8601 timestamp when the slot was first assigned |

**card_mode_prefs table** (per-slot network mode preference):

| Column | Description |
|---|---|
| `slot` | Slot index |
| `mode` | Network mode: `auto`, `2g`, `3g`, or `4g` |
| `updated_at` | ISO 8601 timestamp of the last `card set-mode` call |
