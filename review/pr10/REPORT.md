Review of PR 10, commit 45a608c (branch t3/less-data-low-latency-native-resolution)

VERDICT: FIX FIRST. Three faults can leave part of the screen in an old state
(the worst kind of fault here). Two of them were confirmed by running the PR's own code.

MUST FIX
1. A finished screen change may never be shown (src/tiles.rs:343-350).
   A batch gets the "present" flag only if no dirty tiles are left
   (present = refine || !has_dirty()). If a batch ends because it hit the budget
   (present=0), and the next call finds nothing really changed in the remaining
   tiles (Windows redrew the same pixels, or the tiles are under a video block),
   next_batch returns None. No batch with the present flag is ever sent. The page has
   the right pixels off screen but shows the old picture until something else
   changes. Confirmed: review_present_never_sent (screen 1024x512, 48 KB budget,
   whole screen marked, one 256-grey tile changed): surface 0 wrong, visible canvas
   65,277 wrong pixels. Also found on its own by the random run (internet seed 12,
   84,784 wrong pixels). Sure: high.
   Fix: remember "frame not presented yet" in Tiles. When nothing is left to send
   and that flag is set, send a batch with no tiles (count 0) and the present flag.
   The page already handles count 0.
2. Present starvation while the screen keeps changing (src/tiles.rs:349).
   If Windows changes more per batch than the 48 KB budget carries (tile path on the
   internet: browsers without H.264, or the fallback), has_dirty() is true after every
   batch, so no batch presents and the visible picture freezes.
   Confirmed: review_present_starvation (two 256x256 areas changing per step) sent
   300 batches and 0 presents. Sure: high for the code. How often it happens depends on
   how much the tile path is used on the internet. The 64 MB LAN budget makes it unlikely there.
   Fix: also present when the cursor finishes a full sweep (every tile that was dirty
   at the start of the sweep has been sent once), or at least every ~100 ms.
3. A failed image decode is never repaired, and the cache spreads it
   (src/session.html:977, 987, 1008).
   If createImageBitmap fails for a fmt 3 (store) tile, the slot keeps its old bitmap
   (or stays empty). The server believes the slot holds the new tile, so every later
   fmt 4 hit draws wrong pixels, or nothing. The batch is acknowledged as drawn and
   nothing asks for a repaint. A failed fmt 0/1 decode was already unrepaired before
   this PR; the cache makes one failure last much longer.
   Confirmed: page_sim.js with 1 decode in 500 failing (24 of 12,182 decodes) gave
   wrong pixels at 22 of 799 checkpoints, all lasting. review_store_decode_failure (Rust
   model, 1 store in 50 failing): 48 of 121 checks wrong.
   Sure: high that nothing repairs it. Low that decodes fail often (memory pressure,
   GPU process restart, a phone in the background).
   Fix: when a decode fails, delete tileCache[slot]. Treat a fmt 4 hit on an empty
   slot as a failure too. Tell the server ({t:"ack", n, bad:1} or {t:"redraw"}). The
   server then calls invalidate() on the whole screen and empties its TileCache.

SHOULD FIX / CHECK ON DEVICES
4. H.264 timeout raised from 40 ms to 250 ms (src/session.html:769). The graphics
   queue is serial. A decoder that holds a picture until the next chunk arrives
   (the case the comment names) now stalls every frame for 250 ms, so at most ~4 fps,
   where it was ~25 fps. A lower timeout lets a late picture paint over later
   operations in the wrong order, so the real fix is to stop blocking on output
   (queue the ops of the next frame behind the late picture, not its decode).
   Sure: medium. Needs gstats.timeouts on Android Chrome, Firefox and Safari.
