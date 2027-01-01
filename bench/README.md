# `bench/`

Benchmark workloads, harness, and measured receipts for RIFT.

## Fairness contract

Every published number follows the same rules (mirrored in the
`rift-benchmarks` comparison repo):

- **Same runner, same run.** Head-to-head rows come from one CI run on one
  host; run ID + host CPU are recorded in the receipt. Rows from different
  runs are never presented as one comparison.
- **Parity before timing.** Stdout is checksum-verified before any timing is
  accepted; a mismatched run is discarded, not published.
- **Tiers labelled, never mixed.** Interpreter / native / WASI, daemon-warm /
  cold-process, sandbox / CI — each row says which lane it is. Wasm-tier
  figures stay in receipts and are not headlined against daemon numbers.
- **Spawn floor disclosed.** Sub-20 ms native "run" figures include process
  spawn on both sides; near-floor differences are parity class.
- **Medians + repeats**, with raw runs kept in CI annotations.

## Registry

| Suite | Sources | How it runs | CI |
| :--- | :--- | :--- | :--- |
| fib (30 × fib(22)) | `fib.rf` | `python3 bench.py` / native lane | yes |
| vec_sum 1M pushes + sum | `vec_sum.rf`, `vec_ul_sum.rf` | `bench.py`; native lane | yes |
| Map 20k + 20k (Σ 199990000) | `map20k.rf` | `bench.py`; native lane | yes |
| Map 100k (Σ 9999900000) | `map_bench.rf`, `map_int.rf` | `bench.py` | yes |
| String loop (Σ 1088890) | `str_loop.rf` | `bench.py` | yes |
| Agent cycle + daemon RSS | `daemon_bench.py` | `python3 daemon_bench.py` | yes |
| Cold check 10k/50k lines | `gen_latency_corpus.py` | CI `rust` job (`COLDCHECK`) | yes |
| Blood comparison (native + wasm) | `blood/` | `blood/native_bench.sh`, `blood/ci_compare.mjs` | yes |
| WASI smoke | `run_wasi.js` | CI `test` job | yes |

## Comparisons

Head-to-head documents and historical receipts live in
[`comparisons/`](comparisons/README.md) (LATENCY, AGENT_LOOP, BLOOD audit,
strategy, evals). These are mirrored to the sibling `rift-benchmarks`
repository, which is the canonical home for cross-language receipts;
`bench/` itself stays the regression harness CI runs on every change.
