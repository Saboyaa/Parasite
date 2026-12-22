# Rules for coding agents
Read `DESIGN.md` first. One step at a time, in order.

- **Done means proof.** Only claim something works with the `verify` command and its output. If it could not run, say "inconclusive".
- **Never edit the answer key or the thresholds** in `verify` to make a test pass. If a threshold looks wrong, stop and explain.
- **Every number states** how many runs, the range, and what limits it. Build in release, pin cores, alternate runs. Check the compiler did not remove the work.
- **The same mistake twice** becomes a type, a test or a lint, in that order of preference, not another line here.
- `unsafe` only with a comment saying why it is sound.
- Never block the victim. Lost tickets are counted and reported.
- **Memory is capped.** Run tests only through `run.sh` (400 MB). An uncapped test once froze the development machine. Never buffer events without a bound.
- Ask before using `sudo`.
