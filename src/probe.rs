//! The instrumentation library: what a program links to mark its pieces of work.
//!
//! ```ignore
//! fn on_packet(p: &[u8]) {
//!     let _p = parasite::piece!("decode");
//!     // ...
//! }
//! ```
//! Each thread gets its own ring in `/dev/shm/parasite-<pid>/` on its first mark (or at
//! [`register_thread`]). The library never blocks, panics or retries in the hot path: if a ring cannot
//! be created the thread's marks are switched off for good, and every failure is silent to the program.
use crate::{clock, hw::Counters, Ring, Ticket, FLAG_ASYNC, FLAG_HW};
use std::{
    cell::{Cell, RefCell},
    future::Future,
    io::Write,
    marker::PhantomData,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering::*},
        Mutex, Once,
    },
    task::{Context, Poll},
};

const RING_SLOTS: u64 = 1 << 16;
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
static NAMES: Mutex<()> = Mutex::new(());
/// Set when the process directory cannot be made safe: every thread stays off.
static PROCESS_OFF: AtomicBool = AtomicBool::new(false);
static DIR_READY: Once = Once::new();
static AT_FORK: Once = Once::new();

extern "C" {
    fn gettid() -> u32;
    fn getuid() -> u32;
    fn pthread_atfork(prepare: Option<extern "C" fn()>, parent: Option<extern "C" fn()>, child: Option<extern "C" fn()>) -> i32;
}

/// Directory where a process publishes its rings and piece names.
pub fn dir(pid: u32) -> String { format!("/dev/shm/parasite-{pid}") }

/// This process's start time (field 22 of /proc/self/stat), to tell our directory from a stale one
/// left by an earlier process that had the same pid.
fn process_start() -> String {
    std::fs::read_to_string("/proc/self/stat").ok()
        .and_then(|s| s.rsplit_once(')').map(|(_, rest)| rest.split_whitespace().nth(19).unwrap_or("?").to_string()))
        .unwrap_or_else(|| "?".into())
}

/// Make the process directory safe to use, once: created owner-only, never a symlink, owned by us,
/// and emptied if an earlier process with the same pid left it behind.
fn ensure_dir() -> bool {
    DIR_READY.call_once(|| {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let d = dir(std::process::id());
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&d);
        // SAFETY: getuid has no preconditions
        let uid = unsafe { getuid() };
        let ok = std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0);
        if !ok { PROCESS_OFF.store(true, Relaxed); return; }
        let start = process_start();
        let marker = format!("{d}/start");
        if std::fs::read_to_string(&marker).ok().as_deref() != Some(start.as_str()) {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.flatten() {
                    let n = e.file_name().into_string().unwrap_or_default();
                    if n == "names" || n == "start" || n.starts_with("t-") || n.starts_with(".t-") { let _ = std::fs::remove_file(e.path()); }
                }
            }
            if write_new(&marker, start.as_bytes()).is_err() { PROCESS_OFF.store(true, Relaxed); }
        }
    });
    !PROCESS_OFF.load(Relaxed)
}

/// Create or append to a file in our directory without following symlinks.
fn write_new(path: &str, data: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().create(true).append(true).mode(0o600).custom_flags(0o400000).open(path)?.write_all(data)
}

/// Registers a piece name once and returns its id, or 0 (marks off) if it cannot. Called by `piece!` on first use only.
#[cold]
pub fn register(slot: &AtomicU32, name: &str) -> u16 {
    let Ok(_g) = NAMES.lock() else { return 0 };
    let cur = slot.load(Acquire);
    if cur != 0 { return cur as u16; }
    if !ensure_dir() { return 0; }
    let id = NEXT_ID.fetch_add(1, Relaxed);
    if id >= u16::MAX as u32 { return 0; }
    let d = dir(std::process::id());
    if write_new(&format!("{d}/names"), format!("{id} {name}\n").as_bytes()).is_err() { return 0; }
    slot.store(id, Release);
    id as u16
}

/// A ring this thread owns: unmapped and its file removed when the thread exits.
struct OwnedRing { ring: Ring, path: String }
impl Drop for OwnedRing {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.path); }
}

enum Slot { Uninit, Ready(OwnedRing), Off }

thread_local! {
    static RING: RefCell<Slot> = const { RefCell::new(Slot::Uninit) };
    static DEPTH: Cell<u8> = const { Cell::new(0) };
    static TID: Cell<u32> = const { Cell::new(0) };
    static RDPID: Cell<bool> = const { Cell::new(false) };
    /// Hardware counters for this thread, when PARASITE_HW=1 (read with rdpmc at each mark).
    static HW: RefCell<Option<Counters>> = const { RefCell::new(None) };
}

