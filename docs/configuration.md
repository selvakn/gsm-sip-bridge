# Configuration Reference

> **An unrecognised key fails startup.** Every key below is checked against
> what the parser accepts; a typo is reported by name rather than silently
> ignored. Upgrading from a version that only warned? See
> [migrating-config-to-strict-parsing.md](migrating-config-to-strict-parsing.md).

The bridge reads a single TOML configuration file specified via `--config`.

## Sections

### `[logging]`

| Key | Type | Default | Description |
|---|---|---|---|
| `level` | enum | `info` | `trace`, `debug`, `info`, `warn`, or `error`. Applies to the daemon and both `vowifi-*-agent` subcommands. Overridden by the `RUST_LOG` env var if set, or by `-v`/`--verbose` on the CLI (always forces `trace`). |

### `[sip]` (required)

| Key | Type | Default | Description |
|---|---|---|---|
| `server` | string | (required) | PBX hostname or IP |
| `port` | integer | 5060 | SIP port |
| `username` | string | (required) | SIP account |
| `password` | string | (required) | Supports `env:VAR` syntax |
| `transport` | enum | `udp` | `udp`, `tcp`, or `tls` |
| `local_port` | integer | 5060 | Fixed local port |
| `display_name` | string | username | Callee display |
| `tls_verify` | enum | `strict` | `strict` or `skip` |
| `public_addr` | string | *(unset)* | IPv4 literal or hostname to advertise in SIP signaling (Contact/Via) and SDP, instead of letting PJSIP's own address discovery pick one — needed when the PBX/phones reach this bridge only over a routed network (e.g. Tailscale) under `network_mode: host`, where the discovered address is otherwise a private, unroutable one and calls connect with no audio in either direction. A hostname is resolved once, at startup, to its first IPv4 result; an IPv6 value or an unresolvable/IPv6-only hostname fails startup rather than starting with broken audio (this bridge's SIP transport is IPv4-only). |
| `codecs` | array of strings | *(unset)* | VoWiFi/VoLTE only: the codecs the bridge may use toward the PBX or phone, most preferred first; the circuit-switched path ignores it. Accepted names (case-insensitive): `G722`, `PCMU`, `PCMA`, `AMR-WB`, `AMR-NB`, `OPUS`. `PCMU` is required, because the bridge's internal link between its two agents falls back to it. Codecs not listed are neither offered nor accepted. Unset keeps the existing order (G.722, then PCMU) with AMR-WB, AMR-NB and Opus at the lowest priority, so a phone or PBX that prefers them can still negotiate them. An unknown, empty or duplicate entry, or a list without `PCMU`, fails startup; so does naming a codec this build lacks. Audio is still decoded and re-encoded; this saves bandwidth toward the phone, it is not passthrough. |
| `amr_octet_align` | bool | `true` | VoWiFi/VoLTE only: how AMR (AMR-NB and AMR-WB) is packed when this bridge makes the offer to the phone or PBX, which is inbound calls. `true` offers octet-aligned (`octet-align=1`), which most softphones (baresip, Linphone, many desk phones) require and refuse otherwise; `false` offers bandwidth-efficient, a few bytes smaller per packet. A phone that makes the offer (outbound calls) is followed whichever you choose. Only matters when AMR is offered; see `codecs`. |
| `reject_statuses` | list of integers | absent | VoWiFi/VoLTE only: extra PBX / SIP-phone final statuses (each 400-699) to treat as "the person rejected the call", so the mobile carrier is told `486 Busy Here` and does not ring again. Added to the built-in `486`, `600` and `603`; it cannot remove them. A response carrying `Reason: Q.850;cause=21` (call rejected) or `cause=17` (user busy) already counts as a reject whatever its status, so this is only needed for a PBX that rejects with a bare status. `403` is deliberately not a default, because it can also mean the bridge is not authorised on the PBX; FreePBX setups that reject with a bare `403` add it here. Applies to all lines. |

### `[bridge]`

| Key | Type | Default | Description |
|---|---|---|---|
| `sip_destination` | string | `""` | Request-URI user of inbound calls sent to the PBX. Empty = DID passthrough: the line's own number, or the caller's number when the line's is unknown. A line's own `did` (`[[vowifi.line]]`, `[[volte.line]]`) takes priority over both |
| `sip_dial_timeout_sec` | integer | 30 | Range: 5-120 |

### `[sms]`

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | true | `false` switches SMS off: no monitoring or forwarding of received SMS, and no sending. The web UI then shows no box to send an SMS, `POST /api/lines/{id}/sms` answers `403 sms_disabled`, and each line's IMS agent refuses a send request from any other submitter |
| `discord_webhook_url` | string | `""` | Supports `env:VAR` syntax |
| `db_path` | string | `/var/lib/gsm-sip-bridge/store.db` | Store path |
| `retry_enabled` | boolean | true | Retry Discord notifications that failed to deliver. `false` records the failure and never retries |
| `retry_interval_sec` | integer | 3600 | Interval of the background retry sweep, per process that owns an SMS Discord client (range 60-86400) |
| `retry_max_age_sec` | integer | 604800 | A notification still undelivered this long is marked `abandoned` and never posted: a received text counted from when it was received, a sent SMS's outcome from when its sending ended, its delivery outcome from when it settled. With `retry_enabled = false` nothing is abandoned: a failed post stays `failed` (range 3600-2592000) |
| `outbox_capacity` | integer | 32 | How many SMS each VoWiFi or VoLTE line holds at once while sending them, queued or being sent. One more is refused, not queued: `POST /api/lines/{id}/sms` answers `422` with `<N> messages are already waiting to be confirmed on this line; try again later`. Each line's IMS agent has its own, so it is a limit per line, not for the whole bridge; however many messages wait, a line sends at most 4 parts at once (range 1-1024) |
| `request_status_reports` | boolean | false | Ask the service centre for a delivery report (SMS-STATUS-REPORT, TS 23.040) on every part of an SMS the bridge sends, show the outcome in the SMS Outbox, and post it to `discord_webhook_url`. Not the same as `[vowifi]`/`[volte]` `sms_delivery_report`, which acknowledges an SMS the line *receives* |
| `status_report_timeout_sec` | integer | 604800 | How long each part of a sent SMS waits for its final delivery report, restarted by every interim report on it; once every part still without one has waited this long, the message settles with what arrived (range 3600-2592000) |

**Retry behaviour.** A text whose Discord post fails stays in the store as
`failed` with the reason in `last_error`. Undelivered texts are re-posted
oldest-first after the next text arrives and then every `retry_interval_sec`;
each retried notification is titled `[Late] SMS from …` and carries an
`Originally received` field. Delivered texts are never re-sent. Texts that
failed before this feature existed are not retried. Retry is on by default —
upgrading changes behaviour for installs that never set these keys.

**Sent SMS.** An SMS sent from the web UI is reported to the same webhook once
its outcome is known: `SMS to … sent` when the service centre has confirmed
every part, `SMS to … not sent` when it was given up, with `Parts sent` and
`Parts total` fields (whole numbers, on every message) and the reason when it
failed. The same keys govern it and the same retry applies (`[Late] SMS to …`,
with an `Originally finished` field). Nothing is posted while the message is
still queued or being sent.

For a program reading the webhook instead of Discord, every notification has
a `Category` field that says what it is, and the notifications of a sent SMS
carry its id and outcome too. These values do not change with the wording of
the title:

| Field | Value |
|---|---|
| `Category` | `sms_received` for a received text, `sms_send` for a sent SMS's send outcome, `sms_delivery` for its delivery outcome below. A critical alert (`[alerts]`) has the same field with its own category, such as `registration_loss` |
| `SMS ID` | `sms_send` and `sms_delivery`: the message's id, as the web UI's answer to the send gives it (`sms_outbox.id`), such as `7` |
| `Status` | `sms_send`: `sent` or `failed`. `sms_delivery`: `delivered`, `partially_delivered`, `undelivered` or `unknown` |

A retried post also has `Originally finished` (send) or `Originally settled`
(delivery). The `Phone` field of every SMS notification, received or sent, is
the line's configured `msisdn` or, without one, the number the carrier gave
the line at registration (`P-Associated-URI`). For a sent SMS that number is
recorded with the message when it is queued. A text received through the
modem's own storage, where no number is known, gets the one the line last
gave.

**Delivery reports.** "Sent" means the service centre took every part, not
that the recipient got them. With `request_status_reports` on (it is off by default),
every part of a message asks the service centre for a report once it is delivered or
given up on. Each part of a long message is a short message of its own to the
network and gets its own report. A report is acknowledged to the service
centre (its RP-ACK) only once it is recorded; one the store cannot record is
not acknowledged, so the service centre sends it again. The store keeps the send status and the
delivery status apart, and the SMS Outbox shows one status per message, chosen
when it is read: `Queued` until its first part goes out, `Sending` while any
part is still being sent, even if reports on the first parts of a long message
have already arrived; then `Sent` (or `Not sent`) until a report arrives; then
`In delivery`. Once the message is no longer being sent and every part the
service centre took has its final report, it shows:

