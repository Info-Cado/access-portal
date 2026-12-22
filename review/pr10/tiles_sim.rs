// Review simulation for PR 10 (not part of the PR). Included into src/tiles.rs of
// the PR's tree with:
//   #[cfg(test)] #[path = "/absolute/path/to/review/pr10/tiles_sim.rs"] mod review_sim;
// then: cargo test --release --lib review_ -- --nocapture
// (REVIEW_TRACE=/some/file.bin also writes the trace that page_sim.js replays)
// Random screen changes -> Tiles::next_batch -> a model of the page (offscreen
// surface, visible canvas, tile cache) -> pixel-by-pixel comparison with the
// real screen once the server has nothing left to send.
use super::*;
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::cell::RefCell;

thread_local! {
    /// When set, every batch (images turned into raw RGB so Node needs no
    /// decoder) and every checkpoint (SHA-256 of the exact screen) is recorded
    /// for the page replay in page_sim.js.
    static TRACE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

fn raw(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + rgb.len());
    v.extend_from_slice(&(w as u16).to_le_bytes());
    v.extend_from_slice(&(h as u16).to_le_bytes());
    v.extend_from_slice(rgb);
    v
}

fn trace_push(kind: u8, bytes: &[u8]) {
    TRACE.with(|t| {
        if let Some(t) = t.borrow_mut().as_mut() {
            t.push(kind);
            t.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            t.extend_from_slice(bytes);
        }
    });
}

struct Page {
    w: usize,
    surf: Vec<u8>,
    visible: Vec<u8>,
    cache: HashMap<u16, (usize, usize, Vec<u8>)>,
    /// Fault injection: decode of a cache-store PNG fails (createImageBitmap rejects).
    fail_store_every: usize,
    stores: usize,
}

fn png_rgb(data: &[u8]) -> (usize, usize, Vec<u8>) {
    let mut dec = png::Decoder::new(std::io::Cursor::new(data));
    dec.set_transformations(png::Transformations::EXPAND);
    let mut r = dec.read_info().unwrap();
    let mut buf = vec![0; r.output_buffer_size().unwrap()];
    let info = r.next_frame(&mut buf).unwrap();
    buf.truncate(info.buffer_size());
    (info.width as usize, info.height as usize, buf)
}

fn jpeg_dims(d: &[u8]) -> (usize, usize) {
    let mut i = 2;
    while i + 9 < d.len() {
        if d[i] == 0xFF && (d[i + 1] == 0xC0 || d[i + 1] == 0xC2) {
            let h = u16::from_be_bytes([d[i + 5], d[i + 6]]) as usize;
            let w = u16::from_be_bytes([d[i + 7], d[i + 8]]) as usize;
            return (w, h);
        }
        let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        i += 2 + len;
    }
    panic!("no SOF in jpeg");
}

