//! Randomized and deterministic end-to-end tile pipeline simulator.
//!
//! Models the browser's offscreen surface, visible canvas, tile cache, exact
//! `FMT_COPY` surface copy, lossy JPEG tiles, video-block skips, budget splits,
//! frame markers, and forced decode failures. Asserts that at every still point
//! the **visible** canvas matches Windows' framebuffer pixel-for-pixel.
//!
//! Fast by default (`SIM_STEPS=400`, 3 seeds). Set `SIM_STEPS=2000` (or higher)
//! for long stress runs, and `REVIEW_TRACE=/path/file.bin` to export a replay
//! trace for Node/browser harness verification.

use super::*;
use sha2::{Digest as _, Sha256};
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::cell::RefCell;

thread_local! {
    static TRACE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

fn sim_steps(default: usize) -> usize {
    std::env::var("SIM_STEPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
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

struct Page {
    w: usize,
    surf: Vec<u8>,
    visible: Vec<u8>,
    cache: HashMap<u16, (usize, usize, Vec<u8>)>,
    /// Fault injection: fail `createImageBitmap` on every Nth decode/store.
    fail_store_every: usize,
    stores: usize,
    /// Tracks whether an unrepaired decode failure damaged `surf`.
    damaged: bool,
    /// When true, simulate the browser reporting `{t:"ack", bad:1}` on failure.
    report_bad: bool,
}

impl Page {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            surf: vec![0; w * h * 3],
            visible: vec![0; w * h * 3],
            cache: HashMap::new(),
            fail_store_every: 0,
            stores: 0,
            damaged: false,
            report_bad: false,
        }
    }

    fn blit(&mut self, x: usize, y: usize, pw: usize, ph: usize, src: &[u8]) {
        let rows = self.surf.len() / 3 / self.w;
        let cw = self.w.saturating_sub(x).min(pw);
        for r in 0..ph.min(rows.saturating_sub(y)) {
            let d = ((y + r) * self.w + x) * 3;
            self.surf[d..d + cw * 3].copy_from_slice(&src[r * pw * 3..r * pw * 3 + cw * 3]);
        }
    }

    /// Apply one tile batch. Returns `true` if the page signalled a decode/cache
    /// failure (`bad: 1`) asking the server to clear cache and repaint.
    fn apply(&mut self, batch: &[u8], truth: &[u8]) -> bool {
        let count = u16::from_le_bytes([batch[5], batch[6]]) as usize;
        let flags = batch[7];
        if flags & BATCH_FLAG_REPAIR != 0 {
            self.cache.clear();
            self.damaged = false;
        }
        let mut off = 8;
        let mut bad = false;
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
                    self.blit(x, y, pw, ph, &lossy);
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
                        if self.report_bad {
                            self.cache.remove(&slot);
                            bad = true;
                            self.damaged = true;
                        }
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
                    if let Some((pw, ph, b)) = self.cache.get(&slot).cloned() {
                        self.blit(x, y, pw, ph, &b);
                    } else if self.report_bad {
                        bad = true;
                        self.damaged = true;
                    }
                }
                FMT_COPY => {
                    let sx = u16::from_le_bytes([data[0], data[1]]) as usize;
                    let sy = u16::from_le_bytes([data[2], data[3]]) as usize;
                    let pw = u16::from_le_bytes([data[4], data[5]]) as usize;
                    let ph = u16::from_le_bytes([data[6], data[7]]) as usize;
                    put(x, y, FMT_COPY, data);
                    if self.damaged && self.report_bad {
                        bad = true;
                        continue;
                    }
                    let mut tmp = vec![0u8; pw * ph * 3];
                    for r in 0..ph {
                        let s = ((sy + r) * self.w + sx) * 3;
                        tmp[r * pw * 3..(r + 1) * pw * 3].copy_from_slice(&self.surf[s..s + pw * 3]);
                    }
                    self.blit(x, y, pw, ph, &tmp);
                }
                f => panic!("unexpected tile fmt {f}"),
            }
        }
        drop(put);
        trace_push(1, &tr);
        if bad && self.report_bad {
            self.cache.clear();
            return true;
        }
        if flags & BATCH_FLAG_PRESENT != 0 && !self.damaged {
            self.visible.copy_from_slice(&self.surf);
        }
        false
    }

    fn diff(buf: &[u8], frame: &[u8]) -> usize {
        buf.chunks_exact(3)
            .zip(frame.chunks_exact(4))
            .filter(|(a, b)| a[..] != b[..3])
            .count()
    }
}

