# Agent eval: RIFT tooling vs raw file editing

Same scripted competent-editor strategy on both sides (gather context ->
apply a plausible first edit -> run tests -> fix -> retest) on 6 tasks,
each in a module with ~16 unrelated functions (realistic file size).
Only the tooling differs:

- **RIFT**: `rift_map` + `rift_slice` for context, `rift_patch` with
  Tier-0 `--verify` (a broken first edit is rejected in memory with an
  NDJSON diagnosis; the file on disk is never corrupted), `rift_test`
  in `--agent` mode (compact NDJSON). Exposed to any harness via
  `rift dev-mcp`.
- **Baseline**: read the whole file, blind text edit, human-mode test
  output. The plausible-but-wrong first edit lands on disk and costs a
  full extra read/edit/test cycle.

Tokens = ceil(chars/4) of everything crossing the agent context
(reads, slices, diagnoses, test output, text written). Turns = tool
calls. Wall includes the real `rift test` subprocesses (identical on
both sides, so it mostly cancels). The agents are scripted, so this
isolates the *tooling* differential (context size + verify), not LLM
capability; drop a real model into `bench/agent_eval.py` by replacing
the agents' tool calls with LLM turns. Raw data:
`bench/agent_eval_results.json` (`python3 bench/agent_eval.py --json`).

| task | rift tokens | base tokens | rift turns | base turns | rift wall | base wall |
|---|---|---|---|---|---|---|
| bounds-e112 | 415 | 631 | 7 | 6 | 206ms | 204ms |
| effect-e201 | 328 | 550 | 7 | 6 | 231ms | 201ms |
| race-e151 | 428 | 719 | 7 | 6 | 196ms | 188ms |
| overflow-e152 | 277 | 596 | 7 | 6 | 225ms | 278ms |
| derive-e103 | 382 | 590 | 7 | 6 | 243ms | 208ms |
| lockorder-e150 | 497 | 684 | 7 | 6 | 251ms | 196ms |
| **total** | **2327** | **3770** | **42** | **36** | **1351ms** | **1275ms** |

Both strategies pass 6/6 eventually (scripted editors). Headline
differentials:

- **1.62x fewer tokens** for RIFT (map+slice vs whole-file reads,
  twice; NDJSON diagnoses vs human test output). The gap grows with
  file/project size: map/slice cost is O(signature + symbol), reads
  are O(file).
- **+1 micro-turn per task** (7 vs 6): the extra slice buys the token
  saving; in exchange, `patch --verify` rejects the Tier-0-invalid
  first edit in-memory (~77 chars of NDJSON) instead of landing it
  and burning a full edit+test cycle to discover the same fact.
- Wall-clock is a wash at this scale (dominated by the identical
  `rift test` subprocess on both sides); with a warm `rift dev-mcp`
  process the per-op latency is ~1-3ms (no interpreter respawn).

Tasks cover the failure classes agents actually hit: bounds proofs
(E112), missing effects (E201), par races (E151), lock-order
inversion (E150), missing derives (E103), and a runtime-only overflow
(E152) where verify cannot help and both sides pay one test cycle —
the honest control case.
