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
RANGE_ONLY_SRC = f"""fn main() !IO:
  mut s: i64 = 0
  for i in 0..{N}:
    s = s + i
  print(s)
"""
RUNS = 5

ROWS = [
    # key, rift elem ty, fill expr (rift), C type, C fill, Rust type, Rust fill
    ("i64", "i64", "i % 1000", "int64_t", "i % 1000", "i64", "i % 1000"),
    ("u8", "u8", "i % 256", "uint8_t", "(uint8_t)(i % 256)", "u8", "(i % 256) as u8"),
    ("i32", "i32", "i", "int32_t", "(int32_t)i", "i32", "i as i32"),
]


def rift_src(elem_ty: str, fill: str, passes: int = PASSES) -> str:
    return f"""fn main() !IO:
  mut xs: [{elem_ty}] = []
  for i in 0..{N}:
    xs.push({fill})
  mut s: i64 = 0
  for rep in 0..{passes}:
    for x in xs:
      s = s + x
  print(s)
"""


def c_src(ctype: str, fill: str, passes: int = PASSES) -> str:
    return f"""#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
int main(void) {{
  const int64_t n = {N};
  {ctype} *xs = ({ctype} *)malloc((size_t)n * sizeof({ctype}));
  if (!xs) return 1;
  for (int64_t i = 0; i < n; i++) xs[i] = {fill};
  int64_t s = 0;
  for (int r = 0; r < {passes}; r++)
    for (int64_t i = 0; i < n; i++) s += (int64_t)xs[i];
  printf("%lld\\n", (long long)s);
  free(xs);
  return 0;
}}
"""


def rust_src(rtype: str, fill: str, passes: int = PASSES) -> str:
    return f"""fn main() {{
    let n: i64 = {N};
    let mut xs: Vec<{rtype}> = Vec::with_capacity(n as usize);
    for i in 0..n {{ xs.push({fill}); }}
    let mut s: i64 = 0;
    for _ in 0..{passes} {{ for x in &xs {{ s += *x as i64; }} }}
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
            # RIFT after, --release (metering elided; the optimized
            # configuration, comparable to the -O2/-O rows above).
            axr = os.path.join(td, f"vec_{key}_after_rel")
            subprocess.run([after_bin, "build", rf, "--release", "-o", axr],
                           check=True, capture_output=True, text=True, env=env)
            row["rift_after_release_ms"], _, arout = best_wall([axr])
            row["after_release_vs_c"] = round(
                row["rift_after_release_ms"] / row["c_ms"], 3)
            row["release_output_equal"] = (arout == cout)
            results["rows"][key] = row
            if True:  # slope for every width
                # Phase split: PASSES=40 slope isolates the sum loop;
                # intercept ~= startup + build/push loop.
                row["slope"] = {}
                for label, src40, cc, base in (
                    ("c", c_src(ctype, cfill, 40), "gcc", row["c_ms"]),
                    ("rust", rust_src(rtype, rsfill, 40), "rustc", row["rust_ms"]),
                ):
                    ext = "c" if cc == "gcc" else "rs"
                    f40 = os.path.join(td, f"vec_{key}_{label}40.{ext}")
                    x40 = os.path.join(td, f"vec_{key}_{label}40")
                    with open(f40, "w") as fh:
                        fh.write(src40)
                    if cc == "gcc":
                        subprocess.run(["gcc", "-O2", "-o", x40, f40],
                                       check=True, capture_output=True, text=True)
                    else:
                        subprocess.run(["rustc", "-O", "-o", x40, f40],
                                       check=True, capture_output=True, text=True)
                    try:
                        t40, _, _ = best_wall([x40])
                        row["slope"][label] = round((t40 - base) / 36.0, 3)
                    except Exception as e:
                        row["slope"][label] = f"err:{e}"
                rf40 = os.path.join(td, f"vec_{key}_after40.rf")
                ax40 = os.path.join(td, f"vec_{key}_after40")
                with open(rf40, "w") as fh:
                    fh.write(rift_src(ty, rfill, 40))
                subprocess.run([after_bin, "build", rf40, "-o", ax40],
                               check=True, capture_output=True, text=True,
                               env=dict(os.environ, RIFT_NO_DAEMON="1"))
                try:
                    t40, _, _ = best_wall([ax40])
                    row["slope"]["rift_after"] = round(
                        (t40 - row["rift_after_ms"]) / 36.0, 3)
                except Exception as e:
                    row["slope"]["rift_after"] = f"err:{e}"
                axr40 = os.path.join(td, f"vec_{key}_afterrel40")
                subprocess.run([after_bin, "build", rf40, "--release",
                                "-o", axr40],
                               check=True, capture_output=True, text=True,
                               env=dict(os.environ, RIFT_NO_DAEMON="1"))
                try:
                    t40, _, _ = best_wall([axr40])
                    row["slope"]["rift_after_release"] = round(
                        (t40 - row["rift_after_release_ms"]) / 36.0, 3)
                except Exception as e:
                    row["slope"]["rift_after_release"] = f"err:{e}"
        # Diagnostics (i64 row): emitted-C excerpts, gcc
        # vec-missed lines for the release build, and push-only /
        # range-only walls to decompose the intercept.
        diag_row = results["rows"].get("i64")
        if diag_row is not None:
            try:
                envd = dict(os.environ, RIFT_NO_DAEMON="1")
                rfp = os.path.join(td, "diag_i64.rf")
                with open(rfp, "w") as fh:
                    fh.write(rift_src("i64", "i % 1000"))
                cpath = os.path.join(td, "vec_i64_rel.c")
                subprocess.run([after_bin, "build", rfp, "--release",
                                "--emit-c", "-o", cpath], check=True,
                               capture_output=True, text=True, env=envd)
                ctext = open(cpath).read()
                base = os.path.basename(cpath)
                g = subprocess.run(
                    ["gcc", "-O3", "-fopt-info-vec-missed", "-c", cpath,
                     "-o", os.path.join(td, "diag.o")],
                    capture_output=True, text=True)
                missed = [ln.split(base, 1)[-1]
                          for ln in (g.stderr or "").splitlines()
                          if base in ln]
                diag_row["vec_missed"] = " | ".join(
                    m.strip()[:110] for m in missed[:14])

                def excerpt(needle, last=False):
                    i = ctext.rfind(needle) if last else ctext.find(needle)
                    if i < 0:
                        return ""
                    return ctext[max(0, i - 350):i + 350].replace("\n", " ")

                diag_row["emit_push"] = excerpt("ul_push_i64(")
                diag_row["ul_range_calls"] = ctext.count("ul_range_i64(")
                _od = subprocess.run(["objdump", "-d", os.path.join(td, "vec_i64_after_rel")],
                                     capture_output=True, text=True)
                _txt = _od.stdout or ""
                diag_row["ul_push_calls"] = _txt.count("call") and _txt.count("ul_push")
                diag_row["idiv_in_bin"] = _txt.count("idiv")
                diag_row["emit_sum"] = excerpt("elems[(uint64_t)", last=True)
                push_raw = """fn main() !IO:
  mut xs: [i64] = []
  for i in 0..""" + str(N) + """:
    xs.push(i)
  print(xs.len())