#[derive(Default, Debug)]
struct Outcome {
    steps: usize,
    checks: usize,
    batches: usize,
    hits: usize,
    copies: usize,
    repairs: usize,
    surf_bad: usize,
    visible_bad: usize,
    worst_visible_px: usize,
}

fn rect_fill(
    frame: &mut [u8],
    w: usize,
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    mut f: impl FnMut(usize, usize) -> [u8; 3],
) {
    for r in y..y + rh {
        for c in x..x + rw {
            let p = (r * w + c) * 4;
            frame[p..p + 3].copy_from_slice(&f(c, r));
        }
    }
}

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

const LAN_REFINE: usize = 128 * 1024;

#[allow(clippy::too_many_arguments)]
fn run_sim(
    seed: u64,
    lan: bool,
    steps: usize,
    budget: usize,
    fail_store_every: usize,
    with_video_skips: bool,
) -> Outcome {
    let (w, h) = (700usize, 520usize);
    let mut rng = StdRng::seed_from_u64(seed);
    let mut frame = vec![255u8; w * h * 4];
    let mut tiles = Tiles::new(w as u16, h as u16, frame.len(), lan);
    tiles.set_lossless_link(lan && rng.gen_bool(0.3));
    let mut page = Page::new(w, h);
    page.fail_store_every = fail_store_every;
    page.report_bad = true;

    let saved: Vec<Vec<u8>> = (0..3)
        .map(|k| {
            let mut f = vec![0u8; w * h * 4];
            rect_fill(&mut f, w, 0, 0, w, h, |c, r| {
                if (r % 14 < 9) && ((c * (7 + k) + r * 3) % 11 < 4) {
                    [20, 20, 20]
                } else {
                    [250 - k as u8 * 30, 250, 255]
                }
            });
            f
        })
        .collect();

    let mut seq = 0u32;
    let mut out = Outcome::default();
    let mut video_skip: Vec<InclusiveRectangle> = Vec::new();
    tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: (w - 1) as u16, bottom: (h - 1) as u16 });
    let palette = [[255u8, 255, 255], [20, 20, 20], [0, 120, 215], [240, 240, 240], [200, 30, 30]];

    for step in 0..steps {
        out.steps += 1;
        // Toggle a simulated 256x256 video block occasionally, invalidating on stop.
        if with_video_skips && rng.gen_bool(0.05) {
            if let Some(r) = video_skip.pop() {
                tiles.invalidate(&r);
            } else {
                video_skip.push(InclusiveRectangle { left: 0, top: 0, right: 255, bottom: 255 });
            }
        }
        let x = rng.gen_range(0..w);
        let y = rng.gen_range(0..h);
        let rw = rng.gen_range(1..=(w - x).min(400));
        let rh = rng.gen_range(1..=(h - y).min(400));
        match rng.gen_range(0..7) {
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
                let src = &saved[rng.gen_range(0..saved.len())];
                let (x, y, rw, rh) = if rng.gen_bool(0.5) { (0, 0, w, h) } else { (x, y, rw, rh) };
                for r in y..y + rh {
                    let p = (r * w + x) * 4;
                    frame[p..p + rw * 4].copy_from_slice(&src[p..p + rw * 4]);
                }
                tiles.mark(&InclusiveRectangle {
                    left: x as u16,
                    top: y as u16,
                    right: (x + rw - 1) as u16,
                    bottom: (y + rh - 1) as u16,
                });
            }
            4 => {} // mark without pixel change
            5 => {
                // Vertical scroll of the middle band (exercises FMT_COPY).
                let dy = rng.gen_range(24..120);
                let top = 40usize;
                let bot = h - 40;
                for r in top..bot - dy {
                    let s = (r + dy) * w * 4;
                    let d = r * w * 4;
                    frame.copy_within(s..s + w * 4, d);
                }
                let s: u32 = rng.gen();
                rect_fill(&mut frame, w, 0, bot - dy, w, dy, |c, r| {
                    if (c * 5 + r * 3 + s as usize) % 13 < 3 { [20, 20, 20] } else { [248, 250, 255] }
                });
                tiles.mark(&InclusiveRectangle {
                    left: 0,
                    top: top as u16,
                    right: (w - 1) as u16,
                    bottom: (bot - 1) as u16,
                });
            }
            _ => {
                let c = palette[rng.gen_range(0..palette.len())];
                rect_fill(&mut frame, w, x, y, rw.min(3), rh, |_, _| c);
            }
        }
        tiles.mark(&InclusiveRectangle {
            left: x as u16,
            top: y as u16,
            right: (x + rw - 1) as u16,
            bottom: (y + rh - 1) as u16,
        });

        let n = rng.gen_range(0..3);
        for _ in 0..n {
            let dirty = tiles.has_dirty();
            let needs_present = tiles.needs_present();
            let lossy = tiles.has_lossy();
            if !dirty && !needs_present && !(lossy && (!lan || rng.gen_bool(0.3))) {
                break;
            }
            let refine = !dirty && !needs_present && lossy;
            let b = if refine && lan { LAN_REFINE } else { budget };
            if let Some(batch) = tiles.next_batch(&frame, w * 4, 4, seq.wrapping_add(1), b, refine, &video_skip) {
                seq += 1;
                out.batches += 1;
                out.hits += count_fmt(&batch, FMT_CACHE_HIT);
                out.copies += count_fmt(&batch, FMT_COPY);
                if page.apply(&batch, &frame) {
                    out.repairs += 1;
                    tiles.reset_cache_and_repaint();
                }
            }
        }

        if rng.gen_bool(0.08) || step + 1 == steps {
            // Stop any active video skip before checking the still screen.
            for r in video_skip.drain(..) {
                tiles.invalidate(&r);
            }
            let mut guard = 0;
            loop {
                let dirty = tiles.has_dirty();
                let needs_present = tiles.needs_present();
                let lossy = tiles.has_lossy();
                if !dirty && !needs_present && !lossy {
                    break;
                }
                let refine = !dirty && !needs_present && lossy;
                let b = if refine && lan { LAN_REFINE } else { budget };
                if let Some(batch) = tiles.next_batch(&frame, w * 4, 4, seq.wrapping_add(1), b, refine, &[]) {
                    seq += 1;
                    out.batches += 1;
                    out.hits += count_fmt(&batch, FMT_CACHE_HIT);
                    out.copies += count_fmt(&batch, FMT_COPY);
                    if page.apply(&batch, &frame) {
                        out.repairs += 1;
                        tiles.reset_cache_and_repaint();
                    }
                }
                guard += 1;
                assert!(guard < 10_000, "server never settles");
            }
            out.checks += 1;
            if Page::diff(&page.surf, &frame) > 0 {
                out.surf_bad += 1;
            }
            let vb = Page::diff(&page.visible, &frame);
            if vb > 0 {
                out.visible_bad += 1;
                out.worst_visible_px = out.worst_visible_px.max(vb);
                page.visible.copy_from_slice(&page.surf);
            }
            if TRACE.with(|t| t.borrow().is_some()) {
                let mut rgb = Vec::with_capacity(w * h * 3);
                for px in frame.chunks_exact(4) {
                    rgb.extend_from_slice(&px[..3]);
                }
                let mut h = Vec::with_capacity(64);
                h.extend_from_slice(&Sha256::digest(&rgb));
                h.extend_from_slice(&Sha256::digest(&page.visible));
                trace_push(2, &h);
            }
        }
    }
    out
}

