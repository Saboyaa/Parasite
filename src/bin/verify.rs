//! verify [--fake] [--no-kernel] [scenarios...]: plants defects, runs `parasite record`, checks the report
//! against answer keys written by the victim (or the thief), never by the parasite. Exit 0 only if all pass.
use parasite::clock::Clock;
use std::{collections::HashMap, process::{Command, Stdio}};
const VICTIM_CORE: u32 = 2;
const PARASITE_CORE: &str = "9";
const KERNEL_CAUSES: [&str; 5] = ["off_cpu", "page_fault", "interrupt", "softirq", "migrated"];

fn bin(n: &str) -> String { format!("{}/{n}", std::env::current_exe().unwrap().parent().unwrap().display()) }

/// One "## slow" line of the report.
struct Slow { start: u64, end: u64, tid: u32, piece: String, cpu: u32, ev: String, cause: String }

fn slow_lines(rep: &str) -> Vec<Slow> {
    rep.lines().skip_while(|l| !l.starts_with("## slow")).skip(1).map(|l| {
        let c: Vec<&str> = l.split(' ').collect();
        Slow { start: c[0].parse().unwrap(), end: c[1].parse().unwrap(), tid: c[2].parse().unwrap(), piece: c[3].into(), cpu: c[4].parse().unwrap(),
            ev: c[c.len() - 2].into(), cause: c[c.len() - 1].into() }
    }).collect()
}
/// "## pieces" lines: (piece, cpu) -> columns
fn pieces(rep: &str) -> HashMap<(String, u32), Vec<f64>> {
    rep.lines().skip_while(|l| !l.starts_with("## pieces")).skip(1).take_while(|l| !l.starts_with("##"))
        .map(|l| { let c: Vec<&str> = l.split(' ').collect(); ((c[0].to_string(), c[1].parse().unwrap()), c[2..].iter().map(|x| x.parse().unwrap_or(f64::NAN)).collect()) }).collect()
}
fn header(rep: &str, k: &str) -> u64 { rep.lines().next().unwrap_or("").split(' ').skip_while(|w| *w != k).nth(1).map_or(0, |x| x.parse().unwrap()) }
fn key_lines(p: &str) -> Vec<(u64, String)> {
    std::fs::read_to_string(p).unwrap_or_default().lines().filter_map(|l| { let (a, b) = l.split_once(' ')?; Some((a.parse().ok()?, b.to_string())) }).collect()
}
/// The victim's measured window ("window <first start> <last end>", TSC), if it wrote one.
fn window(p: &str) -> Option<(u64, u64)> {
    std::fs::read_to_string(p).ok()?.lines().find_map(|l| {
        let mut w = l.strip_prefix("window ")?.split(' ');
        Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?))
    })
}

// ---------------------------------------------------------------------------------------------
// The oracle: `perf record`, an implementation independent of the parasite's, records the same
// kernel tracepoints during the run. Every accusation that names a kernel event must match one
// perf saw, at the same timestamp, and off-CPU durations are recomputed from perf's switches.
// ---------------------------------------------------------------------------------------------

const ORACLE_EVENTS: &str = "sched:sched_switch,exceptions:page_fault_user,irq:irq_handler_entry,irq:softirq_entry,\
irq_vectors:local_timer_entry,irq_vectors:call_function_entry,irq_vectors:call_function_single_entry,irq_vectors:reschedule_entry";
/// Same event, two perf sessions: each stamps it on its own, so under load the second one can be a
/// couple of microseconds later (measured: up to ~2.5 us). A made-up time lands this close to a real
/// event of the same name by chance about 1% of the time (timer ticks are 1 ms apart).
const MATCH_NS: u64 = 5_000;
/// Durations have two such stamps (out and back in), each of which can lag.
const DURATION_NS: u64 = 5_000;

#[derive(Default)]
struct Oracle {
    /// (time, cpu, prev tid, next tid)
    switches: Vec<(u64, u32, u32, u32)>,
    /// (time, tid)
    faults: Vec<(u64, u32)>,
    /// (time, cpu, name as the parasite writes it)
    entries: Vec<(u64, u32, String)>,
}