impl Page {
    fn new(w: usize, h: usize) -> Self {
        Self { w, surf: vec![0; w * h * 3], visible: vec![0; w * h * 3], cache: HashMap::new(), fail_store_every: 0, stores: 0 }
    }
    fn blit(&mut self, x: usize, y: usize, pw: usize, ph: usize, src: &[u8]) {
        let rows = self.surf.len() / 3 / self.w;
        if x + pw > self.w || y + ph > rows {
            // A bitmap bigger than the space left: the page's canvas clips it.
            let cw = self.w.saturating_sub(x).min(pw);
            for r in 0..ph.min(rows.saturating_sub(y)) {
                let d = ((y + r) * self.w + x) * 3;
                self.surf[d..d + cw * 3].copy_from_slice(&src[r * pw * 3..r * pw * 3 + cw * 3]);
            }
            return;
        }
        for r in 0..ph {
            let d = ((y + r) * self.w + x) * 3;
            self.surf[d..d + pw * 3].copy_from_slice(&src[r * pw * 3..(r + 1) * pw * 3]);
        }
    }
    /// `truth` (RGBA) is used only to paint a JPEG as "close but not exact".
    fn apply(&mut self, batch: &[u8], truth: &[u8]) {
        let count = u16::from_le_bytes([batch[5], batch[6]]) as usize;
        let flags = batch[7];
        let mut off = 8;
        let mut tr: Vec<u8> = batch[..8].to_vec();
        let mut put = |x: usize, y: usize, fmt: u8, payload: &[u8]| {
            tr.extend_from_slice(&(x as u16).to_le_bytes());
            tr.extend_from_slice(&(y as u16).to_le_bytes());
            tr.push(fmt);
            tr.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            tr.extend_from_slice(payload);
        };
        for _ in 0..count {
            let x = u16::from_le_bytes([batch[off], batch[off + 1]]) as usize;
            let y = u16::from_le_bytes([batch[off + 2], batch[off + 3]]) as usize;
            let fmt = batch[off + 4];
            let len = u32::from_le_bytes(batch[off + 5..off + 9].try_into().unwrap()) as usize;
            let data = &batch[off + 9..off + 9 + len];
            off += 9 + len;
            match fmt {
                FMT_PNG => {
                    let (pw, ph, b) = png_rgb(data);
                    put(x, y, FMT_PNG, &raw(pw, ph, &b));
                    self.blit(x, y, pw, ph, &b);
                }
                FMT_JPEG => {
                    let (pw, ph) = jpeg_dims(data);
                    let mut lossy = Vec::with_capacity(pw * ph * 3);
                    for r in 0..ph {
                        for c in 0..pw {
                            let s = ((y + r) * self.w + x + c) * 4;
                            lossy.extend_from_slice(&[truth[s] ^ 1, truth[s + 1] ^ 1, truth[s + 2] ^ 1]);
                        }
                    }
                    put(x, y, FMT_JPEG, &raw(pw, ph, &lossy));
                    for r in 0..ph {
                        for c in 0..pw {
                            let s = ((y + r) * self.w + x + c) * 4;
                            let d = ((y + r) * self.w + x + c) * 3;
                            for k in 0..3 {
                                self.surf[d + k] = truth[s + k] ^ 1; // lossy: off by one bit
                            }
                        }
                    }
                }
                FMT_SOLID => {
                    let pw = u16::from_le_bytes([data[0], data[1]]) as usize;
                    let ph = u16::from_le_bytes([data[2], data[3]]) as usize;
                    put(x, y, FMT_SOLID, data);
                    let px: Vec<u8> = data[4..7].repeat(pw * ph);
                    self.blit(x, y, pw, ph, &px);
                }
                FMT_PNG_STORE => {
                    let slot = u16::from_le_bytes([data[0], data[1]]);
                    self.stores += 1;
                    if self.fail_store_every > 0 && self.stores % self.fail_store_every == 0 {
                        // Same as session.html: a failed decode draws nothing and
                        // leaves the old bitmap in the slot.
                        continue;
                    }
                    let (pw, ph, b) = png_rgb(&data[2..]);
                    let mut p = slot.to_le_bytes().to_vec();
                    p.extend_from_slice(&raw(pw, ph, &b));
                    put(x, y, FMT_PNG_STORE, &p);
                    self.blit(x, y, pw, ph, &b);
                    self.cache.insert(slot, (pw, ph, b));
                }
                FMT_CACHE_HIT => {
                    let slot = u16::from_le_bytes([data[0], data[1]]);
                    put(x, y, FMT_CACHE_HIT, data);
                    // Same as session.html: an empty slot draws nothing.
                    if let Some((pw, ph, b)) = self.cache.get(&slot).cloned() {
                        self.blit(x, y, pw, ph, &b);
                    }
                }
                5 => {
                    // FMT_COPY (added in round 2): [src_x][src_y][w][h], same-surface copy.
                    let g = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]) as usize;
                    let (sx, sy, pw, ph) = (g(0), g(2), g(4), g(6));
                    put(x, y, 5, data);
                    let mut tmp = Vec::with_capacity(pw * ph * 3);
                    for r in 0..ph {
                        let s = ((sy + r) * self.w + sx) * 3;
                        tmp.extend_from_slice(&self.surf[s..s + pw * 3]);
                    }
                    self.blit(x, y, pw, ph, &tmp);
                }
                f => panic!("fmt {f}"),
            }
        }
        drop(put);
        trace_push(1, &tr);
        if flags & BATCH_FLAG_PRESENT != 0 {
            self.visible.copy_from_slice(&self.surf);
        }
    }
    fn diff(buf: &[u8], frame: &[u8]) -> usize {
        buf.chunks_exact(3).zip(frame.chunks_exact(4)).filter(|(a, b)| a[..] != b[..3]).count()
    }
}

