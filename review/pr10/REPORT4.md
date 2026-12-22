FIX FIRST: PR 10 at head e4506dd (review round 4; round 3 at 901dd36 was stopped and folded in here)

Review only. No code of the PR branch was changed, nothing was posted on GitHub,
and no workflow was started. The live Windows test was not attempted. The harnesses
named below are in review/pr10 on this branch; they are not part of the PR.

## Summary

Round 2's two must-fixes are closed on e4506dd. The cache slot reuse in one wave
and video drawn outside tile order both give 0 wrong pixels over all seeds and
step counts tried. The new lossless EGFX compositor also matches a naive reference
for every command sequence that Windows realistically sends.

Two new ways remain to show a torn or wrong part of the picture, so the verdict
is FIX FIRST:

1. Tiles read the compositor while a Windows frame is still half applied (server).
2. A grouped video frame presents a whole bounding box, including tiles of a batch
   that is not presented yet (page).

Both are cheap to fix. Everything else below is optional or "verify on Windows".

## Must-fix

### M1. Sends are not gated on an open EGFX frame (torn tiles, then repaired)

Where:
- rdp.rs:2164, the flush_due branch, and the ticker at rdp.rs:2190.
- `send_pending` at rdp.rs:1495 reads `compositor.frame_slice()`.
- gfx.rs:409 (`single_direct_surface`) and gfx.rs:482.

How it happens:
- With one monitor surface at (0,0), `frame_slice()` hands Tiles the live surface
  itself, not a copy made at EndFrame.
- StartFrame is not tracked: `in_frame` only follows the legacy fast-path frame
  markers. So a tick or a flush can run between two wire commands of frame N+1.
- Tiles still holding dirty tiles of frame N, or taking the frozen copy of a
  multi-batch sweep, then send pixels that are part N and part N+1. These are
  presented, and only repaired after N+1's EndFrame marks them dirty again.
- `flush_lossless_gfx_acks!` acks frame N while dirty tiles remain
  (`!frozen && in_flight.len() < ack_limit`), which invites N+1 early and makes
  the window wider.
- The same holds between ResetGraphics and the first EndFrame: `frame_slice()` is
  None and send_pending falls back to the legacy `image.data()` (black or old
  pixels; no panic, because next_batch checks the length).

Demonstrated: `review_gfx_half_frame_is_readable` (gfx_sim.rs). After half of frame
2 is applied, `frame_slice()` already returns frame 2's pixel [0,0,200] while the
frame is open.

It is short-lived, about one frame, which fits the author's 0 torn on a real PC.
It is still a torn picture part presented on screen, so it is must-fix by the rule.

Fix (either):
- (a) Keep an `open_frame` flag set by StartFrame and cleared by EndFrame, and skip
  send_pending while it is set.
- (b) Publish the output at end_frame (copy or double buffer), and let Tiles read
  only that. In lossless mode, never fall back to `image.data()`.

### M2. A grouped video frame shows unpresented tiles between its blocks

Where: session.html:649 in `vgroupFlush`. It draws each block's frame into the
off-screen tile surface, then copies the bounding box (minX,minY)–(maxX,maxY) of
all drawn blocks to the screen.

How it happens: for blocks that are not side by side (a diagonal pair, or an
L shape of three), the bounding box covers screen area that is not video. That area
of the tile surface may hold a batch drawn without PRESENT, i.e. the first part of
a multi-batch sweep. That part is then shown early, so the picture is torn between
two frames until the sweep's last batch arrives.

Demonstrated with the real page code: group_tear.js (through page_driver.js).
- Two diagonal 512² blocks, then the first batch of a sweep without PRESENT, then
  one grouped frame.
- Result: 65,536 pixels of the unpresented batch on screen.
- The control run (same, with no video frame) shows 0.

The single-block path copies only its own rect, which the video covers entirely,
so it is fine.

Fix: in vgroupFlush, copy each drawn block's own rect (d.x, d.y, d.w, d.h) instead
of the bounding box. Or skip the screen copy while a non-presented batch is pending.

## Round 2 findings on this head

