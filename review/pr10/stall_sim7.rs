// Review harness for PR 10, round 7 (not part of the PR); the round-6 model
// (stall_sim.rs) moved to bed371a's call sites: the real StallWatchdog
// (src/rdp.rs) and the page's repeated repair requests (src/session.html
// requestTileRepair) in a discrete-time model of one session's tile path:
// a FIFO link with a set rate and one-way delay (the WebRTC data channel queues
// without limit, so in_flight is the only flow control), a browser that
// unpacks batches and acks them, mouse moves every 50 ms, and a screen that
// keeps changing. The ack handler, rate meter, sendable! limit and both
// watchdog call sites follow rdp.rs at bed371a (note_cleared_bytes,
// accept_bad_ack, the new RTT estimate) and the page follows session.html at
// bed371a (one bad:1, retried only while no batch arrives, 1.2 s doubling to 10 s); Tiles is reduced to "bytes
// still to send" (a full repaint sets it to FULL).
// Include into src/rdp.rs (scratch copy only):
//   #[cfg(test)] #[path = "/abs/review/pr10/stall_sim.rs"] mod review_stall7;
// Run: cargo test --release --lib review_stall7 -- --nocapture --test-threads=1
use super::*;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct Scenario {
    name: &'static str,
    secs: f64,
    /// (from time, bytes/s) steps of the link rate
    rate: Vec<(f64, f64)>,
    rtt: f64,
    lan: bool,
    /// a change of `change_bytes` every `change_every` s while `t` is in `changing`
    change_every: f64,
    change_bytes: f64,
    changing: (f64, f64),
    full: f64,
    /// the link stops (retransmission after loss) for `pause_len` s, with this chance a second
    pause_rate: f64,
    pause_len: f64,
    /// the page's main thread blocked in this window (no unpacking, no messages)
    blocked: Option<(f64, f64)>,
    /// the page finds a damaged tile at this time
    damage_at: Option<f64>,
    watchdog: bool,
    /// page repeats its repair request every 1.2 s (c315c0b) or sends it once (bee2302)
    repeat_repair: bool,
    /// lossless EGFX frames waiting for the browser (FrameAcknowledge held back)
    unacked_gfx: bool,
    /// the user moves the mouse (a message every 50 ms)
    mouse: bool,
}

#[derive(Default, Debug)]
struct Res {
    watchdog_repairs: usize,
    page_repairs: usize,
    sent_mb: f64,
    max_queue_kb: f64,
    max_delay_s: f64,
    p95_delay_s: f64,
    delay_at_end_s: f64,
}

struct Batch {
    seq: u32,
    bytes: f64,
    repair: bool,
    stamp: f64,
}

