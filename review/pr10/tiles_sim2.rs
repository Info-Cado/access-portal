// Review harness for PR 10, second round (not part of the PR). Closed loop:
// the real Tiles code here, the page's real tile and motion code in Node
// (page_driver.js), talking over pipes, so "bad" acks trigger the real repair.
// Include into the PR's src/tiles.rs:
//   #[cfg(test)] #[path = "/absolute/path/to/review/pr10/tiles_sim2.rs"] mod review_sim2;
// Run: PAGE_DRIVER=/abs/page_driver.js SESSION_HTML=/abs/src/session.html \
//      cargo test --release --lib review2_ -- --nocapture --test-threads=4
use super::*;
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

enum Msg {
    Ack { n: u32, bad: bool },
    Sync { vis: String, diff: String },
}

struct Driver {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Receiver<Msg>,
    model: Option<(PageModel, std::sync::mpsc::Sender<Msg>)>,
}

/// In-process page model with the page's semantics (ordered, synchronous):
/// offscreen surface, visible canvas, cache, copies, video blocks, repair.
struct PageModel {
    w: usize,
    h: usize,
    surf: Vec<u8>,
    vis: Vec<u8>,
    cache: HashMap<u16, (usize, usize, Vec<u8>)>,
    blocks: HashMap<u16, (usize, usize)>,
    presented: bool,
}

impl PageModel {
    fn blit(&mut self, x: usize, y: usize, w: usize, h: usize, px: &[u8]) {
        for r in 0..h {
            if y + r >= self.h { break; }
            let cw = w.min(self.w.saturating_sub(x));
            let d = ((y + r) * self.w + x) * 3;
            self.surf[d..d + cw * 3].copy_from_slice(&px[r * w * 3..r * w * 3 + cw * 3]);
        }
    }
    fn handle(&mut self, kind: u8, body: &[u8], tx: &std::sync::mpsc::Sender<Msg>) {
        let g = |i: usize| u16::from_le_bytes([body[i], body[i + 1]]) as usize;
        match kind {
            6 => { self.w = g(0); self.h = g(2); self.surf = vec![0; self.w * self.h * 3]; self.vis = self.surf.clone(); self.cache.clear(); }
            3 => { self.blocks.insert(g(0) as u16, (g(4), g(6))); }
            5 => { self.blocks.remove(&(g(0) as u16)); }
            4 => {
                let b = u16::from(body[1]);
                if let Some(&(x, y)) = self.blocks.get(&b) {
                    let (w, h) = (g(12), g(14));
                    let px = body[16..].to_vec();
                    self.blit(x, y, w, h, &px);
                    if self.presented { self.vis.copy_from_slice(&self.surf); }
                }
            }
            1 => {
                let seq = u32::from_le_bytes(body[1..5].try_into().unwrap());
                let count = g(5);
                let flags = body[7];
                let mut off = 8;
                for _ in 0..count {
                    let (x, y, fmt) = (g(off), g(off + 2), body[off + 4]);
                    let len = u32::from_le_bytes(body[off + 5..off + 9].try_into().unwrap()) as usize;
                    let d = &body[off + 9..off + 9 + len];
                    off += 9 + len;
                    let gd = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]) as usize;
                    let img = match fmt {
                        FMT_PNG | FMT_JPEG => Some((gd(0), gd(2), d[4..].to_vec())),
                        FMT_PNG_STORE => {
                            let i = (gd(2), gd(4), d[6..].to_vec());
                            self.cache.insert(gd(0) as u16, i.clone());
                            Some(i)
                        }
                        FMT_CACHE_HIT => self.cache.get(&(gd(0) as u16)).cloned(),
                        FMT_SOLID => Some((gd(0), gd(2), d[4..7].repeat(gd(0) * gd(2)))),
                        FMT_COPY => {
                            let (sx, sy, w, h) = (gd(0), gd(2), gd(4), gd(6));
                            let mut t = Vec::with_capacity(w * h * 3);
                            for r in 0..h {
                                let s = ((sy + r) * self.w + sx) * 3;
                                t.extend_from_slice(&self.surf[s..s + w * 3]);
                            }
                            Some((w, h, t))
                        }
                        f => panic!("fmt {f}"),
                    };
                    if let Some((w, h, px)) = img {
                        // a crisp tile inside a decoding block stops that decoder (tilePaintedAt)
                        let hit: Vec<u16> = self.blocks.iter().filter(|(_, &(bx, by))| x < bx + 256 && x + w > bx && y < by + 256 && y + h > by).map(|(b, _)| *b).collect();
                        for b in hit { self.blocks.remove(&b); }
                        self.blit(x, y, w, h, &px);
                    }
                }
                if flags & BATCH_FLAG_PRESENT != 0 {
                    self.presented = true;
                    self.vis.copy_from_slice(&self.surf);
                }
                let _ = tx.send(Msg::Ack { n: seq, bad: false });
            }
            2 => {
                let mut first = None;
                let mut n = 0;
                for i in 0..self.w * self.h {
                    if body[i * 3..i * 3 + 3] != self.vis[i * 3..i * 3 + 3] {
                        n += 1;
                        first.get_or_insert(i);
                    }
                }
                let vis = hex::encode(Sha256::digest(&self.vis));
                let diff = match first {
                    Some(i) => format!("{{\"px\":{n},\"x\":{},\"y\":{},\"page\":{:?},\"want\":{:?}}}", i % self.w, i / self.w, &self.vis[i * 3..i * 3 + 3], &body[i * 3..i * 3 + 3]),
                    None => "null".into(),
                };
                let _ = tx.send(Msg::Sync { vis, diff });
            }
            _ => {}
        }
    }
}

