// Review harness for PR 10, round 4 (not part of the PR): is the tile-cache key
// (hash_bytes_128 in src/tiles.rs) safe against page content that is chosen to
// collide? Both lanes absorb the same 8-byte block, and every step is
// invertible, so `h1 ^ rotl(h0, 17)` is unchanged by absorbing a block. Two
// prefixes whose states agree in that 64-bit value differ by (d, rotl(d, 17)),
// which the next block can cancel exactly. A Pollard-rho search finds such a
// pair in about 2^32 steps (tens of seconds), giving two different 16x16 tiles
// with the same key. bee2302 replaced it by a keyed hash; the test now checks
// that the pair no longer collides.
// Include into src/tiles.rs (scratch copy only):
//   #[cfg(test)] #[path = "/abs/review/pr10/hash_sim.rs"] mod review_hash;
// Run: cargo test --release --lib review_hash -- --nocapture --ignored
use super::*;

const P0: u64 = 0x9e37_79b1_85eb_ca87;
const P1: u64 = 0xc2b2_ae3d_27d4_eb4f;

/// Lane states after absorbing one block `x`, for a 16x16 RGB tile key.
fn after_first(x: u64) -> (u64, u64) {
    let (w, h) = (16u64, 16u64);
    let s0 = (w << 16) | h;
    let s1 = 0x1111_2222_3333_4444u64 ^ s0.rotate_left(19);
    let (mut h0, mut h1) = (s0 ^ P0, s1 ^ P1);
    h0 = (h0 ^ x).wrapping_mul(P0);
    h0 ^= h0 >> 29;
    h1 = (h1 ^ x.rotate_left(17)).wrapping_mul(P1);
    h1 ^= h1 >> 31;
    (h0, h1)
}

fn g(x: u64) -> u64 {
    let (h0, h1) = after_first(x);
    h1 ^ h0.rotate_left(17)
}

/// Brent's cycle finding, then the two different inputs that meet.
fn rho(start: u64) -> Option<(u64, u64)> {
    let (mut power, mut lam) = (1u64, 1u64);
    let mut tortoise = start;
    let mut hare = g(start);
    while tortoise != hare {
        if power == lam {
            tortoise = hare;
            power *= 2;
            lam = 0;
        }
        hare = g(hare);
        lam += 1;
    }
    let (mut a, mut b) = (start, start);
    for _ in 0..lam {
        b = g(b);
    }
    // walk both until the next values meet; a != b just before is the collision
    loop {
        let (na, nb) = (g(a), g(b));
        if na == nb {
            return (a != b).then_some((a, b));
        }
        a = na;
        b = nb;
    }
}

#[test]
#[ignore]
fn review_hash_chosen_collision() {
    let t0 = std::time::Instant::now();
    let mut found = None;
    for start in 1..4u64 {
        if let Some(p) = rho(start.wrapping_mul(0x1234_5678_9abc_def1)) {
            found = Some(p);
            break;
        }
    }
    let (x, x2) = found.expect("rho found no collision");
    let (a0, _) = after_first(x);
    let (b0, _) = after_first(x2);
    let d = a0 ^ b0;
    // two 16x16 RGB tiles (768 bytes = 96 blocks): block 0 = x / x2, block 1 = 0 / d, rest equal
    let mut t1 = vec![0x55u8; 768];
    let mut t2 = t1.clone();
    t1[0..8].copy_from_slice(&x.to_le_bytes());
    t2[0..8].copy_from_slice(&x2.to_le_bytes());
    t1[8..16].copy_from_slice(&0u64.to_le_bytes());
    t2[8..16].copy_from_slice(&d.to_le_bytes());
    // Since bee2302 the key is a keyed hash with random per-cache keys: the pair
    // built for the e4506dd hash must no longer collide.
    let keys: [u64; 2] = rand::random();
    let k1 = TileCache::key_rgb(keys, 16, 16, &t1);
    let k2 = TileCache::key_rgb(keys, 16, 16, &t2);
    eprintln!(
        "chosen collision after {:.0} s: tiles differ in {} bytes, keys {:x?} and {:x?}",
        t0.elapsed().as_secs_f64(),
        t1.iter().zip(&t2).filter(|(a, b)| a != b).count(),
        k1,
        k2
    );
    assert_ne!(t1, t2);
    assert_ne!(k1, k2, "the e4506dd chosen collision still collides");
}

/// Each tile cache (one per session) draws its own keys.
#[test]
fn review_hash_keys_per_cache() {
    let a = TileCache::new(4).keys;
    let b = TileCache::new(4).keys;
    assert_ne!(a, b);
    assert_ne!(a, [0, 0]);
}
