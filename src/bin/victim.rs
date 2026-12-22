//! victim <scenario> <operations> <core> <answer-key>
//! A synthetic instrumented program. Plants one kind of defect and writes down exactly where.
//! a, d: plain loop (A gets a thief from `verify`)   b: page fault in 1 of 1,000
//! c: 50x more own work in 1 of 1,000                e: two threads, on <core> and <core>+1
//! g: outer { inner }, page fault inside inner       h: moves to <core>+1 and back mid-operation
//! j: mark cost: same loop timed with and without marks
use parasite::{clock, pin_to_core, piece, probe, spin_work};
use std::{io::Write, time::Duration};
extern "C" {
    fn mmap(a: *mut u8, n: usize, p: i32, f: i32, d: i32, o: i64) -> *mut u8;
    fn madvise(a: *mut u8, n: usize, c: i32) -> i32;
}
const PAGE: usize = 4096;
const PAGES: usize = 16;

struct Mem(*mut u8);
// SAFETY: the mapping is private to one thread at a time in every scenario
unsafe impl Send for Mem {}
impl Mem {
    fn new() -> Mem {
        // SAFETY: fresh anonymous mapping, used only through this struct
        let m = unsafe { mmap(std::ptr::null_mut(), PAGES * PAGE, 3, 0x22, -1, 0) };
        assert!(m as isize != -1);
        let m = Mem(m); m.touch(); m
    }
    // SAFETY: i * PAGE stays inside the mapping
    fn touch(&self) { for i in 0..PAGES { unsafe { self.0.add(i * PAGE).write_volatile(1) } } }
    // SAFETY: same mapping; nothing holds a reference into it
    fn give_back(&self) { assert_eq!(unsafe { madvise(self.0, PAGES * PAGE, 4) }, 0) }
}

fn attach_or_die() { assert!(probe::wait_attached(Duration::from_secs(5)), "the parasite never attached"); }

/// Runs the plain loop and returns (first start, last end) of the measured operations, in TSC.
fn plain(n: u64, key: &mut impl Write, mode: char) -> (u64, u64) {
    let m = Mem::new();
    attach_or_die();
    // In 'a' (a thief preempts) the operations are long (~6 us), so the time spent between pieces, writing
    // each ticket, is under 1%: every preemption inside the window then lands inside some piece, which
    // is what lets the verifier count every burst in the window as one the parasite must find.
    let rounds = if mode == 'a' { 5000 } else { 150 };
    // the window starts after the parasite's documented warm-up (10,000 operations)
    let (mut first, mut last) = (clock::start(), 0);
    for i in 0..n {
        if i == 10_000 { first = clock::start(); }
        let sabotage = i % 1000 == 999 && matches!(mode, 'b' | 'c');
        if sabotage && mode == 'b' { m.give_back(); } // before the mark: the fault happens inside the piece
        let p = piece!("op");
        spin_work(if sabotage && mode == 'c' { 7500 } else { rounds }, i);
        m.touch();
        if sabotage { writeln!(key, "{} {}", p.start_tsc(), if mode == 'b' { "page_fault" } else { "own_work" }).unwrap(); }
        drop(p);
        last = clock::end().0;
    }
    (first, last)
}

