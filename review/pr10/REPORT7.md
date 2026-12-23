FIX FIRST bed371a (review of c315c0b..bed371a: 6fc4196, 5b6f56b, bed371a)

## Summary

All five round 6 FIX FIRST findings are fixed in bed371a:

| finding | result |
|---|---|
| F1 | the repair loop is gone (run) |
| F2 | video is drawn in order again and the closed loop with video is clean (run) |
| F3 | Full desktop vd=1 / EGFX=off get main's motion video back (read) |
| F4 | the gate hold now covers connect() (read; the new unit tests run) |
| F5 | `ds`/`ms` force a full present (read) |

L1, L2, L3 and L6 are done.

The F4 fix adds one new blocking item, N1. It puts a 10 s limit on the whole RDP connect of every Full desktop (H.264) start, and when the limit is reached the session fails. Main has no such limit, and the H.264 guard never sets ImageQuality, so the limit protects nothing on that path. That makes the Full desktop path worse than main whenever a sign-in takes longer than 10 s. The fix is one line. If the live Windows test shows that `connect()` always finishes far below 10 s, even on the slowest PC and on the first sign-in after a reboot, N1 can move to "later". That timing can't be measured from Linux.

## FIX FIRST

### N1. A Full desktop connect that takes longer than 10 s now fails; main had no limit (read)

Where:
- src/rdp.rs `run()`, the `connect_limit` / `run_under_gate_hold` call (line 916);
- `run_under_gate_hold` (line 799).

What happens:
- `start_guard` is `Some` for both gate modes. The `enter_h264` branch also stores its guard.
- So `connect_limit = GATE_HOLD_TIMEOUT - hold_elapsed()` applies to Full desktop H.264 starts too. It is about 10 s, because the guard was just acquired.
- When it expires, the connect is dropped and the session ends with "Remote Desktop sign-in took longer than 10 s. Please try again." (`break Err(e)`, with no retry).

Scenario: a Full desktop account signs in on a busy or just-booted PC, and TLS + CredSSP + licensing + capability exchange take 11 s.
- main c628518: the session opens after 11 s.
- bed371a: the user gets an error and must retry, and may hit the limit again on the same PC.
- The H.264 guard never writes `ImageQuality`, so the limit serves only to let waiting exact starts in sooner. Those waiters already fall back after 12 s anyway.

Smallest fix: apply `run_under_gate_hold` only when the guard is an exact guard. For example, pass `None` when `!egfx_lossless`, or expose the guard's mode.

Restricted accounts get the same new failure, and I'm listing that one under "later" (L-a): it trades a hang for an error message, and the value is removed in both cases.

## Checks you asked for

### 1. Clean build (run)

- `cargo clean -p access-portal`, then `cargo test --release` on Linux: **129 passed, 0 failed**. These include the new watchdog model test and both new gate tests.
- `cargo clean -p access-portal --target x86_64-pc-windows-gnu`, then `cargo check --tests --target x86_64-pc-windows-gnu`: passes, with 1 warning (`created_at` never read, also on main).
- The Linux-only warnings are unchanged: unused `data_dir` and the fit.rs constants. Both come from Windows-only code.

### 2. Node (run)

- `tests/freeze_recovery.js`: 3/3 pass (`bad_acks=1` while batches flow; timer retry when nothing arrives; recovery 2 ms after a 500 ms freeze).
- `FREEZE_MS=15000 tests/freeze_recovery.js`: pass, recovery 3 ms after a 15 s freeze.
- `tests/print_queue.js`: all ok.

### 3a. stall_sim, all 13 scenarios (run)

The harness is review/pr10/stall_sim7.rs, a copy of the round 6 model moved to bed371a's code:
- `note_cleared_bytes` on both watchdog paths;
- `accept_bad_ack` on `bad:1`;
- the new `note_progress` and RTT estimate;
- the page sends one `bad:1` and retries only while no batch arrives, at 1.2 s doubling to 10 s.

It drives the real `StallWatchdog`, `LinkMeter` and constants of bed371a: 90 s runs, 3 seeds each, worst case reported.

