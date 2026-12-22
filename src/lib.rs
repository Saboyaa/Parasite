//! Shared pieces: clock, core pinning, the shared ring and the histogram.
pub mod clock;
pub mod kernel;
pub mod probe;
pub mod hw;
pub mod account;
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

/// One finished piece of work, as the instrumented thread records it. Times are raw TSC.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Ticket {
    pub start: u64,
    pub end: u64,
    /// Thread that started the piece (differs from the ring's thread when a task moved).
    pub start_tid: u32,
    pub piece: u16,
    pub depth: u8,
    /// FLAG_ASYNC, FLAG_HW
    pub flags: u8,
    pub start_cpu: u16,
    pub end_cpu: u16,
    /// Async pieces: TSC cycles spent being polled (the rest of the span was waiting).
    pub running: u32,
    /// With FLAG_HW: core cycles, instructions, last-level cache misses, kernel-mode cycles.
    /// With FLAG_ASYNC: hw[0] is the number of polls (async pieces carry no counters). Keeps the ticket at 48 bytes.
    pub hw: [u32; 4],
}
impl Ticket { pub fn polls(&self) -> u32 { if self.flags & FLAG_ASYNC != 0 { self.hw[0] } else { 0 } } }
const _: () = assert!(std::mem::size_of::<Ticket>() == 48);
pub const FLAG_ASYNC: u8 = 1;
pub const FLAG_HW: u8 = 2;

#[repr(C, align(64))]
struct CacheLine<T>(T);

/// Ring header. Producer and consumer counters live on separate cache lines.
#[repr(C)]
struct Header {
    cap: u64,
    /// Set by the parasite while it is attached; the producer drops nothing and writes nothing otherwise.
    attached: AtomicU32,
    /// Thread id of the producer.
    tid: AtomicU32,
    /// Measured cost of one start+end mark pair, in TSC cycles.
    mark_cost: AtomicU64,
    written: CacheLine<AtomicU64>,
    read: CacheLine<AtomicU64>,
    dropped: CacheLine<AtomicU64>,
}

/// Single-producer single-consumer ring in /dev/shm. When full it drops and counts; it never waits.
pub struct Ring { hdr: *const Header, slots: *mut Ticket, local_read: u64, cap: u64, written: std::cell::Cell<u64>, seen_read: std::cell::Cell<u64> }
// SAFETY: one thread only produces and one process only consumes; ordering comes from the atomics
unsafe impl Send for Ring {}

impl Ring {
    fn map(path: &str, create: bool, cap: u64) -> std::io::Result<Ring> {
        use std::os::fd::AsRawFd;
        let size = std::mem::size_of::<Header>() as u64 + cap * std::mem::size_of::<Ticket>() as u64;
        let f = std::fs::OpenOptions::new().read(true).write(true).create(create).truncate(create).open(path)?;
        if create { f.set_len(size)?; }
        let size = f.metadata()?.len() as usize;
        if size < std::mem::size_of::<Header>() { return Err(std::io::Error::other("ring file too small")); }
        // SAFETY: file opened read-write, mapped with its own size
        let p = unsafe { mmap(std::ptr::null_mut(), size, 3, 1, f.as_raw_fd(), 0) };
        if p as isize == -1 { return Err(std::io::Error::last_os_error()); }
        let hdr = p as *const Header;
        // SAFETY: the region starts with the header and the slots follow it
        unsafe {
            if create { std::ptr::addr_of!((*hdr).cap).cast_mut().write(cap) }
            let cap = (*hdr).cap;
            let w = (*hdr).written.0.load(Acquire);
            Ok(Ring { hdr, slots: p.add(std::mem::size_of::<Header>()) as *mut Ticket, local_read: 0, cap, written: std::cell::Cell::new(w), seen_read: std::cell::Cell::new(w) })
        }
    }
    pub fn create(path: &str, cap: u64) -> std::io::Result<Ring> { Ring::map(path, true, cap) }
    pub fn open(path: &str) -> std::io::Result<Ring> { Ring::map(path, false, 0) }
    // SAFETY: the header is valid while the mapping exists, and it is never unmapped
    fn h(&self) -> &Header { unsafe { &*self.hdr } }

