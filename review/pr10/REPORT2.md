FIX FIRST

PR 10 follow-up review: step 45a608c..a423d84 (5 commits). No code in the PR branch was changed.

Verdict: my three first-round must-fix items are closed. Two new faults would leave part of the screen wrong (rule 1), so fix them before merging. Everything else is a should-fix or only needs measuring on Windows.

## Must-fix

### 1. A cache hit can draw a bitmap that an earlier tile in the same batch just replaced

- **Where:** src/tiles.rs:440-462, together with pack_tile at 1207-1254 and TileCache::insert at 95-100. Confidence: high.
- **Cause:**
  - The worker threads decide "cache hit, slot S" against a snapshot of the cache taken when the wave starts.
  - Afterwards, the emission loop handles the jobs in order. An earlier job's `emit_encoded` stores a new tile, and that store can take slot S, because slots are reused round robin.
  - The page applies the batch in the same order: it first stores the new bitmap in S, then draws S at the hit's position.
  - The server's shadow is correct, so nothing ever repairs that tile.
- **When it happens:** once all 192 slots are full (after a few minutes of normal use), and a wave contains both a new tile and a hit on the next slot to be reused.
- **Proof:**
  - `review2_cache_evict_in_wave`: 28,203 wrong pixels in a two-tile case. It is deterministic.
  - My original harness, now with FMT_COPY: 16 bad checks on LAN and 6 on internet in 24,000 steps.
  - The new in-process closed loop: 19 bad checks in 12,000 steps.
  - The author's own `review_random_lan_and_internet` also fails at `SIM_STEPS=4000` (8 bad checks, worst 53,602 px). It only passes at the default of 400 steps.
  - With the fix below, every one of these is 0.
- **Fix (tested):** emit the wave's cache hits before its stores. For example, sort the `(job, packed)` pairs so that `CacheHit` comes first; the batch still draws correctly because tiles in one wave do not overlap. Another option: do not let `insert` take a slot that a hit in this wave uses.

### 2. Video frames are drawn outside the order of the tile batches

- **Where:** src/session.html, at three places:
  - 939-940: `vstart` runs as soon as it arrives.
  - 989 and 614-627: decoder output draws straight into tileSurf.
  - 1026: tile batches wait in the `draw` chain.

  The page's `tilePaintedAt` (661-666) stops a decoder whenever a crisp tile lands in its block.

- **Symptom (a), wrong pixels that stay:**
  - A batch is still waiting in the draw chain, and it holds a COPY whose source is in a block.
  - The block starts video and its first frames are drawn.
  - The queued COPY then copies blurred, newer video pixels into tiles that the server considers exact. Nothing repairs them.
  - Reproduced with the page's real code in Node. A pixel-watch trace shows VIDEO writes, then the tile repaint, then a COPY that carries the video value (254,238,254) into (66,256) outside the block, which stays wrong.
  - With must-fix 1 fixed, 6 of 20 runs of 1,500 steps still ended with such pixels (10 bad checks).
- **Symptom (b), a block that freezes:**
  - A crisp tile from a batch sent before `vstart` is drawn after the decoder exists. The page then stops that decoder.
  - The server keeps streaming and keeps skipping tiles there, so the page drops every packet.
  - The block shows an old picture until motion stops, plus up to 750 ms of decay, plus the repaint.
  - In this PR a block is promoted because the batch just sent had JPEG tiles in that same block. So the batch that triggers the start is usually still decoding when `vstart` arrives.
  - In the Node runs the page dropped 37-61% of the video packets the server sent. My harness starts blocks at random, so that rate is an upper bound and not a real-world frequency.
- **Fix:**
  - Put `vstart`, `vstop` and the drawing of each decoded frame on the same `draw` chain (frames: draw inside `draw = draw.then(...)`, and close each frame after drawing it).
  - Or have `vstart` carry the sequence number of the last tile batch, and let `tilePaintedAt` ignore tiles from older batches.
  - Either way, also refuse copies whose source or target touches a block that is starting.
- **Confidence:**
  - Mechanism: high.
  - Real-browser frequency: unknown. It depends on how fast H.264 decodes compared with PNG/JPEG. Only Windows plus a real browser can say.
- **Earlier versions:** origin/main and 45a608c already had the decoder-stop race. In this PR, promotion from the tiles' own JPEG output makes it systematic, and FMT_COPY adds symptom (a).

## Should-fix (not blocking)

