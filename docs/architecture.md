# RIFT v0.5.1 — Architecture

Two complete implementations of one design: a stdlib-only Python
reference (`src/rift/`) and a zero-dependency Rust port (`crates/`)
shipping as a single static binary. Both run the identical pipeline
and agree byte-for-byte on diagnostics, caches, generated C, and
execution. The design goal is the pipeline shape that makes the
agent-economics properties (canonical text, content-addressed
caching, NDJSON diagnostics, capability sandbox) structural rather
than bolted on.

```
.rf source
  │  lexer.py        indentation tokens, spans, E001–E006
  ▼
parser.py           Pratt parser → arena-style AST (ast_nodes.py)
  │  fmt.py          canonical AST printer (byte-exact, idempotent)
  ▼
types.py            Tier-0 checker: HM-lite unification, interval &
  │                 length lattice, effects, @secret taint, own/~T rules
  ▼
rir.py              RIR lowering (register IR) + passes:
  │                   • Perceus dup/drop + ReuseAlloc fusion
  │                   • coalesced FuelTick at entry + loop headers
  │                   • bounds-check elision from Tier-0 proofs
  ▼
interp.py           RIR executor under runtime.Ctx:
  │                   fuel E901 / mem E902 / caps E903, mocks, .rlog
  ▼
cli.py              rift binary (25 subcommands): init/check/run/
                    sandbox/build/test/equiv/fmt/map/slice/patch/
                    tools/mutate/bindgen/mcp/dev-mcp/daemon/spec/
                    eval/migrate/import-py/import-ts/record/replay
```

Supporting modules: `store.py` (content-addressed item index +
cache), `fuzz.py` (Tier-1 prop/verify), `contracts.py` (req/ens
runtime evaluation), `prove.py` (Tier-2 SMT-LIB2), `equiv.py`
(`@equiv` differential fuzz + Tier-2 fallback), `mutate.py`
(mutation testing), `dialect.py` (Python-accented source tolerance:
warn-and-canonicalize), `devmcp.py` (`rift dev-mcp` + warm daemon,
incl. transactional `rift_tx`), `mcp.py` (`@tool` → MCP stdio),
`bindgen.py` (C headers → `extern fn`), `migrate.py`
(import-py/import-ts/migrate), `spec_text.py` (bundled compact
spec). The Rust crates mirror this 1:1 (see table below).

## Two implementations, one semantics

Python came first (zero setup: stdlib only, runnable anywhere) and
remains the reference oracle. The Rust port (`crates/`, zero
external crates — BLAKE2b and JSON are in-tree) transcribes it
module-for-module; parity is enforced by the golden corpus, the
cross-backend suite (Python interp ≡ Rust interp ≡ native ≡ WASI),
binary-level CLI parity tests, and byte-identical generated C.
`tools/build-rift.sh` produces the single static `rift` binary
(cold start ~2 ms, no interpreter); `rift build --zipapp` packages
the Python toolchain the other way. See [rust-port.md](rust-port.md).

| Python module | Rust crate | Responsibility |
|---|---|---|
| `lexer.py`, `parser.py`, `ast_nodes.py`, `fmt.py`, `ast_projection.py` | `rift-core` (syntax) | tokens, AST, canonical printer, tagged-JSON projection |
| `types.py`, `derive.py`, `dialect.py` | `rift-core` (checker) | Tier-0 checker, `@derive` lowering, dialect tolerance |
| `store.py` | `rift-core` (store) | item index, slice/patch, BLAKE2b content cache |
| `rir.py` | `rift-rir` | RIR lowering + Perceus/fuel passes (byte-identical RIR JSON) |
| `interp.py`, `runtime.py`, `contracts.py`, `fuzz.py`, `prove.py`, `equiv.py`, `mutate.py` | `rift-interp` | interpreter, Ctx runtime, verifier, prover |
| `cgen.py` | `rift-cgen` | RIR → C11 emitter + gcc/zig-cc driver (byte-identical C) |
| `cli.py`, `mcp.py`, `devmcp.py`, `bindgen.py`, `migrate.py`, zipapp | `rift-cli` (+ `riftd`) | static binary: full CLI, MCP servers, daemon, packaging |

The RIR is plain JSON-serialisable dicts precisely so the cache,
both interpreters, both C emitters, and the `--wasm` payload all
consume the *same* IR.

## Key design decisions

**Register IR, honestly labelled.** Expression temporaries are SSA
ValIds; named locals are explicit slots. This avoids Phi-node
machinery at branch merges (a slot store *is* the merge) while
keeping the passes that matter (Perceus, fuel, elision) exact.
Documented in spec.md §9 / rir.py docstring.

