//! Windows' graphics pipeline (MS-RDPEGFX), in two modes:
//!
//! 1. **Lossless compositor (`channel_lossless`)** — default when the Windows
//!    host has `ImageQuality = 1` (Lossless RemoteFX Adaptive Graphics).
//!    Advertises EGFX with H.264 disabled (`AVC_DISABLED`). Windows sends
//!    bit-exact `Planar` / `ClearCodec` / `Uncompressed` updates plus copy,
//!    fill and cache commands bracketed by real `StartFrame` / `EndFrame`
//!    boundaries. `LosslessCompositor` maintains the authoritative RGBA32
//!    surface framebuffer in memory and hands complete, tear-free frames to
//!    `Tiles` (with `SurfaceToSurface` copy hints and `FrameAcknowledge`
//!    backpressure).
//! 2. **H.264 passthrough (`channel`)** — used when `USE_EGFX=on` explicitly
//!    requests Windows' hardware H.264 stream forwarded straight to the browser.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ironrdp_core::{decode_cursor, impl_as_any, Decode as _, ReadCursor};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_egfx::pdu::{
    avc_to_annex_b, is_avc_format, Avc420BitmapStream, Avc444BitmapStream, CapabilitiesAdvertisePdu,
    CapabilitiesV8Flags, CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet, Codec1Type, Encoding,
    FrameAcknowledgePdu, GfxPdu, QueueDepth, WireToSurface2Pdu,
};
use ironrdp_graphics::clearcodec::ClearCodecDecoder;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::progressive::{ProgressiveDecoder, TILE_DIM};
use ironrdp_graphics::rdp6::BitmapStreamDecoder;
use ironrdp_graphics::zgfx;
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use ironrdp_pdu::{decode_err, PduResult};
use ironrdp_session::image::DecodedImage;

/// `(x, y, width, height)`.
pub type Rect = (u16, u16, u16, u16);

/// One thing for the browser to do, in order (H.264 passthrough mode).
pub enum Op {
    /// The output (the browser's canvas) is now this size; all surfaces are gone.
    Reset { width: u32, height: u32 },
    CreateSurface { id: u16, width: u16, height: u16 },
    DeleteSurface { id: u16 },
    /// Show a surface at this position of the output, optionally scaled to
    /// `(target_w, target_h)` when Windows maps a scaled surface.
    MapSurface { id: u16, x: u32, y: u32, target_w: Option<u32>, target_h: Option<u32> },
    /// Pixels the portal decoded (24-bit RGB), for a rectangle of a surface.
    Pixels { surface: u16, rect: Rect, rgb: Vec<u8> },
    /// One H.264 picture (Annex B) for the surface's decoder. When `draw` is set,
    /// `rects` of the decoded picture are copied to the same place on the surface.
    Video { surface: u16, draw: bool, key: bool, rects: Vec<Rect>, data: Vec<u8> },
    Fill { surface: u16, rgb: [u8; 3], rects: Vec<Rect> },
    /// Copy `rect` of surface `from` to each point on surface `to`.
    Copy { from: u16, to: u16, rect: Rect, points: Vec<(u16, u16)> },
    ToCache { surface: u16, slot: u16, rect: Rect },
    FromCache { slot: u16, surface: u16, points: Vec<(u16, u16)> },
    Evict { slot: u16 },
    /// Everything since the frame began is complete; the browser acknowledges it.
    EndFrame { id: u32 },
}

/// One complete, tear-free Windows frame produced by [`LosslessCompositor`].
#[derive(Debug, Clone)]
pub struct LosslessFrame {
    pub id: u32,
    pub resized: Option<(u16, u16)>,
    pub dirty: Vec<InclusiveRectangle>,
    pub copy_hint: Option<(i32, i32)>,
    /// Elapsed ms from `StartFrame` to `EndFrame` (wire + decode time).
    pub wire_ms: f32,
    /// Microseconds spent decoding Planar/ClearCodec/Uncompressed inside this frame.
    pub decode_us: u64,
    /// Monotonic timestamp when `StartFrame` arrived.
    pub start_at: Option<Instant>,
    /// Monotonic timestamp when `EndFrame` completed.
    pub end_at: Instant,
}

/// Byte counters per EGFX codec stream, logged once a second for measurement.
#[derive(Default, Clone, Copy, Debug)]
pub struct StreamStats {
    pub avc420_bytes: usize,
    pub avc444_main_bytes: usize,
    pub avc444_aux_bytes: usize,
    pub pixels_bytes: usize,
    pub raw_in_bytes: usize,
    pub planar_bytes: usize,
    pub clear_bytes: usize,
    pub w2s2_bytes: usize,
}

struct SurfaceBuf {
    w: u16,
    h: u16,
    rgba: Vec<u8>,
    mapped: Option<(u32, u32, Option<(u32, u32)>)>,
}

struct CachedTile {
    w: u16,
    h: u16,
    rgba: Vec<u8>,
}

/// Authoritative in-memory RGBA32 compositor for lossless EGFX sessions.
///
/// Applies every EGFX surface command directly in RAM and emits complete
/// [`LosslessFrame`] boundaries on `EndFrame` so `Tiles` never sees a half-drawn
/// frame and never needs strip-coalescing timers.
#[derive(Default)]
pub struct LosslessCompositor {
    out_w: u16,
    out_h: u16,
    surfaces: HashMap<u16, SurfaceBuf>,
    cache: HashMap<u16, CachedTile>,
    output: Vec<u8>,
    dirty: Vec<InclusiveRectangle>,
    copy_hint: Option<(i32, i32)>,
    copy_hint_area: usize,
    copy_scratch: Vec<u8>,
    pending_resize: Option<(u16, u16)>,
    /// True once at least one frame has been finalized for the current output size.
    ready: bool,
}

