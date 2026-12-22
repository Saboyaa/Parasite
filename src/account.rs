//! Matching tickets with kernel activity: pure logic, no I/O, unit-tested.
use crate::kernel::Event;
use std::collections::VecDeque;
use std::hash::{BuildHasherDefault, Hasher};

/// Thread ids and core numbers are small integers: a multiply is a good enough hash and far cheaper than SipHash.
#[derive(Default)]
pub struct IntHasher(u64);
impl Hasher for IntHasher {
    fn finish(&self) -> u64 { self.0 }
    fn write(&mut self, b: &[u8]) { for x in b { self.0 = (self.0 ^ *x as u64).wrapping_mul(0x100000001b3) } }
    fn write_u32(&mut self, i: u32) { self.0 = (i as u64).wrapping_mul(0x9E3779B97F4A7C15) }
}
type HashMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<IntHasher>>;

/// Longest hard-IRQ/softirq handler we expect; used to bound searches.
const MAX_HANDLER_NS: u64 = 5_000_000;

/// One stretch off the CPU: left at `out` on core `from`, came back at `back` on core `to`.
#[derive(Clone, Debug, PartialEq)]
pub struct Off { pub out: u64, pub back: u64, pub who: String, pub from: u32, pub to: u32,
    /// Idle state the core it came back on spent longest in meanwhile, and the ns from its last idle exit to
    /// the next task running there (the cost of waking the core).
    pub idle: Option<(String, u64)>,
    /// ns between the thread being woken and running again (waiting for its turn).
    pub runnable: Option<u64> }

#[derive(Default)]
pub struct Kernel {
    /// per core: finished handler intervals, sorted by start
    handlers: HashMap<u32, VecDeque<(u64, u64, String)>>,
    /// per core: handlers entered and not yet exited
    open_handlers: HashMap<u32, Vec<(u64, String)>>,
    /// per thread: off-CPU intervals, and the open one
    off: HashMap<u32, VecDeque<Off>>,
    open_off: HashMap<u32, (u64, String, u32)>,
    /// per thread: page fault times, sorted
    faults: HashMap<u32, VecDeque<u64>>,
    /// per core: every switch (time, who came in), to find who held the core longest while a thread was out
    switches: HashMap<u32, VecDeque<(u64, String)>>,
    /// per core: idle stretches (enter, exit, state name, state index), and the open one
    idle: HashMap<u32, VecDeque<(u64, u64, String)>>,
    open_idle: HashMap<u32, (u64, String)>,
    /// per thread: last time it was woken
    woken: HashMap<u32, u64>,
}

/// What the kernel did during one operation. Durations in ns.
#[derive(Default, Debug, PartialEq)]
pub struct Breakdown {
    pub off_cpu: Vec<Off>,
    pub handlers: Vec<(u64, u64, String)>,
    /// The real start time of each off-CPU stretch and handler (the intervals above are clipped to the
    /// operation, so their starts can be the operation's start): this is what evidence must name.
    pub off_events: Vec<u64>,
    pub handler_events: Vec<u64>,
    pub faults: Vec<u64>,
    /// union of off-CPU and handler time inside the operation
    pub kernel_ns: u64,
}

impl Breakdown {
    pub fn off_ns(&self) -> u64 { self.off_cpu.iter().map(|x| x.back - x.out).sum() }
    /// First change of core seen by the scheduler during the operation.
    pub fn migration(&self) -> Option<(u32, u32)> { self.off_cpu.iter().find(|o| o.from != o.to).map(|o| (o.from, o.to)) }
    pub fn softirq_ns(&self) -> u64 { self.handlers.iter().filter(|h| h.2.starts_with("softirq:")).map(|x| x.1 - x.0).sum() }
    pub fn irq_ns(&self) -> u64 { self.handlers.iter().filter(|h| !h.2.starts_with("softirq:")).map(|x| x.1 - x.0).sum() }
}