#[derive(Default, Debug)]
struct Outcome {
    steps: usize,
    checks: usize,
    batches: usize,
    hits: usize,
    surf_bad: usize,
    visible_bad: usize,
    first_surf_bad: Option<usize>,
    first_visible_bad: Option<usize>,
    worst_visible_px: usize,
}

fn rect_fill(frame: &mut [u8], w: usize, x: usize, y: usize, rw: usize, rh: usize, mut f: impl FnMut(usize, usize) -> [u8; 3]) {
    for r in y..y + rh {
        for c in x..x + rw {
            let p = (r * w + c) * 4;
            frame[p..p + 3].copy_from_slice(&f(c, r));
        }
    }
}

fn run(seed: u64, lan: bool, steps: usize, budget: usize, fail_store_every: usize) -> Outcome {
    let (w, h) = (700usize, 520usize);
    let mut rng = StdRng::seed_from_u64(seed + seed_base());
    let mut frame = vec![255u8; w * h * 4];
    let mut tiles = Tiles::new(w as u16, h as u16, frame.len(), lan);
    tiles.set_lossless_link(lan && rng.gen_bool(0.3));
    let mut page = Page::new(w, h);
    page.fail_store_every = fail_store_every;
    // A few whole screens to go back to (closing a dialog, switching tabs).
    let saved: Vec<Vec<u8>> = (0..3)
        .map(|k| {
            let mut f = vec![0u8; w * h * 4];
            rect_fill(&mut f, w, 0, 0, w, h, |c, r| {
                if (r % 14 < 9) && ((c * (7 + k) + r * 3) % 11 < 4) { [20, 20, 20] } else { [250 - k as u8 * 30, 250, 255] }
            });
            f
        })
        .collect();
    let mut seq = 0u32;
    let mut out = Outcome::default();
    // Windows paints the whole screen at the start.
    tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: (w - 1) as u16, bottom: (h - 1) as u16 });
    let palette = [[255u8, 255, 255], [20, 20, 20], [0, 120, 215], [240, 240, 240], [200, 30, 30]];
    for step in 0..steps {
        out.steps += 1;
        // 1. Windows draws something and marks it.
        let x = rng.gen_range(0..w);
        let y = rng.gen_range(0..h);
        let rw = rng.gen_range(1..=(w - x).min(400));
        let rh = rng.gen_range(1..=(h - y).min(400));
        match rng.gen_range(0..6) {
            0 => {
                let c = palette[rng.gen_range(0..palette.len())];
                rect_fill(&mut frame, w, x, y, rw, rh, |_, _| c);
            }
            1 => {
                let (a, b) = (palette[rng.gen_range(0..5)], palette[rng.gen_range(0..5)]);
                let k = rng.gen_range(3..13);
                rect_fill(&mut frame, w, x, y, rw, rh, |c, r| if (c * 7 + r * 3) % k < 3 { a } else { b });
            }
            2 => {
                let s: u32 = rng.gen();
                rect_fill(&mut frame, w, x, y, rw, rh, |c, r| {
                    let v = (c as u32).wrapping_mul(2654435761) ^ (r as u32).wrapping_mul(40503) ^ s;
                    [(v >> 3) as u8, (v >> 11) as u8, (v >> 19) as u8]
                });
            }
            3 => {
                // back to a saved screen, whole or a part
                let src = &saved[rng.gen_range(0..saved.len())];
                let (x, y, rw, rh) = if rng.gen_bool(0.5) { (0, 0, w, h) } else { (x, y, rw, rh) };
                for r in y..y + rh {
                    let p = (r * w + x) * 4;
                    frame[p..p + rw * 4].copy_from_slice(&src[p..p + rw * 4]);
                }
                tiles.mark(&InclusiveRectangle { left: x as u16, top: y as u16, right: (x + rw - 1) as u16, bottom: (y + rh - 1) as u16 });
                continue_flush(&mut tiles, &mut page, &frame, &mut seq, &mut rng, lan, budget, &mut out);
                continue;
            }
            4 => {} // a mark without a pixel change (Windows redrew the same thing)
            _ => {
                let c = palette[rng.gen_range(0..palette.len())];
                rect_fill(&mut frame, w, x, y, rw.min(3), rh, |_, _| c); // caret-sized change
            }
        }
        tiles.mark(&InclusiveRectangle { left: x as u16, top: y as u16, right: (x + rw - 1) as u16, bottom: (y + rh - 1) as u16 });
        continue_flush(&mut tiles, &mut page, &frame, &mut seq, &mut rng, lan, budget, &mut out);

        // 2. Sometimes the screen goes still: the server drains and sharpens; then
        // what the page shows must be exactly the screen.
        if rng.gen_bool(0.08) || step + 1 == steps {
            let mut guard = 0;
            loop {
                let dirty = tiles.has_dirty();
                let lossy = tiles.has_lossy();
                if !dirty && !lossy {
                    break;
                }
                let refine = !dirty && lossy;
                let b = if refine && lan { LAN_REFINE } else { budget };
                if let Some(batch) = tiles.next_batch(&frame, w * 4, 4, seq.wrapping_add(1), b, refine, &[]) {
                    seq += 1;
                    out.batches += 1;
                    out.hits += count_fmt(&batch, FMT_CACHE_HIT);
                    page.apply(&batch, &frame);
                }
                guard += 1;
                assert!(guard < 10_000, "server never settles");
            }
            out.checks += 1;
            {
                let rgb: Vec<u8> = frame.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
                let mut hd = Sha256::new();
                hd.update(&rgb);
                let mut hsh: Vec<u8> = hd.finalize().to_vec();
                let mut hv = Sha256::new();
                hv.update(&page.visible);
                hsh.extend_from_slice(&hv.finalize());
                trace_push(2, &hsh);
            }
            if Page::diff(&page.surf, &frame) > 0 {
                if std::env::var("SIMDBG").is_ok() {
                    let i = page.surf.chunks_exact(3).zip(frame.chunks_exact(4)).position(|(a, b)| a[..] != b[..3]).unwrap();
                    eprintln!("step {step}: first bad px ({}, {}) page {:?} screen {:?}; bad px {}", i % w, i / w, &page.surf[i*3..i*3+3], &frame[i*4..i*4+3], Page::diff(&page.surf, &frame));
                }
                out.surf_bad += 1;
                out.first_surf_bad.get_or_insert(step);
            }
            let vb = Page::diff(&page.visible, &frame);
            if vb > 0 {
                out.visible_bad += 1;
                out.first_visible_bad.get_or_insert(step);
                out.worst_visible_px = out.worst_visible_px.max(vb);
                // The page stays like this until something else changes: resync
                // the model so later checks count new faults only.
                page.visible.copy_from_slice(&page.surf);
            }
        }
    }
    out
}

