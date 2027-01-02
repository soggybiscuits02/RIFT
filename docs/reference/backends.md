# Backends & builds

One program, four execution routes — **locked cross-backend
semantics** (../spec.md "Cross-backend semantics"): the same program
produces the same output (modulo timing/non-determinism sources
themselves, e.g. `clock.now`) on every backend.

## Routes

| Route | How | Notes |
|---|---|---|
| Interpreter | `rift run` | register-IR machine; full surface incl. blame, `record`/`replay` |
| Native | `rift run --native`, `rift build` | RIR → C11 → gcc (or cc/clang); content-cached objects |
| Native threaded | `--threaded` | pthread workers for `par`; rejected with WASI |
| WASI | `rift build --wasm` | zig cc `wasm32-wasi`; manifest JSON beside the module; `std/db` unavailable (`E300`) |

The native/WASI subset is explicit: constructs outside it fail
codegen with `E300` rather than silently changing semantics.
Covered: scalar specialization, maps/sets (dynamic keys), `Result`,
`try`, closures (`callval`, `map`/`filter` callbacks,
`Mutex.with_lock`), payload patterns, the v0.5 battery (native
only).

## Build profiles

```sh
rift build . -o app                 # -O2, fuel/depth metering on
rift build . -o app --release       # -O3, metering elided, TCO on
rift build . -o app --wasm          # wasm32-wasi module + .json manifest
rift build . --emit-c -o app.c      # print C instead of compiling
rift build . --zipapp -o app        # single-file Python-toolchain executable
rift build . --threaded -o app      # pthread par workers
rift build . --link-obj x.o --link httpsoft.o -o app   # extern-fn wiring
rift build . --allow proc:git -o app                   # bake proc grant (native)
```

- `--release` elides fuel/depth metering (traps `E901`/`E163` do
  not fire — a deliberate production profile), turns tail-recursive
  scalar fns into loops, and skips overflow/div checks for
  Tier-2-proved fns.
- `--emit-c` writes the exact C the native driver would compile —
  byte-identical between the Python and Rust emitters for shared
  programs (battery C sections appear only when the battery is
  used). Use it to debug `E300`s: compile the `.c` by hand with gcc
  to see the real error.
- `std/db`: `rift build` auto-appends `-lsqlite3` when `db.*` is
  present (hosts with only `libsqlite3.so.0` retry the versioned
  `-l:` form). The interpreter links sqlite3 at CLI build time via
  a probe (clean stub if unavailable).
- `--allow proc:...` on `build` bakes the grant into the native
  binary; an ungranted native binary denies `proc.run` with `E903`.

## Caches

| Cache | Location | Keyed by |
|---|---|---|
| RIR entries (per-symbol) | `<project>/.rift/cache/` | `CACHE_VERSION` + own formatted text + referenced symbols' interface hashes |
| Native objects | `~/.rift/cache/native/<hash>.o` | generated C + flags + codegen epoch (`native-v1|cg2|opt|threaded|link|csrc`) — shared across projects |
| `run --native` binaries | `<project>/.rift/native/` | entry-key hash + epoch + threaded/link/proc-grant tags |

`RIFT_CACHE_DIR` relocates the native cache; `RIFT_NO_NATIVE_CACHE=1`
disables it. The Rust keys carry a **codegen epoch** (`CGEN_EPOCH`
in `rift-cgen`, bumped whenever compile/link assumptions change),
in both the `.o` key and the `run --native` binary tag — so a
binary upgrade can never reuse a stale object/binary even if only
a runtime helper changed. (The frozen Python engine's keys have
no epoch: crossing engines costs one recompile per C body.)
Still clear both caches (`rm -rf ~/.rift/cache ./.rift`) when
debugging hand-compiled C or bisecting a codegen bug.

## Threading & async (honest limits)

- `--threaded`: real pthread workers; `par` disjointness is
  Tier-0-proven (`E151`) so results are interleaving-independent.
- Stackless `async`/`Task[T]`: lowered to poll-driven tasks,
  deterministic; `verify` blocks explore interleavings in the
  interpreter. True threaded `par` + await-in-expression and
  contracts-on-async-fns are roadmap (SPEC §10).

## Toolchain detection

gcc/cc/clang, zig cc and node are found on PATH at run time;
suites skip cleanly when absent. Tier-2 needs `z3` or `bitwuzla`
on PATH (or a dlopen-able libz3 for the static binary) — absent
solver → exit 3, never a silent pass.
