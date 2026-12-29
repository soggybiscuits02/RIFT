# Incremental Rust Port: `crates/rift-core` & `riftd`

Low-level design for porting RIFT's hot path (lexer, parser, store,
Tier-0 checker) to Rust, incrementally, while the Python
implementation remains the reference oracle and the C/WASI backends
stay callable. Target: `riftd` — a zero-dependency single binary
serving `check`/`map`/`slice`/`patch`/`test` interactions at
sub-millisecond latency on multi-file projects, so agent loops stop
paying interpreter startup (~80-200ms per CLI call today; ~1-15ms
warm via the Python daemon) altogether.

Status: **M0–M3 + M4a + M4b + M4c implemented**. Std-only Rust workspace in `crates/`
(zero external crates: BLAKE2b and JSON are in-tree, byte-identical
to the Python oracle). `rift-core` covers lexer/parser/fmt/Tier-0
checker/store/derive/loader with golden-corpus + differential-probe
diagnostic parity; `riftd` serves the daemon socket and MCP stdio
byte-compatibly; `test` went native in M4b, `mutate` and `prove`
next (no daemon proxy remains in riftd's own paths). `bench/agent_eval.py` daemon track passes on
`riftd` with identical pass/tokens/turns (select via env
`RIFT_DAEMON_BIN`). A toolchain is installable in the dev sandbox
via `scripts/install-rust.sh` (rustc/cargo 1.88.0; falls back to
npm-assembled components when rustup is unreachable). `crates/rift-rir` (M4a) covers RIR lowering + Perceus/Fuel passes
with byte-identical RIR JSON vs Python (differential probe: golden
corpus + examples + feature snippets). `crates/rift-interp` (M4b)
covers the full RIR interpreter: Python-semantics values, contracts
(`old()` snapshots), coroutine scheduler (sequential/round-robin
trace/replay/`par`+mutex deadlock detection), fuzz prop/verify
exploration with shrink, capability mocks + record/replay traces,
RealFS jail + RealNet HTTP, and CPython-compatible RNG (`random`
module vectors) and `json.loads` errors. Differential probe vs the
Python CLI (run/test/record/replay/sandbox, agent+human): 248/248
cases byte-identical (stdout/stderr/exit/file tree incl. `.rift`
cache); record traces byte-identical and cross-replay both ways.
`riftd`'s `rift_test` (and patch verify_mode=test) now run natively
in-process; `mutate` went native with the cgen work (AST-span
mutants + suite/oracle runs on the Rust interpreter, incl. the E091
repr-quote quirk). The Tier-2 prover is now native too
(`crates/rift-interp/src/prove.rs` + `smt.rs`): straight-line
symbolic execution into SMT obligations (int QF_LIA with len vars,
bv QF_BV with overflow/div obligations), `@total` termination
checks (E220/E221), and the same solver transport as Python —
z3/bitwuzla/cvc5 binary on PATH, else dlopen of the Python `z3`
package's bundled libz3 (RC-context FFI with inc-ref discipline).
Differential probes vs Python: `check --prove` CLI driver 82/82 in
both solver modes (human/agent/--emit-smt byte-identical),
patch(verify_mode=prove) parity (statuses/detail/file trees;
counterexample *values* for underdetermined models are
nondeterministic in z3 itself, Python-vs-Python included), and
`rift build` proven/total wiring incl. byte-identical wasm with
proof-driven elision and the E221 build error. `riftd` patch
prove mode is fully native (no proxy). `crates/rift-cgen`
(M4c) covers the C emitter + `compile_c` (gcc/zig cc): byte-identical
C vs Python across corpus+examples+snippets in plain/threaded/
release/proven modes (132/132 probe cases, incl. E300 error paths),
and `rift build`-equivalent native/wasm builds with identical
`.c`/manifest bytes, cache trees, and binary behavior (50/50 probe).
Remaining Python-only surface: zipapp packaging (byte parity would
require reimplementing zlib's deflate; it packages the Python
sources themselves) — `cgenbuild` rejects `--zipapp`/`--lib`
explicitly.

## 1. Principles

1. **Python is the oracle.** `src/rift/*.py` defines semantics. Every
   Rust component ships with differential tests against Python output
   (§7); a mismatch is a Rust bug by definition until SPEC.md says
   otherwise.
2. **Byte-identical agent surface.** Diagnostics NDJSON, store
   hashes (`content_hash` = BLAKE2b-128 hex of the formatted item,
   `src/rift/store.py:18`), slice/map text, and `.rift/cache` bundle
   layout are compatibility contracts. The formatter is therefore
   part of the port surface (§4.3), even though it is not a latency
   hotspot — hashes depend on it.
3. **Strangler fig, never big-bang.** Each phase lands behind the
   existing daemon socket protocol (§5). Python keeps serving
   anything Rust does not yet cover; fallback is per-call and silent.
4. **Zero dependencies.** `riftd` must build with `cargo build
   --release` using only crates.io-stdlib-adjacent essentials
   (serde/serde_json are acceptable; no tokio — std threads + Unix
   sockets suffice, mirroring `serve_daemon`'s thread-per-connection
   model). Static binary, no runtime deps, runs in the same sandboxes
   RIFT targets today.

## 2. Crate layout

```
Cargo.toml            # workspace
crates/
  rift-core/          # library: the hot path
    src/
      lib.rs
      span.rs         # Span { start, end, line, col }  (byte offsets, 1-based line/col)
      lexer.rs        # tokens + E001-E006, indent/dedent synthesis
      ast.rs          # Expr/Stmt/FnDef/TypeDef mirroring ast_nodes.py kinds
      parser.rs       # Pratt parser, contextual keywords (par/async/old)
      fmt.rs          # canonical formatter (hash-compat surface, §4.3)
      diag.rs         # Diagnostic { code, span, sym, msg, have, need, fix }
      store.rs        # content-addressed index: items, byte_spans, ast_hash
      types.rs        # Tier-0 checker: HM-lite, intervals, effects, taint, ownership
      hash.rs         # BLAKE2b-128 (content_hash / short_hash)
  riftd/              # binary: daemon + MCP stdio server
    src/main.rs       # arg parsing: riftd <socket> [target] | riftd mcp [target]
    src/server.rs     # thread-per-connection unix-socket loop
    src/tools.rs      # rift_map/slice/patch/check/test handlers (devmcp parity)
docs:  bench/agent_eval.py (harness) already speaks the daemon protocol
```

Deliberately **not** in phase 1: RIR lowering (`rir.py`), interpreter
(`interp.py`), C codegen (`cgen.py`), Tier-1 fuzz (`fuzz.py`),
Tier-2 prover (`prove.py`), async/par lowering. Those stay Python;
`riftd` proxies them over the same socket when a tool needs them
(§5.3), or the Python CLI keeps serving `run/build/test` directly.

## 3. Module specifications (hot path)

### 3.1 `span.rs` / `lexer.rs`

Mirror `lexer.py` exactly:

- `Span { start: u32, end: u32, line: u32, col: u32 }` — **byte**
  offsets into the UTF-8 source; line 1-based; **col is a byte column**
  (bytes from line start + 1), matching Python (`TestUtf8ByteOffsets`
  pins this: a diagnostic after `☃☃` reports the byte-shifted col).
  `Span::ZERO = 0,0,0,0`. The lexer must accumulate
  `char.len_utf8()` per char — Python's lexer already tracks byte
  positions this way (verified: span.start is a byte offset), so Rust
  mirrors it natively; never index `&str` by char position.
- `TokKind`: `Ident, Int, Float, Str, Op/keywords…` — token enum must
  cover the 20 hard keywords as distinct variants
  (`KwFn, KwLet(?), KwRet, KwIf, KwElse, KwFor, KwWhile, KwMatch,
  KwReq, KwEns, KwPub, KwType, KwEnum, KwTest, KwProp, KwVerify,
  KwWith, KwAssert, KwMut, KwAwait`) plus contextual idents
  (`par`, `async`, `old`, `mut` handling) resolved in the parser,
  **not** the lexer — matching Python, where `par`/`async` are
  contextual. This parity matters: diagnostics name token kinds
  (`expected expression, found KwReq`).
- Errors `E001-E006` with identical messages; tab → `E002`, odd
  indent → `E003`, lexer stops at first error (Python raises
  `LexError` carrying code+span).
- Indent/dedent synthesis identical to Python: 2-space units,
  `Indent`/`Dedent`/`Newline` tokens. Differential fuzz target (§7):
  random whitespace/token soups must produce identical token streams
  or identical first-errors.

### 3.2 `ast.rs`

1:1 mirroring of `ast_nodes.py` dataclasses as enums/structs:

- `Expr { kind: ExprKind, span, value: ExprValue, args, a, b, items,
  params, body }` — keep Python's *shape* (tagged struct with
  `a`/`b`/`items` slots) rather than idiomatic per-variant payloads.
  Rationale: the checker and formatter pattern-match on kind strings
  (`"binop"`, `"old"`, `"index"`…); keeping the same tagged layout
  makes the port a transcription exercise and differential tests
  comparable field-by-field. `value` is a tagged union
  (`Int(i64) | Float(f64) | Str(String) | Bool(bool) | Name(String) |
  Op(&'static str) | None`).