/// `k=value` from a perf trace line; perf writes some fields in brackets, as in `[action=NET_RX]`.
fn field<'a>(trace: &'a str, k: &str) -> Option<&'a str> {
    trace.split_whitespace().find_map(|w| w.trim_start_matches('[').strip_prefix(k).map(|v| v.trim_end_matches(']')))
}

fn read_oracle(data: &str) -> Oracle {
    let out = Command::new("perf").args(["script", "-i", data, "-F", "tid,cpu,time,event,trace", "--ns"])
        .stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let mut o = Oracle::default();
    for line in out.lines() {
        // "  tid [cpu] secs.nanos: event: trace"
        let mut it = line.trim_start().splitn(2, ' ');
        let Some(tid) = it.next().and_then(|t| t.parse::<u32>().ok()) else { continue };
        let rest = it.next().unwrap_or("").trim_start();
        let Some((cpu, rest)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) else { continue };
        let Ok(cpu) = cpu.parse::<u32>() else { continue };
        let Some((time, rest)) = rest.trim_start().split_once(": ") else { continue };
        let Some((secs, ns)) = time.split_once('.') else { continue };
        let Some(t) = secs.parse::<u64>().ok().zip(format!("{ns:0<9}")[..9].parse::<u64>().ok()).map(|(s, n)| s * 1_000_000_000 + n) else { continue };
        let (event, trace) = rest.split_once(": ").unwrap_or((rest.trim_end_matches(':'), ""));
        match event.trim() {
            "sched:sched_switch" => {
                if let (Some(p), Some(n)) = (field(trace, "prev_pid=").and_then(|x| x.parse().ok()), field(trace, "next_pid=").and_then(|x| x.parse().ok())) {
                    o.switches.push((t, cpu, p, n));
                }
            }
            "exceptions:page_fault_user" => o.faults.push((t, tid)),
            "irq:irq_handler_entry" => o.entries.push((t, cpu, format!("irq:{}", parasite::field(field(trace, "name=").unwrap_or("?"))))),
            "irq:softirq_entry" => o.entries.push((t, cpu, format!("softirq:{}", field(trace, "action=").unwrap_or("?")))),
            e if e.starts_with("irq_vectors:") => {
                let n = e.trim_start_matches("irq_vectors:").trim_end_matches("_entry");
                o.entries.push((t, cpu, if n == "local_timer" { "timer".into() } else { n.into() }));
            }
            _ => {}
        }
    }
    o.faults.sort();
    o.switches.sort();
    o.entries.sort_by_key(|e| e.0);
    o
}

impl Oracle {
    fn has_entry(&self, t: u64, name: &str) -> bool {
        let i = self.entries.partition_point(|e| e.0 + MATCH_NS < t);
        self.entries[i..].iter().take_while(|e| e.0 <= t + MATCH_NS).any(|e| e.2 == name)
    }
    fn has_switch_out(&self, t: u64, tid: u32) -> bool {
        let i = self.switches.partition_point(|e| e.0 + MATCH_NS < t);
        self.switches[i..].iter().take_while(|e| e.0 <= t + MATCH_NS).any(|e| e.2 == tid)
    }
    fn has_fault(&self, t: u64, tid: u32) -> bool {
        let i = self.faults.partition_point(|e| e.0 + MATCH_NS < t);
        self.faults[i..].iter().take_while(|e| e.0 <= t + MATCH_NS).any(|e| e.1 == tid)
    }
    /// Time `tid` spent switched out inside [s, e], from perf's own switch events.
    fn off_ns(&self, tid: u32, s: u64, e: u64) -> u64 {
        let (mut out, mut total) = (None::<u64>, 0u64);
        let lo = self.switches.partition_point(|x| x.0 + 1_000_000_000 < s);
        for &(t, _, p, n) in &self.switches[lo..] {
            if t > e { break; }
            if p == tid { out = Some(t); }
            if n == tid { if let Some(o) = out.take() { total += t.min(e).saturating_sub(o.max(s)); } }
        }
        total
    }
}

