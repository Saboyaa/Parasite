# Design notes and measurements

All measurements: Linux 6.8, i7-1265U (CPUs 0–3 are P-cores in SMT pairs 0/1 and 2/3; 4–11 are E-cores), HZ=1000. Dates are when the measurement was taken.

## Goal
Switch on for a few seconds, take one core, watch one other core, and say why the slow operations were slow. Not meant to stay on in production.

## Acceptance (`verify`)
Done when `verify` passes 5 times in a row, unattended. The answer key comes from the victim (or, for A, from the thief's recorded bursts), never from the parasite. C and D exist to catch a parasite that blames the kernel by habit.

## Decisions
- **Clock.** `CLOCK_MONOTONIC` on both sides. Measured cost here: 13 ns on a P-core, 19 ns on an E-core. `rdtsc` costs 5.7 / 8.8 ns but would need conversion to match kernel timestamps. Start with the simple one.
- **Slow** is more than 5× the p50. Requiring also above p99.9 missed real cases.
- **Warm-up** is 10,000 operations.
- **Evidence rule (2026-12-21).** At first, "no kernel event" meant "own code". That accused the code without proof and made C and D fail. Now an accusation needs the event that proves it; otherwise the answer is `unexplained`. C passes if ≥95% of the sabotaged operations are flagged and none is blamed on the kernel; D passes if every accusation carries evidence.

## Background noise (2026-12-21)
Scenario D, 5 runs of 4M operations, `/proc/interrupts` counted on the same core:

| Core | Slow ops | Timer ticks | p50 |
|---|---|---|---|
| 2, P-core | 826–875 | 1,007–1,014 | 228 ns |
| 9, E-core | 1,578–1,600 | 1,607–1,613 | 271 ns |

On core 9 counting cannot separate causes: it also got ~494 interrupts per run from a GPIO device (probably the touchpad). Counting is not enough; each interrupt has to be matched with each operation, which is the parasite's job.

## v0.1: `perf record`, matched afterwards
`perf record -k CLOCK_MONOTONIC -C 2` during each scenario, matched against the report after the run. A and B passed on the first run (A 100% found, 97–100% precision; B 99–100% / 100%). C and D failed, which led to the evidence rule above. With it: 5 consecutive passes, 0 lost tickets.

Investigating the ~230 unexplained slow operations per run on core 2:
- 1.0–1.4 µs each, median 134 µs from the nearest kernel event of any recorded type.
- Zero on E-cores 4 and 5 (one run each).
- Not SMI: `msr/smi` stayed 0 over 3 runs.
- Loading the SMT sibling (core 3) moved it only from 257 to 306.
- Cause unknown.

Overhead, scenario D, 5 alternating runs: p50 200 ns both ways; p99.9 232 ns (224–240) without perf, 232 ns (224–336) with.

## v0.2: live, `perf_event_open` into one mmap ring
The parasite opens the tracepoints itself, redirects them into one ring with `PERF_EVENT_IOC_SET_OUTPUT`, and drains it live. It classifies a pending slow operation once the kernel stream's newest timestamp has passed the operation's end. No clang, no perf binary, no intermediate file.

- 5 consecutive passes, 0 lost tickets, 0 lost kernel events, peak 8 MB (35–42 MB with perf).
- `--fake`: fails all four, as it must.
- Overhead, D, 5 alternating runs: p50 200 ns both ways; p99.9 800–864 ns without kernel events, 672–800 ns with. This setup starts the parasite before the victim, so its p99.9 is not comparable with v0.1's table.

## Real preemption in scenario A
With music playing in Firefox, its `AudioIPC` callback thread was scheduled on core 2 and preempted the victim ~23 times per run. The parasite reported `off_cpu next=AudioIP~allback` with the event. Scenario A's precision counts every `off_cpu` not in the thief's answer key as wrong, so A fails (67%) whenever something else runs on that core.

**Decision (2026-12-21):** the parasite's job is to separate what is the program's fault from what is not, so a real intruder correctly named is a success, not an error. In A, precision now counts only accusations naming the planted thief; accusations against other processes are allowed if they carry their event, as in D. Both the numerator and the denominator require `next=thief` (a first version only required it in the denominator and reported 102%). With music playing: 5 consecutive passes, A 98–100% found / 100% precision, C 95–96%.

## 1.0 (2026-12-22)
Spec: `SPEC-1.0.md`. What `verify` caught on the way, in order:

1. **Kernel events were on CLOCK_MONOTONIC**, but the kernel's TSC conversion targets the default perf clock: 13,000 s apart. Fixed by using the default perf clock. `clockcheck`: 200 forced context switches, converted TSC and kernel time always in order (switch-out 0.45–7 µs after the last mark).
2. **Fences doubled the mark cost** (P-core pair 18.8 ns fenced, 12.9 unfenced, CLOCK_MONOTONIC 23.3; E-core 35.2 / 20.5 / 37.2; median of 5 × 10M). Unfenced chosen.
3. **`irq_work` exit refused** by the kernel even with paranoid -1 (also for `perf record`). Now the pair is skipped and listed in the report.
4. **The parasite could not keep up** with two threads at ~5M ops/s each (2.7M tickets lost): p50 was recomputed from the histogram on every op, pruning ran on every loop, SipHash on thread ids. Fixed (p50 every 1,024 ops, prune every 1 ms, integer hasher).
5. **Mark cost read as 0**: the ring file appeared before the cost was written. Now the ring is built under a temporary name and renamed.
6. **Migration 2 → 3 → 2 invisible** (75% in some runs): cores were drained one after another, so "out on 2" was paired with "back on 2". Events are now merged by time across cores before accounting.
7. **The accuracy check compared two different things**: loop throughput per op versus one operation's latency. Split into accuracy (marked op vs the same op bracketed by bare reads, interleaved op by op so both see the same core speed) and overhead (loop with vs without marks).
8. **Marks cost the program ~57 ns per piece** although the measurement adds ~8 ns: the producer read the consumer's index (another core's cache line) on every push, and the parasite spun on the producers' lines. The producer now caches indexes, the parasite polls every 50 µs, and the start mark uses rdtsc + rdpid instead of rdtscp: ~31 ns.

