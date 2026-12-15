# Live verification (to fill in while implementing)

Rig: the Jio Pi EC25 (memory: Pi modem, `pi@192.168.100.2`). Confirm before touching it. Times in IST.

| # | Step | Expected | Result |
|---|---|---|---|
| 1 | Default config, reproduce the SIM-failed state | No `SIM drop recovery` line, no `CFUN` sent, agent restarts every 5 s as before | |
| 2 | Enable, reproduce | After N exits: `started`, bridge stopped, `CFUN=0/1`, CPIN READY, CEREG 1/5, `succeeded`, `Registered` | |
| 3 | Enable, modem never recovers (simulate by holding the SIM unavailable) | Attempts spaced by growing backoff, then `escalated_cap`, alert raised, no further cycles | |
| 4 | Active call, trigger | Cycle deferred until idle or `skipped_busy` | |
| 5 | ModemManager | Reconnects by itself after the cycle (`wwan0` addressed); record what it logs | |
| 6 | Modem USB node absent | `escalated_usb_absent`, no `CFUN` | |
| 7 | Alert clears on registration | `Recovered` notice, gauge 0 | |

The captured #272 occurrence 2 is the reference: CPIN ready in about 8 s after `CFUN=1`.
