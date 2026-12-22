//! TSC timestamps and their exact conversion to the kernel's perf clock.
//! The kernel publishes time_zero/time_mult/time_shift in every perf mmap page; with them a raw
//! `rdtsc` value converts to the same clock that tracepoint samples carry, with no calibration.
use std::arch::x86_64::{__rdtscp, _mm_lfence, _rdtsc};

extern "C" {
    fn syscall(n: i64, ...) -> i64;
    fn mmap(a: *mut u8, n: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut u8;
    fn munmap(a: *mut u8, n: usize) -> i32;
    fn close(fd: i32) -> i32;
}

/// Start mark. Not fenced: the CPU may read it a few dozen cycles early, which costs far less
/// than a fence (measured: fences doubled the pair's cost). See `clockcheck`.
#[inline(always)]
pub fn start() -> u64 {
    // SAFETY: rdtsc has no memory effects; x86-64 always has it
    unsafe { _rdtsc() }
}

/// End mark: rdtscp waits for earlier instructions to finish, and returns the CPU number (TSC_AUX).
#[inline(always)]
pub fn end() -> (u64, u32) {
    let mut aux = 0u32;
    // SAFETY: aux is a valid out-pointer
    let t = unsafe { __rdtscp(&mut aux) };
    (t, aux & 0xfff)
}

/// Start mark with the CPU number: rdtsc (does not wait for earlier instructions) plus rdpid (reads
/// TSC_AUX without serializing). Cheaper than rdtscp on the program's throughput. Needs the rdpid flag.
#[inline(always)]
pub fn start_cpu() -> (u64, u32) {
    let cpu: u64;
    // SAFETY: rdpid only writes the named register; callers check the rdpid CPU flag via `has_rdpid`
    unsafe { std::arch::asm!("rdpid {}", out(reg) cpu, options(nomem, nostack, preserves_flags)) };
    (start(), (cpu & 0xfff) as u32)
}

/// Whether this CPU has rdpid (CPUID leaf 7, ECX bit 22).
pub fn has_rdpid() -> bool {
    std::arch::x86_64::__cpuid_count(7, 0).ecx & (1 << 22) != 0
}

/// Fenced variants, for comparison in `clockcheck`.
#[inline(always)]
pub fn start_fenced() -> u64 { unsafe { _mm_lfence(); let t = _rdtsc(); _mm_lfence(); t } }

/// Conversion parameters read from a perf mmap page.
#[derive(Clone, Copy, Debug)]
pub struct Clock { shift: u16, mult: u32, zero: u64, short: bool, cycles: u64, mask: u64 }

impl Clock {
    /// Reads the parameters from a perf page already mapped (the parasite's kernel rings).
    /// # Safety
    /// `page` must point to a live perf_event_mmap_page.
    pub unsafe fn from_page(page: *const u8) -> Option<Clock> {
        let caps = *(page.add(40) as *const u64);
        if caps & (1 << 4) == 0 { return None; } // cap_user_time_zero
        Some(Clock {
            shift: *(page.add(50) as *const u16), mult: *(page.add(52) as *const u32), zero: *(page.add(64) as *const u64),
            short: caps & (1 << 5) != 0, cycles: *(page.add(80) as *const u64), mask: *(page.add(88) as *const u64),
        })
    }

    /// Opens a dummy software event on this thread just to read the parameters. Works without root
    /// when perf_event_paranoid <= 2.
    pub fn open() -> Result<Clock, String> {
        #[repr(C)]
        struct Attr { kind: u32, size: u32, config: u64, rest: [u64; 13] }
        let a = Attr { kind: 1, size: 128, config: 9, rest: [0; 13] }; // PERF_TYPE_SOFTWARE, PERF_COUNT_SW_DUMMY
        // SAFETY: attr is 128 bytes and outlives the call; pid=0 (this thread), cpu=-1
        let fd = unsafe { syscall(298, &a as *const Attr, 0i32, -1i32, -1i32, 0u64) } as i32;
        if fd < 0 { return Err(format!("perf_event_open for the clock failed: {}", std::io::Error::last_os_error())); }
        // SAFETY: maps only the control page, read-only, of the event just opened
        let p = unsafe { mmap(std::ptr::null_mut(), 4096, 1, 1, fd, 0) };
        if p as isize == -1 { unsafe { close(fd) }; return Err("mmap of the clock page failed".into()); }
        // SAFETY: p is a live perf page until munmap below
        let c = unsafe { Clock::from_page(p) };
        unsafe { munmap(p, 4096); close(fd); }
        c.ok_or_else(|| "this kernel does not publish TSC conversion (cap_user_time_zero)".into())
    }

    /// TSC value to perf-clock nanoseconds.
    #[inline]
    pub fn to_ns(&self, tsc: u64) -> u64 {
        let cyc = if self.short { self.cycles.wrapping_add(tsc.wrapping_sub(self.cycles) & self.mask) } else { tsc };
        let (q, r) = (cyc >> self.shift, cyc & ((1u64 << self.shift) - 1));
        self.zero.wrapping_add(q.wrapping_mul(self.mult as u64)).wrapping_add((r * self.mult as u64) >> self.shift)
    }

    /// A TSC difference in nanoseconds.
    #[inline]
    pub fn delta_ns(&self, cycles: u64) -> u64 { ((cycles as u128 * self.mult as u128) >> self.shift) as u64 }
}