    /// Producer side. Only the owning thread calls this.
    /// Keeps its own copy of the write index and of the last read index it saw, and touches the consumer's
    /// cache line only when the ring looks full: reading it on every push cost ~50 ns of cross-core traffic.
    #[inline(always)]
    pub fn push(&self, t: Ticket) {
        let h = self.h();
        if h.attached.load(Relaxed) == 0 { return; }
        let w = self.written.get();
        if w - self.seen_read.get() >= self.cap {
            self.seen_read.set(h.read.0.load(Acquire));
            if w - self.seen_read.get() >= self.cap { h.dropped.0.fetch_add(1, Relaxed); return; }
        }
        // SAFETY: slot w % cap is free: the consumer has read everything before it
        unsafe { self.slots.add((w % self.cap) as usize).write(t) };
        self.written.set(w + 1);
        h.written.0.store(w + 1, Release);
    }
    /// Consumer: start reading from now on, and tell the producer to write.
    pub fn attach(&mut self) {
        // SAFETY: as in h(); a local reference so local_read can be assigned
        let h = unsafe { &*self.hdr };
        let w = h.written.0.load(Acquire);
        h.read.0.store(w, Release);
        self.local_read = w;
        h.attached.store(1, Release);
    }
    pub fn detach(&self) { self.h().attached.store(0, Release) }
    pub fn is_attached(&self) -> bool { self.h().attached.load(Acquire) == 1 }
    /// Consumer side. Returns how many tickets it read.
    pub fn drain(&mut self, mut f: impl FnMut(Ticket)) -> u64 {
        // SAFETY: as in h(); copied to a local so `f` may borrow freely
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
    pub fn set_tid(&self, tid: u32) { self.h().tid.store(tid, Release) }
    pub fn tid(&self) -> u32 { self.h().tid.load(Acquire) }
    pub fn set_mark_cost(&self, c: u64) { self.h().mark_cost.store(c, Release) }
    pub fn mark_cost(&self) -> u64 { self.h().mark_cost.load(Acquire) }
    pub fn dropped(&self) -> u64 { self.h().dropped.0.load(Relaxed) }
}

/// Fixed-size histogram: power-of-two ranges, each split in 64 buckets (about 1.6% resolution).
pub struct Histogram { c: Vec<u64>, n: u64, sum: u128, max: u64 }
impl Histogram {
    pub fn new() -> Histogram { Histogram { c: vec![0; 64 * 64], n: 0, sum: 0, max: 0 } }
    fn bucket(v: u64) -> usize {
        if v < 64 { return v as usize; }
        let e = 63 - v.leading_zeros() as usize;
        e * 64 + ((v >> (e - 6)) & 63) as usize
    }
    fn value(i: usize) -> u64 {
        if i < 64 { return i as u64; }
        let (e, s) = (i / 64, i % 64);
        (64 + s as u64) << (e - 6)
    }
    pub fn add(&mut self, v: u64) { self.c[Histogram::bucket(v)] += 1; self.n += 1; self.sum += v as u128; self.max = self.max.max(v); }
    pub fn mean(&self) -> f64 { self.sum as f64 / self.n.max(1) as f64 }
    pub fn max(&self) -> u64 { self.max }
    pub fn count(&self) -> u64 { self.n }
    pub fn quantile(&self, q: f64) -> u64 {
        let target = ((self.n as f64 * q) as u64).max(1);
        let mut s = 0;
        for (i, &x) in self.c.iter().enumerate() { s += x; if s >= target { return Histogram::value(i); } }
        0
    }
}
impl Default for Histogram { fn default() -> Self { Self::new() } }


/// Makes a name safe for the report: no spaces (columns), commas (evidence fields) or '=' (key=value).
pub fn field(s: &str) -> String {
    let t: String = s.chars().map(|c| if c.is_whitespace() || c == ',' || c == '=' { '_' } else { c }).collect();
    if t.is_empty() { "?".into() } else { t }
}

#[cfg(test)]
mod field_tests {
    #[test]
    fn report_fields_have_no_separators() {
        assert_eq!(super::field("Socket Thread"), "Socket_Thread");
        assert_eq!(super::field("a,b=c"), "a_b_c");
        assert_eq!(super::field(""), "?");
    }
}
