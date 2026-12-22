//! verify [--fake] [--no-kernel]: runs the four scenarios and checks the parasite's report against the answer key.
//! Exit code 0 only if all four pass.
use std::{collections::HashMap, process::{Command, Stdio}};
const OPS: &str = "2000000";
const VICTIM_CORE: &str = "2";
const PARASITE_CORE: &str = "9";
const KERNEL_CAUSES: [&str; 3] = ["off_cpu", "page_fault", "interrupt"];
fn bin(n: &str) -> String { format!("{}/{n}", std::env::current_exe().unwrap().parent().unwrap().display()) }
/// (start, cause) for each line of a report or answer key.
fn read(p: &str) -> Vec<(u64, String)> {
    std::fs::read_to_string(p).unwrap_or_default().lines().filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| { let c: Vec<&str> = l.split(' ').collect(); (c[0].parse().unwrap(), c[c.len() - 1].to_string()) }).collect()
}
fn main() {
    let fake = std::env::args().any(|a| a == "--fake");
    let live = !std::env::args().any(|a| a == "--no-kernel");
    let dir = std::env::temp_dir().join(format!("parasite-verify-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = |n: &str| dir.join(n).display().to_string();
    let mut all = true;
    println!("{:<3} {:>7} {:>7} {:>7} {:>9} {:>5} {:>11}  {}", "", "planted", "flagged", "found", "precision", "lost", "unexplained", "result");
    for sc in ["a", "b", "c", "d"] {
        let (ring, key, rep, thief) = (d(&format!("ring-{sc}")), d(&format!("key-{sc}")), d(&format!("report-{sc}")), d(&format!("thief-{sc}")));
        let _ = std::fs::remove_file(&ring);
        let mut p = Command::new(bin("parasite"));
        p.args([&ring, PARASITE_CORE, &rep]);
        if fake { p.arg("--fake"); }
        if live { p.args(["--kernel", VICTIM_CORE]); }
        let mut p = p.spawn().unwrap();
        let mut th = (sc == "a").then(|| Command::new("taskset").args(["-c", VICTIM_CORE, &bin("thief"), "800", &thief]).stdout(Stdio::null()).spawn().unwrap());
        let ok = Command::new(bin("victim")).args([sc, OPS, VICTIM_CORE, &ring, &key]).status().unwrap().success();
        assert!(ok && p.wait().unwrap().success(), "scenario {sc}: victim or parasite failed");
        if let Some(t) = th.as_mut() { t.wait().unwrap(); }
        let report = std::fs::read_to_string(&rep).unwrap();
        let field = |k: &str| report.split_whitespace().skip_while(|w| *w != k).nth(1).map_or(0u64, |x| x.parse().unwrap());
        let lost = field("dropped") + field("kernel_events_lost");
        let flagged = read(&rep);
        // answer key: b and c come from the victim; a comes from the thief (operations that contain one of its bursts)
        let mut key: HashMap<u64, String> = read(&key).into_iter().collect();
        if sc == "a" {
            let mut ops: Vec<(u64, u64)> = report.lines().filter(|l| !l.starts_with('#'))
                .map(|l| { let c: Vec<u64> = l.split(' ').take(2).map(|x| x.parse().unwrap()).collect(); (c[0], c[1]) }).collect();
            ops.sort();
            for x in std::fs::read_to_string(&thief).unwrap().lines() {
                let (a, b) = x.split_once(' ').unwrap();
                let (a, b): (u64, u64) = (a.parse().unwrap(), b.parse().unwrap());
                let i = ops.partition_point(|o| o.0 <= a);
                if i > 0 && ops[i - 1].1 >= b { key.insert(ops[i - 1].0, "off_cpu".into()); }
            }
        }
        // An accusation needs evidence: blaming the kernel without the event, or blaming the code at all, is unproven.
        let unproven = report.lines().filter(|l| !l.starts_with('#')).filter(|l| {
            let c: Vec<&str> = l.split(' ').collect();
            let (cause, ev) = (c[c.len() - 1], c[c.len() - 2]);
            cause == "own_code" || (KERNEL_CAUSES.contains(&cause) && !ev.contains("ev="))
        }).count();
        let unexplained = flagged.iter().filter(|(_, c)| c == "unexplained").count();
        let (found, precision, pass) = match sc {
            "a" | "b" => {
                let want = if sc == "a" { "off_cpu" } else { "page_fault" };
                // right = in the answer key, with the right cause, and in A also naming the thief
                let right = report.lines().filter(|l| !l.starts_with('#')).filter(|l| {
                    let c: Vec<&str> = l.split(' ').collect();
                    let start: u64 = c[0].parse().unwrap();
                    key.get(&start).map_or(false, |x| x == c[c.len() - 1]) && (sc != "a" || l.contains("next=thief"))
                }).count();
                // In A, only accusations naming the planted thief are scored; real preemption by other
                // processes (music, kworkers) is allowed as long as it carries its event, like in D.
                let claimed = report.lines().filter(|l| !l.starts_with('#') && l.ends_with(&format!(" {want}"))
                    && (sc != "a" || l.contains("next=thief"))).count();
                let (f, p) = (right as f64 / key.len().max(1) as f64, right as f64 / claimed.max(1) as f64);
                (f, p, !key.is_empty() && f >= 0.95 && p >= 0.95)
            }
            // C: at least 95% of the sabotaged operations flagged, and the kernel not blamed for them
            "c" => {
                let right = flagged.iter().filter(|(i, c)| key.contains_key(i) && c == "unexplained").count();
                let f = right as f64 / key.len().max(1) as f64;
                (f, f64::NAN, !key.is_empty() && f >= 0.95)
            }
            // D: nothing planted; every accusation must carry its evidence
            _ => (f64::NAN, f64::NAN, true),
        };
        let pass = pass && lost == 0 && unproven == 0;
        all &= pass;
        let pct = |x: f64| if x.is_nan() { "-".to_string() } else { format!("{:.0}%", x * 100.0) };
        println!("{sc:<3} {:>7} {:>7} {:>7} {:>9} {:>5} {:>11}  {}", key.len(), flagged.len(), pct(found), pct(precision), lost, unexplained, if pass { "PASS" } else { "FAIL" });
    }
    if std::env::var_os("KEEP").is_none() { let _ = std::fs::remove_dir_all(&dir); } else { eprintln!("kept {}", dir.display()); }
    std::process::exit(if all { 0 } else { 1 });
}
