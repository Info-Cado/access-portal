//! Turns framebuffer changes into small, cheap-to-send updates.
//!
//! The screen is divided into a grid of tiles. The session marks tiles the host
//! touched; when it is time to send, each marked tile is compared with a copy of
//! what the browser already has, and only the part that really differs is
//! encoded:
//!
//! * few colours (text, UI)  -> palette PNG, lossless and tiny
//! * many colours, large     -> JPEG now, then a lossless PNG once things go quiet
//! * many colours, small     -> RGB PNG
//!
//! On the local network tiles are packed the fastest way (PNG with the quickest
//! compression, several tiles at once on separate cores). Photo-like areas,
//! where a lossless picture is several times bigger than a JPEG, go as JPEG
//! first and are made lossless once the screen is still, unless the link has
//! been measured fast enough to carry them lossless straight away.
//!
//! Batches are capped in size and the caller limits how many are in flight, so
//! on a slow link pending changes pile up as *flags* rather than as queued
//! bytes, and the newest pixels are what gets sent next.
//!
//! Wire format of one batch (little endian):
//!   [2][seq:u32][count:u16][flags:u8] then per tile [x:u16][y:u16][fmt:u8][len:u32][bytes]
//!   flags bit 0 = present (this batch completes the current frame; show whole offscreen surface)
//!   fmt 0 = PNG
//!   fmt 1 = JPEG
//!   fmt 2 = solid RGB fill: [w:u16][h:u16][r:u8][g:u8][b:u8]
//!   fmt 3 = PNG stored into browser cache slot: [slot:u16][PNG bytes]
//!   fmt 4 = draw from browser cache slot: [slot:u16]
//!   fmt 5 = exact verified surface copy: [src_x:u16][src_y:u16][w:u16][h:u16]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use ironrdp_pdu::geometry::InclusiveRectangle;
#[cfg(test)]
#[allow(unused_imports)]
use sha2::{Digest as _, Sha256};

const TILE: usize = 256;
const FMT_PNG: u8 = 0;
const FMT_JPEG: u8 = 1;
const FMT_SOLID: u8 = 2;
const FMT_PNG_STORE: u8 = 3;
const FMT_CACHE_HIT: u8 = 4;
const FMT_COPY: u8 = 5;
/// Batch flag: this batch completes all pending dirty tiles for the current frame,
/// so the browser presents the offscreen backing canvas whole (zero tearing).
pub const BATCH_FLAG_PRESENT: u8 = 1;
/// Batch flag: this batch begins a full cache-cleared lossless repaint after a
/// browser decode or cache failure; the browser resets its damage state on receipt.
pub const BATCH_FLAG_REPAIR: u8 = 2;
/// Number of decoded lossless tile slots cached in the browser (exact SHA-256 keyed).
const TILE_CACHE_SLOTS: usize = 192;
/// Only cache lossless PNG tiles at least this big; tiny diffs aren't worth a slot.
const TILE_CACHE_MIN_BYTES: usize = 256;
/// Skip hashing for tiny sub-tiles that are too small to cache.
const TILE_CACHE_MIN_PIXELS: usize = 16 * 16;
/// Many-colour regions smaller than this are not worth a lossy pass.
const MIN_LOSSY_PIXELS: usize = 64 * 64;
const JPEG_QUALITY: u8 = 90;
/// Smaller temporary JPEG for moving photos on slow links (< 2 Mbit/s);
/// always refined to 100% lossless PNG 150 ms after motion stops.
const SLOW_JPEG_QUALITY: u8 = 72;
/// Tiles packed on at most this many cores at once.
const MAX_THREADS: usize = 8;

/// 128-bit keyed content hash for the browser tile cache (per-session random
/// keys with non-linear 128-bit multiply-fold lanes so content cannot forge a
/// collision; accidental collision risk across 192 slots is < 1e-34).
type TileKey = [u64; 2];

/// Per-stage CPU and wait time (microseconds) accumulated by `Tiles` for diagnostics.
#[derive(Clone, Copy, Debug, Default)]
pub struct TileProfile {
    pub copy_us: u64,
    pub diff_us: u64,
    pub pal_us: u64,
    pub hash_us: u64,
    pub enc_us: u64,
    pub pool_q_us: u64,
    pub pool_wait_us: u64,
    pub pack_wall_us: u64,
    pub batches: u64,
}

/// Content-addressed lossless tile cache mirrored on the browser.
/// Keyed by `(width, height, per-session keyed 128-bit hash of exact pixels or
/// canonical palette+indices)`.
struct TileCache {
    keys: [u64; 2],
    slots: Vec<Option<TileKey>>,
    by_hash: HashMap<TileKey, u16>,
    snapshot: Arc<HashMap<TileKey, u16>>,
    snapshot_dirty: bool,
    next_slot: usize,
}

#[inline]
fn wymix(a: u64, b: u64) -> u64 {
    let r = u128::from(a).wrapping_mul(u128::from(b));
    (r as u64) ^ ((r >> 64) as u64)
}

#[inline]
fn hash_bytes_128(keys: [u64; 2], seed0: u64, seed1: u64, parts: &[&[u8]]) -> TileKey {
    const P0: u64 = 0x9e37_79b1_85eb_ca87;
    const P1: u64 = 0xc2b2_ae3d_27d4_eb4f;
    let m0 = P0 ^ keys[1];
    let m1 = P1 ^ keys[0];
    let mut h0 = wymix(seed0 ^ keys[0], P0);
    let mut h1 = wymix(seed1 ^ keys[1], P1);
    let mut total_len = 0u64;
    for &data in parts {
        total_len = total_len.wrapping_add(data.len() as u64);
        let mut chunks = data.chunks_exact(8);
        for c in &mut chunks {
            let v = u64::from_le_bytes(c.try_into().unwrap());
            h0 = wymix(h0 ^ v, m0);
            h1 = wymix(h1 ^ v.wrapping_add(h0), m1);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                tail |= u64::from(b) << (i * 8);
            }
            h0 = wymix(h0 ^ tail, m0);
            h1 = wymix(h1 ^ tail.wrapping_add(h0), m1);
        }
        h0 = wymix(h0 ^ (data.len() as u64), P1);
        h1 = wymix(h1 ^ (data.len() as u64).wrapping_add(h0), P0);
    }
    [
        wymix(h0 ^ total_len, m1),
        wymix(h1 ^ total_len.rotate_left(32) ^ h0, m0),
    ]
}

impl TileCache {
    fn new(capacity: usize) -> Self {
        Self {
            keys: rand::random(),
            slots: vec![None; capacity],
            by_hash: HashMap::with_capacity(capacity),
            snapshot: Arc::new(HashMap::new()),
            snapshot_dirty: false,
            next_slot: 0,
        }
    }

    fn key_rgb(keys: [u64; 2], w: usize, h: usize, rgb: &[u8]) -> TileKey {
        let s0 = ((w as u64) << 16) | (h as u64);
        let s1 = 0x1111_2222_3333_4444u64 ^ s0.rotate_left(19);
        hash_bytes_128(keys, s0, s1, &[rgb])
    }

    /// Canonical key for palette-indexed tiles: since `extract_palette` assigns
    /// palette slots in deterministic first-seen scan order, `(w, h, palette, indices)`
    /// uniquely determines the exact RGB pixel array while hashing ~3x fewer bytes.
    fn key_indexed(keys: [u64; 2], w: usize, h: usize, palette: &[u8], indices: &[u8]) -> TileKey {
        let s0 = (1u64 << 48) | ((w as u64) << 16) | (h as u64);
        let s1 = 0x5555_6666_7777_8888u64 ^ s0.rotate_left(21);
        hash_bytes_128(keys, s0, s1, &[palette, indices])
    }

    fn snapshot(&mut self) -> Arc<HashMap<TileKey, u16>> {
        if self.snapshot_dirty {
            self.snapshot = Arc::new(self.by_hash.clone());
            self.snapshot_dirty = false;
        }
        Arc::clone(&self.snapshot)
    }

    fn get(&self, key: &TileKey) -> Option<u16> {
        self.by_hash.get(key).copied()
    }

    fn insert(&mut self, key: TileKey) -> u16 {
        if let Some(&slot) = self.by_hash.get(&key) {
            return slot;
        }
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.slots.len();
        if let Some(old) = self.slots[slot].replace(key) {
            self.by_hash.remove(&old);
        }
        self.by_hash.insert(key, slot as u16);
        self.snapshot_dirty = true;
        slot as u16
    }

    fn clear(&mut self) {
        self.slots.fill(None);
        self.by_hash.clear();
        self.snapshot = Arc::new(HashMap::new());
        self.snapshot_dirty = false;
        self.next_slot = 0;
    }
}

struct PackBatch {
    jobs: Vec<Job>,
    allow_lossy: bool,
    slow_jpeg: bool,
    comp: png::DeflateCompression,
    keys: [u64; 2],
    cache: Arc<HashMap<TileKey, u16>>,
    next: AtomicUsize,
    remaining: AtomicUsize,
    enqueued_at: Instant,
    worker_q_us: std::sync::atomic::AtomicU64,
    results: Mutex<Vec<Option<PackResult>>>,
    done_lock: Mutex<()>,
    done: Condvar,
}

struct GlobalPoolInner {
    queue: Mutex<VecDeque<Arc<PackBatch>>>,
    wake: Condvar,
}

/// Shared global worker pool capped at `MAX_THREADS - 1` threads across all
/// concurrent sessions, preventing multi-user thread oversubscription while
/// letting concurrent sessions steal work without serializing on one another.
struct GlobalPackPool {
    inner: Arc<GlobalPoolInner>,
}

static PACK_POOL: OnceLock<GlobalPackPool> = OnceLock::new();

fn global_pack_pool(cores: usize) -> &'static GlobalPackPool {
    PACK_POOL.get_or_init(|| {
        let worker_count = cores.saturating_sub(1).max(1);
        let inner = Arc::new(GlobalPoolInner {
            queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
        });
        for _ in 0..worker_count {
            let s = Arc::clone(&inner);
            std::thread::spawn(move || loop {
                let batch = {
                    let mut q = s.queue.lock().unwrap();
                    loop {
                        if let Some(front) = q.front() {
                            if front.next.load(Ordering::Relaxed) >= front.jobs.len() {
                                q.pop_front();
                                continue;
                            }
                            break Arc::clone(front);
                        }
                        q = s.wake.wait(q).unwrap();
                    }
                };
                run_pack_worker(&batch, true);
            });
        }
        GlobalPackPool { inner }
    })
}

impl GlobalPackPool {
    fn run(
        &self,
        jobs: Vec<Job>,
        allow_lossy: bool,
        slow_jpeg: bool,
        comp: png::DeflateCompression,
        keys: [u64; 2],
        cache: Arc<HashMap<TileKey, u16>>,
    ) -> (Vec<JobMeta>, Vec<Option<PackResult>>, u64, u64) {
        let n = jobs.len();
        let metas: Vec<JobMeta> = jobs
            .iter()
            .map(|j| JobMeta {
                idx: j.idx,
                x: j.x,
                y: j.y,
                w: j.w,
                h: j.h,
                lossless_only: j.lossless_only,
                full_tile: j.full_tile,
            })
            .collect();
        let enqueued_at = Instant::now();
        let batch = Arc::new(PackBatch {
            jobs,
            allow_lossy,
            slow_jpeg,
            comp,
            keys,
            cache,
            next: AtomicUsize::new(0),
            remaining: AtomicUsize::new(n),
            enqueued_at,
            worker_q_us: std::sync::atomic::AtomicU64::new(u64::MAX),
            results: Mutex::new((0..n).map(|_| None).collect()),
            done_lock: Mutex::new(()),
            done: Condvar::new(),
        });
        let q_lock_t0 = Instant::now();
        {
            let mut q = self.inner.queue.lock().unwrap();
            q.push_back(Arc::clone(&batch));
            self.inner.wake.notify_all();
        }
        let q_lock_us = q_lock_t0.elapsed().as_micros() as u64;
        // Calling thread participates in work-stealing too.
        run_pack_worker(&batch, false);
        let wait_t0 = Instant::now();
        {
            let mut guard = batch.done_lock.lock().unwrap();
            while batch.remaining.load(Ordering::Acquire) > 0 {
                guard = batch.done.wait(guard).unwrap();
            }
        }
        let pool_wait_us = q_lock_us + wait_t0.elapsed().as_micros() as u64;
        let worker_q_us = match batch.worker_q_us.load(Ordering::Relaxed) {
            u64::MAX => 0,
            v => v,
        };
        let results = std::mem::take(&mut *batch.results.lock().unwrap());
        (metas, results, worker_q_us, pool_wait_us)
    }
}

