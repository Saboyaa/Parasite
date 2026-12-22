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

/// Pin the calling thread to core `n` (any core number up to 1023).
pub fn pin_to_core(n: u32) {
    assert!(n < 1024, "core {n} is out of range");
    let mut mask = [0u64; 16];
    mask[(n / 64) as usize] = 1 << (n % 64);
    // SAFETY: a 128-byte cpu_set_t, valid for the duration of the call
    assert_eq!(unsafe { sched_setaffinity(0, std::mem::size_of_val(&mask), mask.as_ptr()) }, 0, "could not pin to core {n}");
}

/// Cores the calling thread may run on.
pub fn allowed_cores() -> Vec<u32> {
    extern "C" { fn sched_getaffinity(pid: i32, n: usize, mask: *mut u64) -> i32; }
    let mut mask = [0u64; 16];
    // SAFETY: a 128-byte buffer for the kernel to fill
    if unsafe { sched_getaffinity(0, std::mem::size_of_val(&mask), mask.as_mut_ptr()) } != 0 { return vec![]; }
    (0..1024u32).filter(|c| mask[(*c / 64) as usize] & (1 << (c % 64)) != 0).collect()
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
    /// The parasite's lease, as a TSC value. It renews it while alive; a producer that finds the
    /// ring full after the lease expired detaches itself, so a crashed parasite costs nothing.
    lease_until: CacheLine<AtomicU64>,
}

const HEADER: usize = std::mem::size_of::<Header>();
/// Largest ring a reader accepts from a file (it does not trust the header blindly).
const MAX_RING_SLOTS: u64 = 1 << 24;

extern "C" {
    fn munmap(a: *mut u8, n: usize) -> i32;
    fn posix_fallocate(fd: i32, offset: i64, len: i64) -> i32;
}

/// Single-producer single-consumer ring in /dev/shm. When full it drops and counts; it never waits.
pub struct Ring {
    base: *mut u8,
    len: usize,
    hdr: *const Header,
    slots: *mut Ticket,
    local_read: u64,
    /// Capacity validated at open/create; the header's copy is never trusted again.
    cap: u64,
    written: std::cell::Cell<u64>,
    seen_read: std::cell::Cell<u64>,
    /// Tickets the reader skipped because the producer lapped it (only possible with a misbehaving peer).
    pub overrun: u64,
}
// SAFETY: one thread only produces and one process only consumes; ordering comes from the atomics
unsafe impl Send for Ring {}

impl Ring {
    fn map_file(f: &std::fs::File, len: usize) -> std::io::Result<*mut u8> {
        use std::os::fd::AsRawFd;
        // SAFETY: file opened read-write; mapping exactly its length
        let p = unsafe { mmap(std::ptr::null_mut(), len, 3, 1, f.as_raw_fd(), 0) };
        if p as isize == -1 { Err(std::io::Error::last_os_error()) } else { Ok(p) }
    }

    fn from_mapping(base: *mut u8, len: usize, cap: u64) -> Ring {
        let hdr = base as *const Header;
        // SAFETY: the caller checked len >= HEADER + cap * 48; slots follow the header
        let w = unsafe { (*hdr).written.0.load(Acquire) };
        Ring { base, len, hdr, slots: unsafe { base.add(HEADER) } as *mut Ticket, local_read: 0, cap,
            written: std::cell::Cell::new(w), seen_read: std::cell::Cell::new(w), overrun: 0 }
    }

