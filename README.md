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
parasite = { git = "https://github.com/Saboyaa/Parasite" }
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
A piece is not `Send`: it must end on the thread that started it. Across an `.await`, use `traced!`.

A thread's first mark calibrates for ~20 ms. Do it when the thread starts: call `parasite::probe::register_thread()` there, or with Tokio, `Builder::new_multi_thread().on_thread_start(parasite::probe::register_thread)`. Full example: `examples/tokio.rs` (on this laptop: 40,000 marks from two workers, 0 lost; each request ~3 µs polled, 99.9% of its span waiting, about half resumed on another worker).

Hardware counters (cycles, instructions, last-level cache misses, kernel-mode cycles, read with `rdpmc` at each mark) are opt-in: start the program with `PARASITE_HW=1`. On a hybrid CPU they are only enabled for threads pinned to one core type.
```
parasite record --pid $(pidof my-service) --cores 2,3 --core 9 --for 10 --out run.txt
parasite report run.txt
```
- `--cores` must list **every** core the service's threads can run on; work on other cores is reported as `unwatched_core`, not explained.
- `--core` pins the recorder. It burns that core: give it a housekeeping core that is not an SMT sibling of a service core.
- `--max-piece-ms` (default 1000) is how much kernel history is kept. Longer pieces mark the report invalid.
- Permissions: root, or `CAP_PERFMON` plus read access to `/sys/kernel/tracing`. On a dev box, `sudo sysctl kernel.perf_event_paranoid=-1 && sudo chmod -R go+rX /sys/kernel/tracing` also works until reboot, but it opens tracing to every local user.

The report's first line ends with `valid yes`, or `valid no(...)` naming what was lost (dropped tickets, lost kernel events, discarded lines, pieces longer than the history). When it says no, some verdicts may be wrong without any sign in their own line.

## Safety inside the service
The library runs inside the program being measured, so it is built to never hurt it:
- **No blocking, no panics, no retries in the hot path.** If a thread's ring cannot be created (`/dev/shm` full, not writable, unsafe), that thread's marks switch off for good; the program never sees an error.
- **No SIGBUS.** Ring files are allocated with `posix_fallocate` and every page is touched when the ring is created, so a full `/dev/shm` or memory limit fails there, never later in a mark.
- **A dead recorder costs nothing.** The recorder holds a 1 s lease it renews while alive. If it is killed (even `kill -9`), the program's ring fills, the producer sees the lease expired and stops writing. Scenario P checks this.
- **Files.** `/dev/shm/parasite-<pid>/` is created owner-only (0700), checked for owner and symlinks, and cleared if an earlier process with the same pid left it; ring files are opened with `O_NOFOLLOW`/`O_EXCL`. Each thread's ring is unmapped and removed when the thread exits.
- **fork.** The child does not write into the parent's ring.
- **Reader side.** The recorder validates every ring's size and capacity before reading, so a short or corrupt file is rejected instead of read out of bounds.
- Cores up to 1023 are supported for pinning.

## What the report says
Per (piece, core): count, p50 / p99 / p99.9 / max, **own** p50 and p99 (minus kernel time, children and the mark offset), kernel share, waiting share (async), page faults, migrations, thread crossings. Then every slow operation (more than 5× its p50) with its verdict:

