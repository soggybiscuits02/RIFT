#!/usr/bin/env python3
"""RIFT benchmarks: interpreter vs native vs WASI, measured locally.

Usage:
  python bench/bench.py            # full run, writes bench/comparisons/RESULTS.md
  python bench/bench.py --quick    # CI smoke run (small fib, no file write)

Methodology (same for every backend):
  - wall-clock time of the whole process (compile excluded; binaries built once)
  - interpreters: Python (`./rift run`, the launcher) and Rust
    (`target/release/rift run`, when built) — always labelled per row,
    never mixed (process start + parse + check + lower + run)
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
VEC = os.path.join(ROOT, "bench", "vec_sum.rf")
VEC_UL = os.path.join(ROOT, "bench", "vec_ul_sum.rf")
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

`bench/comparisons/agent_eval.py` runs the same scripted editor strategy through
four tracks: warm `rift daemon` (scoped map + `patch verify_mode=test/
prove` + `include_slice`), cold whole-file baseline, live Python
(`unittest` subprocesses), and a Rust structural floor (no rustc in
sandbox — labeled, no wall-clock). 9 RIFT tasks (6 single-file, 1
Tier-2 `@verify(bv)`, 2 multi-file ~70-fn projects): daemon **2263
tokens / 37 turns / 366ms** vs baseline **8695 / 70 / 1527ms**
(3.84x fewer tokens, 1.9x fewer turns, 4.2x faster), both 9/9.
Multi-file subset: 9.0x fewer tokens (scoped map), single-file:
2.73x tokens / 9.3x wall. Full tables, methodology, and caveats:
`bench/comparisons/AGENT_EVAL.md`; raw data in `bench/comparisons/agent_eval_results.json`.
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

        rust_bin = os.path.join(ROOT, "target", "release", "rift")
        have_rust = os.path.exists(rust_bin)
        vec_native = os.path.join(td, "vec_native")
        vec_rel = os.path.join(td, "vec_rel")
        vec_wasm = os.path.join(td, "vec_wasi")
        vecul_native = os.path.join(td, "vecul_native")
        vecul_rel = os.path.join(td, "vecul_rel")
        vecul_wasm = os.path.join(td, "vecul_wasi")
        if have_rust:
            for srcf, nat, rel, wsm in ((VEC, vec_native, vec_rel, vec_wasm),
                                        (VEC_UL, vecul_native, vecul_rel, vecul_wasm)):
                subprocess.run([rust_bin, "build", srcf, "-o", nat],
                               check=True, capture_output=True, cwd=ROOT)
                subprocess.run([rust_bin, "build", "--release", srcf, "-o", rel],
                               check=True, capture_output=True, cwd=ROOT)
                if _has_zig():
                    subprocess.run([rust_bin, "build", srcf, "--wasm", "-o", wsm],
                                   check=True, capture_output=True, cwd=ROOT)

        interp_ms, out = time_runs([os.path.join(ROOT, "rift"), "run", FIB], reps)
        native_ms, out_n = time_runs([native], reps)
        rel_ms, out_r = time_runs([native_rel], reps)
        rows = [
            ("interpreter (Python `rift run`)", interp_ms, out),
        ]
        if have_rust:
            rust_interp_ms, out_rust = time_runs([rust_bin, "run", FIB], reps)
            rows.append(("interpreter (Rust `rift run`)", rust_interp_ms, out_rust))
        rows += [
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
        if not have_rust:
            md += ["Rust-backend rows omitted: no `target/release/rift` in this",
                   "checkout (build with `cargo build --release`).", ""]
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
        def vec_section(title, workload, srcf, nat, rel, wsm):
            md.append(title)
            md.append("")
            md.extend(workload)
            rows = []
            pims, o = time_runs([os.path.join(ROOT, "rift"), "run", srcf], 3)
            rows.append(("interpreter (Python `rift run`)", pims, o))
            if have_rust:
                ims, o = time_runs([rust_bin, "run", srcf], 3)
                rows.append(("interpreter (Rust `rift run`)", ims, o))
                nms, o = time_runs([nat], 5)
                rows.append(("native (RIR -> C -> gcc -O2)", nms, o))
                rms, o = time_runs([rel], 5)
                rows.append(("native release (`rift build --release`, -O3)", rms, o))
            wp = wsm + ".wasm" if _has_zig() and os.path.exists(wsm + ".wasm") else None
            if wp:
                wms, o = time_runs(
                    ["node", "--experimental-wasi-unstable-preview1", RUNNER, wp], 3)
                rows.append(("WASI under Node (preview1)", wms, o))
            md.append("| backend | time (ms) | output |")
            md.append("|---|---:|---|")
            for name, ms, o in rows:
                md.append(f"| {name} | {ms:.1f} | `{o}` |")
            md.append("")

        if not quick:
            vec_section(
                "## Data-loop benchmark (v0.5.1): `bench/vec_sum.rf`",
                ["Workload: build a 1,000,000-element `[i64]` (`i % 1000`) in `main`,",
                 "then sum it (print result). Best of 3-5 runs, wall-clock including",
                 "process start (binaries prebuilt; compile time excluded).", ""],
                VEC, vec_native, vec_rel, vec_wasm)
            vec_section(
                "## Unboxed data-loop benchmark (v0.5.1+): `bench/vec_ul_sum.rf`",
                ["Workload: same 1M-element build+sum, but inside a scalar-path",
                 "helper over `~[i64]` — the Rust cgen unboxed-list path lowers",
                 "storage to a flat `(elems, len, cap)` array (no per-element",
                 "boxing), so native code runs at hand-written-C speed. All",
                 "backends agree byte-for-byte; the interpreter is unchanged.", ""],
                VEC_UL, vecul_native, vecul_rel, vecul_wasm)

        text = "\n".join(md) + AGENT_EVAL_SECTION
        print(text)
        if not quick:
            with open(os.path.join(ROOT, "bench", "comparisons", "RESULTS.md"), "w") as fh:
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