    /// Create a ring file that must not exist yet (no symlinks followed), owner-only, with all of its
    /// pages allocated and touched now: a full /dev/shm or memory limit fails here, never later as a
    /// SIGBUS in the producer's hot path. `cap` must be a power of two.
    pub fn create(path: &str, cap: u64) -> std::io::Result<Ring> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        if !cap.is_power_of_two() || cap > MAX_RING_SLOTS { return Err(std::io::Error::other("ring capacity must be a power of two")); }
        let len = HEADER + cap as usize * std::mem::size_of::<Ticket>();
        let f = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600)
            .custom_flags(0o400000 /* O_NOFOLLOW */).open(path)?;
        // SAFETY: valid fd; reserves the file's blocks
        let rc = unsafe { posix_fallocate(f.as_raw_fd(), 0, len as i64) };
        if rc != 0 { let _ = std::fs::remove_file(path); return Err(std::io::Error::from_raw_os_error(rc)); }
        let base = Self::map_file(&f, len).inspect_err(|_| { let _ = std::fs::remove_file(path); })?;
        // Touch every page so it is resident and charged now.
        for off in (0..len).step_by(4096) {
            // SAFETY: off < len, inside the mapping
            unsafe { base.add(off).write_volatile(0) };
        }
        // SAFETY: the mapping starts with a zeroed header
        unsafe { std::ptr::addr_of!((*(base as *const Header)).cap).cast_mut().write(cap) };
        Ok(Self::from_mapping(base, len, cap))
    }

    /// Open an existing ring for reading. Its size and capacity are validated: a short, corrupt or
    /// hostile file is rejected instead of being read out of bounds.
    pub fn open(path: &str) -> std::io::Result<Ring> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new().read(true).write(true).custom_flags(0o400000).open(path)?;
        let len = f.metadata()?.len() as usize;
        if len < HEADER { return Err(std::io::Error::other("ring file too small")); }
        let base = Self::map_file(&f, len)?;
        // SAFETY: len >= HEADER
        let cap = unsafe { (*(base as *const Header)).cap };
        let fits = cap.is_power_of_two() && cap <= MAX_RING_SLOTS && HEADER + cap as usize * std::mem::size_of::<Ticket>() <= len;
        if !fits {
            // SAFETY: unmapping what was just mapped
            unsafe { munmap(base, len) };
            return Err(std::io::Error::other("ring file has an invalid capacity"));
        }
        Ok(Self::from_mapping(base, len, cap))
    }

    // SAFETY: the header is valid while the mapping exists, and it is only unmapped on drop
    fn h(&self) -> &Header { unsafe { &*self.hdr } }

    /// Producer side. Only the owning thread calls this.
    /// Keeps its own copy of the write index and of the last read index it saw, and touches the consumer's
    /// cache line only when the ring looks full: reading it on every push cost ~50 ns of cross-core traffic.
    #[inline(always)]
    pub fn push(&self, t: Ticket) {
        let h = self.h();
        if h.attached.load(Relaxed) == 0 { return; }
        let w = self.written.get();
        if w.wrapping_sub(self.seen_read.get()) >= self.cap {
            self.seen_read.set(h.read.0.load(Acquire));
            if w.wrapping_sub(self.seen_read.get()) >= self.cap {
                h.dropped.0.fetch_add(1, Relaxed);
                // Full: is anyone still reading? A dead parasite's lease runs out; stop writing.
                if clock::start() > h.lease_until.0.load(Relaxed) { h.attached.store(0, Relaxed); }
                return;
            }
        }
        // SAFETY: slot w & (cap - 1) is free: the consumer has read everything before it
        unsafe { self.slots.add((w & (self.cap - 1)) as usize).write(t) };
        self.written.set(w + 1);
        h.written.0.store(w + 1, Release);
    }
    /// Consumer: start reading from now on, and tell the producer to write.
    pub fn attach(&mut self, lease_until: u64) {
        // SAFETY: as in h(); a local reference so local_read can be assigned
        let h = unsafe { &*self.hdr };
        h.lease_until.0.store(lease_until, Relaxed);
        let w = h.written.0.load(Acquire);
        h.read.0.store(w, Release);
        self.local_read = w;
        h.attached.store(1, Release);
    }
    /// Consumer: extend the lease (a TSC value).
    pub fn renew(&self, lease_until: u64) { self.h().lease_until.0.store(lease_until, Relaxed) }
    pub fn detach(&self) { self.h().attached.store(0, Release) }
    pub fn is_attached(&self) -> bool { self.h().attached.load(Acquire) == 1 }
    /// Consumer side. Returns how many tickets it read.
    pub fn drain(&mut self, mut f: impl FnMut(Ticket)) -> u64 {
        // SAFETY: as in h(); copied to a local so `f` may borrow freely
        let h = unsafe { &*self.hdr };
        let (cap, slots) = (self.cap, self.slots);
        let w = h.written.0.load(Acquire);
        let mut r = self.local_read;
        if w < r { self.local_read = w; return 0; } // went backwards: not a well-behaved producer
        if w - r > cap { self.overrun += w - r - cap; r = w - cap; }
        let start = r;
        while r < w {
            // SAFETY: index masked to cap; slot published by the producer's Release
            f(unsafe { slots.add((r & (cap - 1)) as usize).read() });
            r += 1;
        }
        h.read.0.store(w, Release);
        self.local_read = w;
        w - start
    }
    pub fn set_tid(&self, tid: u32) { self.h().tid.store(tid, Release) }
    pub fn tid(&self) -> u32 { self.h().tid.load(Acquire) }
    pub fn set_mark_cost(&self, c: u64) { self.h().mark_cost.store(c, Release) }
    pub fn mark_cost(&self) -> u64 { self.h().mark_cost.load(Acquire) }
    pub fn dropped(&self) -> u64 { self.h().dropped.0.load(Relaxed) }
}

impl Drop for Ring {
    fn drop(&mut self) {
        // SAFETY: base/len are the mapping made in create/open, unmapped once
        unsafe { munmap(self.base, self.len) };
    }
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