- `Delivered`: every part delivered;
- `Undelivered`: no part delivered;
- `Partially delivered n/N`: `n` of the `N` parts delivered.

Each part waits `status_report_timeout_sec` (7 days by default) for its final
report, counted from when the service centre took it. An interim report (the
service centre still trying) changes no outcome but starts that part's wait
again. Once every part still without a final report has waited that long, the
message shows `Unknown` if no final report arrived and `Partially delivered
n/N` if some did. A part the service centre never took counts as not
delivered. A message the service centre took no part of (given up, or
interrupted by a restart, before any part was accepted) has no delivery
outcome: it keeps showing `Not sent`, and no delivery notification is posted
for it.

The request is made per message when it is sent. Setting
`request_status_reports = false` stops new messages asking for reports;
messages already sent with it keep getting theirs. Not every operator sends reports
over IMS, for every destination: no report means `Unknown`, not
`Undelivered`.

Each final outcome is posted to `discord_webhook_url` (`SMS to … delivered`,
`partially delivered (n/N)`, `undelivered` or `delivery unknown`, with the
same `SMS ID` as the send notification, and `Parts delivered` and `Parts total`
as whole numbers on every message) whenever `enabled` is on and a webhook is
set, like the other SMS notifications. That includes messages sent with
`request_status_reports` on that settle after it was switched off.
`In delivery` is not posted.

An outcome settled by a report is posted by the line's agent straight away, as
the send notification is. The bridge's supervisor checks every minute for
messages whose wait is over and posts their outcome, and also posts what the
line could not: an outcome it was handed but did not post within two minutes,
and one settled while the bridge restarted. A failed post is retried by the
supervisor every `retry_interval_sec` while `retry_enabled`, titled
`[Late] SMS to …` with an `Originally settled` field, and given up
(`abandoned`) `retry_max_age_sec` after the outcome. With `retry_enabled =
false` a failed post is not retried and stays `failed`, as for the other SMS
notifications.

The SMS Outbox shows how the post of the delivery outcome went, beside the
badge of the send notification, once the message has settled: `Forwarding
report`, `Report forwarded`, `Report forward failed`, `Report forward
abandoned`, or `Report not forwarded` when SMS or the webhook is off (not
shown when the send notification was not forwarded either).

### `[alerts]`

Discord alerts for critical operational events, generalizing the SMS
forwarding above into five categories. `[sms]` continues to work unchanged
even if this whole section is omitted — `[alerts.sms]` is seeded from
`[sms]` above when absent. Each category alerts only once its own built-in
recovery is exhausted, then sends a single "recovered" notice when it
clears — never a repeating stream while a condition stays unhealthy.

| Key | Type | Default | Description |
|---|---|---|---|
| `discord_webhook_url` | string | `""` | Shared default webhook for any category below with no override of its own. Supports `env:VAR` syntax |
| `event_retention_days` | integer | 30 | How many days the web UI's events timeline keeps rows. Pruned at startup and every 6 hours. Minimum 1; a lower value falls back to the default |
| `instance_name` | string | (host hostname) | Name identifying this deployment, shown in every alert footer as `gsm-sip-bridge · <instance_name>`. Falls back to the system hostname when unset — set it explicitly under Docker, where the hostname is a random container id |

| Sub-table | Key | Type | Default | Description |
|---|---|---|---|---|
| `[alerts.sms]` | `enabled` | boolean | true | Matches `[sms].enabled` unless overridden |
| | `discord_webhook_url` | string | (none) | Optional per-category override |
| `[alerts.module_lifecycle]` | `enabled` | boolean | false | SIM absent/unreadable, discovery/init failure, or an AT command worker unresponsive |
| | `at_worker_unresponsive_sec` | integer | 60 | Range: 5-600 |
| `[alerts.registration_loss]` | `enabled` | boolean | false | A VoLTE/VoWiFi line's SIP registration lost continuously past `unhealthy_sec` |
| | `unhealthy_sec` | integer | 300 | Range: 30-3600 |
| `[alerts.tunnel_failure]` | `enabled` | boolean | false | A VoWiFi line's ePDG/IPsec tunnel non-established, or its IPsec CHILD_SA missing, continuously past `unhealthy_sec` |
| | `unhealthy_sec` | integer | 300 | Range: 30-3600 |
| `[alerts.missed_call]` | `enabled` | boolean | false | An inbound call that rang out unanswered (never bridged) |
| `[alerts.line_discovery_failed]` | `enabled` | boolean | false | An explicitly configured VoWiFi line (`modem_port`/`modem_serial`) never resolved even after retrying discovery for it |
| `[alerts.gm_connection_lost]` | `enabled` | boolean | **true** | A registered line's Gm signaling connection down and unrecoverable continuously past `unhealthy_sec`, despite automatic reconnects and a re-registration. Defaults enabled (an incident, not an opt-in) |
| | `unhealthy_sec` | integer | 300 | Range: 30-3600 |
| `[alerts.pcscf_pool_exhausted]` | `enabled` | boolean | **true** | A VoWiFi line keeps rebuilding its tunnel because its IMS agent has marked every P-CSCF it was given unavailable (`PcscfPoolExhausted`), and has not registered again within `unhealthy_sec` of the first such rebuild. Typical of a single-P-CSCF carrier that keeps handing out the same dead address. One alert per episode, one all-clear when the line registers. Defaults enabled. strongSwan lines only: the swu engine rebuilds but does not report |
| | `unhealthy_sec` | integer | 300 | Range: 30-3600 |

Every sub-table also accepts its own `discord_webhook_url` override; a
category without one falls back to `[alerts].discord_webhook_url`. See
`config.toml.example` for a fully-commented sample.

### `[metrics]`

| Key | Type | Default | Description |
|---|---|---|---|
| `port` | integer | 9091 | Metrics HTTP server port |
| `agent_report_interval_seconds` | integer | 10 | How often each VoWiFi agent re-reports its call/SMS/health state over the control socket. Also sets the staleness threshold (3x this) after which an agent that stopped reporting is marked down. Ignored when `[vowifi].enabled` is false. |
| `signal_poll_interval_seconds` | integer | 60 | How often modem signal quality is read for the web UI and the `signal_*` gauges. `0` disables polling; values 1–19 are raised to 20 (one modem SMS sweep) with a startup warning. Never polled while a call is active |

### `[webui]`

The management web UI. Off unless `enabled = true`. It shows one card per line (registration, tunnel, signal, calls in progress), call history, received SMS (SMS Inbox) with a copy button for one-time codes, sent SMS (SMS Outbox) with each message's outcome, a timeline of alerts and recoveries, and the configuration the bridge started with, secrets redacted. Each VoWiFi or VoLTE line's card also has a box to send an SMS from that line over IMS (`POST /api/lines/{id}/sms`); the line's IMS agent stores the message as one `sms_outbox` row, whose `id` the answer returns, splits a long text into parts and resends each part until the network confirms it. The request to the agent names the line too, and an agent serving another line refuses it (`502 wrong_line_agent`), so a stale line table cannot send from the wrong number. With `[sms].enabled = false` the box is not shown and the route answers `403 sms_disabled`. Apart from that it cannot place a call, restart a card or change anything: the only other writes are login and logout.

```toml
[webui]
enabled = true
password = "env:WEBUI_PASSWORD"   # put the value in .env, not in this file
```

Then open `http://<host>:8080/`. A few things to know:

- It speaks plain HTTP. SMS bodies carry one-time codes, so on anything other than a trusted LAN put a reverse proxy with TLS in front of it.
- Five wrong passwords lock that address out for five minutes. Sessions last seven days and are forgotten when the bridge restarts.
- Messages are read from the store, never from the modem, so looking at them does not mark anything read.
- If the port is taken the bridge logs an error and carries on without the UI.
- Signal strength is read from each modem every `[metrics].signal_poll_interval_seconds` (default 60; `0` turns it off), never during a call, and is also exported as `gsm_sip_bridge_signal_*` gauges.
- For VoWiFi/VoLTE, **Number** uses the telephone identity supplied by the carrier in `P-Associated-URI` after a successful IMS registration or renewal. A configured per-line `msisdn` takes priority for modem lines matched by `modem_serial` and for PC/SC lines; a `modem_port`-only entry cannot supply this UI override and uses the learned IMS number. No additional request is sent. A `tel:` identity is preferred; SIP identities must start with `+` or carry `user=phone`, so an IMSI is not mistaken for a phone number. A renewal without this header keeps the previous identity; a replacement header without a telephone identity clears it. If neither source provides a number, the field shows `—`. The UI masks numbers to their last four digits.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Serve the UI |
| `listen_addr` | string | `"0.0.0.0"` | IP address to bind. Must be an IP, not a hostname |
| `port` | integer | 8080 | Listener port. Must differ from `[metrics].port`, `[sip].port` and (when enabled) `[sip_server].listen_port` |
| `password` | string | `""` | Login password. Required when `enabled = true`. Supports `env:VAR` syntax, which is the recommended way to set it |
| `grafana_url` | string | `""` | Optional. When set, the UI links here for history and graphs. Must start with `http://` or `https://` |

