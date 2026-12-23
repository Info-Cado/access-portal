// Review harness for PR 10, round 6 (not part of the PR): the portal's own ZGFX
// unpacker (FastZgfxDecompressor in src/gfx.rs) against ironrdp-graphics'
// Decompressor. Token streams are generated from the grammar (MS-RDPEGFX
// 3.1.9.1.2), not by a compressor, so they reach long matches, distances up to
// the 2.5 MB history, unencoded runs, length prefixes near the limits, odd
// trailing-bit counts and multipart messages. One decoder pair runs through every
// message without a reset, so history wrap-around and the state after an error
// are compared too. Then damaged copies (bit flips, truncation, wrong headers)
// are fed to both, and every message must give the same bytes or both an error.
// Include into src/gfx.rs (scratch copy only):
//   #[cfg(test)] #[path = "/abs/review/pr10/zgfx_sim.rs"] mod review_zgfx;
// Run: cargo test --release --lib review_zgfx -- --nocapture
use super::*;
use ironrdp_graphics::zgfx::Decompressor;
use rand::{rngs::StdRng, Rng, SeedableRng};

struct BitWriter {
    out: Vec<u8>,
    cur: u8,
    n: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self { out: Vec::new(), cur: 0, n: 0 }
    }
    fn bit(&mut self, b: bool) {
        self.cur = (self.cur << 1) | u8::from(b);
        self.n += 1;
        if self.n == 8 {
            self.out.push(self.cur);
            self.cur = 0;
            self.n = 0;
        }
    }
    fn bits(&mut self, v: u64, n: u32) {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1 == 1);
        }
    }
    fn pad(&mut self) {
        while self.n != 0 {
            self.bit(false);
        }
    }
    /// The segment payload plus the trailing byte with the unused-bit count.
    fn finish(mut self) -> Vec<u8> {
        let unused = if self.n == 0 { 0 } else { 8 - self.n };
        if self.n != 0 {
            self.cur <<= unused;
            self.out.push(self.cur);
        }
        // reserved high bits of the last byte sometimes set (both must ignore them)
        self.out.push(unused as u8);
        self.out
    }
}

const LITS: [(u64, u32); 25] = [
    (0b11000, 5), (0b11001, 5), (0b110100, 6), (0b110101, 6), (0b110110, 6),
    (0b1101110, 7), (0b1101111, 7), (0b1110000, 7), (0b1110001, 7), (0b1110010, 7),
    (0b1110011, 7), (0b1110100, 7), (0b1110101, 7), (0b1110110, 7), (0b1110111, 7),
    (0b1111000, 7), (0b1111001, 7), (0b1111010, 7), (0b1111011, 7), (0b1111100, 7),
    (0b1111101, 7), (0b11111100, 8), (0b11111101, 8), (0b11111110, 8), (0b11111111, 8),
];
const MATCHES: [(u64, u32, u32, u64); 14] = [
    (0b10001, 5, 5, 0), (0b10010, 5, 7, 32), (0b10011, 5, 9, 160), (0b10100, 5, 10, 672),
    (0b10101, 5, 12, 1_696), (0b101100, 6, 14, 5_792), (0b101101, 6, 15, 22_176),
    (0b1011100, 7, 18, 54_944), (0b1011101, 7, 20, 317_088), (0b10111100, 8, 20, 1_365_664),
    (0b10111101, 8, 21, 2_414_240), (0b101111100, 9, 22, 4_511_392),
    (0b101111101, 9, 23, 8_705_696), (0b101111110, 9, 24, 17_094_304),
];

fn put_distance(w: &mut BitWriter, d: u64) {
    for &(p, pl, vb, base) in MATCHES.iter() {
        if d >= base && d < base + (1u64 << vb) {
            w.bits(p, pl);
            w.bits(d - base, vb);
            return;
        }
    }
    unreachable!("distance {d}");
}

fn put_length(w: &mut BitWriter, len: u64) {
    if len == 3 {
        w.bit(false);
        return;
    }
    // len in [2^k, 2^(k+1)) with k >= 2: (k-1) ones, a zero, then k bits
    let k = 63 - len.leading_zeros();
    for _ in 0..k - 1 {
        w.bit(true);
    }
    w.bit(false);
    w.bits(len - (1u64 << k), k);
}