const LAN_REFINE: usize = 128 * 1024;

fn count_fmt(batch: &[u8], want: u8) -> usize {
    let count = u16::from_le_bytes([batch[5], batch[6]]) as usize;
    let (mut off, mut n) = (8, 0);
    for _ in 0..count {
        if batch[off + 4] == want {
            n += 1;
        }
        let len = u32::from_le_bytes(batch[off + 5..off + 9].try_into().unwrap()) as usize;
        off += 9 + len;
    }
    n
}

/// Up to a few batches go out between two host updates (MAX_IN_FLIGHT, acks).
#[allow(clippy::too_many_arguments)]
fn continue_flush(tiles: &mut Tiles, page: &mut Page, frame: &[u8], seq: &mut u32, rng: &mut StdRng, lan: bool, budget: usize, out: &mut Outcome) {
    let n = rng.gen_range(0..3);
    for _ in 0..n {
        if !tiles.has_dirty() {
            // In rdp.rs refine on the local network waits for a still screen.
            if !(tiles.has_lossy() && (!lan || rng.gen_bool(0.3))) {
                return;
            }
        }
        let refine = !tiles.has_dirty() && tiles.has_lossy();
        let b = if refine && lan { LAN_REFINE } else { budget };
        if let Some(batch) = tiles.next_batch(frame, page.w * 4, 4, seq.wrapping_add(1), b, refine, &[]) {
            *seq += 1;
            out.batches += 1;
            out.hits += count_fmt(&batch, FMT_CACHE_HIT);
            page.apply(&batch, frame);
        }
    }
}