- **Serialization for shadow-diff**: `#[derive(Serialize)]` with
  `#[serde(tag = "kind")]` on the kind enum, fields named exactly as
  Python's (`a`, `b`, `items`, `value`, `span: [start, end, line,
  col]`). Python's AST is dataclasses, not dicts, so the oracle-side
  projection lives in `src/rift/ast_projection.py` (landed): it emits
  the same tagged-JSON shape, and `tests/export_golden.py` exports
  the committed oracle `tests/golden/corpus.json` (fmt text, token
  byte-spans, BLAKE2b-16 hashes, projections, NDJSON diagnostics
  over examples + snippets; `export_golden.py --check` is pinned by
  the Python suite). Shadow-diff compares
  **parsed structures**, never strings. This JSON shape is a test
  artifact only — it is **never hashed** (§3.8).
- `Stmt`, `FnDef` (incl. `kind: Fn|Test|Prop|Verify`, `is_async`,
  leading `reqs`/`enss`), `TypeDef`, `EnumDef`, `Param { own:
  "", "~", "own" }`, `TyRef { name, args, own, opt }` with
  `args: Vec<TyArg>` where `TyArg = Ref(TyRef) | IntLit(i64) |
  Attr(AttrArg)` — `@lvl(1)` in `Mutex[T, @lvl(1)]` must round-trip
  textually through the formatter.
- `Attr { name, args: Vec<AttrArgText> }` — raw token texts, as in
  Python (`@verify(bv)` → `["bv"]`, `@total(dec x)` → `["dec","x"]`).

### 3.3 `parser.rs`

Pratt parser transcription (`parser.py`, ~900 lines):

- Binary-op precedence table copied verbatim (incl. `..`/`..=` at
  precedence 2 — see `fmt.py` table (parser must agree).
- `parse_fn_body` extracts leading `req`/`ens` for **all** fn kinds
  incl. `test`/`prop`/`verify` (the Branch-2-era fix: `parse_test_def`
  delegates to `parse_fn_body`).
- Contextual forms: `async fn`, `par [...]` atom, unary `await`
  (parse at unary level, **not** atom — atom-level await was a
  historical E013 bug), `old(...)` call-shaped expr.
- Errors `E010-E013`+ with identical `expected X, found Y` wording;
  parser aborts on first error (Python raises `ParseError`).
- `mut let` is never emitted by the formatter and must parse-error
  identically (formatter emits bare `mut name = ...`).

### 3.4 `fmt.rs` (compatibility surface)

Canonical formatter transcription (`fmt.py`). Not a hotspot, but
**load-bearing**: `content_hash(format_item(it))` keys the store and
the RIR cache. Requirements:

- Byte-identical output to Python `format_source` on the golden
  corpus (§7). Any drift = cache misses + stale-hash E090 storms.
- `format_type` prints `AttrArg.text` for type arguments
  (`@lvl(1)`); `async ` prefix; `await ` prefix exprs; `par [...]`
  rendering.
- If a formatting bug is found in Python later, fix Python first,
  bump `CACHE_VERSION` (`rir-v7` → next), then mirror.

### 3.5 `diag.rs`

```rust
pub struct Diagnostic {
    pub code: String,              // "E112"
    pub span: Span,
    pub sym: String,               // "auth::current_user"
    pub msg: String,
    pub have: String,
    pub need: String,
    pub fix: Option<Fix>,          // { line, col, offset, ins }
}
```

NDJSON serialization must match Python `Diagnostic.to_agent(file)`:
keys `id, loc ("file:line:col"), sym, msg, have, need, fix?` —
omitted when empty (Python emits only present optional fields;
verify against golden outputs). `fix.offset` is a **byte** offset —
agents apply it directly (`dev-mcp` patch path). Sort order:
Python emits in checker traversal order; Rust must preserve it
(don't sort by span).

### 3.6 `store.rs`

Content-addressed item index (`.rift/cache`, `store.py`):

- `IndexedItem { symbol: "mod::name", module, file, abspath, kind:
  Fn|Type|Enum|Test, name, signature, full_source, byte_span:
  (usize, usize), ast_hash }` — `byte_span` in **UTF-8 bytes**.
- Indexing parses each file once (via `parser.rs`); `signature` =
  formatted header (+contracts) lines; `full_source` = original
  source slice (not re-formatted — `slice` output must be the
  user's bytes, modulo the leading `# SLICE mod::name (hash:…)`
  header + `# target` marker that `Store::slice` emits).
