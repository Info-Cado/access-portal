// Review harness for PR 10, second round (not part of the PR): the tiles module
// of origin/main, of 45a608c and of a423d84 side by side, on synthetic screens
// that look like an accounting program (title bar, menus, toolbar, tree, grid
// with ClearType-like text). Bytes per event, a slow-link timing model, CPU.
// Include into a423d84's src/tiles.rs (scratch copy only), next to copies of
// the older modules:
//   #[cfg(test)] #[path = "/abs/tiles_main.rs"] mod tiles_main;   // git show origin/main:src/tiles.rs
//   #[cfg(test)] #[path = "/abs/tiles_v1.rs"] mod tiles_v1;       // git show 45a608c:src/tiles.rs
//   #[cfg(test)] #[path = "/abs/review/pr10/compare_sim.rs"] mod review_cmp;
// Run: cargo test --release --lib review_cmp -- --nocapture --test-threads=1
use ironrdp_pdu::geometry::InclusiveRectangle;
use std::time::Instant;

pub trait Engine {
    fn mark(&mut self, r: &InclusiveRectangle);
    fn next(&mut self, f: &[u8], stride: usize, seq: u32, budget: usize, refine: bool) -> Option<Vec<u8>>;
    fn dirty_or_present(&self) -> bool;
    fn lossy(&self) -> bool;
}

