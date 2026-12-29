# AGENTS.md — working in the RIFT repository

Guidance for AI coding agents (and humans driving them) editing this
repo. RIFT is a programming language optimized for AI coding agents:
canonical formatting, Tier-0/1/2 verification, content-addressed
caching, NDJSON diagnostics with machine-applicable fixes, and three
execution backends with locked semantics. Read
[SPEC.md](SPEC.md) (language definition),
[ARCHITECTURE.md](ARCHITECTURE.md) (compiler design),
[RUST_PORT.md](RUST_PORT.md) (Rust port plan) alongside this file.

## 1. Repo map

| Path | Role |
|---|---|
| `src/rift/lexer.py` | Lexer: 2-space indent tokens, UTF-8 **byte** spans always |
| `src/rift/parser.py` | Pratt parser; contextual `async`/`extern`/`par`; `old(...)` nodes |
| `src/rift/ast_nodes.py` | Span-carrying dataclass AST |
| `src/rift/types.py` | Tier-0 checker (intervals, effects, E150/E151, E201, E210) + `prepare_program` (also runs `@derive`) |
| `src/rift/derive.py` | `@derive(Eq, Hash, Json, Cli)` AST-to-AST lowering |
| `src/rift/rir.py` | Register IR lowering (Perceus, `par`/`Mutex`, tasks, contracts) |
| `src/rift/interp.py` | Register interpreter + scheduler; authoritative contract enforcement |
| `src/rift/contracts.py` | Runtime `req`/`ens`/`old()` evaluator (interp) |
| `src/rift/runtime.py` | `Ctx` (fuel/mem/caps/mocks), traps, `PtrVal`, `.rlog` |
| `src/rift/cgen.py` | RIR → C11 (gcc native / zig cc WASI); FFI marshalling; scalar fast-path; threaded `par` |
| `src/rift/fmt.py` | Canonical formatter (idempotent; golden-pinned) |
| `src/rift/store.py` | `.rift/cache` store; BLAKE2b-16 content hashes; index/map/slice/patch |
| `src/rift/fuzz.py` | Tier-1 prop/shrink + bounded `verify` interleaving search |
| `src/rift/prove.py` | Tier-2 SMT prover (QF_LIA lengths + QF_BV; z3/bitwuzla/cvc5 or `import z3`) |
| `src/rift/devmcp.py` | `rift dev-mcp` + warm `daemon`: map/slice/patch/check/test/impact |
| `src/rift/mcp.py` | `@tool` MCP server over stdio |
| `src/rift/bindgen.py` | `rift bindgen`: C prototypes → `extern fn` decls |
| `src/rift/ast_projection.py` | AST → tagged-JSON projection (Rust shadow-diff oracle half) |
| `src/rift/spec_text.py` | `SPEC_COMPACT` printed by `rift spec --compact` |
| `src/rift/cli.py` | 22 subcommands; `CACHE_VERSION` lives here |
| `examples/*.rf` | 7 runnable examples (run/test/fmt all clean) |
| `tests/test_rift.py` | Core suite (lexer→CLI→dev-mcp→golden) |
| `tests/test_backends.py` | Cross-backend parity (interp == native == WASI, skips without gcc/zig/node) |
| `tests/export_golden.py` + `tests/golden/corpus.json` | Track-2 golden oracle (regen on AST/fmt/diag changes) |
| `bench/` | `bench.py` (fib + differential → `RESULTS.md`), `agent_eval.py` (v3 agent tracks) |

## 2. Build & test

```sh
./install.sh --venv .venv        # or: pip install .
. .venv/bin/activate
python3 -m unittest discover -s tests   # 125 tests, ~10s
./rift run examples/hello.rf
```

- Runtime dependencies: **none** (Python ≥3.9 stdlib only). New
  dependencies must be justified in the PR; install-time build deps
  (setuptools) are the only exception.
