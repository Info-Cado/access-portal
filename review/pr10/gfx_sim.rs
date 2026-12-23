// Review harness for PR 10, round 4 (not part of the PR): the lossless EGFX
// compositor (src/gfx.rs) against a naive per-pixel reference, under random
// command sequences (several surfaces, overlapping copies within and between
// surfaces, cache to/from/evict, fills, reset, delete in the middle of a frame,
// surfaces partly off the output). Two properties after every EndFrame:
//   1. what Tiles reads (frame_slice) equals the reference output, and
//   2. every output pixel that changed since the last EndFrame lies inside a
//      rect the frame reports as dirty (otherwise Tiles never resends it).
// Include into src/gfx.rs (scratch copy only):
//   #[cfg(test)] #[path = "/abs/review/pr10/gfx_sim.rs"] mod review_gfx;
// Run: cargo test --release --lib review_gfx -- --nocapture
use super::*;
use rand::{rngs::StdRng, Rng, SeedableRng};

#[derive(Clone)]
struct RefSurf {
    w: usize,
    h: usize,
    px: Vec<[u8; 3]>,
    mapped: Option<(usize, usize)>,
    /// scaled map target (w, h), nearest sampling as MapSurfaceToScaledOutput
    target: Option<(usize, usize)>,
}

#[derive(Default)]
struct Reference {
    ow: usize,
    oh: usize,
    out: Vec<[u8; 3]>,
    surfs: std::collections::BTreeMap<u16, RefSurf>,
    cache: HashMap<u16, (usize, usize, Vec<[u8; 3]>)>,
}

impl Reference {
    fn reset(&mut self, w: usize, h: usize) {
        self.ow = w;
        self.oh = h;
        self.out = vec![[0, 0, 0]; w * h];
        self.surfs.clear();
    }
    fn compose(&mut self) {
        for s in self.surfs.values() {
            let Some((ox, oy)) = s.mapped else { continue };
            if let Some((tw, th)) = s.target {
                for dy in 0..th.min(self.oh.saturating_sub(oy)) {
                    let sy = dy * s.h / th.max(1);
                    for dx in 0..tw.min(self.ow.saturating_sub(ox)) {
                        let sx = dx * s.w / tw.max(1);
                        self.out[(oy + dy) * self.ow + ox + dx] = s.px[sy * s.w + sx];
                    }
                }
                continue;
            }
            for y in 0..s.h {
                for x in 0..s.w {
                    if ox + x < self.ow && oy + y < self.oh {
                        self.out[(oy + y) * self.ow + ox + x] = s.px[y * s.w + x];
                    }
                }
            }
        }
    }
    fn grab(&self, id: u16, x: usize, y: usize, w: usize, h: usize) -> Option<(usize, usize, Vec<[u8; 3]>)> {
        let s = self.surfs.get(&id)?;
        let cw = w.min(s.w.saturating_sub(x));
        let ch = h.min(s.h.saturating_sub(y));
        if cw == 0 || ch == 0 {
            return None;
        }
        let mut v = Vec::with_capacity(cw * ch);
        for r in 0..ch {
            for c in 0..cw {
                v.push(s.px[(y + r) * s.w + x + c]);
            }
        }
        Some((cw, ch, v))
    }
    fn put(&mut self, id: u16, x: usize, y: usize, (w, h, v): &(usize, usize, Vec<[u8; 3]>)) {
        let Some(s) = self.surfs.get_mut(&id) else { return };
        for r in 0..*h {
            for c in 0..*w {
                if x + c < s.w && y + r < s.h {
                    s.px[(y + r) * s.w + x + c] = v[r * w + c];
                }
            }
        }
    }
}

#[derive(Default, Debug)]
struct GfxOut {
    frames: usize,
    wrong_frames: usize,
    wrong_px: usize,
    undirty_frames: usize,
    undirty_px: usize,
    none_slices: usize,
    /// commands after which frame_slice differed from the last EndFrame
    midframe_leaks: usize,
}

fn run(seed: u64, steps: usize, allow_delete_mid_frame: bool) -> GfxOut {
    run2(seed, steps, allow_delete_mid_frame, false, false)
}

fn run2(seed: u64, steps: usize, allow_delete_mid_frame: bool, recreate_always: bool, no_offscreen_delete: bool) -> GfxOut {
    run3(seed, steps, allow_delete_mid_frame, recreate_always, no_offscreen_delete, 0)
}