### `[cs]`

The opt-out switch for the circuit-switched call path (specs/026-disable-
circuit-switched). Circuit-switched tuning itself lives in `[modules]` below
— this section exists solely to hold the on/off flag.

Turning it off stops all circuit-switched modem discovery, the periodic
rescan, AT traffic, and circuit-switched call handling. The metrics endpoint,
control socket, and message store keep running unchanged, and VoWiFi/VoLTE
are unaffected.

Two consequences are not predictable from the flag's name alone:

- **No telephone-facing registration of the circuit-switched host's own.**
  With the path off there is nothing behind a trunk registration, so this
  process establishes none, and starts no registrar of its own either. If
  this deployment previously registered a trunk with a PBX, that
  registration stops — the PBX will mark it down. The startup log names
  `[cs].enabled` as the reason. This has no effect when VoWiFi or VoLTE is
  enabled: that subsystem already owns the telephone-facing side and hosts
  its own registration independently.
- **Voice-capable modems become available to VoWiFi.** While the flag is
  on, a voice-capable modem with no explicit `[[vowifi.line]]` override is
  reserved for circuit-switched use. With the flag off nothing is reserved,
  so VoWiFi may pick it up instead, subject to the usual SIM-readiness check
  and `max_lines` bound.

If neither VoWiFi nor VoLTE is enabled either, the process still starts —
serving metrics and stored history only — with a startup warning that no
call path is active.

Recommended `false` on any deployment where every call is carried over
VoWiFi or VoLTE, to stop the circuit-switched daemon probing modems in the
background for a path that will never carry a call.

**Metrics**: the endpoint always exports `gsm_sip_bridge_cs_enabled` (`1`
enabled, `0` disabled), so a scrape can tell "deliberately disabled" apart
from "process down or scrape broken". With the flag off,
`gsm_sip_bridge_modules_active`, `gsm_sip_bridge_modules_failed`,
`gsm_sip_bridge_module_init_total`, `gsm_sip_bridge_module_retries_total`,
and `gsm_sip_bridge_scheduled_restart_total` are **absent** from the scrape
entirely — not reported as zero — so an existing "no cards ready" style
alert rule goes quiet instead of firing continuously against a path that
was switched off on purpose. Review any dashboard panel or alert rule built
on those five series before flipping the flag; every other series
(VoWiFi/VoLTE, SMS, store, build info) is unaffected.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `true` | Master switch for the circuit-switched call path. `[modules]` below tunes it when on. |

### `[modules]`

Circuit-switched card-pool tuning, gated by `[cs].enabled` above — these
keys stay valid and simply have no effect while `[cs].enabled = false`.

| Key | Type | Default | Description |
|---|---|---|---|
| `retry_interval_sec` | integer | 30 | Range: 5-600 |
| `max_concurrent` | integer | 8 | Range: 1-8 |

### `[audio]`

Latency and audio-quality tuning for circuit-switched calls (EC20 USB audio)
and VoWiFi/VoLTE IMS calls. The latency profile, VAD and ring-buffer settings
apply to every call path; RTP reordering applies only to carrier AMR transcoding.
All keys are optional. The section is read at startup; changes require a process
restart. See `docs/audio-tuning-log.md` for the empirical history behind the defaults.

| Key | Type | Default | Description |
|---|---|---|---|
| `profile` | enum | `lan` | Latency preset: `lan` or `wan` (see below) |
| `vad` | boolean | `true` | PJMEDIA voice activity detection / noise suppression on the capture path. Set `false` only to diagnose audio issues (raw passthrough). |
| `snd_rec_latency_ms` | integer | `150` | Capture ring-buffer depth (caller → SIP), 20–2000 ms. Raise if logs report `alsa_capture_overrun`. |
| `snd_play_latency_ms` | integer | `150` | Playback ring-buffer depth (SIP → caller), 20–2000 ms. Raise if logs report `alsa_playback_underrun`. |
| `rtp_reorder_wait_ms` | integer | `40` | Maximum milliseconds Agent A waits for the next carrier AMR RTP packet before transcoding. Later packets accumulate until the missing packet arrives or the deadline expires, then the available packets are decoded in sequence order; an expired missing packet is skipped. Applies only to carrier AMR → SIP/PBX transcoding, including early media, on VoWiFi and VoLTE lines. `0` disables waiting. The transcoded RTP sent to Agent B's PJMEDIA preserves the carrier packet sequence and media timing; timestamps are scaled when the output codec uses a different clock rate. Per deployment, not per line; takes effect when the container is recreated |

### `[modem_audio]`

EC20 USB sound-device tuning for the circuit-switched path **only** — VoWiFi/VoLTE
never touch this modem's ALSA device (VoWiFi/VoLTE hard-codes its own gain and
never applies these knobs at all). All keys are optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `rx_gain` | integer | unset (firmware default) | EC20 downlink digital gain (`AT+QRXGAIN`, 0–65535), applied at module init. Controls how loud SIP audio sounds to the GSM caller. |
| `eec_mode` | integer | unset (firmware default, 12543) | EC20 echo-canceller mode word (`AT+QEEC=2,<val>`). `0` disables all EC — recommended for USB audio bridges, which have no acoustic echo path. |
| `tx_level` | float | `1.0` | PJSUA conference-bridge software gain on the GSM → SIP path (`1.0` = unity, `0.5` ≈ −6 dB, `2.0` = +6 dB). |
| `rt_audio_prio` | integer | `0` (off) | `SCHED_FIFO` priority (1–99) for PJMEDIA's sound-device threads; prevents XRUNs/choppy audio under load. Requires `CAP_SYS_NICE`; best-effort. |

#### Latency profiles

The `profile` preset tunes two independent latency contributors:

- **Audio ring buffer** (`ring_capacity`) — the queue between the ALSA
  capture thread and the PJSIP media thread. Oversizing this lets stale
  audio queue up invisibly, adding hundreds of milliseconds of delay.
- **PJSIP jitter buffer** (`jb_init_ms`, `jb_min_pre`, `jb_max_ms`) —
  PJMEDIA's adaptive jitter buffer. Without a hard ceiling it ratchets
  upward on any CPU spike and never recovers.

| Setting | `lan` (default) | `wan` |
|---|---|---|
| `ring_capacity` | 4 frames (80 ms slack) | 16 frames (320 ms slack) |
| `jb_init_ms` | 20 ms | 60 ms |
| `jb_min_pre` | 1 frame | 2 frames |
| `jb_max_ms` | 40 ms (hard cap) | 200 ms (hard cap) |

**Use `lan`** when the SIP server is on the same machine or local network.
There is no packet jitter on this path, so the smallest ring and tightest
jitter buffer caps give the best end-to-end latency. Expected one-way delay
through the bridge: ~120–150 ms (dominated by the GSM air interface, which
is fixed at ~80–110 ms).

**Use `wan`** when pointing `sip.server` at an internet SIP trunk. The
wider ring and larger jitter buffer absorb burst packet loss and higher RTT
without causing audible glitches. Expected one-way delay: ~180–340 ms
depending on trunk latency.

### `[scheduled_restart]`

Preventive nightly card-restart cycle: the daemon walks every known slot in
ascending order and restarts each modem with a randomized gap between
cards. Cards on an active call are deferred to the end of the cycle; a
manual `card restart` issued during a cycle takes precedence (and always
does a full reset, regardless of `restart_mode`). See
`specs/010-scheduled-card-restart/quickstart.md` for full details.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `true` | Master switch |
| `cron` | string | `0 1 * * *` | Standard 5-field cron expression (`minute hour day-of-month month day-of-week`) in system local time. Day-of-week `0` and `7` are Sunday, `1` is Monday; names (`MON-FRI`) work too. When both day-of-month and day-of-week are restricted, a day must match both. `L`, `W`, `#` and `?` are accepted; a seconds or year field is not. A time skipped by a daylight-saving change does not run that day; a repeated hour runs once. Invalid expressions disable the scheduler without aborting the daemon. |
| `start_jitter_seconds` | integer | `600` | Symmetric jitter on the cycle start time. Range 0–86400; 0 disables. |
| `inter_card_gap_seconds` | integer | `30` | Base wait between consecutive per-card restarts. Range 0–3600. |
| `inter_card_gap_jitter_seconds` | integer | `15` | Symmetric jitter on the inter-card gap; must be ≤ `inter_card_gap_seconds`. |
| `restart_mode` | string | `full` | `full` sends `AT+CFUN=1,1` — a complete module reset that can move the card's ttyUSB path (the original, still-default behavior). `radio` sends `AT+CFUN=0` -> `AT+CFUN=1` instead — a soft cycle that drops and re-acquires network registration without power-cycling the module or re-enumerating USB. Any other value disables the scheduler for this run (lenient policy, like the other keys in this section). |

