#!/usr/bin/env python3
"""RIFT benchmarks: interpreter vs native vs WASI, measured locally.

Usage:
  python bench/bench.py            # full run, writes bench/RESULTS.md
  python bench/bench.py --quick    # CI smoke run (small fib, no file write)

Methodology (same for every backend):
  - wall-clock time of the whole process (compile excluded; binaries built once)
  - interpreter: `./rift run bench/fib.rf` (process start + parse + check + lower + run)
  - native:      gcc-built binary from `rift build`
  - release:     `rift build --release` (-O3, no fuel/depth metering)
  - wasi:        Node WASI preview1 host (includes Node process start)
  - best of N runs; results are machine-dependent — rerun to reproduce.
"""

from __future__ import annotations

import os
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FIB = os.path.join(ROOT, "bench", "fib.rf")
OVERFLOW = os.path.join(ROOT, "bench", "overflow.rf")
RUNNER = os.path.join(ROOT, "bench", "run_wasi.js")


def time_runs(cmd, reps):
    best = None
    out = ""
    for _ in range(reps):
        t0 = time.perf_counter()
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=600)
        dt = time.perf_counter() - t0
        out = p.stdout
        if best is None or dt < best:
            best = dt
    return best * 1000.0, out.strip()


AGENT_EVAL_SECTION = '''
## Agent eval (tooling differential, v3)

`bench/agent_eval.py` runs the same scripted editor strategy through
four tracks: warm `rift daemon` (scoped map + `patch verify_mode=test/
prove` + `include_slice`), cold whole-file baseline, live Python
(`unittest` subprocesses), and a Rust structural floor (no rustc in
sandbox — labeled, no wall-clock). 9 RIFT tasks (6 single-file, 1
Tier-2 `@verify(bv)`, 2 multi-file ~70-fn projects): daemon **2263
tokens / 37 turns / 366ms** vs baseline **8695 / 70 / 1527ms**
(3.84x fewer tokens, 1.9x fewer turns, 4.2x faster), both 9/9.
Multi-file subset: 9.0x fewer tokens (scoped map), single-file:
2.73x tokens / 9.3x wall. Full tables, methodology, and caveats:
`bench/AGENT_EVAL.md`; raw data in `bench/agent_eval_results.json`.
'''


def main():
    quick = "--quick" in sys.argv
    reps = 3 if quick else 5
    print("building native + wasi binaries ...", file=sys.stderr)
    with tempfile.TemporaryDirectory() as td:
        native = os.path.join(td, "fib_native")
        native_rel = os.path.join(td, "fib_native_rel")
        wasm = os.path.join(td, "fib_wasi")
        subprocess.run([os.path.join(ROOT, "rift"), "build", FIB, "-o", native],
                       check=True, capture_output=True, cwd=ROOT)
        subprocess.run([os.path.join(ROOT, "rift"), "build", "--release", FIB, "-o", native_rel],
                       check=True, capture_output=True, cwd=ROOT)
        if _has_zig():
            subprocess.run([os.path.join(ROOT, "rift"), "build", FIB, "--wasm", "-o", wasm],
                           check=True, capture_output=True, cwd=ROOT)
            wasm_path = wasm + ".wasm"
        else:
            wasm_path = None
            print("zig not found — skipping WASI (pip install ziglang)", file=sys.stderr)

        interp_ms, out = time_runs([os.path.join(ROOT, "rift"), "run", FIB], reps)
        native_ms, out_n = time_runs([native], reps)
        rel_ms, out_r = time_runs([native_rel], reps)
        rows = [
            ("interpreter (`rift run`)", interp_ms, out),
            ("native (RIR -> C -> gcc -O2)", native_ms, out_n),
            ("native release (`rift build --release`, -O3, no metering)", rel_ms, out_r),
        ]
        if wasm_path:
            wasi_ms, out_w = time_runs(
                ["node", "--experimental-wasi-unstable-preview1", RUNNER, wasm_path], reps)
            rows.append(("WASI under Node (preview1)", wasi_ms, out_w))

        # overflow trap latency parity (same program must trap identically)
        p = subprocess.run([os.path.join(ROOT, "rift"), "run", OVERFLOW],
                           capture_output=True, text=True, cwd=ROOT)
        trap = (p.stderr or p.stdout).strip().splitlines()[-1] if (p.stderr or p.stdout) else ""

        md = ["# Benchmark results (measured locally)", "",
              "Workload: `bench/fib.rf` — 30 × fib(22) summed (print result).",
              "Best of {} runs, wall-clock including process start.".format(reps), "",
              "| backend | time (ms) | output |", "|---|---:|---|"]
        for name, ms, o in rows:
            md.append(f"| {name} | {ms:.1f} | `{o}` |")
        md += ["",
               f"Overflow program traps identically on the interpreter: `{trap}`",
               "(cross-backend tests assert the native/WASI trap lines match byte-for-byte).", ""]

        # ---- differential agent metrics ---------------------------------
        rift = os.path.join(ROOT, "rift")
        derive_src = open(os.path.join(ROOT, "examples", "derive.rf")).read()
        slice_out = subprocess.run([rift, "slice", "main", "examples/derive.rf"],
                                   capture_output=True, text=True, cwd=ROOT).stdout
        map_out = subprocess.run([rift, "map", "examples/derive.rf"],
                                 capture_output=True, text=True, cwd=ROOT).stdout
        md += ["## Agent differential metrics", "",
               "Task: edit `main` in `examples/derive.rf`. Chars are the exact",
               "token-cost proxy (approx tokens = chars / 4).", "",
               "| context source | chars | ~tokens |", "|---|---:|---:|",
               f"| raw file | {len(derive_src)} | {len(derive_src)//4} |",
               f"| `rift slice main` | {len(slice_out)} | {len(slice_out)//4} |",
               f"| `rift map` (whole file) | {len(map_out)} | {len(map_out)//4} |", ""]

        # edit -> diagnosis latency: bad patch under --verify must fail fast
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "main.rf")
            with open(target, "w") as fh:
                fh.write(open(os.path.join(ROOT, "examples", "hello.rf")).read())
            bad = 'fn fib(n: u64) -> u64:\n  ret fs.read("/x")\n'
            best = None
            for _ in range(reps):
                t0 = time.perf_counter()
                subprocess.run([rift, "patch", "fib", target, "--from", "-",
                                "--verify", "--agent"],
                               input=bad, capture_output=True, text=True, cwd=td)
                dt = (time.perf_counter() - t0) * 1000.0
                best = dt if best is None else min(best, dt)
            patch_ms = best
        hello = os.path.join(ROOT, "examples", "hello.rf")
        run_ms, _o = time_runs([rift, "run", hello], 3)
        sandbox_ms, _o = time_runs([rift, "sandbox", hello], 3)
        md += ["| metric | best wall time (ms) |", "|---|---:|",
               f"| edit -> NDJSON diagnosis (`patch --verify --agent`, bad edit) | {patch_ms:.1f} |",
               f"| `rift run examples/hello.rf` (startup+run) | {run_ms:.1f} |",
               f"| `rift sandbox examples/hello.rf` (startup+run) | {sandbox_ms:.1f} |", ""]
        text = "\n".join(md) + AGENT_EVAL_SECTION
        print(text)
        if not quick:
            with open(os.path.join(ROOT, "bench", "RESULTS.md"), "w") as fh:
                fh.write(text)


def _has_zig():
    import shutil
    if shutil.which("zig"):
        return True
    try:
        import ziglang  # noqa: F401
        return True
    except Exception:
        return False


if __name__ == "__main__":
    main()