- Optional tooling, detected at runtime: `gcc/cc/clang` (native
  backend), `zig` via PATH or `pip install ziglang` (WASI),
  `node` (WASI runner in tests), an SMT solver binary or
  `pip install z3-solver` (Tier-2; `import z3` fallback is mandatory —
  Tier-2 must work in Python-only environments).
- CI (`.github/workflows/ci.yml`) runs the full suite plus
  native/WASI smoke. Backend tests skip cleanly when tools are absent.

## 3. Driving RIFT from an agent harness (the product surface)

Prefer these over `cat`/`grep`/shell loops — they exist because token
cost is the metric that matters:

- `rift dev-mcp <target>` — MCP tools: `rift_map` (scoped:
  `level="modules"`, `module=`, `query=`), `rift_slice`,
  `rift_patch` (verify-first; `verify_mode="test"|"prove"`,
  `include_slice=true` returns the refreshed slice on failure),
  `rift_check`, `rift_test`, `rift_impact`.
- `rift daemon <socket> <target>` — same handlers, warm process,
  ~1–15ms/call. Detects out-of-band edits (stat fingerprint +
  BLAKE2b) before serving cached items.
- `rift check --agent`, `rift map --level/--module/--query`,
  `rift slice <sym>`, `rift impact <sym>`, `rift spec --compact`
  (the 1-file spec to paste into a prompt).

Patch+verify is a **single** call (`verify_mode`); failures carry the
refreshed slice inline (`include_slice`). Do not burn a round-trip
re-slicing after a failed patch.

## 4. Invariants — break these and the change is wrong

1. **Backend parity.** Interpreter == native == WASI, byte-identical
   stdout and trap lines. Any semantic change needs parity coverage in
   `tests/test_backends.py`. Traps print
   `ERROR <code> <msg> (at <sym>)` to stderr, exit 1.
2. **Never silently degrade.** Unsupported constructs fail loudly
   (`E300` codegen, `E095` threaded/wasm/trace conflicts, `E904`
   unmocked FFI in interp, `E232` prover unknown). A TODO comment is
   acceptable; a guessed stub is not.
3. **UTF-8 byte spans everywhere** — lexer spans, store indexes,
   NDJSON fix offsets (insertion points, splice semantics), and
   diagnostic columns are byte-based. Pinned by
   `TestUtf8ByteOffsets`; the Rust port must mirror byte semantics.
4. **Hash inputs are canonical bytes, never JSON.** Content hash =
   BLAKE2b-128 truncated to 16 bytes hex (`store.content_hash`).
   `ast_projection` output is for diffing only, never hashed.
5. **`CACHE_VERSION` (`src/rift/cli.py`) bumps on any RIR shape or
   runtime-semantics change.** Stale caches mask lowering bugs
   (bitten twice — check before blaming regressions).
6. **Golden freshness.** AST, `fmt` output, token spans, or
   diagnostic shapes changed → run `python3 tests/export_golden.py`
   and commit the regenerated `tests/golden/corpus.json`
   (`TestGoldenOracle` fails otherwise).
7. **Measurement honesty.** Wall-clock claims only for tools actually
   executed, same machine, same methodology (best-of-5 incl.
   startup). No Rust timings without `rustc` (structural/token
   metrics only, labeled). `bench/RESULTS.md` is generated by
   `bench/bench.py` — regenerate, never hand-edit.
8. **No uncompilable Rust** in tree while no toolchain is available
   in the working environment (sandbox has none). Rust work starts
   with the golden oracle (done) + `crates/` on a cargo host.
9. **Tier-2 zero-config.** `prove` must work via `import z3` when no
   solver binary is on PATH. Unknown → `E232`, never silence;
   `sat` → `E230` with counterexample (`<param>_len` for lists).
10. **`--release` is a deliberate parity exception.** Release native
    builds skip fuel/depth metering and turn tail-recursive scalar
    fns into loops (TCO); Tier-2-proved fns also skip overflow/div
    checks. Everything else — and all arithmetic traps in unproved
    code — stays bit-identical. Never extend elision beyond
    `proven`/`total_fns` sets computed from real solver results.
