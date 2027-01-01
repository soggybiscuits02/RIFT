#!/usr/bin/env python3
"""Direct Rust-binary daemon cycle measurement (agent-loop lane).

Drives the shipped binary as an agent harness would: every phase is a
fresh `rift` CLI process, but `check` auto-daemonizes (first call
spawns the detached daemon; later calls are socket round-trips), so
this measures the real binary+daemon path — unlike
agentloop_bench.py's in-process warm lane.

Protocol per cycle (sanity-verified): write BROKEN variant
(one-char edit, check-clean/test-failing) -> check -> test (must
fail) -> write FIXED -> check -> test (must pass).

Usage: python3 bench/daemon_bench.py <path-to-rift-binary> [cycles]
Prints one compact JSON line (CI harvests it into annotations).
"""
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time

FIXED = '''fn fib(n: u64) -> u64:
  if n < 2:
    ret n
  ret fib(n - 1) + fib(n - 2)

fn clamp(x: i64, lo: i64, hi: i64) -> i64:
  if x < lo:
    ret lo
  if x > hi:
    ret hi
  ret x

test "fib(10) == 55":
  assert fib(10) == 55

test "clamp mid":
  assert clamp(5, 0, 10) == 5

test "clamp hi":
  assert clamp(99, 0, 10) == 10

fn main() !IO:
  print(fib(10))
'''
BROKEN = FIXED.replace("if n < 2:", "if n <= 2:")


def daemon_rss_mib(binary_base):
    """Current VmRSS (MiB) of `rift daemon` processes, or None.

    The auto-daemon is a detached subprocess of the same binary with
    an exact `daemon` argv token (crates/rift-cli ensure_daemon).
    Linux-only (None elsewhere / when no daemon is found)."""
    best = None
    try:
        pids = os.listdir("/proc")
    except OSError:
        return None
    for pid in pids:
        if not pid.isdigit():
            continue
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as fh:
                toks = [t.decode(errors="replace") for t in fh.read().split(b"\0") if t]
        except OSError:
            continue
        if "daemon" not in toks:
            continue
        if not toks or not (toks[0].endswith("/" + binary_base) or toks[0] == binary_base):
            continue
        try:
            with open(f"/proc/{pid}/status") as fh:
                for line in fh:
                    if line.startswith("VmRSS:"):
                        mib = int(line.split()[1]) / 1024
                        best = mib if best is None else max(best, mib)
                        break
        except OSError:
            continue
    return best


def main():
    binary = os.path.abspath(sys.argv[1])
    cycles = int(sys.argv[2]) if len(sys.argv) > 2 else 15
    env = dict(os.environ)
    env.pop("RIFT_NO_DAEMON", None)
    phases = {k: [] for k in ("check_broken", "test_broken", "check_fixed", "test_fixed")}
    sane = True
    binary_base = os.path.basename(binary)
    rss_peak = None
    rss_last = None
    with tempfile.TemporaryDirectory() as d:
        target = os.path.join(d, "app.rf")

        def write(src):
            with open(target, "w") as fh:
                fh.write(src)

        def run_timed(*args):
            t = time.perf_counter()
            r = subprocess.run([binary, *args], cwd=d, capture_output=True,
                               text=True, env=env, timeout=180)
            return (time.perf_counter() - t) * 1000, r

        def phase(name, src, args, expect_rc):
            nonlocal sane
            write(src)
            ms, r = run_timed(*args)
            phases[name].append(ms)
            sane &= (r.returncode == 0) if expect_rc == 0 else (r.returncode != 0)

        def sample_rss():
            nonlocal rss_peak, rss_last
            v = daemon_rss_mib(binary_base)
            if v is not None:
                rss_last = v
                rss_peak = v if rss_peak is None else max(rss_peak, v)

        write(FIXED)
        run_timed("check", "--agent", target)  # spawn daemon
        run_timed("check", "--agent", target)  # warm socket path
        sample_rss()
        for _ in range(cycles):
            phase("check_broken", BROKEN, ("check", "--agent", target), 0)
            phase("test_broken", BROKEN, ("test", target), 1)
            phase("check_fixed", FIXED, ("check", "--agent", target), 0)
            phase("test_fixed", FIXED, ("test", target), 0)
            sample_rss()
    cyc = [sum(phases[k][i] for k in phases) for i in range(cycles)]
    out = {
        "cycles": cycles,
        "median_check_ms": round(statistics.median(
            phases["check_broken"] + phases["check_fixed"]), 2),
        "median_test_ms": round(statistics.median(
            phases["test_broken"] + phases["test_fixed"]), 2),
        "median_cycle_ms": round(statistics.median(cyc), 2),
        "phases_median_ms": {k: round(statistics.median(v), 2) for k, v in phases.items()},
        "sanity_ok": sane,
        "daemon_rss_mib_peak": round(rss_peak, 1) if rss_peak is not None else None,
        "daemon_rss_mib_final": round(rss_last, 1) if rss_last is not None else None,
    }
    print(json.dumps(out))
    return 0 if sane else 1


if __name__ == "__main__":
    sys.exit(main())