- `patch(symbol, replacement, expect_hash, write)`: replace
  `byte_span` bytes with `replacement.trim('\n') + '\n'`, re-index
  the file, return new `ast_hash`; stale `expect_hash` → `E090`.
  Mirror the Python dry-run poisoning fix at the protocol level:
  `riftd`'s verify-flow must snapshot/rollback the in-memory index
  on Tier-0 rejection (the Python daemon does this in `devmcp.py`;
  in Rust, make `patch_dry_run` return `(new_source, new_index)`
  without mutating, and commit only on success — cleaner by design).
- Freshness: stat fingerprint `(abspath, ino, mtime_ns, size)` fast
  path + BLAKE2b content re-hash on stat change (same policy as the
  Python daemon's `_store`), so external edits invalidate correctly.
- Bundle cache (`.rift/cache/bundle_*.json`): phase 1 may ignore
  Python-written bundles and rebuild (indexing is the thing being
  optimized; a 70-file project indexes in <1ms in Rust). If bundle
  compat is adopted later, bump alongside `CACHE_VERSION`.

### 3.7 `types.rs` (Tier-0 checker) — the hard part

Transcription of `types.py` (~1700 lines). Subsystems, in dependency
order:

1. **Type representation**: Python tuples (`("list", elem)`,
   `("opt", t)`, `("struct", name)`, `("task", elem, effects)`,
   `("enum", …)`, fresh vars for HM unification). Rust:
   `enum Ty { Var(u32), List(Box<Ty>), Opt(Box<Ty>), Struct(String),
   Enum(String, Vec<String>), Task(Box<Ty>, Effects), Fn(…), Tuple(…)
   }` + union-find substitution table. `resolve()` must match
   Python's observable behavior (diagnostics print resolved types;
   `ANY` fallback semantics preserved).
