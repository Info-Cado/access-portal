//! Motion hybrid: still areas of the screen are sent as crisp tiles (see
//! `tiles.rs`), but an area that keeps changing — a scrolling report, a dragged
//! window — switches to an H.264 stream, which is far cheaper for continuous
//! motion than resending images. When the motion stops, a final crisp tile is
//! sent and the area goes back to tiles, so text stays sharp and an idle screen
//! still costs nothing.
//!
//! The screen is a grid of blocks. Each block tracks how busy it is; a busy one
//! becomes a "video" block with its own H.264 encoder, and a quiet one falls
//! back to tiles. Encoding happens at most `~30` times a second.
//!
//! Wire format of one video packet (little endian), sent as a binary message:
//!   [3][block:u8][gen:u8][flags:u8][seq:u32][len:u32][H.264 Annex-B bytes]
//!   flags bit 0 = keyframe. seq orders a block's frames. gen rises each time a
//!   block (re)starts video, so a stale packet from a previous run is ignored.
//! Start/stop of a block are JSON text messages (`vstart` / `vstop`).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ironrdp_pdu::geometry::InclusiveRectangle;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode};
use openh264::formats::{RgbSliceU8, YUVBuffer};
use openh264::OpenH264API;

/// Target block size; the last column/row may be smaller. A multiple of the tile
/// size (256) so video blocks align to the tile grid and the two never straddle.
const BLOCK_W: usize = 512;
const BLOCK_H: usize = 512;
/// How long a block stays eligible as a photographic motion candidate after
/// emitting a JPEG tile.
const LOSSY_MEMORY: Duration = Duration::from_secs(2);
/// Deduplicate strip-level host updates belonging to the same Windows frame.
const CHANGE_DEDUP: Duration = Duration::from_millis(15);
/// Sliding window for slow-link motion detection.
const SLOW_WINDOW: Duration = Duration::from_millis(1200);
/// Sliding window for fast/normal-link motion detection.
const FAST_WINDOW: Duration = Duration::from_millis(600);
/// Tile transmit time (seconds) on the measured link above which even 2 changes
/// in `SLOW_WINDOW` justify switching the block to H.264.
const SLOW_WIRE_SECS: f64 = 0.035;
/// Wall-clock stillness before tearing down an active video block and repainting
/// crisp lossless tiles.
const STOP_IDLE: Duration = Duration::from_millis(400);
/// Per-block H.264 bitrate ceiling (and floor on slow mobile links).
const BITRATE_BPS: u32 = 2_000_000;
const MIN_BITRATE_BPS: u32 = 350_000;
/// Fastest video cadence (~50 fps).
const MIN_INTERVAL: Duration = Duration::from_millis(20);

/// What the session loop should do with the browser after a `step`.
pub enum VideoEvent {
    /// A block became video: create a decoder for it at this position.
    Start { block: u8, gen: u8, x: u16, y: u16, w: u16, h: u16 },
    /// One encoded frame for a block. When `group_count > 1`, `group_id` ties all
    /// blocks encoded from the same host framebuffer snapshot so the browser
    /// presents them together with zero inter-block tearing.
    Packet { block: u8, gen: u8, keyframe: bool, seq: u32, group_id: u32, group_count: u8, data: Vec<u8> },
    /// A block went quiet: tear its decoder down. The caller then sends a crisp
    /// tile for the area so it is lossless again.
    Stop { block: u8, rect: InclusiveRectangle },
}

struct Block {
    x: usize,
    y: usize,
    w: usize, // even, may be 0 at a ragged edge (then never video)
    h: usize, // even
    last_lossy_at: Option<Instant>,
    recent_tile_bytes: usize,
    change_times: VecDeque<Instant>,
    last_dirty_at: Option<Instant>,
    dirty: bool,
    video: bool,
    seq: u32,
    gen: u8,
    encoder: Option<Encoder>,
    rgb: Vec<u8>,
}

impl Block {
    fn rect(&self) -> InclusiveRectangle {
        InclusiveRectangle {
            left: self.x as u16,
            top: self.y as u16,
            right: (self.x + self.w).saturating_sub(1) as u16,
            bottom: (self.y + self.h).saturating_sub(1) as u16,
        }
    }

    fn record_change(&mut self, now: Instant) {
        if self.change_times.back().is_some_and(|&t| now.saturating_duration_since(t) < CHANGE_DEDUP) {
            return;
        }
        self.change_times.push_back(now);
        while self.change_times.len() > 32 {
            self.change_times.pop_front();
        }
    }