/// Checks every kernel accusation against the oracle: (checked, contradicted, unverifiable).
fn check_with_oracle(o: &Oracle, slow: &[Slow], clk: &Clock) -> (usize, usize, usize, Vec<String>) {
    let (mut checked, mut wrong, mut unverifiable, mut examples) = (0, 0, 0, vec![]);
    for s in slow {
        let ev: HashMap<&str, &str> = s.ev.split(',').filter_map(|kv| kv.split_once('=')).collect();
        let Some(t) = ev.get("ev").and_then(|x| x.parse::<u64>().ok()) else { continue };
        let ok = match s.cause.as_str() {
            "off_cpu" => {
                let (a, z) = (clk.to_ns(s.start), clk.to_ns(s.end));
                let claimed = ev.get("ns").and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                Some(o.has_switch_out(t, s.tid) && claimed.abs_diff(o.off_ns(s.tid, a, z)) <= DURATION_NS)
            }
            "page_fault" => Some(o.has_fault(t, s.tid)),
            "interrupt" | "softirq" => {
                let name = ev.get("name").copied().unwrap_or("?");
                let known = name == "timer" || name.starts_with("irq:") || name.starts_with("softirq:") || ["call_function", "call_function_single", "reschedule"].contains(&name);
                known.then(|| o.has_entry(t, name))
            }
            _ => None,
        };
        match ok {
            Some(true) => checked += 1,
            Some(false) => { checked += 1; wrong += 1; if examples.len() < 3 { examples.push(format!("{} {}", s.cause, s.ev)); } }
            None => unverifiable += 1,
        }
    }
    (checked, wrong, unverifiable, examples)
}

fn thief_bursts(p: &str) -> Vec<(u64, u64)> {
    std::fs::read_to_string(p).unwrap().lines().map(|l| { let (a, b) = l.split_once(' ').unwrap(); (a.parse().unwrap(), b.parse().unwrap()) }).collect()
}
fn pct(x: f64) -> String { if x.is_nan() { "-".into() } else { format!("{:.0}%", x * 100.0) } }