impl Driver {
    fn start(fail_every: u32, seed: u64) -> Option<Self> {
        let drv = std::env::var("PAGE_DRIVER").ok()?;
        let html = std::env::var("SESSION_HTML").ok()?;
        let mut child = Command::new("node")
            .args([drv, html, fail_every.to_string(), (seed + 1).to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("node");
        let stdin = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let m = match v["t"].as_str() {
                    Some("ack") => Msg::Ack { n: v["n"].as_u64().unwrap() as u32, bad: v["bad"].as_u64().unwrap_or(0) != 0 },
                    Some("sync") => Msg::Sync { vis: v["vis"].as_str().unwrap().to_string(), diff: v["diff"].to_string() },
                    _ => continue,
                };
                if tx.send(m).is_err() {
                    break;
                }
            }
        });
        Some(Self { child: Some(child), stdin: Some(stdin), rx, model: None })
    }
    fn model() -> Self {
        let (tx, rx) = channel();
        let m = PageModel { w: 0, h: 0, surf: vec![], vis: vec![], cache: HashMap::new(), blocks: HashMap::new(), presented: false };
        Self { child: None, stdin: None, rx, model: Some((m, tx)) }
    }
    fn put(&mut self, kind: u8, body: &[u8]) {
        let mut v = vec![kind];
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(body);
        if let Some((m, tx)) = self.model.as_mut() {
            m.handle(kind, body, tx);
            return;
        }
        self.stdin.as_mut().unwrap().write_all(&v).unwrap();
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(c) = self.child.as_mut() { let _ = c.kill(); }
    }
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
            return (u16::from_be_bytes([d[i + 7], d[i + 8]]) as usize, u16::from_be_bytes([d[i + 5], d[i + 6]]) as usize);
        }
        i += 2 + u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
    }
    panic!("no SOF");
}

fn raw(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + rgb.len());
    v.extend_from_slice(&(w as u16).to_le_bytes());
    v.extend_from_slice(&(h as u16).to_le_bytes());
    v.extend_from_slice(rgb);
    v
}

/// "Close but not exact" pixels of the screen, for JPEG and video.
fn lossy_of(truth: &[u8], fw: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(w * h * 3);
    for r in 0..h {
        for c in 0..w {
            let s = ((y + r) * fw + x + c) * 4;
            v.extend_from_slice(&[truth[s] ^ 1, truth[s + 1] ^ 1, truth[s + 2] ^ 1]);
        }
    }
    v
}

