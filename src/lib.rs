//! Shared pieces: clock, core pinning, the shared ring and the histogram.
pub mod clock;
pub mod kernel;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};

#[repr(C)]
struct Timespec { s: i64, ns: i64 }
extern "C" {
    fn clock_gettime(id: i32, t: *mut Timespec) -> i32;
    fn sched_setaffinity(pid: i32, n: usize, mask: *const u64) -> i32;
    fn mmap(a: *mut u8, n: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut u8;
}

/// CLOCK_MONOTONIC in ns: the same clock the kernel stamps trace events with.
#[inline(always)]
pub fn now() -> u64 {
    let mut t = Timespec { s: 0, ns: 0 };
    // SAFETY: valid pointer to a struct with the x86-64 timespec layout
    unsafe { clock_gettime(1, &mut t) };
    t.s as u64 * 1_000_000_000 + t.ns as u64
}

pub fn pin_to_core(n: u32) {
    let m = 1u64 << n;
    // SAFETY: 8-byte mask, valid for the duration of the call
    assert_eq!(unsafe { sched_setaffinity(0, 8, &m) }, 0, "could not pin to core {n}");
}

/// Busy work the compiler cannot remove.
#[inline(never)]
pub fn spin_work(rounds: u64, seed: u64) -> u64 {
    let mut x = seed | 1;
    for _ in 0..rounds { x ^= x << 13; x ^= x >> 7; x ^= x << 17; }
    std::hint::black_box(x)
}

/// One ticket: which piece of work, when it started, when it ended.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Ticket { pub id: u32, pub _pad: u32, pub start: u64, pub end: u64 }

#[repr(C, align(64))]
struct CacheLine<T>(T);

/// Ring header. Producer and consumer counters live on separate cache lines.
#[repr(C)]
struct Header {
    cap: u64,
    ready: AtomicU32,
    done: AtomicU32,
    pid: AtomicU32,
    written: CacheLine<AtomicU64>,
    read: CacheLine<AtomicU64>,
    dropped: CacheLine<AtomicU64>,
}

/// Single-producer single-consumer ring in /dev/shm. When full it drops and counts; it never waits.
pub struct Ring { hdr: *const Header, slots: *mut Ticket, local_read: u64 }
// SAFETY: one process only produces and the other only consumes; ordering comes from the atomics
unsafe impl Send for Ring {}

impl Ring {
    fn map(path: &str, create: bool, cap: u64) -> Ring {
        use std::os::fd::AsRawFd;
        let size = std::mem::size_of::<Header>() as u64 + cap * std::mem::size_of::<Ticket>() as u64;
        let f = std::fs::OpenOptions::new().read(true).write(true).create(create).truncate(create).open(path).unwrap();
        if create { f.set_len(size).unwrap(); }
        let size = f.metadata().unwrap().len() as usize;
        // SAFETY: file opened read-write, mapped with its own size
        let p = unsafe { mmap(std::ptr::null_mut(), size, 3, 1, f.as_raw_fd(), 0) };
        assert!(p as isize != -1, "mmap failed");
        let hdr = p as *const Header;
        // SAFETY: the region starts with the header and the slots follow it
        unsafe {
            if create { std::ptr::addr_of!((*hdr).cap).cast_mut().write(cap) }
            Ring { hdr, slots: p.add(std::mem::size_of::<Header>()) as *mut Ticket, local_read: 0 }
        }
    }
    pub fn create(path: &str, cap: u64) -> Ring { Ring::map(path, true, cap) }
    pub fn open(path: &str) -> Ring { Ring::map(path, false, 0) }
    // SAFETY: the header is valid while the mapping exists, and it is never unmapped
    fn h(&self) -> &Header { unsafe { &*self.hdr } }

    /// Producer side. Only the victim calls this.
    #[inline(always)]
    pub fn push(&self, t: Ticket) {
        let h = self.h();
        let w = h.written.0.load(Relaxed);
        if w - h.read.0.load(Acquire) >= h.cap { h.dropped.0.fetch_add(1, Relaxed); return; }
        // SAFETY: slot w % cap is free: the consumer has read everything before it
        unsafe { self.slots.add((w % h.cap) as usize).write(t) };
        h.written.0.store(w + 1, Release);
    }
    /// Consumer side. Only the parasite calls this. Returns how many tickets it read.
    pub fn drain(&mut self, mut f: impl FnMut(Ticket)) -> u64 {
        // SAFETY: as in h(); copied to a local so `f` may borrow self's owner mutably
        let h = unsafe { &*self.hdr };
        let (cap, slots, mut r) = (h.cap, self.slots, self.local_read);
        let w = h.written.0.load(Acquire);
        while r < w {
            // SAFETY: slot published by the producer's Release; it is not rewritten before our Release
            f(unsafe { slots.add((r % cap) as usize).read() });
            r += 1;
        }
        h.read.0.store(w, Release);
        let n = w - self.local_read;
        self.local_read = w;
        n
    }
    pub fn mark_ready(&self) { self.h().ready.store(1, Release) }
    pub fn publish_pid(&self) { self.h().pid.store(std::process::id(), Release) }
    pub fn pid(&self) -> u32 { self.h().pid.load(Acquire) }
    pub fn is_ready(&self) -> bool { self.h().ready.load(Acquire) == 1 }
    pub fn mark_done(&self) { self.h().done.store(1, Release) }
    pub fn is_done(&self) -> bool { self.h().done.load(Acquire) == 1 }
    pub fn dropped(&self) -> u64 { self.h().dropped.0.load(Relaxed) }
}

/// Fixed-size histogram: power-of-two ranges, each split in 16 buckets (about 6% resolution).
pub struct Histogram { c: Vec<u64>, n: u64 }
impl Histogram {
    pub fn new() -> Histogram { Histogram { c: vec![0; 64 * 16], n: 0 } }
    fn bucket(v: u64) -> usize {
        if v < 16 { return v as usize; }
        let e = 63 - v.leading_zeros() as usize;
        e * 16 + ((v >> (e - 4)) & 15) as usize
    }
    fn value(i: usize) -> u64 {
        if i < 16 { return i as u64; }
        let (e, s) = (i / 16, i % 16);
        (16 + s as u64) << (e - 4)
    }
    pub fn add(&mut self, v: u64) { self.c[Histogram::bucket(v)] += 1; self.n += 1; }
    pub fn count(&self) -> u64 { self.n }
    pub fn quantile(&self, q: f64) -> u64 {
        let target = ((self.n as f64 * q) as u64).max(1);
        let mut s = 0;
        for (i, &x) in self.c.iter().enumerate() { s += x; if s >= target { return Histogram::value(i); } }
        0
    }
}
impl Default for Histogram { fn default() -> Self { Self::new() } }

/// Names of the instrumented pieces of work. v0.2 has one.
pub const PIECES: [&str; 1] = ["operation"];