    fn should_promote(&mut self, now: Instant, link_rate_bps: Option<f64>) -> bool {
        if self.w < 16 || self.h < 16 {
            return false;
        }
        if !self.last_lossy_at.is_some_and(|t| now.saturating_duration_since(t) < LOSSY_MEMORY) {
            self.change_times.clear();
            self.recent_tile_bytes = 0;
            return false;
        }
        while self.change_times.front().is_some_and(|&t| now.saturating_duration_since(t) > SLOW_WINDOW) {
            self.change_times.pop_front();
        }
        let fast_count = self
            .change_times
            .iter()
            .filter(|&&t| now.saturating_duration_since(t) <= FAST_WINDOW)
            .count();
        if fast_count >= 4 {
            return true;
        }
        let slow_count = self.change_times.len();
        if slow_count >= 2 {
            if let Some(rate) = link_rate_bps.filter(|&r| r > 0.0) {
                let wire_secs = self.recent_tile_bytes as f64 / rate;
                if wire_secs >= SLOW_WIRE_SECS {
                    return true;
                }
            } else if slow_count >= 3 && self.recent_tile_bytes >= 12_000 {
                return true;
            }
        }
        false
    }
}

pub struct Video {
    enabled: bool,
    blocks: Vec<Block>,
    last_encode: Instant,
    frame_id: u32,
}

impl Video {
    pub fn new(width: u16, height: u16, enabled: bool) -> Self {
        let (width, height) = (usize::from(width), usize::from(height));
        let cols = width.div_ceil(BLOCK_W).max(1);
        let rows = height.div_ceil(BLOCK_H).max(1);
        let mut blocks = Vec::with_capacity(cols * rows);
        for by in 0..rows {
            for bx in 0..cols {
                let x = bx * BLOCK_W;
                let y = by * BLOCK_H;
                // Clamp to the framebuffer and to even dimensions (YUV 4:2:0).
                let w = (width.min(x + BLOCK_W) - x) & !1;
                let h = (height.min(y + BLOCK_H) - y) & !1;
                blocks.push(Block {
                    x,
                    y,
                    w,
                    h,
                    last_lossy_at: None,
                    recent_tile_bytes: 0,
                    change_times: VecDeque::new(),
                    last_dirty_at: None,
                    dirty: false,
                    video: false,
                    seq: 0,
                    gen: 0,
                    encoder: None,
                    rgb: Vec::new(),
                });
            }
        }
        Self { enabled, blocks, last_encode: Instant::now() - MIN_INTERVAL, frame_id: 0 }
    }

    /// Record a JPEG-encoded high-color tile inside `rect` along with its wire
    /// byte size, marking overlapping blocks as photographic motion candidates.
    pub fn mark_lossy(&mut self, rect: &InclusiveRectangle, tile_bytes: usize) {
        self.mark_lossy_at(rect, tile_bytes, Instant::now());
    }

    fn mark_lossy_at(&mut self, rect: &InclusiveRectangle, tile_bytes: usize, now: Instant) {
        if !self.enabled {
            return;
        }
        for b in &mut self.blocks {
            let overlaps = usize::from(rect.left) < b.x + b.w
                && usize::from(rect.right) >= b.x
                && usize::from(rect.top) < b.y + b.h
                && usize::from(rect.bottom) >= b.y
                && b.w > 0;
            if overlaps {
                b.last_lossy_at = Some(now);
                b.recent_tile_bytes = b.recent_tile_bytes.max(tile_bytes);
                b.record_change(now);
                b.dirty = true;
                b.last_dirty_at = Some(now);
            }
        }
    }

    /// Note a raw host `GraphicsUpdate` inside `rect`. Keeps active video blocks
    /// fed AND lets photographic candidates track real host frame cadence even
    /// while a slow link holds back tile batches.
    pub fn mark_host_update(&mut self, rect: &InclusiveRectangle) {
        self.mark_host_update_at(rect, Instant::now());
    }

    fn mark_host_update_at(&mut self, rect: &InclusiveRectangle, now: Instant) {
        if !self.enabled {
            return;
        }
        for b in &mut self.blocks {
            let overlaps = usize::from(rect.left) < b.x + b.w
                && usize::from(rect.right) >= b.x
                && usize::from(rect.top) < b.y + b.h
                && usize::from(rect.bottom) >= b.y
                && b.w > 0;
            if overlaps {
                if b.video {
                    b.dirty = true;
                    b.last_dirty_at = Some(now);
                } else if b.last_lossy_at.is_some_and(|t| now.saturating_duration_since(t) < LOSSY_MEMORY) {
                    b.record_change(now);
                }
            }
        }
    }