- Must-fix 1 (cache hit drawing a slot evicted earlier in the same wave): closed.
  `review_cache_evict_in_wave` and `review2_cache_evict_in_wave` give 0 wrong
  pixels on LAN and internet. Random runs give 0 visible wrong pixels; the table
  below lists them.
- Must-fix 2 (video drawn outside tile order): closed for every order I could
  produce. Decoded frames now go through the `draw` chain. tilePaintedAt and
  copyTouchesVideo ignore batches that arrived before the frame's vstart (by
  arrival number). vstop and "size" discard groups and decoders.
  - The closed loop ran with the real page code: 8 runs × 4,000 steps, 0 bad
    checks, 0 video packets dropped for a missing decoder.
  - Decode failures were injected (1 in 60 and 1 in 300): 0 bad checks; the
    repairs were sent and drawn.

## Numbers (e4506dd, Linux, release)

| harness | runs | result |
|---|---|---|
| PR's own tests (`cargo test --release`, clean checkout) | 100 | 100 passed, 0 failed |
| gfx_sim, random EGFX sequences, no deletes | 6 seeds × 3,000 frames | 0 wrong px, 0 changed outside dirty |
| gfx_sim, offscreen deletes, monitor deleted and recreated | 6 seeds × 3,000 + 2 × 12,000 | 0 wrong, 0 outside dirty |
| gfx_sim, monitor surface deleted and not replaced | 12,000 frames | 446 wrong frames (see O3) |
| tiles_sim random LAN + internet, 2 seed bases | 2 × 24,000 steps | 0 surface bad, 0 visible bad |
| tiles_sim2 model, 8 seeds, 2 seed bases | 2 × 32,000 steps | 0 bad checks |
| tiles_sim2 closed loop with real page code | 2 × 4 × 4,000 steps | 0 bad checks |
| tiles_sim2 decode failures | 2 × 3 × 4,000 steps | 0 bad checks, repairs drawn |
| present starvation (frozen frames) | 300 batches | 300 presented (none held forever) |
| group_tear.js (page) | 1 case + control | 65,536 px shown early (M2); control 0 |
| hash_sim chosen collision | 1 run, about 30 s | collision found (see S1) |
| page tests: print_queue.js | 6 | 6 ok |
| page tests: touch_page.py in headless Chromium | 36 | 35 ok; no. 13 (focus back on the menu button) also fails on origin/main 972818e in the same runner, so it does not come from this PR |
| Windows target `cargo check --tests` (x86_64-pc-windows-gnu) | 1 | passes; 1 warning (`created_at` never read) |

Frozen frames are given up correctly. A sweep that spills past one batch freezes a
copy, and every later batch of that sweep reads the copy. Changes during the sweep
go to pending_dirty and are released at the present. `reset_cache_and_repaint`
clears the frozen state, so a repair never waits behind a stale freeze. No run held
a frame forever.

## Should-fix (not must-fix by the rule, but close to it)

### S1. The 128-bit tile hash can be chosen by page content

`hash_bytes_128` (tiles.rs:102) uses fixed seeds and two lanes that read the same
words. h1 is a rotate of h0's input, so the lanes are not independent.

hash_sim.rs found two different 16×16 RGB tiles with the same key in about 30 s
(Brent's cycle finding over one free 8-byte word, then cancelling with the second
word). They differ in 15 bytes.

The tile cache shows a HIT by key only. So content that a user views (a web page,
an image, a document) could be crafted to make a cached tile appear in place of a
real later tile. That is a wrong picture part, though only with deliberate,
pixel-exact, tile-aligned content on the RGB path. Ordinary content will not hit it.

Fix: per-session random seeds, for example from getrandom at Tiles::new. This keeps
the speed and removes the chosen collision. A keyed hash (SipHash-1-3 or ahash with
random keys) is better still.

### S2. Dropped frame acks on resize and reactivation

rdp.rs:2414 and rdp.rs:2489 clear `unacked_gfx_ids` without sending the acks.

Windows counts outstanding frames (MS-RDPEGFX "queue depth"). If ResetGraphics or a
reactivation happens while frames are unacked, the host may wait for acks that
never come, and the picture would stop.

