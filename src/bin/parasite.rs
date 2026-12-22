//! parasite record --pid <pid> --cores <c1,c2..> [--core <own core>] [--for <secs> | --until-exit]
//!                 [--out <file>] [--max-piece-ms <ms>] [--no-kernel] [--fake]
//!
//! `--cores` must list every core the program's threads can run on: work on other cores is reported
//! as `unwatched_core` instead of being explained. `--max-piece-ms` (default 1000) is how much kernel
//! history is kept; longer pieces are counted in the header as having a truncated history.
//!
//! Attaches to the rings an instrumented process publishes in /dev/shm/parasite-<pid>/, watches the
//! kernel on the given cores, and accounts for every operation. Writes a report (see README).
use parasite::{account, clock::{self, Clock}, kernel::Kernel, pin_to_core, probe, Histogram, Ring, Ticket, FLAG_ASYNC, FLAG_HW};
use std::{collections::{BTreeMap, HashMap, VecDeque}, io::Write, sync::atomic::{AtomicBool, Ordering}, time::{Duration, Instant}};

/// The first operations of each (piece, cpu) only teach what normal looks like.
const WARMUP: u64 = 10_000;
/// Slow means more than this many times the p50 of its (piece, cpu).
const SLOW_FACTOR: u64 = 5;
/// An operation is judged once the clock is this far past its end, so every core's events are in.
const SETTLE_NS: u64 = 2_000_000;
const MAX_SLOW_LINES: usize = 1_000_000;
/// Kernel events are merged across cores once they are this old: every core's ring has delivered by then.
const MERGE_NS: u64 = 1_000_000;
/// Tickets waiting to be judged, across all threads, beyond which new ones are dropped and counted.
const MAX_PENDING: usize = 4_000_000;
/// Kernel events waiting to be merged, per core, beyond which new ones are dropped and counted.
const MAX_QUEUED_EVENTS: usize = 2_000_000;
/// How long a lease lasts: a program whose ring fills up after this long without a renewal stops writing.
const LEASE_NS: u64 = 1_000_000_000;

/// Set by SIGINT/SIGTERM/SIGHUP: finish, detach every ring and write the report.
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn on_signal(_: i32) { STOP.store(true, Ordering::Relaxed); }
extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    fn getrusage(who: i32, usage: *mut [i64; 18]) -> i32;
}

#[derive(Default)]
struct Stats { p50: u64, dur: Histogram, own: Histogram, kernel: u64, off: u64, irq: u64, soft: u64, faults: u64, migrated: u64, crossed: u64, slow: u64,
    wait: u64, run: u64, typ: [f64; 3], typ_k: f64, typ_c: f64, hw_n: u64, hw_sum: [f64; 3] }

/// Per ring: pending tickets and, per depth, what the children of the open parent did.
struct Thread { ring: Ring, tid: u32, ino: u64, mark_cost_ns: u64, pending: VecDeque<Ticket>, kids: Vec<Kids> }
#[derive(Default, Clone)]
struct Kids { time: u64, kernel: u64, slowest: Option<(u16, u64)> }

fn arg<'a>(v: &'a [String], k: &str) -> Option<&'a str> { v.iter().position(|x| x == k).map(|i| v[i + 1].as_str()) }

