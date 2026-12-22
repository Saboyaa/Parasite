<p align="center">
  <img src="docs/mascot.svg" width="180" alt="parasite mascot: a small tick holding on to a CPU chip, with a stopwatch">
</p>

<h1 align="center">parasite</h1>

<p align="center">
  <b>Where every nanosecond of each operation went: your code, or the kernel, with the event that proves it.</b>
</p>

<p align="center">
  <a href="https://github.com/Saboyaa/Parasite/actions/workflows/ci.yml"><img src="https://github.com/Saboyaa/Parasite/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/platform-Linux%20x86--64-blue" alt="Linux x86-64">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-green" alt="MIT license"></a>
</p>

Takes one CPU core, watches the cores your program runs on, and tells you **where every nanosecond of each operation went**: your own code, its children, or the kernel (preempted and by whom, interrupts, softirqs, page faults, migrations, idle states, clock stops). Every accusation carries the kernel event that proves it.

Built for latency-critical Rust services (trading systems, packet processing) to be run for seconds at a time, for example on the production machine outside market hours with replayed traffic.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/freq-switch-dark.svg">
  <img src="docs/freq-switch-light.svg" alt="Stacked bar chart of slow operations by microseconds after a CPU frequency switch: 20 to 50 microseconds, mostly an IPI from the kernel and untraced kernel work; 60 to 110 microseconds, the core clock stopped. 3 runs, 522 switches.">
</picture>

*One thing it found: changing a core's frequency costs twice. The kernel interrupts the core to apply it (20–50 µs later), then the hardware stops the core's clock (60–110 µs later). Data: [`docs/freq-switch.csv`](docs/freq-switch.csv), made by [`docs/make_chart.py`](docs/make_chart.py) from scenario N.*

```
$ parasite report run.txt
piece    cpu        n   p50   p99  p99.9     max  own p50  own p99  kernel%  faults  migr  slow
op         2  4000000   224   260    480  594951      216      254   4.761%       0     0  1146

slow operations by cause:
piece    cause        count    total ns  examples
op       interrupt      733     4076778  name=timer name=call_function
op       off_cpu        107    41854525  next=thief next=kworker/2:2 next=irq/181-iwlwifi
op       softirq         94     1057650  name=softirq:TIMER name=softirq:SCHED name=softirq:RCU name=softirq:NET_RX
op       unexplained    212      466611
```
*Real output from scenario A (a planted thief stealing the core), trimmed to fit.*

## Architecture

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
Hardware counters (cycles, instructions, last-level cache misses, kernel-mode cycles, read with `rdpmc` at each mark) are opt-in: start the program with `PARASITE_HW=1`.