2. **Intervals**: `ValInfo { interval: (i64.min, i64.max) lattice,
   min_len, taint, own, mutable }`. Bounds `E112` uses refined
   intervals from `req` predicates (`apply_predicate`) — port the
   predicate shapes exactly (`x.len() > 0`, `i < xs.len()`, ranges).
3. **Effects**: `!IO/!FS/!Net/!Log` sets, `E201` with fix insertion
   at `effect_span_end`; `with X.mock(...)` scoping; async-call
   effect rules (`E167`, `E201` on await).
4. **Ownership**: `own`/`~T` modes, move-on-use (`E140`/`E141`),
   immutable-assign `E121`, slot modes exported for RIR
   (`checker.slot_modes`) — phase 1 Rust checker must still produce
   `slot_modes` so the Python RIR lowerer can consume checker output
   unchanged during the strangler period (§5.3).
5. **Contracts context**: `_contract_ctx ∈ {Req, Ens, None}` driving
   `E168` (`old()` placement); `res` binding in ens env.
6. **Summaries**: per-fn `writes/guarded/capwrites` for `par`
   (`E150` lock levels, `E151` shared mutation), mutex
   `held_locks` tracking, exhaustiveness `E110` for `match`.

This is the phase with the most behavioral surface; budget it as
~60% of phase-1 effort. Acceptance = golden-corpus diagnostic
parity (§7), not "compiles".