fn main() {
    let v: Vec<String> = std::env::args().collect();
    if v.get(1).map(String::as_str) == Some("report") { report(v.get(2).map_or("parasite-report.txt", |s| s.as_str())); return; }
    if v.get(1).map(String::as_str) != Some("record") { eprintln!("usage: parasite record --pid <pid> --cores 2,3 [--core 9] [--for 10 | --until-exit] [--out report.txt]"); std::process::exit(2); }
    let pid: u32 = arg(&v, "--pid").expect("--pid").parse().unwrap();
    let cores: Vec<u32> = arg(&v, "--cores").expect("--cores").split(',').map(|c| c.parse().unwrap()).collect();
    let fake = v.iter().any(|x| x == "--fake");
    let until_exit = v.iter().any(|x| x == "--until-exit");
    let for_s: Option<f64> = arg(&v, "--for").map(|x| x.parse().unwrap());
    let out = arg(&v, "--out").unwrap_or("parasite-report.txt").to_string();
    let retain_ns: u64 = arg(&v, "--max-piece-ms").map_or(1000, |x| x.parse().unwrap()) * 1_000_000;
    // SAFETY: installs a handler that only stores to an atomic
    unsafe { for sig in [1, 2, 15] { signal(sig, on_signal); } }
    if let Some(c) = arg(&v, "--core") { pin_to_core(c.parse().unwrap()); }
    let mut kernels: Vec<(u32, Kernel)> = if v.iter().any(|x| x == "--no-kernel") { vec![] } else {
        cores.iter().map(|&c| (c, Kernel::open(c as i32).unwrap_or_else(|e| { eprintln!("parasite: {e}"); std::process::exit(3) }))).collect()
    };
    let clk = kernels.first().and_then(|k| k.1.clock).or_else(|| Clock::open().ok()).expect("no TSC conversion available");
    let lease_cycles = (LEASE_NS as f64 * (1u64 << 20) as f64 / clk.delta_ns(1 << 20).max(1) as f64) as u64;
    let dir = probe::dir(pid);
    let (t0, mut last_scan, mut last_prune) = (Instant::now(), Instant::now() - Duration::from_secs(1), Instant::now());
    let mut threads: Vec<Thread> = vec![];
    let mut names: HashMap<u16, String> = HashMap::new();
    let mut acc = account::Kernel::default();
    let mut queues: Vec<VecDeque<(u64, parasite::kernel::Event)>> = kernels.iter().map(|_| VecDeque::new()).collect();
    let mut stats: std::collections::HashMap<u32, Stats, std::hash::BuildHasherDefault<account::IntHasher>> = Default::default();
    let mut slow_lines: Vec<String> = vec![];
    let (mut tickets, mut slow_discarded, mut rng, mut exited_at) = (0u64, 0u64, 0x9E3779B97F4A7C15u64, None::<Instant>);
    let (mut recorder_overflow, mut events_overflow, mut unwatched, mut truncated_history) = (0u64, 0u64, 0u64, 0u64);
    loop {
        if last_scan.elapsed() > Duration::from_millis(5) {
            last_scan = Instant::now();
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let n = e.file_name().into_string().unwrap_or_default();
                    if let Some(tid) = n.strip_prefix("t-").and_then(|t| t.parse::<u32>().ok()) {
                        // a reused thread id gets a new file (the old one was removed): key by inode too
                        let ino = { use std::os::unix::fs::MetadataExt; e.metadata().map_or(0, |m| m.ino()) };
                        if threads.iter().all(|t| t.tid != tid || t.ino != ino) {
                            if let Ok(mut r) = Ring::open(&format!("{dir}/{n}")) {
                                r.attach(clock::start() + lease_cycles);
                                let mc = clk.delta_ns(r.mark_cost());
                                threads.push(Thread { ring: r, tid, ino, mark_cost_ns: mc, pending: VecDeque::new(), kids: vec![] });
                            }
                        }
                    }
                }
            }
            if let Ok(s) = std::fs::read_to_string(format!("{dir}/names")) {
                for l in s.lines() { if let Some((i, n)) = l.split_once(' ') { if let Ok(i) = i.parse() { names.entry(i).or_insert_with(|| parasite::field(n)); } } }
            }
            if exited_at.is_none() && until_exit && !std::path::Path::new(&format!("/proc/{pid}")).exists() { exited_at = Some(Instant::now()); }
            if exited_at.is_none() && STOP.load(Ordering::Relaxed) { exited_at = Some(Instant::now() - Duration::from_secs(1)); }
            let lease = clock::start() + lease_cycles;
            for t in &threads { t.ring.renew(lease); }
        }
        let mut work = 0;
        // Each core's events arrive in time order, but cores are drained one after another: merge them by
        // time before accounting, or a thread that hops 2 -> 3 -> 2 looks like it never left core 2.
        // The cutoff is read BEFORE draining: events stamped before it are in their rings by now, while
        // a time read after a slow drain could pass events a core drained earlier has not delivered yet.
        let now_ns = clk.to_ns(clock::start());
        let cutoff = now_ns.saturating_sub(MERGE_NS);
        for (i, (_, k)) in kernels.iter_mut().enumerate() {
            let q = &mut queues[i];
            work += k.drain(|t, e| if q.len() < MAX_QUEUED_EVENTS { q.push_back((t, e)) } else { events_overflow += 1 });
        }
        let mut pending_total: usize = threads.iter().map(|t| t.pending.len()).sum();
        for th in threads.iter_mut() {
            work += th.ring.drain(|t| if pending_total < MAX_PENDING { th.pending.push_back(t); pending_total += 1 } else { recorder_overflow += 1 }) as usize;
        }
        loop {
            let next = queues.iter().enumerate().filter_map(|(i, q)| q.front().map(|e| (e.0, i))).min();
            match next {
                Some((t, i)) if t < cutoff || exited_at.is_some() || for_s.is_some_and(|s| t0.elapsed().as_secs_f64() > s) => {
                    let (t, e) = queues[i].pop_front().unwrap();
                    acc.event(kernels[i].0, t, e);
                }
                _ => break,
            }
        }
        let finishing = exited_at.is_some_and(|t| t.elapsed() > Duration::from_millis(20))
            || for_s.is_some_and(|s| t0.elapsed().as_secs_f64() > s + 0.05);
        for th in threads.iter_mut() {
            // judge at most this many per thread per loop, so every ring is drained often and never fills
            let mut budget = 4096;
            while let Some(t) = th.pending.front().copied() {
                if budget == 0 { work += 1; break; }
                budget -= 1;
                let (s, e) = (clk.to_ns(t.start), clk.to_ns(t.end));
                if !finishing && e + SETTLE_NS > now_ns { break; }
                th.pending.pop_front();
                tickets += 1;
                work += 1;
                let dur = e.saturating_sub(s);
                if dur > retain_ns { truncated_history += 1; }
                let st = stats.entry((t.piece as u32) << 16 | t.end_cpu as u32).or_default();
                // the p50 moves slowly: recompute it every 1,024 operations instead of scanning the histogram each time
                if st.dur.count().is_multiple_of(1024) { st.p50 = st.dur.quantile(0.5); }
                let p50 = st.p50;
                let warm = st.dur.count() >= WARMUP;
                let excess = dur.saturating_sub(p50);
                let slow = warm && (dur > SLOW_FACTOR * p50 || (fake && { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; rng % 500 == 0 }));
                if t.flags & FLAG_ASYNC != 0 {
                    // Async piece: the thread ran other tasks while this one waited, so the kernel's view of the
                    // thread says nothing about it. Split the span into polled (running) and waiting.
                    let run = clk.delta_ns(t.running as u64).min(dur);
                    let wait = dur - run;
                    st.dur.add(dur); st.own.add(run.saturating_sub(th.mark_cost_ns * t.polls() as u64));
                    st.wait += wait; st.run += run;
                    st.crossed += (t.start_tid != 0 && t.start_tid != th.tid) as u64;
                    if slow {
                        st.slow += 1;
                        let typical_wait = st.wait / st.dur.count().max(1);
                        let ev = format!("ev=marks,polls={},run_ns={run},wait_ns={wait},typical_wait_ns={typical_wait}", t.polls());
                        let waited = wait.saturating_sub(typical_wait) * 2 >= excess;
                        // Barely waited: the thread was on this task for the whole span, so the kernel's view applies.
                        let (ev, cause, kns) = if fake { let (e, c) = fake_verdict(slow_lines.len(), s, dur); (e, c, 0) } else if waited { (ev, "waiting", 0) } else {
                            let cpus = [t.start_cpu as u32, t.end_cpu as u32];
                            let cpus = if t.start_cpu == t.end_cpu { &cpus[..1] } else { &cpus[..] };
                            let b = if kernels.is_empty() { account::Breakdown::default() } else { acc.explain(th.tid, cpus, s, e) };
                            match account::verdict(&b, excess, None, None, None) {
                                (_, "unexplained") => (ev, "unexplained", b.kernel_ns),
                                (kev, c) => (kev, c, b.kernel_ns),
                            }
                        };
                        let name = names.get(&t.piece).map_or("?", |s| s.as_str());
                        if slow_lines.len() < MAX_SLOW_LINES { slow_lines.push(format!("{} {} {} {name} {} {dur} {kns} {ev} {cause}", t.start, t.end, th.tid, t.end_cpu)); }
                        else { slow_discarded += 1; }
                    }
                    continue;
                }
                let cpus = [t.start_cpu as u32, t.end_cpu as u32];
                let cpus = if t.start_cpu == t.end_cpu { &cpus[..1] } else { &cpus[..] };
                // A piece that ran on a core nobody watches cannot be explained by the kernel's events.
                let off_watch = !kernels.is_empty() && cpus.iter().any(|c| !cores.contains(c));
                let b = if kernels.is_empty() || off_watch { account::Breakdown::default() } else { acc.explain(th.tid, cpus, s, e) };
                let d = t.depth as usize;
                if th.kids.len() < d + 2 { th.kids.resize(d + 2, Kids::default()); }
                let kids = std::mem::take(&mut th.kids[d + 1]);
                let own = dur.saturating_sub(kids.time).saturating_sub(b.kernel_ns.saturating_sub(kids.kernel)).saturating_sub(th.mark_cost_ns);
                st.dur.add(dur); st.own.add(own);
                st.kernel += b.kernel_ns; st.off += b.off_ns(); st.irq += b.irq_ns(); st.soft += b.softirq_ns(); st.faults += b.faults.len() as u64;
                let migrated = (t.start_cpu != t.end_cpu).then_some((t.start_cpu as u32, t.end_cpu as u32)).or(b.migration());
                st.migrated += migrated.is_some() as u64;
                st.crossed += (t.start_tid != 0 && t.start_tid != th.tid) as u64;
                // hardware counters: what this piece usually looks like, learned from operations that were not slow
                let hw = (t.flags & FLAG_HW != 0).then(|| {
                    let tsc = t.end.saturating_sub(t.start).max(1) as f64;
                    let (cyc, ins, mis, kcyc) = (t.hw[0] as f64, t.hw[1] as f64, t.hw[2] as f64, t.hw[3] as f64);
                    let view = account::Hw { misses: mis, typ_misses: st.typ[2], instr: ins, typ_instr: st.typ[1], cpt: cyc / tsc, typ_cpt: st.typ[0],
                        kcycles: kcyc, typ_kcycles: st.typ_k, cycles: cyc, typ_cycles: st.typ_c, dur_ns: dur as f64, known: st.hw_n >= 1000 };
                    st.hw_sum[0] += cyc; st.hw_sum[1] += ins; st.hw_sum[2] += mis;
                    if !slow {
                        let a = if st.hw_n < 1000 { 1.0 / (st.hw_n + 1) as f64 } else { 0.001 };
                        for (k, x) in [cyc / tsc, ins, mis].into_iter().enumerate() { st.typ[k] += a * (x - st.typ[k]); }
                        st.typ_k += a * (kcyc - st.typ_k); st.typ_c += a * (cyc - st.typ_c);
                        st.hw_n += 1;
                    }
                    view
                });
                // tell the parent what this child did
                let k = &mut th.kids[d];
                k.time += dur; k.kernel += b.kernel_ns;
                if slow && k.slowest.is_none_or(|x| excess > x.1) { k.slowest = Some((t.piece, excess)); }
                if slow {
                    st.slow += 1;
                    let child = kids.slowest.map(|(p, x)| (names.get(&p).map_or("?", |s| s.as_str()).to_string(), x));
                    let (ev, cause) = if fake { fake_verdict(slow_lines.len(), s, dur) }
                        else if off_watch { unwatched += 1; (format!("cpu={},{}", t.start_cpu, t.end_cpu), "unwatched_core") }
                        else { account::verdict(&b, excess, migrated, child.as_ref().map(|(n, x)| (n.as_str(), *x)), hw.as_ref()) };
                    if slow_lines.len() < MAX_SLOW_LINES {
                        let name = names.get(&t.piece).map_or("?", |s| s.as_str());
                        slow_lines.push(format!("{} {} {} {name} {} {dur} {} {ev} {cause}", t.start, t.end, th.tid, t.end_cpu, b.kernel_ns));
                    } else { slow_discarded += 1; }
                }
            }
        }
        if last_prune.elapsed() > Duration::from_millis(1) {
            last_prune = Instant::now();
            // Pieces still running have no ticket yet, so pending tickets cannot bound what is still
            // needed: keep a fixed window of history (--max-piece-ms), and never less than the oldest
            // pending ticket needs.
            let oldest_pending = threads.iter().filter_map(|t| t.pending.front()).map(|t| clk.to_ns(t.start)).min().unwrap_or(u64::MAX);
            acc.prune(now_ns.saturating_sub(retain_ns + 2 * SETTLE_NS).min(oldest_pending.saturating_sub(SETTLE_NS)));
        }
        if finishing && threads.iter().all(|t| t.pending.is_empty()) && queues.iter().all(|q| q.is_empty()) && work == 0 { break; }
        if exited_at.is_none() && for_s.is_none() && !until_exit && t0.elapsed() > Duration::from_secs(3600) { break; }
        // Poll every ~50 us instead of spinning on the rings: each read of a producer's index steals its cache line.
        if work == 0 { let w = Instant::now(); while w.elapsed() < Duration::from_micros(50) { std::hint::spin_loop(); } }
    }
    for t in &threads { t.ring.detach(); }
    // report
    let mut f = std::io::BufWriter::new(std::fs::File::create(&out).unwrap());
    let dropped: u64 = threads.iter().map(|t| t.ring.dropped() + t.ring.overrun).sum::<u64>() + recorder_overflow;
    let lost: u64 = kernels.iter().map(|k| k.1.lost).sum::<u64>() + events_overflow;
    let mut usage = [0i64; 18];
    // SAFETY: RUSAGE_SELF into a buffer the size of struct rusage
    let max_rss_mb = if unsafe { getrusage(0, &mut usage) } == 0 { usage[4] / 1024 } else { -1 };
    // Anything lost means some verdicts may be wrong without any sign in their own lines.
    let mut invalid = vec![];
    if dropped > 0 { invalid.push("tickets_dropped"); }
    if lost > 0 { invalid.push("kernel_events_lost"); }
    if slow_discarded > 0 { invalid.push("slow_lines_discarded"); }
    if truncated_history > 0 { invalid.push("pieces_longer_than_history"); }
    let valid = if invalid.is_empty() { "yes".to_string() } else { format!("no({})", invalid.join(",")) };
    writeln!(f, "# parasite report pid {pid} cores {} seconds {:.2} threads {} tickets {tickets} dropped {dropped} kernel_events_lost {lost} slow_discarded {slow_discarded} truncated_history {truncated_history} unwatched_core {unwatched} recorder_max_rss_mb {max_rss_mb} valid {valid}",
        cores.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(","), t0.elapsed().as_secs_f64(), threads.len()).unwrap();
    for t in &threads { writeln!(f, "# thread {} mark_cost_ns {}", t.tid, t.mark_cost_ns).unwrap(); }
    if let Some((_, k)) = kernels.first() { if !k.skipped.is_empty() { writeln!(f, "# events refused by the kernel (not watched): {}", k.skipped.join(" ")).unwrap(); } }
    writeln!(f, "## pieces: piece cpu n p50 p99 p999 max own_p50 own_p99 kernel% off_cpu_ns irq_ns softirq_ns faults migrated crossed slow wait_ns run_ns ipc llc_miss_per_op cycles_per_tsc").unwrap();
    let mut keys: Vec<u32> = stats.keys().copied().collect();
    keys.sort();
    for (p, c, s) in keys.iter().map(|k| ((k >> 16) as u16, (k & 0xffff) as u16, &stats[k])) {
        let sum_dur: f64 = s.dur.mean() * s.dur.count() as f64;
        write!(f, "{} {c} {} {} {} {} {} {} {} {:.3} {} {} {} {} {} {} {}", names.get(&p).map_or("?", |s| s.as_str()), s.dur.count(), s.dur.quantile(0.5), s.dur.quantile(0.99),
            s.dur.quantile(0.999), s.dur.max(), s.own.quantile(0.5), s.own.quantile(0.99), 100.0 * s.kernel as f64 / sum_dur.max(1.0),
            s.off, s.irq, s.soft, s.faults, s.migrated, s.crossed, s.slow).unwrap();
        // the extra columns go on the same line
        let hwn = s.dur.count().max(1) as f64;
        let hw_cols = if s.hw_sum[0] > 0.0 { format!("{:.2} {:.2} {:.2}", s.hw_sum[1] / s.hw_sum[0], s.hw_sum[2] / hwn, s.typ[0]) } else { "- - -".into() };
        writeln!(f, " {} {} {hw_cols}", s.wait, s.run).unwrap();
    }
    writeln!(f, "## slow: start_tsc end_tsc tid piece cpu dur_ns kernel_ns evidence cause").unwrap();
    for l in &slow_lines { writeln!(f, "{l}").unwrap(); }
}

