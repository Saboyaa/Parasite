//! thief <ms> <out>: steals its core in 0.4 ms bursts every ~7 ms and records each burst (raw TSC).
//! It is the answer key for scenarios A, E and F.
use parasite::{clock, spin_work};
use std::{fmt::Write, time::Duration};
fn main() {
    let mut a = std::env::args().skip(1);
    let ms: u64 = a.next().unwrap().parse().unwrap();
    let out = a.next().unwrap();
    let c = clock::Clock::open().unwrap();
    let (t0, mut s) = (clock::start(), String::new());
    while c.delta_ns(clock::start() - t0) < ms * 1_000_000 {
        std::thread::sleep(Duration::from_millis(7));
        let t = clock::start();
        while c.delta_ns(clock::start() - t) < 400_000 { spin_work(50, t); }
        writeln!(s, "{t} {}", clock::end().0).unwrap();
    }
    std::fs::write(out, s).unwrap();
}
