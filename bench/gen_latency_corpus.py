#!/usr/bin/env python3
"""Generate the synthetic corpora for bench/comparisons/LATENCY.md check-latency rows.

Writes deterministic N-function files in RIFT and Blood syntax at
~10k and ~50k LOC (RIFT) / ~3k and ~10k LOC (Blood):

    python3 bench/gen_latency_corpus.py OUTDIR

Then time an in-process check, e.g. RIFT:
    python3 -c "import sys,time; sys.path.insert(0,'src'); \
        from rift.cli import _load_or_report; \
        t=time.perf_counter(); _load_or_report('big10k.rf', False); \
        print((time.perf_counter()-t)*1000)"
Blood: time `blood.check({"src/main.blood": src})` (see
bench/blood/blood_vs_rift.mjs for the blood-wasm API).
"""
import os
import sys


def rift_source(n_fns: int) -> str:
    parts = []
    for i in range(n_fns):
        parts.append(f"fn f{i}(x: i64) -> i64:\n  ret x + {i}")
    parts.append("fn main() !IO:\n  print(f0(1))")
    return "\n\n".join(parts) + "\n"


def blood_source(n_fns: int) -> str:
    parts = []
    for i in range(n_fns):
        parts.append(f"fn f{i}(x: i64) -> i64 {{\n  x + {i}\n}}")
    return "namespace app\n\n" + "\n\n".join(parts) + "\n"


def main() -> None:
    outdir = sys.argv[1] if len(sys.argv) > 1 else "."
    os.makedirs(outdir, exist_ok=True)
    specs = [
        ("big10k.rf", rift_source(3334)),    # ~10k LOC RIFT
        ("big50k.rf", rift_source(16667)),   # ~50k LOC RIFT
        ("big3k.blood", blood_source(750)),  # ~3k LOC Blood
        ("big10k.blood", blood_source(2500)),  # ~10k LOC Blood
        ("big50k.blood", blood_source(12500)),  # ~50k LOC Blood (parity with big50k.rf)
    ]
    for name, src in specs:
        path = os.path.join(outdir, name)
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(src)
        print(f"{path}: {src.count(chr(10))} lines, {len(src)} bytes")


if __name__ == "__main__":
    main()
