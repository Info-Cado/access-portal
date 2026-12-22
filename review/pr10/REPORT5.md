FIX FIRST: PR 10 at commit bee2302 (review round 5, follow-up to e4506dd)

Review only. No code of the PR branch was changed, nothing was posted on GitHub,
and no workflow was started. I reviewed `git diff e4506dd..bee2302` without the
main merge c628518 (backup.rs and lib.rs come from main), then
`git diff origin/main...bee2302`. The harnesses named below are in review/pr10 on
this branch; they are not part of the PR.

Verdict: the round-4 must-fixes M1 and M2 are closed, and so are S1 to S3 and O1
to O5. Two new must-fixes remain, both small:
- (A) bee2302's pending video group can drop a block's frame, leaving an old
  picture.
- (B) a decode failure within 500 ms of a refresh is forgotten, leaving a wrong
  area with no repair.

## Round-4 findings: closed or not

- **M1, tiles reading a half-applied EGFX frame: closed.**
  - The compositor now publishes a copy at EndFrame, and Tiles only read that
    copy. In lossless mode there is no fallback to the legacy image any more.
  - My `review_gfx_half_frame_is_readable` now reads the old frame mid-frame.
  - gfx_sim now checks after every single command that Tiles still see the last
    EndFrame: 0 leaks in 60,000 frames (no deletes, deletes, maps, scaled maps,
    one/several surfaces).
- **M2, grouped frame presenting a bounding box: closed.** Each block's own rect
  is copied. group_tear.js (round 4) now shows 0 pixels, and the control also 0.
- **S1, chosen tile-hash collision: closed.**
  - The key is now a keyed hash with random keys per tile cache (`rand::random`).
  - The pair built in 29 s for the e4506dd hash gives different keys now, and two
    caches get different keys (hash_sim.rs).
  - Page content cannot see the keys or the hash results, so a forged collision
    now needs blind guessing.
- **S2, acks dropped on resize and reactivation: closed.**
  `force_flush_lossless_gfx_acks!` acks the frames before the list is cleared
  (rdp.rs:2480, 2575).
- **S3, video decoder failing at run time: closed.**
  - The page sends `vfail`, and the server stops the block and repaints it with
    tiles (rdp.rs:1914).
  - The PR's tests/video_group_tear.js passes 3 of 3.
  - A small gap remains: see optional point O-c.
- **O1, ClearCodec over the existing surface: closed.**
  `apply_bgra32_over` skips alpha-0 pixels. ironrdp-graphics 0.11 sets alpha 0xFF
  on every pixel it draws and leaves 0 elsewhere. A small gap remains for glyph
  hits: see optional point O-e.
- **O2, decode errors with no repair: closed in principle, but see must-fix B
  and should-fix S-b.**
- **O3, monitor surface deleted and not replaced: closed.** The case that had 446
  wrong frames in 12,000 now has 0 wrong and 0 outside dirty.
- **O4, sizes from the wire: closed.**
  - Surfaces and RemoteFX updates are capped at 8192; output is clamped too.
  - The scaled-map dirty math is now in u64 with saturation.
- **O5, grouped frames piling up: closed**, but the fix causes must-fix A.

## Must-fix

### A. A dropped video group leaves blocks on an old picture

Where:
- session.html:637 `if (pendingVgroup) closeVgroupItems(pendingVgroup);` in
  vgroupFlush.
- session.html:678, in vstop: `if (pendingVgroup) { closeVgroupItems(...);
  pendingVgroup = null; }`.
- Also session.html:632, already in e4506dd: it discards every older *incomplete*
  group when a newer group completes, whichever blocks it holds.

Sequence, shown with the real page code by group_pending.js:
1. Four blocks are running video; a tile batch keeps the draw chain busy (slow
   image decode).
2. Group 2 completes: blocks 0 and 1, the last frame of their motion.
   pendingVgroup = group 2, and a draw is scheduled.
3. Before that draw runs, one of these happens:
   - (a) group 3 completes for blocks 2 and 3 only. Group 2's frames are closed
     and replaced.
   - (b) the server stops block 3 (vstop). pendingVgroup is closed whole.
4. The decoders of blocks 0 and 1 have already used group 2's frames, but they
   are never drawn.

Result: 131,072 pixels (blocks 0 and 1) still show the previous picture 600 ms
later, in both (a) and (b). The control (neither event) gives 0. The same sequence
on e4506dd gives 0, so this is new in bee2302.

