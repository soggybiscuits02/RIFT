# RIFT Rust port — crate guide

The Rust workspace in this directory is a **complete port** of the
Python reference (`../src/rift/`) with zero-Python parity: the
static `rift` binary and `riftd` daemon produce byte-identical
diagnostics, caches, generated C, and execution results to the
Python toolchain on every surface. Status, parity contract, and
history live in [`../RUST_PORT.md`](../RUST_PORT.md); this file is
the practical map — what each crate owns, how to build and test,
and the rules that keep the two engines from drifting apart.

## Workspace map

| Crate | Kind | Responsibility | Python counterpart |
|---|---|---|---|
| `rift-core` | lib | lexer, parser, AST, canonical `fmt`, Tier-0 checker, `@derive` lowering, dialect tolerance, content-addressed store, BLAKE2b-128 + JSON in-tree, token-based rename planner (`refactor.rs`, v0.5) | `lexer.py`, `parser.py`, `ast_nodes.py`, `fmt.py`, `types.py`, `derive.py`, `dialect.py`, `store.py`, `ast_projection.py` |
| `rift-rir` | lib | RIR lowering + Perceus dup/drop & fuel passes (byte-identical RIR JSON) | `rir.py` |
| `rift-interp` | lib | RIR interpreter (Python-semantics values), contracts, Tier-1 fuzz/verify, Tier-2 SMT prover, `@equiv`, mutation testing, causal `--blame` ring; owns `CACHE_VERSION`; v0.5 battery: PikeVM `regex_engine.rs`, SQLite FFI `db.rs` (+ `build.rs` link probe) | `interp.py`, `runtime.py`, `contracts.py`, `fuzz.py`, `prove.py`, `equiv.py`, `mutate.py` |
| `rift-cgen` | lib | RIR → C11 emitter (byte-identical C, incl. `--emit-c`), scalar specialization, threaded `par`, FFI marshalling, gcc/zig-cc driver; v0.5 feature-gated battery C sections (`runtime_{proc,regex,db}_c.txt`, emitted only when used) | `cgen.py` |
| `rift-cli` | **bin `rift`** | the single static CLI binary: all 25 shared subcommands + `refactor` (v0.5, 26 total), MCP `@tool` server, `tools` export, `bindgen`, `migrate`, `import-py`/`import-ts`, `--zipapp` packaging | `cli.py`, `mcp.py`, `bindgen.py`, `migrate.py` |
| `riftd` | lib + **bin `riftd`** | warm daemon (unix socket) + `dev-mcp` MCP server incl. transactional `rift_tx` | `devmcp.py` (daemon parts) |

Key files when you need them:

- `rift-core/src/{span,lexer,ast,parser,fmt,diag,types,derive,
  dialect,store,hash,json,loader,projection,refactor}.rs` —
  `types.rs` is the Tier-0 checker (the parity-critical file);
  `tests/corpus.rs` in the same crate checks the golden corpus.
- `rift-interp/src/{machine,val,trap,runtime,contracts,fuzz,
  testrun,equiv,mutate,prove,smt,rng,pyjson,regex_engine,db}.rs` —
  `machine.rs` is the executor (incl. blame ring); `smt.rs` is the
  solver transport (PATH binary, else dlopen of libz3);
  `build.rs` probes for linkable sqlite3 (`-lsqlite3`, else a
  linker-script `INPUT(...)` shim for the versioned soname; clean
  stub cfg otherwise — never dlopen).
- `rift-cgen/src/{gen,inst,scalar,par,ffi,runtime}.rs` plus the
  shared C runtime texts `runtime_c.txt` /
  `runtime_thread_c.txt` (embedded verbatim) and the v0.5
  feature-gated `runtime_proc_c.txt` / `runtime_regex_c.txt` /
  `runtime_db_c.txt`.
- `rift-cli/src/{main,mcp,bindgen,migrate,zipapp}.rs` —
  `main.rs` holds `VERSION` and the auto-daemon client;
  `spec_compact.txt` is the Rust `rift spec` text (v0.5: the
  Python spec body plus a Rust-only addendum; `src/rift/
  spec_text.py` stays frozen at v0.4).
- `riftd/src/{server,devmcp}.rs` — socket server + tool handlers.

## Build & test

```sh
./scripts/install-rust.sh     # once, if cargo is absent (pinned 1.88.0 -> ~/.local/rust-1.88.0)
export PATH="$HOME/.local/rust-1.88.0/bin:$PATH"

./scripts/build-rift.sh       # static glibc binary (falls back to dynamic) -> target/release/rift
cargo build --release -p rift-cli -p riftd    # just the two binaries, dynamic
cargo test --release                          # whole workspace
cargo test -p rift-core                       # one crate
```

- **Zero external crates.** Everything builds offline from std;
  BLAKE2b (`rift-core/src/hash.rs`) and JSON (`json.rs`, plus
  CPython-compatible `pyjson.rs` in `rift-interp`) are in-tree.
  Adding a dependency needs explicit justification — the
  static-binary story depends on it.
- **Test-time tools** (detected at runtime, suites skip cleanly
  without them): `gcc/cc/clang` (native backend), `zig` on PATH
  (`pip install ziglang`, WASI builds), `node` (WASI execution in
  tests), and a solver for Tier-2 (`z3`/`bitwuzla`/`cvc5` binary,
  or the `z3-solver` pip package — the static binary dlopens its
  libz3; with neither, `--prove` exits 3 by design).
