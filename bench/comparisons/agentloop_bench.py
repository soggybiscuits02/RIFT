#!/usr/bin/env python3
"""Agent-loop benchmark: edit -> check -> test -> verify cycle latency.

Protocol per cycle (deterministic, self-verifying):
  1. write BROKEN variant (one-char edit: `n < 2` -> `n <= 2`; check-clean,
     test-failing)
  2. check  (expect ok)      3. run tests (expect FAIL)
  4. write FIXED variant     5. check (expect ok)   6. run tests (expect PASS)
Phases are timed separately; the cycle time is their sum.

Lanes:
  warm  - in-process API (load+check, lower+Machine test run). This is the
          daemon-amortized lane: the Rust daemon holds this state warm
          across edits, so startup is paid once, not per cycle.
  cli   - subprocess `./rift check --agent` / `./rift test` per phase
          (includes Python interpreter startup every invocation — the
          punitive lane; the Rust binary removes most of it).

Also records peak RSS (ru_maxrss) for both lanes. Results are appended
to bench/agentloop_receipts.json (RIFT lanes; Blood lane is
bench/blood/agentloop.mjs, merged by hand).

Usage: python3 bench/comparisons/agentloop_bench.py [cycles]
"""
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "..", "src"))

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

CYCLES = int(sys.argv[1]) if len(sys.argv) > 1 else 25


def med(xs):
    return statistics.median(xs)


def run_warm_lane(path):
    from rift.cli import _load_or_report, lower_cached
    from rift.interp import Machine
    try:
        from rift.ctx import Ctx
    except Exception:  # pragma: no cover
        from rift.interp import Ctx

    def check():
        loaded = _load_or_report(path, False)
        return loaded is not None and not loaded[4]

    def run_tests():
        loaded = _load_or_report(path, False)
        if loaded is None or loaded[4]:
            return False
        prog, checker, files, root, diags, _fm = loaded
        fns, _h, _k, _b = lower_cached(prog, checker, root, files)
        ctx = Ctx(fuel=10_000_000, seed=0, deterministic=True,
                  fs_root=os.getcwd(), net_allowed=False)
        m = Machine(prog, fns, ctx, enforce_contracts=True)
        ok = True
        for mod, f in sorted(prog.modules.items()):
            for it in f.items:
                if type(it).__name__ == "FnDef" and it.kind == "test":
                    try:
                        m.call(f"{mod}::{it.name}", [])
                    except Exception:
                        ok = False
        return ok

    phases = {k: [] for k in ("check_broken", "test_broken", "check_fixed", "test_fixed")}
    sane = True
    for _ in range(CYCLES):
        with open(path, "w") as fh:
            fh.write(BROKEN)
        t = time.perf_counter(); okc = check(); phases["check_broken"].append((time.perf_counter() - t) * 1000)
        t = time.perf_counter(); okt = run_tests(); phases["test_broken"].append((time.perf_counter() - t) * 1000)
        sane &= okc and not okt
        with open(path, "w") as fh:
            fh.write(FIXED)
        t = time.perf_counter(); okc = check(); phases["check_fixed"].append((time.perf_counter() - t) * 1000)
        t = time.perf_counter(); okt = run_tests(); phases["test_fixed"].append((time.perf_counter() - t) * 1000)
        sane &= okc and okt
    return phases, sane


def run_cli_lane(path):
    phases = {k: [] for k in ("check_broken", "test_broken", "check_fixed", "test_fixed")}
    sane = True
    root = os.path.dirname(os.path.abspath(__file__))
    rift = os.path.join(root, "..", "..", "rift")

    def cli(*args):
        t = time.perf_counter()
        r = subprocess.run([rift, *args], capture_output=True, text=True)
        return (time.perf_counter() - t) * 1000, r

    for _ in range(CYCLES):
        with open(path, "w") as fh:
            fh.write(BROKEN)
        ms, r = cli("check", "--agent", path); phases["check_broken"].append(ms); sane &= r.returncode == 0
        ms, r = cli("test", path); phases["test_broken"].append(ms); sane &= r.returncode != 0
        with open(path, "w") as fh:
            fh.write(FIXED)
        ms, r = cli("check", "--agent", path); phases["check_fixed"].append(ms); sane &= r.returncode == 0
        ms, r = cli("test", path); phases["test_fixed"].append(ms); sane &= r.returncode == 0
    return phases, sane


def main():
    import resource
    out = {"cycles": CYCLES, "host": {}}
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "app.rf")
        # warm lane first (children rusage still clean afterwards)
        rss0 = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss * 1024
        phases, sane = run_warm_lane(path)
        rss_warm = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss * 1024
        child0 = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * 1024
        phases_cli, sane_cli = run_cli_lane(path)
        child_peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * 1024
    def summ(phases):
        s = {k: {"median_ms": round(med(v), 2), "runs_ms": [round(x, 1) for x in v]}
             for k, v in phases.items()}
        cyc = [sum(phases[k][i] for k in phases) for i in range(CYCLES)]
        s["cycle"] = {"median_ms": round(med(cyc), 2), "total_ms": round(sum(cyc), 1),
                      "runs_ms": [round(x, 1) for x in cyc]}
        return s
    out["rift_warm_inprocess"] = {**summ(phases), "sanity_ok": sane}
    out["rift_cli_subprocess"] = {**summ(phases_cli), "sanity_ok": sane_cli}
    out["rss_bytes"] = {
        "python_self_before_warm": rss0,
        "python_self_peak_after_warm": rss_warm,
        "cli_child_peak": child_peak,
        "cli_child_baseline": child0,
    }
    print(json.dumps(out, indent=2))
    with open(os.path.join(os.path.dirname(__file__), "..", "agentloop_receipts.json"), "w") as fh:
        json.dump(out, fh, indent=2)


if __name__ == "__main__":
    main()
