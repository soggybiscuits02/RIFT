# RIFT

[![CI](https://github.com/soggybiscuits02/RIFT/actions/workflows/ci.yml/badge.svg)](https://github.com/soggybiscuits02/RIFT/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

**A programming language built for AI coding agents** — tiny token footprint, instant machine-readable feedback, tiered verification, and a single binary that takes code from edit to sandboxed run to native executable. For developers and agent builders who want AI-written code that is cheap to steer and hard to break.

## Table of Contents

- [About the Project](#about-the-project)
- [Features](#features)
- [Tech Stack](#tech-stack)
- [Getting Started](#getting-started)
- [Usage](#usage)
- [Roadmap](#roadmap)
- [Contributing](#contributing)
- [License](#license)
- [Contact](#contact)

## About the Project

Coding agents waste most of their budget reading, re-reading, and debugging code through slow, human-oriented tooling: whole-file dumps, prose error messages, silent semantic drift between interpreter and binary, and tests that pass while the boundary cases are wrong.

RIFT is designed around the agent loop instead:

- **Minimal tokens:** 20 hard keywords, 2-space indentation blocks, no braces/semicolons, one canonical byte-exact format. `rift map` and `rift slice` return symbol-level context in ~60–150 tokens instead of ~15k-token file sweeps.
- **Machine-readable feedback:** diagnostics are NDJSON with exact byte spans, `have`/`need`, and machine-applicable fixes. The compiler applies safe fixes itself (`rift check --fix`), and `rift mutate` reports only the mutants your tests fail to kill.
- **Correctness you can dial up:** Tier-0 type/effect checking on every edit, Tier-1 property fuzzing with shrinking, Tier-2 SMT proofs on demand — including `@total(dec x)` termination proofs. Contracts (`req`/`ens`/`old()`) run identically on every backend.
- **One semantics, three backends:** interpreter, native (RIR → C → gcc), and WASI (zig cc) agree byte-for-byte on output and traps, so what an agent verifies is what ships.

```text
  agent ── map / slice / patch / check / test / mutate ──► rift (one binary)
                                                              │
                                   .rf source ─► lexer ─► parser ─► Tier-0 checker
                                                              │
                                          ┌─────────────────┼─────────────────┐
                                          ▼                 ▼                 ▼
                                     interpreter        native (C/gcc)    WASI (zig cc)
                                rift run / sandbox     rift build        rift build --wasm
```

Full language definition: [SPEC.md](SPEC.md). Compiler design: [ARCHITECTURE.md](ARCHITECTURE.md). Runnable examples: [`examples/`](examples/).

## Features

- **Agent-native editing** — canonical `rift fmt` (idempotent, maximises KV-cache reuse), content-addressed caching (comment-only edits are free), `rift map`/`rift slice`/`rift patch` by symbol with stale-edit guards, and NDJSON diagnostics with exact byte spans and safe fixes (`check --fix`, dev-mcp `auto_fix`).
- **Tiered verification** — Tier-0: HM-lite inference, interval/length lattice, effects (`!IO`, `!FS`, `!Unsafe`, …), `@secret` taint, `own`/`~T` ownership, lock-order (`E150`) and `par`-disjointness (`E151`) proofs at zero solver cost. Tier-1: `prop` fuzzing with delta-shrinking, bounded `verify` exploration of `par` interleavings with shrunk schedules + `race.rlog` replay. Tier-2 (opt-in): SMT via `@verify` (QF_LIA lengths/slices), `@verify(bv)` (exact 64-bit overflow), and `@total(dec x)` termination + panic-freedom — failures return counterexamples (`E221`/`E230`), never silent passes.
- **Contracts, effects, memory** — `req`/`ens`/`old()` enforced on every backend including threaded workers; explicit effect tags on every signature; Perceus ARC by default, linear `own T`, second-class `~T` views — no lifetime annotations anywhere.
- **Fast backends, locked semantics** — register-IR interpreter, native codegen with unboxed scalar specialization, arena allocation, and a `--release` profile (`-O3`, no fuel/depth metering, tail-call optimization, proof-guided check elision). Parallelism: sequential-by-default deterministic `par` (`.rlog` record/replay), `--threaded` pthreads, `Mutex[T, @lvl(N)]`, and stackless `async`/`Task[T]` polling. Measured on `bench/fib.rf` (30 × fib(22), best-of-5 incl. startup, 2026-12-29 sandbox): interpreter 10184.4ms, native 5.7ms, native `--release` 1.0ms (process-start floor), WASI/Node 37.2ms — see [bench/RESULTS.md](bench/RESULTS.md).
- **Integration batteries** — `@tool` functions export as MCP tools or OpenAI/Anthropic/JSON-Schema tools (`rift tools`); `rift dev-mcp` + warm `rift daemon` serve map/impact/slice/patch/check/test/mutate to any harness; fuel/memory/capability sandboxing; `record`/`replay`; `extern fn` FFI behind `!Unsafe` with `rift bindgen` from C headers; `@derive(Eq, Hash, Json, Cli)`; `import-py`/`import-ts` scaffolding; single-file shebang scripting. Agent eval (9 scripted tasks): warm daemon vs cold baseline — same passes, **3.84× fewer tokens, 1.9× fewer turns, 4.2× faster wall** ([bench/AGENT_EVAL.md](bench/AGENT_EVAL.md)).
- **Explicit v0.1 limits** — native/WASI subset fails loudly with `E300` instead of drifting; Tier-2 covers the modelled subset (loops/user calls downgrade to `unsupported`); `@total` is direct-recursion only; `async` and branching contract expressions stay interpreter-enforced; `--release` drops fuel/depth traps by design. The full list is SPEC.md §10 — no silent degradation anywhere.

## Tech Stack

- **Language/toolchain:** Python ≥ 3.9, standard library only (zero runtime dependencies)
- **Compiler pipeline:** hand-written lexer/parser → Tier-0 checker → register IR (RIR) → interpreter / C codegen
- **Backends:** native via gcc/cc/clang; WASI via `zig cc` (`ziglang` pip package) run under Node
- **Verification:** Tier-1 fuzzing in-process; Tier-2 SMT via z3/bitwuzla/cvc5 binary or the `z3-solver` pip package (`import z3` fallback)
- **Agent interfaces:** MCP over stdio, warm daemon over a local socket, NDJSON diagnostics, OpenAI/Anthropic tool export
- **Testing:** `unittest` suites (143 tests), cross-backend parity tests, and a committed golden corpus (`tests/golden/`) that pins lexer/format/AST/diagnostic output byte-for-byte for the future Rust port

No frontend, database, or network services required.

## Getting Started

### Prerequisites

- **Python 3.9+** — the whole toolchain is stdlib-only Python.
- Optional, detected at runtime:

| Tool | Enables | Get it |
|---|---|---|
| `gcc` / `cc` / `clang` | native backend (`rift build`, `--native`, `--threaded`) | your package manager |
| `zig` | WASI builds (`--wasm`) | `pip install ziglang` |
| `node` | running WASI modules | nodejs.org |
| `z3` / `bitwuzla` / `cvc5`, or `z3-solver` | Tier-2 proofs (`check --prove`, `@total`) | solver binary, or `pip install z3-solver` |

### Installation

```sh
git clone https://github.com/soggybiscuits02/RIFT.git
cd RIFT
./install.sh                 # user install into ~/.local/bin
./install.sh --venv .venv    # isolated venv (recommended for dev)
./install.sh --system        # into the selected Python (CI/containers)
# or manually:
pip install .                # or: python3 -m venv .venv && .venv/bin/pip install .
```

No install at all also works: the `./rift` launcher runs straight from a checkout.

### Configure environment variables

None required — RIFT is zero-config, with no `.env` file and no secrets. Optional knobs:

- `RIFT_AGENT=1` — NDJSON agent diagnostics on every command (same as `--agent`).
- `PYTHON=/path/to/python3` — choose the interpreter for `./install.sh`.

### Start the application

```sh
rift spec --compact     # smoke check: the 1-file agent spec prints, install works
rift init myapp         # scaffold main.rf + rift.rf
cd myapp
rift run main.rf        # 55 / hello from RIFT
rift test main.rf       # check + inline tests
```

## Usage

Create a program — tests live next to the code that owns them:

```rift
fn fib(n: u64) -> u64:
  if n < 2:
    ret n
  ret fib(n - 1) + fib(n - 2)

fn main() !IO:
  print(fib(10))
  print("hello from RIFT")

test "fib(10) == 55":
  assert fib(10) == 55
```

```sh
rift run main.rf                 # interpret
rift build -o app main.rf        # native binary (gcc)
rift build --release -o app main.rf   # -O3, no metering, TCO, proof elision
rift build --wasm -o app main.rf      # WASI module (.wasm)
rift sandbox --fuel=1000000 main.rf   # fuel/mem/capability-capped execution
```

Get machine-readable feedback, let the compiler apply safe fixes, and opt into proofs:

```sh
rift check main.rf --agent       # NDJSON diagnostics with exact spans + fixes
rift check main.rf --fix         # apply safe E201 effect-tag fixes, then re-check
rift check main.rf --prove       # Tier-2 SMT obligations (@verify / @total)
rift mutate fib main.rf          # report surviving mutants (untested boundaries)
```

Termination and panic-freedom, proved:

```rift
@total(dec n)
fn countdown(n: u64) -> u64:
  if n == 0:
    ret 0
  ret countdown(n - 1)
```

Work with an agent harness — symbol-level context, verified patches, tool export:

```sh
rift map .                       # whole-project signature skeleton (~60 tokens)
rift slice fib main.rf           # minimal self-contained context for one symbol
rift impact fib main.rf          # callers + affected tests for a symbol
rift tools --format=openai main.rf   # @tool fns as OpenAI tools (also: anthropic, jsonschema, mcp)
rift dev-mcp .                   # serve rift_map/slice/patch/check/test/mutate over MCP stdio
rift daemon /tmp/rift.sock .     # same tools, warm socket (~1ms/call)
```

Export your own RIFT functions as tools for any agent SDK:

```rift
@tool
pub fn add(a: i64, b: i64) -> i64:
  ret a + b
```

Bring in existing C libraries, and script with a shebang:

```sh
rift bindgen sqlite3.h -o sqlite.rf          # C header -> extern fn decls
rift build --link sqlite3 app.rf             # link libsqlite3 into the binary
```

```rift
#!/usr/bin/env rift run
fn main() !IO:
  print("single-file script")
```

More examples (contracts, derives, `par`, async, FFI): [`examples/`](examples/). Every command: `rift <cmd> --help`. Agent cheat-sheet: `rift spec --compact`.

## Roadmap

- [x] v0.1 language, interpreter, and single-binary CLI
- [x] Native + WASI backends with locked cross-backend semantics
- [x] Scalar specialization, arena allocator, `--release` profile with TCO + proof elision
- [x] Native `req`/`ens`/`old()` contracts and golden-corpus oracle
- [x] Tier-2 `@verify` / `@verify(bv)` / `@total(dec x)` on the modelled subset
- [x] `extern fn` FFI, `rift bindgen`, threaded `par`, mutation testing, multi-format tool export
- [x] Rust port crate-by-crate (M0–M4 + mutate + prover in [RUST_PORT.md](RUST_PORT.md)), gated on the golden oracle
- [ ] Live-LLM agent eval harness (Track 3)
- [ ] Unboxed slice/struct specialization for vectorizable hot loops
- [ ] Full SMT: loop invariants, interprocedural summaries, array contents, mutual `@total`
- [ ] Capability stdlib batteries (`db`, `proc`, `env`, `regex`) behind effect tags
- [ ] Broader native contract coverage (branching expressions, async fns)

Design and sequencing detail: [ARCHITECTURE.md](ARCHITECTURE.md).

## Contributing

Contributions are welcome. The rules that matter most: backend parity is non-negotiable (interp/native/WASI must agree, traps included), nothing may degrade silently, and numbers must be measured — not asserted. The full engineering handbook for agents and humans is [AGENTS.md](AGENTS.md).

1. Fork the repository.
2. Create a feature branch (`git checkout -b feature/amazing-feature`).
3. Make your change; add tests next to the behaviour you touched.
4. Run the checks:

   ```sh
   python3 -m unittest discover -s tests   # 143 tests, ~12s
   python3 tests/export_golden.py --check  # golden oracle freshness
   python3 bench/bench.py                  # only if you changed performance claims
   ```

5. Commit (`git commit -m 'Add some amazing feature'`), push, and open a Pull Request.

Found a bug? Open an issue with the `.rf` file, the command you ran, and the NDJSON output (`--agent`) — that is usually enough to reproduce.

## License

Distributed under the MIT License. See [LICENSE](LICENSE) for more information.

## Contact

- Project: [github.com/soggybiscuits02/RIFT](https://github.com/soggybiscuits02/RIFT)
- Issues and feature requests: [github.com/soggybiscuits02/RIFT/issues](https://github.com/soggybiscuits02/RIFT/issues)
- Security reports: please avoid public issues; open a private security advisory on the repository instead.
