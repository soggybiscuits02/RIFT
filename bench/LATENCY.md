# Latency & lane receipts: RIFT vs Blood

_Published 2026-12-29. Raw numbers: [`latency_receipts.json`](latency_receipts.json).
Full Blood compiler audit: [`BLOOD_WEAKPOINTS.md`](BLOOD_WEAKPOINTS.md).
Labels: **measured** (same-session, this host) · **documented** (in-repo
SPEC/behaviour) · **claimed** (vendor README) · **unmeasured** ·
**placeholder** (pending Phase 2). Host: Intel Xeon @ 2.60 GHz,
Python 3.11.2, Node v22.22.3, gcc 12.2. Blood = v0.0.28 via
`@sigmasd/blood-wasm` (the real compiler compiled to WASM; `check`
is the same diagnostics `blood check` prints)._

## 1. Check latency by codebase size — the floor is the story

Cold batch check (whole file; see method notes under the table):

| Corpus | RIFT (cold, fresh process) | Blood (warm, in-process wasm) | Ratio |
|---|---|---|---|
| 1 file (~11 lines) | **3.0 ms** | 420 ms | **~140×** |
| ~10k lines | 302 ms | 677 ms | ~2.2× |
| ~50k lines | 1841 ms (50,003 lines) | 3114 ms (66,669 lines) | ~1.7× |

Medians of 3–5 runs; every run in the receipts JSON. Three honest
observations:

- **Blood's warm check has a ~400 ms floor at every size** (420 ms
  for an 11-line file, 396 ms at 3k lines, 677 ms at 10k). The agent
  edit→verify loop lives at small edits, so the floor is what you
  feel ~100× a day: 140× on this lane.
- RIFT's Python checker is linear (~37 µs/line cold) — at 50k lines
  cold it's seconds, like everyone. The compounding lane is
  incremental (below), not cold batch.
- Methods are asymmetric and labelled: RIFT = fresh-process internal
  timer (cache misses all items, excludes interpreter startup);
  Blood = warm in-process best case (cold would add ~1 s load).
  The asymmetry favours Blood, deliberately.

Warm incremental lane (one-line edit) — the moat lane:

| | RIFT | Blood |
|---|---|---|
| One-line edit recheck | **<1 ms** round-trip (documented daemon behaviour, SPEC §check) | ~200 ms (README claim, native, their 3.6M-line tree) |

Both are labelled documented/claimed; re-measurement with native
binaries is pending (no Rust toolchain / Blood binary reachable from
the sandbox this was run in). The measured floors above are why we
believe the direction of the gap.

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
| daemon check <1 ms warm | yes | no |

## 3. Sizes — output binary vs toolchain footprint (separate rows)

| | RIFT | Blood |
|---|---|---|
| Output binary (`hello`, native) | **21,624 bytes** (measured) | unmeasured (native binary unreachable from sandbox) |
| Toolchain footprint | 1,582,238 bytes Python `src/` tree + 280-byte launcher (measured); Rust binary pending local build | 149,681,457-byte release tarball v0.0.28 (measured prior session) |

Output-vs-output and toolchain-vs-toolchain, never crossed. Build
latency for the RIFT hello (incl. Python startup): 0.39 s wall,
single-step `gcc` (measured). Blood native build latency:
unmeasured.

## 4. VM lanes (summary; detail in BLOOD_WEAKPOINTS.md)

Blood VM = `blood-wasm` `evaluate`. RIFT = Python interpreter unless
labelled native/Rust.

| Lane | Blood VM | RIFT | Label |
|---|---|---|---|
| loop iter | ~0.50 µs | ~6.9 µs (Python interp) | lose until Phase 2 |
| arith iter (`i*i`) | ~0.74 µs | ~8.2 µs (Python interp) | lose until Phase 2 |
| fib 30×fib(22) | 1816 ms | native 6.2 ms (committed) | native-vs-VM — context row, not a headline |
| vec_sum 1M | 1699 ms | native unboxed 3.9 ms (committed) | same context caveat |
| fib 30×fib(22) interp-vs-VM | 1816 ms (Blood VM) | 1483–2565 ms across 4 CI runs (Rust interp Phase 2a, incl. startup) | **~parity** (latest 1826 ms) — calls still take the JSON Slow path; Python interp was 10,184 ms (~4–7× improvement) |
| vec_sum 1M interp-vs-VM | 1699 ms (Blood VM) | 1012–1843 ms across 4 CI runs (Rust interp Phase 2a, incl. startup) | **parity-to-ahead** (latest 1176 ms); Python interp was 14,123 ms (~8–14× improvement) |
| mandelbrot 250² | 2270 ms (float slow path) | native 0.24 s user | **~9× — the honesty anchor** |
| Map lookup (default stdlib container) | ~24 µs (interpreted Blood on persistent heap) | host-dict op | **host-backed vs interpreted** — split row per review |
| Map lookup (pure-language container) | 191 ms via Rust interp (`bench/map_bench.rf`: 100k insert + 100k lookup, CI runner incl. startup; Python interp 2,222 ms) | Blood stdlib Map ~24 µs/lookup interpreted (~5310 ms measured lane) | **measured** — exposed+fixed a quadratic Dict (58.2 s → 191 ms via verified hash index); pure-language row no longer placeholder |
| sort 200k closure-key | exceeds step budget | Rust std sort lane TBD | publish same-session row next |
| recursion depth | host-capped <10k | explicit frame stack | qualitative |

## 5. Reproduction

```sh
python3 bench/gen_latency_corpus.py /tmp/latcorpus
./rift check --agent bench/fib.rf                    # expect ms ≈ 3
./rift check --agent /tmp/latcorpus/big10k.rf        # expect ms ≈ 302
./rift check --agent /tmp/latcorpus/big50k.rf        # expect ms ≈ 1841
./rift build examples/hello.rf -o /tmp/hello && stat -c%s /tmp/hello   # 21624
cd bench/blood && npm install && node blood_vs_rift.mjs   # fib/vec VM rows + warm check
```

Blood check timing: `blood.check({ "src/main.blood": src })` per
generated `.blood` corpus file, warm in-process, median of runs.

## Caveats

- Blood *native* codegen/check/build unmeasured (binary unreachable
  from sandbox); several rows will be upgraded to native-vs-native
  when a binary is available. No native-superiority claims are made
  here, in either direction.
- RIFT daemon <1 ms and Blood ~200 ms incremental are
  documented/claimed, not re-measured in this run — the measured
  cold/warm floors above are the evidence for their direction.
- Rust workspace compiles and passes `cargo test --release` in CI
  (dedicated `rust` job, green since 2026-12-29 after fixing latent
  compile errors the Python-only CI had masked); interpreter bench
  rows are measured via the rust job's annotation numbers (CI
  runner, single run, labelled) pending a local `cargo bench` run.