    /// Areas currently served as video, so the tile layer can skip them.
    pub fn active_rects(&self) -> Vec<InclusiveRectangle> {
        self.blocks.iter().filter(|b| b.video).map(Block::rect).collect()
    }

    /// True while at least one block is actively streaming H.264 video.
    pub fn has_active(&self) -> bool {
        self.blocks.iter().any(|b| b.video)
    }

    /// Force-stop H.264 on a single block (for example after a runtime browser
    /// `VideoDecoder` failure) and return its rectangle so the tile layer can
    /// immediately repaint crisp lossless pixels. When `gen` is provided, a
    /// stale failure from an older generation is ignored.
    pub fn stop_block(&mut self, block: u8, gen: Option<u8>) -> Option<InclusiveRectangle> {
        let b = self.blocks.get_mut(usize::from(block))?;
        if let Some(g) = gen {
            if g != b.gen {
                return None;
            }
        }
        b.encoder = None;
        b.video = false;
        b.dirty = false;
        b.rgb.clear();
        b.rgb.shrink_to_fit();
        b.change_times.clear();
        b.recent_tile_bytes = 0;
        b.last_lossy_at = None;
        (b.w > 0 && b.h > 0).then(|| b.rect())
    }

    /// Update motion state and produce encoder output. Runs at most every
    /// `MIN_INTERVAL`; between runs, `mark_*` keeps accumulating.
    /// `link_rate_bps` is the measured link speed in bytes/second, if known.
    pub fn step(&mut self, data: &[u8], stride: usize, bpp: usize, link_rate_bps: Option<f64>) -> Vec<VideoEvent> {
        self.step_at(data, stride, bpp, link_rate_bps, Instant::now())
    }

    fn step_at(
        &mut self,
        data: &[u8],
        stride: usize,
        bpp: usize,
        link_rate_bps: Option<f64>,
        now: Instant,
    ) -> Vec<VideoEvent> {
        if !self.enabled || now.saturating_duration_since(self.last_encode) < MIN_INTERVAL {
            return Vec::new();
        }
        self.last_encode = now;

        let target_bps = link_rate_bps
            .filter(|&r| r > 0.0)
            .map_or(BITRATE_BPS, |r| ((r * 8.0 * 0.65) as u32).clamp(MIN_BITRATE_BPS, BITRATE_BPS));
        let mut events = Vec::new();

        // First pass: handle promotions, stops, and gather blocks that need an
        // H.264 encode on this snapshot so multi-block video encodes in parallel.
        let mut expected_blocks = 0usize;
        let mut encode_list: Vec<(usize, bool)> = Vec::new();
        for (i, b) in self.blocks.iter_mut().enumerate() {
            let block = i as u8;
            if !b.video {
                if b.should_promote(now, link_rate_bps) {
                    match make_encoder(target_bps) {
                        Some(mut enc) => {
                            expected_blocks += 1;
                            enc.force_intra_frame();
                            b.encoder = Some(enc);
                            b.video = true;
                            b.seq = 0;
                            b.gen = b.gen.wrapping_add(1);
                            b.last_dirty_at = Some(now);
                            let gen = b.gen;
                            events.push(VideoEvent::Start {
                                block,
                                gen,
                                x: b.x as u16,
                                y: b.y as u16,
                                w: b.w as u16,
                                h: b.h as u16,
                            });
                            encode_list.push((i, true));
                        }
                        None => {
                            b.change_times.clear();
                        }
                    }
                }
            } else if b.last_dirty_at.is_none_or(|t| now.saturating_duration_since(t) >= STOP_IDLE) {
                b.encoder = None;
                b.video = false;
                b.rgb.clear();
                b.rgb.shrink_to_fit();
                b.change_times.clear();
                b.recent_tile_bytes = 0;
                events.push(VideoEvent::Stop { block, rect: b.rect() });
            } else if b.dirty {
                expected_blocks += 1;
                encode_list.push((i, false));
            }
            b.dirty = false;
        }
        // Encode active blocks: parallel across blocks when >= 2 blocks update
        // together so a 4-block motion scene does not stall the session thread.
        if encode_list.len() <= 1 {
            for &(idx, keyframe) in &encode_list {
                let b = &mut self.blocks[idx];
                if let Some(pkt) = encode_block(b, data, stride, bpp) {
                    let seq = b.seq;
                    b.seq = b.seq.wrapping_add(1);
                    events.push(VideoEvent::Packet {
                        block: idx as u8,
                        gen: b.gen,
                        keyframe,
                        seq,
                        group_id: 0,
                        group_count: 1,
                        data: pkt,
                    });
                }
            }
        } else {
            // Convert RGBA -> YUV in parallel across CPU cores, then run each
            // block's OpenH264 encoder (also in parallel if Send).
            let mut results: Vec<Option<(u8, u8, bool, u32, Vec<u8>)>> = vec![None; encode_list.len()];
            let mut active_refs: Vec<(usize, bool, &mut Block)> = Vec::with_capacity(encode_list.len());
            let mut list_iter = encode_list.iter().copied().peekable();
            for (idx, b) in self.blocks.iter_mut().enumerate() {
                if let Some(&(target, keyframe)) = list_iter.peek() {
                    if target == idx {
                        list_iter.next();
                        active_refs.push((idx, keyframe, b));
                    }
                }
            }
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(active_refs.len());
                for (slot, (idx, keyframe, b)) in active_refs.into_iter().enumerate() {
                    handles.push((
                        slot,
                        s.spawn(move || {
                            encode_block(b, data, stride, bpp).map(|pkt| {
                                let seq = b.seq;
                                b.seq = b.seq.wrapping_add(1);
                                (idx as u8, b.gen, keyframe, seq, pkt)
                            })
                        }),
                    ));
                }
                for (slot, h) in handles {
                    if let Ok(res) = h.join() {
                        results[slot] = res;
                    }
                }
            });
            for item in results.into_iter().flatten() {
                let (block, gen, keyframe, seq, pkt) = item;
                events.push(VideoEvent::Packet {
                    block,
                    gen,
                    keyframe,
                    seq,
                    group_id: 0,
                    group_count: 1,
                    data: pkt,
                });
            }
        }
        let pkt_count = events.iter().filter(|e| matches!(e, VideoEvent::Packet { .. })).count();
        let group_expected = expected_blocks.max(pkt_count);
        if group_expected > 1 && pkt_count > 0 {
            self.frame_id = self.frame_id.wrapping_add(1);
            if self.frame_id == 0 {
                self.frame_id = 1;
            }
            let gid = self.frame_id;
            let gcount = group_expected.min(63) as u8;
            for ev in &mut events {
                if let VideoEvent::Packet { group_id, group_count, .. } = ev {
                    *group_id = gid;
                    *group_count = gcount;
                }
            }
        }
        events
    }
}