| scenario | bed371a: watchdog repairs / largest queue / longest wait / still unshown at end | c315c0b, same columns | no watchdog, page asks once (bee2302-like) |
|---|---|---|---|
| 0.5 Mbit/s 300 ms typing | 0 / 683 KB / 11.6 s / 0 | 0 / 683 KB / 11.6 s / 0 | same |
| 0.5 Mbit/s scrolling | 0 / 683 / 13.5 / 0 | 0 / 683 / 13.2 / 0 | same |
| 1 Mbit/s 200 ms scrolling | 0 / 683 / 6.8 / 0 | 0 / 683 / 6.6 / 0 | same |
| 10 → 0.5 Mbit/s scrolling | 0 / 681 / 5.9 / 0 | same | same |
| 10 → 0.5 Mbit/s typing | 0 / 681 / 0.7 / 0 | same | same |
| 2 Mbit/s, 1 s loss pauses | 0 / 683 / 5.2 / 0 | 0 / 683 / 4.0 / 0 | same |
| 0.5 Mbit/s, loss pauses, typing | 0 / 683 / 13.6 / 0 | same | same |
| LAN, page blocked 15 s | 2 / 1929 / 15.0 / 0 | 3 / 1929 / 15.0 / 0 | 0 / 15.0 |
| 5 Mbit/s, page blocked 15 s | 2 / 682 / 15.3 / 0 | 3 / 682 / 15.3 / 0 | 0 / 15.3 |
| **0.5 Mbit/s, page blocked 15 s, typing** | **2 / 683 / 26.4 / 0** | 16 / 4768 / 59.6 / **59.6** | 0 / 683 / 15.2 / 0 |
| **0.5 Mbit/s, damage at 30 s, typing** | **0 / 683 / 14.1 / 0** | 17 / 6171 / 59.7 / **59.7** | 0 / 683 / 14.1 / 0 |
| 0.5 Mbit/s, damage, scrolling | 0 / 683 / 60.7 / 60.7 | 8 / 2267 / 61.0 / 61.0 | 0 / 1005 / 61.0 / 61.0 |
| 1 Mbit/s, damage, scrolling | 0 / 683 / 60.2 / 0 | 9 / 1879 / 21.0 / 15.1 | 0 / 683 / 60.2 / 0 (round 6: 12.6) |

What the table shows:
- The repair loop is gone: no scenario has more than 2 watchdog repairs, and the queue never exceeds one full repaint. Mouse moves no longer change anything (the "no mouse" variant is identical).
- At 0.5 Mbit/s with scrolling and damage, no variant can catch up. The scroll produces 1.2 MB/s on a 62.5 KB/s link, so that row is a limit of the scenario, not of the code.

