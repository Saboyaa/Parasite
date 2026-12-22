//! clockcheck <core>: measures mark cost and checks the TSC conversion against the kernel's own timestamps.
use parasite::{clock::{self, Clock}, kernel::{Event, Kernel}, pin_to_core};
fn main() {
    let core: u32 = std::env::args().nth(1).unwrap().parse().unwrap();
    pin_to_core(core);
    let c = Clock::open().expect("clock");
    // 1. cost of a start+end pair, 5 runs of 10M
    let mut costs = vec![];
    for _ in 0..5 {
        let n = 10_000_000u64;
        let a = clock::start();
        for _ in 0..n { let s = clock::start(); let (e, _) = clock::end(); std::hint::black_box((s, e)); }
        let (b, _) = clock::end();
        costs.push(c.delta_ns(b - a) as f64 / n as f64);
    }
    costs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("core {core}: start+end pair {:.1} ns (median of 5, range {:.1}-{:.1})", costs[2], costs[0], costs[4]);
    let mut f = vec![];
    for _ in 0..5 {
        let n = 10_000_000u64;
        let a = clock::start();
        for _ in 0..n { let s = clock::start_fenced(); let (e, _) = clock::end(); std::hint::black_box((s, e)); }
        f.push(c.delta_ns(clock::end().0 - a) as f64 / n as f64);
    }
    f.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("core {core}: fenced start + end {:.1} ns (median of 5, range {:.1}-{:.1})", f[2], f[0], f[4]);
    let mut m = vec![];
    for _ in 0..5 {
        let n = 10_000_000u64;
        let a = clock::start();
        for _ in 0..n { std::hint::black_box((parasite::now(), parasite::now())); }
        m.push(c.delta_ns(clock::end().0 - a) as f64 / n as f64);
    }
    m.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("core {core}: two CLOCK_MONOTONIC reads {:.1} ns (median of 5, range {:.1}-{:.1})", m[2], m[0], m[4]);
    // 2. conversion vs the kernel: force a context switch with sleep, compare the TSC around it with sched_switch
    let mut k = Kernel::open(core as i32).expect("kernel events (perf_event_paranoid=-1 and readable tracefs, or root)");
    let me = unsafe { libc_gettid() };
    let mut errs = vec![];
    for _ in 0..200 {
        let before = c.to_ns(clock::end().0);
        std::thread::sleep(std::time::Duration::from_micros(200));
        let after = c.to_ns(clock::start());
        let mut out = None;
        k.drain(|t, e| if let Event::SwitchedOut { pid, .. } = e { if pid == me && out.is_none() { out = Some(t) } });
        if let Some(t) = out { errs.push((t as i64 - before as i64, after as i64 - t as i64)); }
    }
    errs.sort();
    let a: Vec<i64> = errs.iter().map(|e| e.0).collect();
    let neg = errs.iter().filter(|e| e.0 < 0 || e.1 < 0).count();
    println!("switch-out event minus last TSC mark before sleep: min {} ns, median {} ns, max {} ns; out of order {neg}/{}", a[0], a[a.len() / 2], a[a.len() - 1], errs.len());
}
extern "C" { #[link_name = "gettid"] fn libc_gettid() -> u32; }