/// Shift every seed (REVIEW_SEED_BASE), to run new cases rather than the same ones.
fn seed_base() -> u64 {
    std::env::var("REVIEW_SEED_BASE").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

#[test]
fn review_random_lan() {
    let mut total = Outcome::default();
    for seed in 0..6 {
        let o = run(seed, true, 2000, 64 * 1024 * 1024, 0);
        eprintln!("lan seed {seed}: {o:?}");
        total.steps += o.steps;
        total.surf_bad += o.surf_bad;
        total.visible_bad += o.visible_bad;
    }
    eprintln!("LAN total steps {} surf_bad {} visible_bad {}", total.steps, total.surf_bad, total.visible_bad);
    assert_eq!(total.surf_bad + total.visible_bad, 0);
}

#[test]
fn review_random_internet() {
    let mut total = Outcome::default();
    for seed in 100..106 {
        let o = run(seed, false, 2000, 48 * 1024, 0);
        eprintln!("internet seed {seed}: {o:?}");
        total.steps += o.steps;
        total.surf_bad += o.surf_bad;
        total.visible_bad += o.visible_bad;
    }
    eprintln!("INTERNET total steps {} surf_bad {} visible_bad {}", total.steps, total.surf_bad, total.visible_bad);
    assert_eq!(total.surf_bad, 0, "offscreen surface must always end exact");
    assert_eq!(total.visible_bad, 0, "visible canvas must always end exact");
}

// Open loop: this page model never asks for a repair, so since a423d84 (repair on
// `ack {bad:1}`) it can only show that a failed store spreads. The closed-loop
// review2_decode_failures in tiles_sim2.rs replaces it.
#[test]
#[ignore]
fn review_store_decode_failure() {
    // One cache-store decode in 50 fails in the browser.
    let o = run(7, true, 2000, 64 * 1024 * 1024, 50);
    eprintln!("store-failure: {o:?}");
    assert_eq!(o.surf_bad, 0, "a failed cache store leaves wrong pixels");
}

/// Minimal deterministic case for the missing present: a heavy first tile takes
/// the whole 48 KB budget, the remaining marked tiles did not really change.
#[test]
fn review_present_never_sent() {
    let (w, h) = (1024usize, 512usize);
    let mut frame = vec![255u8; w * h * 4];
    let mut tiles = Tiles::new(w as u16, h as u16, frame.len(), false);
    let mut page = Page::new(w, h);
    // Start: white screen, fully synced.
    tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: (w - 1) as u16, bottom: (h - 1) as u16 });
    let b = tiles.next_batch(&frame, w * 4, 4, 1, 48 * 1024, false, &[]).unwrap();
    page.apply(&b, &frame);
    assert_eq!(Page::diff(&page.visible, &frame), 0);
    // Windows repaints the whole screen; only the first tile really changes (a
    // 256-grey picture: palette PNG, lossless, bigger than the 48 KB budget).
    rect_fill(&mut frame, w, 0, 0, 256, 256, |c, r| {
        let v = ((c as u32).wrapping_mul(2654435761) ^ (r as u32).wrapping_mul(40503)) >> 7;
        [v as u8, v as u8, v as u8]
    });
    tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: (w - 1) as u16, bottom: (h - 1) as u16 });
    let mut seq = 2;
    let mut sent = 0;
    loop {
        let refine = !tiles.has_dirty() && tiles.has_lossy();
        if !tiles.has_dirty() && !refine { break; }
        if let Some(b) = tiles.next_batch(&frame, w * 4, 4, seq, 48 * 1024, refine, &[]) {
            eprintln!("batch {seq}: {} bytes, present={}", b.len(), b[7] & 1);
            page.apply(&b, &frame);
            seq += 1;
            sent += 1;
        } else {
            eprintln!("next_batch returned None (dirty={}, lossy={})", tiles.has_dirty(), tiles.has_lossy());
        }
        if sent > 20 { break; }
    }
    eprintln!("surface wrong px: {}, visible wrong px: {}", Page::diff(&page.surf, &frame), Page::diff(&page.visible, &frame));
    assert_eq!(Page::diff(&page.visible, &frame), 0, "visible canvas left in the old state");
}

