# Latency & lane receipts: RIFT vs Blood

_Updated 2026-12-31 (v2). **Canonical dataset: CI run
[53106181347](https://github.com/soggybiscuits02/RIFT/actions/runs/53106181347)**
(`.github/workflows/ci.yml` @ `56f6e65`, all 3 jobs green), host **Intel
Xeon Platinum 8370C**. Every RIFT and Blood number in §1/§1b was measured
by the same workflow, on the same runner, in the same run — wasm and
**native** Blood included (tarball sha256-verified in-job, clang 21.1.8).
Prior same-runner runs (53004906863 EPYC 7763; 53105447988/53105911313
EPYC 9V74) show the same ordering on every row and are recorded in the
receipts. RIFT = `rift 0.5.1` binary (6,654,832 B). Blood = v0.0.28:
wasm via `@sigmasd/blood-wasm` (interpreted) and the native LLVM build.
Raw annotations: [`latency_receipts.json`](../latency_receipts.json)
(`same_runner_ci_v2`). Full audit: [`BLOOD_WEAKPOINTS.md`](BLOOD_WEAKPOINTS.md)._

## 1. Same-runner table — interpreters (one run, one host, output-verified)

| Lane | Workload | RIFT interp/binary | Blood (wasm, interpreted) | Verdict |
|---|---|---|---|---|
| Warm check | small file, repeated (median) | **1.62 ms** (daemon) | 411.57 ms | RIFT ahead (wasm lane — see §1b for the native cold-check comparison, ~9×) |
| Edit→verify cycle | broken↔fixed edit, check (+test) | **8.79 ms** incl. 2 test runs (median of 15) | 236.85 ms, checks only (median of 9) | **RIFT ~27× doing more work** |
| Whole-file check ~10k lines | generated corpus | **66 ms** cold, fresh process (10,004 lines, median of 3) | 858.23 ms warm (10,002 lines, median of 3) | **RIFT ~13×** |
| Whole-file check ~50k lines | generated corpus | **363 ms** cold, fresh process (50,003 lines, median of 3) | 3501.31 ms warm (50,002 lines, median of 3) | **RIFT ~9.6×** |
| fib | 30 × fib(22), identical work | 2511 ms (wall incl. startup, single run) | **2263.35 ms** (warm median of 5) | **Blood ~1.1× warm** |
| vec_sum | 1M pushes + sum | **1404 ms** (wall incl. startup, single run) | 2126.77 ms (warm median of 3) | **RIFT ~1.5× warm** |
| Map | 20k insert + 20k lookup, i64 keys, Σ=199990000 both sides | **38 ms** (wall incl. startup, single run) | 2204.87 ms (warm, single run) | **RIFT ~58× warm** |
| Tool load | to first checked/evaluated line | ~0 (static binary exec) | 813 ms wasm load, 522 MiB RSS | — |

Asymmetries favour Blood (warm medians exclude the 813 ms load; RIFT
walls include startup). One-shot totals: fib 2511 vs 3076 ms (RIFT
~1.2×), vec 1404 vs 2940 ms (RIFT ~2.1×), Map 38 vs 3018 ms (RIFT ~79×).
Cross-run ranges (3 same-runner runs): warm check RIFT 1.4–1.9 ms vs
Blood 293–412 ms; fib interp Blood ahead warm on all three runs
(1759.71 / 1890 / 2263.35 vs RIFT walls 2057 / 2058 / 2511 ms) — a real
~1.1×, the known interpreter `call`-path cost (Phase 2b).

## 1b. Native vs native (same run — the fair compiled tier)

Canonical v2 run 53106181347 except the vec_sum row (³ above).

Blood native = `blood build --release` (project form; 0.0.28 requires a
workspace for build/check) then run the artifact; RIFT native =
`rift build --release`. Harness: `bench/blood/native_bench.sh`. Build
times are post-warm-up (an untimed first build absorbs Blood's ~3.6 s
toolchain-store init in a fresh environment).

| Lane | Workload | RIFT native | Blood native | Verdict |
|---|---|---|---|---|
| Cold check ~10k | whole file, cold | **66 ms** fresh process | 576 ms first check (cold store) | **RIFT ~8.7×** |
| Cold check ~50k | whole file, cold | **363 ms** fresh process | 1482 ms first check (cold store) | **RIFT ~4.1×** |
| Warm check | small file | **1.62 ms** daemon (persistent, no spawn) | ~10 ms warm-store (spawn + store hit, size-independent) | **RIFT ~6×** |
| fib run | 30 × fib(22) | **5 ms** | 8 ms | parity class |
| vec_sum run | 1M pushes + sum | **17 ms** (automatic unboxing³) | 11 ms | parity class (~1.5×; both near spawn floor) |
| Map run | 20k + 20k, Σ-verified | 17 ms | **6 ms** | **Blood ~2.8×** |
| Build time | per workload | 171–875 ms² | 231–371 ms | comparable class |
| Output binary | per workload | 25,976–26,128 B | 105,576–125,360 B | **RIFT ~4–5× smaller** |
| `blood run` invoice | compile(cached)+run | n/a (explicit build model) | 11–16 ms | Blood dev-loop lane |

³ Automatic unboxing (2027-01-01, run 53142863912, Xeon Platinum
8573C): Rust cgen now unboxes plain homogeneous numeric locals in
void helpers that engage the unboxed-list path — `vec_sum.rf` as
written went from 560 ms boxed (run 53106181347) to 17 ms, traps
(E152 overflow / E150 index) preserved and parity-tested. Explicit
`~[T]` sandbox appendix unchanged. ² RIFT fib build ranged 309–875 ms across the
three native-lane runs (runner variance); hello build 171–205 ms.

Reading the native check lanes honestly: Blood's warm-store check is
~10 ms at every size because it is a process spawn + cache hit, not a
recheck (first/cold-store numbers are the real whole-file costs:
576 ms @10k ≈ 58 µs/line; 1482 ms @50k). RIFT's cold fresh-process
check is 66 ms @10k / 363 ms @50k (≈7 µs/line), and its warm lane is a
persistent daemon at 1.62 ms — no spawn at all.

## 2. Workflow primitives (uncontested lanes)

| Primitive | RIFT | Blood/Rust/C++ |
|---|---|---|
| `slice` / `patch` (targeted edits) | yes | no |
| `tx` transactions (auditable change sets) | yes | no |
| `blame` (change history) | yes | no |
| `mutate` (boundary mutation testing) | yes (+ zero-tests warning) | no |
| fuel-bounded deterministic runs | yes | partial (SimClock) |
| daemon check ~2 ms warm | yes | no (per-invocation spawn) |

## 3. Sizes — toolchain footprint vs output binary (never crossed)

| | RIFT | Blood |
|---|---|---|
| Toolchain | **6,654,832 B** static binary (this run); alt: 1,582,238 B Python source tree + 280 B launcher | 39,815,926 B wasm npm package; 149,681,457 B native release tarball |
| Load to first check | ~0 (exec); daemon RSS 5.9 MiB | wasm: 813 ms + 522 MiB RSS; native: spawn per invocation (~10 ms warm-store check) |
| Output binary | **21,536 B** (hello, `--release`, this run); workloads 25,976–26,128 B | 105,576–125,360 B (fib/vec/map artifacts, this run); hello not built |

Build latency (hello): RIFT 171–205 ms this run (gcc-from-C, single
step). Blood build (fib artifact): 231–371 ms post-warm-up.

## 4. RIFT-only rows this run (no Blood counterpart in the harness)

| Workload | RIFT (this run) | Blood |
|---|---|---|
| Map 100k insert + 100k lookup, str keys (Σ=9999900000) | 262 ms | n/a — paired lanes are 20k (§1 interp, §1b native) |
| Map 100k insert + 100k lookup, i64 keys ×2 (Σ=9999900000) | 186 ms | n/a — same reason |
| str loop 200k × `str(i).len()` (Σ=1088890) | 197 ms | n/a — diagnostic workload, no Blood twin |
| Mandelbrot 250×250 (native) | 0.24 s user (sandbox) | n/a — not run in this harness; sandbox appendix below |

## 5. Reproduction

CI (canonical): push any commit — the `rust` job emits `DAEMONJSON`,
`COLDCHECK`, `BENCH`, `MAPBENCH`, `DIAG`, `BINBYTES`, `VERSION`,
`HOSTCPU`, `BLOODCMP`, `BLOODNATIVE`, `RIFTNATIVE`, `BLOODBIN` check
annotations from one runner; read them via
`gh api repos/soggybiscuits02/RIFT/check-runs/<rust-job-id>/annotations`.

Local (needs a machine where the Blood tarball is reachable — the
sandbox egress blocks it; GitHub Actions does not):

```sh
python3 bench/gen_latency_corpus.py /tmp/latcorpus
RIFT_NO_DAEMON=1 ./target/release/rift check /tmp/latcorpus/big10k.rf
cd bench/blood && npm install && LATCORPUS=/tmp/latcorpus node ci_compare.mjs
# native: download blood-0.0.28-linux-x86_64.tar.gz (sha256 6722f48e...365b),
# ensure Clang >= 16, then:
LATCORPUS=/tmp/latcorpus bash bench/blood/native_bench.sh <blood-bin> ./target/release/rift
```

## Appendix: superseded sandbox probes (different host — do not mix with §1/§1b)

Same-session micro-probes on the sandbox Xeon @ 2.60 GHz (2026-12-29),
kept because the CI harness does not re-run these micro-lanes.

| Lane | Blood VM (sandbox) | RIFT (sandbox) | Label |
|---|---|---|---|
| loop iter | ~0.50 µs | ~6.9 µs (Python interp, pre-Phase-2) | superseded engine |
| arith iter (`i*i`) | ~0.74 µs | ~8.2 µs (Python interp, pre-Phase-2) | superseded engine |
| mandelbrot 250² | 2270 ms (float slow path) | native 0.24 s user | ~9× native-vs-VM context; Blood native mandel still unrun |
| fib interp (Python, pre-Phase-2a) | 1816 ms | 10,184 ms | engine history only |
| vec_sum interp (Python, pre-Phase-2a) | 1699 ms | 14,123 ms | engine history only |
| sort 200k closure-key | exceeds VM step budget | Rust std sort lane TBD | n/a — unpublished both sides |
| recursion depth | host-capped <10k | explicit frame stack | qualitative |

## Caveats

- Blood *native* is now measured — in CI (tarball download works
  there). Locally in the agent sandbox it remains unreachable
  (egress TLS-blocked); that sandbox limit is **not** a CI limit and
  no table cell relies on it any more.
- §1 lane asymmetries favour Blood deliberately (warm medians exclude
  load; RIFT walls include startup) — one-shot totals given. §1b
  process models differ (daemon vs spawn) and are labelled per row.
- RIFT workload rows are single CI runs (variance noted); Blood wasm
  rows are medians of 3–9; native run rows are medians of 5. Both
  sides' outputs are checksum-verified in-harness.
- Blood native check/build lanes run in a scaffolded project
  (`blood new app` with the bench file as `main.blood`) because
  0.0.28 requires a workspace for `check`/`build` — file-form
  `blood run` is used for the invoice lane. Forms are recorded in
  the JSON (`check_form`, `*_build_form`).
- The workspace compiles and passes `cargo test --release` in CI
  (dedicated `rust` job + `windows-build`, green). A local
  `cargo bench` before/after within Rust remains pending.
