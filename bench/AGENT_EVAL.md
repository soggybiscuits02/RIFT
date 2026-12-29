# Agent eval v2: daemon vs cold baseline vs Python (live) vs Rust (structural)

Same scripted competent-editor strategy on every track (gather context
-> apply a plausible first edit -> verify -> fix -> verify green);
only the tooling differs. Agents are scripted, so this isolates the
*tooling* differential (context size, verify placement, process
model), not LLM capability. Drop a real model into
`bench/agent_eval.py` by replacing the agents' tool calls with LLM
turns; the task set, meter, and goal checks stay the same.

Tracks:

- **rift-daemon** — one warm `rift daemon` process for the whole eval.
  `rift_map` once per project, then `rift_patch` with
  `verify_mode="test"` (Tier-0 check + write + test run in ONE socket
  call) and `include_slice=true` (a failed patch returns diagnostics
  AND the symbol's current slice inline — no extra slice turn). The
  Tier-2 task uses `verify_mode="prove"`: the wrong edit is refuted
  statically (E230 counterexample), no test cycle needed to find the
  bug. Per-call latency ~1-15ms warm.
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
Raw data: `bench/agent_eval_results.json`
(`python3 bench/agent_eval.py --json out.json`; `--quick` skips the
Python/Rust tracks). Tier-2 prove needs a solver (z3 binary or the
Python `z3` package); absent one, the daemon Tier-2 task reports
solver-missing honestly instead of passing.

## Single-file tasks (6)

| task | daemon tok | base tok | daemon turns | base turns | daemon wall | base wall |
|---|---|---|---|---|---|---|
| bounds-e112 | 341 | 631 | 3 | 6 | 16ms | 153ms |
| effect-e201 | 270 | 550 | 3 | 6 | 11ms | 152ms |
| race-e151 | 348 | 719 | 3 | 6 | 14ms | 133ms |
| overflow-e152 | 275 | 596 | 3 | 6 | 33ms | 188ms |
| derive-e103 | 294 | 590 | 3 | 6 | 15ms | 183ms |
| lockorder-e150 | 384 | 684 | 3 | 6 | 14ms | 144ms |
| **total** | **1912** | **3770** | **18** | **36** | **103ms** | **952ms** |

**1.97x fewer tokens, 2.0x fewer turns, 9.2x faster wall** — same
6/6 passes. The wall gap is the subprocess tax (Python interpreter +
re-index per CLI call) eliminated by the warm daemon; the token gap
is map+slice vs twice reading the whole file.

## Tier-2 task (tier2-bv-satadd, `@verify(bv)` + `old()`-style ens)

| track | tokens | turns | wall | how the bug is found |
|---|---|---|---|---|
| rift-daemon | 486 | 4 | 115ms | statically: E230 overflow counterexample in the patch response |
| rift-baseline | 648 | 6 | 154ms | runtime test trap (E171/E152 class) after landing the bad edit |

The daemon agent never runs the wrong code: `verify_mode="prove"`
refutes `ret a + b` with the exact wrapping counterexample and
proves the saturation guard correct before a single test executes
(one confirmation test turn at the end). Baseline pays the classic
edit->test->trap->edit cycle.

## Multi-file tasks (5 modules, ~70 functions each)

| task | daemon tok | base tok | daemon turns | base turns | daemon wall | base wall |
|---|---|---|---|---|---|---|
| mf-bounds (E112 in auth) | 792 | 2179 | 3 | 14 | 23ms | 170ms |
| mf-derive (E103 in models) | 698 | 2099 | 3 | 14 | 27ms | 142ms |
| **total** | **1490** | **4278** | **6** | **28** | **50ms** | **312ms** |

**2.87x fewer tokens, 4.7x fewer turns, 6.2x faster.** Why "only"
2.87x and not 10x? The baseline reads ~700-char synthetic files
twice; the daemon's one `rift_map` over ~70 signatures costs ~500
tokens and dominates its budget. The ratio is structural:
map cost grows with *signatures* while reads grow with *bytes*, so
the gap widens with real (denser, larger) files and deeper projects
— but on these synthetic modules 2.87x is the honest number.
Turns show the sharper effect: 3 project-wide calls vs 14
file-at-a-time calls.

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

- All 9 RIFT tasks: daemon **3888 tokens / 28 turns / 267ms** vs
  cold baseline **8696 / 70 / 1419ms** → **2.24x fewer tokens,
  2.5x fewer turns, 5.3x faster wall**, identical 9/9 passes.
- The extra slice micro-turn from eval v1 is gone: 3 turns per task
  (map, patch, patch) via `include_slice` on failure responses.
- Tier-2 turns the E152 class from a runtime trap discovered by
  tests into a static `E230` counterexample delivered inside the
  patch call itself.