impl Kernel {
    pub fn event(&mut self, core: u32, t: u64, e: Event) {
        match e {
            Event::Switch { prev, next, next_comm } => {
                self.switches.entry(core).or_default().push_back((t, next_comm.clone()));
                if prev != 0 { self.open_off.insert(prev, (t, next_comm, core)); }
                if let Some((out, first, from)) = self.open_off.remove(&next) {
                    let who = self.longest(from, out, t).unwrap_or(first);
                    let idle = self.idle_during(core, out, t);
                    let runnable = self.woken.remove(&next).filter(|w| *w >= out && *w <= t).map(|w| t - w);
                    self.off.entry(next).or_default().push_back(Off { out, back: t, who, from, to: core, idle, runnable });
                }
            }
            Event::PageFault { tid } => self.faults.entry(tid).or_default().push_back(t),
            Event::Enter(n) => self.open_handlers.entry(core).or_default().push((t, n)),
            Event::Wakeup { tid } => { self.woken.insert(tid, t); }
            Event::Idle(Some(state)) => { self.open_idle.insert(core, (t, state)); }
            Event::Idle(None) => {
                if let Some((s, state)) = self.open_idle.remove(&core) { self.idle.entry(core).or_default().push_back((s, t, state)); }
            }
            Event::Exit => {
                if let Some((s, n)) = self.open_handlers.entry(core).or_default().pop() {
                    let q = self.handlers.entry(core).or_default();
                    let i = q.partition_point(|h| h.0 <= s);
                    q.insert(i, (s, t, n));
                }
            }
        }
    }

    /// The deepest idle state core `c` was in during [a, b] (by longest stay), and the time from its last idle exit to `b`.
    fn idle_during(&self, c: u32, a: u64, b: u64) -> Option<(String, u64)> {
        let q = self.idle.get(&c)?;
        let i = q.partition_point(|x| x.1 < a);
        let seg: Vec<&(u64, u64, String)> = q.range(i..).take_while(|x| x.0 < b).collect();
        let longest = seg.iter().max_by_key(|x| x.1 - x.0)?;
        let last_exit = seg.iter().map(|x| x.1).max()?;
        // the first task switched in after the core left idle: that gap is what waking the core cost
        let first_run = self.switches.get(&c).and_then(|q| { let j = q.partition_point(|x| x.0 < last_exit); q.get(j).map(|x| x.0) }).unwrap_or(b).min(b);
        Some((longest.2.clone(), first_run.saturating_sub(last_exit)))
    }

    /// Who held core `c` longest during [a, b], from its switch history.
    fn longest(&self, c: u32, a: u64, b: u64) -> Option<String> {
        let q = self.switches.get(&c)?;
        let i = q.partition_point(|x| x.0 < a);
        let seg: Vec<&(u64, String)> = q.range(i..).take_while(|x| x.0 < b).collect();
        let mut by: Vec<(&str, u64)> = vec![];
        for (k, (t, who)) in seg.iter().enumerate() {
            let end = seg.get(k + 1).map_or(b, |n| n.0);
            match by.iter_mut().find(|x| x.0 == who.as_str()) { Some(x) => x.1 += end - t, None => by.push((who, end - t)) }
        }
        by.into_iter().max_by_key(|x| x.1).map(|x| x.0.to_string())
    }

    /// Everything the kernel did to thread `tid` on `cpus` during [s, e].
    pub fn explain(&self, tid: u32, cpus: &[u32], s: u64, e: u64) -> Breakdown {
        let clip = |a: u64, b: u64| (a.max(s), b.min(e));
        let mut b = Breakdown::default();
        if let Some(q) = self.off.get(&tid) {
            for o in q.iter().filter(|x| x.out < e && x.back > s) {
                let (a, z) = clip(o.out, o.back);
                b.off_cpu.push(Off { out: a, back: z, ..o.clone() });
                b.off_events.push(o.out);
            }
        }
        for c in cpus {
            if let Some(q) = self.handlers.get(c) {
                let lo = q.partition_point(|h| h.0 < s.saturating_sub(MAX_HANDLER_NS));
                for (hs, he, n) in q.range(lo..).take_while(|h| h.0 < e).filter(|h| h.1 > s) {
                    let (a, z) = clip(*hs, *he);
                    // a handler that ran while this thread was off-CPU belongs to someone else
                    if !b.off_cpu.iter().any(|o| o.out <= a && z <= o.back) {
                        b.handlers.push((a, z, n.clone()));
                        b.handler_events.push(*hs);
                    }
                }
            }
        }
        if let Some(q) = self.faults.get(&tid) {
            let lo = q.partition_point(|t| *t < s);
            b.faults = q.range(lo..).take_while(|t| **t <= e).copied().collect();
        }
        let mut iv: Vec<(u64, u64)> = b.off_cpu.iter().map(|x| (x.out, x.back)).chain(b.handlers.iter().map(|x| (x.0, x.1))).collect();
        iv.sort();
        let (mut cur, mut tot) = (None::<(u64, u64)>, 0);
        for (a, z) in iv {
            cur = match cur { Some((ca, cz)) if a <= cz => Some((ca, cz.max(z))), Some((ca, cz)) => { tot += cz - ca; Some((a, z)) } None => Some((a, z)) };
        }
        if let Some((ca, cz)) = cur { tot += cz - ca; }
        b.kernel_ns = tot;
        b
    }

