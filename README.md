# RIFT

[![CI](https://github.com/soggybiscuits02/RIFT/actions/workflows/ci.yml/badge.svg)](https://github.com/soggybiscuits02/RIFT/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Version](https://img.shields.io/github/v/tag/soggybiscuits02/RIFT?label=version)](https://github.com/soggybiscuits02/RIFT/releases/tag/v0.5)

**A programming language built for AI coding agents** — tiny token footprint, instant machine-readable feedback, tiered verification, and a single binary that takes code from edit to sandboxed run to native executable. For developers and agent builders who want AI-written code that is cheap to steer and hard to break.

## Table of Contents

- [About the Project](#about-the-project)
- [Features](#features)
- [Tech Stack](#tech-stack)
- [Getting Started](#getting-started)
- [Usage](#usage)
- [Integrating into your harness](#integrating-into-your-harness)
- [Roadmap](#roadmap)
- [Contributing](#contributing)
- [License](#license)
- [Contact](#contact)

## About the Project

Coding agents waste most of their budget reading, re-reading, and debugging code through slow, human-oriented tooling: whole-file dumps, prose error messages, silent semantic drift between interpreter and binary, and tests that pass while the boundary cases are wrong.

RIFT is designed around the agent loop instead:

- **Minimal tokens:** 20 hard keywords, 2-space indentation blocks, no braces/semicolons, one canonical byte-exact format. `rift map` and `rift slice` return symbol-level context in ~60–150 tokens instead of ~15k-token file sweeps.
- **Machine-readable feedback:** diagnostics are NDJSON with exact byte spans, `have`/`need`, machine-applicable fixes, and did-you-mean candidates — including typed holes (`???`, E183) that name the expected type and the in-scope completions. The compiler applies safe fixes itself (`rift check --fix`), and `rift mutate` reports only the mutants your tests fail to kill.
- **Correctness you can dial up:** Tier-0 type/effect checking on every edit, Tier-1 property fuzzing with shrinking, Tier-2 SMT proofs on demand — including `@total(dec x)` termination proofs and `@equiv` differential equivalence between function versions. Contracts (`req`/`ens`/`old()`) run identically on every backend.
- **One semantics, every backend:** the Python reference checker/interpreter and the zero-dependency Rust port (shipped as one static binary) agree byte-for-byte — as do interpreter, native (RIR → C → gcc), and WASI (zig cc) execution. What an agent verifies is what ships.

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

Full language definition: [SPEC.md](SPEC.md). Compiler design: [ARCHITECTURE.md](ARCHITECTURE.md). Runnable examples: [`examples/`](examples/). Agent-oriented docs (guide + reference + cheatsheet): [`docs/`](docs/README.md).

## Agent-loop receipts — speed · size · RAM

The edit→check→test→verify cycle, measured end-to-end on one CI runner in one run, sanity-verified (protocol + raw JSON: [bench/AGENT_LOOP.md](bench/AGENT_LOOP.md)):

| Lane | one cycle | 100 cycles |
|---|---|---|
| **RIFT binary + auto-daemon** | **8.8 ms** (2 checks + 2 test runs) | **~0.9 s** |
| Blood wasm check-only (same run) | 237 ms (checks only) | ~24 s |

Cold check (fresh process, ~10k lines): RIFT ~66 ms vs Blood native cold-store ~576 ms (~9×) — the like-for-like native comparison. Blood's native warm-store check is ~10 ms per invocation (spawn) vs RIFT's persistent daemon (~1.6 ms warm). Wasm-tier figures (Blood wasm warm check ~412 ms, loaded RSS 522 MiB vs RIFT daemon 5.9 MiB) are recorded in the receipts, labelled by tier, and deliberately not headlined: daemons vs VMs in a browser are not the contest. Footprint: 6.65 MB static binary (hello native binary 21,536 bytes) vs 39.8 MB wasm package / 150 MB native tarball; compiled outputs ~26 KB vs Blood's 106–125 KB. Every number labelled by lane and host in the receipts — including lanes where Blood is ahead (compiled Map; fib interpreter warm; compiled vec_sum now at parity via automatic unboxing, 17 ms vs 11 ms same-runner). This loop is the product: agents get ~10 ms iteration with machine-checked correctness on every edit.

## Features

- **Agent-native editing** — canonical `rift fmt` (idempotent, maximises KV-cache reuse), content-addressed caching (comment-only edits are free), `rift map`/`rift slice`/`rift patch` by symbol with stale-edit guards, atomic multi-symbol transactions (`rift_tx`: verify the whole program in memory, write all files or none), spec locking (`--lock-spec` refuses edits that weaken locked contracts, E092), and a warm auto-daemon behind `rift check` (~2 ms round-trips). NDJSON diagnostics carry exact byte spans, did-you-mean candidates, and safe fixes (`check --fix`, dev-mcp `auto_fix`).
- **Tiered verification** — Tier-0: HM-lite inference, interval/length lattice, effects (`!IO`, `!FS`, `!Unsafe`, …), `@secret` taint, `own`/`~T` ownership, lock-order (`E150`) and `par`-disjointness (`E151`) proofs at zero solver cost. Tier-1: `prop` fuzzing with delta-shrinking, bounded `verify` exploration of `par` interleavings with shrunk schedules + `race.rlog` replay. Tier-2 (opt-in): SMT via `@verify` (QF_LIA lengths/slices), `@verify(bv)` (exact 64-bit overflow), `@total(dec x)` termination + panic-freedom, and `@equiv(ref)` value-equivalence to a reference fn — with compositional callee summaries and a fuzz fallback when the solver answers `unknown` (`E232`, never a silent pass). Failures return counterexamples (`E221`/`E230`).
- **Contracts, effects, memory** — `req`/`ens`/`old()` enforced on every backend including threaded workers; explicit effect tags on every signature, with typed error channels (`!Err(T)` pins a `Result[_, T]` payload, E202); Perceus ARC by default, linear `own T`, second-class `~T` views — no lifetime annotations anywhere.
- **Expressive core** — payload match patterns (`Ok(v)`, `Err(e)`, `Some(x)`; E110 exhaustiveness, E111 pattern/type fit), first-class functions (`fn(T...) -> R` annotations, named fns as values, callable fn-typed struct fields), `Map`/`Set` with hashable-key checking (E188), qualified enum variants (`Color.Red`), and dialect tolerance: Python-accented RIFT (`def`/`True`/`None`-style slips) loads and canonicalizes with warnings instead of hard errors.
- **Std battery + rename refactor (v0.5, Rust binary)** — `std/regex` (PikeVM, leftmost-first, ReDoS-safe; `find`/`find_all` return `Match` structs with byte spans and capture groups), `std/proc` (`proc.run(cmd, args) !Proc -> ProcOut`, direct execvp with no shell, gated by `--allow proc[:binary,...]` grants — denied is `E903`, never implicit), and `std/db` (parameterized SQLite queries returning a `DbVal` payload enum `Null|Int|Float|Text`; `rift build` auto-links system sqlite3), each with `*.mock` scopes for hermetic tests. Renames are whole-program and verified: `rift refactor rename <sym> <new>` (and the dev-mcp `rift_refactor` tool) rewrites the declaration + all references, re-checks everything, and rolls back on any failure. v0.5.1 adds `@derive(Sql)` CRUD generation over `std/db`, `inv` loop invariants for Tier-2 (`check --prove`), Tier-0 `E154` for `Mutex.get/.set` without the lock held (use `m.with_lock(|v| ...)`), expanded dialect auto-fix (`nil`, `=>`, trailing `;`), and `rift_refactor` ops `add_param`/`change_ret`. The Python engine stays frozen at v0.4; the two toolchains remain byte-identical on every shared surface (SPEC.md §11).
- **Fast backends, locked semantics** — register-IR interpreter, native codegen with unboxed scalar specialization, arena allocation, a content-addressed native build cache, `--emit-c` for byte-identical C source from either engine, and a `--release` profile (`-O3`, no fuel/depth metering, tail-call optimization, proof-guided check elision). Two complete toolchains ship: the Python reference (zero dependencies) and a static Rust binary (`scripts/build-rift.sh`, ~6 MB, no interpreter startup); `build --zipapp` packages the Python toolchain into a single self-contained executable. Parallelism: sequential-by-default deterministic `par` (`.rlog` record/replay), `--threaded` pthreads, `Mutex[T, @lvl(N)]`, and stackless `async`/`Task[T]` polling. Measured on `bench/fib.rf` (30 × fib(22), best-of-5 incl. startup, 2026-12-29 sandbox): interpreter 10184.4ms, native 5.7ms, native `--release` 1.0ms (process-start floor), WASI/Node 37.2ms — see [bench/RESULTS.md](bench/RESULTS.md).
- **Integration batteries** — `@tool` functions export as MCP tools or OpenAI/Anthropic/JSON-Schema tools (`rift tools`); `rift dev-mcp` + warm `rift daemon` serve map/impact/slice/patch/check/test/mutate to any harness; fuel/memory/capability sandboxing; `record`/`replay`; `extern fn` FFI behind `!Unsafe` with `rift bindgen` from C headers; `@derive(Eq, Hash, Json, Cli)`; `import-py`/`import-ts` scaffolding; single-file shebang scripting. Agent eval (9 scripted tasks): warm daemon vs cold baseline — same passes, **3.84× fewer tokens, 1.9× fewer turns, 4.2× faster wall** ([bench/AGENT_EVAL.md](bench/AGENT_EVAL.md)).
- **Explicit limits** — native/WASI subset fails loudly with `E300` instead of drifting; Tier-2 covers the modelled subset (loops and unmodelled constructs downgrade to `unsupported`); `@total` is direct-recursion only; `async` and branching contract expressions stay interpreter-enforced; `--release` drops fuel/depth traps by design. The full list is SPEC.md §10 — no silent degradation anywhere.

## Tech Stack

- **Two implementations, one semantics:** Python ≥ 3.9 reference toolchain (standard library only, zero runtime dependencies) and a complete std-only Rust port (zero external crates) shipped as a single static binary — byte-identical CLI output, C codegen, and diagnostics. See [RUST_PORT.md](RUST_PORT.md).
- **Compiler pipeline (both engines):** hand-written lexer/parser → Tier-0 checker → register IR (RIR) → interpreter / C codegen
- **Backends:** native via gcc/cc/clang; WASI via `zig cc` (`ziglang` pip package) run under Node
- **Verification:** Tier-1 fuzzing in-process; Tier-2 SMT via z3/bitwuzla/cvc5 binary or the `z3-solver` pip package (`import z3` fallback; the Rust binary dlopens the same libz3)
- **Agent interfaces:** MCP over stdio, warm daemon over a local socket, NDJSON diagnostics, OpenAI/Anthropic tool export
- **Testing:** 234 Python `unittest` cases, `cargo test` for the Rust workspace, cross-backend parity tests (Python interp ≡ Rust interp ≡ native ≡ WASI), and a committed golden corpus (`tests/golden/`) pinning lexer/format/AST/diagnostic output byte-for-byte for both engines

No database or network services required.

## Getting Started

### Prerequisites

- **Python 3.9+** (reference toolchain, stdlib-only) **or Rust 1.88+** (static binary; see Installation). `./scripts/install-rust.sh` fetches a pinned toolchain when none is installed.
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
```

**Option A — single static binary (no Python required):**

```sh
./scripts/install-rust.sh    # pinned Rust 1.88.0 toolchain (skip if cargo exists)
./scripts/build-rift.sh      # static glibc binary -> target/release/rift
cp target/release/rift ~/.local/bin/   # put it on PATH as `rift`
rift --version               # rift 0.5.1
```

**Option B — Python reference toolchain:**

```sh
./install.sh                 # user install into ~/.local/bin
./install.sh --venv .venv    # isolated venv (recommended for dev)
./install.sh --system        # into the selected Python (CI/containers)
# or manually:
pip install .                # or: python3 -m venv .venv && .venv/bin/pip install .
```

No install at all also works: the `./rift` launcher runs straight from a checkout. `rift build --zipapp -o rift-app app.rf` packages the Python toolchain plus your program into one self-contained executable.

### Configure environment variables

None required — RIFT is zero-config, with no `.env` file and no secrets. Optional knobs:

- `RIFT_AGENT=1` — NDJSON agent diagnostics on every command (same as `--agent`).
- `RIFT_NO_DAEMON=1` — disable the auto-spawned warm `rift daemon` behind `check`.
- `RIFT_LOCK_SPEC=1` — refuse edits that weaken locked `req`/`ens`/`@total`/`@verify`/`@equiv` headers (same as `--lock-spec`).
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
rift build --emit-c -o app main.rf    # generated C source (app.c), no compiling
rift build --zipapp -o app main.rf    # single-file self-contained executable
rift sandbox --fuel=1000000 main.rf   # fuel/mem/capability-capped execution
```

Get machine-readable feedback, let the compiler apply safe fixes, and opt into proofs:

```sh
rift check main.rf --agent       # NDJSON diagnostics with exact spans + fixes
rift check main.rf --fix         # apply safe E201 effect-tag fixes, then re-check
rift check main.rf --prove       # Tier-2 SMT obligations (@verify / @total)
rift test --agent --blame main.rf   # failures carry the causal blame slice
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

Errors are values, with the error type pinned in the signature (`E202` if it drifts):

```rift
fn parse_pos(x: i64) -> Result[i64, str] !Err(str):
  if x >= 0:
    ret Ok(x)
  ret Err("negative")

fn main() !IO,Err:
  match parse_pos(-1):
    Ok(v) -> print(v)
    Err(e) -> print(e)
```

Work with an agent harness — symbol-level context, verified patches, tool export:

```sh
rift map .                       # whole-project signature skeleton (~60 tokens)
rift slice fib main.rf           # minimal self-contained context for one symbol
rift impact fib main.rf          # callers + affected tests for a symbol
rift tools --format=openai main.rf   # @tool fns as OpenAI tools (also: anthropic, jsonschema, mcp)
rift dev-mcp .                   # serve rift_map/slice/patch/check/test/mutate over MCP stdio
rift daemon /tmp/rift.sock .     # same tools, warm socket (~2ms/call)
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

## Integrating into your harness

RIFT is built to sit inside an agent loop. There are four ways in —
pick by how your harness talks:

| Path | Use when | Cost |
|---|---|---|
| **CLI + `--agent`** | any language, subprocess per call | cold ~2 ms (static binary) / ~80 ms (Python) |
| **`rift dev-mcp`** (MCP stdio) | your harness speaks MCP | one persistent process |
| **`rift daemon`** (unix socket) | custom harness, lowest latency | ~2 ms/call, warm |
| **`rift mcp` / `rift tools`** | expose *your* RIFT fns as tools | per-program server or schema export |

`check` bridges the first two for you: the first `rift check` against
a target auto-spawns a detached warm daemon for it (per-target
socket under `$TMPDIR`, idle-exit after 15 minutes), so even plain
CLI calls get warm round-trips after the first one.

### 1. CLI subprocess + NDJSON (zero dependencies)

Every command supports `--agent` (or `RIFT_AGENT=1`): one JSON
object per line on stdout, diagnostics with exact byte spans,
`have`/`need`, and machine-applicable fixes:

```sh
rift check --agent main.rf
# {"id":"E201","loc":"main.rf:2:3","sym":"main::main","msg":"missing effect !IO in function signature","have":"pure","need":"!IO","fix":{"line":2,"col":3,"offset":9,"ins":" !IO"}}
```

Exit codes: `0` ok · `1` diagnostics/tests failed · `2` usage ·
`3` solver missing (Tier-2 only). The loop an agent needs is a
handful of subcommands — `map` (project skeleton, ~60 tokens),
`slice`/`impact` (one symbol's context + callers), `check`,
`test --blame` (failures carry the causal blame slice), `patch
--verify`, `equiv`, `mutate`. Minimal Python driver:

```python
import json, subprocess

def rift(*args):
    p = subprocess.run(["rift", *args], capture_output=True, text=True)
    rows = [json.loads(x) for x in p.stdout.splitlines() if x.strip()]
    return p.returncode, rows

rc, rows = rift("check", "--agent", "main.rf")
for d in rows:  # diagnostic rows carry an "id"; the summary row does not
    if "id" in d:
        print(d["id"], d.get("loc"), d["msg"], "| need:", d.get("need", ""))
test_rc, _ = rift("test", "--agent", "--blame", "main.rf")
```

### 2. MCP: `rift dev-mcp` (recommended for agent harnesses)

One stdio process serves the whole editing loop as MCP tools —
standard MCP client config (Claude Code, Cursor, custom):

```json
{
  "mcpServers": {
    "rift": {
      "command": "rift",
      "args": ["dev-mcp", "."],
      "env": { "RIFT_LOCK_SPEC": "1" }
    }
  }
}
```

Tools (server name `rift-dev-mcp`, protocol 2024-11-05):

| Tool | Does | Key parameters |
|---|---|---|
| `rift_map` | project skeleton (`level="modules"` for counts-only) | `module`, `query` |
| `rift_slice` | one symbol's current source (+ hash) | `symbol` |
| `rift_impact` | callers + affected tests for a symbol | `symbol` |
| `rift_patch` | replace one symbol; verified in memory, written only when clean | `verify_mode`: `check`\|`test`\|`prove`\|`none`; `expect_hash` (E090 stale guard); `include_slice` (fresh slice inline on failure); `auto_fix` |
| `rift_tx` | atomic multi-symbol transaction — whole program verified, all files written or none (`rolled_back: true` on failure) | `patches[]`, `verify_mode`, `lock_spec` (E092) |
| `rift_check` | Tier-0 diagnostics | `auto_fix`, `include_slice`, `lock_spec` |
| `rift_test` | run `test`/`prop`/`verify` suites | `filter`, `blame: true` |
| `rift_equiv` | differential equivalence of two fns | `prove: true` for Tier-2 first |
| `rift_mutate` | surviving mutants of one symbol | `max_mutants` |
| `rift_refactor` | whole-program verified refactors: rename / add_param / change_ret (Rust binary, v0.5+) | `symbol`, `op`, `new_name`/`param`+`default`/`new_ret`, `verify_mode`, `dry_run` |

Results: `tools/call` returns the JSON payload as `content[0].text`
(and `structuredContent` where applicable); `rift_map`/`rift_slice`
return plain text. Failures are data, never crashes:
`{"ok": false, "id": "E090", "msg": ...}`, and a failed patch/tx
never touches a file. Set `expect_hash` from the slice header to
make concurrent edits fail loudly instead of clobbering.

### 3. Warm daemon socket (custom harnesses, lowest latency)

Same handlers over a unix socket, newline-delimited JSON —
`{"id": 1, "tool": "rift_patch", "arguments": {...}}` →
`{"id": 1, "result": {...}}`:

```sh
rift daemon /tmp/rift.sock . &   # ~1 ms/call, detects out-of-band edits
```

```python
from rift.devmcp import daemon_call  # ships with the Python toolchain

res = daemon_call("/tmp/rift.sock", "rift_patch", {
    "symbol": "add",
    "replacement": "@tool\npub fn add(a: i64, b: i64) -> i64:\n  ret a + b + 0\n",
    "verify_mode": "test",
})
assert res["ok"], res  # nothing was written if this fails
```

`RIFT_DAEMON_SOCK` points the auto-daemon at your socket;
`RIFT_NO_DAEMON=1` (or `check --no-daemon`) forces in-process.

### 4. Expose your own RIFT functions as tools

Mark functions `@tool pub fn` and either serve them over MCP
(`rift mcp .` — `initialize`/`tools/list`/`tools/call`, results in
`structuredContent`) or export schemas for an SDK you already use —
one JSON value on stdout, ready to splice into a request:

```sh
rift tools --format=openai .       # OpenAI function calling
rift tools --format=anthropic .    # Anthropic tool_use
rift tools --format=jsonschema .   # raw names + JSON Schemas
rift tools --format=mcp .          # MCP tool list
```

### Integration contract

- **Deterministic**: seeded RNG/clock, canonical formatting — safe
  to cache, diff, and replay (`record`/`replay` .rlog traces).
- **Never writes on failure**: `patch`/`rift_tx` verify in memory
  first (unless `verify_mode="none"`); `--lock-spec` additionally
  refuses edits that weaken locked `req`/`ens`/`@total`/`@verify`/
  `@equiv` headers (E092).
- **Fixes are data**: `fix = {line, col, offset, ins}` is a byte
  insertion an agent can apply directly; `check --fix` applies the
  safe subset itself.
- **Env knobs**: `RIFT_AGENT=1` (NDJSON everywhere) ·
  `RIFT_NO_DAEMON=1` · `RIFT_DAEMON_SOCK` · `RIFT_LOCK_SPEC=1`.

Measured end-to-end (scripted agent, [bench/AGENT_EVAL.md](bench/AGENT_EVAL.md)):
warm daemon vs cold baseline — same passes, **3.84× fewer tokens,
1.9× fewer turns, 4.2× faster wall**. Full CLI reference: SPEC.md §8;
harness-driving notes for agents: [AGENTS.md](AGENTS.md) §3.

## Roadmap

- [x] v0.1 language, interpreter, and single-binary CLI
- [x] Native + WASI backends with locked cross-backend semantics
- [x] Scalar specialization, arena allocator, `--release` profile with TCO + proof elision
- [x] Native `req`/`ens`/`old()` contracts and golden-corpus oracle
- [x] Tier-2 `@verify` / `@verify(bv)` / `@total(dec x)` on the modelled subset
- [x] `extern fn` FFI, `rift bindgen`, threaded `par`, mutation testing, multi-format tool export
- [x] Rust port complete (M0–M4 + mutate + prover + zero-Python parity in [RUST_PORT.md](RUST_PORT.md)): full CLI surface in one static binary, byte-identical to the Python reference
- [x] v0.4 agent surface: warm auto-daemon `check`, did-you-mean candidates, dialect tolerance, compositional proof summaries, `rift_tx` transactions, spec locking, payload match patterns, `fn(...)` types, `!Err(T)`, `--emit-c`, `--blame`
- [ ] Live-LLM agent eval harness (Track 3)
- [ ] Unboxed slice/struct specialization for vectorizable hot loops
- [ ] Full SMT: loop invariants, deeper interprocedural summaries, array contents, mutual `@total`
- [ ] Capability stdlib batteries (`db`, `proc`, `regex`) behind effect tags — `env`/`fs`/`net` shipped; native libs via `extern fn` + `--link`
- [ ] Broader native contract coverage (branching expressions, async fns)

Design and sequencing detail: [ARCHITECTURE.md](ARCHITECTURE.md).

## Contributing

Contributions are welcome. The rules that matter most: backend parity is non-negotiable (interp/native/WASI must agree, traps included), nothing may degrade silently, and numbers must be measured — not asserted. The full engineering handbook for agents and humans is [AGENTS.md](AGENTS.md).

1. Fork the repository.
2. Create a feature branch (`git checkout -b feature/amazing-feature`).
3. Make your change; add tests next to the behaviour you touched.
4. Run the checks:

   ```sh
   python3 -m unittest discover -s tests   # 234 tests, ~30s (binary parity tests skip without target/release/rift)
   cargo test --release                    # Rust workspace suites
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