### `[resilience]`

Controls automatic card recovery behavior. All keys are optional; defaults cover typical homelab use.

| Key | Type | Default | Description |
|---|---|---|---|
| `initial_backoff_sec` | integer | 5 | Delay before the first recovery retry (seconds). Range: 1-600 |
| `max_backoff_sec` | integer | 120 | Maximum backoff delay after repeated failures (seconds). Range: 1-3600 |
| `max_retries` | integer | 10 | Give-up threshold: stop retrying a slot after this many consecutive failures. Range: 1-1000 |
| `network_loss_timeout_sec` | integer | 60 | Seconds of failed network registration before recovery is triggered. Range: 10-600 |
| `network_poll_interval_sec` | integer | 30 | How often to poll the modem for network registration status (seconds). Range: 5-300 |

### `[control]`

Configures the Unix domain socket used by `card` CLI subcommands to communicate with the running daemon.

| Key | Type | Default | Description |
|---|---|---|---|
| `socket_path` | string | `/tmp/gsm-sip-bridge.sock` | Filesystem path for the control socket. Must be writable by the bridge process and readable by CLI users. |

### `[vowifi]`

The inbound VoWiFi-to-SIP bridge — a second, independent inbound call path
alongside `[sip]`/`[bridge]`. Read by the `vowifi-*-agent`/`discover`/`supervise`/`healthcheck`
subcommands, never by the normal daemon path. All ePDG-tunnel
configuration lives here — none of it is read from environment variables;
`.env` holds secrets only (specs/012-strongswan-epdg config consolidation).

