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
2. Start the captures **inside the line's namespace**, before the call. The carrier's RTP is in plaintext only there. In the host namespace, `tcpdump -i any` sees the PBX leg and the encrypted ESP, but not the relay's output toward the carrier. The PBX leg carries the PBX's own events, which are already marked, so they prove nothing about the relay.

   For VoWiFi line `N`, the namespace is `imsN`. The carrier leg is the XFRM tunnel `tun23-N`, and the PBX leg is `veth-imsN`. List the interfaces with `sudo ip -n imsN -br link`. For a VoLTE line, the namespace is `volteN`, and the carrier leg is the modem interface moved into it. This is how the 2026-12-08 check (T007) ran on line 2:

   ```bash
   mkdir -p tmp/dtmf
   sudo timeout 900 ip netns exec ims1 tcpdump -i tun23-1 -n -U -s 0 -w tmp/dtmf/carrier.pcap udp &
   sudo timeout 900 ip netns exec ims1 tcpdump -i veth-ims1 -n -U -s 0 -w tmp/dtmf/pbx.pcap udp &
   ```

   If the bridge runs in a container, the named namespace exists only inside it (`docker exec <container> ip netns list`), and the image has no `tcpdump`. Enter the namespace from the host through the line's agent process instead:

   ```bash
   pid=$(pgrep -f 'vowifi-ims-agent --line 1$')
   sudo nsenter --net=/proc/$pid/ns/net tcpdump -i tun23-1 -n -U -s 0 -w tmp/dtmf/carrier.pcap udp
   ```

3. Call `608`, type the code, and note whether the IVR accepts it.
4. In `carrier.pcap`, filter on the `telephone-event` payload type the carrier agreed (105 on the 2026-12-08 calls). Each keypress starts with one packet with `M=1`, and its repeats and end packets have `M=0`. `pbx.pcap` shows what the PBX sent, for comparison.
5. Check the agent log for one `forwarding a DTMF keypress` line per keypress:

   ```bash
   grep -a 'forwarding a DTMF keypress' /tmp/ims-agent-1.out | tail
   ```

Record the result in `tasks.md` T007.
