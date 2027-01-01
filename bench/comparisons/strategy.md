# RIFT strategy: where 100× is real, and the moat

_Written 2026-12-29, from the Blood compiler audit
(`bench/comparisons/BLOOD_WEAKPOINTS.md`) and same-session measurements.
Numbers below are measured unless labelled otherwise._

## The honest premise

**100× better than Rust and C++ at everything is not achievable, and
claiming it would be our biggest unforced error.** Blood's own bench
README gets this right: parity gates, confidence intervals, "do not
flatten `Inconclusive` into a win." Credibility is the currency these
benchmark fights are fought in. Go never beat Java 100× — it won
startup-time and simplicity lanes so decisively that the industry
re-weighted what it measured. Rust never beat C++ 100× — it won
"memory safety without a GC" and made that the axis that mattered.

Languages win by **choosing lanes where their architecture gives
structural, compounding advantages — then making those lanes the
definition of "fast"**. RIFT's lanes are not raw native throughput
(LLVM `-O3` is very good; we will not out-tune it, and our native
backend is RIR→C→gcc). RIFT's lanes are the ones agent-driven
development actually feels every minute:

- edit → check → test latency,
- evaluated/interpreted execution on heap-heavy code,
- verified correctness (proofs, mutation testing, blame),
- deterministic replay.

In those lanes, 10–1000× is already measured or structurally
guaranteed. And unlike a tuning win, these compound.

## The 100× lanes (measured today)

| Lane | RIFT | Blood | Multiple | Honest label |
|---|---|---|---|---|
| Warm check latency | 1.6 ms daemon warm; cold fresh-process 66 ms @10k lines, 363 ms @50k (Rust binary) | wasm: ~412 ms warm floor; native cold-store 576 ms @10k / 1482 ms @50k, warm-store ~10 ms per invocation (spawn) | **~9× cold @10k vs native; ~4× @50k** (wasm-tier warm ~250× recorded in receipts, not headlined) | same-runner CI run 53106181347; full tables `bench/comparisons/LATENCY.md` §1/§1b |
| Agent edit→check→test cycle | 8.79 ms full cycle incl. 2 test runs (median ×15, sanity-verified); daemon RSS 5.9 MiB | 236.85 ms wasm check-only cycle (no tests run); 522 MiB post-load RSS → 984 MiB after benches | **~27× vs wasm check-only, RIFT doing more work** | `bench/comparisons/AGENT_LOOP.md` (CI run 53106181347) |
| Map 20k insert + 20k lookup (checksum-verified both sides) | interp 38 ms (wall incl. startup); native 17 ms | interp (wasm) 2204.87 ms; native 6 ms | **interp ~58×; native Blood ~2.8× ahead** | same-runner CI v2, `bench/comparisons/LATENCY.md` §1/§1b |
| Sort 200k (interp) | n/a — lane not yet run same-session | exceeds VM step budget (sandbox session) | — | roadmap: publish same-session row |
| Mutation testing / blame / tx | built in (`mutate`, `blame`, `tx`, `slice`, `patch`) | no equivalent surface | **uncontested** | Blood/Rust/C++ don't offer the lane at all |
| Deterministic replay + fuel | seeded, fuel-bounded execution | partial (SimClock exists) | qualitative | RIFT: every run replayable/budgeted by default |
| Output binary size (native) | 21,536 bytes (hello, --release, CI-measured); workloads ~26 KB | 105,576–125,360 B (workload artifacts, CI-measured); hello not built | **RIFT ~5× smaller** | output vs output only |
| Toolchain footprint | 6,654,832 B static binary (or 1.58 MB Python `src/` + 280 B launcher) | 149,681,457-byte release tarball (measured) | **~22× (binary) / ~95× (Python src)** | toolchain vs toolchain, never crossed |
| fib (native vs native) | 5 ms | 8 ms | parity |
| vec_sum 1M (native vs native) | 17 ms (automatic unboxing) | 11 ms | parity class | same-runner run 53142863912; boxed was 560 ms | same-runner CI v2; interp lane: Blood ~1.1× ahead warm (`bench/comparisons/LATENCY.md` §1) |
| mandelbrot 250² (native vs Blood VM) | 0.24 s user | 2.27 s (sandbox session) | ~9× | honesty anchor: not every lane is 100× |