/// `remaps`: 1 = also map offscreen surfaces onto the output once (plain or
/// scaled) and delete them again: switches between one and several surfaces
/// without a ResetGraphics. 2 = as 1, and a mapped surface may be mapped again
/// at another place.
fn run3(seed: u64, steps: usize, allow_delete_mid_frame: bool, recreate_always: bool, no_offscreen_delete: bool, remaps: u8) -> GfxOut {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut c = LosslessCompositor::default();
    let mut r = Reference::default();
    let mut o = GfxOut::default();
    let (mut ow, mut oh) = (320usize, 200usize);
    c.reset(ow as u32, oh as u32);
    r.reset(ow, oh);
    let mut monitors: Vec<(u16, usize, usize, usize, usize)> = vec![(1, 0, 0, ow, oh)];
    c.create_surface(1, ow as u16, oh as u16);
    c.map_surface(1, 0, 0, None);
    r.surfs.insert(1, RefSurf { w: ow, h: oh, px: vec![[0, 0, 0]; ow * oh], mapped: Some((0, 0)), target: None });
    let mut prev: Option<Vec<[u8; 3]>> = None;
    let mut frame_id = 0u32;
    for _ in 0..steps {
        // a frame of 1..8 commands
        let n = rng.gen_range(1..8);
        for _ in 0..n {
            let ids: Vec<u16> = r.surfs.keys().copied().collect();
            let pick = |rng: &mut StdRng| -> Option<u16> { (!ids.is_empty()).then(|| ids[rng.gen_range(0..ids.len())]) };
            match rng.gen_range(0..100) {
                0..=3 => {
                    // offscreen surface (never mapped), used for copies and caching
                    let id = rng.gen_range(10..13u16);
                    let (w, h) = (rng.gen_range(16..300usize), rng.gen_range(16..200usize));
                    if remaps > 0 && r.surfs.get(&id).is_some_and(|s| s.mapped.is_some()) {
                        // Windows never creates a surface over an id in use
                        continue;
                    }
                    c.create_surface(id, w as u16, h as u16);
                    r.surfs.insert(id, RefSurf { w, h, px: vec![[0, 0, 0]; w * h], mapped: None, target: None });
                }
                4..=6 if allow_delete_mid_frame => {
                    // a monitor surface is deleted and created again within one frame
                    let mon: Vec<(u16, usize, usize, usize, usize)> = monitors.clone();
                    let (id, x, y, w, h) = mon[rng.gen_range(0..mon.len())];
                    c.delete_surface(id);
                    r.surfs.remove(&id);
                    if recreate_always || rng.gen_bool(0.9) {
                        c.create_surface(id, w as u16, h as u16);
                        r.surfs.insert(id, RefSurf { w, h, px: vec![[0, 0, 0]; w * h], mapped: None, target: None });
                        c.map_surface(id, x as u32, y as u32, None);
                        r.surfs.get_mut(&id).unwrap().mapped = Some((x, y));
                    }
                }
                7 if allow_delete_mid_frame && !no_offscreen_delete => {
                    let off: Vec<u16> = ids.iter().copied().filter(|i| *i >= 10).collect();
                    if !off.is_empty() {
                        let id = off[rng.gen_range(0..off.len())];
                        c.delete_surface(id);
                        r.surfs.remove(&id);
                    }
                }
                9..=11 if remaps > 0 => {
                    let off: Vec<u16> = ids.iter().copied().filter(|i| *i >= 10 && (remaps == 2 || r.surfs[i].mapped.is_none())).collect();
                    if !off.is_empty() {
                        let id = off[rng.gen_range(0..off.len())];
                        let (x, y) = (rng.gen_range(0..ow), rng.gen_range(0..oh));
                        let target = if rng.gen_bool(0.4) { Some((rng.gen_range(8..200usize), rng.gen_range(8..160usize))) } else { None };
                        c.map_surface(id, x as u32, y as u32, target.map(|(a, b)| (a as u32, b as u32)));
                        let rs = r.surfs.get_mut(&id).unwrap();
                        rs.mapped = Some((x, y));
                        rs.target = target;
                    }
                }
                12 if remaps > 0 => {
                    // a mapped offscreen surface goes away: back to one surface
                    let off: Vec<u16> = ids.iter().copied().filter(|i| *i >= 10 && r.surfs[i].mapped.is_some()).collect();
                    if !off.is_empty() {
                        let id = off[rng.gen_range(0..off.len())];
                        c.delete_surface(id);
                        r.surfs.remove(&id);
                    }
                }
                8 => {
                    if rng.gen_bool(0.2) {
                        // monitor layout: one monitor, or two side by side (second may be shorter)
                        let two = rng.gen_bool(0.5);
                        let (w1, h1) = (rng.gen_range(64..300usize), rng.gen_range(64..240usize));
                        let (w2, h2) = if two { (rng.gen_range(64..200usize), rng.gen_range(40..=h1)) } else { (0, 0) };
                        ow = w1 + w2;
                        oh = h1;
                        c.reset(ow as u32, oh as u32);
                        r.reset(ow, oh);
                        monitors = vec![(1, 0, 0, w1, h1)];
                        if two {
                            monitors.push((2, w1, 0, w2, h2));
                        }
                        for &(id, x, y, w, h) in &monitors {
                            c.create_surface(id, w as u16, h as u16);
                            r.surfs.insert(id, RefSurf { w, h, px: vec![[0, 0, 0]; w * h], mapped: Some((x, y)), target: None });
                            c.map_surface(id, x as u32, y as u32, None);
                        }
                        prev = None;
                    }
                }
                9..=40 => {
                    // pixels (planar/clear/uncompressed all end in apply_rgb24/bgra32)
                    if let Some(id) = pick(&mut rng) {
                        let s = &r.surfs[&id];
                        let (x, y) = (rng.gen_range(0..s.w + 8), rng.gen_range(0..s.h + 8));
                        let (w, h) = (rng.gen_range(1..80usize), rng.gen_range(1..60usize));
                        let k: u8 = rng.gen();
                        let px: Vec<[u8; 3]> = (0..w * h).map(|i| [k, (i % 251) as u8, (i / w) as u8]).collect();
                        if rng.gen_bool(0.5) {
                            let rgb: Vec<u8> = px.iter().flatten().copied().collect();
                            c.apply_rgb24(id, (x as u16, y as u16, w as u16, h as u16), &rgb);
                        } else {
                            let bgra: Vec<u8> = px.iter().flat_map(|p| [p[2], p[1], p[0], 0]).collect();
                            c.apply_bgra32(id, (x as u16, y as u16, w as u16, h as u16), &bgra);
                        }
                        r.put(id, x, y, &(w, h, px));
                    }
                }
                41..=55 => {
                    if let Some(id) = pick(&mut rng) {
                        let s = &r.surfs[&id];
                        let rects: Vec<Rect> = (0..rng.gen_range(1..4))
                            .map(|_| (rng.gen_range(0..s.w as u16), rng.gen_range(0..s.h as u16), rng.gen_range(1..90), rng.gen_range(1..70)))
                            .collect();
                        let col = [rng.gen(), rng.gen(), rng.gen()];
                        c.apply_fill(id, col, &rects);
                        for &(x, y, w, h) in &rects {
                            let (w, h) = (usize::from(w), usize::from(h));
                            r.put(id, x.into(), y.into(), &(w, h, vec![col; w * h]));
                        }
                    }
                }
                56..=79 => {
                    // surface to surface, often the same surface and overlapping (scroll/drag)
                    if let (Some(a), Some(b)) = (pick(&mut rng), pick(&mut rng)) {
                        let to = if rng.gen_bool(0.7) { a } else { b };
                        let s = &r.surfs[&a];
                        let (sx, sy) = (rng.gen_range(0..s.w), rng.gen_range(0..s.h));
                        let (w, h) = (rng.gen_range(1..150usize), rng.gen_range(1..120usize));
                        let pts: Vec<(u16, u16)> = (0..rng.gen_range(1..3))
                            .map(|_| {
                                let d = &r.surfs[&to];
                                let dx = (sx as isize + rng.gen_range(-40..40)).clamp(0, d.w as isize + 4) as u16;
                                let dy = (sy as isize + rng.gen_range(-40..40)).clamp(0, d.h as isize + 4) as u16;
                                (dx, dy)
                            })
                            .collect();
                        c.apply_copy(a, to, (sx as u16, sy as u16, w as u16, h as u16), &pts);
                        if let Some(g) = r.grab(a, sx, sy, w, h) {
                            for &(dx, dy) in &pts {
                                r.put(to, dx.into(), dy.into(), &g);
                            }
                        }
                    }
                }
                80..=87 => {
                    if let Some(id) = pick(&mut rng) {
                        let s = &r.surfs[&id];
                        let slot = rng.gen_range(0..8u16);
                        let (sx, sy) = (rng.gen_range(0..s.w), rng.gen_range(0..s.h));
                        let (w, h) = (rng.gen_range(1..64usize), rng.gen_range(1..64usize));
                        c.apply_to_cache(id, slot, (sx as u16, sy as u16, w as u16, h as u16));
                        if let Some(g) = r.grab(id, sx, sy, w, h) {
                            r.cache.insert(slot, g);
                        }
                    }
                }
                88..=95 => {
                    if let Some(id) = pick(&mut rng) {
                        let s = &r.surfs[&id];
                        let slot = rng.gen_range(0..8u16);
                        let pts: Vec<(u16, u16)> = (0..rng.gen_range(1..3)).map(|_| (rng.gen_range(0..s.w as u16 + 4), rng.gen_range(0..s.h as u16 + 4))).collect();
                        c.apply_from_cache(slot, id, &pts);
                        if let Some(g) = r.cache.get(&slot).cloned() {
                            for &(dx, dy) in &pts {
                                r.put(id, dx.into(), dy.into(), &g);
                            }
                        }
                    }
                }
                _ => {
                    let slot = rng.gen_range(0..8u16);
                    c.evict_cache(slot);
                    r.cache.remove(&slot);
                }
            }
            if let (Some(pv), Some((data, stride, w, h))) = (&prev, c.frame_slice()) {
                if (usize::from(w), usize::from(h)) == (r.ow, r.oh) {
                    let leak = (0..r.oh).any(|y| (0..r.ow).any(|x| {
                        let p = y * stride + x * 4;
                        [data[p], data[p + 1], data[p + 2]] != pv[y * r.ow + x]
                    }));
                    if leak {
                        o.midframe_leaks += 1;
                    }
                }
            }
        }
        frame_id += 1;
        let f = c.end_frame(frame_id);
        r.compose();
        o.frames += 1;
        let Some((data, stride, w, h)) = c.frame_slice() else {
            o.none_slices += 1;
            continue;
        };
        assert_eq!((usize::from(w), usize::from(h)), (r.ow, r.oh));
        let mut wrong = 0;
        let mut undirty = 0;
        for y in 0..r.oh {
            for x in 0..r.ow {
                let p = y * stride + x * 4;
                let got = [data[p], data[p + 1], data[p + 2]];
                let want = r.out[y * r.ow + x];
                if got != want {
                    wrong += 1;
                }
                if let Some(pv) = &prev {
                    if pv[y * r.ow + x] != got {
                        let inside = f.dirty.iter().any(|d| {
                            x >= usize::from(d.left) && x <= usize::from(d.right) && y >= usize::from(d.top) && y <= usize::from(d.bottom)
                        });
                        if !inside && f.resized.is_none() {
                            undirty += 1;
                        }
                    }
                }
            }
        }
        if wrong > 0 {
            o.wrong_frames += 1;
            o.wrong_px += wrong;
        }
        if undirty > 0 {
            o.undirty_frames += 1;
            o.undirty_px += undirty;
        }
        let mut cur = Vec::with_capacity(r.ow * r.oh);
        for y in 0..r.oh {
            for x in 0..r.ow {
                let p = y * stride + x * 4;
                cur.push([data[p], data[p + 1], data[p + 2]]);
            }
        }
        prev = Some(cur);
    }
    o
}

