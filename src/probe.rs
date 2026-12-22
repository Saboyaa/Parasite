//! The instrumentation library: what a program links to mark its pieces of work.
//!
//! ```ignore
//! fn on_packet(p: &[u8]) {
//!     let _p = parasite::piece!("decode");
//!     // ...
//! }
//! ```
//! Each thread gets its own ring in `/dev/shm/parasite-<pid>/` on its first mark. Until a parasite
//! attaches, a mark costs two TSC reads and one relaxed load.
use crate::{clock, Ring, Ticket};
use std::{cell::{Cell, RefCell}, io::Write, sync::{atomic::{AtomicU32, Ordering::*}, Mutex}};

const RING_SLOTS: u64 = 1 << 16;
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
static NAMES: Mutex<()> = Mutex::new(());

extern "C" { fn gettid() -> u32; }

/// Directory where a process publishes its rings and piece names.
pub fn dir(pid: u32) -> String { format!("/dev/shm/parasite-{pid}") }

/// Registers a piece name once and returns its id. Called by `piece!` on first use only.
#[cold]
pub fn register(slot: &AtomicU32, name: &str) -> u16 {
    let _g = NAMES.lock().unwrap();
    let cur = slot.load(Acquire);
    if cur != 0 { return cur as u16; }
    let id = NEXT_ID.fetch_add(1, Relaxed);
    assert!(id < u16::MAX as u32, "too many pieces");
    let d = dir(std::process::id());
    let _ = std::fs::create_dir_all(&d);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(format!("{d}/names")) {
        let _ = writeln!(f, "{id} {name}");
    }
    slot.store(id, Release);
    id as u16
}

thread_local! {
    static RING: RefCell<Option<Ring>> = const { RefCell::new(None) };
    static DEPTH: Cell<u8> = const { Cell::new(0) };
    // SAFETY: gettid has no preconditions; cached because it is a syscall
    static TID: u32 = unsafe { gettid() };
    static HAS_RDPID: bool = clock::has_rdpid();
}

#[cold]
fn make_ring() -> Option<Ring> {
    let tid = TID.with(|t| *t);
    let d = dir(std::process::id());
    std::fs::create_dir_all(&d).ok()?;
    // Measure this core's mark offset BEFORE the ring file exists, so a parasite never reads it unset:
    // spin 20 ms first so the core is at full speed, then take the median of 9 batches of 1,000.
    let w = std::time::Instant::now();
    while w.elapsed() < std::time::Duration::from_millis(20) { std::hint::spin_loop(); }
    // What a mark adds to every measured duration is the span of an EMPTY piece (begin's read to drop's read),
    // not the throughput cost of a pair in a loop: the CPU overlaps them. Median of 9 batches of 1,000.
    let mut v: Vec<u64> = (0..9).map(|_| {
        let rdpid = clock::has_rdpid();
        let mut b: Vec<u64> = (0..1000).map(|_| { let (s, _) = if rdpid { clock::start_cpu() } else { clock::end() }; let (e, _) = clock::end(); e - s }).collect();
        b.sort();
        b[500]
    }).collect();
    v.sort();
    // build under a temporary name and rename, so the file appears complete
    let tmp = format!("{d}/.t-{tid}");
    let r = Ring::create(&tmp, RING_SLOTS).ok()?;
    r.set_tid(tid);
    r.set_mark_cost(v[4]);
    std::fs::rename(&tmp, format!("{d}/t-{tid}")).ok()?;
    Some(r)
}

/// A piece in progress. Dropping it records the ticket.
pub struct Piece { start: u64, start_tid: u32, id: u16, depth: u8, start_cpu: u16 }

impl Piece {
    /// Raw TSC at the start of this piece (tests use it to write answer keys).
    pub fn start_tsc(&self) -> u64 { self.start }
    #[inline(always)]
    pub fn begin(id: u16) -> Piece {
        if !cfg!(feature = "enabled") { return Piece { start: 0, start_tid: 0, id: 0, depth: 0, start_cpu: 0 }; }
        let depth = DEPTH.with(|d| { let v = d.get(); d.set(v.saturating_add(1)); v });
        // rdtsc + rdpid when available (does not stall the pipeline); rdtscp otherwise
        let (start, cpu) = if HAS_RDPID.with(|h| *h) { clock::start_cpu() } else { clock::end() };
        Piece { start, start_tid: TID.with(|t| *t), id, depth, start_cpu: cpu as u16 }
    }
}

impl Drop for Piece {
    #[inline(always)]
    fn drop(&mut self) {
        if !cfg!(feature = "enabled") { return; }
        let (end, cpu) = clock::end();
        DEPTH.with(|d| d.set(self.depth));
        let t = Ticket { start: self.start, end, start_tid: self.start_tid, piece: self.id, depth: self.depth, _pad: 0,
            start_cpu: self.start_cpu, end_cpu: cpu as u16, _pad2: 0 };
        RING.with(|r| {
            let mut r = r.borrow_mut();
            if r.is_none() { *r = make_ring(); }
            if let Some(r) = r.as_ref() { r.push(t) }
        });
    }
}

/// Makes sure this thread's ring exists, so a parasite can attach before the first piece.
pub fn register_thread() { RING.with(|r| { let mut r = r.borrow_mut(); if r.is_none() { *r = make_ring(); } }) }

/// For tests and benchmarks: wait until a parasite attaches to this thread's ring.
pub fn wait_attached(timeout: std::time::Duration) -> bool {
    register_thread();
    let t0 = std::time::Instant::now();
    loop {
        if RING.with(|r| r.borrow().as_ref().map_or(false, |r| r.is_attached())) { return true; }
        if t0.elapsed() > timeout { return false; }
        std::thread::sleep(std::time::Duration::from_micros(100));
    }
}

/// Removes this process's directory. Call at exit (rings stay mapped until then).
pub fn cleanup() { let _ = std::fs::remove_dir_all(dir(std::process::id())); }

/// Id for a piece name, registering it on first use. Compiled out without the `enabled` feature.
#[inline(always)]
pub fn id_for(slot: &AtomicU32, name: &str) -> u16 {
    if !cfg!(feature = "enabled") { return 0; }
    let id = slot.load(Relaxed) as u16;
    if id != 0 { id } else { register(slot, name) }
}

/// Marks a piece of work until the end of the enclosing scope: `let _p = parasite::piece!("name");`
/// Build with `default-features = false` and every mark compiles to nothing.
#[macro_export]
macro_rules! piece {
    ($name:literal) => {{
        static ID: ::std::sync::atomic::AtomicU32 = ::std::sync::atomic::AtomicU32::new(0);
        $crate::probe::Piece::begin($crate::probe::id_for(&ID, $name))
    }};
}
