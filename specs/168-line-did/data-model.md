# Data Model: A DID per VoWiFi/VoLTE Line

## Configuration

| Section | Key | Type | Default | Validation |
|---|---|---|---|---|
| `[[vowifi.line]]` | `did` | string | none | optional `+`, then 1–32 digits; error names `vowifi.line.did` |
| `[[volte.line]]` | `did` | string | none | optional `+`, then 1–32 digits; error names `volte.line.did` |

A `[[vowifi.line]]` entry is matched to a modem by `modem_serial` or `modem_port`, or is a `pcsc_reader` entry. Its `did` applies to whichever line that entry resolves to. An auto-discovered modem with no entry has no DID.

Example (placeholders):

```toml
[[vowifi.line]]
modem_port = "/dev/ttyUSB0"
did = "901"

[[vowifi.line]]
pcsc_reader = true
imsi_override = "404940123456789"
did = "+919000000001"
```

## The DID's path

```text
VoWiFi:  [[vowifi.line]].did → VowifiLineOverride.did → ResolvedLine.did
         → LineResolutionEntry.did (line table JSON, serde default)
         → RuntimeLine.did

VoLTE:   [[volte.line]].did → VolteLineOverride.did → ResolvedVolteLine.did
         → VolteLineManifestEntry.did: String (manifest JSON, serde default, "" = none)
         → BridgeLine.did → RuntimeLine.did

RuntimeLine.did ─┬→ inbound:  CallTarget::Pbx { line_did } → Request-URI user
                 ├→ outbound: lines_for_caller(lines, From user) → candidate lines
                 └→ report:   AgentDetails.did → ingest merge → LineView.did → web UI tile
```

## Entities

**`RuntimeLine.did: Option<String>`**: the line's DID as configured, `+` kept. `None` when the line has no `did` (an empty manifest string is mapped to `None`).

**`CallTarget::Pbx.line_did: &str`**: empty for no DID. Circuit-switched lines always pass `""`.

**`AgentDetails.did: Option<String>`**: omitted from the JSON when `None`. Every SIP agent listener reports it: the line's DID, or `""` when the line has none or the bridge runs in SIP server mode. Merged like `msisdn`: `""` replaces an earlier value, and a report without the field (an older agent) keeps the last value.

**`LineView.did: Option<String>`**: for IMS lines, the first non-empty DID among the line's agent reports; for circuit-switched lines, always `None`.

## Rules

**Inbound Request-URI user** (first non-empty wins, then a leading `+` is removed):

1. the line's `did`;
2. `[bridge].sip_destination`;
3. the line's own number: its entry's configured `msisdn`;
4. the caller's number.

**Dial-out candidates**:

- `caller` = `From` user, minus one leading `+`.
- `matched` = lines, in line order, whose `did` minus one leading `+` equals `caller`.
- `matched` non-empty → candidates = `matched`, `by_did` = true; else candidates = all lines, `by_did` = false.

**Dial-out refusal after line choice**:

| Outcome over the candidates | PBX trunk (with or without a DID) | SIP server mode (registered handset) |
|---|---|---|
| Every candidate busy (no free call-waiting slot) | `503 Service Unavailable` | `486 Busy Here` |
| No candidate up (`NoIdleLine`) | `503` | `503` |

Metric outcomes are unchanged: `refused_all_lines_busy`, `refused_no_idle_line`.
