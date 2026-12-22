//! hwcheck <core>: are hardware counters readable with rdpmc here, and what does a read cost?
use parasite::{clock, hw::Counters, pin_to_core, spin_work};
fn main() {
    pin_to_core(std::env::args().nth(1).unwrap().parse().unwrap());
    let c = match Counters::open() { Ok(c) => c, Err(e) => { println!("not available: {e}"); return } };
    let a = c.read().unwrap();
    let t = clock::start();
    std::hint::black_box(spin_work(1_000_000, 1));
    let dt = clock::end().0 - t;
    let b = c.read().unwrap();
    println!("1M rounds: tsc {dt}, cycles {}, instructions {}, llc misses {}, kernel cycles {} (cycles per tsc tick {:.2})", b[0] - a[0], b[1] - a[1], b[2] - a[2], b[3] - a[3], (b[0] - a[0]) as f64 / dt as f64);
    let n = 1_000_000;
    let t = clock::start();
    for _ in 0..n { std::hint::black_box(c.read()); }
    println!("one read of 4 counters: {:.1} TSC cycles", (clock::end().0 - t) as f64 / n as f64);
}
