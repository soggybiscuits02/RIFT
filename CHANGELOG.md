# Changelog

All notable changes to RIFT are documented here. The format is based
on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project aims to follow [Semantic Versioning](https://semver.org/)
once it reaches 1.0 (0.x: minor versions may break).

## [Unreleased]

## [0.1.0] — 2026-12-29

First public release: a complete v0.1 reference implementation
(Python + RIR → C11/WASI) with locked cross-backend semantics.

### Language & core compiler

- Lexer/parser/checker: 2-space indentation grammar, 20 hard
  keywords, contextual `async`/`extern`/`par`; Tier-0 checker with
  intervals, effects, taint (`@secret`), lock-order (`E150`) and
  disjointness (`E151`) proofs, NDJSON diagnostics with
  machine-applicable fixes.
- Memory model: Perceus ARC default, `own T` linear, `~T` views;
  enums, structs, tail-match returns, refined types.
- `@derive(Eq, Hash, Json, Cli)` lowered AST-to-AST.
- Canonical, idempotent `rift fmt`.

### Execution backends (locked parity: interp == native == WASI)

- Register interpreter with deterministic scheduler; native binaries
  via RIR → C → gcc; WASI modules via zig cc (`wasm32-wasi`).
- Integers never wrap (`E152`), depth cap (`E163`), fuel/memory caps
  (`E901`/`E902`), capability denial (`E903`) — identical trap lines
  on every backend, enforced by `tests/test_backends.py`.
- `par [..]` + `Mutex[T, @lvl(N)]` with Tier-0 race proofs,
  interpreter interleaving exploration, and `.rlog` record/replay.
- Stackless `async fn` → poll state machines (`Task[T]`, `await`).
- Contracts enforced on all backends: native `req`/`ens` lowering
  (`E171`/`E172`) with `old()` entry snapshots.
- `--threaded` native builds: real pthreads for `par`, real
  `pthread_mutex_t`, per-thread fuel/memory merged at join,
  deterministic worker-trap propagation; conflicts with
  `--wasm`/`record`/`replay`/`--trace` fail loudly (`E095`).
- Scalar-signature specialization in cgen (unboxed helpers behind
  `Val*` adapters) and a bump arena for `Val` allocation
  (native fib22×30 ≈ 5.6ms vs raw C ≈ 2ms on the measurement
  sandbox; see BENCHMARKS.md).

### Verification tiers

- Tier-1: shrinking `prop` fuzzing and bounded `verify`
  interleaving search with `race.rlog` reproduction.
- Tier-2 (opt-in SMT): QF_LIA length/slice axioms and `@verify(bv)`
  QF_BV overflow obligations; `E230` counterexamples, `E232`
  timeouts, `old()` snapshots. Works zero-config via `import z3`.

### Agent tooling

- Content-addressed store (BLAKE2b-16): `map` (scoped:
  `--level/--module/--query`), `slice`, `patch --verify`, `impact`.
- `rift dev-mcp` tools (`rift_map`, `rift_slice`, `rift_patch` with
  `verify_mode` + `include_slice`, `rift_check`, `rift_test`,
  `rift_impact`) and the warm `rift daemon` (~1–15ms/call,
  out-of-band edit detection). Agent eval v3: 3.84× fewer tokens /
  4.2× faster wall vs cold whole-file baseline (BENCHMARKS.md).
- `@tool` MCP servers; `sandbox` mode with fuel/mem caps and mocks;
  `record`/`replay` `.rlog` traces.
- FFI: `extern fn` with mandatory `!Unsafe` gate (`E201`), `@sym`
  rename, exact C11 marshalling (`str?`/`Ptr?` included),
  `--link-obj`/`--link`, interpreter `E904` + `Unsafe.mock(...)`,
  and `rift bindgen` (C prototypes → declarations, TODO comments
  for unsupported constructs).

### Tooling & docs

- 22-command CLI (`init check run build test sandbox fmt map impact
  slice patch bindgen record replay mcp dev-mcp daemon spec eval
  migrate import-py import-ts`), zipapp single-file builds.
- Golden oracle for the Rust port (`tests/export_golden.py` →
  `tests/golden/corpus.json`: fmt text, byte-span tokens,
  BLAKE2b-16 hashes, `ast_projection`, NDJSON diagnostics).
- SPEC.md, ARCHITECTURE.md, RUST_PORT.md, BENCHMARKS.md, AGENTS.md.
- `install.sh` (user / venv / system modes); MIT license.

[Unreleased]: https://github.com/soggybiscuits02/RIFT/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/soggybiscuits02/RIFT/releases/tag/v0.1.0
