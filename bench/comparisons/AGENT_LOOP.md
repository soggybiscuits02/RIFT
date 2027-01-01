# The agent loop, receipted: edit → check → test → verify

_Updated 2026-12-31 (v2). **Canonical dataset: CI run
[53106181347](https://github.com/soggybiscuits02/RIFT/actions/runs/53106181347)**
(`.github/workflows/ci.yml` @ `56f6e65`, all jobs green), host **Intel
Xeon Platinum 8370C** — RIFT binary+daemon, Blood wasm, **and Blood
native** measured by the same workflow on the same runner. Raw
annotations: [`agentloop_receipts.json`](../agentloop_receipts.json)
(`same_runner_ci_v2`). Harnesses: [`daemon_bench.py`](../daemon_bench.py),
[`blood/ci_compare.mjs`](../blood/ci_compare.mjs),
[`blood/native_bench.sh`](../blood/native_bench.sh). Every RIFT cycle is
sanity-verified (broken must check-clean + test-fail; fixed must pass)._

## The headline: price of one agent iteration (same runner, same run)

Protocol per RIFT cycle: write broken variant (one-char edit) → check →
run tests (must fail) → write fixed variant → check → run tests (must
pass) — 2 checks + 2 test runs, fresh CLI process per phase, warm daemon
behind `check`. Blood lanes perform checks only (no test-run step).

| Lane | check | test run | full cycle | 100 cycles |
|---|---|---|---|---|
| **RIFT binary + auto-daemon** (median of 15) | **1.62 ms** | 2.72–2.74 ms | **8.79 ms** | **~0.9 s** |
| Blood wasm, check-only (median of 9) | ~118 ms in-cycle / 412 ms repeated | n/a — no test lane | 236.85 ms (2 checks) | ~24 s (checks only) |
| Blood native, warm-store check (per invocation) | ~10 ms (spawn + store hit) | n/a | 2 checks ≈ 20 ms (derived, no tests) | ~2 s (derived, checks only) |

Read honestly:

- **RIFT's full cycle (8.79 ms, tests included) is ~27× faster than
  Blood wasm's check-only cycle (236.85 ms).** Per check: ~250× against
  the wasm repeated check (411.57 ms), ~73× against its in-cycle
  alternating check.
- Against **native** Blood the warm-check gap narrows to process-model
  terms: RIFT daemon 1.62 ms with no spawn vs Blood warm-store ~10 ms
  per invocation (spawn + store lookup; size-independent — 10 ms at
  1 file and at 50k lines alike). ~6×, and RIFT's number holds at any
  edit rate because nothing respawns. Derived 100-cycle check-only
  totals: RIFT ~0.9 s (with tests) vs Blood native ~2 s (checks only).
- Cross-run stability (3 same-runner runs): RIFT cycle 8.6–10.9 ms,
  check 1.4–1.9 ms; Blood wasm cycle 187–237 ms.

## RAM: what the loop costs to keep warm (same runner)

| | RIFT | Blood (Node + wasm) | Blood native |
|---|---|---|---|
| Loaded / idle | **5.9 MiB** daemon peak (= final; 5.8 MiB prior run) | 522 MiB RSS after load | n/a — per-invocation processes, RSS not sampled |
| After check lanes | (daemon sampled per cycle above) | 614 MiB | n/a (same reason) |
| After bench workloads | n/a — daemon lane samples RSS during cycles only | 984 MiB | n/a |
| Cold-check process | n/a same-runner (historical Python peaks: 22.6 MB small file, 171 MB @50k — receipts) | cold whole-file check incl. in load+check above | first-check process RSS not sampled |

The daemon number is sampled from `/proc` VmRSS by `daemon_bench.py`
during the cycle loop (tiny ~30-line program; a daemon holding big
corpora will hold more — exact figure workload-dependent). Blood's
wasm floor is the linear-memory reservation, paid before the first
line is checked: ~88× the RIFT daemon's resident size.

## Size: toolchain vs output (never crossed)

| | RIFT | Blood |
|---|---|---|
| Toolchain | **6,654,832 B** static binary (this run); alt: 1,582,238 B Python source + 280 B launcher | 39,815,926 B wasm npm package; 149,681,457 B native release tarball |
| Load to first check | ~0 (exec) | wasm 813 ms; native spawn ~10 ms warm-store |
| Output binary | **21,536 B** (hello, `--release`, this run) | 105,576–125,360 B (workload artifacts, this run); hello not built — n/a |

## Reproduction

CI (canonical): the `rust` job emits `DAEMONJSON` (incl. daemon RSS),
`BLOODCMP` (wasm), `BLOODNATIVE` + `RIFTNATIVE` annotations from one
runner in one run.

Local:

```sh
cargo build --release
python3 bench/daemon_bench.py ./target/release/rift 15
cd bench/blood && npm install && LATCORPUS=/tmp/latcorpus node ci_compare.mjs
# native (tarball sha256 6722f48e...365b + Clang >= 16 required):
LATCORPUS=/tmp/latcorpus bash bench/blood/native_bench.sh <blood-bin> ./target/release/rift
```

Historical sandbox harnesses (Python-engine lanes, kept for provenance):
`bench/comparisons/agentloop_bench.py`, `bench/blood/agentloop.mjs`.

## Caveats (the fine print that keeps the headline true)

- Blood wasm has no test-execution lane and no daemon — its cycle is
  checks only, RIFT's includes two test runs. The ~27× headline
  therefore understates the per-operation gap (~250× per repeated
  check, ~73× in-cycle).
- Blood native warm-store check (~10 ms) is a per-invocation spawn +
  store hit on an unchanged file; on a *changed* file the store misses
  and cost moves toward the cold-store numbers in
  [`LATENCY.md`](LATENCY.md) §1b (576 ms @10k lines). The derived
  ~20 ms/2 s native cycle figures assume cache-hit checks only and
  are labelled derived.
- RIFT daemon RSS (5.9 MiB) is measured on the small cycle workload;
  cold-check process RSS same-runner remains unmeasured (n/a above).
- Phase 2a decoded VM + C-runtime dict index are in the shipped
  binary these numbers measure. Interp/native speed rows:
  [`LATENCY.md`](LATENCY.md).