fn make_encoder(bitrate_bps: u32) -> Option<Encoder> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(bitrate_bps))
        .max_frame_rate(FrameRate::from_hz(50.0))
        .rate_control_mode(RateControlMode::Bitrate)
        // Required for the bitrate cap to take effect; drops a frame under pressure.
        .skip_frames(true);
    Encoder::with_api_config(OpenH264API::from_source(), config).ok()
}

/// Copy a block's pixels out of the RGBA framebuffer and encode one H.264 frame.
fn encode_block(b: &mut Block, frame: &[u8], stride: usize, bpp: usize) -> Option<Vec<u8>> {
    let need = b.w * b.h * 3;
    b.rgb.clear();
    if b.rgb.capacity() < need {
        b.rgb.reserve(need - b.rgb.capacity());
    }
    for row in 0..b.h {
        let start = (b.y + row) * stride + b.x * bpp;
        for px in frame[start..start + b.w * bpp].chunks_exact(bpp) {
            b.rgb.extend_from_slice(&px[..3]);
        }
    }
    let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&b.rgb, (b.w, b.h)));
    let encoder = b.encoder.as_mut()?;
    let bitstream = encoder.encode(&yuv).ok()?;
    let out = bitstream.to_vec();
    (!out.is_empty()).then_some(out)
}

/// Build one video packet's binary message (single-block kind 3, or grouped kind 10).
pub fn packet_message_grouped(
    block: u8,
    gen: u8,
    keyframe: bool,
    seq: u32,
    group_id: u32,
    group_count: u8,
    data: &[u8],
) -> Vec<u8> {
    if group_count <= 1 || group_id == 0 {
        return packet_message(block, gen, keyframe, seq, data);
    }
    let mut msg = Vec::with_capacity(data.len() + 16);
    msg.push(10);
    msg.push(block);
    msg.push(gen);
    msg.push((u8::from(keyframe)) | (group_count.min(63) << 1));
    msg.extend_from_slice(&seq.to_le_bytes());
    msg.extend_from_slice(&group_id.to_le_bytes());
    msg.extend_from_slice(&(data.len() as u32).to_le_bytes());
    msg.extend_from_slice(data);
    msg
}