fn run_pack_worker(batch: &PackBatch, is_pool_worker: bool) {
    if is_pool_worker && batch.worker_q_us.load(Ordering::Relaxed) == u64::MAX {
        let elapsed = batch.enqueued_at.elapsed().as_micros() as u64;
        let _ = batch.worker_q_us.compare_exchange(
            u64::MAX,
            elapsed,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
    loop {
        let i = batch.next.fetch_add(1, Ordering::Relaxed);
        if i >= batch.jobs.len() {
            break;
        }
        let res = pack_tile(
            &batch.jobs[i],
            batch.allow_lossy,
            batch.slow_jpeg,
            batch.comp,
            batch.keys,
            &batch.cache,
        );
        {
            let mut out = batch.results.lock().unwrap();
            out[i] = res;
        }
        if batch.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _guard = batch.done_lock.lock().unwrap();
            batch.done.notify_one();
        }
    }
}

struct JobMeta {
    idx: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    lossless_only: bool,
    full_tile: bool,
}

pub struct Tiles {
    width: usize,
    height: usize,
    cols: usize,
    /// What the browser currently shows, in the framebuffer's own layout.
    shadow: Vec<u8>,
    /// Tiles the host has drawn into since they were last examined.
    dirty: Vec<bool>,
    /// Tiles last sent with lossy compression, awaiting a lossless pass.
    lossy: Vec<bool>,
    /// Tiles that must be resent as a whole, losslessly — used when a video block
    /// goes quiet and its area needs a crisp repaint (the shadow there is stale).
    force: Vec<bool>,
    /// Snapshot of tiles dirty at the start of the current multi-batch sweep.
    /// When a frame spills past one batch budget, `frame` is frozen into `frozen`
    /// and newer host updates queue into `pending_dirty`/`pending_force` until
    /// every tile in `sweep_mask` has been sent and presented whole (zero tearing,
    /// zero starvation).
    sweep_mask: Vec<bool>,
    sweep_active: bool,
    frozen: Vec<u8>,
    frozen_active: bool,
    pending_dirty: Vec<bool>,
    pending_force: Vec<bool>,
    /// True when at least one tile has been sent offscreen since the last present.
    unpresented: bool,
    /// Set by `reset_cache_and_repaint`; cleared on the first emitted repair batch.
    repair_pending: bool,
    /// Where the next batch starts, so every tile gets its turn.
    cursor: usize,
    /// Local network: tiles are packed the fastest way (see the module notes).
    lan: bool,
    /// Local network: the link is fast enough for lossless photos too.
    lossless_link: bool,
    /// Slow internet link (< ~2 Mbit/s): spend more PNG CPU for fewer bytes.
    slow_link: bool,
    /// Exact content-addressed cache of recently sent lossless PNG tiles.
    cache: TileCache,
    /// True once at least one frame has been sent (shadow matches the browser).
    initialized: bool,
    /// Last successful 2D drag offset `(dx, dy)` so consecutive drag frames
    /// match in O(1) instead of rescanning the full 2D search grid.
    last_drag_delta: Option<(i32, i32)>,
    /// Accumulated per-stage CPU timings for diagnostics.
    profile: TileProfile,
}

/// One changed area of a tile, waiting to be packed.
struct Job {
    idx: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    bpp: usize,
    pixels: Vec<u8>,
    lossless_only: bool,
    full_tile: bool,
}

/// Result of packing one tile on a worker thread, plus per-stage timings.
struct PackResult {
    packed: Packed,
    pal_us: u64,
    hash_us: u64,
    enc_us: u64,
}

enum Packed {
    Solid([u8; 3]),
    CacheHit(u16),
    Encoded { fmt: u8, data: Vec<u8>, hash: Option<TileKey> },
}

impl Tiles {
    pub fn new(width: u16, height: u16, framebuffer_len: usize, lan: bool) -> Self {
        let (width, height) = (usize::from(width), usize::from(height));
        let cols = width.div_ceil(TILE).max(1);
        let rows = height.div_ceil(TILE).max(1);
        Self {
            width,
            height,
            cols,
            shadow: vec![0; framebuffer_len],
            dirty: vec![false; cols * rows],
            lossy: vec![false; cols * rows],
            force: vec![false; cols * rows],
            sweep_mask: vec![false; cols * rows],
            sweep_active: false,
            frozen: Vec::new(),
            frozen_active: false,
            pending_dirty: vec![false; cols * rows],
            pending_force: vec![false; cols * rows],
            unpresented: false,
            repair_pending: false,
            cursor: 0,
            lan,
            lossless_link: false,
            slow_link: false,
            cache: TileCache::new(TILE_CACHE_SLOTS),
            initialized: false,
            last_drag_delta: None,
            profile: TileProfile::default(),
        }
    }

    /// Seed the 2D drag/scroll detector with a `(dx, dy)` hint from Windows'
    /// EGFX `SurfaceToSurface` copy commands so exact `FMT_COPY` matches in O(1).
    pub fn set_drag_hint(&mut self, hint: Option<(i32, i32)>) {
        if let Some(delta) = hint {
            self.last_drag_delta = Some(delta);
        }
    }

    /// Take and reset accumulated per-stage CPU timings.
    pub fn take_profile(&mut self) -> TileProfile {
        std::mem::take(&mut self.profile)
    }

    /// Local network: whether the link is fast enough to send photo-like areas
    /// losslessly at once (otherwise they go as JPEG first).
    pub fn set_lossless_link(&mut self, on: bool) {
        self.lossless_link = on;
    }

    /// Internet: whether the link is slow enough (< ~2 Mbit/s) to use higher
    /// PNG compression (`High` + `NoFilter`) to save extra bytes.
    pub fn set_slow_link(&mut self, on: bool) {
        self.slow_link = on;
    }

    /// Some tiles were sent as JPEG and wait for their lossless version.
    pub fn has_lossy(&self) -> bool {
        self.lossy.iter().any(|l| *l)
    }

    /// Force a crisp, whole-tile repaint of everything in `rect`. Used when a
    /// video block stops: the browser has video pixels there, not what the tile
    /// shadow believes, so the area must be redrawn in full.
    pub fn invalidate(&mut self, rect: &InclusiveRectangle) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let x0 = usize::from(rect.left).min(self.width - 1) / TILE;
        let x1 = usize::from(rect.right).min(self.width - 1) / TILE;
        let y0 = usize::from(rect.top).min(self.height - 1) / TILE;
        let y1 = usize::from(rect.bottom).min(self.height - 1) / TILE;
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                let idx = ty * self.cols + tx;
                if self.frozen_active {
                    self.pending_dirty[idx] = true;
                    self.pending_force[idx] = true;
                } else {
                    self.dirty[idx] = true;
                    self.force[idx] = true;
                }
            }
        }
    }

    /// Note that the host drew somewhere inside `rect`.
    pub fn mark(&mut self, rect: &InclusiveRectangle) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let x0 = usize::from(rect.left).min(self.width - 1) / TILE;
        let x1 = usize::from(rect.right).min(self.width - 1) / TILE;
        let y0 = usize::from(rect.top).min(self.height - 1) / TILE;
        let y1 = usize::from(rect.bottom).min(self.height - 1) / TILE;
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                let idx = ty * self.cols + tx;
                if self.frozen_active {
                    self.pending_dirty[idx] = true;
                } else {
                    self.dirty[idx] = true;
                }
            }
        }
    }

    pub fn has_dirty(&self) -> bool {
        self.sweep_active
            || self.dirty.iter().any(|d| *d)
            || self.pending_dirty.iter().any(|d| *d)
    }

    /// True while a multi-batch frozen frame is mid-sweep and needs more batches
    /// to present whole.
    pub fn is_frozen(&self) -> bool {
        self.frozen_active
    }

    /// True when earlier batches sent offscreen pixels without `BATCH_FLAG_PRESENT`
    /// and no dirty tiles remain, so an empty present batch must be emitted.
    pub fn needs_present(&self) -> bool {
        self.unpresented && !self.has_dirty()
    }

    /// Clear the mirrored tile cache and force a crisp lossless repaint of the
    /// whole screen. Called when the browser reports a decode or cache failure
    /// so wrong pixels can never linger or spread through cache hits or copies.
    pub fn reset_cache_and_repaint(&mut self) {
        self.cache.clear();
        self.initialized = false;
        self.dirty.fill(true);
        self.force.fill(true);
        self.lossy.fill(false);
        self.sweep_mask.fill(false);
        self.sweep_active = false;
        self.frozen_active = false;
        self.pending_dirty.fill(false);
        self.pending_force.fill(false);
        self.unpresented = false;
        self.repair_pending = true;
        self.cursor = 0;
    }

    fn finish_frozen_sweep(&mut self) {
        self.sweep_active = false;
        self.sweep_mask.fill(false);
        if self.frozen_active {
            self.frozen_active = false;
            for i in 0..self.dirty.len() {
                if self.pending_dirty[i] {
                    self.dirty[i] = true;
                    self.pending_dirty[i] = false;
                }
                if self.pending_force[i] {
                    self.force[i] = true;
                    self.pending_force[i] = false;
                }
            }
        }
    }

    #[cfg(test)]
    pub fn has_work(&self) -> bool {
        self.has_dirty() || self.has_lossy() || self.unpresented
    }

    /// Encode pending changes into one batch of at most roughly `budget` bytes.
    ///
    /// With `refine`, tiles previously sent lossy are re-sent losslessly too.
    /// Returns `None` when nothing needed sending.
    pub fn next_batch(
        &mut self,
        frame: &[u8],
        stride: usize,
        bpp: usize,
        seq: u32,
        budget: usize,
        refine: bool,
        skip: &[InclusiveRectangle],
    ) -> Option<Vec<u8>> {
        if frame.len() != self.shadow.len() || bpp < 3 {
            return None;
        }
        let t_batch = Instant::now();
        let mut out = Vec::with_capacity(4096);
        out.push(2);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.push(0); // flags (filled in once we know whether dirty tiles remain)
        let mut count: u16 = 0;

        // Snapshot the current dirty set when starting a fresh sweep. If this
        // frame needs more than one batch, we freeze `frame` into `self.frozen`
        // at the end of batch 1 so every remaining batch comes from the exact
        // same frame snapshot (zero tearing) and finishes in finite batches
        // even under continuous host changes (zero starvation).
        if !refine && !self.sweep_active {
            if !self.dirty.iter().any(|d| *d) && self.pending_dirty.iter().any(|d| *d) {
                for i in 0..self.dirty.len() {
                    if self.pending_dirty[i] {
                        self.dirty[i] = true;
                        self.pending_dirty[i] = false;
                    }
                    if self.pending_force[i] {
                        self.force[i] = true;
                        self.pending_force[i] = false;
                    }
                }
            }
            if self.dirty.iter().any(|d| *d) {
                self.sweep_mask.copy_from_slice(&self.dirty);
                self.sweep_active = true;
                self.cursor = 0;
            }
        }

        // Exact scroll / window-drag copy detection at the start of a fresh sweep
        // (never mid-sweep on a frozen frame).
        if !refine && !self.frozen_active && self.initialized && self.cursor == 0 {
            let t_cp = Instant::now();
            if let Some(cp) = self.detect_copy(frame, stride, bpp, skip) {
                let ddx = cp.dst_x as i32 - cp.src_x as i32;
                let ddy = cp.dst_y as i32 - cp.src_y as i32;
                self.last_drag_delta = if ddx != 0 || ddy != 0 { Some((ddx, ddy)) } else { None };
                self.apply_copy(cp, stride, bpp);
                put_copy(&mut out, cp);
                count += 1;
            } else {
                self.last_drag_delta = None;
            }
            self.profile.copy_us += t_cp.elapsed().as_micros() as u64;
        }

        // Collect changed tiles in parallel waves up to `budget` actual bytes so
        // cache hits (2 bytes each) never split a small UI update across batches
        // while keeping hashing and PNG/JPEG packing off the session thread.
        let allow_lossy = !self.lossless_link;
        // Local/gigabit links use `fdeflate` (~15x less CPU); normal internet uses
        // zlib `Level(2)` + `NoFilter` on indexed palettes (~3.8x less CPU than
        // Balanced L6 for ~21% more bytes); slow links (< 2 Mbit/s) keep `Level(6)`
        // for the smallest possible wire size.
        let comp = if self.lan || self.lossless_link {
            png::DeflateCompression::FdeflateUltraFast
        } else if self.slow_link {
            png::DeflateCompression::Level(6)
        } else {
            png::DeflateCompression::Level(2)
        };

        let total = self.dirty.len();
        let mut visited = 0usize;
        while visited < total && usize::from(count) < usize::from(u16::MAX) {
            let any_sweep = self.sweep_active && self.sweep_mask.iter().any(|m| *m);
            if (count > 0 && out.len() >= budget) || (!any_sweep && !refine) {
                break;
            }
            let mut jobs: Vec<Job> = Vec::new();
            let mut guess = 0usize;
            while visited < total {
                let idx = self.cursor;
                let in_sweep = if self.sweep_active { self.sweep_mask[idx] } else { self.dirty[idx] };
                if !in_sweep && !(refine && self.lossy[idx]) {
                    self.cursor = (self.cursor + 1) % total;
                    visited += 1;
                    continue;
                }
                if (count > 0 || !jobs.is_empty()) && out.len() + guess >= budget {
                    break;
                }
                if usize::from(count) + jobs.len() >= usize::from(u16::MAX) {
                    break;
                }
                self.cursor = (self.cursor + 1) % total;
                visited += 1;

                let x0 = (idx % self.cols) * TILE;
                let y0 = (idx / self.cols) * TILE;
                let x1 = (x0 + TILE).min(self.width);
                let y1 = (y0 + TILE).min(self.height);

                // A tile inside a video block is covered by the video stream; drop its
                // update (video blocks are tile-aligned, so a tile is wholly in or out).
                if skip.iter().any(|r| {
                    x0 >= usize::from(r.left)
                        && x0 <= usize::from(r.right)
                        && y0 >= usize::from(r.top)
                        && y0 <= usize::from(r.bottom)
                }) {
                    self.dirty[idx] = false;
                    self.lossy[idx] = false;
                    self.force[idx] = false;
                    self.sweep_mask[idx] = false;
                    continue;
                }

                let t_diff = Instant::now();
                let src_frame: &[u8] = if self.frozen_active { &self.frozen } else { frame };
                let (bx0, by0, bx1, by1, lossless_only) = if in_sweep && !self.force[idx] {
                    self.dirty[idx] = false;
                    self.sweep_mask[idx] = false;
                    match changed_box_and_update_shadow(&mut self.shadow, src_frame, stride, bpp, x0, y0, x1, y1) {
                        Some((a, b, c, d)) => (a, b, c, d, false),
                        None => {
                            self.profile.diff_us += t_diff.elapsed().as_micros() as u64;
                            continue;
                        }
                    }
                } else {
                    // A forced repaint, or a lossy tile being refined: update
                    // shadow and send the whole tile losslessly.
                    self.dirty[idx] = false;
                    self.force[idx] = false;
                    self.sweep_mask[idx] = false;
                    let row_b = (x1 - x0) * bpp;
                    for y in y0..y1 {
                        let off = y * stride + x0 * bpp;
                        self.shadow[off..off + row_b].copy_from_slice(&src_frame[off..off + row_b]);
                    }
                    (x0, y0, x1, y1, true)
                };

                let (w, h) = (bx1 - bx0, by1 - by0);
                // Copy raw sub-box rows with fast memcpy (no per-pixel RGBA->RGB24
                // loop on the session thread); workers extract solid/palette directly.
                let row_b = w * bpp;
                let mut pixels = Vec::with_capacity(h * row_b);
                for y in by0..by1 {
                    let off = y * stride + bx0 * bpp;
                    pixels.extend_from_slice(&src_frame[off..off + row_b]);
                }
                self.profile.diff_us += t_diff.elapsed().as_micros() as u64;

                let full_tile = bx0 == x0 && by0 == y0 && bx1 == x1 && by1 == y1;
                // Estimate packed size so one wave respects `budget`; if tiles turn
                // out smaller (e.g. solid or cache hits), the outer loop packs another wave.
                let rgb_est = w * h * 3;
                guess += if self.lan { rgb_est / 2 } else { (rgb_est / 6).max(2048) };
                jobs.push(Job { idx, x: bx0, y: by0, w, h, bpp, pixels, lossless_only, full_tile });
            }

            if jobs.is_empty() {
                break;
            }
            let (jobs, packed) = self.pack_wave(jobs, allow_lossy, comp);
            for item in packed.iter().flatten() {
                self.profile.pal_us += item.pal_us;
                self.profile.hash_us += item.hash_us;
                self.profile.enc_us += item.enc_us;
            }
            // Emit all solid tiles and cache hits BEFORE any cache stores in this wave
            // so an earlier store cannot overwrite a round-robin slot that a later hit
            // in the same wave still references (tiles in one wave never overlap).
            for (job, item) in jobs.iter().zip(packed.iter()) {
                match item {
                    Some(PackResult { packed: Packed::Solid(rgb), .. }) => {
                        self.note_sent(job.idx, FMT_SOLID, job.lossless_only || job.full_tile);
                        put_solid(&mut out, job.x, job.y, job.w, job.h, *rgb);
                        count += 1;
                    }
                    Some(PackResult { packed: Packed::CacheHit(slot), .. }) => {
                        self.note_sent(job.idx, FMT_CACHE_HIT, job.lossless_only || job.full_tile);
                        put_tile(&mut out, job.x, job.y, FMT_CACHE_HIT, &slot.to_le_bytes());
                        count += 1;
                    }
                    _ => {}
                }
            }
            for (job, item) in jobs.iter().zip(packed.into_iter()) {
                if let Some(PackResult { packed: Packed::Encoded { fmt, data, hash }, .. }) = item {
                    self.note_sent(job.idx, fmt, job.lossless_only || job.full_tile);
                    self.emit_encoded(&mut out, job.x, job.y, fmt, &data, hash);
                    count += 1;
                }
            }
        }
        self.profile.batches += 1;
        self.profile.pack_wall_us += t_batch.elapsed().as_micros() as u64;

        let sweep_remaining = self.sweep_active && self.sweep_mask.iter().any(|m| *m);
        let sweep_finished = self.sweep_active && !sweep_remaining;
        let present_due = refine || sweep_finished || !self.sweep_active;

        // If this fresh sweep spilled past one batch budget, freeze the frame now
        // so all remaining batches come from the exact same picture (zero tearing).
        if !refine && sweep_remaining && !self.frozen_active {
            if self.frozen.len() != frame.len() {
                self.frozen.resize(frame.len(), 0);
            }
            self.frozen.copy_from_slice(frame);
            self.frozen_active = true;
        }

        if count == 0 {
            if self.unpresented && present_due {
                self.unpresented = false;
                if sweep_finished || !self.sweep_active {
                    self.finish_frozen_sweep();
                    self.cursor = 0;
                }
                let mut flags = BATCH_FLAG_PRESENT;
                if self.repair_pending {
                    flags |= BATCH_FLAG_REPAIR;
                    self.repair_pending = false;
                }
                out[5..7].copy_from_slice(&0u16.to_le_bytes());
                out[7] = flags;
                return Some(out);
            }
            if sweep_finished || !self.sweep_active {
                self.finish_frozen_sweep();
                self.cursor = 0;
            }
            return None;
        }
        self.initialized = true;
        out[5..7].copy_from_slice(&count.to_le_bytes());
        let mut flags = 0u8;
        if self.repair_pending {
            flags |= BATCH_FLAG_REPAIR;
            self.repair_pending = false;
        }
        if present_due {
            flags |= BATCH_FLAG_PRESENT;
            self.unpresented = false;
            self.finish_frozen_sweep();
            self.cursor = 0;
        } else {
            self.unpresented = true;
        }
        out[7] = flags;
        Some(out)
    }

    /// Detect one exact, byte-for-byte verified vertical scroll or 2D dragged
    /// window moving from `self.shadow` into `frame`. Returns `None` unless the
    /// copy saves a meaningful area (`>= 8192` px) with zero unverified pixels.
    fn detect_copy(
        &self,
        frame: &[u8],
        stride: usize,
        bpp: usize,
        skip: &[InclusiveRectangle],
    ) -> Option<CopyRect> {
        if self.width < 128 || self.height < 128 {
            return None;
        }
        let rows = self.dirty.len() / self.cols;
        let (mut min_tx, mut max_tx, mut min_ty, mut max_ty) = (self.cols, 0, rows, 0);
        let mut dirty_tiles = 0usize;
        for ty in 0..rows {
            for tx in 0..self.cols {
                if self.dirty[ty * self.cols + tx] && !self.force[ty * self.cols + tx] {
                    dirty_tiles += 1;
                    min_tx = min_tx.min(tx);
                    max_tx = max_tx.max(tx);
                    min_ty = min_ty.min(ty);
                    max_ty = max_ty.max(ty);
                }
            }
        }
        if dirty_tiles < 2 {
            return None;
        }
        let dx0 = min_tx * TILE;
        let dy0 = min_ty * TILE;
        let dx1 = ((max_tx + 1) * TILE).min(self.width);
        let dy1 = ((max_ty + 1) * TILE).min(self.height);

        // Phase 0: O(1) fast path when we already know the previous scroll/drag
        // delta (or received an EGFX SurfaceToSurface copy hint). Skips all row
        // hashing and 2D searching on steady drags and scrolls.
        if self.last_drag_delta.is_some() {
            if let Some(cp) = self.detect_2d_drag(frame, stride, bpp, dx0, dy0, dx1, dy1, skip, true) {
                return Some(cp);
            }
        }
        // Phase 1: Fast 64-probe vertical scroll check (stack table, no full
        // HashMap). Exits in ~0.04 ms when nothing scrolled.
        if let Some(cp) = self.detect_vertical_scroll(frame, stride, bpp, dx0, dy0, dx1, dy1, skip) {
            return Some(cp);
        }
        // Phase 2: Cold-start 2D window drag search. Skip on full-screen
        // replacements (> 85% of tiles dirty, e.g. Page Down or tab switch).
        if dirty_tiles * 100 > self.dirty.len() * 85 {
            return None;
        }
        self.detect_2d_drag(frame, stride, bpp, dx0, dy0, dx1, dy1, skip, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn detect_vertical_scroll(
        &self,
        frame: &[u8],
        stride: usize,
        bpp: usize,
        dx0: usize,
        dy0: usize,
        dx1: usize,
        dy1: usize,
        skip: &[InclusiveRectangle],
    ) -> Option<CopyRect> {
        let span_w = dx1.saturating_sub(dx0);
        let span_h = dy1.saturating_sub(dy0);
        if span_w < 128 || span_h < 96 {
            return None;
        }
        let margin = (span_w / 6).min(128);
        let px0 = dx0 + margin;
        let px1 = (dx1 - margin).min(px0 + 256);
        if px1 <= px0 + 64 {
            return None;
        }

        // Probe up to 64 evenly-spaced changed rows of `frame` into a tiny
        // stack-allocated open-addressed table (zero heap allocation).
        let mut keys = [0u64; 128];
        let mut vals = [-1i32; 128]; // >=0 unique frame y, -2 duplicate hash
        let probe_n = span_h.min(64);
        let mut probes_inserted = 0usize;
        for p in 0..probe_n {
            let y = dy0 + (p * span_h) / probe_n;
            let row_off = y * stride + px0 * bpp;
            let f_row = &frame[row_off..y * stride + px1 * bpp];
            let s_row = &self.shadow[row_off..y * stride + px1 * bpp];
            if f_row == s_row {
                continue;
            }
            let Some(mut h) = hash_non_uniform_row_fast(f_row, bpp) else { continue };
            if h == 0 {
                h = 1;
            }
            let mut slot = ((h ^ (h >> 32)) as usize) & 127;
            for _ in 0..128 {
                if keys[slot] == 0 {
                    keys[slot] = h;
                    vals[slot] = y as i32;
                    probes_inserted += 1;
                    break;
                }
                if keys[slot] == h {
                    vals[slot] = -2;
                    break;
                }
                slot = (slot + 1) & 127;
            }
        }
        if probes_inserted < 2 {
            return None;
        }

        let mut votes: HashMap<i32, usize> = HashMap::new();
        for sy in 0..self.height {
            let row = &self.shadow[sy * stride + px0 * bpp..sy * stride + px1 * bpp];
            let Some(mut h) = hash_non_uniform_row_fast(row, bpp) else { continue };
            if h == 0 {
                h = 1;
            }
            let mut slot = ((h ^ (h >> 32)) as usize) & 127;
            for _ in 0..128 {
                let k = keys[slot];
                if k == 0 {
                    break;
                }
                if k == h {
                    let fy = vals[slot];
                    if fy >= 0 && fy as usize != sy {
                        *votes.entry(fy - sy as i32).or_insert(0) += 1;
                    }
                    break;
                }
                slot = (slot + 1) & 127;
            }
        }
        let (&best_dy, &best_votes) = votes.iter().max_by_key(|(_, v)| *v)?;
        if best_votes < 2 {
            return None;
        }

        let y_min = best_dy.max(0) as usize;
        let y_max = (self.height as i32 + best_dy.min(0)) as usize;
        let (mut best_y0, mut best_y1) = (0usize, 0usize);
        let mut cur_start: Option<usize> = None;
        for y in y_min..y_max {
            let sy = (y as i32 - best_dy) as usize;
            let f_row = &frame[y * stride + px0 * bpp..y * stride + px1 * bpp];
            let s_row = &self.shadow[sy * stride + px0 * bpp..sy * stride + px1 * bpp];
            if f_row == s_row {
                if cur_start.is_none() {
                    cur_start = Some(y);
                }
            } else if let Some(st) = cur_start.take() {
                if y - st > best_y1 - best_y0 {
                    best_y0 = st;
                    best_y1 = y;
                }
            }
        }
        if let Some(st) = cur_start {
            if y_max - st > best_y1 - best_y0 {
                best_y0 = st;
                best_y1 = y_max;
            }
        }
        if best_y1.saturating_sub(best_y0) < 64 {
            return None;
        }

        let (rx0, rx1) = self.expand_horizontal(
            frame,
            stride,
            bpp,
            px0,
            px1,
            0,
            self.width,
            best_y0,
            best_y1 - best_y0,
            0,
            best_dy,
        );

        let cp = CopyRect {
            dst_x: rx0,
            dst_y: best_y0,
            src_x: rx0,
            src_y: (best_y0 as i32 - best_dy) as usize,
            w: rx1 - rx0,
            h: best_y1 - best_y0,
        };
        self.validate_copy(frame, stride, bpp, cp, skip)
    }

    #[allow(clippy::too_many_arguments)]
    fn detect_2d_drag(
        &self,
        frame: &[u8],
        stride: usize,
        bpp: usize,
        dx0: usize,
        dy0: usize,
        dx1: usize,
        dy1: usize,
        skip: &[InclusiveRectangle],
        hint_only: bool,
    ) -> Option<CopyRect> {
        const ANCHOR_W: usize = 32;
        let span_w = dx1.saturating_sub(dx0);
        let span_h = dy1.saturating_sub(dy0);
        if span_w < ANCHOR_W + 32 || span_h < 64 {
            return None;
        }
        let anchor_bytes = ANCHOR_W * bpp;
        let mut votes: HashMap<(i32, i32), (usize, usize, usize)> = HashMap::new();
        for s in 0..8 {
            let y = dy0 + (span_h * (2 * s + 1)) / 16;
            if y >= self.height {
                continue;
            }
            let f_base = y * stride;
            // Find the actual changed horizontal span on this row, then sample
            // its interior so a newly uncovered edge strip does not mask the
            // moved window body.
            let mut cx0 = None;
            let mut cx1 = 0usize;
            let mut x = dx0;
            while x + 8 <= dx1 {
                let off = f_base + x * bpp;
                if frame[off..off + 8 * bpp] != self.shadow[off..off + 8 * bpp] {
                    if cx0.is_none() {
                        cx0 = Some(x);
                    }
                    cx1 = x + 8;
                }
                x += 8;
            }
            let Some(cx0) = cx0 else { continue };
            let cw = cx1.saturating_sub(cx0);
            if cw < ANCHOR_W + 16 {
                continue;
            }
            let probes = [
                cx0 + (cw - ANCHOR_W) / 2,
                cx0 + (cw - ANCHOR_W) / 4,
                cx0 + 3 * (cw - ANCHOR_W) / 4,
            ];
            let found_ax = probes.into_iter().find(|&px| {
                let seg = &frame[f_base + px * bpp..f_base + px * bpp + anchor_bytes];
                let old = &self.shadow[f_base + px * bpp..f_base + px * bpp + anchor_bytes];
                seg != old && hash_non_uniform_row(seg, bpp).is_some()
            });
            let Some(ax) = found_ax else { continue };
            let target = &frame[f_base + ax * bpp..f_base + ax * bpp + anchor_bytes];
            let first4_u32 = if bpp >= 4 {
                Some(u32::from_ne_bytes(target[..4].try_into().unwrap()))
            } else {
                None
            };
            let first_px = &target[..3];
            let max_x_start = self.width.saturating_sub(ANCHOR_W);

            // Fast path: check the previous drag offset and its ±4 neighborhood
            // first so steady window dragging matches in O(1) without scanning.
            let mut matched = None;
            if let Some((ldx, ldy)) = self.last_drag_delta {
                'fast: for oy in [0i32, 1, -1, 2, -2, 4, -4] {
                    let dy = ldy + oy;
                    let sy = y as i32 - dy;
                    if sy < 0 || sy as usize >= self.height {
                        continue;
                    }
                    let s_base = (sy as usize) * stride;
                    for ox in [0i32, 1, -1, 2, -2, 3, -3, 4, -4] {
                        let dx = ldx + ox;
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let sx = ax as i32 - dx;
                        if sx < 0 || sx as usize > max_x_start {
                            continue;
                        }
                        let off = s_base + (sx as usize) * bpp;
                        let first_ok = match first4_u32 {
                            Some(w4) => u32::from_ne_bytes(self.shadow[off..off + 4].try_into().unwrap()) == w4,
                            None => &self.shadow[off..off + 3] == first_px,
                        };
                        if first_ok && &self.shadow[off..off + anchor_bytes] == target {
                            matched = Some((dx, dy));
                            break 'fast;
                        }
                    }
                }
            }
            // Search outward from (0, 0) so small drag deltas (±14..±48 px) hit
            // immediately and repeating textures do not match a far-away copy.
            if !hint_only && matched.is_none() {
            'search: for abs_dy in 0..=16i32 {
                let dys: &[i32] = if abs_dy == 0 { &[0] } else { &[abs_dy, -abs_dy] };
                for &dy in dys {
                    let sy = y as i32 - dy;
                    if sy < 0 || sy as usize >= self.height {
                        continue;
                    }
                    let s_base = (sy as usize) * stride;
                    for abs_dx in 0..=96i32 {
                        let dxs: &[i32] = if abs_dx == 0 { &[0] } else { &[abs_dx, -abs_dx] };
                        for &dx in dxs {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let sx = ax as i32 - dx;
                            if sx < 0 || sx as usize > max_x_start {
                                continue;
                            }
                            let off = s_base + (sx as usize) * bpp;
                            let first_ok = match first4_u32 {
                                Some(w4) => u32::from_ne_bytes(self.shadow[off..off + 4].try_into().unwrap()) == w4,
                                None => &self.shadow[off..off + 3] == first_px,
                            };
                            if first_ok && &self.shadow[off..off + anchor_bytes] == target {
                                matched = Some((dx, dy));
                                break 'search;
                            }
                        }
                    }
                }
            }
            }
            if let Some(delta) = matched {
                votes
                    .entry(delta)
                    .and_modify(|e| e.0 += 1)
                    .or_insert((1, ax, y));
            } else if votes.is_empty() && s >= 2 {
                // First 3 scanlines had zero matches: bail out early to save CPU.
                return None;
            }
        }

        let (&(dx, dy), &(cnt, seed_x, seed_y)) = votes.iter().max_by_key(|(_, v)| v.0)?;
        if cnt < 2 && dx == 0 {
            return None;
        }

        // Expand vertically first across the 32-px interior anchor strip so we
        // get the exact dialog height without bleeding into flat background on
        // a single row; then expand horizontally across the full height.
        let min_x = dx.max(0) as usize;
        let max_x = (self.width as i32 + dx.min(0)) as usize;
        let min_y = dy.max(0) as usize;
        let max_y = (self.height as i32 + dy.min(0)) as usize;
        let mut ry0 = seed_y;
        while ry0 > min_y {
            let ny = ry0 - 1;
            if self.rows_match(frame, stride, bpp, seed_x, ny, (seed_x as i32 - dx) as usize, (ny as i32 - dy) as usize, ANCHOR_W, 1) {
                ry0 = ny;
            } else {
                break;
            }
        }
        let mut ry1 = seed_y + 1;
        while ry1 < max_y {
            if self.rows_match(frame, stride, bpp, seed_x, ry1, (seed_x as i32 - dx) as usize, (ry1 as i32 - dy) as usize, ANCHOR_W, 1) {
                ry1 += 1;
            } else {
                break;
            }
        }
        let h = ry1 - ry0;
        if h < 64 {
            return None;
        }
        let src_y0 = (ry0 as i32 - dy) as usize;
        let (rx0, rx1) = self.expand_horizontal(
            frame,
            stride,
            bpp,
            seed_x,
            seed_x + ANCHOR_W,
            min_x,
            max_x,
            ry0,
            h,
            dx,
            dy,
        );

        let cp = CopyRect {
            dst_x: rx0,
            dst_y: ry0,
            src_x: (rx0 as i32 - dx) as usize,
            src_y: src_y0,
            w: rx1 - rx0,
            h,
        };
        self.validate_copy(frame, stride, bpp, cp, skip)
    }

    /// Find the widest horizontal span `[rx0, rx1)` containing `[seed_x0, seed_x1)`
    /// whose pixels match `(x - dx, y - dy)` across every row in `ry0..ry0 + h`,
    /// in one sequential row-major pass (avoids strided cache misses at 4K).
    #[allow(clippy::too_many_arguments)]
    fn expand_horizontal(
        &self,
        frame: &[u8],
        stride: usize,
        bpp: usize,
        seed_x0: usize,
        seed_x1: usize,
        min_x: usize,
        max_x: usize,
        ry0: usize,
        h: usize,
        dx: i32,
        dy: i32,
    ) -> (usize, usize) {
        let mut rx0 = min_x;
        let mut rx1 = max_x;
        for r in 0..h {
            let y = ry0 + r;
            let sy = (y as i32 - dy) as usize;
            let d_row = y * stride;
            let s_row = sy * stride;
            if rx0 < seed_x0 {
                let sx0 = (rx0 as i32 - dx) as usize;
                let len = (seed_x0 - rx0) * bpp;
                if frame[d_row + rx0 * bpp..d_row + rx0 * bpp + len]
                    != self.shadow[s_row + sx0 * bpp..s_row + sx0 * bpp + len]
                {
                    let mut x = seed_x0;
                    while x > rx0 {
                        let nx = x - 1;
                        let nsx = (nx as i32 - dx) as usize;
                        if frame[d_row + nx * bpp..d_row + x * bpp]
                            != self.shadow[s_row + nsx * bpp..s_row + (nsx + 1) * bpp]
                        {
                            break;
                        }
                        x = nx;
                    }
                    rx0 = x;
                }
            }
            if rx1 > seed_x1 {
                let sx1 = (seed_x1 as i32 - dx) as usize;
                let len = (rx1 - seed_x1) * bpp;
                if frame[d_row + seed_x1 * bpp..d_row + seed_x1 * bpp + len]
                    != self.shadow[s_row + sx1 * bpp..s_row + sx1 * bpp + len]
                {
                    let mut x = seed_x1;
                    while x < rx1 {
                        let nsx = (x as i32 - dx) as usize;
                        if frame[d_row + x * bpp..d_row + (x + 1) * bpp]
                            != self.shadow[s_row + nsx * bpp..s_row + (nsx + 1) * bpp]
                        {
                            break;
                        }
                        x += 1;
                    }
                    rx1 = x;
                }
            }
        }
        (rx0, rx1)
    }

    #[allow(clippy::too_many_arguments)]
    fn rows_match(
        &self,
        frame: &[u8],
        stride: usize,
        bpp: usize,
        dst_x: usize,
        dst_y: usize,
        src_x: usize,
        src_y: usize,
        w: usize,
        h: usize,
    ) -> bool {
        let row_bytes = w * bpp;
        for r in 0..h {
            let d_off = (dst_y + r) * stride + dst_x * bpp;
            let s_off = (src_y + r) * stride + src_x * bpp;
            if frame[d_off..d_off + row_bytes] != self.shadow[s_off..s_off + row_bytes] {
                return false;
            }
        }
        true
    }

    fn validate_copy(
        &self,
        frame: &[u8],
        stride: usize,
        bpp: usize,
        cp: CopyRect,
        skip: &[InclusiveRectangle],
    ) -> Option<CopyRect> {
        if cp.w < 64 || cp.h < 64 || cp.w * cp.h < 8_192 || (cp.src_x == cp.dst_x && cp.src_y == cp.dst_y) {
            return None;
        }
        if cp.src_x + cp.w > self.width
            || cp.src_y + cp.h > self.height
            || cp.dst_x + cp.w > self.width
            || cp.dst_y + cp.h > self.height
        {
            return None;
        }
        let overlaps_skip = |x: usize, y: usize, w: usize, h: usize| {
            skip.iter().any(|r| {
                x <= usize::from(r.right)
                    && x + w > usize::from(r.left)
                    && y <= usize::from(r.bottom)
                    && y + h > usize::from(r.top)
            })
        };
        if overlaps_skip(cp.src_x, cp.src_y, cp.w, cp.h) || overlaps_skip(cp.dst_x, cp.dst_y, cp.w, cp.h) {
            return None;
        }
        let stx0 = cp.src_x / TILE;
        let stx1 = (cp.src_x + cp.w - 1) / TILE;
        let sty0 = cp.src_y / TILE;
        let sty1 = (cp.src_y + cp.h - 1) / TILE;
        for ty in sty0..=sty1 {
            for tx in stx0..=stx1 {
                if self.force[ty * self.cols + tx] {
                    return None;
                }
            }
        }
        let row_bytes = cp.w * bpp;
        let mut changed_rows = 0usize;
        let step = (cp.h / 32).max(1);
        let mut sampled = 0usize;
        for r in (0..cp.h).step_by(step) {
            sampled += 1;
            let off = (cp.dst_y + r) * stride + cp.dst_x * bpp;
            if frame[off..off + row_bytes] != self.shadow[off..off + row_bytes] {
                changed_rows += 1;
            }
        }
        if changed_rows * 5 < sampled {
            return None;
        }
        if !self.rows_match(frame, stride, bpp, cp.dst_x, cp.dst_y, cp.src_x, cp.src_y, cp.w, cp.h) {
            return None;
        }
        Some(cp)
    }

    fn apply_copy(&mut self, cp: CopyRect, stride: usize, bpp: usize) {
        let row_bytes = cp.w * bpp;
        let stx0 = cp.src_x / TILE;
        let stx1 = (cp.src_x + cp.w - 1) / TILE;
        let sty0 = cp.src_y / TILE;
        let sty1 = (cp.src_y + cp.h - 1) / TILE;
        let mut src_lossy = false;
        for ty in sty0..=sty1 {
            for tx in stx0..=stx1 {
                if self.lossy[ty * self.cols + tx] {
                    src_lossy = true;
                }
            }
        }
        if cp.dst_y > cp.src_y {
            for r in (0..cp.h).rev() {
                let s = (cp.src_y + r) * stride + cp.src_x * bpp;
                let d = (cp.dst_y + r) * stride + cp.dst_x * bpp;
                self.shadow.copy_within(s..s + row_bytes, d);
            }
        } else {
            for r in 0..cp.h {
                let s = (cp.src_y + r) * stride + cp.src_x * bpp;
                let d = (cp.dst_y + r) * stride + cp.dst_x * bpp;
                self.shadow.copy_within(s..s + row_bytes, d);
            }
        }
        if src_lossy {
            let dtx0 = cp.dst_x / TILE;
            let dtx1 = (cp.dst_x + cp.w - 1) / TILE;
            let dty0 = cp.dst_y / TILE;
            let dty1 = (cp.dst_y + cp.h - 1) / TILE;
            for ty in dty0..=dty1 {
                for tx in dtx0..=dtx1 {
                    self.lossy[ty * self.cols + tx] = true;
                }
            }
        }
    }

    /// Emit an encoded tile, storing larger lossless PNGs in the browser's tile
    /// cache so repeated content (closing a window, switching tabs) hits in 2 bytes.
    fn emit_encoded(&mut self, out: &mut Vec<u8>, x: usize, y: usize, fmt: u8, data: &[u8], hash: Option<TileKey>) {
        if let (FMT_PNG, Some(hash)) = (fmt, hash) {
            if data.len() >= TILE_CACHE_MIN_BYTES {
                // Another job in the same parallel batch may have already inserted
                // this exact tile into the cache: emit a 2-byte cache hit instead.
                if let Some(slot) = self.cache.get(&hash) {
                    put_tile(out, x, y, FMT_CACHE_HIT, &slot.to_le_bytes());
                    return;
                }
                let slot = self.cache.insert(hash);
                let mut payload = Vec::with_capacity(2 + data.len());
                payload.extend_from_slice(&slot.to_le_bytes());
                payload.extend_from_slice(data);
                put_tile(out, x, y, FMT_PNG_STORE, &payload);
                return;
            }
        }
        put_tile(out, x, y, fmt, data);
    }

    fn pack_wave(
        &mut self,
        jobs: Vec<Job>,
        allow_lossy: bool,
        comp: png::DeflateCompression,
    ) -> (Vec<JobMeta>, Vec<Option<PackResult>>) {
        let slow_jpeg = !self.lan && self.slow_link;
        let keys = self.cache.keys;
        let pixels: usize = jobs.iter().map(|j| j.w * j.h).sum();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()).min(MAX_THREADS);
        if jobs.len() <= 1 || pixels < 128 * 128 || cores <= 1 {
            let metas = jobs
                .iter()
                .map(|j| JobMeta {
                    idx: j.idx,
                    x: j.x,
                    y: j.y,
                    w: j.w,
                    h: j.h,
                    lossless_only: j.lossless_only,
                    full_tile: j.full_tile,
                })
                .collect();
            let res = jobs
                .iter()
                .map(|j| pack_tile(j, allow_lossy, slow_jpeg, comp, keys, &self.cache.by_hash))
                .collect();
            return (metas, res);
        }
        let cache = self.cache.snapshot();
        let (metas, res, pool_q_us, pool_wait_us) =
            global_pack_pool(cores).run(jobs, allow_lossy, slow_jpeg, comp, keys, cache);
        self.profile.pool_q_us += pool_q_us;
        self.profile.pool_wait_us += pool_wait_us;
        (metas, res)
    }

    /// Remember whether the browser now has an exact tile or a JPEG to refine.
    /// A partial lossless sub-box inside a previously lossy tile must NOT clear
    /// `lossy`, or the rest of the tile would remain JPEG forever.
    fn note_sent(&mut self, idx: usize, fmt: u8, covers_whole_tile: bool) {
        if fmt == FMT_JPEG {
            self.lossy[idx] = true;
        } else if covers_whole_tile {
            self.lossy[idx] = false;
        }
    }

}