| Cause | Evidence in the report |
|---|---|
| `child` | the slow child piece and how much of the excess it explains |
| `migrated` | from core X to core Y (from `rdtscp` or from the scheduler), time off-CPU |
| `off_cpu` | when it was switched out, who held the core longest meanwhile, and for exactly how long (`sched_switch` out/in). If the core went idle: the idle state (`C1E`…`C10`), how long the core took from leaving idle to running a task (`exit_ns`), and how long the thread waited for its turn after being woken (`runnable_ns`) |
| `interrupt` / `softirq` | when the handler started (`timer`, the IRQ's name, `softirq:NET_RX`...) and its measured duration (entry/exit) |
| `page_fault` | when, and how many |
| `waiting` | async pieces: polls, running ns, waiting ns, typical waiting |
| `hidden_kernel` | with `PARASITE_HW=1`: extra cycles spent in kernel mode beyond what the traced handlers account for, with no tracepoint (NMIs, `irq_work`, parts of IPIs) |
| `cache_miss` / `more_work` / `slow_clock` | with `PARASITE_HW=1`, no kernel event, and the thread never left the CPU: LLC misses, instructions (costed in cycles), or core cycles per TSC tick, each next to the piece's typical value. `slow_clock` far below typical means the core's clock stopped (a frequency change) |
| `unwatched_core` | the piece ran on a core not listed in `--cores` |
| `unexplained` | no event at all: the time was the program's own; with counters on, the line still carries their values |

## How it works
- **Marks:** `rdtsc` + `rdpid` to start, `rdtscp` to end (so the core of each end is known). Raw TSC goes into the ring; the parasite converts it to the kernel's perf clock with the `time_zero/time_mult/time_shift` the kernel publishes, so marks and kernel events share one clock with no calibration.
- **Rings:** one single-producer single-consumer ring per thread in shared memory. The producer keeps private copies of the indexes and only reads the consumer's cache line when the ring looks full; the parasite polls every ~50 µs instead of spinning on the rings. Full ring: drop and count, never wait.
- **Kernel:** `perf_event_open` on tracepoints per watched core (`sched_switch`, `sched_wakeup`, `page_fault_user`, `power:cpu_idle`, IRQ and softirq entry/exit, every `irq_vectors:*` pair the kernel allows), all redirected into one mmap ring per core. No eBPF, no clang, no perf binary. Events from all cores are **merged by time** before accounting, with the cutoff read before the rings are drained (a thread that hops 2 → 3 → 2 inside one operation is otherwise invisible).
- **Accounting:** each operation is judged 2 ms after it ends, once every core has delivered. Kernel time is the union of off-CPU and handler intervals inside it; handlers that ran while the thread was off-CPU belong to someone else. Evidence always names the event's real time, not its time clipped to the operation.
- **Bounded:** kernel history is kept for `--max-piece-ms`; pending tickets and queued events are capped, and anything dropped is counted and marks the report invalid. SIGINT/SIGTERM detach every ring and still write the report.

## Proving it works
`./run.sh` builds and runs `verify` under a 400 MB memory cap. It plants each defect in a synthetic victim and compares the report with an answer key the victim (or a thief process) writes, never the parasite. CI only builds, lints and runs the unit tests: the end-to-end checks need kernel tracepoints and pinned cores, which hosted runners do not allow.

**An independent oracle.** During every scenario except N and P, `perf record` (a separate implementation) records the same tracepoints. Every accusation that names a kernel event must match an event perf saw, at the same time within 5 µs (two sessions stamp the same event separately; the second can lag ~2.5 µs under load), and off-CPU durations must match perf's own switches within 5 µs. Per scenario, at most 2% may disagree. The real parasite: 0–3 per run, out of 100–2,600 checked. A **lying fake** that writes well-formed evidence with made-up times is contradicted 97–98% of the time and fails every scenario.

| | Planted | Must say | Last 5 full runs |
|---|---|---|---|
| A | a thief takes the victim's core in 0.4 ms bursts | `off_cpu next=thief`; recall counts **every** burst inside the victim's measured window | 96–100% found, 97–100% precision |
| F | same | off-CPU time = perf's within 5 µs, and covers the burst | 96–100% |
| B | page returned with `madvise` before 1 in 1,000 ops | `page_fault` | 99–100%, 100% precision |
| C | 50× more work in 1 in 1,000 ops | flagged, kernel **not** blamed | 99% |
| D | nothing | every accusation confirmed by the oracle | 0–1 contradicted per run |
| E | two threads on cores 2 and 3, thief only on 3 | only the thread on 3 | 95–100%, 99–100% precision |
| G | `outer { inner }`, page fault inside `inner` | `outer`: `child=inner`; `inner`: `page_fault` | 99% / 99% |
| H | thread moved to core 3 and back inside one op | `migrated from=2 to=3` | 98% |
| I | UDP bursts to loopback, steered to the victim's core with RPS | `softirq:NET_RX` for ≥85% of slow ops near bursts, and ≥95% explained by NET_RX or another oracle-confirmed event | 94–97% NET_RX, 98% explained |
| J | a ~100 ns operation | own p50 within 5% of the same op timed alone | 95–99% (one failure at the limit) |
| K | async requests: 1 in 1,000 waits 100 µs; 1 in 1,000 works 50× more | `waiting` / not waiting, kernel not blamed | 96–98% |
| L | `PARASITE_HW=1`, 200 random reads over 64 MB in 1 in 1,000 ops | `cache_miss` | 99% |
| M | `PARASITE_HW=1`, 50× more work in 1 in 1,000 ops | `more_work` | 99% |
| N | `PARASITE_HW=1`, the core's max frequency switched every 5 ms | slow ops within 125 µs of a switch explained; `slow_clock` ≥5× more frequent there | 93–98% explained, 6–8× (one failure) |
| O | 1 in 1,000 ops sleeps 1 ms inside the piece | `off_cpu` with idle state, `exit_ns` and `runnable_ns` | 97–99% |
| P | the recorder is killed with `kill -9` mid-run | the program carries on and detaches when the lease runs out | passed every run (~13.5M operations in 3 s) |

**Honest status:** in the last 5 full runs (32 checks each), 3 passed completely; the other 2 each had one failure right at a limit, J at 5.x% (limit 5%) and N at 93% explained (limit 95%). Both depend on the CPU's frequency behaviour, which on this laptop drifts as it heats up (core 2's typical cycles per TSC tick fell from 1.95 to 0.82 over an afternoon of tests). 0 lost tickets and 0 lost kernel events in every run; the recorder's own peak memory 7–30 MB. The ~1% not found in B, C, G, H, M are mostly the sabotages inside the 10,000-operation warm-up (0.5% of keys), plus background coincidences. Two scenarios need root once and skip themselves otherwise: I (`echo 4 | sudo tee /sys/class/net/lo/queues/rx-0/rps_cpus`, undo with `echo 0`) and N (`sudo chmod o+w /sys/devices/system/cpu/cpu2/cpufreq/scaling_max_freq`, until reboot). The criteria changed over time (F, J, K, N, I and the oracle's bounds); each change and its reason is in `DESIGN.md`.