### 3.8 Parity traps (locked decisions)

Three divergence traps, decided now so M0 cannot drift:

1. **Hash algorithm & inputs.** Stay on **BLAKE2b with 16-byte
   output** (`hashlib.blake2b(digest_size=16)`), via the Rust
   `blake2` crate's variable-output `Blake2bVar(16)` — bit-identical
   to Python's. Switching algorithms later requires a
   `CACHE_VERSION` bump (`rir-v7` → `rir-v8`) and store-schema bump,
   never silent. **Hash inputs are canonical bytes, never JSON**:
   store hashes cover `fmt` source text (UTF-8 bytes). Cache keys
   cover `CACHE_VERSION || length-prefixed fields` where each field
   is encoded as `u64le(len) || bytes` in fixed order; floats encode
   by bit pattern (`f64::to_bits` LE / Python `struct.pack('<d')`),
   integers as fixed i64 LE. `json.dumps` spacing, key order, and
   `1.0` vs `1` float formatting must never enter a hash — Python
   cache keys today are strings like `rir-v7|mod::fn=<hash>`; the
   Rust side reproduces that exact string form for the key *text*
   (it is already canonical: version tag + qualified name + hex),
   hashing only canonical components.
2. **UTF-8 byte offsets everywhere.** Python `str` indexing is by
   codepoint, but RIFT's lexer spans, store `byte_span`s, diagnostic
   `fix.offset`s, and even `loc` cols are all **byte-based** today
   (the lexer accumulates encoded lengths; the store splices encoded
   bytes). Rust must store byte offsets in `Span` from the first
   commit and use `&str` byte indexing only. Golden corpus (§7)
   includes non-ASCII cases (`TestUtf8ByteOffsets` inputs) so any
   char-index drift fails loudly in M0, not as a patch-splice bug
   in M3.
3. **Tagged-AST shape.** `#[serde(tag = "kind")]` enums mirroring
   Python kind strings (§3.2) let M1 shadow-diff run with zero
   adapter glue: Rust `serde_json::to_value(ast)` vs Python
   `ast_projection(ast)` compared structurally over the whole
   corpus + fuzz inputs.

Related landed APIs the Rust store/tools must mirror (Python-first,
already in `devmcp.py`/`store.py`): scoped `rift_map`
(`level="modules"` count lines, `module=`/`query=` filters),
`rift_impact` (reverse call graph), patch `verify_mode`
(check/test/prove), `include_slice` on failures, and the
stat-fingerprint + BLAKE2b freshness policy of §3.6.

## 4. Latency budget (the point of the port)

Measured today (sandbox): cold CLI `check`/`test` call ≈ 80-200ms
(process spawn + interpreter + re-index); warm Python daemon ≈
1-15ms per call (index cached, but Python-level parse/check per
patch still costs ms). Targets for `riftd` on a 70-function,
5-module project, warm process:

