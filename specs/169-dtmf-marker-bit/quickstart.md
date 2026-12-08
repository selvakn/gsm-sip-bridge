# Quickstart: Verify the DTMF Marker Bit

## Unit test

```bash
cd gsm-sip-bridge
CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
  PJSUA_SYS_STATIC=1 PKG_CONFIG_PATH=/usr/local/lib/pkgconfig \
  cargo test -j 2 --lib dtmf_events_are_forwarded -- --test-threads=2
```

## Live check (spec SC-002)

1. Deploy a binary built from this branch on a host with a transcoded VoWiFi or VoLTE line (`transcoding=true` in `outbound: call placed and bridged`).
2. While calling the carrier IVR, capture the carrier media leg on the host:

   ```bash
   sudo tcpdump -i any -n -w ./tmp/dtmf-608.pcap udp
   ```

3. Call `608`, type the code, and note whether the IVR accepts it.
4. In the capture, filter on the agreed `telephone-event` payload type (105 on the 2026-12-08 calls). Each keypress starts with one packet with `M=1`; its repeats and end packets have `M=0`.
5. Check the agent log for one `forwarding a DTMF keypress` line per keypress:

   ```bash
   grep -a 'forwarding a DTMF keypress' /tmp/ims-agent-1.out | tail
   ```

Record the result in `tasks.md` T007.