/// Find the smallest changed box inside one tile AND update `shadow` in the
/// same single row pass (one scan per tile, cache-hot copy on differing rows).
#[allow(clippy::too_many_arguments)]
fn changed_box_and_update_shadow(
    shadow: &mut [u8],
    frame: &[u8],
    stride: usize,
    bpp: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) -> Option<(usize, usize, usize, usize)> {
    let (mut top, mut bottom) = (usize::MAX, 0);
    let (mut left, mut right) = (usize::MAX, 0);
    for y in y0..y1 {
        let start = y * stride + x0 * bpp;
        let end = y * stride + x1 * bpp;
        let new = &frame[start..end];
        let old = &mut shadow[start..end];
        if new == &*old {
            continue;
        }
        top = top.min(y);
        bottom = y + 1;
        if left > x0 {
            let limit = (left - x0).min(x1 - x0) * bpp;
            let first = if bpp == 4 {
                new[..limit]
                    .chunks_exact(4)
                    .zip(old[..limit].chunks_exact(4))
                    .position(|(a, b)| u32::from_ne_bytes([a[0], a[1], a[2], a[3]]) != u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
            } else {
                new[..limit]
                    .chunks_exact(bpp)
                    .zip(old[..limit].chunks_exact(bpp))
                    .position(|(a, b)| a != b)
            };
            if let Some(f) = first {
                left = x0 + f;
            }
        }
        if right < x1 {
            let skip_px = right.saturating_sub(x0);
            let skip_b = skip_px * bpp;
            let last = if bpp == 4 {
                new[skip_b..]
                    .chunks_exact(4)
                    .zip(old[skip_b..].chunks_exact(4))
                    .rposition(|(a, b)| u32::from_ne_bytes([a[0], a[1], a[2], a[3]]) != u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
            } else {
                new[skip_b..]
                    .chunks_exact(bpp)
                    .zip(old[skip_b..].chunks_exact(bpp))
                    .rposition(|(a, b)| a != b)
            };
            if let Some(l) = last {
                right = x0 + skip_px + l + 1;
            }
        }
        old.copy_from_slice(new);
    }
    (top != usize::MAX).then_some((left, top, right, bottom))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CopyRect {
    dst_x: usize,
    dst_y: usize,
    src_x: usize,
    src_y: usize,
    w: usize,
    h: usize,
}

fn put_copy(out: &mut Vec<u8>, cp: CopyRect) {
    let mut buf = [0u8; 8];
    buf[0..2].copy_from_slice(&(cp.src_x as u16).to_le_bytes());
    buf[2..4].copy_from_slice(&(cp.src_y as u16).to_le_bytes());
    buf[4..6].copy_from_slice(&(cp.w as u16).to_le_bytes());
    buf[6..8].copy_from_slice(&(cp.h as u16).to_le_bytes());
    put_tile(out, cp.dst_x, cp.dst_y, FMT_COPY, &buf);
}

/// Fast 64-bit hash of a pixel row at stride-2 (sampling up to 128 pixels with
/// word reads on RGBA32), returning `None` if all sampled pixels match the first.
fn hash_non_uniform_row_fast(row: &[u8], bpp: usize) -> Option<u64> {
    if row.len() < bpp * 4 {
        return None;
    }
    let step = bpp * 2;
    let mut uniform = true;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    if bpp == 4 {
        let first = u32::from_ne_bytes([row[0], row[1], row[2], 0]);
        let mut i = 0;
        while i + 4 <= row.len() {
            let v = u32::from_ne_bytes([row[i], row[i + 1], row[i + 2], 0]);
            if v != first {
                uniform = false;
            }
            h ^= u64::from(v);
            h = h.wrapping_mul(0x0100_0000_01b3);
            i += step;
        }
    } else {
        let first = &row[..3];
        let mut i = 0;
        while i + 3 <= row.len() {
            let p = &row[i..i + 3];
            if p != first {
                uniform = false;
            }
            let v = u64::from(p[0]) | (u64::from(p[1]) << 8) | (u64::from(p[2]) << 16);
            h ^= v;
            h = h.wrapping_mul(0x0100_0000_01b3);
            i += step;
        }
    }
    (!uniform).then_some(h)
}

/// Fast 64-bit FNV-1a hash of a pixel row, returning `None` if every pixel in
/// the slice has the exact same RGB colour (uniform/background rows).
fn hash_non_uniform_row(row: &[u8], bpp: usize) -> Option<u64> {
    if row.len() < bpp * 2 {
        return None;
    }
    let first = &row[..3];
    let mut uniform = true;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for px in row.chunks_exact(bpp) {
        if &px[..3] != first {
            uniform = false;
        }
        let v = u64::from(px[0]) | (u64::from(px[1]) << 8) | (u64::from(px[2]) << 16);
        h ^= v;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (!uniform).then_some(h)
}

fn put_tile(out: &mut Vec<u8>, x: usize, y: usize, fmt: u8, data: &[u8]) {
    out.extend_from_slice(&(x as u16).to_le_bytes());
    out.extend_from_slice(&(y as u16).to_le_bytes());
    out.push(fmt);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

fn put_solid(out: &mut Vec<u8>, x: usize, y: usize, w: usize, h: usize, rgb: [u8; 3]) {
    let mut buf = [0u8; 7];
    buf[0..2].copy_from_slice(&(w as u16).to_le_bytes());
    buf[2..4].copy_from_slice(&(h as u16).to_le_bytes());
    buf[4..7].copy_from_slice(&rgb);
    put_tile(out, x, y, FMT_SOLID, &buf);
}

/// Fast stack-allocated palette extraction directly from raw `bpp`-byte pixels
/// (3 or 4 bytes per pixel; no intermediate RGB24 copy needed for UI/text tiles).
fn extract_palette_raw(pixels: &[u8], w: usize, h: usize, bpp: usize) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut keys = [0u32; 512];
    let mut vals = [0u8; 512];
    let mut palette: Vec<u8> = Vec::with_capacity(64 * 3);
    let mut indices: Vec<u8> = Vec::with_capacity(w * h);
    let mut count = 0usize;
    let mut last_key = 0u32;
    let mut last_idx = 0u8;

    for px in pixels.chunks_exact(bpp) {
        let key = 0x8000_0000u32 | (u32::from(px[0]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[2]);
        if key == last_key {
            indices.push(last_idx);
            continue;
        }
        let mut slot = ((key.wrapping_mul(0x9E37_79B1)) >> 23) as usize & 511;
        let idx = loop {
            let cur = keys[slot];
            if cur == key {
                break vals[slot];
            }
            if cur == 0 {
                if count == 256 {
                    return None;
                }
                let i = count as u8;
                keys[slot] = key;
                vals[slot] = i;
                palette.extend_from_slice(&px[..3]);
                count += 1;
                break i;
            }
            slot = (slot + 1) & 511;
        };
        last_key = key;
        last_idx = idx;
        indices.push(idx);
    }
    Some((palette, indices))
}

fn extract_palette(rgb: &[u8], w: usize, h: usize) -> Option<(Vec<u8>, Vec<u8>)> {
    extract_palette_raw(rgb, w, h, 3)
}

fn raw_to_rgb24(pixels: &[u8], w: usize, h: usize, bpp: usize) -> std::borrow::Cow<'_, [u8]> {
    if bpp == 3 {
        return std::borrow::Cow::Borrowed(pixels);
    }
    let mut rgb = vec![0u8; w * h * 3];
    for (d, px) in rgb.chunks_exact_mut(3).zip(pixels.chunks_exact(bpp)) {
        d[0] = px[0];
        d[1] = px[1];
        d[2] = px[2];
    }
    std::borrow::Cow::Owned(rgb)
}

/// Pick the cheapest faithful encoding for one tile at the link's compression tier:
/// - `1` colour: exact solid fill (11 bytes, zero PNG encode).
/// - `<= 256` colours (text/UI): lossless indexed palette PNG directly from raw
///   pixels (never allocates an intermediate RGB24 buffer).
/// - `> 256` colours (photos/gradients): unpacks RGB24 on the worker thread and
///   picks temporary JPEG (with later lossless refinement) or lossless RGB PNG.
fn pack_tile(
    job: &Job,
    allow_lossy: bool,
    slow_jpeg: bool,
    comp: png::DeflateCompression,
    keys: [u64; 2],
    cache: &HashMap<TileKey, u16>,
) -> Option<PackResult> {
    let (w, h, bpp) = (job.w, job.h, job.bpp);
    let cacheable = w * h >= TILE_CACHE_MIN_PIXELS;
    let t_pal = Instant::now();
    let pal = extract_palette_raw(&job.pixels, w, h, bpp);
    let pal_us = t_pal.elapsed().as_micros() as u64;
    if let Some((palette, indices)) = pal {
        if palette.len() == 3 {
            return Some(PackResult {
                packed: Packed::Solid([palette[0], palette[1], palette[2]]),
                pal_us,
                hash_us: 0,
                enc_us: 0,
            });
        }
        let mut hash_us = 0u64;
        let hash = if cacheable {
            let t_h = Instant::now();
            let hsh = TileCache::key_indexed(keys, w, h, &palette, &indices);
            hash_us = t_h.elapsed().as_micros() as u64;
            if let Some(&slot) = cache.get(&hsh) {
                return Some(PackResult { packed: Packed::CacheHit(slot), pal_us, hash_us, enc_us: 0 });
            }
            Some(hsh)
        } else {
            None
        };
        let t_e = Instant::now();
        let data = png_image(w, h, png::ColorType::Indexed, &indices, Some(palette), comp)?;
        let enc_us = t_e.elapsed().as_micros() as u64;
        return Some(PackResult { packed: Packed::Encoded { fmt: FMT_PNG, data, hash }, pal_us, hash_us, enc_us });
    }
    let rgb_cow = raw_to_rgb24(&job.pixels, w, h, bpp);
    let rgb = rgb_cow.as_ref();
    if allow_lossy && !job.lossless_only && w * h >= MIN_LOSSY_PIXELS {
        let t_e = Instant::now();
        if let Some(lossy) = jpeg(rgb, w, h, slow_jpeg) {
            // Clearly photographic (JPEG is under 1/6 of raw RGB): skip hashing
            // and the slow throwaway RGB PNG encode; sharpening replaces it once still.
            if lossy.len() * 6 < rgb.len() {
                let enc_us = t_e.elapsed().as_micros() as u64;
                return Some(PackResult {
                    packed: Packed::Encoded { fmt: FMT_JPEG, data: lossy, hash: None },
                    pal_us,
                    hash_us: 0,
                    enc_us,
                });
            }
            let jpeg_us = t_e.elapsed().as_micros() as u64;
            let mut hash_us = 0u64;
            let hash = if cacheable {
                let t_h = Instant::now();
                let hsh = TileCache::key_rgb(keys, w, h, rgb);
                hash_us = t_h.elapsed().as_micros() as u64;
                if let Some(&slot) = cache.get(&hsh) {
                    return Some(PackResult { packed: Packed::CacheHit(slot), pal_us, hash_us, enc_us: jpeg_us });
                }
                Some(hsh)
            } else {
                None
            };
            let t_p = Instant::now();
            let exact = png_image(w, h, png::ColorType::Rgb, rgb, None, png::DeflateCompression::FdeflateUltraFast)?;
            let enc_us = jpeg_us + t_p.elapsed().as_micros() as u64;
            if lossy.len() * 2 < exact.len() {
                return Some(PackResult {
                    packed: Packed::Encoded { fmt: FMT_JPEG, data: lossy, hash: None },
                    pal_us,
                    hash_us,
                    enc_us,
                });
            }
            return Some(PackResult {
                packed: Packed::Encoded { fmt: FMT_PNG, data: exact, hash },
                pal_us,
                hash_us,
                enc_us,
            });
        }
    }
    let mut hash_us = 0u64;
    let hash = if cacheable {
        let t_h = Instant::now();
        let hsh = TileCache::key_rgb(keys, w, h, rgb);
        hash_us = t_h.elapsed().as_micros() as u64;
        if let Some(&slot) = cache.get(&hsh) {
            return Some(PackResult { packed: Packed::CacheHit(slot), pal_us, hash_us, enc_us: 0 });
        }
        Some(hsh)
    } else {
        None
    };
    let t_e = Instant::now();
    let data = png_image(w, h, png::ColorType::Rgb, rgb, None, comp)?;
    let enc_us = t_e.elapsed().as_micros() as u64;
    Some(PackResult { packed: Packed::Encoded { fmt: FMT_PNG, data, hash }, pal_us, hash_us, enc_us })
}

/// JPEG for moving photographic areas (`> 256` colours): 4:4:4 Q90 on normal
/// links, and smaller 4:2:0 Q72 on slow internet links (`< 2 Mbit/s`) so the
/// first photo frame crosses the pipe quickly before refining to exact PNG.
fn jpeg(rgb: &[u8], w: usize, h: usize, slow: bool) -> Option<Vec<u8>> {
    if w > 65535 || h > 65535 {
        return None;
    }
    let mut out = Vec::with_capacity(w * h / 4);
    let q = if slow { SLOW_JPEG_QUALITY } else { JPEG_QUALITY };
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, q);
    encoder.set_sampling_factor(if slow {
        jpeg_encoder::SamplingFactor::R_4_2_0
    } else {
        jpeg_encoder::SamplingFactor::R_4_4_4
    });
    encoder.encode(rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).ok()?;
    Some(out)
}

/// Losslessly encode a 24-bit RGB rectangle as a PNG, using an indexed palette
/// with `NoFilter` whenever the rectangle has at most 256 colours (typical for
/// UI, text, and ClearCodec/Planar EGFX regions) and fast RGB PNG otherwise.
pub fn encode_lossless_png(rgb: &[u8], w: usize, h: usize) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || rgb.len() != w * h * 3 {
        return None;
    }
    if let Some((palette, indices)) = extract_palette(rgb, w, h) {
        return png_image(w, h, png::ColorType::Indexed, &indices, Some(palette), png::DeflateCompression::FdeflateUltraFast);
    }
    png_image(w, h, png::ColorType::Rgb, rgb, None, png::DeflateCompression::FdeflateUltraFast)
}

fn png_image(
    w: usize,
    h: usize,
    colour: png::ColorType,
    data: &[u8],
    palette: Option<Vec<u8>>,
    compression: png::DeflateCompression,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() / 8 + 128);
    {
        let mut encoder = png::Encoder::new(&mut out, w as u32, h as u32);
        encoder.set_color(colour);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_deflate_compression(compression);
        // `FdeflateUltraFast` relies on Adaptive row filtering for good ratios;
        // zlib (`Level(1..=9)`) is smaller and faster with `NoFilter` on indexed
        // palettes and `Sub` on fast RGB encodes.
        let filter = match (colour, compression) {
            (_, png::DeflateCompression::FdeflateUltraFast) => png::Filter::Adaptive,
            (png::ColorType::Indexed, _) => png::Filter::NoFilter,
            (_, png::DeflateCompression::Level(l)) if l <= 3 => png::Filter::Sub,
            _ => png::Filter::Adaptive,
        };
        encoder.set_filter(filter);
        if let Some(palette) = palette {
            encoder.set_palette(palette);
        }
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(data).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A screen with many colours (no palette fits), so the normal path would
    /// pick JPEG for a big change.
    fn noisy_frame(w: usize, h: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        let mut frame = Vec::with_capacity(w * h * 4);
        for _ in 0..w * h {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            frame.extend_from_slice(&[x as u8, (x >> 8) as u8, (x >> 16) as u8, 255]);
        }
        frame
    }

    /// A photo-like screen: smooth shapes with fine grain, as in a picture.
    fn photo_frame(w: usize, h: usize) -> Vec<u8> {
        let mut x = 12345u32;
        let mut frame = Vec::with_capacity(w * h * 4);
        for row in 0..h {
            for col in 0..w {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let grain = (x & 7) as f32;
                let (fx, fy) = (col as f32, row as f32);
                let r = 128.0 + 90.0 * (fx / 37.0).sin() * (fy / 53.0).cos() + grain;
                let g = 128.0 + 90.0 * (fy / 29.0).sin() + grain;
                let b = 128.0 + 90.0 * ((fx + fy) / 41.0).cos() + grain;
                frame.extend_from_slice(&[r as u8, g as u8, b as u8, 255]);
            }
        }
        frame
    }

    /// A text-like screen: two colours.
    fn text_frame(w: usize, h: usize) -> Vec<u8> {
        let mut frame = Vec::with_capacity(w * h * 4);
        for row in 0..h {
            for col in 0..w {
                let ink = (row % 14 < 9) && ((col * 7 + row * 3) % 11 < 4);
                frame.extend_from_slice(if ink { &[20, 20, 20, 255] } else { &[255, 255, 255, 255] });
            }
        }
        frame
    }

    /// Decode a PNG (RGB or Indexed) tile and check it holds exactly the screen's pixels there.
    fn decode_png_rgb(data: &[u8]) -> (usize, usize, Vec<u8>) {
        let mut dec = png::Decoder::new(std::io::Cursor::new(data));
        dec.set_transformations(png::Transformations::EXPAND);
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgb);
        buf.truncate(info.buffer_size());
        (info.width as usize, info.height as usize, buf)
    }

    fn assert_exact(frame: &[u8], width: usize, x: u16, y: u16, data: Vec<u8>) {
        let (pw, ph, buf) = decode_png_rgb(&data);
        for row in 0..ph {
            for col in 0..pw {
                let src = ((usize::from(y) + row) * width + usize::from(x) + col) * 4;
                let dst = (row * pw + col) * 3;
                assert_eq!(&buf[dst..dst + 3], &frame[src..src + 3]);
            }
        }
    }

    /// Virtual browser tile decoder supporting all wire formats (PNG, JPEG, solid,
    /// PNG-store, cache-hit) to prove 100% pixel-exact reconstruction.
    struct VirtualBrowser {
        w: usize,
        rgb: Vec<u8>,
        cache: HashMap<u16, (usize, usize, Vec<u8>)>,
    }

    impl VirtualBrowser {
        fn new(w: usize, h: usize) -> Self {
            Self { w, rgb: vec![0; w * h * 3], cache: HashMap::new() }
        }

        fn blit(&mut self, x: usize, y: usize, pw: usize, ph: usize, src: &[u8]) {
            for row in 0..ph {
                let dst = ((y + row) * self.w + x) * 3;
                let s = row * pw * 3;
                self.rgb[dst..dst + pw * 3].copy_from_slice(&src[s..s + pw * 3]);
            }
        }

        fn apply_batch(&mut self, batch: &[u8]) {
            for (x, y, fmt, data) in tiles_of(batch) {
                let (x, y) = (usize::from(x), usize::from(y));
                match fmt {
                    FMT_PNG => {
                        let (pw, ph, buf) = decode_png_rgb(&data);
                        self.blit(x, y, pw, ph, &buf);
                    }
                    FMT_SOLID => {
                        let pw = u16::from_le_bytes([data[0], data[1]]) as usize;
                        let ph = u16::from_le_bytes([data[2], data[3]]) as usize;
                        let c = [data[4], data[5], data[6]];
                        for row in 0..ph {
                            for col in 0..pw {
                                let dst = ((y + row) * self.w + x + col) * 3;
                                self.rgb[dst..dst + 3].copy_from_slice(&c);
                            }
                        }
                    }
                    FMT_PNG_STORE => {
                        let slot = u16::from_le_bytes([data[0], data[1]]);
                        let (pw, ph, buf) = decode_png_rgb(&data[2..]);
                        self.blit(x, y, pw, ph, &buf);
                        self.cache.insert(slot, (pw, ph, buf));
                    }
                    FMT_CACHE_HIT => {
                        let slot = u16::from_le_bytes([data[0], data[1]]);
                        let (pw, ph, buf) = self.cache.get(&slot).expect("cache slot must exist").clone();
                        self.blit(x, y, pw, ph, &buf);
                    }
                    FMT_COPY => {
                        let sx = u16::from_le_bytes([data[0], data[1]]) as usize;
                        let sy = u16::from_le_bytes([data[2], data[3]]) as usize;
                        let pw = u16::from_le_bytes([data[4], data[5]]) as usize;
                        let ph = u16::from_le_bytes([data[6], data[7]]) as usize;
                        let mut tmp = vec![0u8; pw * ph * 3];
                        for row in 0..ph {
                            let s = ((sy + row) * self.w + sx) * 3;
                            tmp[row * pw * 3..(row + 1) * pw * 3].copy_from_slice(&self.rgb[s..s + pw * 3]);
                        }
                        self.blit(x, y, pw, ph, &tmp);
                    }
                    FMT_JPEG => {}
                    other => panic!("unexpected tile fmt {other}"),
                }
            }
        }

        fn assert_matches_rgba(&self, frame: &[u8]) {
            for (i, px) in frame.chunks_exact(4).enumerate() {
                assert_eq!(&self.rgb[i * 3..i * 3 + 3], &px[..3], "pixel mismatch at pixel {i}");
            }
        }
    }

    fn whole(w: u16, h: u16) -> InclusiveRectangle {
        InclusiveRectangle { left: 0, top: 0, right: w - 1, bottom: h - 1 }
    }

    /// Unpack a batch into (x, y, fmt, bytes) per tile.
    fn tiles_of(batch: &[u8]) -> Vec<(u16, u16, u8, Vec<u8>)> {
        assert_eq!(batch[0], 2);
        let count = u16::from_le_bytes([batch[5], batch[6]]) as usize;
        let mut off = 8;
        let mut out = Vec::new();
        for _ in 0..count {
            let x = u16::from_le_bytes([batch[off], batch[off + 1]]);
            let y = u16::from_le_bytes([batch[off + 2], batch[off + 3]]);
            let fmt = batch[off + 4];
            let len = u32::from_le_bytes(batch[off + 5..off + 9].try_into().unwrap()) as usize;
            out.push((x, y, fmt, batch[off + 9..off + 9 + len].to_vec()));
            off += 9 + len;
        }
        assert_eq!(off, batch.len());
        out
    }

    #[test]
    fn lan_sends_a_whole_screen_in_one_lossless_batch() {
        let (w, h) = (1280u16, 720u16);
        let frame = noisy_frame(w.into(), h.into(), 7);
        let mut tiles = Tiles::new(w, h, frame.len(), true);
        tiles.set_lossless_link(true);
        tiles.mark(&whole(w, h));
        let batch = tiles.next_batch(&frame, usize::from(w) * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap();
        assert!(!tiles.has_work(), "everything went in the one batch");
        let sent = tiles_of(&batch);
        assert_eq!(sent.len(), 5 * 3, "every 256-pixel tile of 1280x720");
        for (x, y, fmt, data) in sent {
            assert!(matches!(fmt, FMT_PNG | FMT_PNG_STORE));
            let png_bytes = if fmt == FMT_PNG_STORE { data[2..].to_vec() } else { data };
            assert_exact(&frame, usize::from(w), x, y, png_bytes);
        }
    }

    #[test]
    fn lan_sends_photos_as_jpeg_then_lossless() {
        let (w, h) = (1024u16, 512u16);
        let frame = photo_frame(w.into(), h.into());
        let mut tiles = Tiles::new(w, h, frame.len(), true);
        tiles.mark(&whole(w, h));
        let first = tiles_of(&tiles.next_batch(&frame, usize::from(w) * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap());
        assert_eq!(first.len(), 4 * 2);
        assert!(first.iter().all(|t| t.2 == FMT_JPEG), "photo areas go as JPEG on a slow link");
        assert!(!tiles.has_dirty() && tiles.has_lossy());
        // Once still: the same areas again, exact this time.
        let second = tiles_of(&tiles.next_batch(&frame, usize::from(w) * 4, 4, 2, 64 * 1024 * 1024, true, &[]).unwrap());
        assert_eq!(second.len(), 4 * 2);
        for (x, y, fmt, data) in second {
            assert!(matches!(fmt, FMT_PNG | FMT_PNG_STORE));
            let png_bytes = if fmt == FMT_PNG_STORE { data[2..].to_vec() } else { data };
            assert_exact(&frame, usize::from(w), x, y, png_bytes);
        }
        assert!(!tiles.has_work());
    }

    #[test]
    fn lan_sends_photos_lossless_on_a_fast_link() {
        let (w, h) = (512u16, 512u16);
        let frame = photo_frame(w.into(), h.into());
        let mut tiles = Tiles::new(w, h, frame.len(), true);
        tiles.set_lossless_link(true);
        tiles.mark(&whole(w, h));
        let sent = tiles_of(&tiles.next_batch(&frame, usize::from(w) * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap());
        assert!(sent.iter().all(|t| matches!(t.2, FMT_PNG | FMT_PNG_STORE)));
        assert!(!tiles.has_work(), "nothing left to sharpen");
    }

    #[test]
    fn lan_keeps_text_lossless() {
        let (w, h) = (512u16, 512u16);
        let frame = text_frame(w.into(), h.into());
        let mut tiles = Tiles::new(w, h, frame.len(), true);
        let mut browser = VirtualBrowser::new(w.into(), h.into());
        tiles.mark(&whole(w, h));
        let batch = tiles.next_batch(&frame, usize::from(w) * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap();
        let sent = tiles_of(&batch);
        assert_eq!(sent.len(), 4);
        assert!(sent.iter().all(|t| matches!(t.2, FMT_PNG | FMT_PNG_STORE | FMT_CACHE_HIT)));
        browser.apply_batch(&batch);
        browser.assert_matches_rgba(&frame);
        assert!(!tiles.has_lossy());
    }

    #[test]
    fn lan_refresh_respects_a_small_budget() {
        let (w, h) = (1024u16, 1024u16);
        let frame = photo_frame(w.into(), h.into());
        let mut tiles = Tiles::new(w, h, frame.len(), true);
        tiles.mark(&whole(w, h));
        tiles.next_batch(&frame, usize::from(w) * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap();
        // Lossless refresh in pieces of about 256 KB: 16 tiles need several.
        let mut batches = 0;
        while tiles.has_lossy() {
            let b = tiles.next_batch(&frame, usize::from(w) * 4, 4, 2 + batches, 256 * 1024, true, &[]).unwrap();
            assert!(tiles_of(&b).len() < 16);
            batches += 1;
            assert!(batches < 20);
        }
        assert!(batches > 1);
    }

    #[test]
    fn internet_path_still_caps_batches() {
        let (w, h) = (1280u16, 720u16);
        let frame = noisy_frame(w.into(), h.into(), 9);
        let mut tiles = Tiles::new(w, h, frame.len(), false);
        tiles.mark(&whole(w, h));
        let batch = tiles.next_batch(&frame, usize::from(w) * 4, 4, 1, 48 * 1024, false, &[]).unwrap();
        assert!(tiles.has_work(), "a small budget leaves the rest for later batches");
        assert_eq!(batch[7] & BATCH_FLAG_PRESENT, 0, "mid-frame batch holds presentation to prevent tearing");
        assert!(tiles_of(&batch).len() < 15);
        // Drain remaining dirty tiles: the final batch sets BATCH_FLAG_PRESENT.
        let mut last_flags = 0;
        let mut seq = 2;
        while tiles.has_dirty() {
            let b = tiles.next_batch(&frame, usize::from(w) * 4, 4, seq, 48 * 1024, false, &[]).unwrap();
            last_flags = b[7];
            seq += 1;
        }
        assert_eq!(last_flags & BATCH_FLAG_PRESENT, BATCH_FLAG_PRESENT, "final batch presents the frame whole");
    }

    #[test]
    fn lan_sends_only_what_changed() {
        let (w, h) = (1024u16, 512u16);
        let mut frame = noisy_frame(w.into(), h.into(), 3);
        let mut tiles = Tiles::new(w, h, frame.len(), true);
        tiles.mark(&whole(w, h));
        tiles.next_batch(&frame, usize::from(w) * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap();
        // Change a 10x10 square inside one tile.
        for row in 300..310usize {
            for col in 600..610usize {
                frame[(row * usize::from(w) + col) * 4] ^= 0xff;
            }
        }
        tiles.mark(&InclusiveRectangle { left: 600, top: 300, right: 609, bottom: 309 });
        let batch = tiles.next_batch(&frame, usize::from(w) * 4, 4, 2, 64 * 1024 * 1024, false, &[]).unwrap();
        let sent = tiles_of(&batch);
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0].0, sent[0].1), (600, 300));
    }

    #[test]
    fn slow_link_uses_smaller_temp_jpeg_then_refines_exact() {
        let (w, h) = (512u16, 512u16);
        let frame = noisy_frame(w.into(), h.into(), 42);
        let mut normal = Tiles::new(w, h, frame.len(), false);
        normal.mark(&whole(w, h));
        let b_norm = normal.next_batch(&frame, usize::from(w) * 4, 4, 1, 2 * 1024 * 1024, false, &[]).unwrap();

        let mut slow = Tiles::new(w, h, frame.len(), false);
        slow.set_slow_link(true);
        slow.mark(&whole(w, h));
        let b_slow = slow.next_batch(&frame, usize::from(w) * 4, 4, 1, 2 * 1024 * 1024, false, &[]).unwrap();
        assert!(
            b_slow.len() * 2 < b_norm.len(),
            "slow link first photo pass ({}) should be under half of normal Q90 4:4:4 ({})",
            b_slow.len(),
            b_norm.len()
        );
        assert!(slow.has_lossy(), "slow JPEG pass must remain marked for lossless refinement");
        let mut canvas = VirtualBrowser::new(w.into(), h.into());
        canvas.apply_batch(&b_slow);
        let mut seq = 2;
        while slow.has_lossy() {
            let r = slow.next_batch(&frame, usize::from(w) * 4, 4, seq, 2 * 1024 * 1024, true, &[]).unwrap();
            canvas.apply_batch(&r);
            seq += 1;
        }
        canvas.assert_matches_rgba(&frame);
    }

    #[test]
    fn solid_fill_and_cache_hit_are_lossless_and_tiny() {
        let (w, h) = (1024u16, 512u16);
        let text = text_frame(w.into(), h.into());
        let solid = vec![240u8, 244, 250, 255].repeat(usize::from(w) * usize::from(h));
        let mut tiles = Tiles::new(w, h, text.len(), true);
        let mut browser = VirtualBrowser::new(w.into(), h.into());

        // 1. Initial textured/text desktop -> sent lossless and stored in cache.
        tiles.mark(&whole(w, h));
        let b1 = tiles.next_batch(&text, usize::from(w) * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap();
        browser.apply_batch(&b1);
        browser.assert_matches_rgba(&text);

        // 2. Open a solid-background dialog covering the screen -> FMT_SOLID (tiny!).
        tiles.mark(&whole(w, h));
        let b2 = tiles.next_batch(&solid, usize::from(w) * 4, 4, 2, 64 * 1024 * 1024, false, &[]).unwrap();
        let t2 = tiles_of(&b2);
        assert!(t2.iter().all(|t| t.2 == FMT_SOLID), "uniform tiles use FMT_SOLID");
        assert!(b2.len() < 200, "8 solid tiles take <200 bytes total, got {}", b2.len());
        browser.apply_batch(&b2);
        browser.assert_matches_rgba(&solid);

        // 3. Close dialog -> original text screen returns via 2-byte FMT_CACHE_HIT!
        tiles.mark(&whole(w, h));
        let b3 = tiles.next_batch(&text, usize::from(w) * 4, 4, 3, 64 * 1024 * 1024, false, &[]).unwrap();
        let t3 = tiles_of(&b3);
        assert!(t3.iter().all(|t| t.2 == FMT_CACHE_HIT), "restored tiles hit the cache");
        assert!(b3.len() < 150, "8 cache hits take <150 bytes total, got {}", b3.len());
        browser.apply_batch(&b3);
        browser.assert_matches_rgba(&text);
    }
    #[test]
    fn partial_solid_update_inside_lossy_tile_still_refines_to_bit_exact() {
        let (w, h) = (256u16, 256u16);
        let mut frame = photo_frame(w.into(), h.into());
        let mut tiles = Tiles::new(w, h, frame.len(), true);
        let mut browser = VirtualBrowser::new(w.into(), h.into());

        // 1. Initial photo tile on a Wi-Fi LAN link -> sent as JPEG.
        tiles.mark(&whole(w, h));
        let b1 = tiles.next_batch(&frame, usize::from(w) * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap();
        assert_eq!(tiles_of(&b1)[0].2, FMT_JPEG);
        assert!(tiles.has_lossy());

        // 2. Partial solid 8px strip at top of the same tile -> FMT_SOLID, MUST keep tile marked lossy!
        for row in 0..8usize {
            for col in 0..256usize {
                let p = (row * 256 + col) * 4;
                frame[p..p + 4].copy_from_slice(&[250, 252, 255, 255]);
            }
        }
        tiles.mark(&InclusiveRectangle { left: 0, top: 0, right: 255, bottom: 7 });
        let b2 = tiles.next_batch(&frame, usize::from(w) * 4, 4, 2, 64 * 1024 * 1024, false, &[]).unwrap();
        assert_eq!(tiles_of(&b2)[0].2, FMT_SOLID);
        assert!(tiles.has_lossy(), "partial solid sub-box must not clear lossy flag on rest of tile");

        // 3. Sharpening pass sends the whole tile losslessly and achieves 0 diff pixels.
        let b3 = tiles.next_batch(&frame, usize::from(w) * 4, 4, 3, 64 * 1024 * 1024, true, &[]).unwrap();
        assert!(!tiles.has_lossy());
        browser.apply_batch(&b3);
        browser.assert_matches_rgba(&frame);
    }

    #[test]
    fn encode_lossless_png_round_trips_ui_and_photo_exact() {
        // UI palette case (<=256 colours)
        let (w, h) = (128usize, 64usize);
        let mut ui_rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let c = if (x + y) % 13 == 0 { [20u8, 30, 40] } else { [255, 255, 255] };
                ui_rgb.extend_from_slice(&c);
            }
        }
        let ui_png = encode_lossless_png(&ui_rgb, w, h).unwrap();
        let (dw, dh, decoded) = decode_png_rgb(&ui_png);
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, ui_rgb);

        // Full-colour (>256 colours) case
        let mut photo_rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                photo_rgb.extend_from_slice(&[((x * 3) & 0xff) as u8, ((y * 5) & 0xff) as u8, (((x + y) * 7) & 0xff) as u8]);
            }
        }
        let photo_png = encode_lossless_png(&photo_rgb, w, h).unwrap();
        let (pw, ph, pdecoded) = decode_png_rgb(&photo_png);
        assert_eq!((pw, ph), (w, h));
        assert_eq!(pdecoded, photo_rgb);
    }

    #[test]
    fn exact_copy_scroll_and_2d_drag_are_bit_exact_and_tiny() {
        let (w, h) = (1024usize, 768usize);
        let make_row = |row_id: usize| -> Vec<u8> {
            let mut row = vec![0u8; w * 4];
            let bg = if row_id % 2 == 0 { [255, 255, 255, 255] } else { [238, 242, 248, 255] };
            for x in 0..w {
                let ink = ((x / 3 + row_id * 13) ^ (row_id * 7 + x / 17)) % 19 == 0 && x > 20 && x < w - 20;
                row[x * 4..x * 4 + 4].copy_from_slice(if ink { &[20, 24, 32, 255] } else { &bg });
            }
            row
        };
        let mut frame1 = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            frame1.extend_from_slice(&make_row(y));
        }

        let mut tiles = Tiles::new(w as u16, h as u16, frame1.len(), true);
        let mut browser = VirtualBrowser::new(w, h);
        tiles.mark(&whole(w as u16, h as u16));
        let b1 = tiles.next_batch(&frame1, w * 4, 4, 1, 64 * 1024 * 1024, false, &[]).unwrap();
        browser.apply_batch(&b1);
        browser.assert_matches_rgba(&frame1);

        // 1. Vertical scroll down by 200 rows inside [40..720]: 480 rows shift verbatim.
        let mut frame2 = frame1.clone();
        for y in 40..520 {
            let src = (y + 200) * w * 4;
            let dst = y * w * 4;
            frame2[dst..dst + w * 4].copy_from_slice(&frame1[src..src + w * 4]);
        }
        for y in 520..720 {
            let dst = y * w * 4;
            frame2[dst..dst + w * 4].copy_from_slice(&make_row(y + 1000));
        }
        tiles.mark(&whole(w as u16, h as u16));
        let b2 = tiles.next_batch(&frame2, w * 4, 4, 2, 64 * 1024 * 1024, false, &[]).unwrap();
        let ops2 = tiles_of(&b2);
        assert_eq!(ops2[0].2, FMT_COPY, "vertical scroll must emit FMT_COPY first");
        browser.apply_batch(&b2);
        browser.assert_matches_rgba(&frame2);

        // 2. Horizontal 2D drag of a 320x220 patterned dialog box right by +24 px.
        let mut frame3 = frame2.clone();
        for y in 120..340 {
            for x in 100..420 {
                let p = (y * w + x) * 4;
                let ink = (((x * 7 + y * 13) ^ (x / 5 + y * 3)) % 17) < 4;
                frame3[p..p + 4].copy_from_slice(if ink { &[30, 80, 150, 255] } else { &[250, 252, 255, 255] });
            }
        }
        tiles.mark(&whole(w as u16, h as u16));
        let b3 = tiles.next_batch(&frame3, w * 4, 4, 3, 64 * 1024 * 1024, false, &[]).unwrap();
        browser.apply_batch(&b3);
        browser.assert_matches_rgba(&frame3);

        let mut frame4 = frame2.clone();
        for y in 120..340 {
            for x in 124..444 {
                let src = (y * w + (x - 24)) * 4;
                let dst = (y * w + x) * 4;
                frame4[dst..dst + 4].copy_from_slice(&frame3[src..src + 4]);
            }
        }
        tiles.mark(&InclusiveRectangle { left: 100, top: 120, right: 444, bottom: 340 });
        let b4 = tiles.next_batch(&frame4, w * 4, 4, 4, 64 * 1024 * 1024, false, &[]).unwrap();
        let ops4 = tiles_of(&b4);
        assert_eq!(ops4[0].2, FMT_COPY, "horizontal window drag must emit FMT_COPY first");
        browser.apply_batch(&b4);
        browser.assert_matches_rgba(&frame4);
    }

    #[test]
    fn frozen_frame_never_tears_or_starves_under_slow_budget() {
        let (w, h) = (768usize, 512usize);
        let make_frame = |tag: u8| {
            let mut f = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let p = (y * w + x) * 4;
                    let ink = ((x * 13 + y * 7 + usize::from(tag) * 31) % 19) < 5;
                    let c = if ink { [tag.wrapping_mul(40), 20, 200u8.wrapping_sub(tag * 30), 255] } else { [245, 245, 245, 255] };
                    f[p..p + 4].copy_from_slice(&c);
                }
            }
            f
        };
        let f1 = make_frame(1);
        let f2 = make_frame(2);
        let mut tiles = Tiles::new(w as u16, h as u16, f1.len(), false);
        tiles.set_lossless_link(true); // force lossless so exact match holds immediately
        let mut browser = VirtualBrowser::new(w, h);

        // Start Frame 1 with a tiny budget (1500 B) so it spans multiple batches.
        let mut live = f1.clone();
        tiles.mark(&whole(w as u16, h as u16));
        let b1 = tiles.next_batch(&live, w * 4, 4, 1, 1500, false, &[]).unwrap();
        assert_eq!(b1[7] & BATCH_FLAG_PRESENT, 0, "first partial batch must not present");
        assert!(tiles.is_frozen(), "multi-batch frame must freeze");
        browser.apply_batch(&b1);

        // Overwrite live framebuffer with Frame 2 mid-sweep AND sleep >110ms (past old MAX_UNPRESENTED).
        live.copy_from_slice(&f2);
        tiles.mark(&whole(w as u16, h as u16));
        std::thread::sleep(std::time::Duration::from_millis(115));

        // Drain the rest of Frame 1: must NOT present mid-sweep, must present exact Frame 1 at the end.
        let mut seq = 2u32;
        let mut presented_f1 = false;
        for _ in 0..32 {
            let b = tiles.next_batch(&live, w * 4, 4, seq, 1500, false, &[]).unwrap();
            seq += 1;
            browser.apply_batch(&b);
            if b[7] & BATCH_FLAG_PRESENT != 0 {
                presented_f1 = true;
                browser.assert_matches_rgba(&f1);
                break;
            }
        }
        assert!(presented_f1, "frozen Frame 1 must finish and present without starving");
        assert!(!tiles.is_frozen(), "freeze must clear after Frame 1 presents");
        assert!(tiles.has_dirty(), "Frame 2 pending dirty marks must be preserved");

        // Now drain Frame 2: must present exact Frame 2.
        let mut presented_f2 = false;
        for _ in 0..32 {
            let b = tiles.next_batch(&live, w * 4, 4, seq, 1500, false, &[]).unwrap();
            seq += 1;
            browser.apply_batch(&b);
            if b[7] & BATCH_FLAG_PRESENT != 0 {
                presented_f2 = true;
                browser.assert_matches_rgba(&f2);
                break;
            }
        }
        assert!(presented_f2, "Frame 2 must finish and present whole");
    }

    #[test]
    fn tile_cache_keys_are_randomized_per_session() {
        let c1 = TileCache::new(16);
        let c2 = TileCache::new(16);
        let mut rgb = vec![0x55u8; 16 * 16 * 3];
        let k1 = TileCache::key_rgb(c1.keys, 16, 16, &rgb);
        let k2 = TileCache::key_rgb(c2.keys, 16, 16, &rgb);
        assert_ne!(k1, k2, "separate sessions must use independent random tile hash keys");
        assert_eq!(k1, TileCache::key_rgb(c1.keys, 16, 16, &rgb));
        rgb[0] ^= 1;
        assert_ne!(k1, TileCache::key_rgb(c1.keys, 16, 16, &rgb), "single-bit change must alter key");
    }
}

#[cfg(test)]
#[path = "tiles_sim.rs"]
mod tiles_sim;