"""
                for label, srcx, rel in (
                    ("pushonly", rift_src("i64", "i % 1000", 0), False),
                    ("pushonly_rel", rift_src("i64", "i % 1000", 0), True),
                    ("pushraw_rel", push_raw, True),
                    ("rangeonly_rel", RANGE_ONLY_SRC, True),
                ):
                    pf = os.path.join(td, f"{label}.rf")
                    with open(pf, "w") as fh:
                        fh.write(srcx)
                    px = os.path.join(td, label)
                    cmd = [after_bin, "build", pf]
                    if rel:
                        cmd.append("--release")
                    cmd += ["-o", px]
                    subprocess.run(cmd, check=True, capture_output=True,
                                   text=True, env=envd)
                    diag_row[label + "_ms"] = round(best_wall([px])[0], 3)
            except Exception as e:
                diag_row["diag_err"] = f"{type(e).__name__}: {e}"[:200]
        # Startup row: hello-world process wall (best of 9).
        startups = {}
        h_rf = os.path.join(td, "hello.rf")
        with open(h_rf, "w") as fh:
            fh.write("fn main() !IO:\n  print(0)\n")
        hx = os.path.join(td, "hello_rift")
        subprocess.run([after_bin, "build", h_rf, "-o", hx], check=True,
                       capture_output=True, text=True,
                       env=dict(os.environ, RIFT_NO_DAEMON="1"))
        startups["rift_ms"] = round(best_wall([hx], runs=9)[0], 3)
        h_c = os.path.join(td, "hello.c")
        with open(h_c, "w") as fh:
            fh.write('#include <stdio.h>\nint main(void){printf("0\\n");return 0;}\n')
        cxh = os.path.join(td, "hello_c")
        subprocess.run(["gcc", "-O2", "-o", cxh, h_c], check=True,
                       capture_output=True, text=True)
        startups["c_ms"] = round(best_wall([cxh], runs=9)[0], 3)
        h_rs = os.path.join(td, "hello.rs")
        with open(h_rs, "w") as fh:
            fh.write('fn main(){println!("0");}\n')
        rsxh = os.path.join(td, "hello_rs")
        subprocess.run(["rustc", "-O", "-o", rsxh, h_rs], check=True,
                       capture_output=True, text=True)
        startups["rust_ms"] = round(best_wall([rsxh], runs=9)[0], 3)
        results["startup"] = startups
        # Bet 1 incremental lane: emit-C wall for a 6000-fn chain
        # program — cold vs warm vs one leaf-body edit. Only
        # lowering is cached (check + cgen always rerun), so the
        # wall delta understates the lowering-only win; the entry
        # counts are the exact structural proof.
        try:
            nfns = 6000
            parts = []
            for i in range(nfns):
                nxt = f"f{i + 1}(v) + 1" if i + 1 < nfns else "v + 1"
                parts.append(f"fn f{i}(v: u64) -> u64:\n  ret {nxt}\n")
            parts.append("fn main() !IO:\n  print(f0(0))\n")
            isrc = "".join(parts)
            env1 = dict(os.environ, RIFT_NO_DAEMON="1", RIFT_TIMING="1")

            def run_lane(binpath, sub):
                idir = os.path.join(td, sub)
                os.makedirs(idir, exist_ok=True)
                ifp = os.path.join(idir, "prog.rf")
                with open(ifp, "w") as fh:
                    fh.write(isrc)

                def emit_ms(tag):
                    outp = os.path.join(idir, tag + ".c")
                    t0 = time.perf_counter()
                    r = subprocess.run([binpath, "build", ifp, "--emit-c",
                                        "-o", outp], check=True, cwd=idir,
                                       capture_output=True, text=True,
                                       env=env1)
                    wall = round((time.perf_counter() - t0) * 1000.0, 1)
                    phases = {}
                    for line in r.stderr.splitlines():
                        if line.startswith("RIFTTIMING"):
                            for kv in line.split()[1:]:
                                if "=" in kv:
                                    k, v = kv.split("=", 1)
                                    try:
                                        phases[k] = float(v)
                                    except ValueError:
                                        pass
                    return wall, phases

                def counts():
                    cd = os.path.join(idir, ".rift", "cache")
                    out = {"shards": 0, "entries": 0, "markers": 0}
                    if os.path.isdir(cd):
                        for n in os.listdir(cd):
                            if n.startswith("shard_"):
                                out["shards"] += 1
                                try:
                                    with open(os.path.join(cd, n)) as fh:
                                        out["entries"] += len(json.load(fh))
                                except Exception:
                                    pass
                            elif n.startswith("item_"):
                                out["markers"] += 1
                    return out

                lane = {"fns": nfns + 1}
                lane["cold_ms"], ph = emit_ms("cold")
                lane.update({f"cold_{k}": v for k, v in ph.items()})
                lane.update({f"cold_{k}": v for k, v in counts().items()})
                # Warm vs one-edit measurement. Only the FIRST
                # emit on the edited source is a true miss (later
                # ones hit the new entry and are warm-equivalent),
                # so: warm, edit(miss), then alternate sources for
                # warm-equivalent hits. Fixed-order runs confounded
                # edit with runner drift on shared CI machines.
                leaf = f"fn f{nfns - 1}(v: u64) -> u64:\n  ret v + 1\n"
                edited = isrc.replace(leaf, leaf.replace("v + 1", "v + 2"))
                warms = [emit_ms("warm")]
                with open(ifp, "w") as fh:
                    fh.write(edited)
                lane["edit_ms"], ph = emit_ms("edit")
                lane.update({f"edit_{k}": v for k, v in ph.items()})
                for src in (edited, isrc, edited):
                    with open(ifp, "w") as fh:
                        fh.write(src)
                    warms.append(emit_ms("warm"))
                best_wall, best_ph = min(warms)
                lane["warm_ms"] = best_wall
                lane.update({f"warm_{k}": v for k, v in best_ph.items()})
                lane.update({f"edit_{k}": v for k, v in counts().items()})
                return lane

            # NOTE: no before-binary lane here — the pre-Bet-2
            # binary takes ~200s on this chain shape (scalar
            # pathology since fixed), which poisons CI time and
            # makes the A/B meaningless for Bet 1 specifically.
            results["incr"] = run_lane(after_bin, "incr")
        except Exception as e:
            results["incr"] = {"error": f"{type(e).__name__}: {e}"[:200]}
        # Separate short line: the rows JSON above exceeds the
        # annotation length limit and its tail (startup/incr)
        # gets truncated by GitHub.
        print("layout_bench_incr " + json.dumps(results.get("incr", {})))
    print("layout_bench " + json.dumps(results))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
