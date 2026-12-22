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

## Next
- Several named pieces; a histogram per (piece, core type).
- Several victim cores at once.
- eBPF only if filtering inside the kernel becomes necessary.

## Abandon if
- the marks slow the victim more than the defects it looks for;
- the right culprit drops below 80% in A or B.