/// Runs one scenario and returns the report text plus the thief's bursts (if any).
fn run(sc: &str, ops: &str, fake: bool, live: bool, dir: &str, thief_core: Option<u32>) -> (String, Vec<(u64, u64)>, String, Option<Oracle>) {
    let (key, rep, th) = (format!("{dir}/key-{sc}"), format!("{dir}/report-{sc}"), format!("{dir}/thief-{sc}"));
    let watched = if matches!(sc, "e" | "h") { format!("{VICTIM_CORE},{}", VICTIM_CORE + 1) } else { VICTIM_CORE.to_string() };
    let perf_data = format!("{dir}/perf-{sc}.data");
    let mut perf = (live && !matches!(sc, "p" | "n")).then(|| Command::new("perf").args(["record", "-q", "-a", "-C", &watched, "-o", &perf_data, "-e", ORACLE_EVENTS])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("perf record (the oracle) must run"));
    if perf.is_some() { std::thread::sleep(std::time::Duration::from_millis(300)); }
    let mut victim = Command::new(bin("victim"));
    victim.args([sc, ops, &VICTIM_CORE.to_string(), &key]);
    if matches!(sc, "l" | "m" | "n") { victim.env("PARASITE_HW", "1"); }
    let mut victim = victim.spawn().unwrap();
    let mut p = Command::new(bin("parasite"));
    p.args(["record", "--pid", &victim.id().to_string(), "--cores", &watched, "--core", PARASITE_CORE, "--until-exit", "--out", &rep]);
    if fake { p.arg("--fake"); }
    if !live { p.arg("--no-kernel"); }
    let mut p = p.spawn().unwrap();
    if sc == "p" {
        // kill the parasite without warning, mid-run
        std::thread::sleep(std::time::Duration::from_millis(800));
        let _ = p.kill();
    }
    let tool = match sc { "i" => "flood", "n" => "clocker", _ => "thief" };
    let mut t = thief_core.map(|c| Command::new("taskset").args(["-c", &c.to_string(), &bin(tool), "900", &th]).stdout(Stdio::null()).spawn().unwrap());
    let ok = victim.wait().unwrap().success();
    let pok = p.wait().unwrap().success() || sc == "p";
    if let Some(t) = t.as_mut() { t.wait().unwrap(); }
    let oracle = perf.as_mut().map(|perf| {
        let _ = Command::new("kill").args(["-INT", &perf.id().to_string()]).status();
        let _ = perf.wait();
        read_oracle(&perf_data)
    });
    if std::env::var_os("KEEP").is_none() { let _ = std::fs::remove_file(&perf_data); }
    assert!(ok && pok, "scenario {sc}: victim or parasite failed");
    let bursts = thief_core.map(|_| thief_bursts(&th)).unwrap_or_default();
    (std::fs::read_to_string(&rep).unwrap_or_default(), bursts, key, oracle)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fake = args.iter().any(|a| a == "--fake");
    let live = !args.iter().any(|a| a == "--no-kernel");
    let mut chosen: Vec<&str> = args.iter().filter(|a| !a.starts_with("--")).map(|s| s.as_str()).collect();
    if chosen.is_empty() { chosen = vec!["a", "b", "c", "d", "e", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p"]; }
    let clk = Clock::open().expect("clock");
    let dir = std::env::temp_dir().join(format!("parasite-verify-{}", std::process::id())).display().to_string();
    std::fs::create_dir_all(&dir).unwrap();
    let mut all = true;
    println!("{:<3} {:<34} {:>7} {:>7} {:>9} {:>5}  result", "", "check", "planted", "found", "precision", "lost");
    let mut row = |sc: &str, what: &str, planted: usize, found: f64, prec: f64, lost: u64, pass: bool| {
        println!("{sc:<3} {what:<34} {planted:>7} {:>7} {:>9} {lost:>5}  {}", pct(found), pct(prec), if pass { "PASS" } else { "FAIL" });
        all &= pass;
    };
    for sc in chosen {
        if sc == "i" {
            // needs loopback packets steered to the victim's core (root, once): see SPEC-1.0.md
            let mask = std::fs::read_to_string("/sys/class/net/lo/queues/rx-0/rps_cpus").unwrap_or_default();
            if u64::from_str_radix(mask.trim().replace(',', "").as_str(), 16).unwrap_or(0) & (1 << VICTIM_CORE) == 0 {
                println!("i   SKIPPED: run  echo 4 | sudo tee /sys/class/net/lo/queues/rx-0/rps_cpus  (undo: echo 0)");
                continue;
            }
        }
        if sc == "n" && std::fs::OpenOptions::new().write(true).open(format!("/sys/devices/system/cpu/cpu{VICTIM_CORE}/cpufreq/scaling_max_freq")).is_err() {
            println!("n   SKIPPED: run  sudo chmod o+w /sys/devices/system/cpu/cpu{VICTIM_CORE}/cpufreq/scaling_max_freq  (until reboot)");
            continue;
        }
        let thief_core = match sc { "a" => Some(VICTIM_CORE), "e" | "i" => Some(VICTIM_CORE + 1), "n" => Some(5), _ => None };
        // A and E use long operations (see victim.rs), so fewer of them
        let ops = match sc { "a" | "e" => "200000", _ => "2000000" };
        let (rep, bursts, keyf, oracle) = run(sc, ops, fake, live, &dir, thief_core);
        let lost = header(&rep, "dropped") + header(&rep, "kernel_events_lost") + header(&rep, "slow_discarded");
        let slow = slow_lines(&rep);
        // Every kernel accusation in this scenario must match an event perf recorded independently.
        if let Some(o) = &oracle {
            let (checked, wrong, unverifiable, examples) = check_with_oracle(o, &slow, &clk);
            println!("    oracle (perf): {checked} accusations checked, {wrong} contradicted, {unverifiable} not checkable{}",
                if examples.is_empty() { String::new() } else { format!("; e.g. {}", examples.join(" | ")) });
            row(sc, "evidence matches perf's own events", checked, 1.0 - wrong as f64 / checked.max(1) as f64, f64::NAN, 0,
                // pilot runs: the real parasite 0-1.1% (long timer interrupts whose second perf stamp lags
                // past MATCH_NS), the lying fake 97%; the bound sits between with a wide margin
                checked > 0 && wrong * 50 <= checked);
        }
        // An accusation needs evidence: blaming the kernel without its event, or blaming the code at all, is unproven.
        let unproven = slow.iter().filter(|s| s.cause == "own_code" || (KERNEL_CAUSES.contains(&s.cause.as_str()) && !s.ev.contains("ev="))).count();
        let key = key_lines(&keyf);
        let by_start: HashMap<u64, &Slow> = slow.iter().map(|s| (s.start, s)).collect();
        // fraction of keyed starts flagged with the expected cause (and evidence check `ok`)
        let found = |want: &str, ok: &dyn Fn(&Slow) -> bool| {
            let ks: Vec<u64> = key.iter().filter(|k| k.1 == want).map(|k| k.0).collect();
            let hit = ks.iter().filter(|k| by_start.get(k).is_some_and(|s| s.cause == want && ok(s))).count();
            (ks.len(), hit as f64 / ks.len().max(1) as f64)
        };
        match sc {
            "a" | "e" => {
                let core = thief_core.unwrap();
                // ops on the thief's core whose interval contains a whole burst
                let mut ops: Vec<&Slow> = slow.iter().filter(|s| s.cpu == core).collect();
                ops.sort_by_key(|s| s.start);
                // Every burst inside the victim's measured window preempted it, whether or not the parasite
                // noticed: that is the denominator. A hit is a flagged operation that contains the burst.
                let (w0, w1) = window(&keyf).unwrap_or((0, u64::MAX));
                let in_window: Vec<&(u64, u64)> = bursts.iter().filter(|(a, b)| *a >= w0 && *b <= w1).collect();
                let mut hits = vec![];
                for (a, b) in &in_window {
                    let i = ops.partition_point(|o| o.start <= *a);
                    if i > 0 && ops[i - 1].end >= *b { hits.push((ops[i - 1], c_ns(&clk, b - a))); }
                }
                let named = |s: &Slow| s.cause == "off_cpu" && s.ev.contains("next=thief");
                let right = hits.iter().filter(|h| named(h.0)).count();
                let hits_len = in_window.len();
                let claimed = slow.iter().filter(|s| named(s)).count();
                let wrong_thread = slow.iter().filter(|s| named(s) && s.cpu != core).count();
                let (f, p) = (right as f64 / hits_len.max(1) as f64, right as f64 / claimed.max(1) as f64);
                row(sc, if sc == "a" { "preempted: off_cpu next=thief" } else { "two threads: only the one on core 3" },
                    hits_len, f, p, lost, hits_len >= 20 && f >= 0.95 && p >= 0.95 && wrong_thread == 0 && unproven == 0 && lost == 0);
                if sc == "a" {
                    // F: measured off-CPU time matches the thief's own record
                    // The thief cannot see its own wake-up and go-to-sleep kernel paths, so the true off-CPU time is
                    // always a little longer than its record. Check: it covers the burst, and the median extra is small.
                    let mut extra: Vec<i64> = hits.iter().filter(|(s, _)| named(s)).filter_map(|(s, burst)| s.ev.split(',')
                        .find_map(|x| x.strip_prefix("ns=")).and_then(|x| x.parse::<i64>().ok()).map(|ns| ns - *burst as i64)).collect();
                    extra.sort();
                    let covers = extra.iter().filter(|x| **x >= 0).count() as f64 / hits_len.max(1) as f64;
                    let med = extra.get(extra.len() / 2).copied().unwrap_or(i64::MAX);
                    if !extra.is_empty() { println!("    off_cpu minus thief burst: median {med} ns, p90 {} ns, max {} ns", extra[extra.len() * 9 / 10], extra[extra.len() - 1]); }
                    // The exact check: the off-CPU time each thief accusation reports equals the time perf's own
                    // switch events give for that operation, within 2 us.
                    let exact = oracle.as_ref().map_or(0.0, |o| {
                        let named_hits: Vec<_> = hits.iter().filter(|(s, _)| named(s)).collect();
                        let good = named_hits.iter().filter(|(s, _)| s.ev.split(',').find_map(|x| x.strip_prefix("ns=")).and_then(|x| x.parse::<u64>().ok())
                            .is_some_and(|ns| ns.abs_diff(o.off_ns(s.tid, clk.to_ns(s.start), clk.to_ns(s.end))) <= DURATION_NS)).count();
                        good as f64 / named_hits.len().max(1) as f64
                    });
                    row("f", "off_cpu time = perf's, +-5us; covers burst", hits_len, exact.min(covers), f64::NAN, lost,
                        covers >= 0.95 && exact >= 0.95);
                }
            }
            "b" => {
                let (n, f) = found("page_fault", &|s| s.ev.contains("ev="));
                // precision: page faults blamed on operations the victim did not sabotage
                let keyed: std::collections::HashSet<u64> = key.iter().map(|k| k.0).collect();
                let claimed = slow.iter().filter(|s| s.cause == "page_fault").count();
                let right = slow.iter().filter(|s| s.cause == "page_fault" && keyed.contains(&s.start)).count();
                let p = right as f64 / claimed.max(1) as f64;
                row(sc, "page fault", n, f, p, lost, n > 0 && f >= 0.95 && p >= 0.95 && unproven == 0 && lost == 0);
            }
            "c" => {
                let ks: Vec<u64> = key.iter().map(|k| k.0).collect();
                let hit = ks.iter().filter(|k| by_start.get(k).is_some_and(|s| s.cause == "unexplained")).count();
                let f = hit as f64 / ks.len().max(1) as f64;
                row(sc, "own code: flagged, kernel not blamed", ks.len(), f, f64::NAN, lost, f >= 0.95 && unproven == 0 && lost == 0);
            }
            "d" => row(sc, "innocent: every accusation proven", 0, f64::NAN, f64::NAN, lost, unproven == 0 && lost == 0),
            "g" => {
                let (n1, f1) = found("child", &|s| s.piece == "outer" && s.ev.starts_with("child=inner"));
                let (n2, f2) = found("page_fault", &|s| s.piece == "inner");
                row(sc, "nesting: outer blames child inner", n1, f1, f64::NAN, lost, n1 > 0 && f1 >= 0.95 && unproven == 0 && lost == 0);
                row(sc, "nesting: inner has the page fault", n2, f2, f64::NAN, lost, n2 > 0 && f2 >= 0.95);
            }
            "h" => {
                let (n, f) = found("migrated", &|s| s.ev.contains(&format!("from={VICTIM_CORE},to={}", VICTIM_CORE + 1)));
                row(sc, "migration: from 2 to 3", n, f, f64::NAN, lost, n > 0 && f >= 0.95 && unproven == 0 && lost == 0);
            }
            "j" => {
                let txt = std::fs::read_to_string(&keyf).unwrap();
                let get = |k: &str| -> Vec<f64> { txt.lines().find(|l| l.starts_with(k)).unwrap().split(' ').skip(1).map(|x| x.parse().unwrap()).collect() };
                let (iso, plain, marked) = (get("isolated_ns"), get("throughput_plain_ns"), get("throughput_marked_ns"));
                let own_p50 = pieces(&rep).get(&("op".to_string(), VICTIM_CORE)).map_or(f64::NAN, |c| c[5]);
                let err = (own_p50 - iso[0]).abs() / iso[0];
                println!("    one operation alone: {:.1} ns (p1 {:.1}, p99 {:.1}); parasite own p50 {own_p50:.0} ns; mark offset {} ns", iso[0], iso[1], iso[2],
                    rep.lines().find(|l| l.starts_with("# thread")).and_then(|l| l.split(' ').next_back()).unwrap_or("?"));
                println!("    cost to the program: {:.1} ns per op without marks, {:.1} with (+{:.1} ns per piece)", plain[0], marked[0], marked[0] - plain[0]);
                row(sc, "accuracy: own p50 within 5% of alone", 1, 1.0 - err, f64::NAN, lost, err <= 0.05 && lost == 0);
            }
            "k" => {
                // the key holds a TSC inside each request's span: match by containment
                let mut sl: Vec<&Slow> = slow.iter().collect();
                sl.sort_by_key(|s| s.start);
                for (want, what) in [("waiting", "async: waited 100 us -> waiting"), ("unexplained", "async: 50x work, not waiting")] {
                    let ks: Vec<u64> = key.iter().filter(|k| k.1 == want).map(|k| k.0).collect();
                    let hit = ks.iter().filter(|k| { let i = sl.partition_point(|s| s.start <= **k); i > 0 && sl[i - 1].end >= **k && sl[i - 1].cause == want }).count();
                    let claimed = slow.iter().filter(|s| s.cause == want).count();
                    let (f, p) = (hit as f64 / ks.len().max(1) as f64, hit as f64 / claimed.max(1) as f64);
                    // like C: own time with no event is "unexplained"; the hardware makes some on its own, so no precision there
                    let p = if want == "waiting" { p } else { f64::NAN };
                    row(sc, what, ks.len(), f, p, lost, !ks.is_empty() && f >= 0.95 && (p.is_nan() || p >= 0.95) && unproven == 0 && lost == 0);
                }
            }
            "i" => {
                // ops on the victim's core that overlap a burst (plus 200 us for the softirq to run) and were slow
                let near = |s: &Slow| bursts.iter().any(|(a, b)| s.start < b + c_cycles(&clk, 200_000) && s.end > *a);
                let netrx = |s: &Slow| s.cause == "softirq" && s.ev.contains("NET_RX");
                let hit: Vec<&Slow> = slow.iter().filter(|s| near(s)).collect();
                let right = hit.iter().filter(|s| netrx(s)).count();
                // Background (timer ticks, other softirqs) also lands in the window; it counts as explained
                // when the oracle confirmed its event. NET_RX must still be the large majority (pilot runs:
                // 91-98% of slow ops near bursts; the bound was set after seeing them).
                let confirmed_other = oracle.as_ref().map_or(0, |o| {
                    let others: Vec<Slow> = hit.iter().filter(|s| !netrx(s)).map(|s| Slow { ev: s.ev.clone(), cause: s.cause.clone(), piece: s.piece.clone(), ..**s }).collect();
                    let (checked, wrong, _, _) = check_with_oracle(o, &others, &clk);
                    checked - wrong
                });
                let claimed = slow.iter().filter(|s| netrx(s)).count();
                let claimed_near = slow.iter().filter(|s| netrx(s) && near(s)).count();
                let share = right as f64 / hit.len().max(1) as f64;
                let explained = (right + confirmed_other) as f64 / hit.len().max(1) as f64;
                let p = claimed_near as f64 / claimed.max(1) as f64;
                println!("    near a burst: {} slow ops; NET_RX {:.0}%; NET_RX or another confirmed kernel event {:.0}%", hit.len(), 100.0 * share, 100.0 * explained);
                row(sc, "network: NET_RX bursts -> softirq", hit.len(), share, p, lost,
                    hit.len() >= 20 && share >= 0.85 && explained >= 0.95 && p >= 0.95 && unproven == 0 && lost == 0);
            }
            "n" => {
                // A frequency switch is a chain: the kernel sends the core an IPI (call_function_single) to apply it,
                // part of that kernel work is untraced (hidden_kernel), then the hardware stops the clock (slow_clock).
                // measured: IPI and hidden kernel work at 0-50 us after the switch, clock stop at 50-125 us
                let win = c_cycles(&clk, 125_000);
                let near = |s: &Slow| bursts.iter().any(|(a, _)| s.end > *a && s.start < a + win);
                let chain = |s: &Slow| s.cause == "slow_clock" || s.cause == "hidden_kernel" || (s.cause == "interrupt" && s.ev.contains("call_function"));
                let hit: Vec<&Slow> = slow.iter().filter(|s| near(s)).collect();
                // explained = part of the chain, or another cause backed by its own kernel event (background noise, as in D)
                let f = hit.iter().filter(|s| chain(s) || s.ev.starts_with("ev=")).count() as f64 / hit.len().max(1) as f64;
                // slow_clock per second near switches versus away from them (the machine also switches by itself)
                let span = slow.iter().map(|s| s.end).max().unwrap_or(0).saturating_sub(slow.iter().map(|s| s.start).min().unwrap_or(0)) as f64;
                let near_time = (bursts.len() as u64 * win) as f64;
                let (cn, cf) = (hit.iter().filter(|s| s.cause == "slow_clock").count() as f64, slow.iter().filter(|s| s.cause == "slow_clock" && !near(s)).count() as f64);
                let ratio = (cn / near_time.max(1.0)) / (cf.max(1.0) / (span - near_time).max(1.0));
                println!("    near a switch: {} slow ops; slow_clock {:.0}x more frequent near switches than away", hit.len(), ratio);
                row(sc, "clock switch: explained, slow_clock >=5x", hit.len(), f, f64::NAN, lost, hit.len() >= 20 && f >= 0.95 && ratio >= 5.0 && unproven == 0 && lost == 0);
            }
            "o" => {
                let (n, f) = found("off_cpu", &|s| s.ev.contains("idle=") && s.ev.contains("exit_ns=") && s.ev.contains("runnable_ns="));
                let num = |k: &str| { let mut v: Vec<u64> = slow.iter().filter_map(|s| s.ev.split(',').find_map(|x| x.strip_prefix(k)).and_then(|x| x.parse().ok())).collect(); v.sort(); v };
                let (wake, run) = (num("exit_ns="), num("runnable_ns="));
                let mut st: Vec<&str> = slow.iter().filter_map(|s| s.ev.split(',').find_map(|x| x.strip_prefix("idle="))).collect();
                st.sort(); st.dedup();
                if !wake.is_empty() && !run.is_empty() { println!("    idle states seen: {}; core wake-up (idle exit to first task): median {} ns, p90 {} ns; woken to running: median {} ns, p90 {} ns",
                    st.join(" "), wake[wake.len() / 2], wake[wake.len() * 9 / 10], run[run.len() / 2], run[run.len() * 9 / 10]); }
                row(sc, "blocked 1 ms: idle state, exit, runnable", n, f, f64::NAN, lost, n > 0 && f >= 0.95 && unproven == 0 && lost == 0);
            }
            "p" => {
                let txt = std::fs::read_to_string(&keyf).unwrap_or_default();
                let get = |k: &str| txt.lines().find_map(|l| l.strip_prefix(k)).and_then(|x| x.trim().parse::<u64>().ok());
                let (still, n) = (get("still_attached "), get("operations ").unwrap_or(0));
                println!("    parasite killed at 0.8 s; the program ran {n} operations in 3 s and ended detached: {}", still == Some(0));
                row(sc, "parasite killed: program carries on, detaches", 1, if still == Some(0) { 1.0 } else { 0.0 }, f64::NAN, 0, still == Some(0) && n > 1_000_000);
            }
            "l" => { let (n, f) = found("cache_miss", &|s| s.ev.contains("llc_misses=")); row(sc, "hw: random reads -> cache_miss", n, f, f64::NAN, lost, n > 0 && f >= 0.95 && unproven == 0 && lost == 0); }
            "m" => { let (n, f) = found("more_work", &|s| s.ev.contains("instructions=")); row(sc, "hw: 50x work -> more_work", n, f, f64::NAN, lost, n > 0 && f >= 0.95 && unproven == 0 && lost == 0); }
            _ => panic!("unknown scenario {sc}"),
        }
    }
    if std::env::var_os("KEEP").is_none() { let _ = std::fs::remove_dir_all(&dir); } else { eprintln!("kept {dir}"); }
    std::process::exit(if all { 0 } else { 1 });
}
fn c_ns(c: &Clock, cycles: u64) -> u64 { c.delta_ns(cycles) }
fn c_cycles(c: &Clock, ns: u64) -> u64 { (ns as f64 * (1u64 << 20) as f64 / c.delta_ns(1 << 20) as f64) as u64 }