**Criterion changes, with reason:**
- F was "off-CPU duration within 2 µs of the thief's burst". Measured: the parasite's value is always larger (by 1.0–3.6 µs p10–p90, tail to 8 µs), never smaller, because the thief's record cannot include its own kernel wake-up and go-to-sleep paths. F is now: the off-CPU interval covers the burst (≥95%) and the median excess is < 5 µs, with p90 and max printed.
- J was "own p50 within 15% of the same loop timed externally". That compared throughput with latency (see 7). J is now: own p50 within 5% of the same operation timed alone, interleaved; overhead is reported separately.

Result: 5 consecutive passes of all ten checks (A, F, B, C, D, E, G×2, H, J); the fake parasite fails all.

## 1.1 (2026-12-22): async, hardware counters, network
- **Async:** `traced!` wraps any future; the ticket carries running cycles and the number of polls. A slow piece that waited is `waiting`; one that barely waited is judged with the kernel's view of its thread.
- **Hardware counters** (opt-in, `PARASITE_HW=1`): cycles, instructions and LLC misses read with `rdpmc` at each mark (hybrid PMU chosen from the starting core). `hwcheck`: one read of the three costs ~27 TSC cycles on a P-core, ~40 on an E-core. Typical values per piece are learned from non-slow operations (first 1,000 then a slow moving average).
- **Network:** `flood` sends 200-packet UDP bursts to loopback every 5 ms; with RPS steering loopback to the victim's core, each burst becomes `softirq:NET_RX` there.

What `verify` caught:
1. **The test executor woke without waiting**: normal requests left a stale `unpark` token, so the 100 µs wait never happened. The parasite had measured it right. The executor now waits on a flag.
2. **Async "running" label**: the K check demanded precision for "running", but P-cores produce 1.2–1.5 µs stalls with no event by themselves (see v0.1). Async own time now follows C's rule: `unexplained`, found ≥95% and the kernel and waiting not blamed, no precision.
3. **K at exactly 95%**: the 10 sabotages inside the warm-up decided the result. K now runs 400,000 requests.
4. **Tickets lost under load** (E, G, I, up to 1.6M in some runs): a piece's name was copied into a String for every operation, stats lived in a BTreeMap, and a backlog was judged in one go while no ring was drained. Fixed: names only for slow lines, integer-hash map, at most 4,096 judgments per thread per loop. E then passed 4 stress runs with 0 lost.
5. **verify crashed** reading "-" in the new hardware columns.

**Criterion change:** K's second check (see 2).

Result: 5 consecutive passes of all fifteen checks (A, F, B, C, D, E, G×2, H, I, J, K×2, L, M), 0 lost; the fake parasite fails A, B, C, I, K, L.

