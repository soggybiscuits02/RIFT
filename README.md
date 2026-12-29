# RIFT

[![CI](https://github.com/soggybiscuits02/RIFT/actions/workflows/ci.yml/badge.svg)](https://github.com/soggybiscuits02/RIFT/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

**A programming language optimized for AI coding agents** — minimal
tokens, instant feedback, explicit effects and contracts, tiered
verification, and one binary for the whole lifecycle.

```rift
use std/{fs, json}

type User:
  id: u64
  name: str
  role: enum[Admin, Member, Guest]

fn load_admin(path: str) -> User? !FS:
  req path.len() > 0
  let raw = fs.read(path)?
  let u = json.decode[User](raw)?
  match u.role:
    Admin -> Some(u)
    _ -> None

test "admins only":
  with FS.mock({"/u.json": """{"id":1,"name":"ada","role":"Admin"}"""}):
    assert load_admin("/u.json")!.name == "ada"
```

Full language definition: [SPEC.md](SPEC.md). Compiler design:
[ARCHITECTURE.md](ARCHITECTURE.md). Examples: [`examples/`](examples/).

## Installation

Requirements: **Python ≥ 3.9** (zero runtime dependencies — stdlib
only). Optional tooling, detected at runtime:

| Tool | Enables | Get it |
|---|---|---|
| `gcc`/`cc`/`clang` | native backend (`rift build`, `--native`) | your package manager |
| `zig` | WASI builds (`--wasm`) | `pip install ziglang` |
| `node` | running WASI modules | nodejs.org |
| `z3`/`bitwuzla`/`cvc5` or `z3-solver` pip pkg | Tier-2 `prove` | solver binary or `import z3` fallback |

```sh
git clone https://github.com/soggybiscuits02/RIFT.git
cd RIFT
./install.sh                 # user install into ~/.local/bin
./install.sh --venv .venv    # isolated venv (recommended for dev)
./install.sh --system        # into the selected Python (CI/containers)
# or manually:
pip install .                # or: python3 -m venv .venv && .venv/bin/pip install .
```

No install at all also works — the `./rift` launcher runs straight
from a checkout (see Quickstart). Verify with `rift spec --compact`.

## Quickstart (zero setup — Python 3.9+ stdlib only)

```sh
./rift init myapp          # scaffold main.rf + rift.rf
cd myapp
../rift run main.rf        # 55 / hello from RIFT
../rift test main.rf       # inline tests
../rift check main.rf --agent   # NDJSON diagnostics for agents
../rift map .              # whole-project signature skeleton (~60 tokens)
../rift slice fib main.rf  # minimal self-contained context buffer
../rift spec --compact     # the 1-file RIFT spec for an agent's prompt
pip install .              # or install the `rift` console script
```

## Why RIFT wins for agents

1. **Token cost.** 20 hard keywords + a few contextual ones
   (`where/own/verify/old/extern/async/par`), 2-space
   indentation blocks, no semicolons/braces. One canonical byte-exact
   format (`rift fmt` is idempotent) maximises KV-cache reuse.
   `rift map`/`rift slice` replace `grep`+`cat` sweeps (~60–150
   tokens instead of ~15k). `par [...]` + `Mutex[T, @lvl(N)]` add Tier-0
   lock-order (`E150`) and disjointness (`E151`) proofs at zero solver cost,
   and `verify` explores scheduler interleavings — failures come back with a
   shrunk schedule + `race.rlog` that `rift replay` reproduces deterministically.
   `async fn` lowers to a stackless poll state machine (`Task[T]`, `.poll()`,
   statement-position `await`) with identical semantics on every backend.
   `@derive(Eq, Hash, Json, Cli)` collapses
   per-type boilerplate (equality, hashing, JSON/CLI codecs) to one
   line, lowered deterministically from the struct definition.
2. **Speed of feedback.** Content-addressed caching (comment edits
   are free), coalesced fuel ticks, Tier-0 checking in linear time
   with no solver. `rift check` ~3ms, tests ~2ms on the examples.
3. **Adaptability.** Scripting (`rift eval`, single files) to
   services to sandboxed tools: `rift sandbox --fuel=N --mem=M`,
   `@tool` → MCP servers (or `rift dev-mcp` exposes map/slice/
   verified-patch/check/test to *any* harness), `record`/`replay`
   `.rlog` traces,
   `import-py`/`import-ts` scaffolding, and `extern fn` FFI
   (`!Unsafe`-gated, `--link-obj`/`--link`, `rift bindgen` from C
   headers) — all in the one binary.
   Head-to-head (scripted editors, 9 tasks): same passes, **3.84x
   fewer tokens / 1.9x fewer turns / 4.2x faster wall** via the warm
   daemon with scoped map (multi-file: 9.0x tokens)
   (`bench/AGENT_EVAL.md`).
4. **Correctness by tiers.** Tier-0 interval/effect/taint checking
   (`E112` unproven bounds, `E201` missing effect, `E210` secret
   leak), Tier-1 shrinking prop-fuzz + bounded `verify`, Tier-2
   opt-in SMT for `@verify` (QF_LIA lengths/slices, `@verify(bv)`
   exact 64-bit overflow proofs, `E230` counterexamples);
   `req`/`ens`/`old()` contracts are enforced identically on every
   backend, including threaded workers. No `'a`
   lifetimes: Perceus
   ARC by default, `own T` linear, `~T` second-class views.
5. **Self-healing diagnostics.** `--agent` NDJSON with exact spans,
   have/need, and machine-applicable fixes; structured test
   failures with captured bindings and minimal counterexamples.

## Versus Rattle / Blood / Rust (honest v0.1 status)

| Domain | RIFT v0.1 |
|---|---|
| Agent token economics | **Leads**: canonical form, `map`/`slice`/`patch`, NDJSON fixes — none of the three ship these |
| Agent execution harness | **Leads**: `@tool` MCP, fuel/mem sandbox, `.rlog` replay built in |
| Verification | Tier-0/1 working today; Tier-2 SMT opt-in (linear subset). Rattle's full proofs and Blood's model checker remain ahead on assurance depth |
| Systems speed | Native (RIR -> C -> gcc) and WASI (zig cc) backends with locked cross-backend semantics and scalar-specialized codegen; bench/fib.rf best-of-5 incl. startup (2026-12-29 sandbox): interpreter 10993.8ms, native 5.6ms, WASI/Node 38.0ms (raw C ≈2ms). Rust/Blood still lead on raw native speed — see [BENCHMARKS.md](BENCHMARKS.md) for methodology + reproduction |
| Feedback latency | ~3ms check / ~2ms test measured; content cache hits on unchanged items |

See SPEC.md §10 for the explicit v0.1 limitations list.

## CLI

`rift init check run build test sandbox fmt map impact slice patch
bindgen record replay mcp dev-mcp daemon spec eval migrate
import-py import-ts` — run
`./rift spec --compact` for the agent-cheat-sheet, or
`./rift <cmd> --help`.

## Development

```sh
python3 -m unittest discover -s tests   # 125 tests, ~10s
python3 tests/export_golden.py --check  # golden oracle freshness (Track-2)
python3 bench/bench.py                  # regenerate bench/RESULTS.md
```

Layout: `src/rift/` (lexer, parser, checker, RIR, interpreter,
runtime, store, fuzz, prove, mcp, devmcp, bindgen, ast_projection,
cli), `examples/`, `tests/` (+ `tests/golden/` oracle), `bench/`.
Engineering handbook for contributors and agents: [AGENTS.md](AGENTS.md).
The Rust crate mapping and roadmap are in
[ARCHITECTURE.md](ARCHITECTURE.md) / [RUST_PORT.md](RUST_PORT.md).

## License

MIT — see [LICENSE](LICENSE). Contributing:
[CONTRIBUTING.md](CONTRIBUTING.md) ·
[AGENTS.md](AGENTS.md) (engineering handbook) ·
[SECURITY.md](SECURITY.md) (reporting + security model) ·
[CHANGELOG.md](CHANGELOG.md).
