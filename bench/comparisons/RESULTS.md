# Benchmark results (measured locally)

Workload: `bench/fib.rf` — 30 × fib(22) summed (print result).
Best of 5 runs, wall-clock including process start.

| backend | time (ms) | output |
|---|---:|---|
| interpreter (`rift run`) | 10862.2 | `531330` |
| native (RIR -> C -> gcc -O2) | 6.2 | `531330` |
| native release (`rift build --release`, -O3, no metering) | 1.1 | `531330` |
| WASI under Node (preview1) | 43.8 | `531330` |

Overflow program traps identically on the interpreter: `ERROR E152 integer overflow (at overflow::main)`
(cross-backend tests assert the native/WASI trap lines match byte-for-byte).

## Agent differential metrics

Task: edit `main` in `examples/derive.rf`. Chars are the exact
token-cost proxy (approx tokens = chars / 4).

| context source | chars | ~tokens |
|---|---:|---:|
| raw file | 601 | 150 |
| `rift slice main` | 459 | 114 |
| `rift map` (whole file) | 81 | 20 |

| metric | best wall time (ms) |
|---|---:|
| edit -> NDJSON diagnosis (`patch --verify --agent`, bad edit) | 65.2 |
| `rift run examples/hello.rf` (startup+run) | 66.7 |
| `rift sandbox examples/hello.rf` (startup+run) | 83.5 |

## Data-loop benchmark (v0.5.1): `bench/vec_sum.rf`

Workload: build a 1,000,000-element `[i64]` (`i % 1000`) in `main`,
then sum it (print result). Best of 3-5 runs, wall-clock including
process start (binaries prebuilt; compile time excluded).

| backend | time (ms) | output |
|---|---:|---|
| interpreter (Rust `rift run`) | 11861.2 | `499500000` |
| native (RIR -> C -> gcc -O2) | 531.0 | `499500000` |
| native release (`rift build --release`, -O3) | 582.8 | `499500000` |
| WASI under Node (preview1) | 1725.4 | `499500000` |

## Unboxed data-loop benchmark (v0.5.1+): `bench/vec_ul_sum.rf`

Workload: same 1M-element build+sum, but inside a scalar-path
helper over `~[i64]` — the Rust cgen unboxed-list path lowers
storage to a flat `(elems, len, cap)` array (no per-element
boxing), so native code runs at hand-written-C speed. All
backends agree byte-for-byte; the interpreter is unchanged.

| backend | time (ms) | output |
|---|---:|---|
| interpreter (Rust `rift run`) | 11378.5 | `499500000` |
| native (RIR -> C -> gcc -O2) | 4.4 | `499500000` |
| native release (`rift build --release`, -O3) | 3.9 | `499500000` |
| WASI under Node (preview1) | 54.8 | `499500000` |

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