/// One compressed segment of random tokens; returns its bytes (with the
/// trailing-bit byte) and the number of bytes it should produce.
fn segment(rng: &mut StdRng, budget: usize, written_total: u64) -> (Vec<u8>, usize) {
    let mut w = BitWriter::new();
    let mut produced = 0usize;
    while produced < budget {
        match rng.gen_range(0..100) {
            0..=29 => {
                w.bit(false);
                w.bits(rng.gen::<u8>().into(), 8);
                produced += 1;
            }
            30..=49 => {
                let (p, l) = LITS[rng.gen_range(0..LITS.len())];
                w.bits(p, l);
                produced += 1;
            }
            50..=56 => {
                // unencoded run
                let len = rng.gen_range(0..300usize);
                w.bits(0b10001, 5);
                w.bits(0, 5);
                w.bits(len as u64, 15);
                w.pad();
                for _ in 0..len {
                    w.bits(rng.gen::<u8>().into(), 8);
                }
                produced += len;
            }
            _ => {
                let seen = written_total + produced as u64;
                let d = match rng.gen_range(0..10) {
                    0..=4 => rng.gen_range(1..=64u64),
                    5..=6 => rng.gen_range(1..=70_000u64),
                    7..=8 => rng.gen_range(1..=2_500_000u64),
                    // near and at the history size, and the largest token range
                    _ => *[2_499_999u64, 2_500_000, 2_414_240, 2_414_239, 1, 2].get(rng.gen_range(0..6)).unwrap(),
                };
                let _ = seen;
                let len = match rng.gen_range(0..10) {
                    0..=4 => 3 + rng.gen_range(0..30u64),
                    5..=7 => rng.gen_range(3..5000u64),
                    8 => rng.gen_range(3..70_000u64),
                    _ => rng.gen_range(3..300_000u64),
                };
                put_distance(&mut w, d);
                put_length(&mut w, len);
                produced += len as usize;
            }
        }
    }
    let mut seg = w.finish();
    if rng.gen_bool(0.1) {
        // set reserved high bits of the trailing byte
        let last = seg.len() - 1;
        seg[last] |= 0xF8 & rng.gen::<u8>();
    }
    (seg, produced)
}

fn message(rng: &mut StdRng, written_total: u64) -> (Vec<u8>, usize) {
    if rng.gen_bool(0.25) {
        // multipart: 2..5 segments, some uncompressed
        let n = rng.gen_range(2..6u16);
        let mut body = Vec::new();
        let mut total = 0usize;
        for _ in 0..n {
            let (seg, len) = if rng.gen_bool(0.3) {
                let len = rng.gen_range(0..2000usize);
                let mut s = vec![0x04u8];
                s.extend((0..len).map(|_| rng.gen::<u8>()));
                (s, len)
            } else {
                let budget = rng.gen_range(1..20_000);
                let (s, len) = segment(rng, budget, written_total + total as u64);
                let mut v = vec![0x24u8];
                v.extend(s);
                (v, len)
            };
            body.extend((seg.len() as u32).to_le_bytes());
            body.extend(seg);
            total += len;
        }
        let mut m = vec![0xE1u8];
        m.extend(n.to_le_bytes());
        m.extend((total as u32).to_le_bytes());
        m.extend(body);
        (m, total)
    } else {
        let budget = rng.gen_range(1..40_000);
        let (s, len) = segment(rng, budget, written_total);
        let mut m = vec![0xE0u8, 0x24];
        m.extend(s);
        (m, len)
    }
}

fn damage(rng: &mut StdRng, m: &[u8]) -> Vec<u8> {
    let mut d = m.to_vec();
    match rng.gen_range(0..5) {
        0 => {
            let cut = rng.gen_range(0..d.len());
            d.truncate(cut);
        }
        1 | 2 => {
            for _ in 0..rng.gen_range(1..4) {
                let p = rng.gen_range(0..d.len());
                d[p] ^= 1 << rng.gen_range(0..8);
            }
        }
        3 => {
            // the multipart total or a segment size off by a little
            if d.len() > 8 && d[0] == 0xE1 {
                d[3] = d[3].wrapping_add(rng.gen_range(1..3));
            } else {
                let p = rng.gen_range(0..d.len());
                d[p] = rng.gen();
            }
        }
        _ => {
            // a run of all-ones (long length prefixes) in the middle
            let p = rng.gen_range(2..d.len().max(3)).min(d.len());
            let n = rng.gen_range(1..12).min(d.len() - p);
            for b in &mut d[p..p + n] {
                *b = 0xFF;
            }
        }
    }
    d
}

