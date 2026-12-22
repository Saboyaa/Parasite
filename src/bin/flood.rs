//! flood <ms> <out>: sends bursts of 200 small UDP packets to 127.0.0.1 every 5 ms and records each burst
//! (raw TSC). With RPS steering loopback to the victim's core, every burst becomes NET_RX softirq work there.
//! A receiver thread on another core drains the socket so packets are delivered, not dropped.
use parasite::{clock, pin_to_core};
use std::{fmt::Write, net::UdpSocket, time::Duration};
fn main() {
    let mut a = std::env::args().skip(1);
    let ms: u64 = a.next().unwrap().parse().unwrap();
    let out = a.next().unwrap();
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = rx.local_addr().unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let r = std::thread::spawn(move || { pin_to_core(5); let mut b = [0u8; 64]; let mut n = 0u64; while rx.recv(&mut b).is_ok() { n += 1; } n });
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let c = clock::Clock::open().unwrap();
    let (t0, mut s) = (clock::start(), String::new());
    let payload = [7u8; 64];
    while c.delta_ns(clock::start() - t0) < ms * 1_000_000 {
        std::thread::sleep(Duration::from_millis(5));
        let t = clock::start();
        for _ in 0..200 { let _ = tx.send_to(&payload, addr); }
        writeln!(s, "{t} {}", clock::end().0).unwrap();
    }
    std::fs::write(out, s).unwrap();
    eprintln!("flood: received {}", r.join().unwrap());
}
