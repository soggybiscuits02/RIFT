# RIFT v0.1 — Architecture

A complete, working compiler pipeline in a single stdlib-only Python
package (`src/rift/`), structured so each module maps 1:1 onto the
planned Rust crates. The design goal is the pipeline shape that makes
the agent-economics properties (canonical text, content-addressed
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
cli.py              rift binary: check/run/test/sandbox/build/fmt/
                    map/slice/patch/record/replay/mcp/spec/eval/...
```

Supporting modules: `store.py` (content-addressed item index +
cache), `fuzz.py` (Tier-1 prop/verify), `contracts.py` (req/ens
runtime evaluation), `prove.py` (Tier-2 SMT-LIB2), `mcp.py`
(`@tool` → MCP stdio), `migrate.py` (import-py/import-ts/migrate),
`spec_text.py` (bundled compact spec).

## Why Python for v0.1

The sandbox that produced this codebase has no Rust toolchain, and
RIFT's own axiom #1 is *zero setup*. Stdlib Python is the fastest
path to a genuinely runnable, testable compiler on any machine.
Every module is deliberately dependency-free and mirrors the Rust
crate it will become:

| Python module | Rust crate (roadmap) | Responsibility |
|---|---|---|
| `lexer.py`, `parser.py`, `ast_nodes.py`, `fmt.py` | `rift-syntax` | tokens, AST, canonical printer |
| `types.py` | `rift-types` | Tier-0 checker |
| `rir.py` | `rift-rir` | RIR + Perceus/fuel passes |
| `interp.py`, `runtime.py` | `rift-rt` + `rift-codegen` | Ctx runtime; interpreter today, Cranelift JIT in the same seat tomorrow |
| `store.py` | `rift-store` | item index, slice/patch, BLAKE2b content cache (BLAKE3 in Rust) |
| `fuzz.py`, `prove.py` | `rift-verify` | Tier-1/Tier-2 |
| `cli.py`, `mcp.py`, `migrate.py` | `rift-cli`, `rift-mcp` | binary + agent surfaces |

The RIR is plain JSON-serialisable dicts precisely so the cache,
the `--wasm` payload, and a future Cranelift backend all consume
the *same* IR.

## Key design decisions

**Register IR, honestly labelled.** Expression temporaries are SSA
ValIds; named locals are explicit slots. This avoids Phi-node
machinery at branch merges (a slot store *is* the merge) while
keeping the passes that matter (Perceus, fuel, elision) exact.
Documented in SPEC.md §9 / rir.py docstring.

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
(`.rift/cache/bundle_<hash>.json`, keyed by canonical-formatted
item hashes + an IR version) all derive from that one index.
Comment/whitespace-only edits hash identically and hit cache.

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

These are interpreter numbers; the architecture's latency claims
(Cranelift JIT <30ms) belong to the Rust port roadmap in SPEC.md
§10 and are **not** claimed for v0.1. Native codegen exists today:
RIR -> C -> gcc (native) and the same C via `zig cc` (WASI) —
`cgen.py`. Measured on `bench/fib.rf` (30 x fib(22), best of 5,
this sandbox; see `bench/RESULTS.md`): interpreter
10993.8 ms, native 5.6 ms, WASI under Node 38.0 ms (scalar-specialized
codegen; raw C ≈2 ms) — identical output on
all three, and identical trap behaviour per SPEC.md
"Cross-backend semantics". The same harness (`bench/bench.py`)
also tracks the agent metrics: context tokens for an edit task
(raw file vs `rift slice` vs `rift map`, chars as the exact proxy)
and edit-to-diagnosis latency via `rift patch --verify --agent`
(bad edit rejected in ~73ms, file untouched — measured in
`bench/RESULTS.md`).

## Roadmap (in order)

1. Native codegen v2: RIR → Cranelift (JIT for `run`/`test`,
   object for `build`) in the Rust port. The v0.1 C backend
   (gcc native + zig WASI, `cgen.py`) is the working reference.
   Interim throughput work in `cgen.py`: `Val` structs bump-allocate
   from a per-thread arena (generated code never frees `Val`s;
   memory accounting stays logical), measured 2026-12-29 on this
   sandbox (best-of-5, bench/fib.rf): native 369.5→240.8ms across
   machines/runs is NOT the claim — same-machine arena-vs-calloc was
   ~1.4x, and WASI improved 2411.9→344.5ms in the regenerated table
   (wasi-libc calloc dominated). **Scalar-signature specialization
   landed**: fns with all-scalar signatures (`i64/u64/f64/bool`) and
   scalar-only RIR bodies (conservative eligibility fixpoint; dead
   blocks excluded via reachability) get unboxed `_s` C helpers with
   checked arithmetic, behind thin `Val` adapters — measured
   2026-12-29 (best-of-5 incl. startup): native 240.8→5.6ms, WASI
   344.5→38.0ms on bench/fib.rf; raw C `-O2` reference ≈2ms.
   `req`/`ens`/`old()` also lowered to native guards
   (`contractcheck`/`snapcopy`, spliced at entry/exit; straight-line
   contract exprs on regular fns), closing the last backend parity
   hole except `async` + branching contract expressions.
2. Rust port crate-by-crate per the table above (the Python
   implementation is the reference semantics + test oracle).
3. SMT: Tier-2 landed for the modelled subset (`@verify` QF_LIA
   length/slice axioms + `@verify(bv)` QF_BV overflow obligations,
   `E230` counterexamples, `E232` timeouts, `old()` snapshots);
   remaining: full functional translation (loop invariants,
   interprocedural summaries, array contents). `@total(dec x)`
   termination landing: direct self-calls must decrease the measure,
   whiles decrease it or raise a counter to a fixed bound (`E221`
   counterexamples); mutual recursion is unsupported, loudly.
4. Threaded native `par` — **landed** (`--threaded`, native only):
   cgen extracts each par branch's block range into its own C
   function run on a pthread (`pthread_create`/`pthread_join`),
   with a per-branch arg struct (slot pointers + captured registers)
   and per-thread fuel/memory state merged back at join; `Mutex`
   becomes a real `pthread_mutex_t`. Sequential remains the default
   everywhere (deterministic `.rlog` replay); `--threaded` combined
   with `--wasm`/`--trace`/`record`/`replay` fails loudly (`E095`).
   Worker traps (`E901`/`E902`/`E152`/…) record into the branch arg
   header (`tp_on_worker_trap` hook in `trap_now`, `pthread_exit`)
   and re-trap deterministically at join in branch order.
   (`par`/`Mutex[@lvl]` lower with Tier-0 E150/E151 checks and
   interpreter interleaving exploration; stackless `async` lowers
   to poll state machines; `@derive` lowers AST-to-AST in
   `prepare_program`.)
5. `riftd` daemon + LMDB store replacing the file cache.