- **Tearing while video plays (session.html:616-621).** Video output presents the whole tileSurf, including tiles from a multi-batch sweep that is not finished yet. This breaks rule 2 while a video block is active. Fix: present only the block's rectangle, or skip the present while a sweep is open.
- **Frame markers (rdp.rs:1100-1133 and 1962-1979):**
  - Every Begin restarts the 80 ms timer, so a Begin every 80 ms or less with no End would hold back all output.
  - In practice ironrdp acknowledges each End, and the code also treats that acknowledgement as an end (`fp_ack`); bulk compression is not negotiated. So I found no real failing case.
  - Nested markers end at the inner End: at worst a partly drawn frame, which the next present replaces.
  - A frame that never closes holds output for 80-130 ms, because the ticker runs every 50 ms.
  - Every send path checks `!in_frame`, so a batch is never cut in the middle of a frame.
- **Copy detection runs on the session thread.**
  - Where it finds nothing: 1.6 ms (1080p page down), 1.8 ms (dialog), 0 ms (keystroke), 3.5 ms (4K page down).
  - On a real scroll it costs 4.0 ms at 1080p and 17.5 ms at 4K. At 4K that is about one extra frame of delay per scroll step. Optional: limit the search window.
- **Back to exact pixels after motion:**
  - Decay takes 15 ticks of 50 ms, so at most 750 ms.
  - Then a lossless repaint of a 512x512 block, about 150-200 KB for photo-like content: about 0.3 s at 5 Mbit/s and 1.5 s at 1 Mbit/s.
  - Until then the block shows the last video frame. This is the only planned quality loss I measured.
  - Edges are clean: blocks are 512 px and tile-aligned, skip rects cover whole tiles, and `invalidate` forces the whole tile. In the closed loop, nothing old, blurred or doubled remained at block edges once must-fix 1 was fixed, apart from the must-fix 2 cases.
- **To check on Windows:**
  - `BitmapConfig` with codec id 0 (rdp.rs, the bitmap settings): find out whether Windows then sends uncompressed surface bits. That would cost bandwidth and CPU between host and portal, not to the browser.
  - ClearType is now always on. In my synthetic accounting screens, ClearType-like text never went to JPEG under the 1/6 rule. Real ClearType text should be checked.

## (a) Old must-fix items, and the harness extended

| check | a423d84 as is | with fix 1 |
|---|---|---|
| must-fix 1 (missing present), my original test | 0 px wrong (was 65,277) | 0 |
| must-fix 2 (present starvation), my original test | 300/300 presented (was 0/300) | 300/300 |
| must-fix 3 (decode failure), closed loop with real page code, 1-in-60 and 1-in-300 failures, 4,500 steps | repaired: 9 to 54 repairs per run; the failures left are the must-fix 1/2 cases | not rerun |
| my original random harness, 24,000 steps | 22 bad checks | 0 |
| author's harness, SIM_STEPS=4000 | FAILS (8) | passes |
| new in-process closed loop, 12,000 steps (copies, video blocks, link changes mid-frame, split frames) | 19 bad checks | 0 |
| Node closed loop (real page code), 20 runs of 1,500 steps | fails; mixes must-fix 1 and 2 | 6 of 20 runs fail, all video pixels (must-fix 2) |

The extended runs cover:

- FMT_COPY with overlapping source and target: scrolls of up to half the region, and window drags of up to ±60/±40 px.
- Copies whose source was lossy, or under a video block, or just stopped: the server rejects them (forced tiles and skip rects), apart from the must-fix 2 case.
- Copies whose source was not yet presented: handled correctly.
- Decode failures: the page refuses copies while damaged, then the REPAIR flag resets.
- Copies partly off the screen: `validate_copy` refuses them.
- Link speed changing at random, also between the two halves of a split frame: no failure that this caused.

## (b) Slow link

Model: a page down at 1920x1080 (a full grid of new numbers), then a keystroke every 150 ms in a cell the page down also changed. Up to 4 batches in flight; next_batch CPU time is counted. Main draws on arrival; 45a608c and a423d84 draw on PRESENT. Times are ms after the event.

| link | version | page down fully visible | key median | key worst | longest time without visible change | KB |
|---|---|---|---|---|---|---|
| 1M / 80 | origin/main | 650 | 42 | 552 | 448 | 75 |
| | 45a608c | 518 | 42 | 421 | 519 | 59 |
| | a423d84 | 514 | 42 | 412 | 511 | 56 |
| 1M / 200 | origin/main | 715 | 171 | 617 | 514 | 75 |
| | 45a608c | 590 | 102 | 484 | 583 | 58 |
| | a423d84 | 572 | 102 | 474 | 573 | 56 |
| 5M / 80 | origin/main | 170 | 40 | 69 | 150 | 75 |
| | 45a608c | 146 | 40 | 46 | 150 | 59 |
| | a423d84 | 144 | 40 | 45 | 150 | 59 |
| 5M / 200 | origin/main | 229 | 100 | 129 | 189 | 75 |
| | 45a608c | 205 | 100 | 107 | 207 | 59 |
| | a423d84 | 205 | 100 | 104 | 204 | 59 |