#[test]
fn review_gfx_random_without_delete() {
    let mut tot = GfxOut::default();
    for seed in 0..6 {
        let o = run(seed, 3000, false);
        eprintln!("gfx seed {seed} (no delete): {o:?}");
        tot.wrong_frames += o.wrong_frames;
        tot.undirty_frames += o.undirty_frames;
        tot.midframe_leaks += o.midframe_leaks;
    }
    assert_eq!((tot.wrong_frames, tot.undirty_frames, tot.midframe_leaks), (0, 0, 0));
}

#[test]
fn review_gfx_random_with_delete() {
    let mut tot = GfxOut::default();
    for seed in 100..106 {
        // realistic: a monitor surface is only deleted together with its replacement
        let o = run2(seed, 3000, true, true, false);
        eprintln!("gfx seed {seed} (with delete): {o:?}");
        tot.wrong_frames += o.wrong_frames;
        tot.undirty_frames += o.undirty_frames;
        tot.midframe_leaks += o.midframe_leaks;
    }
    assert_eq!((tot.wrong_frames, tot.undirty_frames, tot.midframe_leaks), (0, 0, 0));
}

/// Tiles read the compositor between two Windows frames: what they see while
/// the next frame is only half applied. Was the live surface on e4506dd (M1);
/// must be the last complete frame since bee2302.
#[test]
fn review_gfx_half_frame_is_readable() {
    let mut c = LosslessCompositor::default();
    c.reset(512, 256);
    c.create_surface(1, 512, 256);
    c.map_surface(1, 0, 0, None);
    c.apply_fill(1, [255, 255, 255], &[(0, 0, 512, 256)]);
    let _ = c.end_frame(1);
    // frame 2 begins: a window moves; its top half is drawn, the bottom half not yet
    c.apply_fill(1, [0, 0, 200], &[(100, 0, 200, 128)]);
    let (data, stride, _, _) = c.frame_slice().expect("slice");
    let p = 64 * stride + 150 * 4;
    eprintln!("between StartFrame and EndFrame Tiles read {:?}", &data[p..p + 3]);
    assert_eq!(&data[p..p + 3], &[255, 255, 255], "Tiles must read the last complete frame");
}