impl LosslessCompositor {
    pub fn reset(&mut self, width: u32, height: u32) {
        let w = width.clamp(1, u32::from(u16::MAX)) as u16;
        let h = height.clamp(1, u32::from(u16::MAX)) as u16;
        // Per MS-RDPEGFX 3.3.5.14: ResetGraphics destroys all surfaces and
        // resizes the output buffer, while keeping the bitmap cache intact.
        self.surfaces.clear();
        self.output.clear();
        self.dirty.clear();
        self.copy_hint = None;
        self.copy_hint_area = 0;
        self.out_w = w;
        self.out_h = h;
        self.pending_resize = Some((w, h));
        self.ready = false;
    }

    pub fn create_surface(&mut self, id: u16, width: u16, height: u16) {
        let len = usize::from(width) * usize::from(height) * 4;
        let mut rgba = vec![0u8; len];
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 0xFF;
        }
        self.surfaces.insert(id, SurfaceBuf { w: width, h: height, rgba, mapped: None });
    }

    pub fn delete_surface(&mut self, id: u16) {
        self.surfaces.remove(&id);
    }

    pub fn map_surface(&mut self, id: u16, x: u32, y: u32, target: Option<(u32, u32)>) {
        let rect = if let Some(s) = self.surfaces.get_mut(&id) {
            s.mapped = Some((x, y, target));
            let (rw, rh) = target.unwrap_or((u32::from(s.w), u32::from(s.h)));
            Some((x, y, rw, rh))
        } else {
            None
        };
        if let Some((ox, oy, rw, rh)) = rect {
            self.mark_output_dirty(ox, oy, rw, rh);
        }
    }

    fn mark_surface_dirty(&mut self, surface_id: u16, x: u16, y: u16, w: u16, h: u16) {
        if w == 0 || h == 0 {
            return;
        }
        let mapped = self.surfaces.get(&surface_id).and_then(|s| s.mapped.map(|m| (m, s.w, s.h)));
        let Some(((ox, oy, target), sw, sh)) = mapped else { return };
        if let Some((tw, th)) = target {
            if sw > 0 && sh > 0 {
                let dx0 = ox + (u32::from(x) * tw) / u32::from(sw);
                let dy0 = oy + (u32::from(y) * th) / u32::from(sh);
                let dx1 = ox + ((u32::from(x) + u32::from(w)) * tw).div_ceil(u32::from(sw));
                let dy1 = oy + ((u32::from(y) + u32::from(h)) * th).div_ceil(u32::from(sh));
                self.mark_output_dirty(dx0, dy0, dx1.saturating_sub(dx0), dy1.saturating_sub(dy0));
            }
        } else {
            self.mark_output_dirty(ox + u32::from(x), oy + u32::from(y), u32::from(w), u32::from(h));
        }
    }

    fn mark_output_dirty(&mut self, x: u32, y: u32, w: u32, h: u32) {
        if w == 0 || h == 0 || self.out_w == 0 || self.out_h == 0 {
            return;
        }
        let ow = u32::from(self.out_w);
        let oh = u32::from(self.out_h);
        if x >= ow || y >= oh {
            return;
        }
        let right = (x + w).min(ow).saturating_sub(1) as u16;
        let bottom = (y + h).min(oh).saturating_sub(1) as u16;
        self.dirty.push(InclusiveRectangle { left: x as u16, top: y as u16, right, bottom });
    }

    pub fn apply_rgb24(&mut self, surface_id: u16, (x, y, w, h): Rect, rgb: &[u8]) {
        let Some(s) = self.surfaces.get_mut(&surface_id) else { return };
        let (sw, sh) = (usize::from(s.w), usize::from(s.h));
        let (x0, y0, rw, rh) = (usize::from(x), usize::from(y), usize::from(w), usize::from(h));
        let cw = rw.min(sw.saturating_sub(x0));
        let ch = rh.min(sh.saturating_sub(y0));
        if cw == 0 || ch == 0 {
            return;
        }
        for row in 0..ch {
            let src_row = row * rw * 3;
            let dst_row = ((y0 + row) * sw + x0) * 4;
            if src_row + cw * 3 > rgb.len() {
                break;
            }
            let src = &rgb[src_row..src_row + cw * 3];
            let dst = &mut s.rgba[dst_row..dst_row + cw * 4];
            for (d, p) in dst.chunks_exact_mut(4).zip(src.chunks_exact(3)) {
                d[0] = p[0];
                d[1] = p[1];
                d[2] = p[2];
                d[3] = 0xFF;
            }
        }
        self.mark_surface_dirty(surface_id, x, y, cw as u16, ch as u16);
    }

    pub fn apply_bgra32(&mut self, surface_id: u16, (x, y, w, h): Rect, bgra: &[u8]) {
        let Some(s) = self.surfaces.get_mut(&surface_id) else { return };
        let (sw, sh) = (usize::from(s.w), usize::from(s.h));
        let (x0, y0, rw, rh) = (usize::from(x), usize::from(y), usize::from(w), usize::from(h));
        let cw = rw.min(sw.saturating_sub(x0));
        let ch = rh.min(sh.saturating_sub(y0));
        if cw == 0 || ch == 0 {
            return;
        }
        for row in 0..ch {
            let src_row = row * rw * 4;
            let dst_row = ((y0 + row) * sw + x0) * 4;
            if src_row + cw * 4 > bgra.len() {
                break;
            }
            let src = &bgra[src_row..src_row + cw * 4];
            let dst = &mut s.rgba[dst_row..dst_row + cw * 4];
            for (d, p) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                d[0] = p[2];
                d[1] = p[1];
                d[2] = p[0];
                d[3] = 0xFF;
            }
        }
        self.mark_surface_dirty(surface_id, x, y, cw as u16, ch as u16);
    }

    pub fn apply_rgba32_subrect(
        &mut self,
        surface_id: u16,
        (x, y, w, h): Rect,
        rgba: &[u8],
        src_stride_px: usize,
        src_x: usize,
        src_y: usize,
    ) {
        let Some(s) = self.surfaces.get_mut(&surface_id) else { return };
        let (sw, sh) = (usize::from(s.w), usize::from(s.h));
        let (x0, y0, rw, rh) = (usize::from(x), usize::from(y), usize::from(w), usize::from(h));
        let cw = rw.min(sw.saturating_sub(x0));
        let ch = rh.min(sh.saturating_sub(y0));
        if cw == 0 || ch == 0 {
            return;
        }
        for row in 0..ch {
            let src_off = ((src_y + row) * src_stride_px + src_x) * 4;
            let dst_off = ((y0 + row) * sw + x0) * 4;
            if src_off + cw * 4 > rgba.len() {
                break;
            }
            let src = &rgba[src_off..src_off + cw * 4];
            let dst = &mut s.rgba[dst_off..dst_off + cw * 4];
            for (d, p) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                d[0] = p[0];
                d[1] = p[1];
                d[2] = p[2];
                d[3] = 0xFF;
            }
        }
        self.mark_surface_dirty(surface_id, x, y, cw as u16, ch as u16);
    }

    pub fn apply_fill(&mut self, surface_id: u16, rgb: [u8; 3], rects: &[Rect]) {
        let px = [rgb[0], rgb[1], rgb[2], 0xFF];
        let mut dirty_rects = Vec::with_capacity(rects.len());
        if let Some(s) = self.surfaces.get_mut(&surface_id) {
            let (sw, sh) = (usize::from(s.w), usize::from(s.h));
            for &(x, y, w, h) in rects {
                let (x0, y0, rw, rh) = (usize::from(x), usize::from(y), usize::from(w), usize::from(h));
                let cw = rw.min(sw.saturating_sub(x0));
                let ch = rh.min(sh.saturating_sub(y0));
                if cw == 0 || ch == 0 {
                    continue;
                }
                for row in 0..ch {
                    let off = ((y0 + row) * sw + x0) * 4;
                    for d in s.rgba[off..off + cw * 4].chunks_exact_mut(4) {
                        d.copy_from_slice(&px);
                    }
                }
                dirty_rects.push((x, y, cw as u16, ch as u16));
            }
        }
        for (x, y, w, h) in dirty_rects {
            self.mark_surface_dirty(surface_id, x, y, w, h);
        }
    }

    pub fn apply_copy(&mut self, from: u16, to: u16, (sx, sy, w, h): Rect, points: &[(u16, u16)]) {
        if w == 0 || h == 0 || points.is_empty() {
            return;
        }
        let (cw, ch) = {
            let Some(src) = self.surfaces.get(&from) else { return };
            let (sw, sh) = (usize::from(src.w), usize::from(src.h));
            let (x0, y0) = (usize::from(sx), usize::from(sy));
            let cw = usize::from(w).min(sw.saturating_sub(x0));
            let ch = usize::from(h).min(sh.saturating_sub(y0));
            if cw == 0 || ch == 0 {
                return;
            }
            self.copy_scratch.clear();
            self.copy_scratch.reserve(cw * ch * 4);
            for row in 0..ch {
                let off = ((y0 + row) * sw + x0) * 4;
                self.copy_scratch.extend_from_slice(&src.rgba[off..off + cw * 4]);
            }
            (cw, ch)
        };
        let mut dirty_rects = Vec::with_capacity(points.len());
        if let Some(dst) = self.surfaces.get_mut(&to) {
            let (dw, dh) = (usize::from(dst.w), usize::from(dst.h));
            for &(dx, dy) in points {
                let (x0, y0) = (usize::from(dx), usize::from(dy));
                let pw = cw.min(dw.saturating_sub(x0));
                let ph = ch.min(dh.saturating_sub(y0));
                if pw == 0 || ph == 0 {
                    continue;
                }
                for row in 0..ph {
                    let s_off = row * cw * 4;
                    let d_off = ((y0 + row) * dw + x0) * 4;
                    dst.rgba[d_off..d_off + pw * 4].copy_from_slice(&self.copy_scratch[s_off..s_off + pw * 4]);
                }
                dirty_rects.push((dx, dy, pw as u16, ph as u16));
                if from == to {
                    let area = pw * ph;
                    let delta = (i32::from(dx) - i32::from(sx), i32::from(dy) - i32::from(sy));
                    if (delta.0 != 0 || delta.1 != 0) && area > self.copy_hint_area {
                        self.copy_hint_area = area;
                        self.copy_hint = Some(delta);
                    }
                }
            }
        }
        for (x, y, rw, rh) in dirty_rects {
            self.mark_surface_dirty(to, x, y, rw, rh);
        }
    }

    pub fn apply_to_cache(&mut self, surface_id: u16, slot: u16, (sx, sy, w, h): Rect) {
        let Some(src) = self.surfaces.get(&surface_id) else { return };
        let (sw, sh) = (usize::from(src.w), usize::from(src.h));
        let (x0, y0) = (usize::from(sx), usize::from(sy));
        let cw = usize::from(w).min(sw.saturating_sub(x0));
        let ch = usize::from(h).min(sh.saturating_sub(y0));
        if cw == 0 || ch == 0 {
            return;
        }
        let mut rgba = Vec::with_capacity(cw * ch * 4);
        for row in 0..ch {
            let off = ((y0 + row) * sw + x0) * 4;
            rgba.extend_from_slice(&src.rgba[off..off + cw * 4]);
        }
        self.cache.insert(slot, CachedTile { w: cw as u16, h: ch as u16, rgba });
    }

    pub fn apply_from_cache(&mut self, slot: u16, surface_id: u16, points: &[(u16, u16)]) {
        let Some(tile) = self.cache.get(&slot) else { return };
        let (tw, th) = (usize::from(tile.w), usize::from(tile.h));
        let mut dirty_rects = Vec::with_capacity(points.len());
        if let Some(dst) = self.surfaces.get_mut(&surface_id) {
            let (dw, dh) = (usize::from(dst.w), usize::from(dst.h));
            for &(dx, dy) in points {
                let (x0, y0) = (usize::from(dx), usize::from(dy));
                let pw = tw.min(dw.saturating_sub(x0));
                let ph = th.min(dh.saturating_sub(y0));
                if pw == 0 || ph == 0 {
                    continue;
                }
                for row in 0..ph {
                    let s_off = row * tw * 4;
                    let d_off = ((y0 + row) * dw + x0) * 4;
                    dst.rgba[d_off..d_off + pw * 4].copy_from_slice(&tile.rgba[s_off..s_off + pw * 4]);
                }
                dirty_rects.push((dx, dy, pw as u16, ph as u16));
            }
        }
        for (x, y, rw, rh) in dirty_rects {
            self.mark_surface_dirty(surface_id, x, y, rw, rh);
        }
    }

    pub fn evict_cache(&mut self, slot: u16) {
        self.cache.remove(&slot);
    }

    /// Returns the single mapped surface ID when it maps 1:1 to the whole output
    /// at `(0, 0)`, allowing `Tiles` to read straight from it without copying.
    fn single_direct_surface(&self) -> Option<u16> {
        let mut found = None;
        for (&id, s) in &self.surfaces {
            let Some((ox, oy, target)) = s.mapped else { continue };
            if found.is_some() || ox != 0 || oy != 0 || target.is_some() || s.w != self.out_w || s.h != self.out_h {
                return None;
            }
            found = Some(id);
        }
        found
    }

    fn composite_to_output(&mut self) {
        let (ow, oh) = (usize::from(self.out_w), usize::from(self.out_h));
        if ow == 0 || oh == 0 {
            return;
        }
        let need = ow * oh * 4;
        if self.output.len() != need {
            self.output.resize(need, 0);
            for px in self.output.chunks_exact_mut(4) {
                px[3] = 0xFF;
            }
        }
        let mut ids: Vec<u16> = self.surfaces.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let Some(s) = self.surfaces.get(&id) else { continue };
            let Some((ox, oy, target)) = s.mapped else { continue };
            let (sw, sh) = (usize::from(s.w), usize::from(s.h));
            if sw == 0 || sh == 0 {
                continue;
            }
            let (ox, oy) = (ox as usize, oy as usize);
            if let Some((tw, th)) = target {
                let (tw, th) = (tw as usize, th as usize);
                let ch = th.min(oh.saturating_sub(oy));
                let cw = tw.min(ow.saturating_sub(ox));
                for dy in 0..ch {
                    let sy = (dy * sh) / th.max(1);
                    let d_row = ((oy + dy) * ow + ox) * 4;
                    let s_row = sy * sw * 4;
                    for dx in 0..cw {
                        let sx = (dx * sw) / tw.max(1);
                        self.output[d_row + dx * 4..d_row + dx * 4 + 4]
                            .copy_from_slice(&s.rgba[s_row + sx * 4..s_row + sx * 4 + 4]);
                    }
                }
            } else {
                let cw = sw.min(ow.saturating_sub(ox));
                let ch = sh.min(oh.saturating_sub(oy));
                for row in 0..ch {
                    let d_off = ((oy + row) * ow + ox) * 4;
                    let s_off = row * sw * 4;
                    self.output[d_off..d_off + cw * 4].copy_from_slice(&s.rgba[s_off..s_off + cw * 4]);
                }
            }
        }
    }

    pub fn end_frame(&mut self, id: u32) -> LosslessFrame {
        if self.single_direct_surface().is_none() {
            self.composite_to_output();
        }
        self.ready = self.out_w > 0 && self.out_h > 0;
        let resized = self.pending_resize.take();
        let dirty = std::mem::take(&mut self.dirty);
        let copy_hint = self.copy_hint.take();
        self.copy_hint_area = 0;
        LosslessFrame {
            id,
            resized,
            dirty,
            copy_hint,
            wire_ms: 0.0,
            decode_us: 0,
            start_at: None,
            end_at: Instant::now(),
        }
    }

    /// Borrow the authoritative RGBA32 output framebuffer (`(bytes, stride, w, h)`).
    pub fn frame_slice(&self) -> Option<(&[u8], usize, u16, u16)> {
        if !self.ready || self.out_w == 0 || self.out_h == 0 {
            return None;
        }
        let stride = usize::from(self.out_w) * 4;
        if let Some(id) = self.single_direct_surface() {
            return Some((&self.surfaces[&id].rgba, stride, self.out_w, self.out_h));
        }
        if self.output.len() == stride * usize::from(self.out_h) {
            return Some((&self.output, stride, self.out_w, self.out_h));
        }
        None
    }
}