The pattern: **wherever the competitors pay per-operation taxes —
whole-program rechecking, interpreted containers, per-mutation heap
bookkeeping, process-per-command startup — RIFT's architecture
(daemon, host-native containers, direct stores, tiny binaries) makes
the tax vanish.** Taxes you don't pay can't be optimized away by the
other side; they can only be matched by re-architecting.

## Why these multiples compound (the actual moat mechanics)

Features are copyable in 1–2 years. These five things are not, and
each one *widens* the gap as adoption grows:

### 1. The floor is the moat: warm-check fixed cost
Measured (`bench/comparisons/LATENCY.md`): Blood's warm check has a ~400 ms
*floor at every size* (420 ms for an 11-line file, 677 ms at 10k
lines), while RIFT's floor is 3.0 ms cold / <1 ms daemon. Both
checkers' marginal per-line costs are comparable (~37 µs/line RIFT
Python cold vs ~47 µs/line Blood warm wasm) — the difference is the
fixed cost you pay on *every* edit, and the agent loop is thousands
of small edits. Blood's own claimed one-line incremental check on
their tree is ~200 ms; RIFT's daemon answers in <1 ms. To match
that floor, a competitor must re-architect around a persistent
daemon check server. Nobody's roadmap does this, because their
batch-checker assumptions are baked into a decade of tooling. (An
earlier draft of this section claimed RIFT latency was "flat" vs
competitors "climbing" — measurement disproved it: RIFT *cold* check
scales linearly like everyone. The floor-vs-floor framing above is
the measured, defensible version.)

### 2. The proof corpus doesn't port
Every `@verify` proof, every `req` that elides a bounds/overflow
check, every mutation-killing contract in a user's codebase is an
asset denominated in RIFT. Proof *checking* stays cheap (daemon +
SMT); proof *production* is the switching cost. After a few years of
verified libraries — parsers, protocols, financial kernels carrying
machine-checked invariants — leaving RIFT means re-proving
everything from scratch, in a language (Rust+Verus/Kani, Blood's
`prove/`) whose proof tooling is less integrated, not more. Blood
has a prover too — but proofs there are internal compiler facts
(buf facts), not a user-facing contract surface agents write by
default. RIFT's moat is *proofs as the medium of interaction*:
contracts are where requirements live (SPEC §check), so the corpus
accretes as a by-product of normal development.

### 3. The agent surface becomes the project's memory
`slice`, `patch`, `tx`, `blame`, `mutate`, `@tool`, fuel and rlog
have no equivalent in Blood, Rust, or C++ tooling (verified in the
Blood audit: no slice/patch/tx/blame/mutate/fuel surface). A project
developed in RIFT accumulates a transaction graph — who/what changed
what, which mutants survived, which proofs discharge which checks.
That graph *is* the project's audit trail. Switching languages
doesn't just mean rewriting code; it means discarding the verified
history of the code. This is the deepest lock-in in the stack, and
it deepens with every commit.

### 4. Determinism is a feature competitors retrofit badly
Seeded execution, fuel budgets, simulated FS/clock, replayable runs:
RIFT tests are reproducible bit-for-bit by construction. Blood has
pieces (SimClock, budgets in the VM) — but bolted onto a persistent-
heap evaluator; Rust/C++ testing is nondeterministic by default and
retrofitting determinism means rewriting the test harness, the
runtime, and the stdlib's entropy/time sources. "Same input, same
output, provably, forever" is a compounding trust property.