#[test]
fn review_gfx_delete_split() {
    for (name, rec, nooff) in [("monitor deleted+recreated only", true, true), ("offscreen deletes only", true, false), ("monitor deleted, not replaced", false, true)] {
        let mut w = 0;
        let mut u = 0;
        for seed in 200..204 {
            let o = run2(seed, 3000, true, rec, nooff);
            w += o.wrong_frames;
            u += o.undirty_frames;
        }
        eprintln!("gfx delete case '{name}': wrong frames {w}, changed-but-not-dirty frames {u} (12000 frames)");
        if rec {
            assert_eq!((w, u), (0, 0), "{name}");
        }
    }
}

/// One surface and several, switched without ResetGraphics: offscreen surfaces
/// mapped (plain and scaled), moved and deleted; every command checked for a
/// half frame leaking into what Tiles read.
#[test]
fn review_gfx_remaps_and_midframe() {
    let mut tot = GfxOut::default();
    for seed in 300..308 {
        let o = run3(seed, 3000, true, true, false, 1);
        eprintln!("gfx seed {seed} (maps, deletes): {o:?}");
        tot.wrong_frames += o.wrong_frames;
        tot.undirty_frames += o.undirty_frames;
        tot.midframe_leaks += o.midframe_leaks;
    }
    assert_eq!((tot.wrong_frames, tot.undirty_frames, tot.midframe_leaks), (0, 0, 0), "{tot:?}");
}