/// Turn a server batch into the driver's format (images as raw RGB). Also counts formats.
fn transcode(batch: &[u8], truth: &[u8], fw: usize, fmts: &mut [usize; 8]) -> Vec<u8> {
    let count = u16::from_le_bytes([batch[5], batch[6]]) as usize;
    let mut out = batch[..8].to_vec();
    let mut off = 8;
    for _ in 0..count {
        let x = u16::from_le_bytes([batch[off], batch[off + 1]]) as usize;
        let y = u16::from_le_bytes([batch[off + 2], batch[off + 3]]) as usize;
        let fmt = batch[off + 4];
        let len = u32::from_le_bytes(batch[off + 5..off + 9].try_into().unwrap()) as usize;
        let data = &batch[off + 9..off + 9 + len];
        off += 9 + len;
        fmts[usize::from(fmt).min(7)] += 1;
        let payload = match fmt {
            FMT_PNG => {
                let (w, h, b) = png_rgb(data);
                raw(w, h, &b)
            }
            FMT_JPEG => {
                let (w, h) = jpeg_dims(data);
                raw(w, h, &lossy_of(truth, fw, x, y, w, h))
            }
            FMT_PNG_STORE => {
                let (w, h, b) = png_rgb(&data[2..]);
                let mut p = data[..2].to_vec();
                p.extend_from_slice(&raw(w, h, &b));
                p
            }
            _ => data.to_vec(),
        };
        out.extend_from_slice(&(x as u16).to_le_bytes());
        out.extend_from_slice(&(y as u16).to_le_bytes());
        out.push(fmt);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
    }
    out
}

fn copies_of(batch: &[u8]) -> Vec<[u16; 6]> {
    let count = u16::from_le_bytes([batch[5], batch[6]]) as usize;
    let (mut off, mut v) = (8, Vec::new());
    for _ in 0..count {
        let g = |i: usize| u16::from_le_bytes([batch[i], batch[i + 1]]);
        let len = u32::from_le_bytes(batch[off + 5..off + 9].try_into().unwrap()) as usize;
        if batch[off + 4] == FMT_COPY {
            v.push([g(off), g(off + 2), g(off + 9), g(off + 11), g(off + 13), g(off + 15)]);
        }
        off += 9 + len;
    }
    v
}

fn rect_fill(frame: &mut [u8], w: usize, x: usize, y: usize, rw: usize, rh: usize, mut f: impl FnMut(usize, usize) -> [u8; 3]) {
    for r in y..y + rh {
        for c in x..x + rw {
            let p = (r * w + c) * 4;
            frame[p..p + 3].copy_from_slice(&f(c, r));
        }
    }
}

fn rect(x: usize, y: usize, w: usize, h: usize) -> InclusiveRectangle {
    InclusiveRectangle { left: x as u16, top: y as u16, right: (x + w - 1) as u16, bottom: (y + h - 1) as u16 }
}

/// Text-like content, some of it with many colours (ClearType-like fringes).
fn text_px(c: usize, r: usize, k: usize) -> [u8; 3] {
    let ink = (r % 14 < 9) && ((c * (7 + k % 5) + r * 3 + k) % 11 < 4);
    if !ink {
        [255, 255 - (k % 3) as u8 * 8, 255]
    } else if k % 2 == 0 {
        [20, 20, 20]
    } else {
        [((c * 37 + r) % 160) as u8, ((c * 11 + k) % 140) as u8, ((r * 7 + c) % 170) as u8]
    }
}

#[derive(Default, Debug)]
struct Out {
    steps: usize,
    checks: usize,
    bad_checks: usize,
    first_bad: Option<usize>,
    batches: usize,
    repairs: usize,
    fmts: [usize; 8],
    video_blocks: usize,
}

struct Sim {
    w: usize,
    h: usize,
    frame: Vec<u8>,
    tiles: Tiles,
    drv: Driver,
    seq: u32,
    acked: u32,
    in_flight: u32,
    video: Vec<(u16, InclusiveRectangle, u32)>, // block, rect, next packet seq
    next_block: u16,
    out: Out,
    last_ops: std::collections::VecDeque<String>,
    /// REVIEW_WD=1: model rdp.rs StallWatchdog and an unreliable answer path:
    /// acks are lost (5 %), repeated (5 %), and at random moments the server
    /// clears in_flight and calls reset_cache_and_repaint while batches are
    /// still unprocessed on the page (late acks for them come back afterwards).
    wd: Option<StdRng>,
}

