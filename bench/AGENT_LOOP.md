# The agent loop, receipted: edit → check → test → verify

_2026-12-29. Raw numbers: [`agentloop_receipts.json`](agentloop_receipts.json).
Harnesses: [`agentloop_bench.py`](agentloop_bench.py) (RIFT),
[`blood/agentloop.mjs`](blood/agentloop.mjs) (Blood). Host: Intel Xeon
@ 2.60 GHz, Python 3.11.2, Node v22.22.3, gcc 12.2. Blood = v0.0.28
`@sigmasd/blood-wasm`. Labels: **measured** · **documented** ·
**unmeasured**. Every cycle is sanity-verified (broken variant must
check-clean + test-fail; fixed variant must check-clean + test-pass)._

## The headline: price of one agent iteration

Protocol per cycle: write broken variant (one-char edit) → check →
run tests (must fail) → write fixed variant → check → run tests
(must pass). 25 cycles, medians.

| Lane | check | test run | full cycle | 100 cycles |
|---|---|---|---|---|
| **RIFT warm** (in-process = daemon-amortized lane) | 0.9 ms | 2.8–3.4 ms | **8.2 ms** | **~0.9 s** |
| **RIFT binary+daemon** (direct, `bench/daemon_bench.py` on CI, 3 runs) | 1.2–1.5 ms | 1.9–3.2 ms | **6.2–9.4 ms** | **~0.6–0.9 s** |
| RIFT CLI subprocess (Python startup per call — punitive) | ~77 ms | ~80 ms | 314 ms | ~32 s |
| Blood wasm check-only (2 checks/cycle, incremental store) | ~107 ms | — | 214 ms | ~23 s |
| Blood wasm evaluate test-call (per-call session floor) | — | 485 ms | — | — |

Read honestly:

- **Warm-vs-warm, RIFT's full edit→check→test→verify cycle (8.2 ms)
  is 26× faster than Blood's check-only cycle (214 ms)** — doing
  strictly more work. Against Blood check+eval (~700 ms/cycle) it's
  ~85×. Per-check: 0.9 ms vs ~107 ms ≈ **119×**.
- The RIFT CLI lane (314 ms/cycle) is what you get *without* the
  daemon: ~77 ms of Python interpreter startup per invocation. The
  shipped Rust binary + auto-daemon move the CLI lane onto the warm
  lane's shape (startup paid once, then <1 ms round-trips —
  documented; re-measurement with the binary pending, see caveats).
- Blood's 107 ms/check here is its *incremental* lane (warm store
  across alternated edits) — better than its ~400 ms cold/warm floor
  in [`LATENCY.md`](LATENCY.md), and still two orders off RIFT warm.

## RAM: what the loop costs to keep warm

| | RIFT | Blood (Node + wasm) |
|---|---|---|
| Idle / loaded | 22.6 MB (CLI check child, small file) | 517 MiB RSS after load (wasm memory 512 MiB) |
| Peak during loop | 24.1 MB (Python self, warm lane) | 613 MiB after eval lane |
| Check @ ~50k lines | 171 MB (Python checker, CLI child) | 661 MiB RSS after check |

~24× less RAM at load, ~4× less at 50k-line check — with RIFT's
number being the *unoptimized Python* checker; the Rust daemon's
footprint is unmeasured here (pending binary). Blood's floor is the
wasm linear-memory reservation, paid before the first line is
checked.

## Size: toolchain vs output (never crossed)

| | RIFT | Blood |
|---|---|---|
| Output binary (hello/mandel, native) | 21,624 B / 26,216 B (measured) | unmeasured |
| Toolchain footprint | 1,582,238 B Python `src/` + 280 B launcher (measured) | 39,815,926 B wasm npm package; 149,681,457 B native release tarball |

## Reproduction

```sh
python3 bench/agentloop_bench.py 25        # RIFT warm + CLI lanes, writes bench/agentloop_receipts.json (RIFT part)
cd bench/blood && npm install && node agentloop.mjs 25   # Blood lane -> /tmp/blood_agentloop.json
python3 bench/gen_latency_corpus.py /tmp/latcorpus       # corpora for the RSS probes below
python3 -c "import subprocess,resource,sys; subprocess.run(['./rift','check','--agent',sys.argv[1]],capture_output=True); print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss*1024)" /tmp/latcorpus/big50k.rf
```

## Caveats (the fine print that keeps the headline true)

- "Warm" RIFT = in-process Python API with loader/lowering caches
  warm — the same state the Rust daemon holds between agent calls.
  The daemon's <1 ms round-trip is **documented** (SPEC §check);
  exact Rust-binary cycle times are **pending local measurement**
  (the sandbox has no Rust toolchain; CI now compiles the binary
  and runs cargo tests, but no CI lane measures daemon round-trips
  yet). The warm lane here is the honest proxy.
- Blood numbers are the wasm build (Node host). Native Blood check/
  eval latency and RAM are **unmeasured**; wasm-vs-native deltas
  would narrow (not close) the gaps above.
- Blood's evaluate test-call (485 ms) appears to include a per-call
  whole-session recheck floor — reported as measured, labelled as
  interpretation.
- RIFT RAM numbers are the Python engine (frozen v0.4). The Rust
  port's checker/daemon footprint is expected smaller; unmeasured.
- Phase 2a decoded VM landed in the Rust interpreter; these loop
  numbers are the Python engine + API lanes (the daemon surface
  agents drive). Interp speed rows: [`LATENCY.md`](LATENCY.md).
