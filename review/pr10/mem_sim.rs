// Review harness for PR 10, round 5 (not part of the PR): resident memory of
// the per-session picture state in lossless EGFX mode, for three 1920x1080
// sessions: the compositor (surface, published copy, Windows' bitmap cache),
// Tiles (shadow, frozen copy, packing pool) and motion video blocks. Linux RSS;
// the portal runs on Windows, so allocator overhead there differs.
// Include into src/tiles.rs (scratch copy only):
//   #[cfg(test)] #[path = "/abs/review/pr10/mem_sim.rs"] mod review_mem;
// Run: cargo test --release --lib review_mem -- --nocapture --test-threads=1
use super::*;
use crate::gfx::LosslessCompositor;
use ironrdp_pdu::geometry::InclusiveRectangle;
use rand::{rngs::StdRng, Rng, SeedableRng};

fn rss_mb() -> f64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines()
        .find(|l| l.starts_with("VmRSS:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0)
        / 1024.0
}

struct Sess {
    comp: LosslessCompositor,
    tiles: Tiles,
    video: crate::video::Video,
}

#[test]
fn review_mem_three_sessions() {
    let (w, h) = (1920u16, 1080u16);
    let base = rss_mb();
    let mut rng = StdRng::seed_from_u64(5);
    let mut sessions: Vec<Sess> = Vec::new();
    for _ in 0..3 {
        let mut comp = LosslessCompositor::default();
        comp.reset(u32::from(w), u32::from(h));
        comp.create_surface(1, w, h);
        comp.map_surface(1, 0, 0, None);
        let _ = comp.end_frame(1);
        let len = usize::from(w) * usize::from(h) * 4;
        sessions.push(Sess { comp, tiles: Tiles::new(w, h, len, false), video: crate::video::Video::new(w, h, true) });
    }
    let after_new = rss_mb();
    // Windows' bitmap cache: SMALL_CACHE allows 16 MB of entries per session.
    for s in &mut sessions {
        for slot in 0..1024u16 {
            let (x, y) = (rng.gen_range(0..1800u16), rng.gen_range(0..1000u16));
            s.comp.apply_to_cache(1, slot, (x, y, 64, 64));
        }
    }
    let after_cache = rss_mb();
    let mut peak = after_cache;
    let mut seq = 0u32;
    let frames: u32 = std::env::var("MEM_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
    let with_video = std::env::var("MEM_NO_VIDEO").is_err();
    let mut at_half = 0.0;
    for fid in 2..frames {
        if fid == frames / 2 {
            at_half = rss_mb();
        }
        for s in &mut sessions {
            // a photo-like region changes (many colours), plus some text-like fills
            let (x, y) = (rng.gen_range(0..1400u16), rng.gen_range(0..700u16));
            let rgb: Vec<u8> = (0..512 * 384 * 3).map(|_| rng.gen()).collect();
            s.comp.apply_rgb24(1, (x, y, 512, 384), &rgb);
            let f = s.comp.end_frame(fid);
            for r in &f.dirty {
                s.tiles.mark(r);
                if with_video {
                    s.video.mark_lossy(r, 200_000);
                    s.video.mark_host_update(r);
                }
            }
            let (data, stride, _, _) = s.comp.frame_slice().unwrap();
            if with_video {
                let _ = s.video.step(data, stride, 4, Some(250_000.0));
            }
            let skip = s.video.active_rects();
            seq += 1;
            let _ = s.tiles.next_batch(data, stride, 4, seq, 2 * 1024 * 1024, false, &skip);
        }
        peak = peak.max(rss_mb());
    }
    let after_motion = rss_mb();
    let active: usize = sessions.iter().map(|s| s.video.active_rects().len()).sum();
    eprintln!(
        "RSS MB: start {base:.0}, 3 sessions created {after_new:.0} (+{:.0}), Windows cache filled {after_cache:.0} (+{:.0}), after {frames} motion frames {after_motion:.0} (at half {at_half:.0}, peak {peak:.0}); video {with_video}, blocks active {active}",
        after_new - base,
        after_cache - after_new
    );
}