A thread's first mark calibrates for ~20 ms. Do it when the thread starts: call `parasite::probe::register_thread()` there, or with Tokio, `Builder::new_multi_thread().on_thread_start(parasite::probe::register_thread)`. Full example: `examples/tokio.rs` (on this laptop: 40,000 marks from two workers, 0 lost; each request ~3 µs polled, 99.9% of its span waiting, about half resumed on another worker).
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
| `off_cpu` | who held the core longest while the thread was out, when, and for exactly how long (`sched_switch` out/in). If the core went idle meanwhile: the idle state (`C1E`…`C10`), how long the core took from leaving idle to running a task (`exit_ns`), and how long the thread waited for its turn after being woken (`runnable_ns`) |
| `interrupt` / `softirq` | the handler (`timer`, the IRQ's name, `softirq:NET_RX`...) and its measured duration (entry/exit) |
| `page_fault` | when, and how many |
| `waiting` | async pieces: polls, running ns, waiting ns, typical waiting |
| `hidden_kernel` | with `PARASITE_HW=1`: the extra cycles were spent in kernel mode, yet no tracepoint fired (NMIs, `irq_work`, parts of IPIs) |
| `cache_miss` / `more_work` / `slow_clock` | with `PARASITE_HW=1` and no kernel event: LLC misses, instructions, or core cycles per TSC tick, each next to the piece's typical value. `slow_clock` far below typical means the core's clock stopped (a frequency change) |
| `unexplained` | no event at all: the time was the program's own; with counters on, the line still carries their values |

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
| M | `PARASITE_HW=1`, 50× more work in 1 in 1,000 ops | `more_work` (instructions vs typical) | 98–99% |
| N | `PARASITE_HW=1`, the core's max frequency switched every 5 ms | slow ops within 125 µs of a switch all explained; `slow_clock` ≥5× more frequent there than elsewhere | 99% explained; 10–36× |
| O | 1 in 1,000 ops sleeps 1 ms inside the piece | `off_cpu` with idle state, `exit_ns` and `runnable_ns` | 96–99% |

0 lost tickets and 0 lost kernel events in every run (5 consecutive passes of all 17 checks); peak memory 70 MB (the 64 MB buffer of L). A fake parasite that guesses fails every scenario. The ~1–2% not found are the sabotages inside the 10,000-operation warm-up, when "normal" is not known yet. Two scenarios need root once and skip themselves otherwise: I (`echo 4 | sudo tee /sys/class/net/lo/queues/rx-0/rps_cpus`, undo with `echo 0`) and N (`sudo chmod o+w /sys/devices/system/cpu/cpu2/cpufreq/scaling_max_freq`, until reboot).

**Cost to the program** (J, P-core, i7-1265U, 5 runs): a ~90 ns operation takes ~125 ns with marks: **31–39 ns per piece** of throughput, while the measurement itself adds 7–10 ns, which is subtracted. For pieces shorter than ~200 ns, mark the enclosing piece instead. With `PARASITE_HW=1` (four counters read at each mark): **~68 ns per piece**, and the reported duration runs 3–22% above the same operation timed alone (3 runs). Use counters to find causes, not for fine timing.

## Things it found on a laptop
- With music playing in Firefox, its `AudioIPC` callback thread ran on the victim's core and preempted it ~23 times per run; the parasite named it.
- `kworker`s and a Wi-Fi IRQ thread preempting for 5–36 µs.
- ~230 slow operations per run (1.0–1.4 µs) on P-cores with **no** kernel event near them; zero on E-cores. Not SMI. With the counters on, the cause showed: during those operations the core ran 0.32 cycles per TSC tick against 1.95 normally. **The core's clock stopped: frequency changes.**
- The timeline of one frequency change on the core, from scenario N: 0–50 µs after the request, an IPI (`call_function_single`, ~0.9 µs) plus untraced kernel work; at 50–125 µs, the clock stop (`slow_clock`).
- **Waking a sleeping thread is expensive.** After a 1 ms sleep on core 2 the core visited C1E, C6, C8 and C10; from leaving idle to running any task took a median 24–36 µs (p90 ~40 µs), and the thread then waited a median ~3 µs (p90 ~17 µs) for its turn. A raw `perf record` of the same run, analysed separately, gave 24 µs and 3.3 µs. For a hot path: never sleep; busy-poll, and keep that core out of deep idle states.
- ~850 slow operations per run are the 1 kHz timer tick. On a latency-critical box, isolated cores (`isolcpus`, `nohz_full`) remove them.
- Switching core 2 to the `performance` governor did **not** reliably remove the clock stops on this laptop (3 alternating runs: 57, 25, 325 vs 139, 229, 132 under `powersave`): turbo and power limits still move the frequency. Fixing it needs min = max frequency, or turbo off.

## Limits
- x86-64 Linux; needs `rdpid` for the cheapest start mark (falls back to `rdtscp`).
- Async pieces: when a piece barely waited, kernel events on its thread are used; when it waited, the thread ran other tasks meanwhile, so only `waiting` vs own time is reported.
- Hardware counters belong to the core type the thread started on (hybrid CPUs). Idle states are attributed when a thread is off the CPU; a clock stop while the thread is running shows as `slow_clock`.
- Process names with spaces or commas are written with `_` (`Socket Thread` → `Socket_Thread`).
- `irq_work` entry/exit is refused by some kernels even with `perf_event_paranoid=-1`; refused events are listed in the report.

## Prior art
SHIM (ISCA 2015), KUtrace (Dick Sites), magic-trace (Jane Street), `perf sched timehist`, `rtla osnoise`.

## License
MIT