/// What the channel and the session share.
#[derive(Default)]
pub struct Shared {
    pub ops: Vec<Op>,
    /// The channel's id once Windows opened it (needed to send acknowledgements).
    pub channel_id: Option<u32>,
    /// Windows confirmed the pipeline: the legacy screen path goes quiet.
    pub active: bool,
    /// True when running in lossless-compositor mode (`channel_lossless`).
    pub lossless: bool,
    /// In-memory RGBA32 compositor for lossless EGFX sessions.
    pub compositor: LosslessCompositor,
    /// Complete frames emitted on `EndFrame` (lossless mode).
    pub frames: Vec<LosslessFrame>,
    /// Per-stream byte breakdown since the last diagnostic report.
    pub stats: StreamStats,
}

pub type SharedRef = Arc<Mutex<Shared>>;

pub struct Channel {
    shared: SharedRef,
    lossless: bool,
    decompressor: zgfx::Decompressor,
    buffer: Vec<u8>,
    rgb_scratch: Vec<u8>,
    clearcodec: Option<ClearCodecDecoder>,
    planar: BitmapStreamDecoder,
    progressive: ProgressiveDecoder,
    rfx: ironrdp_session::rfx::DecodingContext,
    surfaces: HashMap<u16, (u16, u16)>,
    frame_started: Option<Instant>,
    frame_decode_us: u64,
}

