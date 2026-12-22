# parasite

Takes one CPU core, watches the cores your program runs on, and tells you **where every nanosecond of each operation went**: your own code, its children, or the kernel (preempted and by whom, interrupts, softirqs, page faults, migrations). Every accusation carries the kernel event that proves it.

Built for latency-critical Rust services (trading systems, packet processing) to be run for seconds at a time, for example on the production machine outside market hours with replayed traffic.

```
 your program (cores 2,3)                         parasite (core 9)
 piece!("decode") ──► per-thread SPSC ring ──────┐
                      (/dev/shm/parasite-<pid>)  ├─► merge by time ─► per-op accounting ─► report
 kernel tracepoints on cores 2,3 ─► perf rings ──┘
```

## Use it
```toml
[dependencies]
parasite = { git = "https://github.com/Saboyaa/parasite" }
# in builds that must carry no marks at all:
# parasite = { git = "...", default-features = false }
```
```rust
fn on_packet(p: &[u8]) {
    let _p = parasite::piece!("on_packet");
    let msg = { let _d = parasite::piece!("decode"); decode(p) };   // pieces nest
    { let _b = parasite::piece!("book"); book.apply(&msg) };
}

// async: total span, time actually polled (running) and time waiting, with any executor (Tokio included)
let resp = parasite::traced!("fetch", client.get(url)).await;
```
Hardware counters (cycles, instructions, last-level cache misses, read with `rdpmc` at each mark) are opt-in: start the program with `PARASITE_HW=1`.
```
sudo parasite record --pid $(pidof my-service) --cores 2,3 --core 9 --for 10 --out run.txt
parasite report run.txt
```
Without root, once per boot: `sudo sysctl kernel.perf_event_paranoid=-1 && sudo chmod -R go+rX /sys/kernel/tracing`.

Each instrumented thread publishes its ring on its first mark; the parasite attaches and detaches at will. Until a parasite attaches, a mark costs two timestamp reads and one load.

## What the report says
Per (piece, core): count, p50 / p99 / p99.9 / max, **own** p50 and p99 (minus kernel time, children and the mark offset), kernel share, page faults, migrations. Then every slow operation (more than 5× its p50) with its verdict:

| Cause | Evidence in the report |
|---|---|
| `child` | the slow child piece and how much of the excess it explains |
| `migrated` | from core X to core Y (from `rdtscp` or from the scheduler), time off-CPU |
| `off_cpu` | who came in, when, and for exactly how long (`sched_switch` out/in) |
| `interrupt` / `softirq` | the handler (`timer`, the IRQ's name, `softirq:NET_RX`...) and its measured duration (entry/exit) |
| `page_fault` | when, and how many |
| `waiting` | async pieces: polls, running ns, waiting ns, typical waiting |
| `cache_miss` / `more_work` / `slow_clock` | with `PARASITE_HW=1` and no kernel event: LLC misses, instructions, or core cycles per TSC tick, each next to the piece's typical value |
| `unexplained` | no event at all: the time was the program's own (or the hardware's, if counters are off) |

## How it works
- **Marks:** `rdtsc` + `rdpid` to start, `rdtscp` to end (so the core of each end is known). Raw TSC goes into the ring; the parasite converts it to the kernel's perf clock with the `time_zero/time_mult/time_shift` the kernel publishes, so marks and kernel events share one clock with no calibration.
- **Rings:** one single-producer single-consumer ring per thread in shared memory. The producer keeps private copies of the indexes and only reads the consumer's cache line when the ring looks full; the parasite polls every ~50 µs instead of spinning on the rings. Full ring: drop and count, never wait.
- **Kernel:** `perf_event_open` on tracepoints per watched core (`sched_switch`, `page_fault_user`, IRQ and softirq entry/exit, every `irq_vectors:*` pair the kernel allows), all redirected into one mmap ring per core. No eBPF, no clang, no perf binary. Events from all cores are **merged by time** before accounting (a thread that hops 2 → 3 → 2 inside one operation is otherwise invisible).
- **Accounting:** each operation is judged 2 ms after it ends, once every core has delivered. Kernel time is the union of off-CPU and handler intervals inside it; handlers that ran while the thread was off-CPU belong to someone else.

