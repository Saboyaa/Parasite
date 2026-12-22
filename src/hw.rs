//! Hardware counters read from user space with `rdpmc`, for the thread that opened them.
//! Opt-in (PARASITE_HW=1): four rdpmc reads per mark cost far more than the TSC alone.
//!
//! On hybrid CPUs (P-cores and E-cores have different PMUs) a counter index valid on one core type
//! can be invalid on the other, and `rdpmc` with an invalid index faults. So counters are only
//! enabled when the thread's allowed cores are all of one type; otherwise `open` refuses.
use std::sync::atomic::{compiler_fence, Ordering};

extern "C" {
    fn syscall(n: i64, ...) -> i64;
    fn mmap(a: *mut u8, n: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut u8;
    fn munmap(a: *mut u8, n: usize) -> i32;
    fn close(fd: i32) -> i32;
}

/// Generic hardware events: CPU_CYCLES, INSTRUCTIONS, CACHE_MISSES (last level), and CPU_CYCLES again
/// counting only kernel mode: kernel work no tracepoint showed (NMIs, irq_work...) lands there.
const EVENTS: [(u64, u64); 4] = [(0, 0), (1, 0), (3, 0), (0, EXCLUDE_USER)];
const EXCLUDE_USER: u64 = 1 << 4;
pub const N: usize = 4;

pub struct Counters { pages: [*mut u8; N], fds: [i32; N] }

/// Parse a kernel cpu list such as "0-3,8".
fn parse_cpus(list: &str) -> Vec<u32> {
    list.trim().split(',').filter(|r| !r.is_empty()).flat_map(|r| match r.split_once('-') {
        Some((a, b)) => (a.parse().unwrap_or(1)..=b.parse().unwrap_or(0)).collect::<Vec<u32>>(),
        None => r.parse().ok().into_iter().collect(),
    }).collect()
}

/// PMU type to use for this thread: 0 (generic) on a non-hybrid CPU; on a hybrid CPU, the type of
/// the one core type all its allowed cores belong to, or an error if they mix types.
fn pmu_type() -> Result<u64, String> {
    let hybrid: Vec<(u64, Vec<u32>)> = ["cpu_core", "cpu_atom"].iter().filter_map(|pmu| {
        let cpus = parse_cpus(&std::fs::read_to_string(format!("/sys/devices/{pmu}/cpus")).ok()?);
        let ty = std::fs::read_to_string(format!("/sys/devices/{pmu}/type")).ok()?.trim().parse().ok()?;
        Some((ty, cpus))
    }).collect();
    if hybrid.is_empty() { return Ok(0); }
    let allowed = crate::allowed_cores();
    hybrid.iter().find(|(_, cpus)| allowed.iter().all(|c| cpus.contains(c)))
        .map(|(ty, _)| *ty)
        .ok_or_else(|| "hybrid CPU: pin the thread to cores of one type to use hardware counters".into())
}

impl Counters {
    pub fn open() -> Result<Counters, String> {
        #[repr(C)]
        struct Attr { kind: u32, size: u32, config: u64, rest: [u64; 13] }
        let ext = pmu_type()? << 32;
        // Built up as we go, so Drop releases whatever was opened if a later step fails.
        let mut c = Counters { pages: [std::ptr::null_mut(); N], fds: [-1; N] };
        for (i, (ev, flags)) in EVENTS.iter().enumerate() {
            // PERF_TYPE_HARDWARE with the hybrid PMU in the upper config bits; pid=0, cpu=-1: this thread anywhere
            let mut rest = [0u64; 13];
            rest[3] = *flags; // attr.flags sits at byte 40
            let a = Attr { kind: 0, size: 128, config: ev | ext, rest };
            // SAFETY: attr is 128 bytes and outlives the call
            let fd = unsafe { syscall(298, &a as *const Attr, 0i32, -1i32, -1i32, 0u64) } as i32;
            if fd < 0 { return Err(format!("hardware counter {ev}: {}", std::io::Error::last_os_error())); }
            c.fds[i] = fd;
            // SAFETY: maps the control page of the counter just opened
            let p = unsafe { mmap(std::ptr::null_mut(), 4096, 1, 1, fd, 0) };
            if p as isize == -1 { return Err("mmap of a counter page failed".into()); }
            c.pages[i] = p;
        }
        if c.read().is_none() { return Err("rdpmc is not allowed here (check /sys/bus/event_source/devices/cpu*/rdpmc)".into()); }
        Ok(c)
    }

    /// Current values, or None if the kernel says user rdpmc is not possible right now.
    #[inline(always)]
    pub fn read(&self) -> Option<[u64; N]> {
        let mut out = [0u64; N];
        for (i, p) in self.pages.iter().enumerate() {
            // SAFETY: each page is a live perf_event_mmap_page; fields read under its seqlock as the ABI
            // documents. The index is valid for this core type because `open` checked the affinity.
            unsafe {
                loop {
                    let lock = std::ptr::read_volatile(p.add(8) as *const u32);
                    compiler_fence(Ordering::Acquire);
                    let idx = std::ptr::read_volatile(p.add(12) as *const u32);
                    let offset = std::ptr::read_volatile(p.add(16) as *const i64);
                    let caps = std::ptr::read_volatile(p.add(40) as *const u64);
                    let width = std::ptr::read_volatile(p.add(48) as *const u16);
                    // cap_user_rdpmc off, counter not scheduled (multiplexed), or a torn read
                    if caps & (1 << 2) == 0 || idx == 0 || width == 0 || width > 64 { return None; }
                    let raw = rdpmc(idx - 1) as i64;
                    let sh = 64 - width as u32;
                    let v = offset.wrapping_add(raw.wrapping_shl(sh).wrapping_shr(sh));
                    compiler_fence(Ordering::Acquire);
                    if std::ptr::read_volatile(p.add(8) as *const u32) == lock { out[i] = v as u64; break; }
                }
            }
        }
        Some(out)
    }
}

impl Drop for Counters {
    fn drop(&mut self) {
        for i in 0..N {
            // SAFETY: each page and fd was obtained in `open` and is released exactly once
            unsafe {
                if !self.pages[i].is_null() { munmap(self.pages[i], 4096); }
                if self.fds[i] >= 0 { close(self.fds[i]); }
            }
        }
    }
}

/// # Safety
/// `c` must be a counter index the kernel published for this core (see `read`).
#[inline(always)]
unsafe fn rdpmc(c: u32) -> u64 {
    let (lo, hi): (u32, u32);
    std::arch::asm!("rdpmc", in("ecx") c, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    ((hi as u64) << 32) | lo as u64
}
