# Latency & lane receipts: RIFT vs Blood

_Updated 2026-12-31. **Canonical dataset: CI run
[53004906863](https://github.com/soggybiscuits02/RIFT/actions/runs/53004906863)**
(`.github/workflows/ci.yml` @ `11c986d`, all 3 jobs green), host **AMD EPYC
7763 64-Core**. Every RIFT and Blood number in §1 was measured by the same
workflow, on the same runner, in the same run — no cross-host pairings.
RIFT = `rift 0.5.1` binary (6,647,280 B). Blood = v0.0.28 via
`@sigmasd/blood-wasm` (the real compiler compiled to WASM, programs
interpreted; the native `blood` binary was not measurable — sandbox egress
blocks the release download — so native lanes are **n/a** below, with the
reason stated). Raw annotations: [`latency_receipts.json`](latency_receipts.json)
(`same_runner_ci`). Full Blood audit: [`BLOOD_WEAKPOINTS.md`](BLOOD_WEAKPOINTS.md).
Earlier sandbox-host numbers (Intel Xeon @ 2.60 GHz) are superseded for
head-to-head use and preserved in the receipts under their original keys._

## 1. Same-runner table — one run, one host, output-verified

| Lane | Workload | RIFT (binary 0.5.1) | Blood (wasm 0.0.28) | Verdict |
|---|---|---|---|---|
| Warm check | small file, repeated (median) | **1.90 ms** (daemon, ~30-line program) | 386.58 ms (warm `fib.blood`, median of 9) | **RIFT ~200×** |
| Edit→verify cycle | broken↔fixed edit, check (+test) | **10.86 ms** full cycle incl. 2 test runs (median of 15) | 225.53 ms, checks only — no test lane run (median of 9) | **RIFT ~21× doing more work** (~59× per check) |
| Whole-file check ~10k lines | generated corpus | **85 ms** cold, fresh process `--no-daemon` (10,004 lines, median of 3) | 962.64 ms warm in-process (10,002 lines, median of 3) | **RIFT ~11×** |
| Whole-file check ~50k lines | generated corpus | **472 ms** cold, fresh process `--no-daemon` (50,003 lines, median of 3) | 4010.8 ms warm in-process (50,002 lines, median of 3) | **RIFT ~8.5×** |
| fib | 30 × fib(22), identical work both sides | 2816 ms (wall incl. startup, single run) | **2475.54 ms** (warm median of 5) | **Blood ~1.14× warm** — see one-shot note |
| vec_sum | 1M pushes + sum | **1790 ms** (wall incl. startup, single run) | 2286.7 ms (warm median of 3) | **RIFT ~1.28× warm** |
| Map | 20k insert + 20k lookup, i64 keys, Σ=199990000 both sides | **41 ms** (wall incl. startup, single run) | 2219.39 ms (warm, single run) | **RIFT ~54× warm** |
| Tool load | to first checked/evaluated line | ~0 (static binary exec) | 789 ms wasm load, 524 MiB RSS | — |

Method asymmetries, stated once and applying to every row: RIFT workload
rows are single-run **wall times including process startup**; Blood rows
are **warm medians excluding** the 789 ms load — the asymmetry favours
Blood. One-shot totals (load + run vs wall): fib 2816 vs 3265 ms (RIFT
~1.16×), vec_sum 1790 vs 3076 ms (RIFT ~1.7×), Map 41 vs 3008 ms (RIFT
~73×). RIFT single-run variance is real (fib across recent CI runs:
1483–2816 ms); the prior same-runner run
[53004192368](https://github.com/soggybiscuits02/RIFT/actions/runs/53004192368)
(Xeon Platinum 8573C) showed the **same ordering** on every row — check
1.40 vs 328.91 ms, fib 2057 vs 1759.71 ms (Blood ahead warm), vec 1304
vs 1689.01 ms, Map 31 vs 1769.37 ms — so the fib warm gap is a real
~1.1–1.2×, not noise. It is the known interpreter call-path cost
(Phase 2b decodes `call`); we publish it as-is.

Reading the check lanes honestly:

- **Blood's warm check carries a ~390 ms floor** at small-file size
  (386.58 ms for the fib-sized source) before per-line cost (~73 µs/line
  beyond 10k). The agent edit→verify loop lives at small edits, so the
  floor is the number you feel ~100× a day: ~200× on the warm lane.
- RIFT's Rust checker is cold-linear too (85 ms @10k ≈ 8.5 µs/line;
  472 ms @50k ≈ 9.4 µs/line, fresh process, no daemon) — about 4× faster
  per line than the frozen Python checker (~37 µs/line, sandbox). The
  compounding lane is the warm daemon (1.90 ms), not cold batch.
- Blood's whole-file numbers above are its **warm best case** (load
  excluded); a cold one-shot Blood check at 50k lines starts at
  789 ms + 4010.8 ms ≈ 4.8 s vs RIFT's 472 ms cold wall.

## 2. Workflow primitives (uncontested lanes)

These have no equivalent surface in Blood, Rust, or C++ tooling
(audited in `BLOOD_WEAKPOINTS.md`). Not speed multiples — absence.