| operation | Python daemon (measured) | `riftd` target |
|---|---|---|
| `rift_map` | ~1-20ms | < 0.1ms (precomputed lines) |
| `rift_slice` | ~1ms | < 0.1ms |
| `rift_patch` verify_mode=check | ~5-30ms (reparse+Tier-0 in Python) | < 1ms |
| `rift_patch` verify_mode=test | dominated by interp test run | native Rust interp in-process (M4b) |
| `rift_check` (full Tier-0, 70 fns) | ~20-80ms | < 5ms |
| process startup | ~80ms (interpreter) | < 5ms |

Budget rationale: lexer+parser+checker are O(source bytes) with
small constants in Rust; a 30KB project is ~30µs of lexing and
well under 1ms of checking. The agent-loop win vs the Python daemon
is ~5-20x per call and removes the interpreter from the critical
path entirely for check-class operations. `prove` went native with
the Tier-2 prover (see Status); its cost is the external solver,
not startup.
`test` moved in-process with M4b.

## 5. `riftd` server design

### 5.1 Protocols (both already exist — reuse verbatim)

- **Daemon socket**: newline-delimited JSON over AF_UNIX:
  request `{"id":1,"tool":"rift_patch","arguments":{…}}` →
  response `{"id":1,"result":{…}}`. Byte-compatible with
  `devmcp.daemon_call`, so `bench/agent_eval.py` and any existing
  client work unchanged by pointing at a `riftd` socket (select via
  env `RIFT_DAEMON_SOCK`, defaulting to the Python daemon path).
- **MCP stdio**: JSON-RPC `initialize` / `tools/list` / `tools/call`
  exactly as `mcp.py:serve_stdio` implements (shared transport the
  Python `dev-mcp` already uses). `riftd mcp [target]` replaces
  `rift dev-mcp` drop-in.

### 5.2 Server core

- Thread-per-connection (std::thread), mirroring Python's daemon —
  no async runtime. Shared `Arc<RwLock<StoreCache>>` keyed by
  canonicalized target path; per-target fingerprint policy per §3.6.
- Tool handlers mirror `DevMcp` semantics one-to-one, including:
  `verify_mode ∈ {check,test,prove,none}` (default `check`),
  `include_slice` on failure payloads, `expect_hash` → `E090`,
  rollback-on-reject (§3.6), NDJSON-shaped diagnostics lists.
- `rift_test`/`prove` proxying: see §5.3.

### 5.3 Strangler integration with Python

Deployment order per tool:

1. `rift_map`, `rift_slice` — pure store reads; Rust-first is safe
   immediately after hash parity (§7) since output is text.
2. `rift_check`, `rift_patch(verify_mode=check)` — need checker
   parity; shadow mode first (§7): Python daemon calls `riftd`,
   compares diagnostic JSON, logs mismatches, serves Python's
   answer. Flip serving once mismatch rate is zero on the corpus.
3. `rift_patch(verify_mode=test|prove)`, `rift_test` — `riftd`
   performs the Tier-0 step itself, then proxies test/prove to the
   Python daemon over its socket (same JSON protocol; Python
   remains executor for interp + SMT). When RIR/interp port phases
   begin, the proxy axis moves, protocol unchanged.

Fallback rule: **any** Rust-side error (parse of protocol, unknown
tool, internal panic guard via `catch_unwind` at handler boundary)
→ transparent proxy to Python daemon for that call. `riftd` must
never be a single point of failure during migration.

## 6. Phases & exit criteria