/// Writes the trace replayed by page_sim.js (path in REVIEW_TRACE).
#[test]
fn review_dump_trace() {
    let Ok(path) = std::env::var("REVIEW_TRACE") else { return };
    let mut all = Vec::new();
    for (seed, lan, budget) in [(11u64, true, 64 * 1024 * 1024), (12, false, 48 * 1024), (13, true, 64 * 1024 * 1024), (14, false, 48 * 1024)] {
        TRACE.with(|t| *t.borrow_mut() = Some(Vec::new()));
        let o = run(seed, lan, 3000, budget, 0);
        assert_eq!(o.surf_bad, 0);
        let t = TRACE.with(|t| t.borrow_mut().take().unwrap());
        all.extend_from_slice(&(t.len() as u64).to_le_bytes());
        all.extend_from_slice(&t);
        eprintln!("trace seed {seed}: {o:?}");
    }
    std::fs::write(path, all).unwrap();
}

/// A screen that keeps changing faster than one 48 KB batch can carry: count
/// how many batches tell the page to show its surface.
#[test]
fn review_present_starvation() {
    let (w, h) = (1024usize, 768usize);
    let mut frame = vec![255u8; w * h * 4];
    let mut tiles = Tiles::new(w as u16, h as u16, frame.len(), false);
    let mut seq = 1;
    let (mut batches, mut presents) = (0, 0);
    for step in 0..300u32 {
        // Two 256x256 areas of a 256-grey picture change per step (a scrolling list
        // with shading, an animation): about 2 x 65 KB lossless.
        for k in 0..2u32 {
            let tx = ((step * 2 + k) % 4) as usize * 256;
            let ty = ((step * 2 + k) / 4 % 3) as usize * 256;
            rect_fill(&mut frame, w, tx, ty, 256, 256, |c, r| {
                let v = ((c as u32 ^ step).wrapping_mul(2654435761) ^ (r as u32).wrapping_mul(40503)) >> 7;
                [v as u8, v as u8, v as u8]
            });
            tiles.mark(&InclusiveRectangle { left: tx as u16, top: ty as u16, right: (tx + 255) as u16, bottom: (ty + 255) as u16 });
        }
        if let Some(b) = tiles.next_batch(&frame, w * 4, 4, seq, 48 * 1024, false, &[]) {
            seq += 1;
            batches += 1;
            presents += usize::from(b[7] & 1);
        }
    }
    eprintln!("starvation: {batches} batches, {presents} presented");
    assert!(presents > 0, "the page never shows anything while the screen keeps changing");
}

/// Cost of the new SHA-256 key on the session's own thread: a whole 4K screen.
#[test]
fn review_hash_cost() {
    let rgb = vec![0x5au8; 3840 * 2160 * 3];
    let t = std::time::Instant::now();
    let mut n = 0;
    for chunk in rgb.chunks(256 * 256 * 3) {
        n += TileCache::key_rgb([1, 2], 256, 256, chunk)[0] as usize;
    }
    eprintln!("sha256 of a 4K screen in 256x256 tiles: {:.1} ms ({n})", t.elapsed().as_secs_f64() * 1000.0);
    let frame = vec![0x5au8; 3840 * 2160 * 4];
    let mut tiles = Tiles::new(3840, 2160, frame.len(), true);
    let mut f2 = frame.clone();
    for (i, p) in f2.chunks_exact_mut(4).enumerate() { p[0] = (i % 251) as u8; p[1] = (i / 3840 % 7) as u8 * 30; }
    tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: 3839, bottom: 2159 });
    let t = std::time::Instant::now();
    let b = tiles.next_batch(&f2, 3840 * 4, 4, 1, 64 << 20, false, &[]).unwrap();
    eprintln!("LAN next_batch, whole 4K change: {:.1} ms, {} KB", t.elapsed().as_secs_f64() * 1000.0, b.len() / 1024);
}
