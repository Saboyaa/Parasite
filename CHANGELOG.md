# Changelog

Every version passed `verify` 5 times in a row before it was tagged. What the tests caught on the way, with numbers, is in [DESIGN.md](DESIGN.md).

## 1.4.0 (2026-12-22)
After five independent reviews:
- Production safety: preallocated and pre-touched rings (no SIGBUS); a lease so a killed recorder costs the program nothing (scenario P); sticky-off on failure, no panics in marks; owner-only directory with symlink checks; rings removed when threads exit; fork-safe; `Piece` is `!Send`; cores up to 1023; hardware counters only on one core type; validated ring reads.
- Attribution: fixed history window (`--max-piece-ms`) instead of pruning data in-flight operations needed; merge cutoff read before draining; `unwatched_core`; counters ignored when the thread left the CPU; `hidden_kernel` net of traced handlers; `more_work` vs `cache_miss` by cycles; evidence names the real event time.
- Recorder: bounded memory, `valid yes|no(...)` in every report, clean exit on SIGINT/SIGTERM, own peak RSS reported.
- Verifier: `perf record` as an independent oracle; a plausibly lying fake; recall against every burst in the victim's window; F against perf's durations; precision in B; I judged with oracle-confirmed background.

## 1.3.0 (2026-12-22)
- Idle states: an off-CPU stretch reports the idle state (`C1E`…`C10`), the core's wake-up cost (`exit_ns`) and the thread's wait for its turn (`runnable_ns`). Scenario O.
- Tokio example (`examples/tokio.rs`); the report shows `wait%` and `crossed`.
- Fixed: off-CPU time was blamed on the first task that came in, not on the one that held the core.
- Fixed: process names with spaces broke report lines.

## 1.2.0 (2026-12-22)
- Fourth hardware counter (kernel-mode cycles): `hidden_kernel` verdict.
- `slow_clock` explains the ~1.2 µs P-core stalls: the core's clock stops on frequency changes. Scenario N.
- Tickets back to 48 bytes; clippy clean.

## 1.1.0 (2026-12-22)
- Async pieces: `traced!` splits a future's span into running and waiting. Scenario K.
- Opt-in hardware counters (`PARASITE_HW=1`): `cache_miss`, `more_work`, `slow_clock`. Scenarios L, M.
- Network: `softirq:NET_RX` attribution, planted with RPS on loopback. Scenario I.
- Fixed: tickets lost under load (an allocation per operation).

## 1.0.0 (2026-12-22)
- Library (`piece!`), per-thread rings, `parasite record` / `parasite report`.
- TSC marks converted with the kernel's own perf-clock parameters.
- Several cores merged by time; nesting; migration; full accounting of every operation.
- Scenarios E, F, G, H, J.

## 0.2.0 (2026-12-21)
- Kernel events read live with `perf_event_open`, no perf binary, no eBPF.

## 0.1.0 (2026-12-21)
- Proof of concept: one core, kernel events from `perf record`, matched after the run. Scenarios A–D.