How long:
- Until that block's next decoded frame is drawn, which is about 33 ms while the
  motion goes on.
- If that was the motion's last frame: until the server stops the block. That is
  STOP_IDLE (400 ms, video.rs:44) after its last change, then the tile repaint.
- So it is repaired, but a moving area can stop on the second-to-last picture for
  about half a second. That is often, because the last frame of a scroll or drag
  is the one that stays on screen.
- My closed loop (checks taken after motion stops) stays at 0 bad checks, which
  fits: the repair comes when the block stops.

Smallest fix: keep the pending frames per block, not per group.
- `pendingVgroup` becomes a map from block to item.
- A newer group replaces (and closes) only the items of blocks it contains.
- vstop(b) closes only block b's item.
- At line 632, discard an older incomplete group only for the blocks the newer
  group holds, or draw its already-decoded frames before discarding.

### B. A failed update within 500 ms of a refresh is never repaired

Where: rdp.rs:2542, `let needs_refresh = std::mem::take(&mut sh.needs_refresh);`,
then rdp.rs:2548 `last_gfx_refresh.is_none_or(|t| t.elapsed() >= 500 ms)`.

The flag is cleared before the rate limit is checked. Sequence:
1. A Planar, ClearCodec, progressive or RemoteFX update fails at t = 0. A full
   redraw is requested.
2. Windows' redraw, or any later update, fails again at t = 50 to 499 ms.
3. `take()` clears the flag, the limit suppresses the request, and the flag is
   gone.

The second area keeps old or black pixels until something draws over it.
Intermittent failures tend to come in bursts, often within the redraw that the
first one caused.

Smallest fix:
- Take the flag only when a request is actually sent: check the time first, else
  leave `needs_refresh` set.
- This block runs on every pass, the 50 ms ticks included, so a deferred request
  goes out at the next tick after 500 ms.

## Should-fix

- **S-a. gfx.rs:175, map_surface: mapping a surface that is already on the output
  again at another place does not mark its old place dirty.**
  - The surfaces underneath show there again in `published`, but Tiles never
    resend it, so the browser keeps the moved surface's old pixels.
  - Directed case (review_gfx_remap_moves): after the move, (4,4) is white in the
    published frame and not reported dirty.
  - Random runs: 803 frames with 1.3 M changed pixels outside `dirty` in 24,000.
    Everything else switching between one and several surfaces (map once, scaled
    map, delete, single to composite and back) gives 0.
  - I could not verify on Windows whether a desktop session ever remaps a monitor
    surface. Windows normally uses ResetGraphics for layout changes.
  - Fix: in map_surface, if `s.mapped` was set, mark the old rect dirty first.
  - Related, outside the protocol: CreateSurface on an id that is still mapped
    replaces it with no dirty mark. Marking the old rect in create_surface makes
    it harmless.
- **S-b. A codec that always fails repeats the refresh every 500 ms forever**
  (rdp.rs:2546–2560).
  - Examples: a deterministic decoder bug, or the "not supported" branch.
  - Each request is a suppress and resume output, so Windows redraws the whole
    screen twice a second for the rest of the session.
  - Fix: back off (double the interval after a refresh that failed again, up to
    about 10 s). Reset the interval after a frame with no failure.
- **S-c. ImageQuality marker written after the value, and its error ignored**
  (host.rs:1205 `let _ = Key::create(...PORTAL_STATE_KEY)`; host_setup.ps1:780–784
  in the same order).
  - If the value write succeeds and the marker write fails, the next start sees
    ImageQuality=1 with no marker and treats it as an administrator's value.
  - EGFX_LOSSLESS=off then never removes it.
  - Fix: write the marker first, and the value only if that worked. On off, delete
    only when the marker is present, as now.
- **S-d. host_setup.ps1:771–785, the `policies` repair ignores EGFX_LOSSLESS.**
  - It adds ImageQuality=1 whenever the value is absent, including after the
    portal removed it because EGFX_LOSSLESS=off.
  - The next portal start removes it again, and so on.
  - While it is set, every Remote Desktop client of that PC gets lossless
    graphics, not only the portal.
  - Fix: pass the setting to the script, or let only the portal set this value.