5. Faster connection setup (src/session.html:1073, 1135-1142; src/transport.rs:321-325).
   The fallback is 3.5 s from the start of the attempt, not 2 s (it was 8 s). That time
   includes up to 1.2 s of gathering on each side. After host candidates the browser
   stops 300 ms after the last candidate, so a STUN reply slower than that (mobile,
   distant STUN) gives no srflx candidate. After srflx it stops at 150 ms, which usually
   cuts the TURN relay candidates (allocation takes two round trips). At 300 ms RTT,
   ICE + DTLS + SCTP alone take ~1.2-1.8 s. If the portal is publicly reachable, a
   direct path still works without the client's srflx. A portal behind NAT, or one
   that needs TURN, will fall back to WebSocket more often, and the page never upgrades
   later (only a reconnect retries).
   Suggest: start WebSocket and WebRTC together and switch to the data channel when it
   opens, or keep an 8 s budget. Wait for gathering to complete, or for srflx plus a
   relay candidate when TURN is set, before the quiet window starts. Sure: medium.
6. CPU: SHA-256 of every changed box runs on the session's own thread
   (src/tiles.rs:311), before the parallel packing, even for boxes that will become
   JPEG or are too small to cache. Measured with SHA-NI: 27.9 ms per full 4K screen.
   A whole 4K LAN change took 196 ms in next_batch here (4 vCPU). For 20 users at the
   new native 4K default, that adds up, on top of 2 x 33 MB (image + shadow) per 4K
   session. Move the hash into the pack workers, and hash only boxes that may be stored.

OPTIONAL / LOW
7. The size caps count pixels, not macroblocks (src/session.html:505,
   src/rdp.rs:162-164). sizes_sim.js found 120,064 window size and pixel ratio
   combinations above the 36,864-MB limit of level 5.2. Example: inner 3924x2397 at
   dpr 1 gives 3924x2396 = 36,900 MBs. Cap ceil(w/16)*ceil(h/16) <= 36864 on both sides.
   Two screens: each monitor is capped, the whole desktop is not (up to 4 x 4096 wide,
   ~157 MB image + 157 MB shadow per session). Cap the total area.
8. Second screen: nativeMatch requires !screens (src/session.html:326), so the main
   window is always resampled (slightly soft text) while screen 2 is open. Compare
   shownW instead.
9. gpresent() copies only the dirty box (src/session.html:793). Anything that clears
   the visible canvas outside the graphics queue (a "size" message after the surfaces
   were drawn, 2D context loss) is not repaired until those pixels change. Do a full
   present on contextrestored, after a size change, and from time to time.
10. Small tearing paths: H.264 motion-block output copies its region of the
    unpresented tile surface to the screen, and visibilitychange calls tilePresent()
    mid-frame (src/session.html:2348). Both can show half of a multi-batch frame.
11. Stale comments say the direct channel is unordered (src/session.html:627, 907;
    src/rdp.rs:146). It is created ordered and reliable (session.html:1070), and the
    chunk reassembly depends on that.
12. Settings: "fit" was stored only when the user toggled it, so moving to "fit2"
    discards only explicit choices, not old defaults (see point 8). Keep "fit"; the
    new default already reaches everyone who never touched it.

THE 8 POINTS
1. Tile cache. Both channels are reliable and ordered (DC ordered:true, no
   maxRetransmits, the server never drops a message; WebSocket is TCP). The key is
   SHA-256 over (w, h, RGB): long enough. Size is in the key. Format: only lossless
   PNG is stored, and hits are exact pixels. Reconnect, reload, resize, second screen
   (reactivation): the server rebuilds Tiles (empty cache) and the page clears its
   cache on "size" and on link loss, so the two sides start empty together. A stale
   page slot is harmless because the server always stores before it hits. Full cache:
   192 slots, round robin, the same index on both sides. Eviction inside one batch is
   safe because the page applies jobs in order. Hidden tab: processing continues.
   The only disagreement is a failed decode (must-fix 3), and nothing repairs it.
   24,000 random steps (LAN + internet, ~3,000 cache hits, evictions included): no
   wrong pixel. The same stream through the real page code also had none.
2. Lossy then lossless refinement: I found no order that leaves a tile lossy.
   A partial lossless box keeps lossy set, and refine/force send the whole tile.
   Random runs with JPEG modelled as "off by one bit": the surface was exact at all
   ~1,600 still points. (Already true before this PR: on the LAN, refine waits for
   150 ms of a completely still screen, so a constant animation anywhere delays it.)