fn run(sc: &Scenario, seed: u64) -> Res {
    use rand::{rngs::StdRng, Rng, SeedableRng};
    let mut rng = StdRng::seed_from_u64(seed);
    let base = Instant::now();
    let at = |t: f64| base + Duration::from_secs_f64(t);
    let dt = 0.002;
    let d = sc.rtt / 2.0;
    let mut r = Res::default();

    // server
    let mut sent_seq: u32 = 0;
    let mut acked_seq: u32 = 0;
    let mut in_flight: VecDeque<(u32, Instant, usize, usize)> = VecDeque::new();
    let mut wd = StallWatchdog::default();
    let mut link = LinkMeter::default();
    let mut wan_rtt_s: Option<f64> = None;
    let mut slow_wan = false;
    let mut batch_bytes = if sc.lan { LAN_BATCH_BYTES } else { BATCH_BYTES } as f64;
    let mut pending = sc.full;
    let mut repaint = true; // the first picture is a sweep
    let mut repair_flag = false;
    let mut stamp_full = 0.0f64; // every change before this is in a batch already made
    let mut last_update = at(0.0);
    let mut next_tick = 0.0;

    // link: (bytes left, batch) in serialisation, then in delay line
    let mut wire: VecDeque<(f64, Batch)> = VecDeque::new();
    let mut delay_line: VecDeque<(f64, Batch)> = VecDeque::new(); // arrival time
    let mut pause_until = 0.0;

    // browser
    let mut page_q: VecDeque<Batch> = VecDeque::new();
    let mut busy_until = 0.0;
    let mut shown_stamp = 0.0f64;
    let mut damaged = false;
    let mut repair_sent_at: Option<f64> = None;
    let mut repair_timer: Option<f64> = None;
    let mut wait_batch = false;
    let mut repair_delay = 1.2f64;
    let mut last_seq_seen: u32 = 0;
    // messages to the server: (arrival time, ack n, bad, is_ack)
    let mut up: VecDeque<(f64, u32, bool, bool)> = VecDeque::new();
    let mut next_move = 0.0;

    let mut changes: VecDeque<f64> = VecDeque::new();
    let mut delays: Vec<f64> = Vec::new();
    let mut next_change = sc.changing.0;

    let rate_at = |t: f64| sc.rate.iter().rev().find(|(from, _)| t >= *from).map_or(sc.rate[0].1, |x| x.1);
    let blocked = |t: f64| sc.blocked.is_some_and(|(a, b)| t >= a && t < b);

    let mut t = 0.0f64;
    while t < sc.secs {
        let now = at(t);
        // screen changes
        if t >= next_change && t < sc.changing.1 {
            // Tiles merges repeated changes of the same tiles: during a sweep a
            // change adds tiles already sent; otherwise the same area stays dirty.
            pending = if repaint { (pending + sc.change_bytes).min(sc.full) } else { pending.max(sc.change_bytes) };
            changes.push_back(t);
            last_update = now;
            next_change += sc.change_every;
        }
        // macro: sendable!
        let sendable = |sent_seq: u32, acked_seq: u32, in_flight: &VecDeque<(u32, Instant, usize, usize)>, pending: f64, repaint: bool, slow_wan: bool| {
            let inflight = sent_seq.wrapping_sub(acked_seq);
            let inflight_bytes: usize = in_flight.iter().map(|x| x.2).sum();
            let limit = if repaint || inflight_bytes < 16 * 1024 {
                MAX_IN_FLIGHT
            } else if slow_wan {
                1
            } else if sc.unacked_gfx {
                3
            } else {
                2
            };
            inflight < limit && pending > 0.0
        };
        // send
        while sendable(sent_seq, acked_seq, &in_flight, pending, repaint, slow_wan) {
            let b = pending.min(batch_bytes);
            pending -= b;
            if pending <= 0.0 {
                pending = 0.0;
                stamp_full = t;
                repaint = false;
            }
            sent_seq = sent_seq.wrapping_add(1);
            let queued: usize = in_flight.iter().map(|x| x.2).sum::<usize>() + b as usize;
            in_flight.push_back((sent_seq, now, b as usize, queued));
            wire.push_back((b, Batch { seq: sent_seq, bytes: b, repair: std::mem::take(&mut repair_flag), stamp: if pending == 0.0 { t } else { stamp_full } }));
            r.sent_mb += b / 1e6;
        }
        // link
        if t >= pause_until && rng.gen_bool((sc.pause_rate * dt).min(1.0)) {
            pause_until = t + sc.pause_len;
        }
        if t >= pause_until {
            let mut budget = rate_at(t) * dt;
            while budget > 0.0 {
                let Some(front) = wire.front_mut() else { break };
                let take = front.0.min(budget);
                front.0 -= take;
                budget -= take;
                if front.0 <= 0.0 {
                    let (_, b) = wire.pop_front().unwrap();
                    delay_line.push_back((t + d, b));
                }
            }
        }
        let q: f64 = wire.iter().map(|x| x.0).sum();
        r.max_queue_kb = r.max_queue_kb.max(q / 1024.0);
        while delay_line.front().is_some_and(|x| x.0 <= t) {
            page_q.push_back(delay_line.pop_front().unwrap().1);
        }
        // browser
        if !blocked(t) {
            if t >= busy_until {
                if let Some(b) = page_q.pop_front() {
                    busy_until = t + 0.004 + b.bytes / 25e6;
                    last_seq_seen = b.seq;
                    if sc.repeat_repair && repair_sent_at.is_some() {
                        wait_batch = false;
                        repair_timer = None;
                    }
                    if b.repair && damaged {
                        damaged = false;
                        repair_sent_at = None;
                        repair_timer = None;
                    }
                    if b.repair {
                        // the first batch after a reset clears the page cache; picture is whole
                    }
                    if !damaged {
                        shown_stamp = shown_stamp.max(b.stamp);
                        up.push_back((t + d, b.seq, false, true));
                    } else {
                        // requestTileRepair(seq)
                        let bad = if sc.repeat_repair {
                            repair_sent_at.is_none()
                        } else {
                            repair_sent_at.is_none_or(|s| t - s >= 1.0)
                        };
                        if bad {
                            repair_sent_at = Some(t);
                            r.page_repairs += 1;
                            if sc.repeat_repair {
                                wait_batch = true;
                                repair_delay = 1.2;
                                repair_timer = Some(t + repair_delay);
                            }
                        }
                        up.push_back((t + d, b.seq, bad, true));
                    }
                }
            }
            if let Some(da) = sc.damage_at {
                if t >= da && t < da + dt * 1.5 {
                    damaged = true;
                    repair_sent_at = Some(t);
                    r.page_repairs += 1;
                    up.push_back((t + d, last_seq_seen, true, true));
                    if sc.repeat_repair {
                        wait_batch = true;
                        repair_delay = 1.2;
                        repair_timer = Some(t + repair_delay);
                    }
                }
            }
            if repair_timer.is_some_and(|x| t >= x) && damaged && wait_batch {
                repair_sent_at = Some(t);
                r.page_repairs += 1;
                up.push_back((t + d, last_seq_seen, true, true));
                repair_delay = (repair_delay * 2.0).min(10.0);
                repair_timer = Some(t + repair_delay);
            }
            if sc.mouse && t >= next_move {
                up.push_back((t + d, 0, false, false));
                next_move = t + 0.05;
            }
        } else {
            next_move = next_move.max(t);
            if let Some(x) = repair_timer.as_mut() {
                *x = x.max(t); // timers fire late after a blocked main thread
            }
        }
        // delivered changes
        while changes.front().is_some_and(|&c| c <= shown_stamp) {
            let c = changes.pop_front().unwrap();
            delays.push(t - c);
        }
        // server: messages from the page
        while up.front().is_some_and(|x| x.0 <= t) {
            let (_, n, bad, is_ack) = up.pop_front().unwrap();
            if is_ack {
                while let Some(&(seq, sent_at, bytes, queued)) = in_flight.front() {
                    if seq.wrapping_sub(n) as i32 > 0 {
                        break;
                    }
                    in_flight.pop_front();
                    let secs = now.saturating_duration_since(sent_at).as_secs_f64();
                    if sc.lan {
                        let _ = link.sample(bytes, secs);
                    } else if secs > 0.0 {
                        if std::env::var("REVIEW_OLD_RTT").is_ok() {
                            wan_rtt_s = Some(match wan_rtt_s {
                                None => secs,
                                Some(x) if secs < x => secs,
                                Some(x) if bytes < 8 * 1024 => x * 0.9 + secs * 0.1,
                                Some(x) => x,
                            });
                        } else if bytes < 8 * 1024 {
                            wan_rtt_s = Some(match wan_rtt_s {
                                None => secs,
                                Some(x) if secs < x => secs,
                                Some(x) => x * 0.9 + secs * 0.1,
                            });
                        } else if let Some(x) = wan_rtt_s {
                            if secs < x {
                                wan_rtt_s = Some(secs);
                            }
                        }
                        if bytes >= WAN_RATE_SAMPLE_BYTES {
                            let rtt_sub = if std::env::var("REVIEW_OLD_RTT").is_ok() { wan_rtt_s.unwrap_or(0.0) } else { wan_rtt_s.unwrap_or(0.0).min(secs * 0.5) };
                            let wire_s = (secs - rtt_sub * 0.85).max(0.005);
                            let sample = queued as f64 / wire_s;
                            let rate = link.rate.map_or(sample, |x| x * 0.7 + sample * 0.3);
                            link.rate = Some(rate);
                            if std::env::var("REVIEW_TRACE").is_ok() && sc.name.starts_with("1 Mbit/s 200 ms, page damage") && seed == 0 && sc.watchdog && sc.mouse {
                                eprintln!("t {t:.2} bytes {bytes} queued {queued} secs {secs:.3} rtt {:?} sample {sample:.0} rate {rate:.0}", wan_rtt_s);
                            }
                            let next_slow = if slow_wan { rate < SLOW_OFF_RATE } else { rate < SLOW_ON_RATE };
                            if next_slow != slow_wan {
                                slow_wan = next_slow;
                                batch_bytes = if slow_wan { SLOW_BATCH_BYTES } else { BATCH_BYTES } as f64;
                            }
                        }
                    }
                }
                if n <= sent_seq && n > acked_seq {
                    acked_seq = n;
                    wd.note_progress(now, acked_seq, in_flight.is_empty());
                } else if !bad && in_flight.is_empty() {
                    wd.note_progress(now, acked_seq, true);
                }
                let cleared: usize = in_flight.iter().map(|x| x.2).sum();
                if bad && (!sc.watchdog || wd.accept_bad_ack(now, n, cleared, sent_seq, link.rate)) {
                    in_flight.clear();
                    acked_seq = sent_seq;
                    pending = sc.full;
                    repaint = true;
                    repair_flag = true;
                }
            } else if sc.watchdog {
                let blocked_now = !sendable(sent_seq, acked_seq, &in_flight, pending, repaint, slow_wan) && !in_flight.is_empty();
                let rtt = Duration::from_secs_f64(wan_rtt_s.unwrap_or(if sc.lan { 0.05 } else { 0.30 }));
                if let Some(act) = wd.check(now, in_flight.front().map(|x| (x.1, x.3)), link.rate, rtt, blocked_now, sc.unacked_gfx, last_update, true) {
                    r.watchdog_repairs += 1;
                    if act.clear_in_flight {
                        let cleared: usize = in_flight.iter().map(|x| x.2).sum();
                        wd.note_cleared_bytes(now, cleared, sent_seq, link.rate, false);
                        in_flight.clear();
                        acked_seq = sent_seq;
                    }
                    if act.reset_cache_and_repaint {
                        pending = sc.full;
                        repaint = true;
                        repair_flag = true;
                    }
                }
            }
        }
        // server ticker
        if t >= next_tick {
            next_tick = t + 0.05;
            if sc.watchdog && !in_flight.is_empty() {
                let blocked_now = !sendable(sent_seq, acked_seq, &in_flight, pending, repaint, slow_wan);
                let rtt = Duration::from_secs_f64(wan_rtt_s.unwrap_or(if sc.lan { 0.05 } else { 0.30 }));
                if let Some(act) = wd.check(now, in_flight.front().map(|x| (x.1, x.3)), link.rate, rtt, blocked_now, sc.unacked_gfx, last_update, false) {
                    r.watchdog_repairs += 1;
                    if act.clear_in_flight {
                        let cleared: usize = in_flight.iter().map(|x| x.2).sum();
                        wd.note_cleared_bytes(now, cleared, sent_seq, link.rate, false);
                        in_flight.clear();
                        acked_seq = sent_seq;
                    }
                    if act.reset_cache_and_repaint {
                        pending = sc.full;
                        repaint = true;
                        repair_flag = true;
                    }
                }
            }
        }
        t += dt;
    }
    r.delay_at_end_s = changes.front().map_or(0.0, |&c| sc.secs - c);
    delays.sort_by(|a, b| a.partial_cmp(b).unwrap());
    r.max_delay_s = delays.last().copied().unwrap_or(0.0).max(r.delay_at_end_s);
    r.p95_delay_s = delays.get(delays.len() * 95 / 100).copied().unwrap_or(0.0);
    r
}