impl Sim {
    fn note(&mut self, s: String) {
        self.last_ops.push_back(s);
        if self.last_ops.len() > 12 { self.last_ops.pop_front(); }
    }
    fn pump(&mut self, block: bool) {
        loop {
            let m = if block {
                let wait = if self.wd.is_some() { Duration::from_millis(400) } else { Duration::from_secs(20) };
                match self.drv.rx.recv_timeout(wait) {
                    Ok(m) => m,
                    Err(_) if self.wd.is_some() => {
                        // lost acks: the watchdog fires
                        self.watchdog();
                        return;
                    }
                    Err(_) => panic!("page stopped answering (seq {} acked {})", self.seq, self.acked),
                }
            } else {
                match self.drv.rx.try_recv() {
                    Ok(m) => m,
                    Err(_) => return,
                }
            };
            if let Msg::Ack { n, bad } = m {
                let times = match self.wd.as_mut() {
                    Some(r) => {
                        let x: f64 = r.gen();
                        if !bad && x < 0.05 { 0 } else if x > 0.95 { 2 } else { 1 } // lost / repeated
                    }
                    None => 1,
                };
                for _ in 0..times {
                    if bad {
                        self.out.repairs += 1;
                        self.tiles.reset_cache_and_repaint();
                        // c315c0b: a bad ack also clears in_flight
                        if self.wd.is_some() {
                            self.acked = self.seq;
                        }
                    }
                    if n <= self.seq && n > self.acked {
                        self.acked = n;
                    }
                    self.in_flight = self.seq - self.acked;
                }
            }
            if block {
                return;
            }
        }
    }

    fn watchdog(&mut self) {
        self.out.repairs += 1;
        self.note(format!("watchdog at seq {}", self.seq));
        self.acked = self.seq;
        self.in_flight = 0;
        self.tiles.reset_cache_and_repaint();
    }

    /// What rdp.rs send_pending! does: video packets for active blocks, then
    /// tile batches while fewer than MAX_IN_FLIGHT are unacknowledged.
    fn flush(&mut self, max: usize, still: bool) {
        self.pump(false);
        for (b, r, s) in self.video.iter_mut() {
            let (x, y) = (usize::from(r.left), usize::from(r.top));
            let (w, h) = (usize::from(r.right) - x + 1, usize::from(r.bottom) - y + 1);
            let data = raw(w, h, &lossy_of(&self.frame, self.w, x, y, w, h));
            let mut p = vec![3, *b as u8, 0, u8::from(*s == 0)];
            p.extend_from_slice(&s.to_le_bytes());
            p.extend_from_slice(&(data.len() as u32).to_le_bytes());
            p.extend_from_slice(&data);
            *s += 1;
            self.drv.put(4, &p);
        }
        let skip: Vec<InclusiveRectangle> = self.video.iter().map(|v| v.1.clone()).collect();
        for _ in 0..max {
            self.pump(false);
            if self.wd.as_mut().is_some_and(|r| r.gen_bool(0.02)) {
                self.watchdog();
            }
            let t = &self.tiles;
            let refine = still && !t.has_dirty() && !t.needs_present() && t.has_lossy() && self.in_flight == 0;
            if self.in_flight >= 4 || !(t.has_dirty() || t.needs_present() || refine) {
                break;
            }
            let budget = if refine { 128 * 1024 } else { 256 * 1024 };
            if let Some(b) = self.tiles.next_batch(&self.frame, self.w * 4, 4, self.seq + 1, budget, refine, &skip) {
                self.seq += 1;
                self.in_flight += 1;
                self.out.batches += 1;
                let mut f0 = self.out.fmts;
                let tb = transcode(&b, &self.frame, self.w, &mut self.out.fmts);
                for (a, c) in f0.iter_mut().zip(self.out.fmts.iter()) { *a = c - *a; }
                let desc = format!("batch {} flags {} fmts {:?} copy {:?}", self.seq, b[7], &f0[..6], copies_of(&b));
                self.note(desc);
                self.drv.put(1, &tb);
            }
        }
    }

    fn stop_video(&mut self, i: usize) {
        let (b, r, _) = self.video.remove(i);
        self.note(format!("vstop {b} {:?}", (r.left, r.top)));
        self.tiles.invalidate(&r);
        self.drv.put(5, &b.to_le_bytes());
    }