/// After fork, the child's copy of the forking thread must not write into the parent's ring.
extern "C" fn after_fork_in_child() {
    let _ = RING.try_with(|r| {
        if let Ok(mut r) = r.try_borrow_mut() {
            // Forget, not drop: dropping would unmap and delete the parent's ring file.
            std::mem::forget(std::mem::replace(&mut *r, Slot::Off));
        }
    });
    let _ = HW.try_with(|h| { if let Ok(mut h) = h.try_borrow_mut() { std::mem::forget(h.take()); } });
}

/// Set up this thread: tid, rdpid, counters and ring. Any failure switches the thread off for good.
#[cold]
#[inline(never)]
fn init_thread(slot: &mut Slot) {
    AT_FORK.call_once(|| {
        // SAFETY: registers a plain function; no preconditions
        unsafe { pthread_atfork(None, None, Some(after_fork_in_child)) };
    });
    // SAFETY: gettid has no preconditions; cached because it is a syscall
    let tid = unsafe { gettid() };
    let _ = TID.try_with(|t| t.set(tid));
    let rdpid = clock::has_rdpid();
    let _ = RDPID.try_with(|r| r.set(rdpid));
    if std::env::var("PARASITE_HW").is_ok_and(|v| v == "1") {
        let _ = HW.try_with(|h| { if let Ok(mut h) = h.try_borrow_mut() { *h = Counters::open().ok(); } });
    }
    *slot = match make_ring(tid, rdpid) { Some(r) => Slot::Ready(r), None => Slot::Off };
}

#[cold]
fn make_ring(tid: u32, rdpid: bool) -> Option<OwnedRing> {
    if !ensure_dir() { return None; }
    let d = dir(std::process::id());
    // Measure this core's mark offset BEFORE the ring file exists, so a parasite never reads it unset:
    // spin 20 ms first so the core is at full speed.
    let w = std::time::Instant::now();
    while w.elapsed() < std::time::Duration::from_millis(20) { std::hint::spin_loop(); }
    // What a mark adds to every measured duration is the span of an EMPTY piece (begin's read to drop's read),
    // not the throughput cost of a pair in a loop: the CPU overlaps them. Median of 9 batches of 1,000.
    let mut v: Vec<u64> = (0..9).map(|_| {
        let mut b: Vec<u64> = (0..1000).map(|_| { let (s, _) = now_cpu(rdpid); let (e, _) = clock::end(); e.wrapping_sub(s).min(1 << 20) }).collect();
        b.sort();
        b[500]
    }).collect();
    v.sort();
    // build under a temporary name and rename, so the file appears complete
    let tmp = format!("{d}/.t-{tid}");
    let path = format!("{d}/t-{tid}");
    let _ = std::fs::remove_file(&tmp);
    let ring = Ring::create(&tmp, RING_SLOTS).ok()?;
    ring.set_tid(tid);
    ring.set_mark_cost(v[4]);
    if std::fs::rename(&tmp, &path).is_err() { let _ = std::fs::remove_file(&tmp); return None; }
    Some(OwnedRing { ring, path })
}

#[inline(always)]
fn now_cpu(rdpid: bool) -> (u64, u32) { if rdpid { clock::start_cpu() } else { clock::end() } }

/// Push a ticket into this thread's ring, setting the thread up on first use. Never panics.
#[inline(always)]
fn push(t: Ticket) {
    let _ = RING.try_with(|r| {
        let Ok(mut r) = r.try_borrow_mut() else { return };
        if matches!(*r, Slot::Uninit) { init_thread(&mut r); }
        if let Slot::Ready(o) = &*r { o.ring.push(t) }
    });
}

#[inline(always)]
fn read_hw() -> Option<[u64; 4]> {
    HW.try_with(|h| h.try_borrow().ok().and_then(|h| h.as_ref().and_then(|c| c.read()))).ok().flatten()
}

/// A piece in progress. Dropping it records the ticket. Not `Send`: a piece must end on the thread
/// that started it (use [`traced!`](crate::traced) across `.await`).
pub struct Piece { start: u64, start_tid: u32, id: u16, depth: u8, start_cpu: u16, hw: [u64; 4], has_hw: bool, _not_send: PhantomData<*const ()> }

fn delta32(a: [u64; 4], b: [u64; 4]) -> [u32; 4] { [0, 1, 2, 3].map(|i| b[i].wrapping_sub(a[i]).min(u32::MAX as u64) as u32) }

impl Piece {
    const OFF: Piece = Piece { start: 0, start_tid: 0, id: 0, depth: 0, start_cpu: 0, hw: [0; 4], has_hw: false, _not_send: PhantomData };
    /// Raw TSC at the start of this piece (tests use it to write answer keys).
    pub fn start_tsc(&self) -> u64 { self.start }
    #[inline(always)]
    pub fn begin(id: u16) -> Piece {
        if !cfg!(feature = "enabled") || id == 0 { return Piece::OFF; }
        let Ok(depth) = DEPTH.try_with(|d| { let v = d.get(); d.set(v.saturating_add(1)); v }) else { return Piece::OFF };
        let hw = read_hw();
        // rdtsc + rdpid when available (does not stall the pipeline); rdtscp otherwise
        let (start, cpu) = now_cpu(RDPID.try_with(Cell::get).unwrap_or(false));
        Piece { start, start_tid: TID.try_with(Cell::get).unwrap_or(0), id, depth, start_cpu: cpu as u16,
            hw: hw.unwrap_or([0; 4]), has_hw: hw.is_some(), _not_send: PhantomData }
    }
}