fn base(name: &'static str) -> Scenario {
    Scenario {
        name,
        secs: 90.0,
        rate: vec![(0.0, 62_500.0)],
        rtt: 0.3,
        lan: false,
        change_every: 0.15,
        change_bytes: 4_000.0,
        changing: (0.0, 80.0),
        full: 700_000.0,
        pause_rate: 0.0,
        pause_len: 0.0,
        blocked: None,
        damage_at: None,
        watchdog: true,
        repeat_repair: true,
        unacked_gfx: false,
        mouse: true,
    }
}

fn scenarios() -> Vec<Scenario> {
    let mut v = Vec::new();
    v.push(base("0.5 Mbit/s 300 ms, typing"));
    v.push(Scenario { change_every: 0.1, change_bytes: 120_000.0, ..base("0.5 Mbit/s 300 ms, scrolling") });
    v.push(Scenario { rate: vec![(0.0, 125_000.0)], rtt: 0.2, change_every: 0.1, change_bytes: 120_000.0, ..base("1 Mbit/s 200 ms, scrolling") });
    v.push(Scenario { rate: vec![(0.0, 1_250_000.0), (20.0, 62_500.0)], change_every: 0.1, change_bytes: 120_000.0, ..base("10 -> 0.5 Mbit/s at 20 s, scrolling") });
    v.push(Scenario { rate: vec![(0.0, 1_250_000.0), (20.0, 62_500.0)], ..base("10 -> 0.5 Mbit/s at 20 s, typing") });
    v.push(Scenario { rate: vec![(0.0, 250_000.0)], rtt: 0.15, pause_rate: 0.2, pause_len: 1.0, change_every: 0.1, change_bytes: 60_000.0, ..base("2 Mbit/s 150 ms, loss pauses 1 s") });
    v.push(Scenario { rate: vec![(0.0, 62_500.0)], pause_rate: 0.2, pause_len: 1.0, ..base("0.5 Mbit/s 300 ms, loss pauses 1 s, typing") });
    v.push(Scenario { rate: vec![(0.0, 12_500_000.0)], rtt: 0.01, lan: true, blocked: Some((30.0, 45.0)), change_every: 0.1, change_bytes: 120_000.0, full: 2_000_000.0, ..base("LAN 100 Mbit/s, page blocked 15 s") });
    v.push(Scenario { rate: vec![(0.0, 625_000.0)], rtt: 0.08, blocked: Some((30.0, 45.0)), change_every: 0.1, change_bytes: 120_000.0, ..base("5 Mbit/s 80 ms, page blocked 15 s") });
    v.push(Scenario { blocked: Some((30.0, 45.0)), ..base("0.5 Mbit/s 300 ms, page blocked 15 s, typing") });
    v.push(Scenario { damage_at: Some(30.0), change_every: 0.1, change_bytes: 120_000.0, ..base("0.5 Mbit/s 300 ms, page damage at 30 s, scrolling") });
    v.push(Scenario { damage_at: Some(30.0), ..base("0.5 Mbit/s 300 ms, page damage at 30 s, typing") });
    v.push(Scenario { rate: vec![(0.0, 125_000.0)], rtt: 0.2, damage_at: Some(30.0), change_every: 0.1, change_bytes: 120_000.0, ..base("1 Mbit/s 200 ms, page damage at 30 s, scrolling") });
    v
}

