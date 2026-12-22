# parasite 1.0: specification

**Target use:** Rust trading systems (pinned busy-poll threads plus Tokio) on their production machine, outside market hours, replaying recorded traffic. Root is available there. Every nanosecond of a hot path must be accounted for.

**Rule:** the public repo only ever contains synthetic victims. No code, names or numbers from any employer's system.

## What 1.0 must do
1. **Instrument any Rust program** with a library: `let _p = parasite::piece!("decode");` (guard, nests). With the `enabled` cargo feature (on by default) off, it compiles to nothing. With it on but no parasite attached, cost is two TSC reads and a relaxed load.
2. **Cheap, exact marks.** Timestamps are raw TSC (`rdtsc`), converted to the kernel's perf clock with the `time_zero / time_mult / time_shift` the kernel publishes in the perf mmap page. Mark cost is **measured and reported** in every run, and subtracted.
3. **Per thread.** Each instrumented thread has its own SPSC ring (single producer stays true). Tickets carry the thread id; kernel events are matched by thread id, not process id.
4. **Several cores.** One kernel ring per watched core, merged by time on the parasite's core.
5. **Every operation is accounted, not only the slow ones.** Per piece: p50, p99, p99.9, max, and how much of the time was kernel time (off-CPU, interrupt, softirq, page fault) versus the program's own time, from entry/exit pairs. Slow operations additionally get the full list of events.
6. **Causes**, each with its event and its measured duration:
   - `off_cpu` (who came in, how long, from `sched_switch` out/in)
   - `migrated` (from core X to Y, `sched_migrate_task`)
   - `interrupt` (IRQ name, so a NIC queue shows as itself; entry/exit)
   - `softirq` (NET_RX, TIMER, RCU... entry/exit)
   - `page_fault` (when, and how many)
   - `unexplained` (no event; reported with its duration and core)
7. **Command line:** `parasite record --pid <pid> --core 9 --for 10` writes a report; `parasite report` prints it. The instrumented program creates its rings in `/dev/shm/parasite-<pid>/`; the parasite attaches and detaches at will.
8. **Tokio:** a piece that crosses an `.await` is reported with the threads it started and ended on, and its time is split into running and waiting.

## Done when (`verify`, 5 consecutive passes)
Existing A, B, C, D, plus:

| | Planted defect | Must say |
|---|---|---|
| E. two threads | victim threads on cores 2 and 3, thief only on 3 | `off_cpu` only for the thread on 3 |
| F. duration | thief bursts of known length | off-CPU duration within 2 µs of the thief's own record, for ≥95% |
| G. nesting | `outer` contains `inner`; sabotage only `inner` | blame lands on `inner`, `outer` shows it as child time |
| H. migration | victim thread moved between cores mid-operation | `migrated`, with both cores |
| I. softirq | planted network-style load on the victim's core (loopback UDP flood bound to it) | `softirq` with NET_RX |
| J. cost | none | mark cost reported; p50 of a 100 ns operation with marks within 15% of the same loop timed externally |

Plus: 0 lost tickets, 0 lost kernel events, fake parasite fails everything.

## Order
1. TSC clock and its conversion, checked against `CLOCK_MONOTONIC` and against kernel event times (J).
2. Per-thread rings and the registry in `/dev/shm` (E).
3. Several cores, entry/exit pairs and durations (F, H, I).
4. Nested pieces and the full accounting (G).
5. Library API, feature flag, CLI.
6. Tokio.

## Status (2026-12-22)
Done and verified: 1–8, and scenario I (needs RPS on loopback, root once). Added beyond the spec: hardware counters (L, M), frequency switches (N), idle states and wake-up cost (O). F, J, K and N criteria were changed or set from measurements; see DESIGN.md "1.0" to "1.3".

## Not in 1.0
Hardware counters for the unexplained stalls (frequency, C-states, cache): 1.1. Non-Linux, non-x86.
