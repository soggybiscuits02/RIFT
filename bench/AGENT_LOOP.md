# The agent loop, receipted: edit → check → test → verify

_Updated 2026-12-31. **Canonical dataset: CI run
[53004906863](https://github.com/soggybiscuits02/RIFT/actions/runs/53004906863)**
(`.github/workflows/ci.yml` @ `11c986d`, all jobs green), host **AMD EPYC
7763 64-Core** — both sides measured by the same workflow on the same
runner. Raw annotations: [`agentloop_receipts.json`](agentloop_receipts.json)
(`same_runner_ci`). Harnesses: [`daemon_bench.py`](daemon_bench.py) (RIFT
binary), [`blood/ci_compare.mjs`](blood/ci_compare.mjs) (Blood wasm).
Blood = v0.0.28 `@sigmasd/blood-wasm` (interpreted; native binary
unreachable from the sandbox — native lane **n/a**). Every RIFT cycle is
sanity-verified (broken variant must check-clean + test-fail; fixed must
check-clean + test-pass). Earlier sandbox-host numbers are superseded for
head-to-head use and kept in the receipts._

## The headline: price of one agent iteration (same runner, same run)

Protocol per RIFT cycle: write broken variant (one-char edit) → check →
run tests (must fail) → write fixed variant → check → run tests (must
pass) — 2 checks + 2 test runs, fresh CLI process per phase, warm daemon
behind `check`. Blood's harness alternates the same broken/fixed pair
through its checker only (it has no in-harness test-run lane).

| Lane | check | test run | full cycle | 100 cycles |
|---|---|---|---|---|
| **RIFT binary + auto-daemon** (this run, median of 15) | **1.90 ms** | 3.43–3.58 ms | **10.86 ms** | **~1.1 s** |
| Blood wasm, check-only (this run, median of 9) | ~113 ms (in-cycle) / 387 ms (repeated identical) | n/a — no test lane in harness | 225.53 ms (2 checks) | ~23 s (checks only) |

Read honestly:

- **RIFT's full edit→check→test→verify cycle (10.86 ms) is ~21× faster
  than Blood's check-only cycle (225.53 ms)** — doing strictly more work
  (two test executions Blood's lane doesn't perform). Per check inside
  the cycle it's ~59× (112.8 ms vs 1.90 ms); on repeated identical small
  checks ~200× (386.58 ms vs 1.90 ms).
- Derived 100-cycle totals: ~1.1 s vs ~23 s of checking alone.
- Prior same-runner run (53004192368, Xeon Platinum 8573C): check
  1.40 ms, cycle 8.62 ms vs Blood 187.92 ms — same ordering, recorded in
  the receipts for variance honesty.

## RAM: what the loop costs to keep warm

| | RIFT | Blood (Node + wasm) |
|---|---|---|
| Loaded / idle | n/a this run — CI lane does not sample daemon RSS | 524 MiB RSS after load (this run) |
| After check lanes | n/a this run (same reason) | 571 MiB |
| After bench workloads | peak not sampled this run | 941 MiB |
| Historical (sandbox, Python engine — labelled, not same-runner) | 22.6 MB CLI check child (small file); 24.1 MB warm peak; 171 MB @ ~50k-line check | 661 MiB after ~50k-line check |

Blood's floor is the wasm linear-memory reservation, paid before the
first line is checked. RIFT's same-runner daemon RSS is a genuine gap in
the CI lane (noted, not hidden): the historical Python-engine peaks
above are the only RIFT RAM numbers on record until the harness samples
`/proc` RSS — they are labelled historical and excluded from ratios.

## Size: toolchain vs output (never crossed)

| | RIFT | Blood |
|---|---|---|
| Toolchain | **6,647,280 B** static binary (this run); alt: 1,582,238 B Python source + 280 B launcher | 39,815,926 B wasm npm package; 149,681,457 B native release tarball |
| Load to first check | ~0 (exec) | 789 ms (this run) |
| Output binary (hello/mandel, native) | 21,624 B / 26,216 B (sandbox-measured, host-independent artefact sizes) | n/a — native binary unmeasured (download egress-blocked) |

## Reproduction

CI (canonical): the `rust` job emits `DAEMONJSON` (RIFT binary+daemon)
and `BLOODCMP` (Blood wasm) annotations from one runner in one run.

Local:

```sh
cargo build --release   # then:
python3 bench/daemon_bench.py ./target/release/rift 15
cd bench/blood && npm install && node ci_compare.mjs
```

Historical sandbox harnesses (Python-engine lanes, kept for provenance):
`bench/agentloop_bench.py`, `bench/blood/agentloop.mjs`.

## Caveats (the fine print that keeps the headline true)

- Blood numbers are the wasm build (Node host). Native Blood check/eval
  latency and RAM are **n/a** (binary unreachable); wasm-vs-native deltas
  would narrow, not close, the gaps above.
- Blood's lane has no test-execution step — its cycle is checks only,
  RIFT's includes two test runs. The ~21× headline therefore understates
  the per-operation gap (~59× per check, ~200× steady-state).
- RIFT daemon RSS is **not sampled same-runner** (see RAM table) — the
  only RIFT RAM figures are historical Python-engine peaks.
- RIFT check medians are daemon round-trips on a ~30-line program;
  Blood medians are whole-file checks of `fib.blood`-sized sources.
  Both are labelled in [`LATENCY.md`](LATENCY.md) §1, which also carries
  the cold-check and workload lanes.
- Phase 2a decoded VM landed in the Rust interpreter; loop numbers here
  are the shipped binary's daemon surface. Interp speed rows:
  [`LATENCY.md`](LATENCY.md).