fn main() {
    let v: Vec<String> = std::env::args().collect();
    let (sc, n, core) = (v[1].chars().next().unwrap(), v[2].parse::<u64>().unwrap().min(20_000_000), v[3].parse::<u32>().unwrap());
    let mut key = std::io::BufWriter::new(std::fs::File::create(&v[4]).unwrap());
    pin_to_core(core);
    match sc {
        'a' | 'b' | 'c' | 'd' => { let (s, e) = plain(n, &mut key, sc); writeln!(key, "window {s} {e}").unwrap(); }
        'p' => {
            // The verifier kills the parasite mid-run. The program must carry on normally, and once the
            // lease runs out and its ring fills, stop writing to it.
            attach_or_die();
            let t0 = std::time::Instant::now();
            let mut i = 0u64;
            while t0.elapsed() < Duration::from_secs(3) {
                for _ in 0..1000 { let _p = piece!("op"); spin_work(150, i); i += 1; }
            }
            writeln!(key, "still_attached {}", probe::attached_now() as u8).unwrap();
            writeln!(key, "operations {i}").unwrap();
        }
        'i' | 'n' => { plain(n, &mut key, 'd'); }
        'o' => {
            // 1 in 1,000 operations blocks for 1 ms inside the piece: the core goes idle, then must wake up
            attach_or_die();
            for i in 0..n / 2 {
                let sabotage = i % 1000 == 999;
                let p = piece!("op");
                spin_work(150, i);
                if sabotage { std::thread::sleep(Duration::from_millis(1)); writeln!(key, "{} off_cpu", p.start_tsc()).unwrap(); }
            }
        }
        'e' => {
            let t = std::thread::spawn(move || { pin_to_core(core + 1); plain(n, &mut std::io::sink(), 'a') });
            plain(n, &mut std::io::sink(), 'a');
            let (s, e) = t.join().unwrap();
            writeln!(key, "window {s} {e}").unwrap();
        }
        'g' => {
            let m = Mem::new();
            attach_or_die();
            for i in 0..n / 2 {
                let sabotage = i % 1000 == 999;
                let outer = piece!("outer");
                spin_work(100, i);
                if sabotage { m.give_back(); }
                let inner = piece!("inner");
                spin_work(100, i);
                m.touch();
                if sabotage { writeln!(key, "{} child\n{} page_fault", outer.start_tsc(), inner.start_tsc()).unwrap(); }
                drop(inner);
            }
        }
        'h' => {
            attach_or_die();
            for i in 0..n / 4 {
                let sabotage = i % 1000 == 999;
                let p = piece!("op");
                spin_work(150, i);
                if sabotage { pin_to_core(core + 1); spin_work(150, i); pin_to_core(core); }
                if sabotage { writeln!(key, "{} migrated", p.start_tsc()).unwrap(); }
            }
        }
        'j' => {
            attach_or_die();
            let c = clock::Clock::open().unwrap();
            let rounds = 80; // about 100 ns on a P-core
            let m = n / 10;
            let (mut thr_plain, mut thr_marked) = (vec![], vec![]);
            let mut iso: Vec<u64> = Vec::with_capacity(m as usize);
            let offset = { let (s0, _) = clock::end(); let (e0, _) = clock::end(); e0 - s0 };
            for r in 0..5 {
                // throughput without and with marks: what the marks cost the program
                let a = clock::start();
                for i in 0..m { std::hint::black_box(spin_work(rounds, i)); }
                thr_plain.push(c.delta_ns(clock::end().0 - a) as f64 / m as f64);
                let a = clock::start();
                for i in 0..m { let _p = piece!("warm"); std::hint::black_box(spin_work(rounds, i + r)); }
                thr_marked.push(c.delta_ns(clock::end().0 - a) as f64 / m as f64);
                // accuracy: alternate, op by op, a marked operation and one bracketed by bare reads,
                // so both see the same core speed
                for i in 0..m {
                    if i % 2 == 0 { let _p = piece!("op"); std::hint::black_box(spin_work(rounds, i)); }
                    else { let (s, _) = clock::end(); std::hint::black_box(spin_work(rounds, i)); let (e, _) = clock::end(); iso.push((e - s).saturating_sub(offset)); }
                }
            }
            iso.sort();
            for x in [&mut thr_plain, &mut thr_marked] { x.sort_by(|a, b| a.partial_cmp(b).unwrap()); }
            writeln!(key, "isolated_ns {:.1} {:.1} {:.1}", c.delta_ns(iso[iso.len() / 2]) as f64, c.delta_ns(iso[iso.len() / 100]) as f64, c.delta_ns(iso[iso.len() * 99 / 100]) as f64).unwrap();
            writeln!(key, "throughput_plain_ns {:.1} {:.1} {:.1}", thr_plain[2], thr_plain[0], thr_plain[4]).unwrap();
            writeln!(key, "throughput_marked_ns {:.1} {:.1} {:.1}", thr_marked[2], thr_marked[0], thr_marked[4]).unwrap();
        }
        'k' => async_scenario(n / 5, &mut key),
        'l' => {
            // 64 MB, touched up front so the sabotage costs cache misses and not page faults
            let big: Vec<u64> = vec![1; 8 << 20];
            attach_or_die();
            let mut x = 0x9E3779B97F4A7C15u64;
            for i in 0..n {
                let sabotage = i % 1000 == 999;
                let p = piece!("op");
                spin_work(150, i);
                if sabotage {
                    let mut acc = 0u64;
                    for _ in 0..200 { x ^= x << 13; x ^= x >> 7; x ^= x << 17; acc = acc.wrapping_add(big[(x % big.len() as u64) as usize]); }
                    std::hint::black_box(acc);
                    writeln!(key, "{} cache_miss", p.start_tsc()).unwrap();
                }
            }
        }
        'm' => {
            attach_or_die();
            for i in 0..n {
                let sabotage = i % 1000 == 999;
                let p = piece!("op");
                spin_work(if sabotage { 7500 } else { 150 }, i);
                if sabotage { writeln!(key, "{} more_work", p.start_tsc()).unwrap(); }
            }
        }
        _ => panic!("unknown scenario"),
    }
    key.flush().unwrap();
    // give the parasite time to see the last tickets before the rings go away
    std::thread::sleep(Duration::from_millis(30));
    probe::cleanup();
}

