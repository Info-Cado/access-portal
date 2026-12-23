FIX FIRST: c315c0b (review of bee2302..c315c0b)

Five things must be fixed before merging:

1. On slow links, the new stall watchdog and the page's repeated repair requests feed each other. A change can stay unshown for a minute or more.
2. In the fallback path with motion video, the page now draws video frames out of order. Lossy video pixels then stay on screen, or are copied elsewhere.
3. Full desktop accounts whose browser decodes only Baseline H.264 (vd=1) lose motion video compared with main.
4. The startup gate is held through a connect that has no time limit. A Full desktop start then waits 12 s and connects anyway, possibly while ImageQuality=1 is still set.
5. The new dirty-only present on the Full desktop H.264 page can leave the old place of a deleted or moved surface on screen (found by reading only).

The exact-mode tile path, the ZGFX unpacker and the S-a compositor fix passed every test I ran.

How this was checked:
- I compared every change in bee2302..c315c0b with the earlier code, and for the Full desktop and EGFX_LOSSLESS=off questions with main c628518.
- I ran the clean build, the unit tests, the Node tests and my review harnesses on Linux.
- The Windows build was checked by type-checking it for the Windows target only. Nothing was run on Windows and no browser was used: the page code ran in Node with stubs, through the harness.
- Each finding says whether it was run or only read.

## FIX FIRST

### F1. The watchdog and repeated repair requests loop on slow links: the picture stays old for a minute or more (run)

Where:
- src/rdp.rs:3115-3172 (`StallWatchdog::check`), called on every browser message at src/rdp.rs:2007 and from the ticker at src/rdp.rs:2435;
- src/session.html:594-613 (the `bad:1` request repeated every 1.2 s).

Why it happens:
- After a recovery, `in_flight` is emptied and `acked_seq = sent_seq`. The batches already queued on the data channel are still on the wire, but nothing counts them any more.
- The next batch's limit, `2·queued/rate + 2·rtt + 1.5 s`, only counts its own bytes, so the limit is far too short.
- Every mouse or keyboard message calls `check` with `browser_just_spoke = true`. That uses a 200 ms cooldown and also resets the cooldown to 4 s, so an active user re-triggers the recovery about every 2 s.
- Each recovery runs `reset_cache_and_repaint`, which queues a whole-screen repaint behind the bytes that are still on the wire. The queue grows and the stall repeats.
- The page's repeated `bad:1` drives the same reset from the browser side: every request clears `in_flight` and repaints again.

Scenarios (review/pr10/stall_sim.rs):
- It is a 2 ms discrete-time model of the batch path. It drives the real `StallWatchdog`, `LinkMeter` and constants, with a 60 s run, a 1920x1080 screen and the user typing or scrolling.

| scenario | variant | watchdog repairs | largest queue | change still unshown at end |
|---|---|---|---|---|
| 0.5 Mbit/s, 300 ms, page blocked 15 s, typing | c315c0b | 16 | 4.8 MB | 59.6 s |
| same | c315c0b, no mouse moves | 2 | 0.7 MB | 0 (longest wait 24.7 s) |
| same | bee2302-like (no watchdog, page asks once) | 0 | 0.7 MB | 0 (longest wait 15.2 s) |
| 0.5 Mbit/s, 300 ms, page damaged at 30 s, typing | c315c0b | 17 | 6.2 MB | 59.7 s |
| same | watchdog only (page asks once) | 0 | 0.7 MB | 0 (longest wait 14.1 s) |
| same | page repeats only (no watchdog) | 0 | 0.9 MB | 0 (longest wait 27.2 s) |
| 1 Mbit/s, 200 ms, page damaged at 30 s, scrolling | c315c0b | 9 | 1.9 MB | 15.1 s (longest 21 s vs 12.6 s bee2302-like) |

No false alarms showed up on steady 0.5, 1 or 2 Mbit/s links, on a 10 → 0.5 Mbit/s drop, or with 1 s loss pauses: 0 repairs in every variant. LAN and 5 Mbit/s with a 15 s page block recover within 15 s (3 repairs).

So the loop needs a slow link plus one trigger (a blocked page or a damaged tile) plus user input. That is the common case on a phone over mobile data.