#[test]
fn review_present_never_sent() {
    let (w, h) = (1024usize, 512usize);
    let mut frame = vec![255u8; w * h * 4];
    let mut tiles = Tiles::new(w as u16, h as u16, frame.len(), false);
    let mut page = Page::new(w, h);
    tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: (w - 1) as u16, bottom: (h - 1) as u16 });
    let b = tiles.next_batch(&frame, w * 4, 4, 1, 48 * 1024, false, &[]).unwrap();
    page.apply(&b, &frame);
    assert_eq!(Page::diff(&page.visible, &frame), 0);

    // Whole screen marked; only tile (0,0) really changed (large > 48 KB tile).
    rect_fill(&mut frame, w, 0, 0, 256, 256, |c, r| {
        let v = ((c as u32).wrapping_mul(2654435761) ^ (r as u32).wrapping_mul(40503)) >> 7;
        [v as u8, v as u8, v as u8]
    });
    tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: (w - 1) as u16, bottom: (h - 1) as u16 });
    let mut seq = 2;
    for _ in 0..20 {
        let refine = !tiles.has_dirty() && !tiles.needs_present() && tiles.has_lossy();
        if !tiles.has_dirty() && !tiles.needs_present() && !refine {
            break;
        }
        if let Some(b) = tiles.next_batch(&frame, w * 4, 4, seq, 24 * 1024, refine, &[]) {
            page.apply(&b, &frame);
            seq += 1;
        }
    }
    assert_eq!(Page::diff(&page.visible, &frame), 0, "visible canvas left in old state (lost present)");
}

