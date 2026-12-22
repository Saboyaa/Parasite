//! Hardware counters read from user space with `rdpmc`, for the thread that opened them.
//! Opt-in (PARASITE_HW=1): three rdpmc reads per mark cost far more than the TSC alone.
//! On hybrid CPUs the counters belong to the core type the thread started on; if the thread
//! moves to the other type, `read` returns None for that piece.
use std::sync::atomic::{compiler_fence, Ordering};

extern "C" {
    fn syscall(n: i64, ...) -> i64;
    fn mmap(a: *mut u8, n: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut u8;
}

/// Generic hardware events: CPU_CYCLES, INSTRUCTIONS, CACHE_MISSES (last level), and CPU_CYCLES again
/// counting only kernel mode: kernel work no tracepoint showed (NMIs, irq_work...) lands there.
const EVENTS: [(u64, u64); 4] = [(0, 0), (1, 0), (3, 0), (0, EXCLUDE_USER)];
const EXCLUDE_USER: u64 = 1 << 4;
pub const N: usize = 4;

pub struct Counters { pages: [*const u8; N] }

/// PMU type for the core this thread runs on, for hybrid CPUs (0 = generic hardware type).
fn pmu_type() -> u64 {
    let (_, cpu) = crate::clock::end();
    for pmu in ["cpu_core", "cpu_atom"] {
        let Ok(list) = std::fs::read_to_string(format!("/sys/devices/{pmu}/cpus")) else { continue };
        let inside = list.trim().split(',').any(|r| match r.split_once('-') {
            Some((a, b)) => (a.parse().unwrap_or(u32::MAX)..=b.parse().unwrap_or(0)).contains(&cpu),
            None => r.parse() == Ok(cpu),
        });
        if inside { return std::fs::read_to_string(format!("/sys/devices/{pmu}/type")).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0); }
    }
    0
}

impl Counters {
    pub fn open() -> Result<Counters, String> {
        #[repr(C)]
        struct Attr { kind: u32, size: u32, config: u64, rest: [u64; 13] }
        let ext = pmu_type() << 32;
        let mut pages = [std::ptr::null(); N];
        for (i, (ev, flags)) in EVENTS.iter().enumerate() {
            // PERF_TYPE_HARDWARE with the hybrid PMU in the upper config bits; pid=0, cpu=-1: this thread anywhere
            let mut rest = [0u64; 13];
            rest[3] = *flags; // attr.flags sits at byte 40
            let a = Attr { kind: 0, size: 128, config: ev | ext, rest };
            // SAFETY: attr is 128 bytes and outlives the call
            let fd = unsafe { syscall(298, &a as *const Attr, 0i32, -1i32, -1i32, 0u64) } as i32;
            if fd < 0 { return Err(format!("hardware counter {ev}: {}", std::io::Error::last_os_error())); }
            // SAFETY: maps the control page of the counter just opened
            let p = unsafe { mmap(std::ptr::null_mut(), 4096, 1, 1, fd, 0) };
            if p as isize == -1 { return Err("mmap of a counter page failed".into()); }
            pages[i] = p;
        }
        let c = Counters { pages };
        if c.read().is_none() { return Err("rdpmc is not allowed here (check /sys/bus/event_source/devices/cpu*/rdpmc)".into()); }
        Ok(c)
    }

    /// Current values, or None if the kernel says user rdpmc is not possible right now.
    #[inline(always)]
    pub fn read(&self) -> Option<[u64; N]> {
        let mut out = [0u64; N];
        for (i, p) in self.pages.iter().enumerate() {
            // SAFETY: each page is a live perf_event_mmap_page; fields read under its seqlock as the ABI documents
            unsafe {
                loop {
                    let lock = std::ptr::read_volatile(p.add(8) as *const u32);
                    compiler_fence(Ordering::Acquire);
                    let idx = std::ptr::read_volatile(p.add(12) as *const u32);
                    let offset = std::ptr::read_volatile(p.add(16) as *const i64);
                    let caps = std::ptr::read_volatile(p.add(40) as *const u64);
                    let width = std::ptr::read_volatile(p.add(48) as *const u16);
                    if caps & (1 << 2) == 0 || idx == 0 { return None; } // cap_user_rdpmc
                    let raw = rdpmc(idx - 1) as i64;
                    let sh = 64 - width as u32;
                    let v = offset.wrapping_add((raw << sh) >> sh);
                    compiler_fence(Ordering::Acquire);
                    if std::ptr::read_volatile(p.add(8) as *const u32) == lock { out[i] = v as u64; break; }
                }
            }
        }
        Some(out)
    }
}

#[inline(always)]
unsafe fn rdpmc(c: u32) -> u64 {
    let (lo, hi): (u32, u32);
    std::arch::asm!("rdpmc", in("ecx") c, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    ((hi as u64) << 32) | lo as u64
}
