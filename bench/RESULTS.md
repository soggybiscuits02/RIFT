# Benchmark results (measured locally)

Workload: `bench/fib.rf` — 30 × fib(22) summed (print result).
Best of 5 runs, wall-clock including process start.

| backend | time (ms) | output |
|---|---:|---|
| interpreter (`rift run`) | 11974.2 | `531330` |
| native (RIR -> C -> gcc -O2) | 369.5 | `531330` |
| WASI under Node (preview1) | 2411.9 | `531330` |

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
| edit -> NDJSON diagnosis (`patch --verify --agent`, bad edit) | 77.4 |
| `rift run examples/hello.rf` (startup+run) | 79.4 |
| `rift sandbox examples/hello.rf` (startup+run) | 80.3 |

## Agent eval (tooling differential, v2)

`bench/agent_eval.py` runs the same scripted editor strategy through
four tracks: warm `rift daemon` (map once, `patch verify_mode=test/
prove` + `include_slice`), cold whole-file baseline, live Python
(`unittest` subprocesses), and a Rust structural floor (no rustc in
sandbox — labeled, no wall-clock). 9 RIFT tasks (6 single-file, 1
Tier-2 `@verify(bv)`, 2 multi-file ~70-fn projects): daemon **3888
tokens / 28 turns / 267ms** vs baseline **8696 / 70 / 1419ms**
(2.24x fewer tokens, 2.5x fewer turns, 5.3x faster), both 9/9.
Single-file subset: 1.97x tokens, 9.2x wall. Full tables, methodology,
and caveats: `bench/AGENT_EVAL.md`; raw data in
`bench/agent_eval_results.json`.
