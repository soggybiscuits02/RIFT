# CLI reference

One binary, one verb-first surface. Rust binary (0.5.0): 26
subcommands. Python reference (0.4.0, frozen): the same minus
`refactor`. Global flags go before the subcommand:
`rift [--agent] [--lock-spec] <command> [args]`.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | success / clean check |
| 1 | diagnostics, test failures, or a failed operation |
| 2 | usage error (bad arguments) |
| 3 | tool unavailable (e.g. `--prove` with no SMT solver on PATH) |

## Global flags & env

- `--agent` (or `RIFT_AGENT=1`): NDJSON output, one object per
  diagnostic (shape below).
- `--lock-spec` (or `RIFT_LOCK_SPEC=1`): refuse edits weakening
  locked contract headers (`E092`).
- `RIFT_NO_DAEMON=1`: `check` skips the warm auto-daemon.
  `RIFT_DAEMON_SOCK`: socket path override.
  `RIFT_FUEL`/`RIFT_MEM`/`RIFT_SEED`: run knobs as env (CLI flags win).
  `RIFT_NO_NATIVE_CACHE=1`, `RIFT_CACHE_DIR`: native object cache.

## Subcommands

| Command | Args / key flags | Purpose |
|---|---|---|
| `init [dir]` | | scaffold `main.rf` + `rift.rf` |
| `check [target]` | `--prove [--emit-smt]`, `--fix [--dry-run]`, `--no-daemon` | Tier-0 check (auto-daemonized); `--prove` adds Tier-2 |
| `run [target]` | `--native` \| `--threaded`, `--fuel`, `--mem`, `--seed`, `--allow`, `--link`, `--link-obj`, `--blame` | interpreted by default; `--native` compiles+caches+runs |
| `sandbox [target]` | run flags | interpreted run, sandbox on (net denied, fs rooted) |
| `record [target]` | `--out trace.rlog` | run and capture a trace |
| `replay [target]` | `--trace trace.rlog` | deterministic re-execution |
| `test [target] [filter]` | `--fuel`, `--iterations`, `--blame` | run test/prop/verify suites |
| `equiv [target] <old> <new>` | `--all`, `--prove`, `--fuel`, `--iterations`, `--seed` | differential equivalence (fuzz + optional Tier-2) |
| `build [target]` | `-o out`, `--release`, `--wasm`, `--threaded`, `--emit-c`, `--zipapp` \| `--lib`, `--link`, `--link-obj`, `--allow` | native binary (default), WASI module, C source, or zipapp |
| `fmt [files...]` | `--check`, `--stdout` (`-` = stdin) | canonical idempotent formatting |
| `map [target]` | `--level full\|modules`, `--module M`, `--query Q` | symbol skeleton |
| `impact <symbol> [target]` | | callers + transitive dependents + affected tests |
| `slice <symbol> [target]` | | self-contained source buffer for one symbol |
| `patch <symbol> [target]` | `--expect-hash H`, `--from FILE` \| `-`, `--verify` | replace one symbol; `--verify` Tier-0-checks before writing |
| `refactor rename <symbol> <new> [target]` | `--dry-run`, `--no-verify` | **Rust only** — whole-program verified rename |
| `refactor add-param <symbol> '<name: Type>' <default> [target]` | `--position start\|end`, `--dry-run`, `--no-verify` | **Rust only** — add a parameter + default at every call site, verified |
| `refactor change-ret <symbol> <new-type> [target]` | `--dry-run`, `--no-verify` | **Rust only** — rewrite declared return type, verified |
| `mutate [symbol] [target]` | `--max-mutants N` | surviving mutants only |
| `eval <expr...>` | `--fuel` | one-shot expression evaluation |
| `spec` | `--compact` | bundled 1-file agent spec |
| `daemon <socket> [target]` | | dev-mcp handlers over a unix socket (newline JSON) |
| `dev-mcp [target]` | | dev-mcp tools over MCP stdio ([tools](devmcp-tools.md)) |
| `tools [target]` | `--format mcp\|openai\|anthropic\|jsonschema` | export `@tool` fns for an agent SDK |
| `mcp [target]` | `--schema` | `@tool` pub fns as an MCP server over stdio |
| `bindgen <header.h>` | `-o out` | C header → `extern fn` declarations |
| `migrate [target]` | `--to V`, `--apply` | scripted rewrites (dry run by default) |
| `import-py <file.py>` | `-o out` | Python subset → RIFT scaffold |
| `import-ts <file.ts>` | `-o out` | TypeScript subset → RIFT scaffold |

## Agent (NDJSON) diagnostic shape

`check --agent` (and test failures) emit one JSON object per line:

```json
{"id":"E201","loc":"app.rf:2:3","sym":"app::main","msg":"missing effect !IO in function signature","have":"pure","need":"!IO","fix":{"line":2,"col":3,"offset":9,"ins":" !IO"}}
```

Fields: `id` (E-code), `loc` (`file:line:col`, byte-based),
`sym` (owning symbol), `msg`, `have`/`need` (checker projections),
`fix` (`line`/`col`/`offset` + insertion text `ins`) when a safe
fix exists. A clean `--agent` check emits a single summary row
`{"ok":true,...}` (**without** an `id` field — branch on `ok`).
Timestamps (`ms`) appear in summary rows; normalize them out when
diffing.

## Common run flags

```sh
rift run . --fuel 100000 --mem 67108864 --seed 42
rift run . --allow fs:/data --allow net --allow proc:git,ls
rift run --native .          # compile (cached) then execute natively
rift run --threaded .        # native with pthread par workers
RIFT_FUEL=100000 rift run .  # env equivalents exist for fuel/mem/seed
```

See [backends](backends.md) for build profiles and caches, and
[stdlib](stdlib.md) for what `--allow` actually gates.
