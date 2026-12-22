//! victim <a|b|c|d> <operations> <core> <ring> <answer-key>
//! Repeats a short marked operation, sabotages one in 1,000 (b, c) and writes down which.
use parasite::{now, pin_to_core, spin_work, Ring, Ticket};
use std::io::Write;
extern "C" {
    fn mmap(a: *mut u8, n: usize, p: i32, f: i32, d: i32, o: i64) -> *mut u8;
    fn madvise(a: *mut u8, n: usize, c: i32) -> i32;
}
const PAGE: usize = 4096;
const PAGES: usize = 16;
fn main() {
    let v: Vec<String> = std::env::args().collect();
    let (scenario, total, core) = (v[1].as_str(), v[2].parse::<u64>().unwrap().min(20_000_000), v[3].parse().unwrap());
    pin_to_core(core);
    let ring = Ring::create(&v[4], 1 << 16);
    ring.publish_pid();
    let mut key = std::io::BufWriter::new(std::fs::File::create(&v[5]).unwrap());
    // SAFETY: fresh anonymous mapping, used only here, within the requested size
    let m = unsafe { mmap(std::ptr::null_mut(), PAGES * PAGE, 3, 0x22, -1, 0) };
    assert!(m as isize != -1);
    // SAFETY: i * PAGE stays inside the mapping above
    let touch = || for i in 0..PAGES { unsafe { m.add(i * PAGE).write_volatile(1) } };
    touch();
    let wait = now();
    while !ring.is_ready() {
        assert!(now() - wait < 5_000_000_000, "the parasite never showed up");
        std::hint::spin_loop();
    }
    for n in 0..total {
        let sabotage = n % 1000 == 999 && (scenario == "b" || scenario == "c");
        // give the pages back BEFORE the clock starts; the fault happens inside the operation
        // SAFETY: same mapping; nothing holds a reference into it
        if sabotage && scenario == "b" { assert_eq!(unsafe { madvise(m, PAGES * PAGE, 4) }, 0); }
        let start = now();
        spin_work(if sabotage && scenario == "c" { 7500 } else { 150 }, start);
        touch();
        let end = now();
        ring.push(Ticket { id: 0, _pad: 0, start, end });
        if sabotage { writeln!(key, "{start} {}", if scenario == "b" { "page_fault" } else { "own_code" }).unwrap(); }
    }
    ring.mark_done();
}