    /// Forgets everything that ended before `t`.
    pub fn prune(&mut self, t: u64) {
        for q in self.handlers.values_mut() { while q.front().is_some_and(|h| h.1 < t && h.0 + MAX_HANDLER_NS < t) { q.pop_front(); } }
        for q in self.off.values_mut() { while q.front().is_some_and(|x| x.back < t) { q.pop_front(); } }
        for q in self.faults.values_mut() { while q.front().is_some_and(|x| *x < t) { q.pop_front(); } }
        // keep switch history as long as some thread may still be out
        // (bounded: threads asleep for over a second would otherwise keep it forever)
        let oldest_out = self.open_off.values().map(|o| o.0).min().unwrap_or(t).min(t).max(t.saturating_sub(1_000_000_000));
        for q in self.switches.values_mut() { while q.len() > 1 && q[1].0 < oldest_out { q.pop_front(); } }
        self.woken.retain(|_, w| *w + 1_000_000_000 > t);
        for q in self.idle.values_mut() { while q.front().is_some_and(|x| x.1 < oldest_out) { q.pop_front(); } }
        self.off.retain(|_, q| !q.is_empty());
        self.faults.retain(|_, q| !q.is_empty());
    }
}

/// Hardware counters for one operation next to what is typical for its piece (learned from non-slow ones).
pub struct Hw { pub misses: f64, pub typ_misses: f64, pub instr: f64, pub typ_instr: f64, pub cpt: f64, pub typ_cpt: f64,
    pub kcycles: f64, pub typ_kcycles: f64, pub cycles: f64, pub typ_cycles: f64,
    /// The operation's duration, to turn traced handler time into cycles.
    pub dur_ns: f64, pub known: bool }