impl_as_any!(Channel);

/// Graphics pipeline in H.264 passthrough mode (forwarded to the browser).
pub fn channel() -> (Channel, SharedRef) {
    make_channel(false)
}

/// Graphics pipeline in lossless compositor mode (`AVC_DISABLED`): decodes
/// Windows' lossless `Planar`/`ClearCodec`/`Uncompressed` + copy/fill/cache
/// frames into [`LosslessCompositor`] and emits tear-free [`LosslessFrame`]s.
pub fn channel_lossless() -> (Channel, SharedRef) {
    make_channel(true)
}

fn make_channel(lossless: bool) -> (Channel, SharedRef) {
    let shared = Arc::new(Mutex::new(Shared { lossless, ..Default::default() }));
    let channel = Channel {
        shared: shared.clone(),
        lossless,
        decompressor: zgfx::Decompressor::new(),
        buffer: Vec::new(),
        rgb_scratch: Vec::new(),
        clearcodec: None,
        planar: BitmapStreamDecoder::default(),
        progressive: ProgressiveDecoder::new(),
        rfx: ironrdp_session::rfx::DecodingContext::new(),
        surfaces: HashMap::new(),
        frame_started: None,
        frame_decode_us: 0,
    };
    (channel, shared)
}

/// The acknowledgement Windows waits for before sending more frames.
pub fn frame_ack(frame_id: u32, total_frames_decoded: u32) -> DvcMessage {
    frame_ack_with_depth(frame_id, total_frames_decoded, QueueDepth::Unavailable)
}

