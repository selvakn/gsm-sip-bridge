# Contract: the IMS agent's answer to a carrier UPDATE

The interface is SIP on the Gm leg. The carrier sends the `UPDATE`, and this table is the whole of what the bridge answers. Rows are checked top to bottom.

| # | UPDATE | Status | Headers beyond the RFC 3261 basics (Via/From/To/Call-ID/CSeq) | Call afterwards |
|---|---|---|---|---|
| 1 | Call-ID + both tags match no answered call, and Call-ID names the outbound call being set up | `405 Method Not Allowed` | `Allow: INVITE, ACK, CANCEL, BYE, OPTIONS, MESSAGE, NOTIFY` (unchanged) | n/a |
| 2 | Call-ID + both tags match no answered call (any other case, including no call up) | `481 Call/Transaction Does Not Exist` | none | every call unchanged |
| 3 | matches an answered call, has a body | `488 Not Acceptable Here` | `Warning` (as on a re-INVITE decline) | unchanged |
| 4 | matches, body-less, `Session-Expires` delta < 90 | `422 Session Interval Too Small` | `Min-SE: 90` | unchanged |
| 5 | matches, body-less, otherwise | `200 OK` | `Contact` (our UAS contact), `Allow` (`UAS_INVITE_ALLOW`), `Supported: timer, 100rel, replaces, path, gruu`, `P-Access-Network-Info`; plus `Session-Expires: <delta>;refresher=<uac\|uas>` when the request had a usable one, plus `Require: timer` when `refresher=uac` | session timer per data-model.md; remote target = the UPDATE's `Contact` |

Invariants:

- No row answers `405` to an `UPDATE` on an answered call (FR-008). Row 1 keeps today's answer for a call still being set up (FR-013).
- Row 5's headers are byte-identical to a `200 OK` to a carrier session-refresh re-INVITE with the same `Session-Expires` and `Supported`, except for the SDP body and `Content-Type` (FR-002).
- Row 3's `To` tag is the call's own. Row 2's is random, as for an unmatched `BYE`.

Example (the live Vodafone request from #250, numbers scrubbed):

```
UPDATE … CSeq: 2 UPDATE / Session-Expires: 7200;refresher=uac / Supported: timer / Content-Length: 0
→ SIP/2.0 200 OK
  Contact: <sip:+919000000000@[<ue-ipv6>]:…;transport=TCP>;…
  Allow: INVITE, ACK, CANCEL, BYE, OPTIONS, UPDATE, MESSAGE, NOTIFY
  Supported: timer, 100rel, replaces, path, gruu
  P-Access-Network-Info: …
  Session-Expires: 7200;refresher=uac
  Require: timer
```