#[test]
fn review_present_starvation() {
    let (w, h) = (1024usize, 768usize);
    let mut frame = vec![255u8; w * h * 4];
    let mut tiles = Tiles::new(w as u16, h as u16, frame.len(), false);
    let mut seq = 1;
    let (mut batches, mut presents) = (0, 0);
    for step in 0..120u32 {
        for k in 0..2u32 {
            let tx = ((step * 2 + k) % 4) as usize * 256;
            let ty = ((step * 2 + k) / 4 % 3) as usize * 256;
            rect_fill(&mut frame, w, tx, ty, 256, 256, |c, r| {
                let v = ((c as u32 ^ step).wrapping_mul(2654435761) ^ (r as u32).wrapping_mul(40503)) >> 7;
                [v as u8, v as u8, v as u8]
            });
            tiles.mark(&InclusiveRectangle {
                left: tx as u16,
                top: ty as u16,
                right: (tx + 255) as u16,
                bottom: (ty + 255) as u16,
            });
        }
        if let Some(b) = tiles.next_batch(&frame, w * 4, 4, seq, 24 * 1024, false, &[]) {
            seq += 1;
            batches += 1;
            presents += usize::from(b[7] & 1);
        }
    }
    assert!(batches > 0 && presents > 0, "present starvation: {batches} batches, {presents} presents");
}

#[test]
fn review_store_decode_failure() {
    let o = run_sim(7, true, sim_steps(400), 64 * 1024 * 1024, 25, false);
    assert!(o.repairs > 0, "expected forced decode failures to trigger repairs: {o:?}");
    assert_eq!(o.surf_bad + o.visible_bad, 0, "failed cache store left wrong pixels: {o:?}");
}