- **S-e. Uninstall and older builds** (no fix in code needed; document it).
  - The repository has no uninstall step. Removing the portal leaves
    ImageQuality=1 and `HKLM\SOFTWARE\Access Portal\ImageQualityManaged`.
    Document "set EGFX_LOSSLESS=off and start once before removing".
  - main never set ImageQuality. Only PCs that ran an earlier build of this PR are
    affected. Those builds (for example e4506dd, via `set_machine_dword` in
    tune_remote_desktop) wrote 1 with no marker and overwrote any administrator's
    value.
  - This version treats such a 1 as the administrator's, so it is never removed,
    and the original value is lost. Mention it in the release notes for test PCs.
- **S-f. Memory (question 8).** Measured with mem_sim.rs: three 1920×1080 lossless
  sessions, Linux RSS. Results:
  - Lossless state, no video: 141 MB, flat over 200 and 600 frames.
  - About 25 MB per session at creation: the compositor surface 8.3 MB, the
    published copy 8.3 MB, and the Tiles shadow 8.3 MB.
  - Windows' bitmap cache: 16 MB per session, bounded by SMALL_CACHE.
  - The Tiles frozen copy (8.3 MB, allocated at the first multi-batch sweep) and
    pack buffers.
  - Not in the test: the legacy `DecodedImage` (rdp.rs:1330) is still allocated
    at desktop size in lossless mode and never used, another 8.3 MB per session.
  - Each Tiles has its own packing pool of up to 7 threads.
  - With motion video: 438–457 MB with 29 active blocks, so about 10 MB per active
    OpenH264 block encoder (video.rs:415). It is freed when the block stops.
  - Nothing grows without limit. Per session the bound is set by the screen:
    512×512 blocks give 12 at 1080p and 40 at 4K, so up to about 120 MB, or
    about 400 MB at 4K, during full-screen motion.
  - That fits the 169 MB with three users. I could not reproduce the 7 MB figure
    for main (Windows working-set numbers differ from Linux RSS).
  - Fixes, in order of gain:
    - cap the number of concurrently active video blocks per session (for
      example 4), or encode the moving bounding box with one encoder;
    - drop the legacy image in lossless mode;
    - share one packing pool across sessions.

## Optional

- O-a. Diagnostic code left in the product:
  - `EGFX_ACK_MODE=suspend|immediate` (rdp.rs:1360). It is undocumented, and
    "suspend" turns off Windows' frame-ack wait for the rest of the session.
  - `key_trace` (rdp.rs:1398 and four other places): a debug log per key press.
  - `r5Trace` / `window.__r5_trace` (session.html:1108, 1156, 1239, 1360): a
    per-batch timing list exposed on the page.
  - `LosslessFrame.wire_ms`, `decode_us` and `start_at`, which only feed those
    logs.
  - Remove them, or put them behind one documented debug switch.
- O-b. Avc420/Avc444 in lossless mode only log and return (gfx.rs:760–775), with
  no `needs_refresh`. AVC_DISABLED should prevent them; set the flag for
  consistency.
- O-c. `vfail` carries no generation. A late vfail for generation g can stop the
  server's new generation g+1 without telling the page. It heals itself: the
  repaint tiles arrive after vstart, and tilePaintedAt stops the page's decoder.
  Sending `g` along makes it exact.
- O-d. A ClearCodec glyph *hit* reuses the stored output, whose uncovered pixels
  have alpha 0. It is drawn over the *current* surface. FreeRDP stores the
  composed pixels, so a hit restores them. This matters only for glyphs stored
  without a residual layer; I could not verify that without Windows.
- O-e. With several surfaces, `composite_to_published` copies every mapped
  surface in full at each EndFrame (16 MB per frame for two 1080p monitors).
  Copying only dirty rects, as the one-surface path does, would save CPU.

## Question 5: can acknowledgements stall for ever?

No permanent stall found by reading.
- Acks are attempted after every batch, every browser ack, every Windows frame
  and every tick (rdp.rs:1629, 1997, 2273, 2615, 2622).
- They wait only for `!dirty && !frozen` and browser acks for batches in flight.
- The page acks every batch, also on decode errors, from the draw chain and not
  from requestAnimationFrame. So a hidden tab keeps acking, only more slowly.
- A very slow link holds acks while batches drain; that is the intended
  backpressure.
- Resize and reactivation ack before clearing.
- A lost link ends the session; the page reconnects to a new one.
- A late browser ack from before a resize is ignored for `acked_seq`
  (`n <= sent_seq`). It can pop newer `in_flight` entries early, which only makes
  sending more permissive, never stuck.