| Primitive | RIFT | Blood/Rust/C++ |
|---|---|---|
| `slice` / `patch` (targeted edits) | yes | no |
| `tx` transactions (auditable change sets) | yes | no |
| `blame` (change history) | yes | no |
| `mutate` (boundary mutation testing) | yes (+ zero-tests warning) | no |
| fuel-bounded deterministic runs | yes | partial (SimClock) |
| daemon check ~2 ms warm | yes | no |

## 3. Sizes — toolchain footprint vs output binary (never crossed)

| | RIFT | Blood |
|---|---|---|
| Toolchain | **6,647,280 B** static binary (this run); alt: 1,582,238 B Python source tree + 280 B launcher | 39,815,926 B wasm npm package; 149,681,457 B native release tarball |
| Load to first check | ~0 (exec) | 789 ms + 524 MiB RSS (this run); 941 MiB after bench workloads |
| Output binary (`hello`, native) | **21,624 B** | n/a — native binary unmeasured (download egress-blocked) |

Build latency for the RIFT hello (incl. Python startup): 0.39 s wall,
single-step `gcc` (sandbox-measured). Blood native build latency: n/a
(same reason).

## 4. RIFT-only rows this run (no Blood counterpart in the harness)

Every cell is filled — with a number or an explicit n/a reason. The
paired lanes are §1; these rows exist for RIFT regression tracking.

| Workload | RIFT (this run) | Blood |
|---|---|---|
| Map 100k insert + 100k lookup, str keys (Σ=9999900000) | 291 ms | n/a — paired lane is the 20k row in §1 |
| Map 100k insert + 100k lookup, i64 keys ×2 (Σ=9999900000) | 206 ms | n/a — same reason |
| str loop 200k × `str(i).len()` (Σ=1088890) | 230 ms | n/a — diagnostic workload, no Blood twin |
| Native `fib` / `vec_sum` (compiled) | committed sandbox receipts: 5.7–6.2 ms / 3.9–4.4 ms ([RESULTS.md](RESULTS.md)) | n/a — native binary unreachable; no native-vs-native claim made |
| Mandelbrot 250×250 (native) | 0.24 s user (sandbox) | n/a this run; sandbox appendix below |

## 5. Reproduction

CI (canonical): push any commit — the `rust` job emits `DAEMONJSON`,
`COLDCHECK`, `BENCH`, `MAPBENCH`, `DIAG`, `BINBYTES`, `VERSION`,
`HOSTCPU`, `BLOODCMP` check annotations from one runner; read them via
`gh api repos/soggybiscuits02/RIFT/check-runs/<rust-job-id>/annotations`.

Local:

```sh
python3 bench/gen_latency_corpus.py /tmp/latcorpus
RIFT_NO_DAEMON=1 ./target/release/rift check /tmp/latcorpus/big10k.rf   # cold ~85 ms class
cd bench/blood && npm install && LATCORPUS=/tmp/latcorpus node ci_compare.mjs  # one-line JSON
```

## Appendix: superseded sandbox probes (different host — do not mix with §1)

Same-session micro-probes on the sandbox Xeon @ 2.60 GHz (2026-12-29),
kept because the CI harness does not re-run these micro-lanes. They are
**not** comparable to §1 and no ratio against §1 rows should be taken.

| Lane | Blood VM (sandbox) | RIFT (sandbox) | Label |
|---|---|---|---|
| loop iter | ~0.50 µs | ~6.9 µs (Python interp, pre-Phase-2) | superseded engine |
| arith iter (`i*i`) | ~0.74 µs | ~8.2 µs (Python interp, pre-Phase-2) | superseded engine |
| mandelbrot 250² | 2270 ms (float slow path) | native 0.24 s user | ~9× native-vs-VM context |
| fib interp (Python, pre-Phase-2a) | 1816 ms | 10,184 ms | engine history only |
| vec_sum interp (Python, pre-Phase-2a) | 1699 ms | 14,123 ms | engine history only |
| sort 200k closure-key | exceeds VM step budget | Rust std sort lane TBD | n/a — unpublished both sides |
| recursion depth | host-capped <10k | explicit frame stack | qualitative |

## Caveats

- Blood *native* check/eval/build is **n/a throughout** (release
  binary download is egress-blocked from the sandbox: TLS failure to
  `objects.githubusercontent.com`). All Blood numbers are the wasm
  build interpreting under Node. No native-superiority claims here, in
  either direction; native-vs-native rows will be added when a binary
  is reachable.
- §1 lane asymmetries favour Blood deliberately (warm medians exclude
  load; RIFT walls include startup). One-shot totals are given so the
  reader can re-pair either way.
- RIFT workload rows are single CI runs (variance noted in §1); Blood
  rows are medians of 3–9. Both sides' outputs are checksum-verified
  in-harness (`sanity_ok: true`).
- The workspace compiles and passes `cargo test --release` in CI
  (dedicated `rust` job, green since 2026-12-29; `windows-build` job
  also green). Interpreter numbers are CI-annotation measurements
  pending a local `cargo bench` run.