    fn check(&mut self, step: usize) {
        while !self.video.is_empty() {
            self.stop_video(0);
        }
        let mut guard = 0;
        loop {
            self.flush(8, true);
            let t = &self.tiles;
            if self.in_flight == 0 && !t.has_dirty() && !t.needs_present() && !t.has_lossy() {
                // a repair request may still be on its way
                std::thread::sleep(Duration::from_millis(5));
                self.pump(false);
                let t = &self.tiles;
                if self.in_flight == 0 && !t.has_dirty() && !t.needs_present() && !t.has_lossy() {
                    break;
                }
                continue;
            }
            if self.in_flight > 0 {
                self.pump(true);
            }
            guard += 1;
            assert!(guard < 20_000, "never settles");
        }
        let rgb: Vec<u8> = self.frame.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        self.drv.put(2, &rgb);
        let (vis, diff) = loop {
            match self.drv.rx.recv_timeout(Duration::from_secs(20)).expect("sync") {
                Msg::Sync { vis, diff } => break (vis, diff),
                Msg::Ack { bad: true, n } => {
                    // a late repair request: handle it and check again
                    self.out.repairs += 1;
                    self.tiles.reset_cache_and_repaint();
                    if n > self.acked { self.acked = n; }
                    self.in_flight = self.seq - self.acked;
                    let _ = n;
                }
                Msg::Ack { n, .. } => {
                    if n > self.acked { self.acked = n; }
                    self.in_flight = self.seq - self.acked;
                }
            }
        };
        let truth = hex::encode(Sha256::digest(&rgb));
        self.out.checks += 1;
        if vis != truth {
            // maybe a repair was requested at the very end; settle once more
            let d: serde_json::Value = serde_json::from_str(&diff).unwrap();
            let (x, y) = (d["x"].as_u64().unwrap_or(0) as usize, d["y"].as_u64().unwrap_or(0) as usize);
            let p = (y * self.w + x) * 4;
            let idx = (y / TILE) * self.tiles.cols + x / TILE;
            eprintln!("step {step}: page differs: {diff}; server shadow there {:?}, tile dirty {} lossy {} force {}; last ops {:?}",
                &self.tiles.shadow[p..p + 3], self.tiles.dirty[idx], self.tiles.lossy[idx], self.tiles.force[idx], self.last_ops);
            self.out.bad_checks += 1;
            self.out.first_bad.get_or_insert(step);
        }
    }
}

fn run2(seed: u64, lan: bool, steps: usize, fail_every: u32) -> Option<Out> {
    let drv = Driver::start(fail_every, seed)?;
    Some(run_with(drv, seed, lan, steps))
}