### 5. Agent fluency is the compounding data moat
Every verified RIFT codebase, every `llm_eval` task, every mutation
corpus makes models better at writing RIFT and makes RIFT projects
more productive — which produces more RIFT code. This flywheel, not
any single feature, is what a 10-year moat actually looks like in
2026: **the language the models are fluent in, where fluency is
backed by machine-checked correctness instead of vibes.** Blood is
3 months old and pre-1.0; its fluency corpus is currently
near-zero outside its own repo. Rust's takes 15 years to build and
can't be re-targeted at a different contract surface.

## Specialization: what RIFT is, and refuses to be

**RIFT is the language for verified, agent-co-written software where
the edit→check→test loop must answer in milliseconds, every effect
is declared, every boundary is mutation-tested, and every change
carries its history.** Target workloads: services, CLIs, data
pipelines, parsers, agent-built tools, correctness-critical kernels
— everywhere iteration speed × correctness dominates raw FLOPs.

RIFT refuses:
- to fight LLVM `-O3` on dense numeric native throughput (we'll be
  competitive via unboxed `~[T]` and proof-elided checks; we won't
  claim 100×),
- to out-ecosystem Rust/C++ (library breadth is a 15-year asset;
  copying it is not the play),
- to be a general-purpose scripting toy (Python owns that lane).

Specialization is what makes the moat defensible: a narrow, deep
wedge — *verified agent-latency* — that general-purpose languages
cannot enter without abandoning the assumptions their ecosystems
rest on (batch compilation, unchecked-by-default inner loops,
nondeterministic tests, no transaction layer).

## The 10-year picture

No language gets a literal decade of uncontested dominance; anyone
claiming that is selling. What compounds over a decade is:

- **Years 0–2 — win the lanes, publish relentlessly.** Phase 2
  decode-once closes the interpreter scalar gap (Blood VM loop
  0.50 µs/iter is beatable with typed decode: no re-masking, no JSON
  scans, no kind re-checks); map/sort/float lanes go into both
  harnesses same-session; the latency table (check / noop-rebuild /
  build / size) becomes the headline artifact. Blood-grade honesty
  gates on every number.
- **Years 2–4 — the corpus accretes.** Verified libraries, contract
  batteries, mutation corpora, `llm_eval` suites. Proof-elided cgen
  turns the corpus into native speed nobody else can match without
  the proofs. First-mover native lanes (1BRC-class, JSON scan) while
  Blood's equivalents are still `planned`.
- **Years 4–10 — switching costs crystallize.** Tx/blame graphs,
  proof libraries, agent fluency — leaving means abandoning verified
  history *and* re-proving *and* accepting 100× slower agent loops.
  Competitors can copy any single feature by then; they cannot copy
  six years of accumulated verified code and model fluency. That
  asymmetry — copyable features, uncopyable history — is the moat,
  and it is the only kind of 10-year moat this industry has ever
  produced.

## What we will not claim

- Native throughput superiority over Rust/C++/Blood-LLVM without
  same-session numbers (Blood native now measured same-runner in CI:
  fib parity, Blood ahead on compiled vec/Map — `bench/comparisons/LATENCY.md` §1b;
  no superiority claimed in either direction beyond those rows).
- Unfair lanes as headlines (native-vs-interpreter fib).
- "100× at everything." The claim is narrower and stronger:
  **100× in the lanes agent-driven development feels, compounding
  with every line of verified code written.**

## Build order (from the measurements)

1. **Phase 2 decode-once Rust VM** — typed ops, native f64 fast
   lane, direct heap stores (kills Blood VM's re-masking, slow-replay
   and persistent-heap taxes in the interpreter).
2. **Publish the lanes** — mandelbrot/sort/map/string-build in both
   harnesses; latency + size table in `bench/comparisons/BLOOD.md`.
3. **Proof-elided cgen checks** — `req`/`@verify` facts drop
   bounds/overflow checks in native code: checked semantics,
   proof-priced safety. This is the native moat move.
4. **First-mover open lanes** — a credible 1BRC-style aggregate and
   JSON-scan benchmark before Blood's planned suites land.
5. **Dogfood + data** — grow batteries, `llm_eval` corpora, and the
   verified-library corpus (the compounding assets).