impl Drop for Piece {
    #[inline(always)]
    fn drop(&mut self) {
        if !cfg!(feature = "enabled") || self.id == 0 { return; }
        let (end, cpu) = clock::end();
        let hw = if self.has_hw { read_hw() } else { None };
        let _ = DEPTH.try_with(|d| d.set(self.depth));
        push(Ticket { start: self.start, end, start_tid: self.start_tid, piece: self.id, depth: self.depth,
            flags: if hw.is_some() { FLAG_HW } else { 0 }, start_cpu: self.start_cpu, end_cpu: cpu as u16, running: 0,
            hw: hw.map_or([0; 4], |h| delta32(self.hw, h)) });
    }
}

/// A future measured across its `.await`s: total span, time actually being polled, and number of polls.
/// Build it with `parasite::traced!("name", fut)`. Works with any executor (Tokio included).
pub struct Traced<F> { inner: F, id: u16, start: u64, start_tid: u32, start_cpu: u16, running: u64, polls: u32 }

impl<F: Future> Traced<F> {
    pub fn new(id: u16, inner: F) -> Self { Traced { inner, id, start: 0, start_tid: 0, start_cpu: 0, running: 0, polls: 0 } }
}

impl<F: Future> Future for Traced<F> {
    type Output = F::Output;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: `inner` is never moved out of the pinned struct; the other fields are plain data
        let this = unsafe { self.get_unchecked_mut() };
        if !cfg!(feature = "enabled") || this.id == 0 {
            // SAFETY: as above; `inner` stays where it is
            return unsafe { Pin::new_unchecked(&mut this.inner) }.poll(cx);
        }
        let (t0, cpu) = now_cpu(RDPID.try_with(Cell::get).unwrap_or(false));
        if this.polls == 0 { this.start = t0; this.start_cpu = cpu as u16; this.start_tid = TID.try_with(Cell::get).unwrap_or(0); }
        // SAFETY: as above; `inner` stays where it is
        let r = unsafe { Pin::new_unchecked(&mut this.inner) }.poll(cx);
        let (t1, cpu1) = clock::end();
        this.running = this.running.saturating_add(t1.wrapping_sub(t0).min(u32::MAX as u64));
        this.polls = this.polls.saturating_add(1);
        if r.is_ready() {
            push(Ticket { start: this.start, end: t1, start_tid: this.start_tid, piece: this.id, depth: 0, flags: FLAG_ASYNC,
                start_cpu: this.start_cpu, end_cpu: cpu1 as u16, running: this.running.min(u32::MAX as u64) as u32, hw: [this.polls, 0, 0, 0] });
        }
        r
    }
}

/// Wraps a future: `parasite::traced!("fetch", client.get(url)).await`.
#[macro_export]
macro_rules! traced {
    ($name:literal, $fut:expr) => {{
        static ID: ::std::sync::atomic::AtomicU32 = ::std::sync::atomic::AtomicU32::new(0);
        $crate::probe::Traced::new($crate::probe::id_for(&ID, $name), $fut)
    }};
}

/// Set up this thread's ring now (it spins ~20 ms to calibrate), so the first real piece pays nothing.
/// Call it when the thread starts, for example from Tokio's `on_thread_start`.
pub fn register_thread() {
    if !cfg!(feature = "enabled") { return; }
    let _ = RING.try_with(|r| { if let Ok(mut r) = r.try_borrow_mut() { if matches!(*r, Slot::Uninit) { init_thread(&mut r); } } });
}

/// For tests and benchmarks: wait until a parasite attaches to this thread's ring.
pub fn wait_attached(timeout: std::time::Duration) -> bool {
    register_thread();
    let t0 = std::time::Instant::now();
    loop {
        let attached = RING.try_with(|r| r.try_borrow().ok().is_some_and(|r| matches!(&*r, Slot::Ready(o) if o.ring.is_attached()))).unwrap_or(false);
        if attached { return true; }
        if t0.elapsed() > timeout { return false; }
        std::thread::sleep(std::time::Duration::from_micros(100));
    }
}

/// Whether a parasite is attached to this thread's ring right now.
pub fn attached_now() -> bool {
    RING.try_with(|r| r.try_borrow().ok().is_some_and(|r| matches!(&*r, Slot::Ready(o) if o.ring.is_attached()))).unwrap_or(false)
}

/// Removes this process's directory. Rings already mapped keep working until their threads exit.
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