11. **Contracts.** Interp enforces `req`/`ens`/`old()` authoritatively;
    native lowering (E171/E172) covers straight-line contract exprs
    on regular fns. Expanding native coverage requires parity tests;
    `async` + branching contract exprs stay interp-enforced until then.

## 5. Error code map (keep new codes in range)

| Range | Meaning |
|---|---|
| E001–E006 | Lexer |
| E010–E013 | Parser |
| E090–E095 | Store/patch guards, `E095` mode conflicts (threaded/wasm/trace) |
| E100–E121 | Tier-0 types (E101 marshalling, E102, E110–E112 bounds, E120/E121) |
| E140–E168 | Ownership/effects/concurrency (`E150` lock order, `E151` disjointness, `E167` await, `E168` `old()` placement) |
| E171/E172 | Contract violations (req/ens) |
| E180s | `@derive` |
| E201/E210 | Missing effect / secret flow |
| E220/E221 | `@total` missing variant / termination refuted |
| E230/E232 | Tier-2 counterexample / unknown |
| E300 | Codegen unsupported |
| E901–E905 | Runtime: fuel, memory, capability denied, FFI-requires-native, mock miss |

Diagnostics are NDJSON under `--agent` with `have`/`need` and a
machine-applicable `fix` (`{line, col, offset, ins}` — offset is a
byte insertion point) whenever a safe fix exists.

## 6. Language essentials (editing `.rf` — detail in SPEC.md)

- Blocks: 2-space indent, `:` opens, no `;`/braces. Effects are
  declared (`!IO`, `!FS`, `!Unsafe`, …); calling without declaring is
  `E201` with an auto-fix. Pure = no `!` clause.
- `req`/`ens` lead bodies; `res` is the result in `ens`;
  `old(expr)` (ens only) snapshots entry values.
- `par [e0, e1, …]` + `Mutex[T, @lvl(N)]`: sequential branch order by
  default everywhere (deterministic `.rlog` replay); `--threaded`
  (native only) uses real pthreads and forbids
  `--wasm`/`record`/`replay`/`--trace` (`E095`).
- `async fn` → `Task[T]` poll state machines; `await` is a statement.
- `extern fn name(params) -> Ret !Unsafe` imports native code;
  `@sym("csym")` renames; interpreter traps `E904` unmocked, tests use
  `with Unsafe.mock({...})`; link via `--link-obj`/`--link`.
  `rift bindgen header.h` generates declarations.
- Integers never wrap (overflow/div-zero → `E152`); depth cap 1000
  (`E163`); fuel/mem limits identical on all backends.

## 7. Definition of done for a change

- [ ] `python3 -m unittest discover -s tests` green (125+).
- [ ] Backend-affecting change → parity test added/updated.
- [ ] RIR/semantics change → `CACHE_VERSION` bumped.
- [ ] AST/fmt/diag change → golden regenerated.
- [ ] Perf claim → `bench/bench.py` regenerated `bench/RESULTS.md`
      (same machine/methodology) and numbers quoted from it.
- [ ] Docs updated where behavior is described (SPEC.md,
      ARCHITECTURE.md, README.md, this file, `spec_text.py` if the
      compact spec changes).
- [ ] Commit message states what/why with measured evidence where
      relevant; no backticks in double-quoted shell messages.

## 8. Style notes

- Python: stdlib only in `src/rift/`; match surrounding style
  (dense, heavily commented at decision points). Python ≥3.9
  compatible (no `match` statements in runtime code paths is not
  required, but keep version floor in mind).
- Rift sources: always canonical — run `./rift fmt` before committing
  example/test snippets; tests embed sources as strings, keep them
  formatted too.
- Prefer editing via `rift patch` semantics mentally: smallest
  symbol-scoped change, verify in the same step.
