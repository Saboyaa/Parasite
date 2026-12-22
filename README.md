# parasite

Takes one CPU core for a few seconds, watches another core, and tells you **why each slow operation was slow**.

Percentiles tell you *that* p99.9 is bad. They do not tell you whether the slow operations were preempted by another process, stalled on a page fault, hit by an interrupt, or just slow in your own code. `parasite` answers that per operation, live, and every accusation carries the kernel event that proves it.

```
 victim (core N)                                   parasite (its own core)
 marks start/end ──► shared SPSC ring (/dev/shm) ─┐
                                                   ├─► join by timestamp ─► per-piece histogram ─► cause
 kernel tracepoints on core N ──► perf mmap ring ─┘
```

## How it works
1. **Marks.** The program under test writes `(piece, start, end)` tickets into a single-producer single-consumer ring in shared memory. The ring never blocks the victim: when it is full it drops and counts.
2. **Kernel events, live.** The parasite opens tracepoints on the victim's core with `perf_event_open` (`sched_switch`, `page_fault_user`, IRQ, softirq and every `irq_vectors:*_entry`), redirects them all into one mmap ring, and drains it from its own core. No eBPF, no clang, no `perf` binary.
3. **Normal.** A fixed-size log histogram per piece (64×16 buckets, ~6% resolution). The first 10,000 operations only teach what normal looks like.
4. **Slow** means more than 5× the piece's p50.
5. **Cause.** Each slow operation is matched against the kernel events inside its interval, in this priority: `off_cpu` (the victim was switched out, and the report names who came in) > `page_fault` > `interrupt` > `unexplained`. Without an event there is no accusation: the answer is `unexplained`, never "your code".

Both sides use `CLOCK_MONOTONIC`, the clock the kernel stamps trace events with, so no clock conversion is needed.

## Proving it works
`verify` plants a known defect, runs the parasite, and compares its report with an answer key written by the victim (never by the parasite):

| Scenario | Planted defect | Must say |
|---|---|---|
| A. preempted | a thief process takes the victim's core in 0.4 ms bursts | `off_cpu`, `next=thief` |
| B. page fault | 1 in 1,000 operations touches memory just returned with `madvise(DONTNEED)` | `page_fault` |
| C. own code | 1 in 1,000 operations does 50× more work | flagged, and the kernel not blamed |
| D. innocent | nothing | every accusation carries its event |

A and B pass at ≥95% found and ≥95% precision. Every scenario requires zero lost tickets and zero lost kernel events. A fake parasite that guesses causes at random must fail all four, and it does.

```
./run.sh             # live kernel events; needs the permissions below
./run.sh --fake      # sanity check: must FAIL everywhere
./run.sh --no-kernel # timing only: A and B must fail
```
`run.sh` builds and runs `verify` inside a `systemd-run` scope capped at 400 MB.

**Permissions.** Reading tracepoints needs root, or for one boot:
```
sudo sysctl kernel.perf_event_paranoid=-1
sudo chmod -R go+rX /sys/kernel/tracing
```

## Results
Linux 6.8 on an i7-1265U laptop (2 P-cores with SMT, 8 E-cores). Victim on P-core 2, parasite on E-core 9, 2,000,000 operations per scenario.

- **5 consecutive passes** of all four scenarios with live kernel events, while music played in a browser on the same machine: A 98–100% found with 100% precision, B 100% / 100%, C 95–96% (close to the threshold). 0 lost tickets, 0 lost kernel events, peak memory 8 MB. The fake parasite failed all four.
- Overhead on the victim, scenario D, 5 alternating runs: p50 200 ns with and without the parasite reading kernel events; p99.9 800–864 ns without, 672–800 ns with. No measurable cost at this resolution. The cost of the marks themselves has not been measured.

### What it found on the laptop
- A Wi-Fi IRQ thread and `kworker`s preempting the victim for 5–36 µs.
- With music playing in Firefox, its `AudioIPC` callback thread ran on the victim's core and preempted it ~23 times per run. The parasite named it. Telling the program's fault apart from everyone else's is the point, so `verify` scores A's precision on the planted thief only and accepts other intruders when they come with their event.
- ~230 slow operations per run (1.0–1.4 µs) on P-cores with **no** kernel event anywhere near them (median 134 µs from the nearest event). Zero on E-cores 4 and 5. Not SMI (the `msr/smi` counter stayed at 0). Loading the SMT sibling barely changed it. Cause unknown.

## Limits
- x86-64 Linux only. One victim core, one named piece of work.
- The victim must be instrumented.
- Other interrupt sources are attributed but not tested with a planted answer key.

## Prior art
- SHIM (Yang et al., ISCA 2015): a profiler on a sibling hardware thread sampling at very high rates.
- KUtrace (Dick Sites): every kernel/user transition, needs a kernel patch.
- magic-trace (Jane Street): Intel PT, function-level traces around a trigger.
- `perf sched timehist`, `rtla osnoise`: scheduling and OS-noise views, not per-operation blame.

## How it was built
Written with Claude Code as the coding agent. I set the idea, the acceptance tests, and the rules the agent had to follow (`AGENTS.md`): done means `verify` passed; never edit the answer key or thresholds to pass; every number states its run count and range. The design notes and every measurement, including dead ends, are in `DESIGN.md`.

## License
MIT