3. Whole-batch presentation: one promise chain, so batches are handled in arrival
   order and each is drawn whole before it presents. Slow and overlapping decodes were
   tested with random 0-3 ms delays and batches arriving mid-decode: 7,264 batches,
   acks all in order, and the visible canvas matched the protocol model at all 799
   checkpoints. "Never shown" is possible (must-fix 1 and 2). "Half shown" is limited
   to item 10. A batch shown twice does no harm.
4. H.264: the joined EndFrame is presented after its picture, after the timeout, on
   a decode error or on a skipped non-key picture, so the frame is always
   acknowledged. A late picture is drawn and presented when it arrives. Risks: item 4
   (rate), and item 9 (dirty present). Already true before this PR: a decoder that
   silently drops an output misattributes later rectangles, because waiting[] is
   matched by order.
5. Sizes: the page sizes its canvas from the size Windows granted ("size" / gfx
   reset), and nativeMatch allows 6 px. On a computer with Fit on, the canvas is
   placed on whole device pixels (canvas.width/dpr, left rounded to 1/dpr), which in
   theory gives no resampling. Only real screens can prove that at 1.25/1.5/1.75.
   The scales match the Windows steps, and DeviceScaleFactor is 100/140/180 as the spec
   requires. Very small windows are clamped to 320. Problems: items 7 and 8.
6. Connection: yes, a relayed session becomes more likely on slow or mobile links and
   behind NAT (item 5). Not measurable here.
7. Memory/CPU: the server's tile cache is tiny (192 x 32 B). Tiles and the video
   encoder are now created lazily (good). Costs: item 6, plus native 4K by default.
   Browser: up to 192 x 256 KB = ~50 MB of ImageBitmaps, plus one more full-size
   canvas (33 MB at 4K). This matters on phones. A hostile browser is bounded by size
   clamps and take(4). The total of 4 monitors is not capped (item 7). Already true
   before this PR: messages from the browser go into an unbounded queue.
8. Settings: deployments whose .env still has SESSION_SIZE=1920x1080 (the old
   example) keep a fixed size on computers. Deployments with nothing set move to
   native. Phones are unchanged (Fit on). A user who had explicitly turned Fit on
   while the server has a fixed size loses that choice once, and so does a phone user
   who had turned it off (item 12).

WHAT I RAN
- cargo test (PR tree): 29 passed, 0 failed.
- tests/touch_page.py + touch_gestures.js in headless Chromium: 35 of 36 passed.
  Test 13 (focus back on the menu button) also fails on main, so it predates this PR.
- review/pr10/tiles_sim.rs (included into the PR's tiles.rs as a test module):
  review_random_lan / review_random_internet: 6 seeds x 2,000 steps each (24,000
  steps), random fills, text, photos, returns to earlier screens, marks without
  change, partial carets, random batches between changes; pixel-exact at every still
  point: pass. review_present_never_sent: fails (item 1).
  review_present_starvation: fails (item 2). review_store_decode_failure: fails
  (item 3). review_hash_cost: timings above.
- review/pr10/page_sim.js: the page's own onBinary/tile code cut from
  session.html at run time, run in Node with a canvas stand-in. It replays 12,000
  steps / 7,264 batches the real server code produced (images turned into raw RGB),
  with random decode delays. Result: 0 differences from the model, 1 from the real
  screen (item 1). With failures injected: item 3.
- review/pr10/sizes_sim.js: the page's wantedSize() over ~110k window sizes x 12 pixel
  ratios, for computer and phone: item 7.

ONLY A REAL PC OR PHONE CAN PROVE
- No resampling at dpr 1.25/1.5/1.75 and at browser zoom levels (compare screenshots
  pixel by pixel); what size and scale Windows really grants.
- gstats.timeouts and fps on Android Chrome, iOS Safari and Firefox (item 4).
- Direct vs relayed rate on mobile and NAT'd networks with the new timers (item 5).
- How often createImageBitmap fails under memory pressure on phones; the memory used by
  the browser cache.
- The level 5.2 edge sizes and two-screen layouts against the Windows encoder and the
  hardware decoders.