Smallest fix, in two parts:
- Server: keep counting the bytes of the cleared batches (add them to the next batch's `queued_bytes`, or keep a "bytes on the wire" counter that drains at the measured rate). Allow no second recovery until a batch sent after the last recovery has been acknowledged. Don't let `browser_just_spoke` reset the cooldown.
- Page: repeat `bad:1` only if no batch arrived since the last request.

### F2. Fallback with motion video: video frames are drawn out of order and lossy pixels stay on screen (run)

Where: src/session.html:642-656.

What changed:
- c315c0b restored main's video drawing. The decoder output is drawn into the tile surface and onto the screen immediately, outside the `draw` chain.
- bee2302 queued each frame behind earlier tile batches (`pendingFrame` drawn in `draw.then`).
- Main had no FMT_COPY and no frozen sweeps, so drawing immediately was safe there. With the new tiles.rs it isn't.
- A copy (fmt 5) or a tile that the server ordered after the video can now run before or after a video frame in the wrong order. Lossy video pixels end up where the server believes exact pixels are. They are copied elsewhere and never repaired, because the server's shadow says they are right.

What I ran:
- review/pr10/tiles_sim2.rs closed loop: real Tiles and video packets, with the real session.html in Node through review/pr10/page_driver.js.
- It checks the page's pixels against the host's after motion stops. Seed 1 (LAN timing model), same server code each time:

| page | failing runs |
|---|---|
| c315c0b session.html | 6 / 6 |
| bee2302 session.html | 0 / 6 |
| c315c0b, video blocks disabled (`REVIEW_NO_VIDEO=1`) | 0 (2 full runs, all 4 seeds, with lost/repeated acks and watchdog resets) |

Examples:
- page (254,238,254) where the host has (20,20,20): 728 pixels;
- page (254,246,254) where the host has (255,247,255): 284 pixels.

The per-pixel writer log shows a FMT_COPY reading a source pixel last written by a video frame (block 59). The frame was drawn a few ms after the block started, while the server's shadow still had the tile pixels.

Who is affected:
- Restricted accounts on the internet with a browser that reports `vd=1`, when exact mode fails (gate timeout, no admin rights, lossy codec twice) or `EGFX_LOSSLESS=off`.
- Restricted accounts with `EGFX=off` that fall back (src/web.rs:878-905, src/rdp.rs:818-944).
- Exact mode itself never runs video.

Smallest fix: put bee2302's ordered drawing back (keep only the newest frame per block, drawn in `draw.then`). Alternatively, have the server refuse copies whose source touched a video block since the last full repaint of that tile.

### F3. Full desktop with a `vd=1` browser (and under EGFX=on/off) loses main's motion video (read; the decision is in code)

Where: src/web.rs:889-897 and src/rdp.rs:806-810. The comment there, "Full desktop accounts never run openh264 (matching `main`)", is wrong.

Main c628518 (src/web.rs:826-829, src/rdp.rs:600-628):
- `video_ok = video && vd ∈ {1,2}` and `egfx = egfx && vd == 2`.
- The session got `video_ok && gfx.is_none()`.
- So a Full desktop account on the internet whose browser decodes only Baseline (`vd=1`), or any account with `EGFX=off`, got tiles + openh264 motion video.

c315c0b:
- It returns `video_ok = false` for every Full desktop account in all three EGFX modes.
- Those sessions now send every moving area as JPEG/PNG tiles: more data and fewer frames per second on slow links.

By your rule this is "a worse Full desktop path than main". Smallest fix: in `select_stream_mode`, give Full desktop accounts `video_cfg && vd_any` as main did (and drop the line at src/rdp.rs:807-810). If the change is intended, say so in the README and .env.example and fix the comment.

### F4. The gate is held through a connect with no time limit; Full desktop starts then connect anyway, possibly with ImageQuality=1 set (read)

Where:
- src/rdp.rs:611-615 (the timeouts), 818-875 (gate entry), 888 (`connect`) and 1413 (`start_guard_deadline` starts in `session()`);
- src/host.rs:1520-1552 (`enter_h264`).

What the code does:
- The exact guard is taken before `connect()` and held through it.
- Only the TCP connect has a timeout (10 s, src/rdp.rs:718). TLS, CredSSP and `connect_finalize` are unbounded.
- `GATE_HOLD_TIMEOUT` (10 s) is checked only once `session()` runs.

Scenario: an exact start whose connect hangs (a slow or stuck sign-in on the PC, a stuck CredSSP exchange).
- Every Full desktop start meanwhile waits 12 s in `enter_h264`, then logs "connecting anyway" and connects with `ImageQuality = 1` still set.
- I could not check on Linux what Windows then sends to an AVC444 client. If it sends RemoteFX through WireToSurface1, the H.264 channel does not draw it ("codec … is not supported; area not drawn", src/gfx.rs:870). That area would show an old picture.
- At best, the user waited 12 s longer than on main.
- Exact starts that arrive while no H.264 start is waiting join the held gate, so the value can stay set for as long as the hang lasts.
- Nobody waits for ever: both `enter_*` time out after 12 s.

Smallest fix:
- Wrap `connect()` in a `tokio::time::timeout`. Or measure the hold from guard acquisition (`hold_elapsed()` exists) and drop the guard at 10 s wherever the connection is.
- On an `enter_h264` timeout, don't connect with the value set: fail the start or retry, as you prefer.

### F5. Full desktop H.264 page: a deleted or moved second surface can stay on screen (read)

Where: src/session.html:880-900 (`gpresent`) and 916-922 (`ds`, `ms`).

How it happens:
- When exactly one surface is mapped and unscaled, `gpresent` now copies only that surface's dirty box.
- Deleting a second mapped surface (`ds`), or mapping a surface at a new place (`ms`), doesn't mark the area it covered.
- So the old pixels stay until the 120th frame's full present. On an idle screen no further frames come, so they can stay indefinitely.
- Main redrew every mapped surface on every present (c628518 session.html:658-661), so the whole-screen surface covered the old place on the next frame.

I did not run this in a browser. It needs Windows to use a second surface in a Full desktop session, which I could not confirm from Linux.

Smallest fix: set `gfxNeedFull = true` in the `ds` and `ms` cases.

## Later (not blocking)

L1. ZGFX memory amplification (run):
- A 63-byte multipart message makes the new unpacker produce 256 MB (`ZGFX_MAX_TOTAL_OUT`) in about 0.23 s. 12 bytes make 64 MB in 31 ms.
- The library's limits are the same and Windows is the peer, so this isn't new exposure. Still, a 16–32 MB total cap would be plenty for any EGFX message (src/gfx.rs, `ZGFX_MAX_*`).

L2. `Op::Pixels` with a wrong length is dropped silently (read):
- If `rgb.len() != w·h·3`, `encode_lossless_png` returns None and the update is skipped with no log and no refresh (src/rdp.rs:1077-1079). That area would stay old.
- Main ended the session with an error instead.
- The compositor should never produce a wrong length, so this is a guard. Set `needs_refresh` or log.

L3. Startup cleanup races early connections (read):
- `cleanup_stale_image_quality` runs in `spawn_blocking` at the same time as the server starts (src/lib.rs:157, src/host.rs:1272-1300).
- An exact start that writes the value before the cleanup reads it can lose it to the cleanup. The start then gets a lossy codec, detects it (`LossyCodec`) and reconnects once.
- Wait for the cleanup before accepting sessions.

L4. Two portal processes on one PC (read):
- Each has its own gate. B's `enter_h264` safety belt (src/host.rs:1543-1547), or B's startup cleanup, can delete A's managed value during A's start.
- A then detects the lossy codec, reconnects once and falls back. No wrong picture, only a slower start.
- A named mutex would make it exact.

L5. S-e from round 5 is unchanged:
- A crash leaves `ImageQuality=1` set until the next portal start cleans it up.
- Downgrading to main, or uninstalling, after a crash leaves it for good. host_setup.ps1 and the uninstaller don't remove the portal-managed value.

L6. README / .env.example (read), see "Docs" below.

L7. Watchdog with many sessions (read):
- Each session has its own watchdog. Nothing is shared, so one session's recovery doesn't start another's.
- The F1 loop multiplies bandwidth per affected session, though: 6 MB queued in 60 s on a 0.5 Mbit/s link.

## Answers to the seven checks

### 1. Wrong or old picture

Exact mode (tiles only) was run:
- tiles_sim (review_sim): LAN and internet, 12,000 steps each: 0 wrong surface or visible pixels.
- tiles_sim2:
  - 8 model seeds and 4 closed-loop seeds with the real page;
  - decode failures injected;
  - with `REVIEW_WD=1`: 5 % of acks lost, 5 % repeated, random watchdog recoveries, a 400 ms ack timeout, and bad acks clearing `in_flight`.
  - Result: 0 bad checks in 2 full runs without video. The page's repeated repair requests were exercised by the decode-failure seeds.
- freeze_recovery.js: 3/3 pass.

With motion video: F2.

Resizes and reconnects during a repair were read only:
- A `LossyCodec` reconnect starts a new `session()`. It first sends `size`, and the page then clears `tileSurf`, `cellSeq`, the cache, `tileDamaged` and the repair timer (src/session.html:968-972).
- The server starts with `sent_seq = acked_seq = 0` and a new cache. Late acks from the old connection fall outside `n <= sent_seq && n > acked_seq` and are ignored (src/rdp.rs:2145).
- A late `bad:1` causes at most one extra repaint.
- I found no stale-picture path there.

### 2. ZGFX unpacker vs the library (run)

Harness: review/pr10/zgfx_sim.rs.
- It generates grammar-valid token streams (all literal and match codes, long matches, unencoded runs) and compares them with `ironrdp_graphics::zgfx::Decompressor`, using one decoder pair per run so history carries over.
- Valid streams: 4 seeds × 400 messages, about 50 MB each, so the 2,500,000-byte history wraps many times, with single and multipart messages. 0 mismatches, 0 errors.
- Damaged streams: 4 seeds × 600 messages, half of them damaged (bit flips, cut, extended, wrong headers). 0 output mismatches. Both reject the same inputs (140–181 per seed).
- Hostile sizes: see L1. There was no panic, endless loop or memory growth beyond the caps.
- The PR's own 100k-case test passes.

### 3. ImageQualityGate (read; unit tests run)

| question | answer |
|---|---|
| A crash at each point | Before or after the marker write: the next start's cleanup removes the value and marker (it only removes `1` with the marker). Between the marker and the value: the cleanup removes the marker. After the confirm: nothing is left. Downgrade or uninstall after a crash: the value stays (L5). |
| Two portals | L4. |
| A hanging exact start | F4 (connect has no time limit). |
| A Full desktop start that waits | Waits up to 12 s, then connects anyway (F4). An H.264 waiter blocks new exact entries, so there is no starvation. |
| An admin's own value | `decide_image_quality` is unchanged. An admin `1` is used and never deleted; any other admin value is kept and exact falls back. Unit tests pass. |
| No admin rights | The write fails, `exact_enabled = false` and the start falls back to the main path with a warning. |
| Can the value stay behind? | Only after a crash or kill, until the next start; for good after a downgrade (L5). |
| Can anybody wait for ever? | No (12 s timeouts), but see F4 for the hold. |
| Can an exact session end up lossy without notice? | No. Avc420, Avc444, RemoteFX and WireToSurface2 set `saw_lossy_codec`. The session ends with `LossyCodec`, reconnects once, then falls back with a log. The user sees the fallback picture, which is lossy by design, and gets no message. If you want a notice, send one on fallback. |

### 4. StallWatchdog

- Run: F1 (table above).
- No false alarms at a steady 0.5 Mbit/s with 300 ms delay, on uneven links or with 1 s loss pauses.
- The repair loop is real once one stall happens on a slow link with user input.
- Many sessions: L7.

### 5. Full desktop and EGFX_LOSSLESS=off vs main c628518 (read)

Every difference I found:
1. No motion video for Full desktop `vd=1` and under EGFX=on/off (F3).
2. The gate wait before connect: up to 12 s while an exact start is in progress, plus the connect hang (F4).
3. H.264 page:
   - the dirty-only present (F5);
   - pictures go to the decoder at once, and the per-picture wait went from 40 ms to 120 ms;
   - EndFrame is fused into the binary header (flag 4) with a `gfinishFrame` helper;
   - a `ggen` counter and `gcloseDec` on reset and delete;
   - a `contextrestored` handler;
   - a full present every 120 frames;
   - scaled maps (`MapSurfaceToScaledOutput` now passes the target size; main mapped 1:1).
4. `Op::Pixels` (Planar/ClearCodec/Uncompressed in non-exact mode) now travels as RGB and is sent as palette or RGB PNG. A wrong length is dropped silently (L2).
5. The ticker stays active while `in_flight` is not empty.
6. StallWatchdog, GfxRefreshBackoff and the in_flight clearing on bad acks apply to all tile sessions, including Full desktop on the LAN and `vd<2`.
7. New tile encoder behaviour for all tile sessions: copy detection, frozen sweeps, the cache and PNG levels.
8. Avc stats counters and a `stage_decode_us` diagnostic.
9. With `EGFX_LOSSLESS=off`: restricted accounts get main's path (`(vd_high, false, video && vd_any)`), apart from items 2 and 4-8 above. F2 applies to them.

Items 3 and 4 are the only Windows-H.264-specific changes. On my reading, none of them changes pixels, except F5.

### 6. Unused or deletable code (read)

The diff adds 8,478 lines and removes 875 (13 files).

| piece | size | note |
|---|---|---|
| src/tiles_sim.rs | 608 lines | test-only simulator in src/; move it to tests/ or remove it |
| tests in gfx.rs, rdp.rs, host.rs | about 570 + 350 + 560 lines | fine as tests |
| FastZgfxDecompressor (src/gfx.rs:1165-1615) | about 450 lines | same output as the library. Keep it only if the measured speed gain matters; otherwise use `ironrdp_graphics::zgfx` and delete it |
| legacy openh264 video (src/video.rs 229 lines, page video code, rdp.rs video glue) | | now reached only in the restricted-account fallback with `vd=1`. Either restore it for Full desktop (F3), or remove the fallback video and F2 goes away with it |
| diagnostics: `TileProfile`, `StreamStats`, `stage_decode_us`, Avc counters, page `gstats`/`__gstats` | about 150 lines | debug-log only; can go |
| `hash_non_uniform_row` (old slow hash) | small | still used once (src/tiles.rs:1137); could use the fast one |
| `ImageQualityStore` trait | about 100 lines | needed for the gate's unit tests; keep |

### 7. README and .env.example (read)

Not true for c315c0b:
- README, "Full desktop H.264 start waits until `ImageQuality` is gone". It waits at most 12 s and then connects anyway (F4).
- README, "removes both as soon as Windows confirms graphics capabilities (or on connect failure/timeout)". The 10 s hold limit does not cover `connect()` (F4).
- README, "Full desktop accounts — Windows H.264 … (no openh264)". True for the code, but it presents as "as on main" something main did differently for `vd=1` (F3).
- .env.example, VIDEO: "off in exact lossless mode and Full desktop H.264 mode". It is also off for Full desktop when H.264 is not used (`vd=1`, EGFX=off).
- README, `EGFX=off` "tiles only". Restricted accounts still use the EGFX exact pipeline under EGFX=off. Say "no Windows H.264".
- README, PNG levels "`Fast` on LAN and normal internet; `Balanced` on slow links". The code uses fdeflate UltraFast on LAN or lossless links, zlib level 2 on normal internet and level 6 on slow links (src/tiles.rs:690-696).

The rest of the stream-mode section matches the code.

## Round 5 findings, status at c315c0b

| finding | status |
|---|---|
| A (dropped video group leaves old picture) | gone: video groups removed |
| B / S-b (failed update after a refresh never repaired) | fixed (GfxRefreshBackoff) |
| S-a (remap does not mark the old place) | fixed: review_gfx remap test now asserts the fix and passes |
| S-c (value written before marker) | fixed (marker first) |
| S-d (host_setup.ps1 sets ImageQuality) | fixed (same as main) |
| S-e (value left after crash + downgrade) | still open (L5) |
| S-f (memory) | improved: three 1080p exact sessions use about 43 MB each (1x1 legacy image, no openh264) |
| O-a / O-c (diagnostics, vfail) | removed |
| O-b (Avc in exact mode) | now triggers a refresh and LossyCodec |

## What I ran (Linux)

- Clean build:
  - `cargo clean -p access-portal`, then `cargo test --release`: 126 passed, 0 failed.
  - `cargo clean -p access-portal --target x86_64-pc-windows-gnu`, then `cargo check --tests --target x86_64-pc-windows-gnu`: passes, 1 warning (`created_at`, also on main).
- Node: tests/freeze_recovery.js 3/3, tests/print_queue.js all pass.
- Review harnesses, in a scratch copy only (product code untouched):
  - review/pr10/zgfx_sim.rs (new): check 2.
  - review/pr10/stall_sim.rs (new): F1.
  - review/pr10/tiles_sim2.rs with page_driver.js: check 1 and F2. Added an ack-loss/watchdog model (`REVIEW_WD=1`), `REVIEW_NO_VIDEO` and per-pixel writer tracking.
  - review/pr10/gfx_sim.rs: all compositor tests pass; the remap test was updated to assert the fix.
  - tiles_sim (review_sim): pass.
  - hash_sim: pass.
  - mem_sim: video removed from the model: S-f.

Read only:
- F3, F4 and F5, the gate questions, the full list of Full desktop differences, and the docs.

Could not be checked without Windows or a browser:
- what Windows sends to an AVC444 client while ImageQuality=1 is set (F4);
- whether Windows uses a second mapped surface in Full desktop sessions (F5);
- real WebCodecs/GPU timing;
- the live test.
