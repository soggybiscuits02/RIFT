# LLM eval: live-model pass@1 of RIFT tooling (`bench/comparisons/llm_eval.py`)

Measures a **real LLM** (not the scripted editor in `agent_eval.py`)
solving RIFT tasks through four tool tracks, with hidden grading and
a token/latency ledger. Fully exercisable offline first:

```sh
python3 bench/comparisons/llm_eval.py --self-test   # 35 checks, no key, no network
```

## Tracks

| track | tooling the model gets |
|---|---|
| `rift-devmcp` | Rust `dev-mcp` stdio server (`rift_map/slice/check/patch/test/impact`) + `read_file`/`write_file`/`run` |
| `rift-raw` | Rust CLI via `run` (`rift check --agent`, `rift test --agent`, ...) + read/write |
| `python` | read/write/`run` vs `python3 -m unittest` (analogue tasks) |
| `rust` | read/write/`run` vs single-file `rustc --test` (analogue tasks) |

The RIFT system prompt is the shipped `rift spec --compact` text —
exactly what a production agent receives — sent with Anthropic
prompt caching so cache-read tokens show up in the ledger.

## Tasks (6)

Generate-from-scratch: `gen-sumlist`, `gen-wordcount`.
Fix-the-broken-project: `fix-bounds` (E112), `fix-effect` (E201),
`fix-lockorder` (E150), `fix-mutex` (E154, RIFT tracks only).
Python/Rust payloads are honest analogues (e.g. bounds → empty-input
contract); unsupported combinations are skipped, never faked.

## Metrics

Per run: `solved` (hidden suite green within `--max-turns`),
`first_try` (solved with zero failed verifications — the pass@1
analogue for repair-loop agents), `repairs`, `turns`,
`api_ms` vs `toolchain_ms` (model time vs tool time, separated),
tokens: real API usage when live (`api_input/output`,
`cache_read`, `cache_creation`), else the chars/4 proxy from
`agent_eval.py`.

**Hidden grading** runs on a copy of the agent's final files with
an unseen suite (edge cases + mutant-killers: plausible wrong fixes
that pass the visible tests, e.g. a hardcoded wordcount). Agent
tampering with visible tests cannot affect the grade.

## Self-test (offline)

Deterministic scripted-oracle trajectories through every track and
generator (competent, flawed-then-repair, and mutant agents), fake
Anthropic/OpenAI transports verifying tool-call parsing and
cache-token ledger fields, key guards, and ledger-shape assertions:
35/35 checks. The mutant oracle must be killed by hidden grading;
flawed oracles must show `repairs >= 1` and `first_try == false`.

## Live runs

```sh
export ANTHROPIC_API_KEY=...   # or OPENAI_API_KEY
python3 bench/comparisons/llm_eval.py --live --provider anthropic \
    --model claude-sonnet-4-5 --track rift-devmcp,rift-raw \
    --out bench/llm_eval_results.json
```

Without a key, live mode exits 2 with instructions — run
`--self-test` first. Raw per-run records land in the JSON output
(`tracks.<name>.tasks[]` + `summary` with `pass_at_1`).