/// Frame acknowledgement with an explicit `queueDepth` (e.g. `QueueDepth::Suspend`
/// = `0xFFFF_FFFF` to disable Windows' frame-ack wait for throughput diagnostics).
pub fn frame_ack_suspend(frame_id: u32, total_frames_decoded: u32) -> DvcMessage {
    frame_ack_with_depth(frame_id, total_frames_decoded, QueueDepth::Suspend)
}

fn frame_ack_with_depth(frame_id: u32, total_frames_decoded: u32, queue_depth: QueueDepth) -> DvcMessage {
    Box::new(GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
        queue_depth,
        frame_id,
        total_frames_decoded,
    }))
}

fn rect(r: &ExclusiveRectangle) -> Rect {
    (r.left, r.top, r.right.saturating_sub(r.left), r.bottom.saturating_sub(r.top))
}

/// Annex B bytes (start codes) for the browser, and whether they start a new
/// sequence the decoder can begin at (an IDR picture or parameter sets).
fn annex_b(data: &[u8]) -> (Vec<u8>, bool) {
    let bytes = if is_avc_format(data) { avc_to_annex_b(data) } else { data.to_vec() };
    let mut key = false;
    let mut i = 0;
    while i + 3 < bytes.len() {
        let start = if bytes[i..].starts_with(&[0, 0, 1]) {
            Some(i + 3)
        } else if bytes[i..].starts_with(&[0, 0, 0, 1]) {
            Some(i + 4)
        } else {
            None
        };
        if let Some(s) = start {
            if let Some(&nal) = bytes.get(s) {
                if matches!(nal & 0x1f, 5 | 7) {
                    key = true;
                    break;
                }
            }
            i = s;
        } else {
            i += 1;
        }
    }
    (bytes, key)
}

impl Channel {
    fn push(&self, op: Op) {
        self.shared.lock().unwrap().ops.push(op);
    }

    fn video(&self, surface: u16, stream: &Avc420BitmapStream<'_>, draw: bool) {
        let (data, key) = annex_b(stream.data);
        let rects = stream.rectangles.iter().map(rect).collect();
        self.push(Op::Video { surface, draw, key, rects, data });
    }