/// Build one single-block video packet's binary message.
pub fn packet_message(block: u8, gen: u8, keyframe: bool, seq: u32, data: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(data.len() + 12);
    msg.push(3);
    msg.push(block);
    msg.push(gen);
    msg.push(if keyframe { 1 } else { 0 });
    msg.extend_from_slice(&seq.to_le_bytes());
    msg.extend_from_slice(&(data.len() as u32).to_le_bytes());
    msg.extend_from_slice(data);
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_link_promotes_motion_without_fast_tile_rhythm() {
        let (w, h) = (512u16, 512u16);
        let frame = vec![128u8; usize::from(w) * usize::from(h) * 4];
        let rect = InclusiveRectangle { left: 0, top: 0, right: 255, bottom: 255 };
        let mut vid = Video::new(w, h, true);
        let t0 = Instant::now();
        let slow_rate = Some(125_000.0); // 1 Mbit/s

        // First JPEG tile (20 KB = 160 ms wire time on 1 Mbit/s).
        vid.mark_lossy_at(&rect, 20_000, t0);
        // 15 empty 20ms ticks pass while the 1 Mbit/s link drains the batch.
        for k in 1..=15u64 {
            let evs = vid.step_at(&frame, usize::from(w) * 4, 4, slow_rate, t0 + Duration::from_millis(k * 20));
            assert!(evs.is_empty(), "single frame should not promote yet");
        }
        // Second update arrives 350 ms later: even though 15 quiet step() ticks
        // ran in between, slow-link motion must promote to H.264 immediately.
        let t1 = t0 + Duration::from_millis(350);
        vid.mark_host_update_at(&rect, t1);
        let evs = vid.step_at(&frame, usize::from(w) * 4, 4, slow_rate, t1 + Duration::from_millis(25));
        assert!(evs.iter().any(|e| matches!(e, VideoEvent::Start { .. })), "expected slow-link H.264 promotion");

        // After 450 ms of stillness, video must stop so tiles repaint exact pixels.
        let t2 = t1 + Duration::from_millis(500);
        let evs2 = vid.step_at(&frame, usize::from(w) * 4, 4, slow_rate, t2);
        assert!(evs2.iter().any(|e| matches!(e, VideoEvent::Stop { .. })), "expected video stop after stillness");
    }

    #[test]
    fn text_only_host_updates_never_promote() {
        let (w, h) = (512u16, 512u16);
        let frame = vec![240u8; usize::from(w) * usize::from(h) * 4];
        let rect = InclusiveRectangle { left: 0, top: 0, right: 255, bottom: 255 };
        let mut vid = Video::new(w, h, true);
        let t0 = Instant::now();
        for k in 0..20u64 {
            let t = t0 + Duration::from_millis(k * 25);
            vid.mark_host_update_at(&rect, t);
            let evs = vid.step_at(&frame, usize::from(w) * 4, 4, Some(125_000.0), t);
            assert!(evs.is_empty(), "non-lossy text block must never promote to H.264");
        }
    }

    #[test]
    fn stop_block_demotes_active_video_for_tile_repair() {
        let (w, h) = (512u16, 512u16);
        let frame = vec![128u8; usize::from(w) * usize::from(h) * 4];
        let rect = InclusiveRectangle { left: 0, top: 0, right: 255, bottom: 255 };
        let mut vid = Video::new(w, h, true);
        let t0 = Instant::now();
        let slow_rate = Some(125_000.0);
        vid.mark_lossy_at(&rect, 20_000, t0);
        let t1 = t0 + Duration::from_millis(100);
        vid.mark_host_update_at(&rect, t1);
        let evs = vid.step_at(&frame, usize::from(w) * 4, 4, slow_rate, t1 + Duration::from_millis(25));
        let start_gen = evs
            .iter()
            .find_map(|e| match e {
                VideoEvent::Start { block: 0, gen, .. } => Some(*gen),
                _ => None,
            })
            .expect("block 0 started");
        assert!(vid.has_active());
        // Stale generation vfail must be ignored.
        assert!(vid.stop_block(0, Some(start_gen.wrapping_sub(1))).is_none());
        assert!(vid.has_active());

        let repair_rect = vid.stop_block(0, Some(start_gen)).expect("repair rect");
        assert_eq!(repair_rect, InclusiveRectangle { left: 0, top: 0, right: 511, bottom: 511 });
        assert!(!vid.has_active());
    }
}