I could not prove a stop from the protocol alone; Windows may reset its count on
ResetGraphics. Verify on Windows (resize the browser while moving a window, and a
reconnect while moving), or simply ack them before clearing.

### S3. Video block decoder failing at run time

If a WebCodecs decoder errors (the codec is reclaimed in a background tab, or a GPU
reset), the page drops that decoder while the server keeps streaming the block. That
block, and every group containing it, stays frozen until the motion stops and the
block falls back to tiles.

The picture freezes in that rect for the duration of the motion, then repairs itself.

Fix: send `{t:"vfail", b}` so the server stops the block and repaints it as tiles.

## Optional

- O1. ClearCodec: ironrdp decodes into a zeroed buffer, and the whole rect is then
  written. FreeRDP composes onto the existing surface. An update with no residual
  layer would black the uncovered pixels. Verify on Windows with ClearCodec glyph
  updates (Windows sends few, and only with lossless set).
- O2. Decode errors in Planar, ClearCodec or progressive only log a warning. The
  area stays old with no repair. Ask Windows for a refresh (RefreshRect, or invalidate
  the surface region) on the first error.
- O3. When the monitor surface is deleted and not replaced, `output` keeps its old
  pixels and Tiles keeps showing them (446 wrong frames in 12,000). Windows always
  recreates it after ResetGraphics, so this is theoretical. Clear `output` or mark
  all dirty on delete.
- O4. Sizes from the wire: create_surface allocates w×h×4 with no cap (up to about
  17 GB). The RemoteFX `DecodedImage::new(w,h)` is not capped either. The host is
  trusted, but a cap at 8192 (as ClearCodec has) costs nothing. Scaled-map dirty
  math can overflow u32; scaled maps are disabled in the caps.
- O5. Grouped frames can pile up behind a slow draw chain; the ungrouped path is
  bounded to one pending frame. Bound the groups the same way.

## Other points asked

- Acks and backpressure.
  - Background tab: batch acks are sent after drawing, not via
    requestAnimationFrame, so they keep flowing.
  - Lost link: the session reconnects as a new session.
  - Resize and reconnect: S2.
  - Second monitor: composite mode reads the composed output, and gfx_sim covers
    two surfaces tiling the output (0 wrong).
  - I found no permanent stall apart from the open question in S2.
- Fallback and policy change.
  - `use_egfx_lossless` reads ImageQuality at session start (rdp.rs:606–617). A
    running session keeps its mode, so a policy change while sessions run affects
    only new sessions.
  - Without the policy, the legacy strip path is used unchanged. Its strip timer
    holds output for at most 30 ms per burst (STRIP_QUIET 8 ms, STRIP_MAX_HOLD
    30 ms on this head), and a burst that reaches the bottom flushes at once.
  - The strip guess can only be wrong late (a strip arrives after the hold): a
    short tear that the next present repairs. This is the same as on 901dd36.
- Merge with main.
  - Every file that differs from 972818e is one the PR's own commits change.
  - main's added lines in lib.rs, host_setup.ps1 and rdp.rs are all present. The
    one exception is the `connect(&target, prints...)` line, which the PR
    deliberately extended with `egfx_lossless`.
  - Nothing of the launcher, the PC repair messages, the Miracle backup folder
    (migration and module) or printing is lost.
- New user.
  - First picture: the overlay is hidden on the first presented batch or video
    frame.
  - Resize and rotation: "size" stops decoders and groups, and resets tiles.
  - A browser without H.264: isConfigSupported fails, so video_ok is false and
    tiles only are used.
  - Reconnect: the page retries with backoff and the server repaints everything.
  - I saw nothing a new user would notice, apart from M1/M2 flicker under motion.

## Harnesses added this round (review/pr10)

- gfx_sim.rs: random EGFX command sequences against the real compositor.
- hash_sim.rs: the chosen collision.
- group_tear.js: M2.
- REVIEW_SEED_BASE in tiles_sim.rs and tiles_sim2.rs to run new seeds.
- page_driver.js updated for this head's page (`rtt`).
- To run them, add `#[cfg(test)] #[path = "...review/pr10/x.rs"] mod review_x;` to
  gfx.rs or tiles.rs.