- **Parity suites on the Python side** exercise this binary when
  present: `tests/test_backends.py` (Python interp ≡ Rust interp ≡
  native ≡ WASI; needs `target/release/rift` + zig) and the binary
  probes in `tests/test_rift.py` (`TestRiftCli`: CLI byte-parity,
  daemon, `--emit-c` C bytes, zipapp, `riftd` `rift_tx`/`rift_equiv`).

## Parity rules (non-negotiable)

1. **Python is the oracle.** A behavioral change lands in *both*
   engines in the same commit, with parity tests. One-sided drift
   is a bug by definition (see `../AGENTS.md` §4). **Exception
   (v0.5):** the `std/{proc,regex,db}` battery, `!Proc`, payload-enum
   construction for builtin `DbVal`, `rift refactor`, and the
   `rift_refactor` tool are Rust-binary-only; `src/rift/` is frozen
   at v0.4. **v0.5.1 adds** (likewise Rust-binary-only): `@derive(Sql)`,
   `inv` loop invariants, Tier-0 `E154` held-lock tracking for
   `Mutex.get/.set`, the extra dialect reflexes (`nil`, match-arm
   `=>`, trailing `;`), and `rift_refactor` ops
   `add_param`/`change_ret`. Byte-identity still holds on every
   shared surface (battery-free C included — battery C sections
   are feature-gated).
2. **Byte spans everywhere; hash inputs are canonical bytes, never
   JSON.** Store hashes cover `fmt` output text; the AST
   projection is a diffing artifact only.
3. **`CACHE_VERSION` bumps in lockstep** — `src/rift/cli.py` and
   `rift-interp/src/lib.rs` (currently `rir-v12`) — on any RIR
   shape or runtime-semantics change. After bumping, clear
   `~/.rift/cache` when probing native builds by hand. (v0.5 kept
   `rir-v12` deliberately: the v0.4 RIR is a strict subset of the
   new shape, and battery programs cannot be checked by the frozen
   Python engine at all, so shared bundles stay valid.)
4. **Generated C is byte-identical.** Check with
   `rift build --emit-c` on both engines + `cmp`, and compile the
   result.
5. **Golden freshness:** AST/`fmt`/diagnostic changes →
   `python3 tests/export_golden.py` and commit the regenerated
   `tests/golden/corpus.json` (Rust `corpus.rs` reads the same file).
6. **Accepted divergences** (do not "fix" without updating
   `../RUST_PORT.md`): `import-py` on a missing file (Python
   traceback vs clean error); zipapp archive bytes (entries,
   bundle, and behavior identical); z3 counterexample *values*
   for underdetermined models (statuses agree); Rust-only v0.5
   surfaces (battery names appear in Rust did-you-mean candidates,
   `rift --version`/`spec`/dev-mcp tool list differ — 26
   subcommands / 10 tools in Rust vs 25 / 9 in Python); v0.5.1
   Rust-only syntax (`inv`, `@derive(Sql)`) is a parse/derive
   error on the frozen Python engine, Rust `E154` is stricter
   than Python's checker (lock-guarded code — e.g. the updated
   `examples/par.rf` — is accepted by both), and the extended
   dialect reflexes only fire on parse failure, so canonical
   programs are never rewritten on either engine; Rust cgen
   unboxed `~[T]` scalar path (flat `(elems, len, cap)` storage in
   scalar-path fns; emitted C differs from the Python emitter
   only for programs engaging it — feature-gated UL runtime
   section, behavior identical, adapter copy-back preserves
   mutation visibility; see SPEC.md sec.11); native
   object-cache keys (Rust mixes `CGEN_EPOCH` — currently `cg2` —
   into `compile_c`'s `.o` key and the `run --native` binary tag
   — the frozen Python key has no epoch, so crossing engines
   recompiles once per C body; results identical).

## Version bumps (checklist)

All of these carry the release version — update together:

- `crates/*/Cargo.toml` (`version = "0.5.1"` in each of the 6 crates)
- `crates/rift-cli/src/main.rs` (`const VERSION`)
- `crates/rift-cli/src/mcp.rs` (serverInfo) and
  `crates/riftd/src/server.rs` (dev-mcp `serverInfo`)
- Python stays frozen at `0.4.0` (`src/rift/__init__.py`, `src/rift/mcp.py`)
  until a deliberate unfreeze; `CACHE_VERSION` (`rir-v12`) is *not*
  part of the version bump while the frozen engine shares bundles.

## Troubleshooting

- **Stale daemon after a rebuild** serves old code: kill by PID —
  `for p in $(pgrep -x riftd); do kill $p; done` — then remove
  `/tmp/rift-daemon-*.sock`. Never `pkill -f "rift daemon"`
  (matches your own shell). The on-disk RIR cache
  (`~/.rift/cache`, keyed by source hash + `CACHE_VERSION`) can
  similarly mask codegen/checker changes while probing — clear
  it (and `./.rift`) when a rebuild seems to have no effect.
- **Native build fails `E300` but interp runs fine:** clear caches
  (`rm -rf ~/.rift/cache ./.rift`), then compile the cached C in
  `~/.rift/cache/native/<hash>.c` with gcc directly — the CLI
  truncates diagnostics, gcc shows the real error.
- **WASI tests error `E300 … zig`:** put zig on PATH
  (`pip install ziglang`, symlink `ziglang/zig`).
- **`--prove` exits 3:** no solver found — install `z3` or
  `pip install z3-solver` (the binary dlopens its libz3).

## See also

`../RUST_PORT.md` (status + parity contract + history) ·
`../SPEC.md` (language definition) · `../ARCHITECTURE.md`
(design) · `../AGENTS.md` (invariants, incl. Rust parity) ·
`../README.md` §"Integrating into your harness" (how agents and
harnesses consume all of this).