    fn wire_to_surface(&mut self, pdu: ironrdp_egfx::pdu::WireToSurface1Pdu) -> PduResult<()> {
        let dest = rect(&pdu.destination_rectangle);
        let (_, _, w, h) = dest;
        let surface = pdu.surface_id;
        let wire_len = pdu.bitmap_data.len();
        match pdu.codec_id {
            Codec1Type::Avc420 => {
                if self.lossless {
                    tracing::warn!("lossless graphics pipeline: unexpected Avc420 update ignored");
                    return Ok(());
                }
                let mut cursor = ReadCursor::new(&pdu.bitmap_data);
                let stream = Avc420BitmapStream::decode(&mut cursor).map_err(|e| decode_err!(e))?;
                self.shared.lock().unwrap().stats.avc420_bytes += stream.data.len();
                self.video(surface, &stream, true);
            }
            Codec1Type::Avc444 | Codec1Type::Avc444v2 => {
                if self.lossless {
                    tracing::warn!("lossless graphics pipeline: unexpected Avc444 update ignored");
                    return Ok(());
                }
                let mut cursor = ReadCursor::new(&pdu.bitmap_data);
                let stream = Avc444BitmapStream::decode(&mut cursor).map_err(|e| decode_err!(e))?;
                if stream.encoding == Encoding::CHROMA {
                    self.shared.lock().unwrap().stats.avc444_aux_bytes += stream.stream1.data.len();
                    self.video(surface, &stream.stream1, false);
                } else {
                    self.shared.lock().unwrap().stats.avc444_main_bytes += stream.stream1.data.len();
                    self.video(surface, &stream.stream1, true);
                    if let Some(aux) = &stream.stream2 {
                        self.shared.lock().unwrap().stats.avc444_aux_bytes += aux.data.len();
                        self.video(surface, aux, false);
                    }
                }
            }
            Codec1Type::Uncompressed => {
                if self.lossless {
                    let mut sh = self.shared.lock().unwrap();
                    sh.stats.pixels_bytes += wire_len;
                    sh.compositor.apply_bgra32(surface, dest, &pdu.bitmap_data);
                } else {
                    let rgb: Vec<u8> = pdu.bitmap_data.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
                    self.shared.lock().unwrap().stats.pixels_bytes += rgb.len();
                    self.push(Op::Pixels { surface, rect: dest, rgb });
                }
            }
            Codec1Type::ClearCodec => {
                let bgra = self
                    .clearcodec
                    .get_or_insert_with(ClearCodecDecoder::new)
                    .decode(&pdu.bitmap_data, w, h)
                    .map_err(|e| ironrdp_pdu::pdu_other_err!("ClearCodec decode", source: e))?;
                if self.lossless {
                    let mut sh = self.shared.lock().unwrap();
                    sh.stats.clear_bytes += wire_len;
                    sh.compositor.apply_bgra32(surface, dest, &bgra);
                } else {
                    let rgb: Vec<u8> = bgra.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
                    self.shared.lock().unwrap().stats.pixels_bytes += rgb.len();
                    self.push(Op::Pixels { surface, rect: dest, rgb });
                }
            }
            Codec1Type::Planar => {
                if self.lossless {
                    let t0 = Instant::now();
                    self.rgb_scratch.clear();
                    self.planar
                        .decode_bitmap_stream_to_rgb24(
                            &pdu.bitmap_data,
                            &mut self.rgb_scratch,
                            usize::from(w),
                            usize::from(h),
                        )
                        .map_err(|e| ironrdp_pdu::pdu_other_err!("Planar decode", source: e))?;
                    let mut sh = self.shared.lock().unwrap();
                    sh.stats.planar_bytes += wire_len;
                    sh.compositor.apply_rgb24(surface, dest, &self.rgb_scratch);
                    self.frame_decode_us += t0.elapsed().as_micros() as u64;
                } else {
                    let mut rgb = Vec::new();
                    self.planar
                        .decode_bitmap_stream_to_rgb24(&pdu.bitmap_data, &mut rgb, usize::from(w), usize::from(h))
                        .map_err(|e| ironrdp_pdu::pdu_other_err!("Planar decode", source: e))?;
                    self.shared.lock().unwrap().stats.pixels_bytes += rgb.len();
                    self.push(Op::Pixels { surface, rect: dest, rgb });
                }
            }
            Codec1Type::RemoteFx if self.lossless && w > 0 && h > 0 => {
                let mut img = DecodedImage::new(PixelFormat::RgbA32, w, h);
                let r = InclusiveRectangle { left: 0, top: 0, right: w - 1, bottom: h - 1 };
                let mut cur = ReadCursor::new(&pdu.bitmap_data);
                while !cur.is_empty() {
                    if let Err(e) = self.rfx.decode(&mut img, &r, &mut cur) {
                        tracing::warn!("graphics pipeline: RemoteFx decode error: {e}");
                        break;
                    }
                }
                let mut sh = self.shared.lock().unwrap();
                sh.stats.pixels_bytes += wire_len;
                sh.compositor.apply_rgba32_subrect(surface, dest, img.data(), usize::from(w), 0, 0);
            }
            other => {
                tracing::warn!("graphics pipeline: codec {other:?} is not supported; area not drawn");
            }
        }
        Ok(())
    }