**Cost to the program** (J, P-core, i7-1265U): a ~90 ns operation takes ~125 ns with marks: **35–40 ns per piece** of throughput, while the measurement itself adds 7–10 ns, which is subtracted. For pieces shorter than ~200 ns, mark the enclosing piece instead. With `PARASITE_HW=1` (four counters read at each mark): **~68 ns per piece**, and the reported duration runs 3–22% above the same operation timed alone (3 runs). Use counters to find causes, not for fine timing.

## Things it found on a laptop
- With music playing in Firefox, its `AudioIPC` callback thread ran on the victim's core and preempted it ~23 times per run; the parasite named it.
- `kworker`s, a Wi-Fi IRQ thread, a touchpad IRQ thread and a sound thread preempting the victim (seen in scenario A and D reports).
- ~230 slow operations per run (1.0–1.4 µs) on P-cores with **no** kernel event near them; zero on E-cores. Not SMI. With the counters on, the cause showed: during those operations the core ran 0.32–0.41 cycles per TSC tick against 1.95 normally. **The core's clock stopped: frequency changes.**
- The timeline of one frequency change, from scenario N (chart above): 20–50 µs after the request, an IPI (`call_function_single`) plus untraced kernel work; at 60–110 µs, the clock stop (`slow_clock`).
- **Waking a sleeping thread is expensive.** After a 1 ms sleep on core 2 the core visited C1E, C6, C8 and C10; from leaving idle to running any task took a median 12–36 µs depending on the run, and the thread then waited a median 3–8 µs for its turn. A raw `perf record` of one run, analysed separately, gave 24 µs and 3.3 µs. For a hot path: never sleep; busy-poll, and keep that core out of deep idle states.
- Most slow operations in an idle loop are the 1 kHz timer tick (733 of 1,146 in the sample report). On a latency-critical box, isolated cores (`isolcpus`, `nohz_full`) remove them.
- Switching core 2 to the `performance` governor did **not** reliably remove the clock stops on this laptop (3 alternating runs: 57, 25, 325 vs 139, 229, 132 under `powersave`): turbo and power limits still move the frequency. Fixing it needs min = max frequency, or turbo off.

## Limits
- x86-64 Linux; needs `rdpid` for the cheapest start mark (falls back to `rdtscp`).
- Async pieces: when a piece barely waited, kernel events on its thread are used; when it waited, the thread ran other tasks meanwhile, so only `waiting` vs own time is reported. Async pieces are not counted as children of the piece around them.
- When an operation moves between cores, handlers on both its start and end cores are counted, and a core visited only in between is missed.
- No runtime kill switch yet (only the compile-time feature), and no figure yet for what the tracepoints cost the watched cores.
- Process names with spaces or commas are written with `_` (`Socket Thread` → `Socket_Thread`).
- `irq_work` entry/exit is refused by some kernels even with `perf_event_paranoid=-1`; refused events are listed in the report.

## Prior art
SHIM (ISCA 2015), KUtrace (Dick Sites), magic-trace (Jane Street), `perf sched timehist`, `rtla osnoise`.

## License
MIT