Two new effects to note, both under "later" (L-b and L-c):
- 0.5 Mbit/s with a 15 s block: the watchdog's 2 repairs are needless, because the batches were only waiting behind the blocked page. Each one queues a 700 KB repaint (about 11 s at 0.5 Mbit/s), so the last change shows after 26.4 s instead of 15.2 s without a watchdog. That is late, not wrong, and it ends by itself.
- 1 Mbit/s with damage while scrolling now takes about 60 s in every variant, including the one without a watchdog. With `REVIEW_OLD_RTT=1` (c315c0b's RTT estimate, all else equal), bed371a takes 8.0 s.
  - The cause is the new RTT rule. `wan_rtt_s` is only set from acks of batches under 8 KB, and a scrolling screen sends only large batches, so it stays `None`. The rate is then measured as `queued/secs` including the round trip, about 104 KB/s at 1 Mbit/s, and the link counts as slow (< 250 KB/s): 128 KB batches, 1 in flight.
  - The old code subtracted a wrong "RTT" taken from a 2.3 s batch and called the same link "normal". By the stated 2 Mbit/s threshold the new class is the correct one.
  - In my model, the repaint after a repair then can't finish while the user keeps scrolling faster than the link. My model adds new changes to a running repaint, which the real frozen sweep doesn't do, so it is pessimistic and the 60 s may not happen in reality.
  - Worth watching in the live test (1 Mbit/s, scroll after a decode error). Not blocking.

### 3b. tiles_sim2 closed loop with video ON (run)

This is the real Tiles, video packets and session.html of bed371a in Node, through review/pr10/page_driver.js, with pixel checks after motion stops.
- Seed 1 (the round 6 F2 case): **0 of 6 runs fail**. c315c0b failed 6 of 6.
- All seeds (4 closed-loop and 3 decode-failure seeds, 43–73 video blocks each):
  - 2 full runs without and 2 with `REVIEW_WD=1` (5 % of acks lost, 5 % repeated, random watchdog recoveries, 400 ms ack timeout).
  - **0 bad checks** in all of them.
- Video drawing is ordered behind tile batches again: at most one frame per block waits in `draw`, the frame is presented only while the tile surface is presented and undamaged, and `vstop` closes a waiting frame.

### 4. Read checks

- **F3**, src/web.rs:879-905 and src/rdp.rs `run()`:
  - Full desktop gets `video_cfg && vd_any` in all three EGFX modes, and the `full_desktop` override is gone.
  - The session gets `video_ok && !egfx && !egfx_lossless`. So openh264 runs for vd=1 or EGFX=off on internet links, and is off on the LAN and in active Windows H.264 sessions.
  - That matches main (`video && vd∈{1,2}`, used only when there is no gfx channel).
  - The unit test covers the new table. Fixed.
- **F4**:
  - The exact-mode hold now covers connect() and graphics confirmation together, both measured from guard acquisition (`hold_elapsed`). The value is removed after at most about 10 s, or later only if the session loop doesn't wake at the deadline; it wakes on host traffic and the ticker.
  - `enter_h264` timeout: the start fails instead of connecting with `ImageQuality=1` possibly set. With the hold now bounded, an H.264 waiter waits at most about 10 s, so its 12 s timeout should not fire in practice.
  - Fixed, but see N1 and L-a.
- **F5**, session.html `gop`: `ds` and `ms` set `gfxNeedFull = true`, so the next present redraws all mapped surfaces as on main. Fixed.
- **L1**: `ZGFX_MAX_SEG_OUT` and `ZGFX_MAX_TOTAL_OUT` are 32 MB. A segment can produce at most 65,535 bytes, so 32 MB is far above any real EGFX message. Fixed. (My hostile-size harness asserted the old 256 MB figure and was not rerun.)
- **L2**: a wrong-length `Op::Pixels` now logs and ends the session with an error, as on main. Fixed.
- **L3**: the portal now waits for `tune_remote_desktop` (a few registry writes plus the stale-value cleanup, no processes started) before accepting sessions. Fixed; the start delay is negligible.
- **L6**: all six doc points now match the code:
  - the 12 s wait and clean failure;
  - the 10 s hold covering connect;
  - Full desktop vd=1 / EGFX=off video;
  - EGFX=off wording;
  - VIDEO comment;
  - PNG levels: `fdeflate` on LAN/lossless links, `Level(6)` + `NoFilter` for palettes on internet (src/tiles.rs:690-694, 1925-1930).

  The only thing the README doesn't say is that the 10 s limit also fails Full desktop starts (N1).
- **PNG level 6 (6fc4196)**: one branch removed; same format, only compression level and CPU change. Not measured here; I took the live 5 Mbit/s result as given.

## New in c315c0b..bed371a, not blocking (later)

- **L-a. Restricted accounts: a connect over 10 s now fails instead of falling back.** Same code as N1, exact guard. Better: at 10 s, drop the guard (removing the value) and keep connecting. If Windows then sends a lossy codec, the existing LossyCodec path reconnects or falls back.
- **L-b. Needless watchdog repairs after a long page block on a slow link (run, above).**
  - The 2 repairs cost about 11 s at 0.5 Mbit/s.
  - When the blocked page starts answering again, its acks show the old batches were not lost. A recovery that fired during the block could be undone cheaply: skip the repaint if acks for the cleared batches arrive with no `bad:1`. Optional.
- **L-c. The new RTT rule classes links at or near 2 Mbit/s as slow when only large batches are acknowledged (run, above).**
  - With `wan_rtt_s = None`, the full round trip counts as transfer time. Example: a 2.5 Mbit/s link with 300 ms RTT and 256 KB batches measures about 234 KB/s and switches to slow mode.
  - Seed `wan_rtt_s` from the input/pong round trip, or from the first small batch, rather than leaving it empty.
- **L-d.** `accept_bad_ack` ignores `bad:1` for batches up to the last recovery while waiting for its ack. I checked the cases:
  - a damaged pre-recovery batch is followed by the REPAIR batch;
  - a damaged post-recovery batch has `n > recovery_seq` and is accepted;
  - the page's timer retry only fires while no batch arrives.

  I found no path that leaves the page damaged for good. Read only, but the closed loop with decode failures above exercises it.

## Earlier "later" items, status

| item | status |
|---|---|
| L1 | fixed |
| L2 | fixed |
| L3 | fixed |
| L6 | fixed |
| L4: two portal processes | unchanged |
| L5: value left after a crash + downgrade | unchanged |
| L7: many sessions | now bounded, since F1 no longer multiplies bandwidth |

## What I ran and what I only read

Ran on Linux:
- the clean build and tests on both targets;
- the Node tests, including the 15 s freeze;
- review/pr10/stall_sim7.rs (new);
- review/pr10/tiles_sim2.rs with page_driver.js against bed371a.

The harnesses are included in a scratch copy only; product code is untouched.

Read only: F3, F4, F5, L1-L3, L6, N1 and the L-a to L-d analysis.

Can't be checked without Windows: real `connect()` durations (N1, L-a), and real WebCodecs/GPU timing.