**One `Ctx*` indirection.** All effects dispatch through
`runtime.Ctx` (fuel, mem accounting, capability vtable, trace
mode). That single seam gives O(1) `with FS.mock(...)`, sandbox
denial, deterministic record/replay, and MCP firewalls with zero
compiler changes — the same role the pinned hidden-context ABI
plays in the native design.

**Coalesced fuel.** `FuelTick(cost)` is inserted once at function
entry and at loop headers (backedge targets), costing one register
decrement per loop iteration in native code and one dict lookup
here. Deterministic across platforms; traps unwind as `E901`.

**Content-addressed everything.** The item store indexes top-level
symbols by exact byte spans (column-0 invariant). `slice`, `patch`
(`E090` stale-hash guard), `map`, and the RIR cache
(`.rift/cache/shard_<hh>.json`, one entry per top-level fn keyed by
its canonical-formatted text hash + the interface hashes of the
symbols it references + an IR version) all derive from that one
index. A body-only edit rebuilds only its own entry; interface
and type-definition edits rebuild their users. Comment/
whitespace-only edits hash identically and hit cache (hit
entries keep the spans of the run that stored them).

**Diagnostics as protocol.** Every Tier-0 diagnostic carries
`have`/`need` and, where a mechanical edit exists, a `fix`
(byte offset + insertion). `--agent` emits strict one-line NDJSON;
test failures include captured bindings; prop failures include the
shrunk counterexample. The CLI exit-code contract is
0 ok / 1 diagnostics / 2 usage / 3 solver-missing.

**Contracts at every boundary.** `req`/`ens` are checked at every
call (not just entry points) when enforcement is on `run`/`test`/
`mcp`, so a violated precondition surfaces at the call site that
caused it. The fuzzer treats callee-`req` traps as *invalid input*
(skipped), reserving failures for genuine property violations —
and shrinks those to a minimal counterexample.

## Performance shape (measured, this sandbox)

- `rift check` on an example file: ~3ms (incl. Python startup).
- `rift test` on the examples: ~2ms total.
- Cache: second `check` reports 3 hits / 0 misses for the admin
  example; comment-only edits keep hits.

Native codegen: RIR -> C -> gcc (native) and the same C via
`zig cc` (WASI) — `cgen.py` / `rift-cgen`, byte-identical output.
Measured on `bench/fib.rf` (30 x fib(22), best of 5, this sandbox;
see `bench/comparisons/RESULTS.md`): interpreter 10184.4 ms, native 5.6 ms,
native `--release` 1.0 ms (process-start floor), WASI under Node
37.2 ms (scalar-specialized codegen; raw C ≈2 ms) — identical
output on all backends, and identical trap behaviour per spec.md
"Cross-backend semantics". The static Rust binary itself starts
cold in ~2 ms and `check` auto-daemonizes to ~1 ms warm
round-trips, removing interpreter startup from the agent loop. The same harness (`bench/bench.py`)
also tracks the agent metrics: context tokens for an edit task
(raw file vs `rift slice` vs `rift map`, chars as the exact proxy)
and edit-to-diagnosis latency via `rift patch --verify --agent`
(bad edit rejected in ~73ms, file untouched — measured in
`bench/comparisons/RESULTS.md`).

## Roadmap (in order)

Landed: native codegen (RIR → C → gcc/zig-cc) with scalar-signature
specialization and arena allocation, threaded native `par`
(`--threaded`, `pthread_mutex_t`, worker traps deterministically
re-raised at join), the complete Rust port with zero-Python parity
(static binary + byte-identical C + `--emit-c` + `--zipapp`),
`riftd` daemon/MCP serving, warm auto-daemon `check`, Tier-2
`@verify`/`@verify(bv)`/`@total` over the modelled subset plus
compositional callee summaries with fuzz fallback, `@equiv`
differential equivalence, and transactional `rift_tx` patching with
spec locking. (Historical detail: `rust-port.md`.)

Remaining, in order:

1. **Cranelift backend** in the Rust port (JIT for `run`/`test`,
   object for `build`) — the C backend is the working reference and
   would be replaced, not extended, by Cranelift.
2. **Full SMT**: loop invariants, deeper interprocedural summaries,
   array contents beyond lengths, mutual `@total` (today: modelled
   subset + opaque summaries; unmodelled constructs downgrade to
   `unsupported`/`E232`, never silent).
3. **Capability stdlib batteries** (`regex`, `proc`, `db`) behind
   effect tags; today native libraries bind via `extern fn` +
   `--link` (e.g. sqlite3), and `env`/`fs`/`net`/`http`/`clock`/
   `rand` are built in.
4. **Broader native coverage**: branching contract expressions and
   contracts on `async` fns (interpreter-enforced today), unboxed
   slice/struct specialization for vectorizable hot loops.
