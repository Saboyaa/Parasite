//! verify [--fake] [--no-kernel] [scenarios...]: plants defects, runs `parasite record`, checks the report
//! against answer keys written by the victim (or the thief), never by the parasite. Exit 0 only if all pass.
use parasite::clock::Clock;
use std::{collections::HashMap, process::{Command, Stdio}};
const VICTIM_CORE: u32 = 2;
const PARASITE_CORE: &str = "9";
const KERNEL_CAUSES: [&str; 5] = ["off_cpu", "page_fault", "interrupt", "softirq", "migrated"];

fn bin(n: &str) -> String { format!("{}/{n}", std::env::current_exe().unwrap().parent().unwrap().display()) }

/// One "## slow" line of the report.
struct Slow { start: u64, end: u64, _tid: u32, piece: String, cpu: u32, ev: String, cause: String }

fn slow_lines(rep: &str) -> Vec<Slow> {
    rep.lines().skip_while(|l| !l.starts_with("## slow")).skip(1).map(|l| {
        let c: Vec<&str> = l.split(' ').collect();
        Slow { start: c[0].parse().unwrap(), end: c[1].parse().unwrap(), _tid: c[2].parse().unwrap(), piece: c[3].into(), cpu: c[4].parse().unwrap(),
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
fn thief_bursts(p: &str) -> Vec<(u64, u64)> {
    std::fs::read_to_string(p).unwrap().lines().map(|l| { let (a, b) = l.split_once(' ').unwrap(); (a.parse().unwrap(), b.parse().unwrap()) }).collect()
}
fn pct(x: f64) -> String { if x.is_nan() { "-".into() } else { format!("{:.0}%", x * 100.0) } }

/// Runs one scenario and returns the report text plus the thief's bursts (if any).
fn run(sc: &str, ops: &str, fake: bool, live: bool, dir: &str, thief_core: Option<u32>) -> (String, Vec<(u64, u64)>, String) {
    let (key, rep, th) = (format!("{dir}/key-{sc}"), format!("{dir}/report-{sc}"), format!("{dir}/thief-{sc}"));
    let mut victim = Command::new(bin("victim"));
    victim.args([sc, ops, &VICTIM_CORE.to_string(), &key]);
    if matches!(sc, "l" | "m" | "n") { victim.env("PARASITE_HW", "1"); }
    let mut victim = victim.spawn().unwrap();
    let cores = if matches!(sc, "e" | "h") { format!("{VICTIM_CORE},{}", VICTIM_CORE + 1) } else { VICTIM_CORE.to_string() };
    let mut p = Command::new(bin("parasite"));
    p.args(["record", "--pid", &victim.id().to_string(), "--cores", &cores, "--core", PARASITE_CORE, "--until-exit", "--out", &rep]);
    if fake { p.arg("--fake"); }
    if !live { p.arg("--no-kernel"); }
    let mut p = p.spawn().unwrap();
    let tool = match sc { "i" => "flood", "n" => "clocker", _ => "thief" };
    let mut t = thief_core.map(|c| Command::new("taskset").args(["-c", &c.to_string(), &bin(tool), "900", &th]).stdout(Stdio::null()).spawn().unwrap());
    let ok = victim.wait().unwrap().success();
    let pok = p.wait().unwrap().success();
    if let Some(t) = t.as_mut() { t.wait().unwrap(); }
    assert!(ok && pok, "scenario {sc}: victim or parasite failed");
    let bursts = thief_core.map(|_| thief_bursts(&th)).unwrap_or_default();
    (std::fs::read_to_string(&rep).unwrap(), bursts, key)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fake = args.iter().any(|a| a == "--fake");
    let live = !args.iter().any(|a| a == "--no-kernel");
    let mut chosen: Vec<&str> = args.iter().filter(|a| !a.starts_with("--")).map(|s| s.as_str()).collect();
    if chosen.is_empty() { chosen = vec!["a", "b", "c", "d", "e", "g", "h", "i", "j", "k", "l", "m", "n", "o"]; }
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
        let ops = match sc { "a" | "e" => "4000000", _ => "2000000" };
        let (rep, bursts, keyf) = run(sc, ops, fake, live, &dir, thief_core);
        let lost = header(&rep, "dropped") + header(&rep, "kernel_events_lost") + header(&rep, "slow_discarded");
        let slow = slow_lines(&rep);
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
                let mut hits = vec![];
                for (a, b) in &bursts {
                    let i = ops.partition_point(|o| o.start <= *a);
                    if i > 0 && ops[i - 1].end >= *b { hits.push((ops[i - 1], c_ns(&clk, b - a))); }
                }
                let named = |s: &Slow| s.cause == "off_cpu" && s.ev.contains("next=thief");
                let right = hits.iter().filter(|h| named(h.0)).count();
                let claimed = slow.iter().filter(|s| named(s)).count();
                let wrong_thread = slow.iter().filter(|s| named(s) && s.cpu != core).count();
                let (f, p) = (right as f64 / hits.len().max(1) as f64, right as f64 / claimed.max(1) as f64);
                row(sc, if sc == "a" { "preempted: off_cpu next=thief" } else { "two threads: only the one on core 3" },
                    hits.len(), f, p, lost, hits.len() >= 20 && f >= 0.95 && p >= 0.95 && wrong_thread == 0 && unproven == 0 && lost == 0);
                if sc == "a" {
                    // F: measured off-CPU time matches the thief's own record
                    // The thief cannot see its own wake-up and go-to-sleep kernel paths, so the true off-CPU time is
                    // always a little longer than its record. Check: it covers the burst, and the median extra is small.
                    let mut extra: Vec<i64> = hits.iter().filter(|(s, _)| named(s)).filter_map(|(s, burst)| s.ev.split(',')
                        .find_map(|x| x.strip_prefix("ns=")).and_then(|x| x.parse::<i64>().ok()).map(|ns| ns - *burst as i64)).collect();
                    extra.sort();
                    let covers = extra.iter().filter(|x| **x >= 0).count() as f64 / hits.len().max(1) as f64;
                    let med = extra.get(extra.len() / 2).copied().unwrap_or(i64::MAX);
                    if !extra.is_empty() { println!("    off_cpu minus thief burst: median {med} ns, p90 {} ns, max {} ns", extra[extra.len() * 9 / 10], extra[extra.len() - 1]); }
                    row("f", "off_cpu covers burst, median +<5us", hits.len(), covers, f64::NAN, lost, covers >= 0.95 && med < 5_000);
                }
            }
            "b" => { let (n, f) = found("page_fault", &|s| s.ev.contains("ev=")); row(sc, "page fault", n, f, f64::NAN, lost, n > 0 && f >= 0.95 && unproven == 0 && lost == 0); }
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
                let claimed = slow.iter().filter(|s| netrx(s)).count();
                let claimed_near = slow.iter().filter(|s| netrx(s) && near(s)).count();
                let (f, p) = (right as f64 / hit.len().max(1) as f64, claimed_near as f64 / claimed.max(1) as f64);
                row(sc, "network: NET_RX bursts -> softirq", hit.len(), f, p, lost, hit.len() >= 20 && f >= 0.95 && p >= 0.95 && unproven == 0 && lost == 0);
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