**Multi-line (specs/013-multi-card-vowifi)**: VoWiFi auto-discovers *every*
attached VoWiFi-capable modem by default. Each discovered SIM becomes its
own **line**: its own tunnel, IMS registration, network namespace, and
inbound call path, running concurrently, up to `max_lines`. Every per-line
resource (netns, XFRM `if_id`/interface name, veth interface names/
addresses) is *derived* from each line's position in the discovered line
table — there is no config knob for any of it. Line-specific settings
(which modem, its home network identity) live only in `[[vowifi.line]]`
below; everything else in this section is a genuinely global/shared value.
Run `gsm-sip-bridge --config config.toml discover --shell-env` to see what
gets discovered/resolved.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Master switch |
| `use_tcp` | boolean | `true` | SIP transport to the P-CSCF |
| `sec_agree` | boolean | `true` | Advertise `Require: sec-agree` / negotiate Gm IPsec |
| `register_request_uri` | enum | `home-domain` | What goes in the REGISTER request line: `home-domain` (the `ims.mnc<MNC>.mcc<MCC>.3gppnetwork.org` realm that TS 24.229 §5.1.1.2 mandates, and what every real handset sends) or `pcscf` (the literal P-CSCF address, the historical default). **Jio requires `home-domain`** — its P-CSCF finds its own address in the request line, routes the REGISTER to itself and answers `483 Too Many Hops` (or a blanket `403 Forbidden`) before any challenge, which reads exactly like an unprovisioned subscriber; measured across four P-CSCFs and two SIMs. Vodafone was verified on the realm form too. **Airtel** is recorded as answering `406 User Unknown` to the realm form — that predates the default change and was never reproduced, so if an Airtel deployment regresses, set `pcscf` and capture the exchange |
| `gm_auth_alg` | enum | *(empty)* | Pin the Gm IPsec **integrity** algorithm (`hmac-sha-1-96` / `hmac-md5-96`) instead of taking the P-CSCF's highest-`q` offer. Empty follows the network's stated preference |
| `gm_cipher_alg` | enum | *(empty)* | Pin the Gm IPsec **cipher** (`aes-cbc` / `null`). Needed when a P-CSCF advertises a preference it does not actually use: our ESP goes out fine, its replies fail integrity, and the protected connection just times out — `XfrmInStateProtoError` in `/proc/net/xfrm_stat` is the only direct symptom |
| `respond_on_client` | boolean | `false` | Answer network-initiated requests (INVITE, BYE, NOTIFY, MESSAGE) over the Gm **client** leg — `port_uc → port_ps`, the connection we registered over — instead of the socket they arrived on. **Jio needs this**: it ignores every response sent from `port_us`, verified on the wire to both of its protected ports with the correct SPI, monotonic ESP sequence and well-formed SIP, while validating our ESP on the client SA continuously. The symptom is call-independent — Jio just retransmits its INVITE every 2 s, so not even our `100 Trying` lands. Leave it off elsewhere: it contradicts RFC 3261 §18.2.2, and Airtel and Vi answer correctly on the arrival socket |
| `sms_delivery_report` | boolean | `true` | Acknowledge an SMS delivered over IMS at the 3GPP layer as well as the SIP one — TS 24.341 §5.3.2.4's delivery report, an RP-ACK sent back to the IP-SM-GW in a `MESSAGE` request of our own. §5.3.2.3 asks for both answers (the `200 OK` says the request arrived, the report says the text was taken) and every real handset sends both. `[volte]` has its own settable copy of this switch below, which inherits this value when not itself set — so a config that already relies on this switch governing VoLTE keeps doing so on upgrade. **Jio requires it** — measured by A/B on a live line: with the report off a submitted SMS is *never* delivered (the message centre sends only Type 0 reachability probes and holds the text, and `[cs].enabled` does not rescue it), and turning it on released a message stranded 12 minutes earlier within 40 s. Both stranded messages did eventually arrive once acknowledgement resumed (the second ~42 min after it was sent, on the message centre's own retry schedule), so the failure mode is indefinite delay rather than immediate loss — how long the centre holds them before giving up was not measured. **Vi** delivers real SMS having never received a report, so this is not a precondition everywhere. Turn it off only to isolate a carrier that dislikes the report, and capture the exchange if you do — no such carrier is known |
| `sms_report_pcscf_route` | boolean | `true` | Send the SMS delivery report with the P-CSCF as its first `Route`, ahead of the registrar's `Service-Route` entries (TS 24.341 Annex B.6 table B.6-7, TS 24.229 §5.1.2A.1.1). The P-CSCF is addressed on its protected server port when a Gm SA exists, otherwise on the address registered through. `false` restores the previous routing: `Service-Route` entries only. The report's `In-Reply-To` (the inbound `Call-ID`, TS 24.341 §5.3.2.4 (d)) has no setting. `[volte]` has its own copy below, which inherits this value when not itself set |
| `respect_caller_privacy` | boolean | `true` | Whether an inbound `Privacy: id`/`user` withholds the caller's CNAP name (from `From`/`P-Asserted-Identity`'s display name) from the PBX/SIP-server leg — RFC 3325 §9.1's withholding obligation for onward signaling. The caller's number itself is unaffected either way. `[volte]` has its own settable copy of this switch below, which inherits this value when not itself set. Turn off only for a deployment where the onward leg is already fully trusted (e.g. an internal PBX no caller-facing party ever sees) and always showing the real name is preferred over honouring a carrier's withholding request |
| `originating_headers` | array of strings | `[]` | Optional originating (INVITE) header groups, by name. Empty is the minimal header set every carrier in production here places calls on — except `P-Access-Network-Info`, unconditionally `IEEE-802.11` (live-verified 2026-09-15: fixes Jio's outbound (MO) `480`/MSML intercept; a no-op on Vodafone vs. the previous pinned `3GPP-WLAN` — see `docs/plans/jio-vowifi-outbound-480.md`). `"icsi"` adds `Accept-Contact`, `P-Preferred-Service` and a `Contact` feature tag naming the MMTel voice ICSI (TS 24.173 §5.2) — for a network whose S-CSCF keys its initial filter criteria on the service identifier; `"preferred-identity"` adds `P-Preferred-Identity` carrying the same identity as `From` (TS 24.229 §5.1.2A.1); `"supported"` adds `Supported: 100rel, timer`, which is **not free** — it invites the network to `Require` them, and session-timer refresh (RFC 4028 §7.4) is not implemented; `"allow"` sends the full MTSI method list instead of the five-method minimum. An unrecognised entry fails startup rather than silently doing nothing. These exist so a carrier that intercepts a minimal INVITE can be tested against a TS 24.229-shaped one without a rebuild — see `docs/plans/jio-vowifi-outbound-480.md`. Leave empty unless a capture says otherwise |
| `pcscf_source_path` | string | `/tmp/pcscf` | **Base** path Agent A reads its tunnel-assigned P-CSCF from; the line index is appended, so this becomes `/tmp/pcscf-0`, `/tmp/pcscf-1`, ... Each line's carrier assigns its own P-CSCF, so one shared file would have the lines overwriting each other. Point `[volte].pcscf_source_path` at a specific line's file to reuse that address over LTE |
| `control_port` | integer | 7050 | Agent A↔B control channel TCP port — shared across every line; lines are told apart by their (internally derived) veth address, not this port |
| `wideband` | boolean | `true` | Carry AMR-WB/G.722 end-to-end instead of narrowing to 8 kHz |
| `watchdog_recovery_enabled` | boolean | `true` | Restart a line whose work has demonstrably stalled. Turn off **only** to preserve a wedged line for diagnosis — the stall is still detected and reported either way, but with this off nothing recovers the line |
| `apn` | string | `ims` | APN used by the `swu` engine's dialer — shared across every line |
| `epdg_fqdn` | string | unset (derived per line from that line's `mcc`/`mnc`) | Override the derived 3GPP ePDG FQDN — shared across every line if set |
| `epdg_ip` | string | unset (resolve `epdg_fqdn`) | Skip DNS and dial this ePDG IP directly — shared across every line if set. Pins the address: a line on a resolved name moves to another of its addresses when the one it is on stops answering IKE (#278), a line on `epdg_ip` never does |
| `src_addr` | string | unset (auto-select) | Force the tunnel's local source address — shared across every line if set |
| `idle_keepalive` | boolean | `false` | Run the idle-tunnel keepalive: a TCP connect from each line's namespace to its P-CSCF's SIP port every `keepalive_interval_sec`, result discarded. Off since [#120](https://github.com/selvakn/gsm-sip-bridge/issues/120): the extra traffic on an idle tunnel keeps strongSwan's own DPD and NAT-T keepalives from running (the supervisor's own probe is `supervisor_pcscf_probe`, below). Turn it on only for a carrier that evicts an idle bearer (as in #106). Per deployment, not per line; takes effect when the container is recreated |
| `sim_drop_recovery` | boolean | `false` | Recover a line whose modem has lost its SIM: when the line's agent keeps exiting with `AT command timeout: <port> did not answer its sync` or `AT+CIMI failed`, the supervisor stops the line's usim-bridge, confirms with `AT+CPIN?` that the SIM is not ready, cycles the radio (`AT+CFUN=0`, then `1`), waits for SIM ready and a network attach, and lets the bridge and agent restart. Bounded by the keys below; escalates to an alert instead of looping. Off by default; per deployment, with a per-line override; takes effect when the container is recreated. The always-on `AT+CSIM` / stall recovery is separate and unchanged. See [operations](operations.md#vowifi-modem-lost-its-sim) |
| `sim_drop_fail_threshold` | integer | `3` | Consecutive qualifying agent exits before an attempt. Range `1..=20`, checked either way |
| `sim_drop_radio_off_sec` | integer | `4` | Seconds `AT+CFUN=0` is held. Range `1..=30` |
| `sim_drop_ready_timeout_sec` | integer | `60` | Seconds to wait for SIM ready and a network attach after the cycle. Range `10..=300` |
| `sim_drop_max_attempts` | integer | `3` | Attempts allowed per window, then it escalates. Range `1..=10` |
| `sim_drop_window_sec` | integer | `3600` | The rolling window for `sim_drop_max_attempts`. Range `60..=86400` |
| `sim_drop_backoff_sec` | integer | `60` | Gap before the next attempt; doubles per failed attempt, capped at the window. Range `5..=3600` |
| `sim_drop_idle_wait_sec` | integer | `120` | Seconds a call in progress may defer an attempt before it is skipped. Range `0..=1800` |
| `supervisor_pcscf_probe` | boolean | `false` | Every steady-state tick (30s on strongSwan) the line supervisor opens and closes a TCP connection from the line's namespace to the P-CSCF's unprotected SIP port, and rebuilds the tunnel after ~90s of failures, choosing a reachable pool sibling on the way. Off by default ([#120](https://github.com/selvakn/gsm-sip-bridge/issues/120)): no handset does this, and the replacements (per-tick route check, rebuild when the agent has marked every P-CSCF, tuned DPD) cover what it caught. Turn it on for a single-P-CSCF carrier where you want the faster ~97s detection of a dead P-CSCF instead of the agent's ~115s + poll, or to get the previous behaviour exactly. Both engines. `gsm-sip-bridge config --shell-env` exports it as `SUPERVISOR_PCSCF_PROBE`. Per deployment, not per line; takes effect when the container is recreated |
| `gm_options_keepalive` | boolean | `false` | Send a SIP OPTIONS to the P-CSCF every 120s on an idle Gm connection and treat an unanswered one as a dead connection (rebuild the transport, then re-register). Off by default ([#164](https://github.com/selvakn/gsm-sip-bridge/issues/164)): SIP requires a UE to answer OPTIONS, not to send it on a timer, and the bridge advertises no Via `keep` (RFC 6223), so no negotiated keepalive is owed. Off, the reg-event SUBSCRIBE confirm probe, a failed send, the repair ladder, the registration renewal and an incoming call still find a dead connection, but later than the ~130s bound the timer gave, and `gm_connection: up` then means "no failure seen", not "recently verified". Turn it on for a single-P-CSCF carrier where you want the faster detection. Applies to VoWiFi and VoLTE lines. Per deployment, not per line; takes effect when the container is recreated |
| `amr_passthrough` | boolean | `false` | Forward AMR audio between the carrier and an AMR-capable client without decoding it. Inbound VoWiFi and VoLTE calls only; applies to every line. A call is forwarded only when the carrier leg and the client leg both settled on AMR-WB (or both AMR-NB) with compatible parameters; every other call is transcoded exactly as before, and no call ever fails because of this decision. Needs a client or SIP server that passes AMR through (the built-in `[sip_server]` does; stock Asterisk does not). Outbound calls are never forwarded. The path each call took is in `vowifi-status` recent calls (`media_path`) and in the `media path decided` log line. Per deployment; takes effect when the container is recreated |
| `amr_mode_set` | string | `"strict"` | What `amr_passthrough` does when the carrier's AMR `mode-set` is narrower than the phone's answer (Jio always offers `mode-set=0,1,2,3`; phones usually answer unrestricted). `strict`: transcode the call (`media_path=transcoded:mode_set`). `relax`: forward it anyway, clamp the codec mode request sent to the phone into the carrier's set, and count phone frames outside the set (they are still sent). `relax_drop`: as `relax`, but drop those frames. The counts are in the `mode-set guard summary` log line at the end of the call. Only read when `amr_passthrough = true`; takes effect when the container is recreated |
| `amr_client_rtp_latch` | boolean | `false` | What `amr_passthrough` does with a phone behind NAT, whose RTP arrives from an address other than the one in its SDP. Off: only the advertised address is heard, so such a phone's audio is dropped (the caller hears nothing). On: the first well-formed RTP packet of the negotiated payload type from another address re-points the call at its sender, and only until a packet has been heard from the advertised address; a phone that renegotiates its address can be followed again. Off by default because the strict check is what stops another host on the network from injecting audio or digits into the carrier call. A `media path` is unaffected; the log line `client RTP arrives from an address other than its SDP's` marks each latch. Only read when `amr_passthrough = true`; takes effect when the container is recreated |
| `keepalive_interval_sec` | integer | `30` | Interval for the idle-tunnel keepalive; used only when `idle_keepalive = true`. Range `1..=3600`, checked either way |
| `dpd_delay_sec` | integer | `120` | strongSwan engine only. Seconds with nothing received from the ePDG (inbound ESP included) before charon sends a dead-peer-detection request; `0` turns charon-initiated DPD off (the line still answers the ePDG's own). `0` or `10..=3600`. 120s is the Android IWLAN default. It was a fixed 30s until [#120](https://github.com/selvakn/gsm-sip-bridge/issues/120): with nothing else arriving, one DPD exchange every 30s gave the ePDG many chances to ignore one, and charon then tore down a working tunnel. Takes effect only with `supervisor_pcscf_probe` off, the default: that probe's traffic keeps DPD from ever firing. Ignored by the swu engine. Per deployment, not per line; takes effect when the container is recreated |
| `underlay_guard` | boolean | `true` | strongSwan engine only. While the path from this host to a line's ePDG is down, the supervisor holds back the recoveries that are only inferred from the ePDG being unreachable: tearing the tunnel down for an unreachable or exhausted P-CSCF, a missing or stuck CHILD_SA, a stuck rekey or a stuck half-open IKE_SA, restarting the IMS agent for any of those, and re-initiating a lost IKE_SA beyond one attempt. The path counts as down when `ip route get` finds no route to the ePDG (confirmed on two checks at least 10s apart), or when the ePDG has left at least two retransmits unanswered with nothing received from it; one liveness check (a DPD, sent on demand) settles a doubt before any such recovery. A dead charon, a broken vici socket, a vanished tunnel interface and a missing namespace default route are never held. A hold ends as soon as the path returns, and at most 15 minutes after it began. `vowifi-status` shows it as `uplink:`, and the metrics `gsm_sip_bridge_vowifi_uplink_*` count it. `false` restores the previous behaviour; the half-open IKE_SA handling (a `CONNECTING` IKE_SA is left to charon while the ePDG keeps answering, and rebuilt on another ePDG address after 200s with nothing from it) always applies. Ignored by the swu engine. Per deployment, not per line; takes effect when the container is recreated |
| `epdg_msgid_reset_rekey` | boolean | `false` | strongSwan engine only. When charon logs that the ePDG sent a request numbered 0 on a live IKE_SA (`received message ID 0, expected N, ignored`), ask charon for an IKE rekey of that IKE_SA at once, so the ePDG does not drop it about 40s later and leave the line down for some 4 minutes. A completed rekey keeps the CHILD_SAs, the tunnel address and the registration; one that does not complete within 30s is logged and the ordinary recovery follows. The charon log is followed every 2s while it is on. Off by default (an experiment); see [operations](operations.md#an-epdg-that-restarts-its-ike-message-ids-strongswan-engine). Ignored by the swu engine. Per deployment, not per line; takes effect when the container is recreated |
| `reg_rejected_cooldown_sec` | integer | `1800` | How long a reg-event NOTIFY reporting this line's registration `rejected` holds it off before one more attempt (specs/089, TS 24.229 §5.1.1.7). The network's own `retry-after` wins when it is longer. The cooldown never counts against the renewal-failure budget, so a network that keeps rejecting the line does not restart the agent; `vowifi-status` shows it as `rejection_cooldown`. Accepted range `60..=86400` — the floor stops a short value from turning a rejection into a re-registration loop. Overridable per `[[vowifi.line]]`; `[volte]` inherits it when its own key is unset |
| `sms_rp_ack_timeout_sec` | integer | `180` | How long an SMS part this line sends waits for the service centre's RP-ACK once the network has accepted its `MESSAGE` (2xx), before the part is sent again. Longer than TR1M (45 s), which still bounds the wait for the SIP answer itself: the service centre already has the part, and a copy resent after it delivered the first reaches the recipient twice, because TP-RD only stops a duplicate it still holds. A live service centre has answered 52 s after its `202`. A late RP-ACK to an earlier attempt still confirms the part. `30..=3600` |
| `call_waiting` | bool | `false` | Call waiting (specs/166): while a line has one answered call, a second carrier call rings the phone/PBX as a separate, waiting call (`180` with `Alert-Info: <urn:alert:service:call-waiting>`), and a dial-out may use the line's second slot when no line is idle. At most two calls per line; a third is refused `486 Busy Here`. Off keeps one call per line. The phone/PBX does its own hold, swap and three-way mix. Overridable per `[[vowifi.line]]`; `[volte]` inherits it when its own key is unset |
| `propagate_hold` | bool | `true` | Pass a hold from the phone/PBX on to the carrier as a hold re-INVITE in the same direction (`sendonly` keeps the PBX's hold music flowing to the far party, `inactive` stops both), and resume it with the phone (specs/166). Applies to every IMS call, whether or not `call_waiting` is on. Off keeps a phone hold local. Overridable per `[[vowifi.line]]`; `[volte]` inherits it when unset |
| `tunnel_engine` | enum | `strongswan` | `strongswan` or `swu` (specs/012-strongswan-epdg). **`swu` requires the full image** (`ghcr.io/selvakn/gsm-sip-bridge:<version>-swu`): the default slim image ships without the SWu/Python engine and fails fast at startup if this is set to `swu` (specs/033-slim-optional-swu-image) |
| `tunnel_address_family` | enum | `dual` | Which inner address families each line's ePDG tunnel requests (`vips`) and carries (`remote_ts`), specs/092. `dual` requests both, exactly as every earlier release did; `ipv4` and `ipv6` request only their own family. Set `ipv4` for an ePDG that assigns only an IPv4 inner address and then rejects every hourly CHILD_SA rekey with `INVALID_SELECTORS` (#107): the charon log shows `CREATE_CHILD_SA response` carrying `N(INVAL_SEL)`, and about once an hour the supervisor logs `rekey overdue (... last rejection N(INVAL_SEL))` and rebuilds the tunnel before the old CHILD_SA expires (recovery `ChildSaRekeyStuck`, a few seconds without service each time; see [observability.md](observability.md)). A `dual` line logs a hint pointing at this key when that happens. Go back to `dual` if the carrier starts assigning an IPv6 inner address; `ipv6` on an IPv4-only carrier leaves the line without an address or P-CSCF. P-CSCFs of an excluded family are ignored. Strongswan engine only: `swu` always negotiates both families and refuses any other value. Takes effect when the container is recreated. Overridable per `[[vowifi.line]]` |
| `vpcd_host` | string | `127.0.0.1` | pcscd's vpcd virtual reader host (strongswan engine) |
| `vpcd_port` | integer | 15963 | Base TCP port pcscd's shared vpcd reader listens on — one reader serves every line, at `base + line-index`. Unlike the other per-line fields, this **is** a genuine config key: keep the base **below** the kernel's ephemeral range (`net.ipv4.ip_local_port_range`, 32768-60999 by default) — see [operations.md](operations.md#vowifi-no-smart-card-reader--vpcd-connection-refused) |
| `pcscd` | enum | `auto` | Who runs the pcscd smart-card daemon (strongswan engine). `managed`: the bridge starts its own, as every earlier release did; the only option in the Docker image. `external`: use the host's pcscd (e.g. systemd's `pcscd.socket`), for card-reader and modem-backed lines alike: the bridge writes `/etc/reader.conf.d/vpcd`, and the host's pcscd loads the vpcd reader a modem-backed line needs from it. Startup fails if nothing answers on `/run/pcscd/pcscd.comm` within about 10 s, or if a modem-backed line needs the vpcd reader and its port does not answer within about 10 s. pcscd loads that file only when it starts, so a host pcscd already running before the bridge first wrote it needs one `systemctl restart pcscd.service`. The host's pcscd uses the distribution's vpcd driver, which has 2 slots: at most 2 modem-backed lines (card-reader lines take none). Startup fails if a modem-backed line's vpcd port does not answer. While the host's pcscd is used, the bridge holds a PC/SC context open so that a socket-activated pcscd does not auto-exit. `auto`: `external` when something already accepts connections on that socket, otherwise `managed`. Two pcscd instances cannot share one host — set `external` (or stop the host's `pcscd.socket`) when running the binary directly on a host that has its own. See [omnikey-pcsc-vowifi.md](omnikey-pcsc-vowifi.md#running-on-a-host-with-its-own-pcscd) |
| `max_lines` | integer | 8 | Upper bound on concurrently supported VoWiFi lines (specs/013-multi-card-vowifi FR-016); modems discovered beyond this count are reported and skipped |

#### `[[vowifi.line]]`

Optional array of tables — omit entirely for full auto-discovery (every
SIM-ready modem becomes its own line, network identity auto-derived from the
SIM). Add one entry per line to pin it to a specific modem and/or fix its
network identity. Every field is optional except the matcher.

| Key | Type | Default | Description |
|---|---|---|---|
| `modem_serial` | string | none | Match a modem by its USB hardware serial (preferred — survives device-path changes) |
| `modem_port` | string | none | Match (or pin) a modem by its AT serial device path directly |
| `mcc` | string | unset (auto-derive) | This line's home network MCC. Must be set together with `mnc` |
| `mnc` | string | unset (auto-derive) | This line's home network MNC, zero-padded to 3 digits |
| `imsi_override` | string | unset (read via AT+CIMI) | Diagnostic escape hatch: use this IMSI instead of reading it from the SIM |
| `imei_override` | string | unset (read via AT+CGSN, or auto-generated for a `pcsc_reader` line) | Diagnostic escape hatch: use this IMEI instead of reading it from the modem |
| `msisdn` | string | none | This line's phone number, shown in its alert notifications (specs/034-alert-identity). For `modem_serial` or PC/SC entries, it also takes priority over the IMS-learned number in the web UI; `modem_port`-only entries use the learned number there |
| `did` | string | none | This line's DID (specs/168-line-did): an optional leading `+`, then digits. An inbound call reaches the PBX with it as the Request-URI user, ahead of `[bridge].sip_destination`, so the PBX can route each line's calls separately. A dial-out whose caller ID (the `From` user) is this DID is placed on this line; see [Choosing the line by DID](operations.md#choosing-the-line-by-did). Several lines may share one DID. Ignored in SIP server mode |
| `sim_drop_recovery` | bool | inherits `[vowifi].sim_drop_recovery` | Turns SIM-drop recovery on or off for this line, whichever the global value is. No effect on a `pcsc_reader` line (no modem to cycle) |
| `reg_rejected_cooldown_sec` | integer | inherits `[vowifi].reg_rejected_cooldown_sec` | This line's reg-event `rejected` cooldown, `60..=86400` |
| `call_waiting` | bool | inherits `[vowifi].call_waiting` | This line's call-waiting setting |
| `propagate_hold` | bool | inherits `[vowifi].propagate_hold` | This line's hold-propagation setting |
| `tunnel_address_family` | enum | inherits `[vowifi].tunnel_address_family` | This line's tunnel address family: `dual`, `ipv4` or `ipv6`. Each line renders only its own value, so one line can run `ipv4` while the others stay `dual` |
| `pcsc_reader` | bool | `false` | This line's SIM comes from a physical PC/SC reader (e.g. OmniKey AG 3x21) instead of a modem (specs/023-omnikey-pcsc-vowifi) — see [docs/omnikey-pcsc-vowifi.md](omnikey-pcsc-vowifi.md). `imsi_override` becomes mandatory — not because the IMSI is unreadable (it is read from `EF_IMSI` over PC/SC) but because it names which reader's card this line owns, which must be known before any card session exists; run `gsm-sip-bridge pcsc-list` to see every attached reader's card (IMSI, MCC/MNC, carrier) before writing this in. `mcc`/`mnc` stay optional and auto-derive from the card's own `EF_IMSI`/`EF_AD` via `vowifi-plmn --pcsc-imsi`; pin them only for a card whose `EF_AD` omits the MNC-length byte, which fails at startup saying so. `imei_override` stays optional — left unset, a stable, Luhn-valid IMEI is auto-generated from the line's IMSI (an IMEI is a device identity, genuinely not on the card). Requires `[vowifi].tunnel_engine = "strongswan"` (the default); the `swu` engine has no PC/SC support and refuses to start with this set |

**SMS delivery** (specs/038-reliable-sms-delivery): a VoWiFi registration
advertises voice capability, not messaging — the carrier can and does deliver
some texts into the line's own modem storage instead of as an IMS `MESSAGE`.
For any line with a real modem (`pcsc_reader = false`), that storage is now
swept every ~20s regardless of `[cs].enabled`, so nothing sent through the
classic cellular bearer is left unread. A `pcsc_reader` line has no modem to
sweep — its SIM sits in the reader with no cellular attach at all, so its SMS
delivery is over the IMS registration only.

### `[volte]`

Host-side IMS over LTE (specs/015-volte-host-ims) — the bridge runs its OWN IMS
registration over an LTE IMS PDN, instead of delegating to the modem's internal
IMS stack. **Do not enable this alongside `[vowifi]` on the same SIM** — both
register the same IMPU with the same IMEI-derived `+sip.instance`, so the network
tears one binding down (the supervisor refuses to start with both enabled).

Enabling it always bridges: incoming calls are answered over LTE and handed to
the PBX (`[sip]`) or the SIP server (`[sip_server]`), specs/017-volte-inbound-bridge.
There is no registration-only mode, the same as `[vowifi]`. Every bridged card
becomes **exclusive** to this service, and the circuit-switched daemon's SIP
side stands down for the whole container while VoLTE runs.

Like `[vowifi]`, auto-discovers every SIM-ready modem as its own line by default
(specs/018-volte-multi-modem), each with sane defaults — `cid` 3, `apn` `"ims"`,
P-CSCF auto-discovered. Line-specific settings live only in `[[volte.line]]`.
Each line runs in its own network namespace/veth pair (specs/020-volte-line-netns)
— the same isolation `[vowifi]` lines get — so its IMS traffic can only leave
through its own LTE interface, never through another uplink on the host (#165).
Just as with `[vowifi]`'s equivalent fields, this is pure internal
infrastructure with no config knob at all.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Master switch. Off by default; the `volte-*` subcommands work without it as diagnostics |
| `max_lines` | integer | 8 | Upper bound on auto-discovered LTE lines (specs/018-volte-multi-modem). A single PBX registration serves every line, exactly as the VoWiFi path does |
| `pcscf_source_path` | string | `/tmp/pcscf-0` | Which VoWiFi line's captured P-CSCF to borrow over LTE. Names **one specific line** — `[vowifi].pcscf_source_path` is a base with the line index appended, and each line's address comes from its own carrier, so there is no single "the" address to pick up. Change the suffix to use a different line |
| `register_request_uri` | enum | `home-domain` | Same meaning and accepted values as `[vowifi]`'s field above — the LTE access reaches the same P-CSCF as VoWiFi, over a different bearer, so the same Jio loop-detection rejection applies here too. Confirmed working on Jio (required) and Vodafone (verified harmless). Set `pcscf` for a deployment that needs the old literal-address form |
| `respond_on_client` | boolean | `true` | Same meaning as `[vowifi]`'s field above — this path installs its own Gm IPsec SAs just like the ePDG one, so Jio's refusal of responses sent from `port_us` applies here too. Unlike `[vowifi]`, defaults on: confirmed required on Jio and harmless on Vodafone. Set `false` for a carrier proven to need RFC 3261 §18.2.2's normal behaviour instead |
| `sms_delivery_report` | boolean | inherits `[vowifi].sms_delivery_report` | Same meaning as `[vowifi]`'s field above — SMS-over-IP's RP-layer acknowledgement is the same TS 24.341 procedure regardless of access. Settable independently, but **when this key is absent it inherits `[vowifi]`'s value** rather than defaulting to `true` on its own — a config that set `[vowifi].sms_delivery_report` before `[volte]` had this key already relied on it governing VoLTE too (both paths share one dispatcher), so an upgrade must not silently flip VoLTE's behaviour back. A VoLTE-only deployment with no `[vowifi]` section gets `true`, `[vowifi]`'s own default |
| `sms_report_pcscf_route` | boolean | inherits `[vowifi].sms_report_pcscf_route` | Same meaning as `[vowifi]`'s field above. Inherits `[vowifi]`'s value when absent, settable independently |
| `respect_caller_privacy` | boolean | inherits `[vowifi].respect_caller_privacy` | Same meaning as `[vowifi]`'s field above — the RFC 3325 `Privacy` header is a SIP/IMS-layer signal, not an access one. Inherits `[vowifi]`'s value when absent, settable independently, for the same upgrade-compatibility reason as `sms_delivery_report` above |
| `reg_rejected_cooldown_sec` | integer | inherits `[vowifi].reg_rejected_cooldown_sec` | Same meaning as `[vowifi]`'s field above; `volte-status` shows it as `rejection_cooldown`. Inherits `[vowifi]`'s value when absent, `60..=86400` |
| `sms_rp_ack_timeout_sec` | integer | inherits `[vowifi].sms_rp_ack_timeout_sec` | Same meaning as `[vowifi]`'s field above. Inherits `[vowifi]`'s value when absent, `30..=3600`. Not settable per line, in `[[vowifi.line]]` or `[[volte.line]]` |
| `call_waiting` | bool | inherits `[vowifi].call_waiting` | Same meaning as `[vowifi]`'s field above. Inherits `[vowifi]`'s value when absent |
| `propagate_hold` | bool | inherits `[vowifi].propagate_hold` | Same meaning as `[vowifi]`'s field above. Inherits `[vowifi]`'s value when absent |

#### `[[volte.line]]`

Optional array of tables — omit entirely for full auto-discovery. Add one entry
per line to pin it to a specific modem and/or override its PDN/P-CSCF settings.
Every field is optional except the matcher.

| Key | Type | Default | Description |
|---|---|---|---|
| `modem_serial` | string | none | Match a modem by its USB hardware serial (preferred — survives device-path changes) |
| `modem_port` | string | none | Match (or pin) a modem by its AT serial device path directly |
| `cid` | integer | 3 | This line's PDP context id. Must not collide with the contexts the modem uses for general internet access |
| `apn` | string | `ims` | This line's APN |
| `pcscf` | string | unset (auto-discover) | This line's explicit P-CSCF address. Unset falls back to `pcscf_source_path`, then on-modem discovery — which does not work on every carrier |
| `iface` | string | unset (auto-detect) | Host data interface bound to this line's IMS PDN. Unset auto-detects from the modem's own USB device |
| `msisdn` | string | none | This line's own MSISDN, advertised in the P-Preferred-Identity. With `modem_serial`, it also takes priority over the IMS-learned number in the web UI; `modem_port`-only entries use the learned number there |
| `did` | string | none | This line's DID (specs/168-line-did): an optional leading `+`, then digits. An inbound call reaches the PBX with it as the Request-URI user, ahead of `[bridge].sip_destination`, so the PBX can route each line's calls separately. A dial-out whose caller ID (the `From` user) is this DID is placed on this line; see [Choosing the line by DID](operations.md#choosing-the-line-by-did). Several lines may share one DID. Ignored in SIP server mode |
| `reg_rejected_cooldown_sec` | integer | inherits `[volte].reg_rejected_cooldown_sec` | This line's reg-event `rejected` cooldown, `60..=86400` |
| `call_waiting` | bool | inherits `[volte].call_waiting` | This line's call-waiting setting |
| `propagate_hold` | bool | inherits `[volte].propagate_hold` | This line's hold-propagation setting |

### `[sip_server]`

The bridge acts as the SIP **server** — IP phones REGISTER directly to it and
inbound calls ring a registered phone — instead of registering to an external
PBX (specs/024-sip-server-mode). For small deployments with no telephone system
to point at. Off by default.

Inbound only by default: a phone cannot dial out through the mobile network,
and such an attempt is refused with `403`, unless `[outbound]` below is also
enabled. Exactly one account rings inbound calls; others may register but are
never called for those.

Enabling this changes what `[sip]` means. `server`, `username` and `password`
describe a PBX that does not exist in this mode, so they become **errors**
rather than requirements — as does `[bridge].sip_destination`, since the
destination is `ring_aor`. `[sip].transport` must be `udp`.

`listen_port` and `[sip].local_port` are two separate SIP endpoints and cannot
share one UDP port. Both default to 5060, so enabling this mode without moving
`[sip].local_port` is a startup error naming the fix — leave `listen_port` at
5060 for the phones and set `[sip].local_port = 5062`.

`listen_port` also cannot be one the VoWiFi or VoLTE telephony side already
holds — 5072 with `[vowifi].enabled`, or 5073 and the per-line loopback span
`5074..5074+4×[volte].max_lines` with `[volte].enabled`.
Those are fixed internal constants an operator cannot move, so the error says to
move `listen_port` instead. They are only reserved when the subsystem that owns
them is actually running, so a deployment with neither may use them freely.

Enabling `[vowifi]` and VoLTE inbound bridging *together* with this mode is
refused: both telephony sides would host a registrar on one port and only one
could bind it, leaving the other's calls nowhere to go.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Master switch. Off by default |
| `listen_addr` | string | `0.0.0.0` | Address the registrar binds. Must be an IP address, not a hostname |
| `listen_port` | integer | 5060 | Port IP phones register to. Must differ from `[sip].local_port` |
| `realm` | string | `gsm-sip-bridge` | Digest authentication realm, shown in the handset's credential prompt |
| `ring_aor` | string | none (required) | Which account inbound calls ring. Must match one `[[sip_server.account]]` username, or startup fails — otherwise the mode would start cleanly and silently never ring |
| `min_expires` | integer | 60 | Shortest registration lifetime granted, in seconds. A phone asking for less gets `423 Interval Too Brief` |
| `max_expires` | integer | 3600 | Longest registration lifetime granted, in seconds. A longer request is clamped, and the granted value reported back |
| `nonce_lifetime_sec` | integer | 120 | How long an authentication challenge stays valid. After this a phone is asked to retry, silently, without prompting a human |

#### `[[sip_server.account]]`

Array of tables — one per IP phone the registrar will accept. At least one entry
is required when the mode is enabled. Usernames must be unique.

| Key | Type | Default | Description |
|---|---|---|---|
| `username` | string | none (required) | The account name the phone authenticates as |
| `password` | string | none (required) | The account's password. Supports `env:VAR` indirection and is redacted from logs |

### `[outbound]`

Lets a call originating on the SIP side — a PBX-sent `INVITE`, or a phone
registered in `[sip_server]` mode — be placed out over the mobile network on
whichever configured SIM is idle (specs/025-outbound-calling). Off by
default. Reverses `[sip_server]`'s inbound-only restriction: with this
enabled, any currently registered phone may also dial out, not only
`ring_aor`.

The destination number is dialed exactly as given, on any idle line
(circuit-switched, VoWiFi, or VoLTE), with no preference between them and no
allow-list — restricting who may reach the bridge and what they may dial is
left entirely to the PBX's dial plan, network access controls, and
`[sip_server]` account credentials.

On VoWiFi and VoLTE lines a PBX can choose the line: when the dial-out's
caller ID is a line's `did`, only the lines with that DID are tried. See
[Choosing the line by DID](operations.md#choosing-the-line-by-did). Not in SIP
server mode: a registered handset's dial-out can use any line, whatever its
account name.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Master switch. Off by default |
| `sip_server_dial_mode` | string | `"proxy"` | How a phone registered in `[sip_server]` mode reaches the dial-out account. `"proxy"`: the registrar relays the phone's `INVITE` itself (no Record-Route — once answered, BYE and media go directly between phone and bridge); works with every handset, including PJSIP-based softphones such as Telephone.app that treat a `302` as a failed call. `"redirect"`: the registrar answers `302 Moved Temporarily` and the phone must re-`INVITE` the dial-out port (`[sip].local_port`) — only for handsets known to follow redirects. Ignored in PBX trunk mode |

### `[discovery]`

Serial-port discovery controls (specs/030-bad-port-isolation). A specific
misbehaving USB serial interface can hang the kernel `option` driver on any
operation — even a bare open — in a way no userspace read-timeout can break.
Left unhandled, probing such a port during the startup/rescan scan wedges the
*whole* daemon. Discovery bounds each individual port probe: a port that does
not respond within `probe_timeout_ms` is abandoned and the scan moves on, and a
port that times out three times in a row is quarantined in memory for the rest
of the process's life (logged once, at `WARN`, when it crosses that threshold).
Both apply with the defaults below; the section is optional and, when absent,
discovery behaves exactly as before this feature.

`excluded_ports` is the operator escape hatch for a *known*-bad port: a listed
port is never opened or probed at all. Each entry is either an exact device
path (`/dev/ttyUSB1`) or a USB-topology fragment (`5-1.2.1.2:1.1`). Topology
fragments are matched by exact-equality or a boundary-aligned leading prefix —
so a full interface fragment excludes just that interface, while a coarser
device fragment (`5-1.2.1.2`) excludes every interface on that device — and,
unlike device paths, they survive replug/reboot (where `ttyUSB` numbering
changes). Prefer the topology form. The abandon-on-timeout log line prints the
port's interface path so it can be copied straight into this list.

| Key | Type | Default | Description |
|---|---|---|---|
| `excluded_ports` | array of strings | `[]` | Ports never to open/probe. Exact `/dev/ttyUSB*` paths or USB-topology fragments (exact or whole-device prefix) |
| `probe_timeout_ms` | integer (ms) | `5000` | Per-port probe abandon budget. Covers the SIM read (open + `AT+CPIN?` + `AT+CIMI`), so it is 5s, not just an open's worth. Values below `1000` are clamped up (a lower value would abandon every port and quarantine all modems) |

## Cellular-internet sidecar (container env — not `config.toml`)

For deployments where one cellular card serves **both** internet and VoWiFi
calls, internet is provided by a separate, opt-in sidecar container
(specs/032-cellular-internet-sidecar), not by the bridge. It is **not**
configured in `config.toml` — these are container environment variables set in
`docker/.env` (see `.env.example`) and consumed only when you start the stack
with the `docker/docker-compose.cellular-internet.yml` overlay. The bridge waits
for the sidecar's internet-reachable healthcheck before it starts. Full runbook:
[`docs/ec20-internet-plus-vowifi.md`](ec20-internet-plus-vowifi.md).

| Env var | Default | Description |
|---|---|---|
| `INTERNET_APN` | *(required)* | Carrier **internet** APN (never an IMS APN); no default is dialed |
| `INTERNET_QMI_DEV` | `/dev/cdc-wdm0` | QMI control device; QMI-only keeps the modem's AT port free for the bridge's `AT+CSIM` |
| `INTERNET_PROBE_HOST` | `one.one.one.one` | Hostname the DNS readiness probe resolves |
| `INTERNET_PROBE_RESOLVER` | `1.1.1.1` | Resolver queried; override where the carrier blocks the default |

## Examples

### Single-card development

```toml
[sip]
server = "127.0.0.1"
port = 5060
username = "test"
password = "test"
transport = "udp"

[sms]
enabled = false
```

### Production multi-card with TLS

```toml
[sip]
server = "pbx.example.com"
port = 5061
username = "gsm-bridge"
password = "env:SIP_PASSWORD"
transport = "tls"
tls_verify = "strict"
display_name = "GSM Bridge"
# Only needed when phones/PBX reach this bridge over a routed network
# (e.g. Tailscale) rather than the same LAN segment:
# public_addr = "100.111.26.23"
# codecs = ["AMR-WB", "OPUS", "G722", "PCMU"]   # VoWiFi/VoLTE phone-facing order
# amr_octet_align = true                        # offer AMR octet-aligned (most phones need it)
# reject_statuses = [403]                       # PBX that rejects with a bare 403 and no Q.850 Reason

[bridge]
sip_destination = ""
sip_dial_timeout_sec = 30

[sms]
enabled = true
discord_webhook_url = "env:DISCORD_WEBHOOK_URL"
db_path = "/data/store.db"

[metrics]
port = 9091

[modules]
retry_interval_sec = 30
max_concurrent = 8

[resilience]
initial_backoff_sec = 5
max_backoff_sec = 120
max_retries = 10
network_loss_timeout_sec = 60
network_poll_interval_sec = 30

[control]
socket_path = "/run/gsm-sip-bridge/control.sock"
```
