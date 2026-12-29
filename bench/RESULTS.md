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