    fn wire_to_surface2(&mut self, pdu: WireToSurface2Pdu) -> PduResult<()> {
        if !self.lossless {
            tracing::debug!("graphics pipeline: ignored WireToSurface2");
            return Ok(());
        }
        let Some(&(sw, sh)) = self.surfaces.get(&pdu.surface_id) else {
            return Ok(());
        };
        let wire_len = pdu.bitmap_data.len();
        let tiles = match self.progressive.decode_bitmap(
            pdu.surface_id,
            pdu.codec_context_id,
            sw,
            sh,
            &pdu.bitmap_data,
        ) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("graphics pipeline: WireToSurface2 decode error: {e}");
                return Ok(());
            }
        };
        let mut st = self.shared.lock().unwrap();
        st.stats.w2s2_bytes += wire_len;
        for tile in tiles {
            let tile_left = tile.x_idx.saturating_mul(TILE_DIM);
            let tile_top = tile.y_idx.saturating_mul(TILE_DIM);
            for r in tile.update_rectangles {
                let w = r.right.saturating_sub(r.left);
                let h = r.bottom.saturating_sub(r.top);
                if w == 0 || h == 0 {
                    continue;
                }
                let sx = usize::from(r.left.saturating_sub(tile_left));
                let sy = usize::from(r.top.saturating_sub(tile_top));
                st.compositor.apply_rgba32_subrect(
                    pdu.surface_id,
                    (r.left, r.top, w, h),
                    &tile.pixels,
                    usize::from(TILE_DIM),
                    sx,
                    sy,
                );
            }
        }
        Ok(())
    }

    fn handle(&mut self, pdu: GfxPdu) -> PduResult<()> {
        match pdu {
            GfxPdu::CapabilitiesConfirm(confirm) => {
                tracing::debug!(
                    "graphics pipeline confirmed (lossless={}): {:?}",
                    self.lossless,
                    confirm.0
                );
                self.shared.lock().unwrap().active = true;
            }
            GfxPdu::ResetGraphics(p) => {
                self.surfaces.clear();
                if self.lossless {
                    self.shared.lock().unwrap().compositor.reset(p.width, p.height);
                } else {
                    self.push(Op::Reset { width: p.width, height: p.height });
                }
            }
            GfxPdu::CreateSurface(p) => {
                self.surfaces.insert(p.surface_id, (p.width, p.height));
                if self.lossless {
                    self.shared.lock().unwrap().compositor.create_surface(p.surface_id, p.width, p.height);
                } else {
                    self.push(Op::CreateSurface { id: p.surface_id, width: p.width, height: p.height });
                }
            }
            GfxPdu::DeleteSurface(p) => {
                self.surfaces.remove(&p.surface_id);
                if self.lossless {
                    self.shared.lock().unwrap().compositor.delete_surface(p.surface_id);
                } else {
                    self.push(Op::DeleteSurface { id: p.surface_id });
                }
            }
            GfxPdu::MapSurfaceToOutput(p) => {
                if self.lossless {
                    self.shared
                        .lock()
                        .unwrap()
                        .compositor
                        .map_surface(p.surface_id, p.output_origin_x, p.output_origin_y, None);
                } else {
                    self.push(Op::MapSurface {
                        id: p.surface_id,
                        x: p.output_origin_x,
                        y: p.output_origin_y,
                        target_w: None,
                        target_h: None,
                    });
                }
            }
            GfxPdu::MapSurfaceToScaledOutput(p) => {
                if self.lossless {
                    self.shared.lock().unwrap().compositor.map_surface(
                        p.surface_id,
                        p.output_origin_x,
                        p.output_origin_y,
                        Some((p.target_width, p.target_height)),
                    );
                } else {
                    self.push(Op::MapSurface {
                        id: p.surface_id,
                        x: p.output_origin_x,
                        y: p.output_origin_y,
                        target_w: Some(p.target_width),
                        target_h: Some(p.target_height),
                    });
                }
            }
            GfxPdu::StartFrame(_) => {
                if self.lossless {
                    self.frame_started = Some(Instant::now());
                    self.frame_decode_us = 0;
                    self.progressive.begin_frame();
                }
            }
            GfxPdu::EndFrame(p) => {
                if self.lossless {
                    self.progressive.end_frame();
                    let now = Instant::now();
                    let start_at = self.frame_started.take();
                    let wire_ms = start_at.map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f32() * 1000.0);
                    let decode_us = std::mem::replace(&mut self.frame_decode_us, 0);
                    let mut sh = self.shared.lock().unwrap();
                    let mut frame = sh.compositor.end_frame(p.frame_id);
                    frame.wire_ms = wire_ms;
                    frame.decode_us = decode_us;
                    frame.start_at = start_at;
                    frame.end_at = now;
                    sh.frames.push(frame);
                } else {
                    self.push(Op::EndFrame { id: p.frame_id });
                }
            }
            GfxPdu::WireToSurface1(p) => {
                if let Err(e) = self.wire_to_surface(p) {
                    tracing::warn!("graphics pipeline: dropped an update: {e}");
                }
            }
            GfxPdu::WireToSurface2(p) => {
                if let Err(e) = self.wire_to_surface2(p) {
                    tracing::warn!("graphics pipeline: dropped a progressive update: {e}");
                }
            }
            GfxPdu::SolidFill(p) => {
                let rgb = [p.fill_pixel.r, p.fill_pixel.g, p.fill_pixel.b];
                let rects: Vec<Rect> = p.rectangles.iter().map(rect).collect();
                if self.lossless {
                    self.shared.lock().unwrap().compositor.apply_fill(p.surface_id, rgb, &rects);
                } else {
                    self.push(Op::Fill { surface: p.surface_id, rgb, rects });
                }
            }
            GfxPdu::SurfaceToSurface(p) => {
                let r = rect(&p.source_rectangle);
                let points: Vec<(u16, u16)> = p.destination_points.iter().map(|pt| (pt.x, pt.y)).collect();
                if self.lossless {
                    self.shared
                        .lock()
                        .unwrap()
                        .compositor
                        .apply_copy(p.source_surface_id, p.destination_surface_id, r, &points);
                } else {
                    self.push(Op::Copy {
                        from: p.source_surface_id,
                        to: p.destination_surface_id,
                        rect: r,
                        points,
                    });
                }
            }
            GfxPdu::SurfaceToCache(p) => {
                let r = rect(&p.source_rectangle);
                if self.lossless {
                    self.shared.lock().unwrap().compositor.apply_to_cache(p.surface_id, p.cache_slot, r);
                } else {
                    self.push(Op::ToCache { surface: p.surface_id, slot: p.cache_slot, rect: r });
                }
            }
            GfxPdu::CacheToSurface(p) => {
                let points: Vec<(u16, u16)> = p.destination_points.iter().map(|pt| (pt.x, pt.y)).collect();
                if self.lossless {
                    self.shared.lock().unwrap().compositor.apply_from_cache(p.cache_slot, p.surface_id, &points);
                } else {
                    self.push(Op::FromCache { slot: p.cache_slot, surface: p.surface_id, points });
                }
            }
            GfxPdu::EvictCacheEntry(p) => {
                if self.lossless {
                    self.shared.lock().unwrap().compositor.evict_cache(p.cache_slot);
                } else {
                    self.push(Op::Evict { slot: p.cache_slot });
                }
            }
            other => tracing::debug!("graphics pipeline: ignored {}", pdu_name(&other)),
        }
        Ok(())
    }
}

fn pdu_name(pdu: &GfxPdu) -> &'static str {
    match pdu {
        GfxPdu::WireToSurface2(_) => "WireToSurface2",
        GfxPdu::CacheImportReply(_) => "CacheImportReply",
        GfxPdu::MapSurfaceToWindow(_) => "MapSurfaceToWindow",
        GfxPdu::MapSurfaceToScaledWindow(_) => "MapSurfaceToScaledWindow",
        GfxPdu::DeleteEncodingContext(_) => "DeleteEncodingContext",
        _ => "other",
    }
}

