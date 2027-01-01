# Agent eval v3: daemon vs cold baseline vs Python (live) vs Rust (structural)

Same scripted competent-editor strategy on every track (gather context
-> apply a plausible first edit -> verify -> fix -> verify green);
only the tooling differs. Agents are scripted, so this isolates the
*tooling* differential (context size, verify placement, process
model), not LLM capability. Drop a real model into
`bench/comparisons/agent_eval.py` by replacing the agents' tool calls with LLM
turns; the task set, meter, and goal checks stay the same.

Tracks:

- **rift-daemon** — one warm `rift daemon` process for the whole eval.
  Scoped discovery: `rift_map(level="modules")` (one count line per
  module, O(modules) regardless of repo size) + `rift_slice` of the
  one symbol being edited, then `rift_patch` with
  `verify_mode="test"` (Tier-0 check + write + test run in ONE socket
  call) and `include_slice=true` (a failed patch returns diagnostics
  AND the symbol's current slice inline). The Tier-2 task uses
  `verify_mode="prove"`: the wrong edit is refuted statically (E230
  counterexample), no test cycle needed to find the bug. Per-call
  latency ~1-15ms warm. (`rift_impact` — reverse call graph with
  affected tests — is available to agents that want blast radius
  without reading callers; the scripted daemon agent does not need
  it for these tasks and does not charge it.)
- **rift-baseline** — whole-file reads (every file, twice), blind
  span edits, cold human-mode `rift test` subprocesses. No verify
  step: a Tier-0-invalid first edit lands on disk and costs a full
  extra read/edit/test cycle.
- **python-live** — analogous tasks in Python (`python3 -m unittest`
  subprocesses, whole-file reads, blind block edits). Executed live
  in this sandbox. Python has no effect system/lock-order checker/
  derive machinery, so two tasks are analogues (IO error handling;
  lock acquisition order asserted by the test) rather than exact
  counterparts — flagged as such below.
- **rust-structural** — token/turn FLOOR computed from equivalent
  minimal Rust sources: `2×read + edit + edit`, excluding compiler
  and test output entirely (in real cargo runs that output is
  usually the largest token chunk). **No wall-clock is reported**:
  `command -v cargo rustc` is empty in this sandbox, so Rust numbers
  are structural only and must not be read as measured times. The
  floor is also not comparable token-for-token with the measured
  tracks (it excludes error text by construction; real Rust sources
  carry more scaffolding than these minimal snippets).

Tokens = ceil(chars/4) of everything crossing the agent context
(reads, map, slices, diagnostics, test output, text written).
Turns = tool calls. Wall = real socket/subprocess time.
Raw data: `bench/comparisons/agent_eval_results.json`
(`python3 bench/comparisons/agent_eval.py --json out.json`; `--quick` skips the
Python/Rust tracks). Tier-2 prove needs a solver (z3 binary or the
Python `z3` package); absent one, the daemon Tier-2 task reports
solver-missing honestly instead of passing.

## Single-file tasks (6)

| task | daemon tok | base tok | daemon turns | base turns | daemon wall | base wall |
|---|---|---|---|---|---|---|
| bounds-e112 | 242 | 631 | 4 | 6 | 21ms | 178ms |
| effect-e201 | 179 | 550 | 4 | 6 | 12ms | 151ms |
| race-e151 | 271 | 719 | 4 | 6 | 16ms | 171ms |
| overflow-e152 | 172 | 595 | 4 | 6 | 31ms | 192ms |
| derive-e103 | 204 | 590 | 4 | 6 | 14ms | 156ms |
| lockorder-e150 | 313 | 684 | 4 | 6 | 15ms | 165ms |
| **total** | **1381** | **3769** | **24** | **36** | **108ms** | **1011ms** |

**2.73x fewer tokens, 1.5x fewer turns, 9.3x faster wall** — same
6/6 passes. Scoped map trades one extra turn (slice) for far fewer
tokens vs v2's full-map flow. The wall gap is the subprocess tax
(Python interpreter + re-index per CLI call) eliminated by the warm
daemon; the token gap is scoped-map+slice vs twice reading the
whole file.

## Tier-2 task (tier2-bv-satadd, `@verify(bv)` + `old()`-style ens)

| track | tokens | turns | wall | how the bug is found |
|---|---|---|---|---|
| rift-daemon | 407 | 5 | 195ms | statically: E230 overflow counterexample in the patch response |
| rift-baseline | 648 | 6 | 154ms | runtime test trap (E171/E152 class) after landing the bad edit |

The daemon agent never runs the wrong code: `verify_mode="prove"`
refutes `ret a + b` with the exact wrapping counterexample and
proves the saturation guard correct before a single test executes
(one confirmation test turn at the end). Baseline pays the classic
edit->test->trap->edit cycle.

## Multi-file tasks (5 modules, ~70 functions each)

| task | daemon tok | base tok | daemon turns | base turns | daemon wall | base wall |
|---|---|---|---|---|---|---|
| mf-bounds (E112 in auth) | 283 | 2179 | 4 | 14 | 25ms | 156ms |
| mf-derive (E103 in models) | 192 | 2099 | 4 | 14 | 38ms | 191ms |
| **total** | **475** | **4278** | **8** | **28** | **63ms** | **347ms** |

**9.0x fewer tokens, 3.5x fewer turns, 5.5x faster.** The v2
bottleneck was Turn-1 `rift_map` dumping all ~70 signatures
(~500 tokens). Scoped map (`level="modules"` ≈ 60 tokens for 5
modules + one `rift_slice`) removes the O(repo) term: discovery is
now O(modules + edited symbol) independent of project size, which
is exactly the scaling property that matters at 50-800 functions.
Turns: 4 scoped calls vs 14 file-at-a-time calls.

## Python track (live; analogous tasks, smaller files — compare turns/wall, not raw tokens)

| task | tokens | turns | wall |
|---|---|---|---|
| py-bounds | 337 | 6 | 60ms |
| py-io-error (E201 analogue) | 319 | 6 | 59ms |
| py-race | 401 | 6 | 73ms |
| py-overflow | 474 | 6 | 59ms |
| py-derive | 387 | 6 | 67ms |
| py-lockorder (order asserted by test) | 244 | 6 | 71ms |
| **total** | **2162** | **36** | **389ms** |

6/6 pass. Python subprocess here is cheaper than RIFT's cold CLI
(no re-indexing), yet a daemon-class warm Python harness would need
custom tooling to match 3 turns / ~15ms — the point of comparison is
the *shape*: read-edit-test cycles vs map-patch-verified calls.

## Rust track (structural floor only — no toolchain in sandbox)

| task | floor tokens (reads+edits only) | turns (structural) |
|---|---|---|
| bounds-e112 | 148 | 6 |
| effect-e201 | 86 | 6 |
| race-e151 | 167 | 6 |
| overflow-e152 | 120 | 6 |
| derive-e103 | 109 | 6 |
| lockorder-e150 | 162 | 6 |

`command -v cargo rustc` returns empty in this sandbox (recorded in
the JSON payload), so these are **not measurements**: no compiler
diagnostics, no test output, no wall-clock. They exist to show the
structural floor of the read-edit-test loop shape (6 turns, file
reads dominated by scaffolding) against which a future live cargo
run can be compared. Do not cite them as Rust timings.

## Headlines (measured tracks only)

- All 9 RIFT tasks: daemon **2263 tokens / 37 turns / 366ms** vs
  cold baseline **8695 / 70 / 1527ms** → **3.84x fewer tokens,
  1.9x fewer turns, 4.2x faster wall**, identical 9/9 passes.
- Scoped discovery (`level="modules"` + slice) is the token lever:
  multi-file ratio jumped 2.87x → 9.0x vs eval v2, at the cost of
  one extra slice turn per task (4 turns vs v2's 3). `include_slice`
  on patch failures additionally removes re-reads after bad edits.
- Tier-2 turns the E152 class from a runtime trap discovered by
  tests into a static `E230` counterexample delivered inside the
  patch call itself.
