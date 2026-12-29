# Benchmark results (measured locally)

Workload: `bench/fib.rf` — 30 × fib(22) summed (print result).
Best of 5 runs, wall-clock including process start.

| backend | time (ms) | output |
|---|---:|---|
| interpreter (`rift run`) | 10184.4 | `531330` |
| native (RIR -> C -> gcc -O2) | 5.7 | `531330` |
| native release (`rift build --release`, -O3, no metering) | 1.0 | `531330` |
| WASI under Node (preview1) | 37.2 | `531330` |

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
| edit -> NDJSON diagnosis (`patch --verify --agent`, bad edit) | 70.9 |
| `rift run examples/hello.rf` (startup+run) | 62.1 |
| `rift sandbox examples/hello.rf` (startup+run) | 73.3 |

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