impl DvcProcessor for Channel {
    fn channel_name(&self) -> &str {
        ironrdp_egfx::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.shared.lock().unwrap().channel_id = Some(channel_id);
        let caps: Vec<CapabilitySet> = if self.lossless {
            // Lossless mode: disable H.264 so Windows 11 with ImageQuality=1
            // delivers exact Planar frames with real StartFrame/EndFrame borders.
            vec![
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::SMALL_CACHE
                        | CapabilitiesV107Flags::AVC_DISABLED
                        | CapabilitiesV107Flags::SCALEDMAP_DISABLE,
                },
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_DISABLED,
                },
                CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
            ]
        } else {
            // H.264 in thin-client mode, disabling server-side downscaling so
            // HiDPI/4K outputs always render at 1:1 native pixel resolution.
            vec![
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::SMALL_CACHE
                        | CapabilitiesV107Flags::AVC_THIN_CLIENT
                        | CapabilitiesV107Flags::SCALEDMAP_DISABLE,
                },
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_THIN_CLIENT,
                },
            ]
        };
        Ok(vec![Box::new(GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&caps)))])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.buffer.clear();
        self.decompressor.decompress(payload, &mut self.buffer).map_err(|e| decode_err!(e))?;
        self.shared.lock().unwrap().stats.raw_in_bytes += payload.len();
        let buffer = std::mem::take(&mut self.buffer);
        let mut pdus = Vec::new();
        {
            let mut cursor = ReadCursor::new(&buffer);
            while !cursor.is_empty() {
                pdus.push(decode_cursor::<GfxPdu>(&mut cursor).map_err(|e| decode_err!(e))?);
            }
        }
        self.buffer = buffer;
        for pdu in pdus {
            self.handle(pdu)?;
        }
        // Frame acknowledgements are sent by the session loop for backpressure.
        Ok(Vec::new())
    }
}

impl DvcClientProcessor for Channel {}

#[cfg(test)]
mod tests {
    use super::*;

    fn px_at(rgba: &[u8], w: u16, x: u16, y: u16) -> [u8; 4] {
        let o = (usize::from(y) * usize::from(w) + usize::from(x)) * 4;
        [rgba[o], rgba[o + 1], rgba[o + 2], rgba[o + 3]]
    }

    #[test]
    fn lossless_compositor_fill_copy_cache_and_reset_keep_exact_pixels() {
        let mut c = LosslessCompositor::default();
        c.reset(64, 64);
        c.create_surface(1, 64, 64);
        c.map_surface(1, 0, 0, None);

        // Background fill + 8x8 patterned block via RGB24.
        c.apply_fill(1, [10, 20, 30], &[(0, 0, 64, 64)]);
        let mut block = Vec::with_capacity(8 * 8 * 3);
        for y in 0..8u8 {
            for x in 0..8u8 {
                block.extend_from_slice(&[100 + x * 10, 50 + y * 10, 200]);
            }
        }
        c.apply_rgb24(1, (8, 8, 8, 8), &block);
        c.apply_to_cache(1, 7, (8, 8, 8, 8));

        // Overlapping self-copy (+4, +4) and non-overlapping copy (+24, 0).
        c.apply_copy(1, 1, (8, 8, 8, 8), &[(12, 12), (32, 8)]);
        let f1 = c.end_frame(1);
        assert_eq!(f1.resized, Some((64, 64)));
        assert_eq!(f1.copy_hint, Some((4, 4)));
        assert!(!f1.dirty.is_empty());

        let (fb, stride, w, h) = c.frame_slice().unwrap();
        assert_eq!((stride, w, h), (256, 64, 64));
        // Original top-left of overlapped block kept, shifted copy intact.
        assert_eq!(px_at(fb, 64, 8, 8), [100, 50, 200, 255]);
        assert_eq!(px_at(fb, 64, 12, 12), [100, 50, 200, 255]);
        assert_eq!(px_at(fb, 64, 19, 19), [170, 120, 200, 255]);
        assert_eq!(px_at(fb, 64, 32, 8), [100, 50, 200, 255]);

        // ResetGraphics destroys surfaces but MUST preserve the bitmap cache (slot 7).
        c.reset(80, 48);
        c.create_surface(2, 80, 48);
        c.map_surface(2, 0, 0, None);
        c.apply_from_cache(7, 2, &[(40, 16)]);
        let f2 = c.end_frame(2);
        assert_eq!(f2.resized, Some((80, 48)));
        let (fb2, _, w2, h2) = c.frame_slice().unwrap();
        assert_eq!((w2, h2), (80, 48));
        assert_eq!(px_at(fb2, 80, 40, 16), [100, 50, 200, 255]);
        assert_eq!(px_at(fb2, 80, 47, 23), [170, 120, 200, 255]);
    }

    #[test]
    fn lossless_compositor_handles_multiple_mapped_surfaces() {
        let mut c = LosslessCompositor::default();
        c.reset(64, 32);
        c.create_surface(1, 32, 32);
        c.create_surface(2, 32, 32);
        c.map_surface(1, 0, 0, None);
        c.map_surface(2, 32, 0, None);
        c.apply_fill(1, [255, 0, 0], &[(0, 0, 32, 32)]);
        c.apply_fill(2, [0, 0, 255], &[(0, 0, 32, 32)]);
        let _ = c.end_frame(1);

        let (fb, _, w, h) = c.frame_slice().unwrap();
        assert_eq!((w, h), (64, 32));
        assert_eq!(px_at(fb, 64, 5, 5), [255, 0, 0, 255]);
        assert_eq!(px_at(fb, 64, 40, 5), [0, 0, 255, 255]);
    }
}