/// A plausible liar, for checking the checker: well-formed verdicts with made-up evidence.
fn fake_verdict(n: usize, start_ns: u64, dur: u64) -> (String, &'static str) {
    match n % 3 {
        0 => (format!("ev={start_ns},next=thief,ns={dur}"), "off_cpu"),
        1 => (format!("ev={start_ns},count=1"), "page_fault"),
        _ => (format!("ev={start_ns},name=timer,ns={}", dur / 2), "interrupt"),
    }
}

/// `parasite report <file>`: the pieces table, aligned, then the slow operations grouped by cause.
fn report(path: &str) {
    let txt = std::fs::read_to_string(path).unwrap_or_else(|e| { eprintln!("{path}: {e}"); std::process::exit(2) });
    for l in txt.lines().take_while(|l| l.starts_with("# ")) { println!("{l}"); }
    let rows: Vec<Vec<&str>> = txt.lines().skip_while(|l| !l.starts_with("## pieces")).skip(1).take_while(|l| !l.starts_with("##")).map(|l| l.split(' ').collect()).collect();
    println!("\n{:<20} {:>3} {:>10} {:>8} {:>8} {:>8} {:>9} {:>8} {:>8} {:>7} {:>6} {:>7} {:>6} {:>7} {:>6}",
        "piece", "cpu", "n", "p50", "p99", "p99.9", "max", "own p50", "own p99", "kernel%", "wait%", "faults", "migr", "crossed", "slow");
    for c in &rows {
        let (w, r) = (c.get(17).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0), c.get(18).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0));
        let wait = if w + r > 0.0 { format!("{:.1}%", 100.0 * w / (w + r)) } else { "-".into() };
        println!("{:<20} {:>3} {:>10} {:>8} {:>8} {:>8} {:>9} {:>8} {:>8} {:>6}% {:>6} {:>7} {:>6} {:>7} {:>6}", c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9], wait, c[13], c[14], c[15], c[16]);
    }
    println!("(times in ns; own = minus kernel time, children and mark offset; async pieces: own = time being polled)");
    let slow: Vec<Vec<&str>> = txt.lines().skip_while(|l| !l.starts_with("## slow")).skip(1).map(|l| l.split(' ').collect()).collect();
    let mut by: BTreeMap<(&str, &str), (u64, u64, Vec<String>)> = BTreeMap::new();
    for c in &slow {
        let e = by.entry((c[3], c[c.len() - 1])).or_default();
        e.0 += 1; e.1 += c[5].parse::<u64>().unwrap_or(0);
        let who = c[c.len() - 2].split(',').find(|x| x.starts_with("next=") || x.starts_with("name=") || x.starts_with("child=") || x.starts_with("from=")).unwrap_or("");
        if !who.is_empty() && !e.2.iter().any(|w| w == who) && e.2.len() < 4 { e.2.push(who.to_string()); }
    }
    println!("\nslow operations by cause:\n{:<20} {:<12} {:>8} {:>12}  examples", "piece", "cause", "count", "total ns");
    for ((p, c), (n, t, w)) in &by { println!("{p:<20} {c:<12} {n:>8} {t:>12}  {}", w.join(" ")); }
}
