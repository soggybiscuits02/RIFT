# RIFT invariants

Status: normative

Architecture invariants, canonical owners, and the PR review checklist.
Breaking one of these is a wrong change, however green the tests look.

## Parity

1. **Backend + engine parity.** Python interp ≡ Rust interp ≡ native ≡ WASI:
   byte-identical stdout and trap lines; the Python and Rust CLIs agree
   byte-for-byte on diagnostics, generated C, and agent JSON. Any semantic
   change needs parity coverage in `tests/test_backends.py` (backends) and
   the binary probes in `tests/test_rift.py` (CLI surface). Traps print
   `ERROR <code> <msg> (at <sym>)` to stderr, exit 1.
2. **Never silently degrade.** Unsupported constructs fail loudly (`E300`
   codegen, `E095` threaded/wasm/trace conflicts, `E904` unmocked FFI in
   interp, `E232` prover unknown). A TODO comment is acceptable; a guessed
   stub is not.
3. **UTF-8 byte spans everywhere** — lexer spans, store indexes, NDJSON fix
   offsets (insertion points, splice semantics), and diagnostic columns are
   byte-based. Pinned by `TestUtf8ByteOffsets`; the Rust port mirrors byte
   semantics.
4. **Hash inputs are canonical bytes, never JSON.** Content hash = BLAKE2b-128
   truncated to 16 bytes hex (`store.content_hash`). `ast_projection` output
   is for diffing only, never hashed.
5. **`CACHE_VERSION` bumps on any RIR shape or runtime-semantics change — in
   BOTH engines** (`src/rift/cli.py` and `crates/rift-interp/src/lib.rs`;
   currently `rir-v13`). Stale caches mask lowering bugs. After a bump,
   clear `~/.rift/cache` when probing native builds by hand. (The v0.5
   Rust-only battery deliberately kept `rir-v12`; see spec §11.
   `rir-v13` switched the cache from whole-program bundles to
   per-symbol entries.)
6. **Golden freshness.** AST, `fmt` output, token spans, or diagnostic
   shapes changed → run `python3 tests/export_golden.py` and commit the
   regenerated `tests/golden/corpus.json` (`TestGoldenOracle` fails
   otherwise).

## Engines

7. **Frozen Python, mirrored Rust.** `src/rift/` is frozen at v0.4. The Rust
   port is complete (zero-Python parity on shared surfaces) and both engines
   change together on shared surfaces. Accepted exceptions (v0.5/v0.5.1,
   documented in [spec §11](spec.md)): `std/{proc,regex,db}`, `!Proc`,
   `rift refactor`/`rift_refactor`, `@derive(Sql)`, `inv`, `E154`. A
   Python-side behavioral change without its Rust mirror (or vice versa) is
   a parity bug. Rust must compile and pass `cargo test --release`; never
   add external crates (zero-dependency is a feature — BLAKE2b/JSON are
   in-tree).
8. **Tier-2 zero-config.** `prove` must work via `import z3` when no solver
   binary is on PATH. Unknown → `E232`, never silence; `sat` → `E230` with
   counterexample.
9. **`--release` is a deliberate parity exception.** Release native builds
   skip fuel/depth metering and turn tail-recursive scalar fns into loops
   (TCO); Tier-2-proved fns also skip overflow/div checks. Everything else —
   and all arithmetic traps in unproved code — stays bit-identical. Never
   extend elision beyond `proven`/`total_fns` sets computed from real
   solver results.
10. **Contracts.** The interpreter enforces `req`/`ens`/`old()`
    authoritatively; native lowering (E171/E172) covers straight-line
    contract expressions on regular fns. Expanding native coverage requires
    parity tests; `async` + branching contract expressions stay
    interpreter-enforced until then.

## Measurement

11. **Measurement honesty.** Wall-clock claims only for tools actually
    executed, same machine, same methodology (best-of-N incl. startup).
    No Rust timings without `rustc` (structural/token metrics only,
    labelled). Benchmark receipts follow [bench/README.md](../bench/README.md);
    comparison documents keep their run ID + host labels.

## Error code map (keep new codes in range)

| Range | Meaning |
|---|---|
| E001–E006 | Lexer |
| E010–E013 | Parser |
| E090–E095 | Store/patch guards (`E092` spec lock), `E095` mode conflicts |
| E100–E121 | Tier-0 types (E101 mismatch, E102 unknown name, E110 exhaustiveness, E111 pattern fit, E112 bounds, E120/E121) |
| E128 | Arity mismatch |
| E140–E168 | Ownership/effects/concurrency (`E150` lock order, `E151` disjointness, `E167` await, `E168` `old()` placement) |
| E171/E172 | Contract violations (req/ens) |
| E180s | `@derive` (`E183` typed hole `???`, `E186`/`E187` `@equiv` target, `E188` unhashable Map/Set key) |
| E201/E202/E210 | Missing effect / `!Err(T)` payload drift / secret flow |
| E220/E221 | `@total` missing variant / termination refuted |
| E230/E232 | Tier-2 counterexample / unknown |
| E300 | Codegen unsupported |
| E901–E905 | Runtime: fuel, memory, capability denied, FFI-requires-native, mock miss |

Diagnostics are NDJSON under `--agent` with `have`/`need` and a
machine-applicable `fix` (`{line, col, offset, ins}` — offset is a byte
insertion point) whenever a safe fix exists.
