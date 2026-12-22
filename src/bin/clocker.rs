//! clocker <ms> <out> [core]: switches the core's maximum frequency between its top and 2.0 GHz every ~5 ms,
//! recording the TSC of each switch. Every switch makes the core change frequency, which stops its clock for a moment.
//! Restores the original maximum at the end. Needs write access to scaling_max_freq.
use parasite::clock;
use std::{fmt::Write, time::Duration};
fn main() {
    let mut a = std::env::args().skip(1);
    let ms: u64 = a.next().unwrap().parse().unwrap();
    let out = a.next().unwrap();
    let core: u32 = a.next().map_or(2, |c| c.parse().unwrap());
    let f = format!("/sys/devices/system/cpu/cpu{core}/cpufreq/scaling_max_freq");
    let top = std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{core}/cpufreq/cpuinfo_max_freq")).unwrap().trim().to_string();
    let original = std::fs::read_to_string(&f).unwrap().trim().to_string();
    let c = clock::Clock::open().unwrap();
    let (t0, mut s, mut low) = (clock::start(), String::new(), true);
    while c.delta_ns(clock::start() - t0) < ms * 1_000_000 {
        std::thread::sleep(Duration::from_millis(5));
        let t = clock::start();
        std::fs::write(&f, if low { "2000000" } else { top.as_str() }).unwrap();
        writeln!(s, "{t} {}", clock::end().0).unwrap();
        low = !low;
    }
    std::fs::write(&f, &original).unwrap();
    std::fs::write(out, s).unwrap();
}
