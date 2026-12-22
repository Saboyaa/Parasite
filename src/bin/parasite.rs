//! parasite <ring> <core> <report> [--fake] [--kernel <victim core>]
//! Takes its own core, drains the victim's ring and, with --kernel, the victim core's kernel events, live.
//! Writes one line per slow operation: "start end piece evidence cause".
use parasite::{kernel::{self, Event, Kernel}, now, pin_to_core, Histogram, Ring, Ticket, PIECES};
use std::{collections::VecDeque, io::Write};
/// The first operations only teach what normal looks like.
const WARMUP: u64 = 10_000;
/// Slow means more than this many times the piece's p50.
const SLOW_FACTOR: u64 = 5;
const MAX_SLOW: usize = 1_000_000;
const MAX_WINDOW: usize = 2_000_000;
/// With no new kernel event for this long after the victim ends, classify with what we have.
const PATIENCE_NS: u64 = 20_000_000;

fn main() {
    let v: Vec<String> = std::env::args().collect();
    let fake = v.iter().any(|x| x == "--fake");
    let kernel_cpu: Option<i32> = v.iter().position(|x| x == "--kernel").map(|i| v[i + 1].parse().unwrap());
    pin_to_core(v[2].parse().unwrap());
    let mut kern = kernel_cpu.map(|c| Kernel::open(c).unwrap_or_else(|e| { eprintln!("parasite: {e}"); std::process::exit(3) }));
    let t0 = now();
    let mut ring = loop {
        if std::path::Path::new(&v[1]).exists() { break Ring::open(&v[1]); }
        assert!(now() - t0 < 5_000_000_000, "the victim never created the ring");
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    let mut hist: Vec<Histogram> = PIECES.iter().map(|_| Histogram::new()).collect();
    let (mut pending, mut window) = (VecDeque::<Ticket>::new(), VecDeque::<(u64, Event)>::new());
    let mut out: Vec<(Ticket, String)> = Vec::with_capacity(4096);
    let (mut total, mut discarded, mut rng, mut watermark, mut last_ev) = (0u64, 0u64, 0x9E3779B97F4A7C15u64, 0u64, now());
    ring.mark_ready();
    let mut pid = 0;
    loop {
        let done = ring.is_done();
        if pid == 0 { pid = ring.pid(); }
        let n = ring.drain(|t| {
            let d = t.end - t.start;
            let h = &mut hist[t.id as usize];
            let slow = h.count() >= WARMUP && (d > SLOW_FACTOR * h.quantile(0.5)
                || (fake && { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; rng % 500 == 0 }));
            if slow { if pending.len() + out.len() < MAX_SLOW { pending.push_back(t) } else { discarded += 1 } }
            h.add(d);
        });
        total += n;
        let mut nk = 0;
        if let Some(k) = kern.as_mut() {
            nk = k.drain(|t, e| { watermark = watermark.max(t); window.push_back((t, e)); });
            if nk > 0 { last_ev = now(); }
            while window.len() > MAX_WINDOW { window.pop_front(); }
        }
        // classify pending operations once the kernel stream has passed their end (or patience ran out)
        let give_up = kern.is_none() || done && n == 0 && now() - last_ev > PATIENCE_NS;
        while let Some(t) = pending.front().copied() {
            if !(give_up || t.end < watermark) { break; }
            pending.pop_front();
            let c = if fake { ["- off_cpu", "- page_fault", "- own_code"][out.len() % 3].to_string() }
                else if kern.is_some() {
                    let a = window.partition_point(|e| e.0 < t.start);
                    kernel::cause(pid, window.range(a..).take_while(|e| e.0 <= t.end))
                } else { "- unexplained".into() };
            out.push((t, c));
        }
        // forget events older than the oldest pending operation
        let limit = pending.front().map_or(watermark.saturating_sub(50_000_000), |t| t.start);
        while window.front().map_or(false, |e| e.0 < limit.saturating_sub(1_000_000)) { window.pop_front(); }
        if done && n == 0 && pending.is_empty() && nk == 0 { break; }
        if n == 0 && nk == 0 { std::hint::spin_loop(); }
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(&v[3]).unwrap());
    let lost_k = kern.as_ref().map_or(0, |k| k.lost);
    writeln!(f, "# operations {total} dropped {} slow_discarded {discarded} kernel_events_lost {lost_k} p50 {} p999 {}",
        ring.dropped(), hist[0].quantile(0.5), hist[0].quantile(0.999)).unwrap();
    for (t, c) in &out { writeln!(f, "{} {} {} {c}", t.start, t.end, PIECES[t.id as usize]).unwrap(); }
}
