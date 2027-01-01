#!/usr/bin/env python3
"""Layout-selection bench (bet 2 acceptance): same-runner vec_sum
timings for RIFT (before = pre-Bet-2 commit, after = current),
hand-written C, and Rust, across i64/u8/i32 element widths, plus
the emitted list layout (which UL storage the scalar emitter
chose for the user's list slot).

Usage: python3 bench/layout_bench.py AFTER_BIN [BEFORE_BIN]
Prints one `layout_bench {json}` line (consumed by CI annotations).
Best-of-5 process wall time; outputs cross-checked equal per row.
This is a native-tier, same-runner comparison (never mixed tiers).
"""
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time

N = 5000000
PASSES = 4
RUNS = 5

ROWS = [
    # key, rift elem ty, fill expr (rift), C type, C fill, Rust type, Rust fill
    ("i64", "i64", "i % 1000", "int64_t", "i % 1000", "i64", "i % 1000"),
    ("u8", "u8", "i % 256", "uint8_t", "(uint8_t)(i % 256)", "u8", "(i % 256) as u8"),
    ("i32", "i32", "i", "int32_t", "(int32_t)i", "i32", "i as i32"),
]


def rift_src(elem_ty: str, fill: str) -> str:
    return f"""fn main() !IO:
  mut xs: [{elem_ty}] = []
  for i in 0..{N}:
    xs.push({fill})
  mut s: i64 = 0
  for rep in 0..{PASSES}:
    for x in xs:
      s = s + x
  print(s)
"""


def c_src(ctype: str, fill: str) -> str:
    return f"""#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
int main(void) {{
  const int64_t n = {N};
  {ctype} *xs = ({ctype} *)malloc((size_t)n * sizeof({ctype}));
  if (!xs) return 1;
  for (int64_t i = 0; i < n; i++) xs[i] = {fill};
  int64_t s = 0;
  for (int r = 0; r < {PASSES}; r++)
    for (int64_t i = 0; i < n; i++) s += (int64_t)xs[i];
  printf("%lld\\n", (long long)s);
  free(xs);
  return 0;
}}
"""


def rust_src(rtype: str, fill: str) -> str:
    return f"""fn main() {{
    let n: i64 = {N};
    let mut xs: Vec<{rtype}> = Vec::with_capacity(n as usize);
    for i in 0..n {{ xs.push({fill}); }}
    let mut s: i64 = 0;
    for _ in 0..{PASSES} {{ for x in &xs {{ s += *x as i64; }} }}
    println!("{{}}", s);
}}
"""


def best_wall(cmd, runs=RUNS):
    times = []
    out = None
    for _ in range(runs):
        t0 = time.perf_counter()
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=600)
        times.append(time.perf_counter() - t0)
        if p.returncode != 0:
            raise RuntimeError(f"{cmd} rc={p.returncode}: {p.stderr[:300]}")
        out = p.stdout.strip()
    return min(times) * 1000.0, statistics.median(times) * 1000.0, out


def emitted_layout(rift_bin: str, td: str, key: str, src: str) -> str:
    """Which UL storage the emitter chose for the xs slot."""
    rf = os.path.join(td, f"vec_{key}.rf")
    cf = os.path.join(td, f"vec_{key}.c")
    with open(rf, "w") as fh:
        fh.write(src)
    env = dict(os.environ)
    env["RIFT_NO_DAEMON"] = "1"
    p = subprocess.run([rift_bin, "build", rf, "--emit-c", "-o", cf],
                       capture_output=True, text=True, timeout=300, env=env)
    if p.returncode != 0:
        return f"emit-failed rc={p.returncode}"
    with open(cf) as fh:
        c = fh.read()
    for kind in ("UL_u8", "UL_i32", "UL_u32", "UL_i64", "UL_u64", "UL_f64"):
        if f"{kind} * slot_xs" in c:
            return kind
    if "slot_xs" not in c:
        return "boxed/no-xs-slot"
    return "scalar-other"


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: layout_bench.py AFTER_BIN [BEFORE_BIN]", file=sys.stderr)
        return 2
    after_bin = os.path.abspath(sys.argv[1])
    before_bin = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else None
    results = {"n": N, "passes": PASSES, "runs": RUNS, "rows": {}}
    with tempfile.TemporaryDirectory() as td:
        for key, ty, rfill, ctype, cfill, rtype, rsfill in ROWS:
            row = {}
            rsrc = rift_src(ty, rfill)
            rf = os.path.join(td, f"vec_{key}.rf")
            with open(rf, "w") as fh:
                fh.write(rsrc)
            # C
            cf = os.path.join(td, f"vec_{key}.c")
            cx = os.path.join(td, f"vec_{key}_c")
            with open(cf, "w") as fh:
                fh.write(c_src(ctype, cfill))
            subprocess.run(["gcc", "-O2", "-o", cx, cf], check=True,
                           capture_output=True, text=True)
            row["c_ms"], _, cout = best_wall([cx])
            # Rust
            rsf = os.path.join(td, f"vec_{key}_rs.rs")
            rsx = os.path.join(td, f"vec_{key}_rs")
            with open(rsf, "w") as fh:
                fh.write(rust_src(rtype, rsfill))
            subprocess.run(["rustc", "-O", "-o", rsx, rsf], check=True,
                           capture_output=True, text=True)
            row["rust_ms"], _, rsout = best_wall([rsx])
            # RIFT after (+ layout)
            ax = os.path.join(td, f"vec_{key}_after")
            env = dict(os.environ)
            env["RIFT_NO_DAEMON"] = "1"
            subprocess.run([after_bin, "build", rf, "-o", ax], check=True,
                           capture_output=True, text=True, env=env)
            row["rift_after_ms"], _, aout = best_wall([ax])
            row["layout_after"] = emitted_layout(after_bin, td, key, rsrc)
            # RIFT before (+ layout)
            if before_bin:
                bx = os.path.join(td, f"vec_{key}_before")
                subprocess.run([before_bin, "build", rf, "-o", bx], check=True,
                               capture_output=True, text=True, env=env)
                row["rift_before_ms"], _, bout = best_wall([bx])
                row["layout_before"] = emitted_layout(before_bin, td, key, rsrc)
                row["outputs_equal"] = (cout == rsout == aout == bout)
            else:
                row["outputs_equal"] = (cout == rsout == aout)
            row["output"] = cout
            row["after_vs_c"] = round(row["rift_after_ms"] / row["c_ms"], 3)
            results["rows"][key] = row
    print("layout_bench " + json.dumps(results))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