#[derive(Default, Debug)]
struct Out {
    messages: usize,
    ok: usize,
    errors: usize,
    bytes: u64,
    mismatches: usize,
}

fn run(seed: u64, messages: usize, damaged_share: f64) -> Out {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut lib = Decompressor::new();
    let mut fast = FastZgfxDecompressor::new();
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut o = Out::default();
    let mut total = 0u64;
    for _ in 0..messages {
        let (m, want) = message(&mut rng, total);
        let m = if rng.gen_bool(damaged_share) { damage(&mut rng, &m) } else { m };
        a.clear();
        b.clear();
        let ra = lib.decompress(&m, &mut a);
        let rb = fast.decompress(&m, &mut b);
        o.messages += 1;
        match (ra, rb) {
            (Ok(x), Ok(y)) => {
                if x != y || a != b {
                    o.mismatches += 1;
                } else {
                    o.ok += 1;
                    o.bytes += x as u64;
                    total += x as u64;
                }
                let _ = want;
            }
            (Err(_), Err(_)) => {
                o.errors += 1;
                // both may have written part of the segment into their history;
                // the next messages show whether they wrote the same part
                total += a.len().max(b.len()) as u64;
            }
            _ => o.mismatches += 1,
        }
    }
    o
}

#[test]
fn review_zgfx_valid_streams_match_library() {
    for seed in 0..4u64 {
        let o = run(seed, 400, 0.0);
        eprintln!("zgfx valid seed {seed}: {o:?}");
        assert_eq!((o.mismatches, o.errors), (0, 0), "{o:?}");
        assert!(o.bytes > 2_500_000, "history must wrap: {o:?}");
    }
}

#[test]
fn review_zgfx_damaged_streams_match_library() {
    for seed in 100..104u64 {
        let o = run(seed, 600, 0.5);
        eprintln!("zgfx damaged seed {seed}: {o:?}");
        assert_eq!(o.mismatches, 0, "{o:?}");
    }
}

/// Hostile input: how much output and time a few bytes can cost.
#[test]
fn review_zgfx_hostile_sizes() {
    let mut fast = FastZgfxDecompressor::new();
    let mut lib = Decompressor::new();
    // one match of length 2^26 (the per-segment cap) at distance 1
    let mut w = BitWriter::new();
    w.bit(false);
    w.bits(0x41, 8);
    put_distance(&mut w, 1);
    put_length(&mut w, (1u64 << 26) - 1);
    let mut m = vec![0xE0u8, 0x24];
    m.extend(w.finish());
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let t = std::time::Instant::now();
    let rb = fast.decompress(&m, &mut b);
    let tf = t.elapsed();
    let ra = lib.decompress(&m, &mut a);
    eprintln!(
        "{} input bytes -> fast {:?} ({} MB, {:?}), library {:?}",
        m.len(),
        rb.as_ref().map(|_| ()),
        b.len() >> 20,
        tf,
        ra.as_ref().map(|_| ())
    );
    assert_eq!(a, b);
    // multipart: 4 such segments under a declared total of 256 MiB
    let mut seg = vec![0x24u8];
    seg.extend(w_seg());
    let mut body = Vec::new();
    for _ in 0..4 {
        body.extend((seg.len() as u32).to_le_bytes());
        body.extend(&seg);
    }
    let mut mm = vec![0xE1u8];
    mm.extend(4u16.to_le_bytes());
    mm.extend((4u32 << 26).to_le_bytes());
    mm.extend(body);
    b.clear();
    let t = std::time::Instant::now();
    let rb = fast.decompress(&mm, &mut b);
    eprintln!("multipart {} bytes -> fast {:?}, {} MB output, capacity {} MB, {:?}", mm.len(), rb, b.len() >> 20, b.capacity() >> 20, t.elapsed());
}

fn w_seg() -> Vec<u8> {
    let mut w = BitWriter::new();
    put_distance(&mut w, 1);
    put_length(&mut w, 1u64 << 26);
    w.finish()
}