## 1.2 (2026-12-22): the P-core stalls, hidden kernel work, frequency switches
- **P-core stalls explained.** Scenario D with `PARASITE_HW=1`: the 1.0–1.4 µs operations with no kernel event ran at 0.32–0.41 core cycles per TSC tick against a typical 1.95: the clock stopped. `slow_clock` catches them.
- **Fourth counter: kernel-mode cycles.** Some 2–18 µs operations retired the usual ~1,870 instructions yet burned tens of thousands of cycles in kernel mode with no tracepoint: `hidden_kernel` (NMIs, `irq_work`, untraced parts of IPIs).
- **Scenario N** (`clocker` switches cpu2's max frequency every 5 ms). Histogram of verdicts by time since the switch: 0–50 µs IPI + hidden kernel, 50–125 µs `slow_clock` (67 of 68), then background. The first check ("everything near a switch is slow_clock", 300 µs window) failed at 44% and was wrong: a switch is a chain. Now: within 125 µs (measured), every slow op is explained by the chain or by its own kernel event (background, as in D), and `slow_clock` is ≥5× more frequent there than elsewhere.
- **`performance` governor experiment:** inconclusive on this laptop (see README).
- **Cost with counters:** ~68 ns per piece vs ~34 without; reported duration 3–22% above the op alone (3 runs). Tried to cut the plain mark cost by merging the thread-locals into one: it got worse (37–42 ns, J failed); reverted. Keeping the ticket at 48 bytes (async polls share the counters' slot) brought it back to 34–37.
- **What `verify` caught:** `off_cpu` named the first task that came in (a `kworker` for a few µs) instead of the one that held the core (the thief, 400 µs): E fell to 93%. Now the longest holder is named, from each core's switch history (bounded to 1 s). Then A and D failed once: names with spaces ("Socket Thread") shifted report columns so evidence looked missing. Names are now sanitized.

Result: 5 consecutive passes of all sixteen checks, 0 lost; the fake parasite fails all; clippy clean.

## 1.3 (2026-12-22): Tokio example, idle states, wake-up cost
- **Tokio example** (`examples/tokio.rs`): 2 workers, 20,000 requests awaiting a 200 µs timer. 40,000 marks, 0 lost; each request ~3 µs polled, 99.9% of its span waiting, about half resumed on another worker. The readable report now shows `wait%` and `crossed`. Workers should register at start (`on_thread_start`), since a thread's first mark calibrates for ~20 ms.
- **Idle states:** `power:cpu_idle` per watched core, and `sched_wakeup`. An off-CPU stretch now carries the idle state the core spent longest in, `exit_ns` (core left idle → first task ran) and `runnable_ns` (thread woken → ran).
- **What checking caught:** the first version reported a single "wake" time of ~33 µs. Raw `perf` showed why: sometimes another task (a desktop app, a Firefox thread) ran first and the victim waited its turn. Split into `exit_ns` and `runnable_ns`. Cross-checked against a raw `perf record` of 203 sleeps analysed separately: idle exit to first task median 24 µs (p90 36 µs), woken to running median 3.3 µs (p90 15 µs); the parasite's own runs give 16–36 µs and ~3 µs.
- **Scenario O:** 1 in 1,000 operations sleeps 1 ms inside its piece; must be `off_cpu` with idle state, `exit_ns` and `runnable_ns`.

Result: 5 consecutive passes of all seventeen checks, 0 lost; the fake parasite fails all; 9 unit tests; clippy clean.

## 1.4 (2026-12-22): five independent reviews
Five reviewers with no prior context looked at the code from five angles: unsafe and concurrency, attribution logic, honesty of the tests, claims versus evidence, and production readiness for a trading box. The last one said "no-go for production".

**Production safety (the library runs inside the measured program):**
- **SIGBUS.** Ring files were sparse, so a full `/dev/shm` or memory limit would kill the program on a later write. They are now `posix_fallocate`d and every page is touched at creation.
- **Crashed recorder.** Rings stayed "attached" forever. The recorder now holds a 1 s lease (a TSC value in the ring header) and renews it; a producer that finds its ring full after the lease expired detaches. Scenario P: the recorder is killed with `kill -9` at 0.8 s, the victim runs ~13.5M operations in 3 s and ends detached, in every run. SIGINT/SIGTERM now detach and still write the report.
- **Failure in a hot path.** A failed ring creation was retried on every mark (a syscall, possibly another 20 ms spin). A thread's state is now sticky-off on failure. Thread-locals use `try_with`, and nothing in a mark can panic.
- **Files and security.** `/dev/shm/parasite-<pid>` is predictable: another user could pre-create it and plant a symlink. Now the directory is created 0700 and its owner and mode are checked, a stale directory from an earlier process with the same pid is cleared, and files are opened with `O_NOFOLLOW`/`O_EXCL`.
- **Leaks.** Rings now unmap on drop, and each thread's file is removed when the thread exits.
- **fork.** A child no longer writes into the parent's ring.
- **Pieces across `.await`.** A `Piece` is now `!Send`.
- **Cores ≥ 64.** Pinning used a 64-bit mask, so `--core 70` pinned to core 6. It now uses a 1024-bit `cpu_set_t`.
- **Hybrid PMUs.** A stale `rdpmc` index after moving between core types could fault. Counters are now only enabled when the thread's affinity is within one core type. Also, `Counters` closes its fds on failure and on drop, and a torn `width` read is guarded.
- **Reader.** `Ring::open` validates size and capacity. `drain` uses the validated capacity, clamps a producer that lapped it, and the ring index is a power-of-two mask.

**Attribution fixes:**
- **Prune dropped history that in-flight operations still needed.** Operations longer than ~4–8 ms lost the start of their kernel record. History is now a fixed window (`--max-piece-ms`, default 1 s), and longer pieces mark the report invalid.
- **Merge cutoff.** The cutoff is now read before draining, not after.
- **Unwatched cores.** A piece on an unwatched core is now `unwatched_core` instead of being "explained".
- **Hardware counters.** A page fault no longer beats the counters when its kernel time doesn't explain the delay. Counters are ignored when the thread left the CPU, because they stop counting off it. `hidden_kernel` subtracts the cycles of traced handlers. `more_work` versus `cache_miss` is decided by which explains more cycles (extra instructions are costed at the piece's typical CPI).
- **Recorder memory is now bounded:** pending tickets and queued events are capped, and drops are counted. Every report ends with `valid yes|no(...)`.
- **Evidence named a clipped time.** For a handler that started before the operation, `ev=` gave the operation's start instead of the event's real time. The oracle caught this. Evidence now always names the real event time.

**The verifier, made honest** (reviewer: "D and F are much weaker than their names suggest"):
- **Oracle.** `perf record` runs alongside every scenario except N and P. Each accusation naming a kernel event must match one perf saw, and off-CPU durations must match perf's switches.
  - Bounds were set from pilot runs. Two sessions stamp the same event separately, and the second lagged up to ~2.5 µs under load, so times and durations are matched within 5 µs.
  - The real parasite disagreed with perf on 0–1.1% of accusations, all of them long timer interrupts. The bound is 2%.
  - The oracle found two bugs in the verifier itself: the 1 µs tolerance was too tight, and perf's `[action=NET_RX]` field was not parsed.
- **Fake parasite.** It now lies plausibly: well-formed evidence with made-up times. The oracle contradicts 97–98% of it, and it fails every scenario. The old D check passed it.
- **A/E recall.** The denominator is now every thief burst inside the victim's measured window, not only the bursts the parasite flagged.
  - The first run gave 73%. The victim spent ~25% of its time between pieces, writing tickets, so a burst landing there is inside no piece.
  - A and E now use ~6 µs operations (time between pieces <1%), and the window starts after the 10,000-operation warm-up.
- **F** compares each thief accusation's off-CPU time with perf's, within 5 µs. It is no longer bounded only by the median.
- **B** has precision.
- **I.** Background events (timer ticks, other softirqs) also land near bursts. Slow ops near bursts must be ≥95% explained by NET_RX or by another oracle-confirmed event, and NET_RX must be ≥85% of them. The 85% was set after pilot runs showed 91–98%.
- **N runs without the oracle.** Its verdict comes from CPU counters, which perf can't check, and the oracle's extra kernel work on the watched core diluted its signal (10–36× fell to 4–7×). N's 125 µs window comes from the pilot runs in 1.2 and is now fixed; later runs are judged with it.
- **J and N are environment-sensitive.** In the last 5 full runs (32 checks each), 3 passed completely, and 2 each had one failure at a limit: J at 5.x% (limit 5%), N at 93% explained (limit 95%). Over the afternoon, core 2's typical cycles per TSC tick fell from 1.95 to 0.82 as the laptop heated up. The limits were not changed.
- **Memory.** `run.sh` measured the whole scope, cargo included. The recorder now reports its own peak RSS: 7–30 MB.

**Measurements the README cites, with their source:**
- `performance` versus `powersave` governor on core 2: 3 alternating runs of scenario D with counters on (2026-12-22). `slow_clock` counts were 57/25/325 versus 139/229/132.
- Preemptions by a Wi-Fi IRQ thread, a touchpad IRQ thread, a sound thread and `kworker`s: seen in scenario A and D reports (5–200 µs).

## Next
- A runtime kill switch, and a measured figure for what the tracepoints cost the watched cores.
- Use it on a real service and let what it finds decide.

## Abandon if
- the marks slow the victim more than the defects it looks for;
- the right culprit drops below 80% in A or B.
