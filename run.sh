#!/usr/bin/env bash
# Runs `verify` under a memory cap: if something blows up, the test dies, not the machine.
set -euo pipefail
free_mb=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
[ "$free_mb" -ge 1500 ] || { echo "Only $free_mb MB available; need 1500. Not running."; exit 1; }
if [ -z "${INSIDE:-}" ]; then
  exec systemd-run --same-dir --user --scope -q -p MemoryMax=400M -p MemorySwapMax=0 -p RuntimeMaxSec=120 env INSIDE=1 "$0" "$@"
fi
cd "$(dirname "$0")"
cargo build --release --offline -q
./target/release/verify "$@"; r=$?
echo "peak memory: $(( $(cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.peak) / 1048576 )) MB"
exit $r