- a423d84 is as fast as or faster than main in every case.
- During a big change on 1 Mbit/s, the worst keystroke waits behind the page down (about 0.4-0.5 s), less than on main.
- The longest stretch without a visible change is about 60 ms longer than main at 1 Mbit/s. That is the cost of presenting whole frames instead of tearing.
- Main's default internet path is EGFX H.264, which cannot be simulated here. The "origin/main" rows are main's tile path.

## (c) Switching between tiles and video

- Start: video starts after 3 busy cycles of 20-50 ms.
- Exact pixels again: up to 750 ms of decay, then a repaint of about 0.3 s at 5 Mbit/s or about 1.5 s at 1 Mbit/s.
- Edges: no old, blurred or doubled area at edges, apart from must-fix 2.

## (d) CPU and memory (4-core container, wall time, next_batch)

| | 1080p LAN | 1080p 5M | 4K LAN | 4K 5M |
|---|---|---|---|---|
| full screen, origin/main | 9.2 ms | 24.3 | 41.8 | 105.4 |
| full screen, 45a608c | 10.8 | 47.2 | 68.5 | 119.6 |
| full screen, a423d84 | 10.9 | 18.4 | 39.8 | 86.4 |
| page down, a423d84 | 9.8 | 15.7 | 46.0 | 76.8 |
| keystroke, a423d84 (incl. copy detection) | 0.06 | 0.12 | 0.12 | 0.18 |

- **Memory per session:**
  - 1080p: framebuffer 7.9 MB + shadow 7.9 MB = 15.8 MB.
  - 4K: 63.3 MB.
  - 20 users: 316 MB at 1080p, 1.27 GB at 4K, plus encoder buffers.
  - The cache holds only hashes, so it is under 20 KB.
- **Threads:** up to 8 encoder threads per packing wave. With 20 users all paging down at once on 4 cores, expect about 20 x 16 ms of CPU queued, which is roughly 80 ms of extra delay.

## (e) Bytes per event, synthetic accounting screen at 1920x1080

Numbers are "right away + later lossless pass", in bytes, averaged over the repeats. 1 Mbit/s is the same as 5 Mbit/s except where shown.

| event | link | origin/main | 45a608c | a423d84 |
|---|---|---|---|---|
| keystroke | LAN | 347 | 250 | 250 |
| keystroke | internet | 215 | 202 | 202 |
| page down | LAN | 519,229 | 148,407 | 148,407 |
| page down | 5M / 1M | 76,550 | 59,013 | 59,005 / 56,164 |
| window opening | LAN | 34,035 | 12,980 | 12,980 |
| window opening | 5M / 1M | 9,294 | 6,967 | 6,967 / 6,507 |
| scroll by 3 rows | LAN | 576,524 | 156,350 | **13,075** |
| scroll by 3 rows | 5M / 1M | 91,954 | 67,530 | **8,890 / 8,461** |
| motion 480x270, per frame | LAN | 92,540 | 92,553 | 92,553 |
| motion 480x270, per frame | internet | 43,456 | 43,469 | 50,007 + 3,496 |

- On the internet, a423d84's motion row is JPEG until the block is promoted. After that it is H.264, whose size I cannot simulate.
- FMT_COPY cuts scrolling by 7.5x to 12x compared with 45a608c.

## (f) Connection logic (read, not run)

- Fallback is back to 8 s.
- Both sides wait for srflx/relay candidates when STUN/TURN is set: 400 ms quiet window, 2.5 s cap. The Rust side's `format!("{:?}")` match works with rtc 0.21's names.
- A direct channel that opens late is ignored (`settled`), and the page closes the peer connection. There is no switch-over, so messages cannot be lost or repeated between two channels.
- Both channels are ordered and reliable. A reconnect starts a new session, beginning with "size", and the batch numbers start again.
- Still open, and already true before this PR: if the server's channel opens just as the browser gives up, the server briefly runs a second session that nobody reads.

## What was run

- `cargo test --release` on a423d84: 36 passed.
- My harness, at review/pr10:
  - tiles_sim.rs: the original, now with FMT_COPY.
  - tiles_sim2.rs + page_driver.js: closed loop with the page's real code. Covers repair acks, video blocks, copies, link toggles and decode failures; also an in-process model and the deterministic cache case.
  - compare_sim.rs: bytes, slow link, CPU, memory, comparing origin/main, 45a608c and a423d84.
  - Each file's header explains how to run it.
- The "fix" column applied must-fix 1 in a scratch copy only.

## What only Windows or a real browser can prove

- How often must-fix 2 happens with real H.264 decode against PNG/JPEG decode timing.
- Host traffic with BitmapConfig codec 0.
- Real ClearType text and the JPEG choice.
- Frame-marker behaviour of real Windows builds.
- Decode CPU on phones.
