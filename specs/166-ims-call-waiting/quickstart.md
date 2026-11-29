# Quickstart: verifying call waiting and hold propagation

## Automated

```bash
make format && make lint && make test
# Agent B's PJSIP paths and the transcoder are not built by `make test`:
cargo test -p gsm-sip-bridge --features pjsip-linked,amr-linked --lib vowifi:: ims::
```

Use a dedicated `CARGO_TARGET_DIR` in this worktree. The shared target dir can run another branch's build (memory: shared-target-dir-worktree-clobber).

## Live (SC-001, SC-003, SC-006)

Rigs: the Jio Pi (VoWiFi, real inbound and outbound) and the local Vodafone rig (VoWiFi; host-side VoLTE only where it registers, see the 403-6037 note). You need a phone or softphone behind the bridge that has its own call waiting, hold and swap (any desk phone; Linphone works), and two other handsets: caller A and caller B.

1. Config on the line under test:

   ```toml
   [[vowifi.line]]
   # ...
   call_waiting = true
   ```

   Recreate the container. Do not just restart it (memory: switching-transports-recreate-container).

2. **Incoming waiting call (US1).** A calls the line, and the phone answers. B calls the line.
   - The phone shows a second incoming call. B hears ringback.
   - Agent A's log has `offering a waiting call` with B's Call-ID. The SIP trace (`/tmp/ims-agent-<idx>.out`) has the `180` with `Alert-Info: <urn:alert:service:call-waiting>`.
   - A's audio carries on undisturbed.
3. **Answer, swap, end (US1, US3).** Answer B on the phone (the phone holds A). Swap five times. Then end B. Then end A.
   - Each swap logs `phone hold` and `sending hold re-INVITE` / `carrier accepted hold`. The trace shows a re-INVITE `sendonly` (or `inactive`) and a `200` with `ACK`.
   - Only the selected party hears the user, and the held party hears hold music if the phone or PBX sends it.
   - The web UI shows two rows on the line, with one marked held.
4. **Third call (FR-002).** With A and B up, a third handset calls. It gets busy (`486` in the trace).
5. **Second dial-out (US4).** With A up, dial a number from the phone. On a one-line install it goes out on the same line. With A up and every line full, the phone shows "busy", not "service unavailable".
6. **Hold on a single call (US2, `call_waiting` off).** Set `call_waiting = false`, recreate the container, and call in. Hold and resume from the phone. The carrier gets the re-INVITEs, and a second call gets `486` as before.
7. **Settings off (SC-004).** Set `call_waiting = false` and `propagate_hold = false`. Behaviour matches `main`, except a dial-out while every line is busy gets `486`.

Times in logs are local (IST on the Pi). Show them to the user in IST.
