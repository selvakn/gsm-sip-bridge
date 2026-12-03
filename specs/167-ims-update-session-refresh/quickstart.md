# Quickstart: verifying the carrier UPDATE fix

## Tests

```bash
make format && make lint && make test
# focused:
cd gsm-sip-bridge && cargo test --lib ims::agent:: -- update
```

If another worktree has built into the shared target dir, set `CARGO_TARGET_DIR` (see memory: shared target-dir clobber).

## Live check: Vodafone (SC-001)

1. Build the branch image from `git archive HEAD` (not the working tree; `target-100/` is not in `.dockerignore`) and run it on the local Vodafone VoWiFi rig from `test/` (pinned tag, own config).
2. Place an inbound call to the line from another phone, answer on the softphone, and **do not hold**. Keep it up for at least 70 s.
3. Expect in Agent A's log at about +55 s:
   `accepted the carrier's session-refresh UPDATE … outcome=started session_expires=7200;refresher=uac`
   And in a capture inside the container (`tcpdump` in the privileged test container; decrypt if over IPsec):
   `UPDATE … Session-Expires: 7200;refresher=uac` → `SIP/2.0 200 OK` with `Session-Expires`, `Require: timer`, `Contact`.
4. Hang up from either side. The `BYE` the bridge sends (if it hangs up) goes to the `UPDATE`'s `Contact` as Request-URI.
5. Record the times (IST), the image tag and the scrubbed exchange in `live-verification.md`.

## Live check: Jio regression (SC-003)

On the remote Pi Jio line (`pi@192.168.100.2`, docker-compose v1, arm64 image via `arm-build-200`), place one inbound call. It must answer and carry audio. `Allow` on the `200 OK` still lists `UPDATE`.

## Not checked live (Clarifications Q2)

The carrier's second refresh (about 60 min in) and expiry are covered by unit tests only. Say so in `live-verification.md` and in the release note.
