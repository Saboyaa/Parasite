//! Live kernel events for one core, without the perf tool or eBPF: perf_event_open on
//! tracepoints, all writing into a single mmap ring that the kernel fills and the parasite drains.
use std::sync::atomic::{AtomicU64, Ordering::*};

extern "C" {
    fn syscall(n: i64, ...) -> i64;
    fn mmap(a: *mut u8, n: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut u8;
    fn ioctl(fd: i32, req: u64, ...) -> i32;
}
const SYS_PERF_EVENT_OPEN: i64 = 298;
const PERF_TYPE_TRACEPOINT: u32 = 2;
const IOC_SET_OUTPUT: u64 = 0x2405;
const SAMPLE: u64 = (1 << 1) | (1 << 2) | (1 << 10); // TID, TIME, RAW
const PAGE: usize = 4096;
/// Softirq vector names, in kernel order.
const SOFTIRQ: [&str; 10] = ["HI", "TIMER", "NET_TX", "NET_RX", "BLOCK", "IRQ_POLL", "TASKLET", "SCHED", "HRTIMER", "RCU"];
const DATA_PAGES: usize = 1024; // 4 MiB ring

#[repr(C)]
#[derive(Default)]
struct Attr {
    kind: u32, size: u32, config: u64, period: u64, sample: u64, read_format: u64, flags: u64,
    wakeup: u32, bp: u32, c1: u64, c2: u64, branch: u64, regs_user: u64, stack_user: u32, clockid: i32,
    regs_intr: u64, aux_wm: u32, max_stack: u16, r1: u16, aux_sample: u32, r2: u32, sig: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// `prev` left the CPU, `next` came in (thread ids).
    Switch { prev: u32, next: u32, next_comm: String },
    PageFault { tid: u32 },
    /// Hard IRQ handler, softirq, or an irq_vectors entry (timer, IPIs...).
    Enter(String),
    Exit,
    /// The core entered idle state `name` (C1E, C6...), or left idle (`None`).
    Idle(Option<String>),
    /// Thread `tid` was made runnable.
    Wakeup { tid: u32 },
}

enum Kind { Switch { prev_pid: usize, next_pid: usize, next_comm: usize }, Fault, Irq { name: usize }, Softirq { vec: usize }, Vector(String), Exit, Idle { state: usize }, Wakeup { pid: usize } }

fn offset(fmt: &str, field: &str) -> usize {
    fmt.lines().find(|l| l.contains(&format!(" {field};")) || l.contains(&format!(" {field}[")))
        .and_then(|l| l.split("offset:").nth(1)).and_then(|r| r.split(';').next()).and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("field {field} is not in the event format"))
}

pub struct Kernel { base: *mut u8, data: usize, size: u64, kinds: std::collections::HashMap<u16, Kind>, pub lost: u64, _fds: Vec<i32>, pub clock: Option<crate::clock::Clock>, pub skipped: Vec<String>, idle_names: Vec<String> }
// SAFETY: only the parasite reads the ring; the kernel writes the other side
unsafe impl Send for Kernel {}