#[test]
fn review_stall7_watchdog_links() {
    eprintln!("scenario | variant | watchdog repairs | page repair requests | sent MB | max queue KB | change->shown p95 s | max s | still waiting at end s");
    for sc in scenarios() {
        for (variant, wdog, rep, mouse) in [
            ("bed371a", true, true, true),
            ("bed371a, no mouse moves", true, true, false),
            ("page only (no watchdog)", false, true, true),
            ("no watchdog, one repair request (bee2302)", false, false, true),
        ] {
            let mut worst = Res::default();
            for seed in 0..3 {
                let s = Scenario { watchdog: wdog, repeat_repair: rep, mouse, ..sc.clone() };
                let r = run(&s, seed);
                if r.max_delay_s >= worst.max_delay_s {
                    worst = Res { watchdog_repairs: r.watchdog_repairs.max(worst.watchdog_repairs), page_repairs: r.page_repairs.max(worst.page_repairs), ..r };
                }
            }
            eprintln!(
                "{} | {} | {} | {} | {:.1} | {:.0} | {:.2} | {:.2} | {:.2}",
                sc.name, variant, worst.watchdog_repairs, worst.page_repairs, worst.sent_mb, worst.max_queue_kb, worst.p95_delay_s, worst.max_delay_s, worst.delay_at_end_s
            );
        }
    }
}