macro_rules! engine {
    ($t:ty, $np:expr) => {
        impl Engine for $t {
            fn mark(&mut self, r: &InclusiveRectangle) {
                <$t>::mark(self, r)
            }
            fn next(&mut self, f: &[u8], stride: usize, seq: u32, budget: usize, refine: bool) -> Option<Vec<u8>> {
                self.next_batch(f, stride, 4, seq, budget, refine, &[])
            }
            fn dirty_or_present(&self) -> bool {
                let np: fn(&$t) -> bool = $np;
                self.has_dirty() || np(self)
            }
            fn lossy(&self) -> bool {
                self.has_lossy()
            }
        }
    };
}
engine!(super::tiles_main::Tiles, |_| false);
engine!(super::tiles_v1::Tiles, |_| false);
engine!(super::Tiles, |t| t.needs_present());

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Ver {
    Main,
    V1,
    New,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Link {
    Lan,
    /// internet with this many bytes per second (new code picks slow mode < 2 Mbit/s)
    Wan(f64),
}

fn make(ver: Ver, w: usize, h: usize, link: Link) -> (Box<dyn Engine>, usize, usize) {
    let lan = link == Link::Lan;
    let n = w * h * 4;
    match ver {
        Ver::Main => {
            let mut t = super::tiles_main::Tiles::new(w as u16, h as u16, n, lan);
            t.set_lossless_link(lan);
            (Box::new(t), if lan { 64 << 20 } else { 48 << 10 }, 128 << 10)
        }
        Ver::V1 => {
            let mut t = super::tiles_v1::Tiles::new(w as u16, h as u16, n, lan);
            t.set_lossless_link(lan);
            (Box::new(t), if lan { 64 << 20 } else { 48 << 10 }, 128 << 10)
        }
        Ver::New => {
            let mut t = super::Tiles::new(w as u16, h as u16, n, lan);
            t.set_lossless_link(lan);
            let slow = matches!(link, Link::Wan(r) if r < 250_000.0);
            t.set_slow_link(slow);
            let b = if lan { 64 << 20 } else if slow { 128 << 10 } else { 256 << 10 };
            (Box::new(t), b, 128 << 10)
        }
    }
}

// ---------------------------------------------------------------- screens --

struct Screen {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

fn hash(a: u64) -> u64 {
    let mut x = a.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 31;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^ (x >> 29)
}

impl Screen {
    fn new(w: usize, h: usize) -> Self {
        Self { w, h, px: vec![255; w * h * 4] }
    }
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, c: [u8; 3]) {
        for r in y..(y + h).min(self.h) {
            for k in x..(x + w).min(self.w) {
                let p = (r * self.w + k) * 4;
                self.px[p..p + 3].copy_from_slice(&c);
            }
        }
    }
    fn get(&self, x: usize, y: usize) -> [u8; 3] {
        let p = (y * self.w + x) * 4;
        [self.px[p], self.px[p + 1], self.px[p + 2]]
    }
    fn set(&mut self, x: usize, y: usize, c: [u8; 3]) {
        if x < self.w && y < self.h {
            let p = (y * self.w + x) * 4;
            self.px[p..p + 3].copy_from_slice(&c);
        }
    }
    /// A 7x13 glyph with ClearType-like coloured fringes (blended over the
    /// background that is there). Same character, same pixels.
    fn glyph(&mut self, x: usize, y: usize, ch: u8, ink: [u8; 3]) {
        let g = hash(u64::from(ch) * 7919 + 17);
        for r in 0..9 {
            for c in 0..5 {
                let on = (g >> ((r * 5 + c) % 61)) & 1 == 1 && !(r == 0 && c == 0);
                if !on {
                    continue;
                }
                let (px, py) = (x + 1 + c, y + 2 + r);
                self.set(px, py, ink);
                // subpixel fringes: left warm, right cool, coverage from the glyph hash
                let cov = (((g >> (r * 3 + c)) & 7) as u16 + 2) * 24;
                for (dx, ch) in [(-1isize, 0usize), (1, 2)] {
                    let fx = (px as isize + dx) as usize;
                    let mut bg = self.get(fx, py);
                    if bg == ink {
                        continue;
                    }
                    for k in 0..3 {
                        let a = if k == ch { cov / 2 } else { cov };
                        bg[k] = ((u16::from(bg[k]) * (255 - a.min(255)) + u16::from(ink[k]) * a.min(255)) / 255) as u8;
                    }
                    self.set(fx, py, bg);
                }
            }
        }
    }
    fn text(&mut self, x: usize, y: usize, s: &str, ink: [u8; 3]) {
        for (i, ch) in s.bytes().enumerate() {
            if ch != b' ' {
                self.glyph(x + i * 8, y, ch, ink);
            }
        }
    }
}

const ROW_H: usize = 22;
const GRID_X: usize = 220;
const GRID_Y: usize = 120;
const COLS: [usize; 8] = [70, 280, 110, 120, 120, 120, 140, 160];

fn chrome(s: &mut Screen) {
    let (w, h) = (s.w, s.h);
    s.fill(0, 0, w, 30, [0, 84, 166]);
    s.text(10, 8, "Ledger - Accounts payable - Company 01", [255, 255, 255]);
    s.fill(0, 30, w, 24, [243, 243, 243]);
    for (i, m) in ["File", "Edit", "View", "Post", "Reports", "Window", "Help"].iter().enumerate() {
        s.text(10 + i * 70, 35, m, [30, 30, 30]);
    }
    s.fill(0, 54, w, 42, [250, 250, 250]);
    for i in 0..18 {
        let c = hash(i as u64);
        for r in 0..24 {
            for k in 0..24 {
                let v = ((r * 9 + k * 5) as u64 + c) as u8;
                s.set(10 + i * 34 + k, 63 + r, [v.wrapping_mul(3) / 2 + 60, (c as u8) / 2 + 90, 200 - v / 3]);
            }
        }
    }
    s.fill(0, 96, GRID_X, h - 96 - 24, [245, 246, 248]);
    for i in 0..((h - 140) / 20) {
        s.text(16 + (i % 3) * 12, 104 + i * 20, ["Vendors", "Invoices", "Payments", "Journal", "Bank"][i % 5], [40, 40, 40]);
    }
    s.fill(0, h - 24, w, 24, [0, 84, 166]);
    s.text(10, h - 18, "Ready   Period 12/2026   User 7", [255, 255, 255]);
}

/// Grid rows: `top` is the first record shown (page down / scroll change it).
fn grid(s: &mut Screen, top: usize, y0: usize, y1: usize) {
    let w = s.w;
    s.fill(GRID_X, GRID_Y - 24, w - GRID_X, 24, [230, 232, 236]);
    let mut x = GRID_X + 6;
    for (i, cw) in COLS.iter().enumerate() {
        s.text(x, GRID_Y - 20, ["No", "Vendor", "Date", "Net", "Tax", "Gross", "Account", "Status"][i], [20, 20, 20]);
        x += cw;
    }
    let rows = (s.h - 24 - GRID_Y) / ROW_H;
    for r in 0..rows {
        let y = GRID_Y + r * ROW_H;
        if y + ROW_H <= y0 || y >= y1 {
            continue;
        }
        let rec = (top + r) as u64;
        let bg = if rec % 2 == 0 { [255, 255, 255] } else { [248, 250, 252] };
        s.fill(GRID_X, y, w - GRID_X, ROW_H, bg);
        s.fill(GRID_X, y + ROW_H - 1, w - GRID_X, 1, [218, 220, 224]);
        let mut x = GRID_X;
        for (c, cw) in COLS.iter().enumerate() {
            s.fill(x + cw - 1, y, 1, ROW_H, [218, 220, 224]);
            let v = hash(rec * 31 + c as u64);
            let txt = match c {
                0 => format!("{:06}", rec + 1000),
                1 => ["Office supply GmbH", "Northwind traders", "Acme logistics", "Blue river energy", "City water works"][(v % 5) as usize].to_string(),
                2 => format!("{:02}.{:02}.2026", v % 28 + 1, (v >> 8) % 12 + 1),
                3..=5 => format!("{:>10}.{:02}", (v >> 3) % 99_999, v % 100),
                6 => format!("{}", 4000 + (v % 900)),
                _ => ["open", "posted", "paid"][(v % 3) as usize].to_string(),
            };
            let ink = if c == 7 && v % 3 == 0 { [196, 43, 28] } else { [25, 25, 25] };
            s.text(x + 6, y + 4, &txt, ink);
            x += cw;
        }
    }
    let _ = w;
}

fn accounting(w: usize, h: usize, top: usize) -> Screen {
    let mut s = Screen::new(w, h);
    chrome(&mut s);
    grid(&mut s, top, 0, h);
    s
}

fn rect(x: usize, y: usize, w: usize, h: usize) -> InclusiveRectangle {
    InclusiveRectangle { left: x as u16, top: y as u16, right: (x + w - 1) as u16, bottom: (y + h - 1) as u16 }
}

// ------------------------------------------------------------- events -----

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ev {
    Typing,
    PageDown,
    WindowOpen,
    Scroll,
    Motion,
}

/// Apply one event to the screen; returns the rects Windows would report.
fn apply(ev: Ev, s: &mut Screen, top: &mut usize, n: usize) -> Vec<InclusiveRectangle> {
    let (w, h) = (s.w, s.h);
    match ev {
        Ev::Typing => {
            // edit a cell in row 3, column "Net": one more digit and the caret
            let (x, y) = (GRID_X + COLS[..3].iter().sum::<usize>() + 6 + n * 8, GRID_Y + 3 * ROW_H + 4);
            s.fill(x, y + 1, 9, 14, [255, 255, 255]);
            s.glyph(x, y, b'0' + (n % 10) as u8, [25, 25, 25]);
            s.fill(x + 8, y + 1, 1, 14, [0, 0, 0]);
            vec![rect(x, y, 10, 16)]
        }
        Ev::PageDown => {
            *top += (h - 24 - GRID_Y) / ROW_H;
            grid(s, *top, 0, h);
            vec![rect(GRID_X, GRID_Y, w - GRID_X, h - 24 - GRID_Y)]
        }
        Ev::WindowOpen => {
            let (dw, dh) = (640, 420);
            let (x, y) = ((w - dw) / 2, (h - dh) / 2);
            // shadow, frame, title, fields, buttons
            for k in 1..8 {
                s.fill(x + dw + k - 1, y + 8, 1, dh, [200 - k as u8 * 8, 200 - k as u8 * 8, 200 - k as u8 * 8]);
                s.fill(x + 8, y + dh + k - 1, dw, 1, [200 - k as u8 * 8, 200 - k as u8 * 8, 200 - k as u8 * 8]);
            }
            s.fill(x, y, dw, dh, [250, 250, 250]);
            s.fill(x, y, dw, 30, [255, 255, 255]);
            s.text(x + 12, y + 8, "Post invoice", [20, 20, 20]);
            for i in 0..9 {
                s.text(x + 20, y + 50 + i * 30, ["Vendor", "Invoice no", "Date", "Due", "Net", "Tax code", "Account", "Cost centre", "Text"][i], [40, 40, 40]);
                s.fill(x + 160, y + 46 + i * 30, 440, 22, [255, 255, 255]);
                s.fill(x + 160, y + 67 + i * 30, 440, 1, [120, 120, 120]);
                s.text(x + 166, y + 50 + i * 30, &format!("{}", hash(i as u64) % 1_000_000), [25, 25, 25]);
            }
            s.fill(x + dw - 220, y + dh - 44, 96, 28, [0, 103, 192]);
            s.text(x + dw - 200, y + dh - 38, "Post", [255, 255, 255]);
            s.fill(x + dw - 112, y + dh - 44, 96, 28, [225, 225, 225]);
            s.text(x + dw - 96, y + dh - 38, "Cancel", [20, 20, 20]);
            vec![rect(x, y, dw + 8, dh + 8)]
        }
        Ev::Scroll => {
            // three rows up: Windows moves the grid and draws three new rows
            let d = 3 * ROW_H;
            let y1 = h - 24;
            let old = s.px.clone();
            for r in GRID_Y..y1 - d {
                let a = (r * w + GRID_X) * 4;
                let b = ((r + d) * w + GRID_X) * 4;
                s.px[a..a + (w - GRID_X) * 4].copy_from_slice(&old[b..b + (w - GRID_X) * 4]);
            }
            *top += 3;
            let rows = (h - 24 - GRID_Y) / ROW_H;
            grid(s, *top, GRID_Y + (rows - 3) * ROW_H, y1);
            vec![rect(GRID_X, GRID_Y, w - GRID_X, y1 - GRID_Y)]
        }
        Ev::Motion => {
            // an animated chart / video area 480x270, high colour
            let (x, y, mw, mh) = (GRID_X + 400, 300, 480, 270);
            for r in 0..mh {
                for k in 0..mw {
                    let v = hash(((r / 2) * 1000 + k / 2 + n * 7) as u64);
                    let base = ((k + n * 6) % 256) as u8;
                    s.set(x + k, y + r, [base, ((r + n * 3) % 256) as u8 / 2 + (v as u8 % 24), 255 - base / 2]);
                }
            }
            vec![rect(x, y, mw, mh)]
        }
    }
}

// ---------------------------------------------------------- byte counts ---

/// Send everything (including the later sharpening pass) and count bytes.
fn drain(e: &mut dyn Engine, s: &Screen, budget: usize, refine_budget: usize, seq: &mut u32, with_refine: bool) -> (usize, usize, usize) {
    let (mut first, mut refine, mut batches) = (0, 0, 0);
    loop {
        let r = !e.dirty_or_present() && e.lossy();
        if !e.dirty_or_present() && !(with_refine && r) {
            break;
        }
        let b = e.next(&s.px, s.w * 4, *seq + 1, if r { refine_budget } else { budget }, r);
        let Some(b) = b else { break };
        *seq += 1;
        batches += 1;
        if r { refine += b.len() } else { first += b.len() }
    }
    (first, refine, batches)
}

struct Bytes {
    first: usize,
    refine: usize,
}

fn event_bytes(ver: Ver, link: Link, w: usize, h: usize, ev: Ev, reps: usize) -> Bytes {
    let (mut e, budget, rb) = make(ver, w, h, link);
    let mut top = 0;
    let mut s = accounting(w, h, top);
    let mut seq = 0;
    e.mark(&rect(0, 0, w, h));
    drain(e.as_mut(), &s, budget, rb, &mut seq, true);
    // warm-up for typing/scrolling so the cell is in edit state
    let (mut first, mut refine) = (0, 0);
    for n in 0..reps {
        for r in apply(ev, &mut s, &mut top, n) {
            e.mark(&r);
        }
        // motion: frames come every 20 ms, no still time for sharpening in between
        let (f, r, _) = drain(e.as_mut(), &s, budget, rb, &mut seq, ev != Ev::Motion);
        first += f;
        refine += r;
    }
    if ev == Ev::Motion {
        let (f, r, _) = drain(e.as_mut(), &s, budget, rb, &mut seq, true);
        first += f;
        refine += r;
    }
    Bytes { first: first / reps.max(1), refine: refine / reps.max(1) }
}

#[test]
fn review_cmp_bytes() {
    let (w, h) = (1920, 1080);
    eprintln!("bytes per event at {w}x{h} (first = right away, sharpen = later lossless pass), average over the repeats");
    eprintln!("{:<11} {:<5} {:>16} {:>16} {:>16}", "event", "link", "origin/main", "45a608c", "a423d84");
    for (ev, reps) in [(Ev::Typing, 8), (Ev::PageDown, 3), (Ev::WindowOpen, 1), (Ev::Scroll, 10), (Ev::Motion, 30)] {
        for (name, link) in [("lan", Link::Lan), ("5M", Link::Wan(625_000.0)), ("1M", Link::Wan(125_000.0))] {
            let mut cols = Vec::new();
            for ver in [Ver::Main, Ver::V1, Ver::New] {
                let b = event_bytes(ver, link, w, h, ev, reps);
                cols.push(format!("{}+{}", b.first, b.refine));
            }
            eprintln!("{:<11} {:<5} {:>16} {:>16} {:>16}", format!("{ev:?}"), name, cols[0], cols[1], cols[2]);
        }
    }
}

// --------------------------------------------------------- slow link -------

struct Sent {
    arrive: f64,
    ack: f64,
    present: bool,
    /// tiles (col,row) carried
    tiles: Vec<(usize, usize)>,
}

fn tiles_in(batch: &[u8], main: bool) -> (bool, Vec<(usize, usize)>) {
    // origin/main has no flags byte: [2][seq][count] then tiles
    let count = u16::from_le_bytes([batch[5], batch[6]]) as usize;
    let present = !main && batch[7] & 1 != 0;
    let mut off = if main { 7 } else { 8 };
    let mut v = Vec::new();
    for _ in 0..count {
        let x = u16::from_le_bytes([batch[off], batch[off + 1]]) as usize;
        let y = u16::from_le_bytes([batch[off + 2], batch[off + 3]]) as usize;
        let len = u32::from_le_bytes(batch[off + 5..off + 9].try_into().unwrap()) as usize;
        if batch[off + 4] == 5 {
            // a copy covers its whole destination
            let g = |i: usize| u16::from_le_bytes([batch[off + 9 + i], batch[off + 10 + i]]) as usize;
            let (cw, chh) = (g(4), g(6));
            for ty in y / 256..=(y + chh - 1) / 256 {
                for tx in x / 256..=(x + cw - 1) / 256 {
                    v.push((tx, ty));
                }
            }
        } else {
            v.push((x / 256, y / 256));
        }
        off += 9 + len;
    }
    (present, v)
}

struct Timing {
    full_ms: f64,
    keys_ms: Vec<f64>,
    longest_unchanged_ms: f64,
    bytes: usize,
}

/// Page down at t=0 plus a keystroke every 150 ms from t=100 to t=1300 (one
/// digit in the edited cell, a tile the page down also changes). Link: `rate`
/// bytes/s, `rtt` ms; MAX_IN_FLIGHT 4; the CPU time of next_batch counts.
/// main draws each batch as it lands; 45a608c/a423d84 only on a PRESENT batch.
fn timing(ver: Ver, w: usize, h: usize, rate: f64, rtt: f64, keys: bool) -> Timing {
    let link = Link::Wan(rate);
    let (mut e, budget, rb) = make(ver, w, h, link);
    let mut top = 0;
    let mut s = accounting(w, h, top);
    let mut seq = 0u32;
    e.mark(&rect(0, 0, w, h));
    drain(e.as_mut(), &s, budget, rb, &mut seq, true);
    let owd = rtt / 2.0;
    let mut t = 0.0f64;
    let mut link_free = 0.0f64;
    let mut sent: Vec<Sent> = Vec::new();
    let mut events: Vec<(f64, Ev, usize)> = vec![(0.0, Ev::PageDown, 0)];
    for k in 0..if keys { 9 } else { 0 } {
        events.push((100.0 + 150.0 * k as f64, Ev::Typing, k));
    }
    let mut ev_i = 0;
    let mut last_change = 0.0;
    let mut bytes = 0;
    let key_tile = ((GRID_X + COLS[..3].iter().sum::<usize>() + 6) / 256, (GRID_Y + 3 * ROW_H + 4) / 256);
    let mut key_marks: Vec<(f64, u32)> = Vec::new(); // (time, first seq that can carry it)
    let mut guard = 0;
    loop {
        guard += 1;
        assert!(guard < 1_000_000);
        while ev_i < events.len() && events[ev_i].0 <= t {
            let (et, ev, n) = events[ev_i];
            for r in apply(ev, &mut s, &mut top, n) {
                e.mark(&r);
            }
            if ev == Ev::Typing {
                key_marks.push((et, seq + 1));
            }
            last_change = et;
            ev_i += 1;
        }
        let in_flight = sent.iter().filter(|b| b.ack > t).count();
        let refine = !e.dirty_or_present() && e.lossy() && t - last_change >= 150.0 && in_flight == 0
            || (ver != Ver::New && !e.dirty_or_present() && e.lossy());
        if in_flight < 4 && (e.dirty_or_present() || refine) {
            let c0 = Instant::now();
            let b = e.next(&s.px, w * 4, seq + 1, if refine { rb.min(budget) } else { budget }, refine);
            t += c0.elapsed().as_secs_f64() * 1000.0;
            if let Some(b) = b {
                seq += 1;
                bytes += b.len();
                let start = t.max(link_free);
                link_free = start + b.len() as f64 / rate * 1000.0;
                let arrive = link_free + owd;
                let (present, tiles) = tiles_in(&b, ver == Ver::Main);
                sent.push(Sent { arrive, ack: arrive + owd, present: present || ver == Ver::Main, tiles });
                continue;
            }
        }
        // wait for the next ack, event, or a 10 ms tick (presents/refine)
        let next_ack = sent.iter().map(|b| b.ack).filter(|&a| a > t).fold(f64::INFINITY, f64::min);
        let next_ev = events.get(ev_i).map_or(f64::INFINITY, |e| e.0);
        let busy = e.dirty_or_present() || e.lossy();
        if !busy && next_ev.is_infinite() && next_ack.is_infinite() {
            break;
        }
        let tick = if busy { t + 10.0 } else { f64::INFINITY };
        t = next_ack.min(next_ev).min(tick).max(t + 0.01);
    }
    // When is each batch visible: at the arrival of the first PRESENT batch at or after it.
    let n = sent.len();
    let mut shown = vec![f64::INFINITY; n];
    let mut next_present = f64::INFINITY;
    for i in (0..n).rev() {
        if sent[i].present {
            next_present = sent[i].arrive;
        }
        shown[i] = next_present;
    }
    let base = (seq as usize) - n; // seq of sent[0] is base+1
    let keys_ms = key_marks
        .iter()
        .map(|&(kt, s0)| {
            (s0 as usize..=seq as usize)
                .filter(|&q| q > base && sent[q - base - 1].tiles.contains(&key_tile))
                .map(|q| shown[q - base - 1])
                .next()
                .map_or(f64::INFINITY, |v| v - kt)
        })
        .collect();
    let full_ms = shown.iter().cloned().filter(|v| v.is_finite()).fold(0.0, f64::max);
    // longest time the visible picture did not change while Windows' did
    let mut times: Vec<f64> = shown.iter().cloned().filter(|v| v.is_finite()).collect();
    times.insert(0, 0.0);
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    times.dedup();
    let longest = times.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
    Timing { full_ms, keys_ms, longest_unchanged_ms: longest, bytes }
}

#[test]
fn review_cmp_slow_link() {
    let (w, h) = (1920, 1080);
    eprintln!("page down at 0 ms + a keystroke every 150 ms, {w}x{h}; times in ms after the event");
    eprintln!("{:<10} {:<6} {:>10} {:>12} {:>12} {:>12} {:>9}", "version", "link", "pgdn shown", "key median", "key worst", "no change", "KB");
    for (rate, rname) in [(125_000.0, "1M"), (625_000.0, "5M")] {
        for rtt in [80.0, 200.0] {
            for ver in [Ver::Main, Ver::V1, Ver::New] {
                let pd = timing(ver, w, h, rate, rtt, false);
                let r = timing(ver, w, h, rate, rtt, true);
                let mut k = r.keys_ms.clone();
                k.sort_by(|a, b| a.partial_cmp(b).unwrap());
                eprintln!(
                    "{:<10} {:<6} {:>10.0} {:>12.0} {:>12.0} {:>12.0} {:>9}",
                    format!("{ver:?}"),
                    format!("{rname}/{rtt:.0}"),
                    pd.full_ms,
                    k[k.len() / 2],
                    k[k.len() - 1],
                    r.longest_unchanged_ms,
                    r.bytes / 1024
                );
            }
        }
    }
}

// ----------------------------------------------------------------- CPU -----

#[test]
fn review_cmp_cpu() {
    for (w, h) in [(1920usize, 1080usize), (3840, 2160)] {
        for ver in [Ver::Main, Ver::V1, Ver::New] {
            for link in [Link::Lan, Link::Wan(625_000.0)] {
                let (mut e, budget, rb) = make(ver, w, h, link);
                let mut top = 0;
                let mut s = accounting(w, h, top);
                let mut seq = 0;
                let t0 = Instant::now();
                e.mark(&rect(0, 0, w, h));
                drain(e.as_mut(), &s, budget, rb, &mut seq, false);
                let full = t0.elapsed().as_secs_f64() * 1000.0;
                drain(e.as_mut(), &s, budget, rb, &mut seq, true);
                // typing: a no-copy frame; the new code also runs copy detection here
                let t1 = Instant::now();
                for n in 0..50 {
                    for r in apply(Ev::Typing, &mut s, &mut top, n) {
                        e.mark(&r);
                    }
                    drain(e.as_mut(), &s, budget, rb, &mut seq, false);
                }
                let typing = t1.elapsed().as_secs_f64() * 1000.0 / 50.0;
                let t2 = Instant::now();
                for n in 0..5 {
                    for r in apply(Ev::PageDown, &mut s, &mut top, n) {
                        e.mark(&r);
                    }
                    drain(e.as_mut(), &s, budget, rb, &mut seq, false);
                }
                let pd = t2.elapsed().as_secs_f64() * 1000.0 / 5.0;
                eprintln!("cpu {w}x{h} {ver:?} {link:?}: full screen {full:.1} ms, typing {typing:.2} ms/key, page down {pd:.1} ms");
            }
        }
    }
}

/// Copy detection on frames where it finds nothing: a page down (all rows new)
/// and a keystroke. Direct call of the private detector.
#[test]
fn review_cmp_copy_detect_cost() {
    for (w, h) in [(1920usize, 1080usize), (3840, 2160)] {
        let mut t = super::Tiles::new(w as u16, h as u16, w * h * 4, false);
        let mut top = 0;
        let mut s = accounting(w, h, top);
        let mut seq = 0;
        t.mark(&rect(0, 0, w, h));
        drain(&mut t, &s, 256 << 10, 128 << 10, &mut seq, true);
        for (name, ev) in [("page down", Ev::PageDown), ("keystroke", Ev::Typing), ("window open", Ev::WindowOpen), ("scroll", Ev::Scroll)] {
            let mut s2 = Screen { w, h, px: s.px.clone() };
            let mut top2 = top;
            for r in apply(ev, &mut s2, &mut top2, 0) {
                t.mark(&r);
            }
            let n = 20;
            let t0 = Instant::now();
            let mut found = None;
            for _ in 0..n {
                found = t.detect_copy(&s2.px, w * 4, 4, &[]);
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / n as f64;
            eprintln!("detect_copy {w}x{h} {name}: {ms:.2} ms, found {}", found.is_some());
            // undo the marks for the next case
            drain(&mut t, &s2, 256 << 10, 128 << 10, &mut seq, true);
            s = s2;
            top = top2;
        }
    }
}

/// Memory per session, from the sizes the module allocates.
#[test]
fn review_cmp_memory() {
    for (w, h) in [(1920usize, 1080usize), (3840, 2160)] {
        let fb = w * h * 4;
        let shadow = fb;
        let new_extra = 0usize; // sweep_mask etc. are per tile
        let mb = |b: usize| b as f64 / 1_048_576.0;
        eprintln!(
            "memory {w}x{h}: framebuffer {:.1} MB + shadow {:.1} MB = {:.1} MB per session, {:.0} MB for 20 users (encoder scratch extra)",
            mb(fb),
            mb(shadow),
            mb(fb + shadow + new_extra),
            mb((fb + shadow) * 20)
        );
    }
}
