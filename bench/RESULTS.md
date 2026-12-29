# Benchmark results (measured locally)

Workload: `bench/fib.rf` — 30 × fib(22) summed (print result).
Best of 5 runs, wall-clock including process start.

| backend | time (ms) | output |
|---|---:|---|
| interpreter (`rift run`) | 12021.7 | `531330` |
| native (RIR -> C -> gcc -O2) | 360.3 | `531330` |
| WASI under Node (preview1) | 2430.8 | `531330` |

Overflow program traps identically on the interpreter: `ERROR E152 integer overflow (at overflow::main)`
(cross-backend tests assert the native/WASI trap lines match byte-for-byte).