#[test]
fn review_copy_after_decode_failure_and_frame_markers() {
    // Internet budget + frequent forced decode failures + video blocks + FMT_COPY scrolling:
    // exercises repair after FMT_COPY sees a damaged surface and verifies zero stale pixels.
    let o = run_sim(42, false, sim_steps(400), 48 * 1024, 17, true);
    assert!(o.repairs > 0 && o.copies > 0, "expected repairs and copies: {o:?}");
    assert_eq!(o.surf_bad + o.visible_bad, 0, "copy/video/failure mix left wrong pixels: {o:?}");
}

#[test]
fn review_cache_evict_in_wave() {
    // Deterministic 2-tile reproducer for round-robin cache slot reuse within one wave:
    // fill all TILE_CACHE_SLOTS (192) slots so next_slot wraps to 0, then in a single
    // wave emit a brand-new tile (which evicts slot 0) alongside a tile matching slot 0.
    // Hits must be emitted before stores so the page draws slot 0 before overwriting it.
    let (w, h) = (512usize, 256usize);
    let mut frame = vec![255u8; w * h * 4];
    let mut tiles = Tiles::new(w as u16, h as u16, frame.len(), true);
    let mut page = Page::new(w, h);
    let mut seq = 0u32;

    let paint_pattern = |f: &mut [u8], x0: usize, id: u32| {
        rect_fill(f, w, x0, 0, 256, 256, |c, r| {
            let v = ((c - x0) as u32 * 7 + r as u32 * 13 + id * 31) % 19;
            if v < 5 {
                [(id * 37 % 200) as u8, (id * 71 % 200) as u8, (id * 113 % 200) as u8]
            } else {
                [250, 250, 252]
            }
        });
    };

    // Fill all 192 slots: tile 0 gets pattern 0 (stored in slot 0), then 1..191 fill slots 1..191.
    for id in 0..TILE_CACHE_SLOTS as u32 {
        paint_pattern(&mut frame, 0, id);
        tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: 255, bottom: 255 });
        let b = tiles.next_batch(&frame, w * 4, 4, seq + 1, 16 * 1024 * 1024, false, &[]).unwrap();
        seq += 1;
        assert!(!page.apply(&b, &frame));
    }
    // Now next_slot == 0. Put a brand-new pattern in tile 0 (left) and pattern 0 (slot 0) in tile 1 (right)
    // so both pack in the SAME wave.
    paint_pattern(&mut frame, 0, 999);
    paint_pattern(&mut frame, 256, 0);
    tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: 511, bottom: 255 });
    let b = tiles.next_batch(&frame, w * 4, 4, seq + 1, 16 * 1024 * 1024, false, &[]).unwrap();
    assert!(count_fmt(&b, FMT_CACHE_HIT) >= 1, "expected a cache hit on slot 0");
    assert!(!page.apply(&b, &frame));
    assert_eq!(Page::diff(&page.visible, &frame), 0, "in-wave cache store overwrote slot before hit");
}

#[test]
fn review_random_lan_and_internet() {
    // 1200 steps fills and wraps all 192 cache slots several times so in-wave
    // cache eviction and long-run copy/video/budget races are always exercised.
    let steps = sim_steps(1200);
    let trace_path = std::env::var("REVIEW_TRACE").ok();
    let mut all_trace = Vec::new();
    for (lan, seeds, budget, skips) in [
        (true, 0..3u64, 64 * 1024 * 1024, false),
        (false, 100..103u64, 48 * 1024, true),
    ] {
        for seed in seeds {
            if trace_path.is_some() {
                TRACE.with(|t| *t.borrow_mut() = Some(Vec::new()));
            }
            let o = run_sim(seed, lan, steps, budget, 0, skips);
            if let Some(chunk) = TRACE.with(|t| t.borrow_mut().take()) {
                all_trace.extend_from_slice(&(chunk.len() as u64).to_le_bytes());
                all_trace.extend_from_slice(&chunk);
            }
            assert_eq!(o.surf_bad + o.visible_bad, 0, "lan={lan} seed={seed}: {o:?}");
        }
    }
    if let Some(path) = trace_path {
        std::fs::write(path, all_trace).unwrap();
    }
}
