# Quickstart: verifying line DIDs

## Tests

```bash
make format && make lint && make test
```

On the test host, cap parallelism (see memory: test build limits):

```bash
CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2 NEXTEST_TEST_THREADS=2 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 PJSUA_SYS_STATIC=1 PKG_CONFIG_PATH=/usr/local/lib/pkgconfig make test
```

Focused:

```bash
cd gsm-sip-bridge && cargo test --lib -- did
cd gsm-sip-bridge && cargo test --test test_webui_overview
```

## Configuration check without hardware

A config with `did` must load with the new binary and be refused by an older one. The secrets only need to be non-empty:

```bash
SIP_PASSWORD=dummy WEBUI_PASSWORD=dummy target/release/gsm-sip-bridge --config config.toml config vowifi-shell-env >/dev/null && echo ok
```

An older binary prints `unknown config keys in config.toml: vowifi.line.did`.

## Live check

**Deploy the binary before the config.** A running older supervisor restarts its children with the new config, and they refuse it.

1. Give two lines different DIDs, for example `did = "901"` on the modem line and `did = "902"` on the card-reader line. A modem without a USB serial (USB/IP) is matched with `modem_port`.
2. In FreePBX:
   - one inbound route per DID (`901`, `902`), each to a different destination;
   - an extension or outbound route with Outbound CID / Route CID `901`, another with `902`.
3. Restart the service. The line table (`/tmp/gsm-sip-bridge-lines.json`) shows each line's `did`.
4. **Inbound** (SC-001): call each line from an outside phone. The SIP agent logs `placed and paired both legs … dest=sip:<did>@<pbx>`, and the PBX routes each to its own destination.
5. **Outbound** (SC-002): dial out with each CID. The SIP agent logs `outbound: the caller ID is a line's DID; trying only the lines with it caller_id="<did>" lines=1`, then `outbound call placed … card_id=<that line>`.
6. **Fallback** (FR-007): dial out with a CID that is no line's DID. No `caller ID is a line's DID` line; the first idle line carries it.
7. **Busy** (FR-008): with the DID's line busy and call waiting off, dial out with that DID again. The PBX receives `503`, and with a second trunk on the route, FreePBX tries it. With every line busy and no DID, the PBX also receives `503`.
8. **Web UI** (SC-005): each line's tile shows a **DID** row with the full value.

Record times, the build and scrubbed log lines in `live-verification.md`. Never record a real subscriber number, IMSI or IMEI.