impl Kernel {
    /// Opens the tracepoints on `cpu`. Needs perf_event_paranoid <= -1 and a readable tracefs, or root.
    pub fn open(cpu: i32) -> Result<Kernel, String> {
        let root = "/sys/kernel/tracing/events";
        let mut names = vec!["sched/sched_switch".to_string(), "exceptions/page_fault_user".into(), "irq/irq_handler_entry".into(),
            "irq/irq_handler_exit".into(), "irq/softirq_entry".into(), "irq/softirq_exit".into(), "power/cpu_idle".into(), "sched/sched_wakeup".into()];
        let mut v: Vec<String> = std::fs::read_dir(format!("{root}/irq_vectors")).map_err(|e| format!("cannot read tracefs: {e}"))?
            .filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.ends_with("_entry") || n.ends_with("_exit")).collect();
        v.sort();
        names.extend(v.into_iter().map(|n| format!("irq_vectors/{n}")));
        let (mut fds, mut kinds, mut skipped) = (vec![], std::collections::HashMap::new(), vec![]);
        // Interrupt vectors come in entry/exit pairs; if the kernel refuses either half, drop the pair
        // (an entry without its exit would corrupt the nesting). Scheduler and fault events are required.
        let mut opened: Vec<(String, i32, u16, Kind)> = vec![];
        for n in &names {
            let fmt = std::fs::read_to_string(format!("{root}/{n}/format")).map_err(|e| format!("{n}: {e}"))?;
            let id: u64 = std::fs::read_to_string(format!("{root}/{n}/id")).unwrap().trim().parse().unwrap();
            let kind = match n.as_str() {
                "sched/sched_switch" => Kind::Switch { prev_pid: offset(&fmt, "prev_pid"), next_pid: offset(&fmt, "next_pid"), next_comm: offset(&fmt, "next_comm") },
                "irq/irq_handler_exit" | "irq/softirq_exit" => Kind::Exit,
                "power/cpu_idle" => Kind::Idle { state: offset(&fmt, "state") },
                "sched/sched_wakeup" => Kind::Wakeup { pid: offset(&fmt, "pid") },
                x if x.ends_with("_exit") => Kind::Exit,
                "exceptions/page_fault_user" => Kind::Fault,
                "irq/irq_handler_entry" => Kind::Irq { name: offset(&fmt, "name") },
                "irq/softirq_entry" => Kind::Softirq { vec: offset(&fmt, "vec") },
                x => Kind::Vector(x.trim_start_matches("irq_vectors/").trim_end_matches("_entry").to_string()),
            };
            let a = Attr { kind: PERF_TYPE_TRACEPOINT, size: std::mem::size_of::<Attr>() as u32, config: id, period: 1,
                sample: SAMPLE, ..Default::default() }; // default perf clock: TSC converts to it exactly
            // SAFETY: perf_event_open(attr, pid=-1, cpu, group=-1, flags=0); attr outlives the call
            let fd = unsafe { syscall(SYS_PERF_EVENT_OPEN, &a as *const Attr, -1i32, cpu, -1i32, 0u64) } as i32;
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                if !n.starts_with("irq_vectors/") && n != "power/cpu_idle" && n != "sched/sched_wakeup" { return Err(format!("perf_event_open({n}) failed: {err}")); }
                skipped.push(n.clone());
                continue;
            }
            opened.push((n.clone(), fd, id as u16, kind));
        }
        let base_of = |n: &str| n.trim_end_matches("_entry").trim_end_matches("_exit").to_string();
        for (n, fd, id, kind) in opened {
            let pair_missing = n.starts_with("irq_vectors/") && skipped.iter().any(|x| base_of(x) == base_of(&n));
            extern "C" { fn close(fd: i32) -> i32; }
            // SAFETY: fd was opened above and is not used elsewhere
            if pair_missing { unsafe { close(fd) }; skipped.push(n); continue; }
            kinds.insert(id, kind);
            fds.push(fd);
        }
        let len = (DATA_PAGES + 1) * PAGE;
        // SAFETY: maps the first event's ring with the size the kernel requires (1 + 2^n pages)
        let base = unsafe { mmap(std::ptr::null_mut(), len, 3, 1, fds[0], 0) };
        if base as isize == -1 { return Err(format!("mmap of the ring failed: {}", std::io::Error::last_os_error())); }
        for &fd in &fds[1..] {
            // SAFETY: redirects this event's output to the first event's ring (same core)
            if unsafe { ioctl(fd, IOC_SET_OUTPUT, fds[0]) } != 0 { return Err(format!("SET_OUTPUT failed: {}", std::io::Error::last_os_error())); }
        }
        // SAFETY: the control page holds data_offset at 1040 and data_size at 1048 (perf_event_mmap_page)
        let (data, size) = unsafe { (*(base.add(1040) as *const u64) as usize, *(base.add(1048) as *const u64)) };
        let data = if data == 0 { PAGE } else { data };
        let size = if size == 0 { (DATA_PAGES * PAGE) as u64 } else { size };
        // SAFETY: base is the live control page of the first event
        let clock = unsafe { crate::clock::Clock::from_page(base) };
                // idle state names for this core, in index order (state0 = POLL, state1 = C1E, ...)
        let idle_names = (0..16).map_while(|i| std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{cpu}/cpuidle/state{i}/name")).ok())
            .map(|s| crate::field(s.trim())).collect();
        Ok(Kernel { base, data, size, kinds, lost: 0, _fds: fds, clock, skipped, idle_names })
    }

    // SAFETY (both): data_head at 1024 and data_tail at 1032 of the control page, 8-byte aligned
    fn head(&self) -> &AtomicU64 { unsafe { &*(self.base.add(1024) as *const AtomicU64) } }
    fn tail(&self) -> &AtomicU64 { unsafe { &*(self.base.add(1032) as *const AtomicU64) } }

    fn copy(&self, pos: u64, out: &mut [u8]) {
        for (i, b) in out.iter_mut().enumerate() {
            // SAFETY: index stays inside the data area, wrapping at the end of the ring
            *b = unsafe { *self.base.add(self.data + ((pos + i as u64) % self.size) as usize) };
        }
    }

    /// Reads everything the kernel has published, calling `f(time, event)` in time order.
    pub fn drain(&mut self, mut f: impl FnMut(u64, Event)) -> usize {
        let h = self.head().load(Acquire);
        let mut t = self.tail().load(Relaxed);
        let (mut n, mut buf) = (0, vec![0u8; 256]);
        while t < h {
            let mut hdr = [0u8; 8];
            self.copy(t, &mut hdr);
            let (kind, len) = (u32::from_ne_bytes(hdr[0..4].try_into().unwrap()), u16::from_ne_bytes(hdr[6..8].try_into().unwrap()) as usize);
            if len < 8 { break; }
            if buf.len() < len { buf.resize(len, 0); }
            self.copy(t, &mut buf[..len]);
            match kind {
                9 => if let Some((time, e)) = self.sample(&buf[8..len]) { f(time, e); n += 1; },
                2 => self.lost += u64::from_ne_bytes(buf[16..24].try_into().unwrap()),
                _ => {}
            }
            t += len as u64;
        }
        self.tail().store(t, Release);
        n
    }

    fn sample(&self, r: &[u8]) -> Option<(u64, Event)> {
        let u32_at = |o: usize| u32::from_ne_bytes(r[o..o + 4].try_into().unwrap());
        let tid = u32_at(4);
        let time = u64::from_ne_bytes(r[8..16].try_into().unwrap());
        let raw = &r[20..20 + u32_at(16) as usize];
        let raw_u32 = |o: usize| u32::from_ne_bytes(raw[o..o + 4].try_into().unwrap());
        // Names go into space-separated report lines and comma-separated evidence: "Socket Thread" -> "Socket_Thread"
        let text = |s: &[u8]| crate::field(&String::from_utf8_lossy(s.split(|&b| b == 0).next().unwrap_or(&[])));
        let e = match self.kinds.get(&u16::from_ne_bytes(raw[0..2].try_into().unwrap()))? {
            Kind::Switch { prev_pid, next_pid, next_comm } => Event::Switch { prev: raw_u32(*prev_pid), next: raw_u32(*next_pid), next_comm: text(&raw[*next_comm..*next_comm + 16]) },
            Kind::Fault => Event::PageFault { tid },
            Kind::Irq { name } => { let loc = raw_u32(*name); let (o, l) = ((loc & 0xffff) as usize, (loc >> 16) as usize); Event::Enter(format!("irq:{}", text(&raw[o..(o + l).min(raw.len())]))) }
            Kind::Softirq { vec } => Event::Enter(format!("softirq:{}", SOFTIRQ.get(raw_u32(*vec) as usize).unwrap_or(&"?"))),
            Kind::Vector(n) => Event::Enter(if n == "local_timer" { "timer".into() } else { n.clone() }),
            Kind::Exit => Event::Exit,
            Kind::Wakeup { pid } => Event::Wakeup { tid: raw_u32(*pid) },
            Kind::Idle { state } => { let s = raw_u32(*state); Event::Idle((s != u32::MAX).then(|| self.idle_names.get(s as usize).cloned().unwrap_or_else(|| format!("state{s}")))) }
        };
        Some((time, e))
    }
}