fn run_with(drv: Driver, seed: u64, lan: bool, steps: usize) -> Out {
    let (w, h) = (900usize, 640usize);
    let mut rng = StdRng::seed_from_u64(seed + seed_base2());
    let frame = vec![255u8; w * h * 4];
    let mut sim = Sim {
        w, h,
        tiles: Tiles::new(w as u16, h as u16, frame.len(), lan),
        frame, drv, seq: 0, acked: 0, in_flight: 0, video: Vec::new(), next_block: 0, out: Out::default(), last_ops: Default::default(),
        wd: std::env::var("REVIEW_WD").ok().map(|_| StdRng::seed_from_u64(seed ^ 0x5eed)),
    };
    sim.drv.put(6, &[(w as u16).to_le_bytes(), (h as u16).to_le_bytes()].concat());
    sim.tiles.mark(&rect(0, 0, w, h));
    let saved: Vec<Vec<u8>> = (0..3)
        .map(|k| {
            let mut f = vec![255u8; w * h * 4];
            rect_fill(&mut f, w, 0, 0, w, h, |c, r| text_px(c, r, k));
            f
        })
        .collect();
    let palette = [[255u8, 255, 255], [20, 20, 20], [0, 120, 215], [240, 240, 240], [200, 30, 30]];
    for step in 0..steps {
        sim.out.steps += 1;
        // Link speed may change at any moment, also in the middle of a frame.
        if rng.gen_bool(0.05) {
            sim.tiles.set_lossless_link(lan && rng.gen_bool(0.5));
            sim.tiles.set_slow_link(!lan && rng.gen_bool(0.5));
        }
        let x = rng.gen_range(0..w - 1);
        let y = rng.gen_range(0..h - 1);
        let rw = rng.gen_range(1..=(w - x).min(420));
        let rh = rng.gen_range(1..=(h - y).min(420));
        let mut dirty = vec![rect(x, y, rw, rh)];
        let op = rng.gen_range(0..10);
        sim.note(format!("step {step} op {op}"));
        match op {
            0 => {
                let c = palette[rng.gen_range(0..5)];
                rect_fill(&mut sim.frame, w, x, y, rw, rh, |_, _| c);
            }
            1 => {
                let k = rng.gen_range(0..9);
                rect_fill(&mut sim.frame, w, x, y, rw, rh, |c, r| text_px(c, r, k));
            }
            2 => {
                let s: u32 = rng.gen();
                rect_fill(&mut sim.frame, w, x, y, rw, rh, |c, r| {
                    let v = (c as u32).wrapping_mul(2654435761) ^ (r as u32).wrapping_mul(40503) ^ s;
                    [(v >> 3) as u8, (v >> 11) as u8, (v >> 19) as u8]
                });
            }
            3 => {
                let src = &saved[rng.gen_range(0..3)];
                let (x, y, rw, rh) = if rng.gen_bool(0.4) { (0, 0, w, h) } else { (x, y, rw, rh) };
                for r in y..y + rh {
                    let p = (r * w + x) * 4;
                    sim.frame[p..p + rw * 4].copy_from_slice(&src[p..p + rw * 4]);
                }
                dirty = vec![rect(x, y, rw, rh)];
            }
            4 | 5 => {
                // Scroll: a region moves up or down by dy (overlapping source and
                // target), new rows come in at the edge.
                let (sx, sy) = (rng.gen_range(0..w / 3), rng.gen_range(0..h / 3));
                let (sw, sh) = (rng.gen_range(200..=w - sx), rng.gen_range(150..=h - sy));
                let dy = rng.gen_range(1..sh / 2) as isize * if rng.gen_bool(0.5) { 1 } else { -1 };
                let old = sim.frame.clone();
                for r in 0..sh {
                    let from = r as isize - dy;
                    let p = ((sy + r) * w + sx) * 4;
                    if from >= 0 && (from as usize) < sh {
                        let q = ((sy + from as usize) * w + sx) * 4;
                        sim.frame[p..p + sw * 4].copy_from_slice(&old[q..q + sw * 4]);
                    } else {
                        let k = rng.gen_range(0..9);
                        for c in 0..sw {
                            let px = text_px(sx + c, sy + r + step, k);
                            sim.frame[p + c * 4..p + c * 4 + 3].copy_from_slice(&px);
                        }
                    }
                }
                dirty = vec![rect(sx, sy, sw, sh)];
            }
            6 | 7 => {
                // Window drag: a rectangle moves by (dx, dy); what it uncovers is
                // repainted from a saved screen. Source may be lossy or video.
                let (ww, wh) = (rng.gen_range(80..400), rng.gen_range(80..300));
                let (wx, wy) = (rng.gen_range(0..w - ww), rng.gen_range(0..h - wh));
                let dx = rng.gen_range(-60..=60isize);
                let dy = rng.gen_range(-40..=40isize);
                let nx = (wx as isize + dx).clamp(0, (w - ww) as isize) as usize;
                let ny = (wy as isize + dy).clamp(0, (h - wh) as isize) as usize;
                let old = sim.frame.clone();
                let bg = &saved[rng.gen_range(0..3)];
                for r in wy..wy + wh {
                    let p = (r * w + wx) * 4;
                    sim.frame[p..p + ww * 4].copy_from_slice(&bg[p..p + ww * 4]);
                }
                for r in 0..wh {
                    let s = ((wy + r) * w + wx) * 4;
                    let d = ((ny + r) * w + nx) * 4;
                    sim.frame[d..d + ww * 4].copy_from_slice(&old[s..s + ww * 4]);
                }
                let (ux, uy) = (wx.min(nx), wy.min(ny));
                dirty = vec![rect(ux, uy, wx.max(nx) + ww - ux, wy.max(ny) + wh - uy)];
            }
            8 => {} // a mark without a change
            _ => {
                let c = palette[rng.gen_range(0..5)];
                rect_fill(&mut sim.frame, w, x, y, rw.min(3), rh.min(20), |_, _| c);
            }
        }
        // A Windows frame may be marked in pieces; with frame markers the portal
        // waits for the end (or 80 ms) before flushing: random flush points model
        // both closed and never-closed frames.
        for d in &dirty {
            if rng.gen_bool(0.2) && usize::from(d.bottom - d.top) > 4 {
                let mid = d.top + (d.bottom - d.top) / 2;
                sim.tiles.mark(&InclusiveRectangle { bottom: mid, ..d.clone() });
                if rng.gen_bool(0.5) {
                    sim.flush(1, false); // flush in the middle of the frame (marker timeout)
                }
                sim.tiles.mark(&InclusiveRectangle { top: mid + 1, ..d.clone() });
            } else {
                sim.tiles.mark(d);
            }
        }
        // Motion blocks start and stop (tile aligned).
        if rng.gen_bool(0.04) && sim.video.len() < 2 && std::env::var("REVIEW_NO_VIDEO").is_err() {
            let (tx, ty) = (rng.gen_range(0..w / 256), rng.gen_range(0..h / 256));
            let r = rect(tx * 256, ty * 256, 256.min(w - tx * 256), 256.min(h - ty * 256));
            if !sim.video.iter().any(|v| v.1 == r) {
                let b = sim.next_block;
                sim.next_block = (sim.next_block + 1) % 200;
                sim.drv.put(3, &[b, 0, r.left, r.top, r.right - r.left + 1, r.bottom - r.top + 1].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
                sim.note(format!("vstart {b} {:?}", (r.left, r.top)));
                sim.video.push((b, r, 0));
                sim.out.video_blocks += 1;
            }
        }
        if !sim.video.is_empty() && rng.gen_bool(0.08) {
            let i = rng.gen_range(0..sim.video.len());
            sim.stop_video(i);
        }
        let n = rng.gen_range(0..3);
        sim.flush(n, rng.gen_bool(0.2));
        if rng.gen_bool(0.06) || step + 1 == steps {
            sim.check(step);
        }
    }
    sim.out
}

/// Same scenario with the in-process page model: deterministic, reproducible.
#[test]
fn review2_model() {
    let s = steps2();
    let mut bad = 0;
    for seed in 1..=8u64 {
        let o = run_with(Driver::model(), seed, seed % 2 == 1, s);
        eprintln!("model seed {seed}: {o:?}");
        bad += o.bad_checks;
    }
    assert_eq!(bad, 0);
}

fn report(name: &str, runs: &[(u64, bool, usize, u32)]) -> usize {
    let mut bad = 0;
    let only: Option<u64> = std::env::var("SIM2_ONLY").ok().and_then(|v| v.parse().ok());
    for &(seed, lan, steps, fail) in runs {
        if only.is_some_and(|o| o != seed) {
            continue;
        }
        let Some(o) = run2(seed, lan, steps, fail) else {
            eprintln!("{name}: PAGE_DRIVER/SESSION_HTML not set, skipped");
            return 0;
        };
        eprintln!("{name} seed {seed} lan={lan} fail=1/{fail}: {o:?}");
        bad += o.bad_checks;
    }
    bad
}

/// Shift every seed (REVIEW_SEED_BASE), to run new cases rather than the same ones.
fn seed_base2() -> u64 {
    std::env::var("REVIEW_SEED_BASE").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn steps2() -> usize {
    std::env::var("SIM2_STEPS").ok().and_then(|v| v.parse().ok()).unwrap_or(1500)
}

#[test]
fn review2_closed_loop() {
    let s = steps2();
    let bad = report("closed-loop", &[(1, true, s, 0), (2, false, s, 0), (3, true, s, 0), (4, false, s, 0)]);
    assert_eq!(bad, 0, "visible canvas differs from the screen at a still point");
}

#[test]
fn review2_decode_failures() {
    let s = steps2();
    let bad = report("decode-failures", &[(11, true, s, 300), (12, false, s, 300), (13, false, s, 60)]);
    assert_eq!(bad, 0, "a failed decode left wrong pixels after repair");
}

/// Minimal page model (PNG, store, hit, solid) for deterministic cases.
fn apply_simple(surf: &mut [u8], fw: usize, cache: &mut HashMap<u16, (usize, usize, Vec<u8>)>, batch: &[u8]) {
    let count = u16::from_le_bytes([batch[5], batch[6]]) as usize;
    let mut off = 8;
    for _ in 0..count {
        let x = u16::from_le_bytes([batch[off], batch[off + 1]]) as usize;
        let y = u16::from_le_bytes([batch[off + 2], batch[off + 3]]) as usize;
        let fmt = batch[off + 4];
        let len = u32::from_le_bytes(batch[off + 5..off + 9].try_into().unwrap()) as usize;
        let data = &batch[off + 9..off + 9 + len];
        off += 9 + len;
        let img = match fmt {
            FMT_PNG => Some(png_rgb(data)),
            FMT_PNG_STORE => {
                let i = png_rgb(&data[2..]);
                cache.insert(u16::from_le_bytes([data[0], data[1]]), i.clone());
                Some(i)
            }
            FMT_CACHE_HIT => cache.get(&u16::from_le_bytes([data[0], data[1]])).cloned(),
            FMT_SOLID => {
                let (w, h) = (u16::from_le_bytes([data[0], data[1]]) as usize, u16::from_le_bytes([data[2], data[3]]) as usize);
                Some((w, h, data[4..7].repeat(w * h)))
            }
            FMT_COPY => {
                let g = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]) as usize;
                let (sx, sy, w, h) = (g(0), g(2), g(4), g(6));
                let mut t = Vec::with_capacity(w * h * 3);
                for r in 0..h {
                    let s = ((sy + r) * fw + sx) * 3;
                    t.extend_from_slice(&surf[s..s + w * 3]);
                }
                Some((w, h, t))
            }
            f => panic!("fmt {f} not modelled here"),
        };
        if let Some((w, h, px)) = img {
            for r in 0..h {
                let d = ((y + r) * fw + x) * 3;
                surf[d..d + w * 3].copy_from_slice(&px[r * w * 3..(r + 1) * w * 3]);
            }
        }
    }
}