- The one way to stop for good is a page that stops acking while the link stays
  open. I found no such path in the page code. A frozen browser tab resumes acking
  when it thaws.

## Question 7: README, .env.example and comments

- README:110 "presented atomically (incomplete groups are discarded rather than
  half-shown)". With bee2302, complete groups can also be dropped (must-fix A).
- README:528 "capped at 36,864 macroblocks across all monitors". The code caps
  each monitor (session.html:2742) and allows 2 × 36,864 for two monitors
  (session.html:2746).
- README:65 "No restart needed: ImageQuality = 1 applies to new RDP sessions at
  once". I could not verify this without Windows.
- README "On start ... and during host setup (host_setup.ps1)": the script sets it
  only in the `policies` repair, and also when EGFX_LOSSLESS=off (S-d).
- Text from main that is still true but was removed:
  - The "Don't display last signed-in" paragraph. The code still sets it, at
    host.rs:1113.
  - "Sessions already open keep their old setup until their user signs out, and
    the frame rate applies after a reboot". Still true for DWMFRAMEINTERVAL, per
    the host.rs:1094 doc comment, and it now reads as if nothing needs a restart.
  - "An idle screen sends nothing."
  - "the session loop serves the browser before the host".
  - "Tiles carry a batch sequence number ... a tile that arrives late is skipped".
  - The video packet fields (block, generation, sequence) and "a browser without
    WebCodecs H.264 simply gets the tile stream".
  - "The web page and signalling still need to be reachable by the user; only the
    session traffic goes direct".
  - These are worth keeping.
- .env.example matches the code (`EGFX_LOSSLESS=on` default, off removes only
  the portal's own value).
- No other comment found untrue. Dead code apart from O-a: none new. The remaining
  warnings (`created_at` on Windows; fit.rs constants and `restrict_access` on
  Linux) come from main.

## Tests run (Linux, release)

| test | result |
|---|---|
| PR's own `cargo test --release` (clean checkout) | 116 passed, 0 failed |
| Windows target `cargo check --tests` (x86_64-pc-windows-gnu) | passes; 1 warning from main (`created_at`) |
| tests/print_queue.js | 6 of 6 ok |
| tests/video_group_tear.js | 3 of 3 passed |
| tests/touch_gestures.js | not run (needs a browser page, as asked) |
| gfx_sim: no deletes, with deletes | 0 wrong, 0 outside dirty, 0 mid-frame leaks (36,000 frames) |
| gfx_sim: monitor deleted (recreated or not), offscreen deletes | 0 wrong, 0 outside dirty (36,000 frames) |
| gfx_sim: maps, scaled maps, deletes, one and several surfaces | 0 wrong, 0 outside dirty, 0 leaks (24,000 frames) |
| gfx_sim: remap of a mapped surface | 803 frames changed outside dirty (S-a) |
| tiles_sim random LAN + internet, 2 seed bases | 2 × 24,000 steps, 0 surface bad, 0 visible bad |
| tiles_sim2 model, closed loop with real page code, decode failures, 2 seed bases | 0 bad checks |
| closed loop with 60 ms image decodes | 4 × 2,000 steps, 0 bad checks |
| cache eviction in one wave; present starvation | 0 wrong; 300 of 300 presented |
| group_tear.js (M2) | 0, control 0 |
| group_pending.js (must-fix A) | replace 131,072 px old, vstop 131,072 px old, control 0; e4506dd 0 |
| hash_sim | old pair no longer collides; keys differ per cache |
| mem_sim | see S-f |

Not verified without Windows or a browser:
- whether Windows honours the suppress/resume redraw in lossless EGFX;
- whether Windows ever remaps a monitor surface (S-a) or sends residual-less
  ClearCodec glyphs (O-d);
- the "no restart needed" claim;
- real WebCodecs timings for must-fix A (the page driver's decoder is simulated);
- memory as Windows counts it.

## Harnesses added or changed this round (review/pr10)

- gfx_sim.rs: a check after every command, remaps, scaled maps, and the
  half-frame test now expecting the old frame.
- group_pending.js: must-fix A.
- mem_sim.rs: memory per session.
- hash_sim.rs: keyed hash.
- page_driver.js: DECODE_MS, to slow image decodes.
- tiles_sim.rs: key_rgb with keys.