| phase | scope | exit criteria |
|---|---|---|
| M0 | workspace, `span/lexer/ast/parser/fmt/diag/hash` + golden corpus harness | token/AST/format parity on corpus (§7); `cargo test` green |
| M1 | `store.rs` + `riftd` map/slice over socket | `agent_eval.py --quick` daemon track passes against `riftd` socket; hashes match Python on corpus projects |
| M2 | `types.rs` Tier-0 (+ slot_modes export) | diagnostic parity on corpus incl. all `tests/test_rift.py` checker cases ported as golden inputs; shadow-mode mismatch count = 0 over eval tasks ×100 runs |
| M3 | `riftd` check/patch(check) serving; Python-daemon proxy for test/prove | `bench/agent_eval.py` full run on `riftd`: same pass/tokens/turns, wall budget §4 met; Python daemon still green |
| M4a | RIR lowering (Perceus/Fuel) in Rust | byte-identical RIR JSON vs Python (differential probe: corpus + examples + snippets) |
| M4b | interpreter + fuzz in Rust; native `rift_test` in riftd | CLI differential probe 248/248 byte-identical (run/test/record/replay/sandbox); daemon/MCP probes green |
| M4c | cgen emitter + compile_c in Rust | byte-identical C (132/132 across plain/threaded/release/proven); build probe 50/50 (native+wasm, binary behavior + cache trees); `test_backends.py` green |
| M5 (later) | Cranelift/WASI-in-Rust codegen (native prover landed ahead of schedule: `rift-interp::prove`/`smt`, riftd patch prove + cgenbuild + CLI-driver parity) | Python retired to oracle-only |

Non-goals for M0-M3: threaded native `par`, WASI-in-Rust, Cranelift —
independent roadmap items (`ARCHITECTURE.md`), unblocked but not
required by this port.

## 7. Differential testing strategy

The corpus is the contract. Sources of golden inputs (all already
in-repo): `examples/*.rf`, every `src = """…"""` literal in
`tests/test_rift.py` / `tests/test_backends.py`, `bench/*.rf`, plus
`bench/agent_eval.py` task/generated projects (deterministic).

Harnesses:

1. **Lexer parity**: for each corpus file, token-stream dump
   (`kind:value@span`) Python vs Rust must be identical; first-error
   (code+span) identical on error inputs.
2. **Format parity**: `format_source` byte-identical; idempotence
   (`fmt(fmt(x)) == fmt(x)`) on both sides.
3. **Diagnostic parity**: `prepare_program + check_program` →
   NDJSON lines identical (code, loc, sym, msg, have, need, fix —
   field-for-field, order-sensitive).
4. **Store parity**: `map_lines()` text and per-symbol `ast_hash`
   identical (this transitively tests fmt + parser + indexer).
5. **Shadow mode in CI (M2)**: Python daemon proxies check/patch to
   `riftd`, asserts equality, counts mismatches as test failures.
6. **Fuzz**: random token-soup generator seeded per run; lexer/parser
   must agree on accept/error+code. (Checker fuzzing is Tier-1's
   job in Python; reuse `prop` suites as checker inputs.)

CI addition when M0 lands: `cargo test` job (rust stable) alongside
existing Python/Node/gcc/ziglang jobs; golden corpus vendored under
`crates/rift-core/tests/corpus/` generated from the Python tree by a
checked-in script (regeneration is a deliberate, reviewable diff).

## 8. Risks & mitigations

- **Formatter drift breaks hashes silently.** Mitigation: fmt parity
  is M0's exit gate, before any serving; `CACHE_VERSION` discipline
  (§3.4) already exists in Python.
- **Checker subtleties** (predicate application, summary fixpoints,
  async effect rules) hide in corners the corpus misses.
  Mitigation: corpus includes every checker test input; shadow mode
  in production path before flip; per-call fallback (§5.3).
- **Python-isms in semantics**: truncating div/mod, i64-checked
  arithmetic, insertion-ordered dicts in diagnostics `bindings`
  (cap 24, `__`-prefix filtered) — §3.5/§3.7 call these out;
  differential tests pin them.
- **Scope creep into backends.** Mitigation: M4 explicitly deferred;
  proxying keeps Python authoritative for execution until parity
  harnesses exist for backends too.

## 9. What success looks like

`bench/agent_eval.py` daemon track pointed at `riftd`: identical
tokens/turns/passes (protocol unchanged), wall per task dropping
from ~15-115ms to low-single-digit ms for check-class patches, and
a single static binary an agent harness can spawn anywhere —
`riftd <sock>` / `riftd mcp` — with the Python implementation
remaining the semantics oracle until M4 retires it.