/// The verdict for one slow operation: (evidence, cause). Every accusation names its event.
/// `excess` is how much longer than normal it took; `child` is the slowest child's (name, excess).
pub fn verdict(b: &Breakdown, excess: u64, migrated: Option<(u32, u32)>, child: Option<(&str, u64)>, hw: Option<&Hw>) -> (String, &'static str) {
    if let Some((n, cx)) = child { if cx * 2 >= excess { return (format!("child={n},excess={cx}"), "child"); } }
    // a change of CPU is a fact (rdtscp says so), and it explains the off-CPU time that comes with it
    if let Some((a, z)) = migrated.or(b.migration()) {
        let src = if b.migration().is_some() { "sched_switch" } else { "rdtscp" };
        return (format!("ev={src},from={a},to={z},off_ns={}", b.off_ns()), "migrated");
    }
    if b.kernel_ns * 2 >= excess {
        let (off, irq, soft) = (b.off_ns(), b.irq_ns(), b.softirq_ns());
        if off >= irq && off >= soft {
            let (i, w) = b.off_cpu.iter().enumerate().max_by_key(|(_, x)| x.back - x.out).unwrap();
            let mut idle = w.idle.as_ref().map_or(String::new(), |(st, x)| format!(",idle={st},exit_ns={x}"));
            if let Some(r) = w.runnable { idle += &format!(",runnable_ns={r}"); }
            return (format!("ev={},next={},ns={off}{idle}", b.off_events[i], w.who), "off_cpu");
        }
        let soft_side = soft > irq;
        let (i, h) = b.handlers.iter().enumerate().filter(|(_, h)| h.2.starts_with("softirq:") == soft_side).max_by_key(|(_, x)| x.1 - x.0).unwrap();
        return (format!("ev={},name={},ns={}", b.handler_events[i], h.2, if soft_side { soft } else { irq }), if soft_side { "softirq" } else { "interrupt" });
    }
    // The thread's counters stop while it is off the CPU, so they only describe operations that stayed on it.
    let hw = hw.filter(|h| h.known && b.off_cpu.is_empty());
    let faults = b.faults.first().map(|t| (format!("ev={t},count={}", b.faults.len()), "page_fault"));
    // Without counters, a page fault is the only lead left.
    if hw.is_none() { if let Some(f) = faults { return f; } }
    if let Some(h) = hw {
        // Extra cycles spent in kernel mode, minus what the traced handlers account for.
        let extra = h.cycles - h.typ_cycles;
        let traced = (b.irq_ns() + b.softirq_ns()) as f64 * h.cycles / h.dur_ns.max(1.0);
        let kernel_extra = h.kcycles - h.typ_kcycles - traced;
        if extra > 0.0 && kernel_extra >= 0.5 * extra {
            // a page fault is kernel time with an event; with none, no tracepoint fired (NMIs, irq_work...)
            if let Some(f) = faults { return (format!("{},kernel_cycles={kernel_extra:.0}", f.0), f.1); }
            return (format!("ev=pmu,kernel_cycles={:.0},typical={:.0},extra_cycles={extra:.0}", h.kcycles, h.typ_kcycles), "hidden_kernel");
        }
        // Blame whichever explains more of the extra cycles. Extra instructions are costed at the piece's
        // typical cycles per instruction; cache misses are only blamed when the work did not grow enough.
        let more_work = h.instr >= 2.0 * h.typ_instr;
        let instr_cycles = (h.instr - h.typ_instr).max(0.0) * h.typ_cycles / h.typ_instr.max(1.0);
        let work_ev = || (format!("ev=pmu,instructions={:.0},typical={:.0}", h.instr, h.typ_instr), "more_work");
        if more_work && instr_cycles >= 0.5 * extra { return work_ev(); }
        if h.misses >= 20.0 && h.misses >= 4.0 * h.typ_misses + 10.0 {
            return (format!("ev=pmu,llc_misses={:.0},typical={:.1}", h.misses, h.typ_misses), "cache_miss");
        }
        if more_work { return work_ev(); }
        if h.cpt <= 0.8 * h.typ_cpt {
            return (format!("ev=pmu,cycles_per_tsc={:.2},typical={:.2}", h.cpt, h.typ_cpt), "slow_clock");
        }
    }
    if let Some(f) = faults { return f; }
    // Still unexplained: keep whatever the counters saw, so the cause can be found later.
    if let Some(h) = hw {
        return (format!("pmu,cycles_per_tsc={:.2}/{:.2},instructions={:.0}/{:.0},llc_misses={:.0}/{:.1}", h.cpt, h.typ_cpt, h.instr, h.typ_instr, h.misses, h.typ_misses), "unexplained");
    }
    ("-".into(), "unexplained")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sw(p: u32, n: u32, c: &str) -> Event { Event::Switch { prev: p, next: n, next_comm: c.into() } }

    #[test]
    fn off_cpu_interval_and_owner() {
        let mut k = Kernel::default();
        k.event(2, 100, sw(7, 9, "thief"));
        k.event(2, 500, sw(9, 7, "victim"));
        let b = k.explain(7, &[2], 50, 600);
        assert_eq!(b.off_cpu, vec![Off { out: 100, back: 500, who: "thief".into(), from: 2, to: 2, idle: None, runnable: None }]);
        assert_eq!(b.kernel_ns, 400);
        assert_eq!(k.explain(9, &[2], 50, 600).off_cpu, vec![]); // the thief was never switched out and back in
    }

    #[test]
    fn names_who_held_the_core_longest() {
        let mut k = Kernel::default();
        k.event(3, 100, sw(7, 50, "kworker/3:2")); // victim out; a kworker runs briefly
        k.event(3, 104, sw(50, 9, "thief"));       // then the thief takes the core
        k.event(3, 500, sw(9, 7, "victim"));       // victim back
        assert_eq!(k.explain(7, &[3], 0, 600).off_cpu[0].who, "thief");
    }

    #[test]
    fn idle_state_and_wake_time() {
        let mut k = Kernel::default();
        k.event(2, 100, sw(7, 0, "swapper/2"));        // victim sleeps
        k.event(2, 110, Event::Idle(Some("C1E".into())));
        k.event(2, 150, Event::Idle(None));
        k.event(2, 160, Event::Idle(Some("C10".into()))); // the long, deep one
        k.event(2, 900, Event::Idle(None));
        k.event(2, 905, Event::Wakeup { tid: 7 });
        k.event(2, 910, sw(0, 50, "other"));            // someone else runs first
        k.event(2, 960, sw(50, 7, "victim"));           // victim back: woke at 905, ran at 960
        let b = k.explain(7, &[2], 0, 1000);
        assert_eq!(b.off_cpu[0].idle, Some(("C10".into(), 10))); // core woke at 900, first task ran at 910
        assert_eq!(b.off_cpu[0].runnable, Some(55));
        assert!(verdict(&b, 900, None, None, None).0.contains("idle=C10,exit_ns=10,runnable_ns=55"));
    }

    #[test]
    fn handlers_union_and_ownership() {
        let mut k = Kernel::default();
        k.event(2, 10, Event::Enter("timer".into()));
        k.event(2, 20, Event::Enter("irq:nic".into())); // nested
        k.event(2, 25, Event::Exit);
        k.event(2, 30, Event::Exit);
        k.event(2, 40, Event::Enter("softirq:NET_RX".into()));
        k.event(2, 70, Event::Exit);
        let b = k.explain(7, &[2], 0, 100);
        assert_eq!(b.handlers.len(), 3);
        assert_eq!(b.kernel_ns, 20 + 30); // nested irq counted once
        assert_eq!(b.softirq_ns(), 30);
        assert_eq!(k.explain(7, &[3], 0, 100).kernel_ns, 0); // other core
        // clipped to the operation
        assert_eq!(k.explain(7, &[2], 50, 60).kernel_ns, 10);
    }

    #[test]
    fn evidence_names_the_real_event_time_not_the_clipped_one() {
        let mut k = Kernel::default();
        k.event(2, 100, Event::Enter("timer".into())); // starts before the operation
        k.event(2, 900, Event::Exit);
        let b = k.explain(7, &[2], 500, 1000);
        assert_eq!(b.handlers[0].0, 500, "duration is clipped to the operation");
        assert!(verdict(&b, 300, None, None, None).0.starts_with("ev=100,"), "evidence names when the event happened");
    }

    #[test]
    fn handler_while_off_cpu_is_not_ours() {
        let mut k = Kernel::default();
        k.event(2, 100, sw(7, 9, "thief"));
        k.event(2, 200, Event::Enter("timer".into()));
        k.event(2, 210, Event::Exit);
        k.event(2, 500, sw(9, 7, "victim"));
        let b = k.explain(7, &[2], 0, 600);
        assert!(b.handlers.is_empty());
        assert_eq!(b.kernel_ns, 400);
    }

    fn verdict_t(b: &Breakdown, e: u64, m: Option<(u32, u32)>, c: Option<(&str, u64)>) -> (String, &'static str) { verdict(b, e, m, c, None) }

    #[test]
    fn hardware_verdicts() {
        let b = Breakdown::default();
        let h = |mis: f64, ins: f64, cpt: f64| Hw { misses: mis, typ_misses: 1.0, instr: ins, typ_instr: 1000.0, cpt, typ_cpt: 1.2,
            kcycles: 0.0, typ_kcycles: 0.0, cycles: 2000.0, typ_cycles: 1500.0, dur_ns: 1000.0, known: true };
        assert_eq!(verdict(&b, 900, None, None, Some(&h(300.0, 1000.0, 1.2))).1, "cache_miss");
        assert_eq!(verdict(&b, 900, None, None, Some(&h(1.0, 50000.0, 1.2))).1, "more_work");
        // a few cache misses next to 50x the instructions: the work explains the delay
        assert_eq!(verdict(&b, 900, None, None, Some(&h(30.0, 50000.0, 1.2))).1, "more_work");
        assert_eq!(verdict(&b, 900, None, None, Some(&h(1.0, 1000.0, 0.6))).1, "slow_clock");
        assert_eq!(verdict(&b, 900, None, None, Some(&h(1.0, 1000.0, 1.2))).1, "unexplained");
        assert_eq!(verdict(&b, 900, None, None, Some(&Hw { known: false, ..h(300.0, 1000.0, 1.2) })).1, "unexplained");
        assert_eq!(verdict(&b, 900, None, None, Some(&Hw { kcycles: 400.0, ..h(1.0, 1000.0, 1.2) })).1, "hidden_kernel");
        // kernel cycles that traced handlers already explain are not "hidden"
        let mut k = Kernel::default();
        k.event(2, 0, Event::Enter("timer".into()));
        k.event(2, 400, Event::Exit);
        let traced = k.explain(7, &[2], 0, 1000);
        assert_ne!(verdict(&traced, 900, None, None, Some(&Hw { kcycles: 400.0, ..h(1.0, 1000.0, 1.2) })).1, "hidden_kernel");
        // a single page fault does not beat a clear counter signal when the kernel time does not explain the delay
        let mut k = Kernel::default();
        k.event(2, 500, Event::PageFault { tid: 7 });
        let fault = k.explain(7, &[2], 0, 1000);
        assert_eq!(verdict(&fault, 900, None, None, Some(&h(300.0, 1000.0, 1.2))).1, "cache_miss");
        assert_eq!(verdict(&fault, 900, None, None, None).1, "page_fault");
        // counters are ignored when the thread left the CPU during the operation
        let mut k = Kernel::default();
        k.event(2, 100, Event::Switch { prev: 7, next: 9, next_comm: "x".into() });
        k.event(2, 150, Event::Switch { prev: 9, next: 7, next_comm: "y".into() });
        let off = k.explain(7, &[2], 0, 1000);
        assert_eq!(verdict(&off, 900, None, None, Some(&h(1.0, 1000.0, 0.3))).1, "unexplained");
    }

    #[test]
    fn verdicts() {
        let mut k = Kernel::default();
        k.event(2, 100, sw(7, 9, "thief"));
        k.event(2, 500, sw(9, 7, "victim"));
        k.event(2, 700, Event::Enter("softirq:NET_RX".into()));
        k.event(2, 900, Event::Exit);
        k.event(2, 950, Event::PageFault { tid: 7 });
        assert_eq!(verdict_t(&k.explain(7, &[2], 0, 600), 400, None, None).1, "off_cpu");
        assert_eq!(verdict_t(&k.explain(7, &[2], 600, 1000), 300, None, None).1, "softirq");
        assert_eq!(verdict_t(&k.explain(7, &[2], 940, 1000), 5000, None, None).1, "page_fault");
        assert_eq!(verdict_t(&k.explain(7, &[2], 2000, 3000), 900, Some((2, 3)), None), ("ev=rdtscp,from=2,to=3,off_ns=0".into(), "migrated"));
        // moved to core 3 and back inside one operation: only the scheduler saw it
        k.event(2, 4000, sw(7, 0, "swapper"));
        k.event(3, 4100, sw(0, 7, "x"));
        assert_eq!(verdict_t(&k.explain(7, &[2], 3900, 4500), 500, None, None), ("ev=sched_switch,from=2,to=3,off_ns=100".into(), "migrated"));
        assert_eq!(verdict_t(&k.explain(7, &[2], 2000, 3000), 900, None, None).1, "unexplained");
        assert_eq!(verdict_t(&k.explain(7, &[2], 0, 600), 400, None, Some(("inner", 300))).1, "child");
    }

    #[test]
    fn prune_keeps_recent() {
        let mut k = Kernel::default();
        k.event(2, 100, sw(7, 9, "x"));
        k.event(2, 200, sw(9, 7, "y"));
        k.prune(150);
        assert_eq!(k.explain(7, &[2], 0, 300).kernel_ns, 100);
        k.prune(250);
        assert_eq!(k.explain(7, &[2], 0, 300).kernel_ns, 0);
    }
}
