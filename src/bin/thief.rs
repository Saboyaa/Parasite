//! thief <ms> <out>: steals the core in short bursts and records each burst. It is the answer key for scenario A.
use std::{fmt::Write, time::Duration};
fn main() {
    let mut a = std::env::args().skip(1);
    let ms: u64 = a.next().unwrap().parse().unwrap();
    let out = a.next().unwrap();
    let (start, mut s) = (parasite::now(), String::new());
    while parasite::now() - start < ms * 1_000_000 {
        std::thread::sleep(Duration::from_millis(7));
        let t = parasite::now();
        while parasite::now() - t < 400_000 { parasite::spin_work(50, t); }
        writeln!(s, "{t} {}", parasite::now()).unwrap();
    }
    std::fs::write(out, s).unwrap();
}