/// The cache is full; in one batch an earlier tile is stored (evicting the
/// oldest slot) and a later tile is a hit on that same oldest slot, looked up
/// by the worker before the eviction.
#[test]
fn review2_cache_evict_in_wave() {
    let (w, h) = (1024usize, 256usize);
    let mut frame = vec![255u8; w * h * 4];
    for lan in [true, false] {
        let mut tiles = Tiles::new(w as u16, h as u16, frame.len(), lan);
        let mut surf = vec![0u8; w * h * 3];
        let mut cache = HashMap::new();
        let content = |frame: &mut Vec<u8>, tx: usize, k: usize| {
            rect_fill(frame, w, tx * 256, 0, 256, 256, |c, r| text_px(c - tx * 256 + k * 3, r + k, k));
        };
        let mut seq = 1;
        let mut send = |tiles: &mut Tiles, frame: &Vec<u8>, surf: &mut Vec<u8>, cache: &mut HashMap<u16, (usize, usize, Vec<u8>)>| {
            tiles.mark(&rect(0, 0, w, h));
            while let Some(b) = tiles.next_batch(frame, w * 4, 4, seq, 64 << 20, false, &[]) {
                seq += 1;
                apply_simple(surf, w, cache, &b);
            }
        };
        send(&mut tiles, &frame, &mut surf, &mut cache);
        // 192 different contents through tile 0: slot i holds content i.
        for k in 0..TILE_CACHE_SLOTS {
            content(&mut frame, 0, k);
            send(&mut tiles, &frame, &mut surf, &mut cache);
        }
        // One frame: tile 0 new (stored, evicts slot 0), tile 1 shows content 0 (slot 0).
        content(&mut frame, 0, 999);
        content(&mut frame, 1, 0);
        send(&mut tiles, &frame, &mut surf, &mut cache);
        let bad = surf.chunks_exact(3).zip(frame.chunks_exact(4)).filter(|(a, b)| a[..] != b[..3]).count();
        eprintln!("cache eviction in one batch (lan={lan}): {bad} wrong pixels, tiles dirty={}", tiles.has_dirty());
        assert_eq!(bad, 0, "a cache hit drew the bitmap that an earlier tile of the same batch had just stored");
    }
}
