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
const DATA_PAGES: usize = 1024; // 4 MiB ring

#[repr(C)]
#[derive(Default)]
struct Attr {
    kind: u32, size: u32, config: u64, period: u64, sample: u64, read_format: u64, flags: u64,
    wakeup: u32, bp: u32, c1: u64, c2: u64, branch: u64, regs_user: u64, stack_user: u32, clockid: i32,
    regs_intr: u64, aux_wm: u32, max_stack: u16, r1: u16, aux_sample: u32, r2: u32, sig: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event { SwitchedOut { pid: u32, next: String }, PageFault { pid: u32 }, Interrupt(String) }

enum Kind { Switch { prev_pid: usize, next_comm: usize }, Fault, Irq { name: usize }, Softirq { vec: usize }, Vector(String) }

fn offset(fmt: &str, field: &str) -> usize {
    fmt.lines().find(|l| l.contains(&format!(" {field};")) || l.contains(&format!(" {field}[")))
        .and_then(|l| l.split("offset:").nth(1)).and_then(|r| r.split(';').next()).and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("field {field} is not in the event format"))
}

pub struct Kernel { base: *mut u8, data: usize, size: u64, kinds: std::collections::HashMap<u16, Kind>, pub lost: u64, _fds: Vec<i32>, pub clock: Option<crate::clock::Clock> }
// SAFETY: only the parasite reads the ring; the kernel writes the other side
unsafe impl Send for Kernel {}

impl Kernel {
    /// Opens the tracepoints on `cpu`. Needs perf_event_paranoid <= -1 and a readable tracefs, or root.
    pub fn open(cpu: i32) -> Result<Kernel, String> {
        let root = "/sys/kernel/tracing/events";
        let mut names = vec!["sched/sched_switch".to_string(), "exceptions/page_fault_user".into(), "irq/irq_handler_entry".into(), "irq/softirq_entry".into()];
        let mut v: Vec<String> = std::fs::read_dir(format!("{root}/irq_vectors")).map_err(|e| format!("cannot read tracefs: {e}"))?
            .filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.ends_with("_entry")).collect();
        v.sort();
        names.extend(v.into_iter().map(|n| format!("irq_vectors/{n}")));
        let (mut fds, mut kinds) = (vec![], std::collections::HashMap::new());
        for n in &names {
            let fmt = std::fs::read_to_string(format!("{root}/{n}/format")).map_err(|e| format!("{n}: {e}"))?;
            let id: u64 = std::fs::read_to_string(format!("{root}/{n}/id")).unwrap().trim().parse().unwrap();
            let kind = match n.as_str() {
                "sched/sched_switch" => Kind::Switch { prev_pid: offset(&fmt, "prev_pid"), next_comm: offset(&fmt, "next_comm") },
                "exceptions/page_fault_user" => Kind::Fault,
                "irq/irq_handler_entry" => Kind::Irq { name: offset(&fmt, "name") },
                "irq/softirq_entry" => Kind::Softirq { vec: offset(&fmt, "vec") },
                x => Kind::Vector(x.trim_start_matches("irq_vectors/").trim_end_matches("_entry").to_string()),
            };
            kinds.insert(id as u16, kind);
            let a = Attr { kind: PERF_TYPE_TRACEPOINT, size: std::mem::size_of::<Attr>() as u32, config: id, period: 1,
                sample: SAMPLE, ..Default::default() }; // default perf clock: TSC converts to it exactly
            // SAFETY: perf_event_open(attr, pid=-1, cpu, group=-1, flags=0); attr outlives the call
            let fd = unsafe { syscall(SYS_PERF_EVENT_OPEN, &a as *const Attr, -1i32, cpu, -1i32, 0u64) } as i32;
            if fd < 0 { return Err(format!("perf_event_open({n}) failed: {}", std::io::Error::last_os_error())); }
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
        Ok(Kernel { base, data, size, kinds, lost: 0, _fds: fds, clock })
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
        let text = |s: &[u8]| String::from_utf8_lossy(s.split(|&b| b == 0).next().unwrap_or(&[])).into_owned();
        let e = match self.kinds.get(&u16::from_ne_bytes(raw[0..2].try_into().unwrap()))? {
            Kind::Switch { prev_pid, next_comm } => Event::SwitchedOut { pid: raw_u32(*prev_pid), next: text(&raw[*next_comm..*next_comm + 16]) },
            Kind::Fault => Event::PageFault { pid: tid },
            Kind::Irq { name } => { let loc = raw_u32(*name); let (o, l) = ((loc & 0xffff) as usize, (loc >> 16) as usize); Event::Interrupt(text(&raw[o..(o + l).min(raw.len())])) }
            Kind::Softirq { vec } => Event::Interrupt(format!("softirq_{}", raw_u32(*vec))),
            Kind::Vector(n) => Event::Interrupt(if n == "local_timer" { "timer".into() } else { n.clone() }),
        };
        Some((time, e))
    }
}

/// Picks the cause of one slow operation from the kernel events inside its interval.
/// Priority: off_cpu > page_fault > interrupt > unexplained. Every accusation carries its event.
pub fn cause<'a>(pid: u32, events: impl Iterator<Item = &'a (u64, Event)>) -> String {
    let (mut off, mut fault, mut irq) = (None, None, None);
    for (t, e) in events {
        match e {
            Event::SwitchedOut { pid: p, next } if *p == pid => off = Some((*t, next.clone())),
            Event::PageFault { pid: p } if *p == pid => fault = Some(*t),
            Event::Interrupt(n) => irq = Some((*t, n.clone())),
            _ => {}
        }
    }
    if let Some((t, q)) = off { format!("ev={t},next={q} off_cpu") }
    else if let Some(t) = fault { format!("ev={t} page_fault") }
    else if let Some((t, n)) = irq { format!("ev={t},irq={n} interrupt") }
    else { "- unexplained".into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn priority_and_evidence() {
        let ev = vec![(5, Event::Interrupt("timer".into())), (6, Event::PageFault { pid: 7 }), (8, Event::SwitchedOut { pid: 7, next: "thief".into() })];
        assert_eq!(cause(7, ev.iter()), "ev=8,next=thief off_cpu");
        assert_eq!(cause(7, ev[..2].iter()), "ev=6 page_fault");
        assert_eq!(cause(9, ev.iter()), "ev=5,irq=timer interrupt");
        assert_eq!(cause(7, [].iter()), "- unexplained");
    }
}