## Proving it works
`./run.sh` builds and runs `verify` under a 400 MB memory cap. It plants each defect in a synthetic victim and compares the report with an answer key the victim (or a thief process) writes. Never the parasite.

| | Planted | Must say | Result (5 consecutive runs) |
|---|---|---|---|
| A | a thief takes the victim's core in 0.4 ms bursts | `off_cpu next=thief` | 98–100% found, 100% precision |
| F | same | off-CPU time covers each burst; median excess < 5 µs | 98–100% cover; excess median 1.4 µs, p90 2.3 µs (the thief's own wake-up/sleep path) |
| B | page returned with `madvise` before 1 in 1,000 ops | `page_fault` | 100% |
| C | 50× more work in 1 in 1,000 ops | flagged, kernel **not** blamed | 99% |
| D | nothing | every accusation carries its event | pass |
| E | two threads on cores 2 and 3, thief only on 3 | only the thread on 3 | 99–100%, 100% precision |
| G | `outer { inner }`, page fault inside `inner` | `outer`: `child=inner`; `inner`: `page_fault` | 99% / 99% |
| H | thread moved to core 3 and back inside one op | `migrated from=2 to=3` | 98% |
| I | UDP bursts to loopback, steered to the victim's core with RPS | `softirq:NET_RX` | 99% of ~3,000 hit ops, 100% precision |
| J | a ~100 ns operation | own p50 within 5% of the same op timed alone | 96–98% |
| K | async requests: 1 in 1,000 waits 100 µs; 1 in 1,000 works 50× more | `waiting` / not waiting, kernel not blamed | 98% (99% precision) / 98% |
| L | `PARASITE_HW=1`, 200 random reads over 64 MB in 1 in 1,000 ops | `cache_miss` | 99% |
| M | `PARASITE_HW=1`, 50× more work in 1 in 1,000 ops | `more_work` (instructions vs typical) | 99% |

0 lost tickets and 0 lost kernel events in every run; peak memory 70 MB (the 64 MB buffer of L). A fake parasite that guesses fails every scenario. The ~1–2% not found are the sabotages inside the 10,000-operation warm-up, when "normal" is not known yet. Scenario I needs `echo 4 | sudo tee /sys/class/net/lo/queues/rx-0/rps_cpus` (undo with `echo 0`) and skips itself otherwise.

**Cost to the program** (J, P-core, i7-1265U): a ~88 ns operation takes ~120 ns with marks: **about 32 ns per piece** of throughput, while the measurement itself adds 7–10 ns, which is subtracted. For pieces shorter than ~200 ns, mark the enclosing piece instead. With `PARASITE_HW=1`, each mark also reads three counters (~10 ns per read on a P-core); that extra cost to the program has not been measured yet.

## Things it found on a laptop
- With music playing in Firefox, its `AudioIPC` callback thread ran on the victim's core and preempted it ~23 times per run; the parasite named it.
- `kworker`s and a Wi-Fi IRQ thread preempting for 5–36 µs.
- ~230 slow operations per run (1.0–1.4 µs) on P-cores with **no** kernel event near them; zero on E-cores. Not SMI. Cause unknown (frequency or power-state transitions are the next suspect).

## Limits
- x86-64 Linux; needs `rdpid` for the cheapest start mark (falls back to `rdtscp`).
- Async pieces: when a piece barely waited, kernel events on its thread are used; when it waited, the thread ran other tasks meanwhile, so only `waiting` vs own time is reported.
- Hardware counters belong to the core type the thread started on (hybrid CPUs); C-states are not attributed; `slow_clock` has unit tests but no planted scenario (changing the clock needs root).
- `irq_work` entry/exit is refused by some kernels even with `perf_event_paranoid=-1`; refused events are listed in the report.

## Prior art
SHIM (ISCA 2015), KUtrace (Dick Sites), magic-trace (Jane Street), `perf sched timehist`, `rtla osnoise`.

## License
MIT