/// Scenario K: async pieces on a tiny executor. Each request yields once. One in 1,000 waits 100 us for a
/// timer thread before it is woken (waiting); another one in 1,000 does 50x more work inside its poll (running).
/// The answer key holds the TSC at the request's first poll, which falls inside the piece's span.
fn async_scenario(n: u64, key: &mut impl Write) {
    use std::{future::Future, pin::Pin, sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc}, task::{Context, Poll, Wake, Waker}};
    // A wake sets a flag; the executor parks until the flag is set (park alone can return early on a stale token).
    struct Unpark(std::thread::Thread, AtomicBool);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) { self.wake_by_ref() }
        fn wake_by_ref(self: &Arc<Self>) { self.1.store(true, Ordering::Release); self.0.unpark() }
    }
    let (tx, rx) = mpsc::channel::<(u64, Waker)>();
    let c = clock::Clock::open().unwrap();
    std::thread::spawn(move || {
        pin_to_core(4);
        while let Ok((due, w)) = rx.recv() { while clock::start() < due { std::hint::spin_loop(); } w.wake(); }
    });
    struct Req { i: u64, polled: bool, kind: u8, tx: mpsc::Sender<(u64, Waker)>, wait: u64, first: u64 }
    impl Future for Req {
        type Output = u64;
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u64> {
            if !self.polled {
                self.polled = true;
                self.first = clock::start();
                spin_work(if self.kind == 2 { 7500 } else { 150 }, self.i);
                if self.kind == 1 { let due = clock::start() + self.wait; self.tx.send((due, cx.waker().clone())).unwrap(); }
                else { cx.waker().wake_by_ref(); }
                return Poll::Pending;
            }
            spin_work(50, self.i);
            Poll::Ready(self.first)
        }
    }
    attach_or_die();
    let unpark = Arc::new(Unpark(std::thread::current(), AtomicBool::new(false)));
    let waker = Waker::from(unpark.clone());
    let mut cx = Context::from_waker(&waker);
    let wait_cycles = (100_000.0 * (1u64 << 20) as f64 / c.delta_ns(1 << 20) as f64) as u64; // 100 us in TSC cycles
    for i in 0..n {
        let kind = match i % 1000 { 999 => 1, 499 => 2, _ => 0 };
        let mut f = parasite::traced!("request", Req { i, polled: false, kind, tx: tx.clone(), wait: wait_cycles, first: 0 });
        // SAFETY: `f` lives on this stack frame and is not moved while pinned
        let mut f = unsafe { Pin::new_unchecked(&mut f) };
        let first = loop {
            match f.as_mut().poll(&mut cx) {
                Poll::Ready(v) => break v,
                Poll::Pending => { while !unpark.1.swap(false, Ordering::Acquire) { std::thread::park() } }
            }
        };
        if kind != 0 { writeln!(key, "{first} {}", if kind == 1 { "waiting" } else { "unexplained" }).unwrap(); }
    }
}