/// A surface already on the output is mapped again at another place: its old
/// place changes (the surfaces under it show again). Round 5 (bee2302): not
/// reported dirty (S-a). Since c315c0b: reported dirty; this test checks the fix.
#[test]
fn review_gfx_remap_moves() {
    let mut tot = GfxOut::default();
    for seed in 300..308 {
        let o = run3(seed, 3000, true, true, false, 2);
        tot.undirty_frames += o.undirty_frames;
        tot.undirty_px += o.undirty_px;
        tot.wrong_frames += o.wrong_frames;
    }
    eprintln!("gfx remap moves: {tot:?} (24000 frames)");
    // directed case
    let mut c = LosslessCompositor::default();
    c.reset(64, 64);
    c.create_surface(1, 64, 64);
    c.map_surface(1, 0, 0, None);
    c.apply_fill(1, [255, 255, 255], &[(0, 0, 64, 64)]);
    let _ = c.end_frame(1);
    c.create_surface(10, 16, 16);
    c.apply_fill(10, [200, 0, 0], &[(0, 0, 16, 16)]);
    c.map_surface(10, 0, 0, None);
    let _ = c.end_frame(2);
    c.map_surface(10, 32, 32, None);
    let f = c.end_frame(3);
    let (data, stride, _, _) = c.frame_slice().unwrap();
    let p = 4 * stride + 4 * 4;
    let in_dirty = f.dirty.iter().any(|d| d.left <= 4 && d.right >= 4 && d.top <= 4 && d.bottom >= 4);
    eprintln!("after the move, (4,4) is {:?}, reported dirty: {in_dirty}", &data[p..p + 3]);
    assert_eq!(&data[p..p + 3], &[255, 255, 255]);
    assert!(in_dirty, "the old place of a moved surface must be reported dirty");
    assert_eq!((tot.undirty_frames, tot.wrong_frames), (0, 0), "{tot:?}");
}
