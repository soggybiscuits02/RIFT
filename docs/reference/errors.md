# Error codes

Every diagnostic carries a stable `E###` code (agent rows expose
it as `id`). Codes are grouped by phase; the table lists every
code with defined semantics in ../spec.md §7 and the implementations.
Treat unknown codes in a range by the range's family.

## E000–E099 — lex / parse / editing guards

| Code | Meaning |
|---|---|
| `E000` | load failure (e.g. no `.rf` files found for a target) |
| `E001`–`E013` | lexical/parse errors (`E002` tab indentation; `E010` shape errors — wrong effect placement, missing `:`/`->`/`,`…) |
| `E090` | stale-edit guard: patch `expect_hash` mismatch / patch rejected (msg has detail) |
| `E091` | symbol not found (`slice`/`patch`/`refactor`/tools) |
| `E092` | spec-lock violation: edit would weaken a locked `req`/`ens`/`@total`/`@verify`/`@equiv` header |
| `E095` | CLI mode conflict (incompatible flag combinations) |
| `E099` | reserved end of range |

## E100–E199 — types, refinements, ownership, runtime contracts

| Code | Meaning |
|---|---|
| `E104` | unknown function/name (rows carry did-you-mean `candidates`) |
| `E110` | non-exhaustive match |
| `E111` | pattern/subject mismatch (incl. binding a payload on a payload-less variant) |
| `E112` | index bounds unproven at Tier-0 — add a `req` guard or branch |
| `E121` | assignment to an immutable (`let`) binding |
| `E140` | second-class `~T` escape (returned/stored in heap types) |
| `E141` | use after move |
| `E150` | lock-order inversion (`Mutex` levels) |
| `E151` | `par` branch overlap / field-shape violation (e.g. no such field) |
| `E152` | bad regex pattern (Rust binary; fallible trap) |
| `E154` | mutex lock not held for `get`/`set`, or held at fn exit (Rust binary; use `lock()`/`with_lock`) |
| `E160` | `json.decode` failure (fallible trap) |
| `E162` | unresolvable call at run time (internal; surfaced for malformed bundles) |
| `E166` | lock operation on a non-mutex value |
| `E167` | `await` shape violation |
| `E168` | `old()` used outside `ens` |
| `E171` | `req` contract violated at run time |
| `E172` | `ens` contract violated at run time |
| `E180` | unsupported `@derive` target/trait |
| `E183` | typed hole `???` could not be resolved (expected type + candidates printed) |
| `E184`/`E185` | `Result`/`try` shape errors |
| `E186`/`E187` | `@equiv` target malformed / self-referential |
| `E188` | unhashable map/set key |
| other `E1xx` | same family (name resolution, conversion, contract machinery) — read the `msg` |

## E200–E299 — effects, taint, proofs

| Code | Meaning |
|---|---|
| `E201` | missing effect on signature (agent `fix.ins` inserts the tag) |
| `E202` | `!Err(T)` drift — return type is not `Result[_, T]` |
| `E210` | `@secret` value flows into a sink — wrap with `redact(...)` |
| `E220` | `@total` missing its `dec` variant |
| `E221` | termination refuted by Tier-2 (counterexample attached) |
| `E230` | SMT refutation — counterexample model attached |
| `E232` | SMT unknown (timeout/unmodelled) — **not** a pass; fall back to fuzz evidence |

## E300 — codegen subset

| Code | Meaning |
|---|---|
| `E300` | construct outside the native/WASI subset, or missing build tool (gcc/zig). Native constructs fail loudly here instead of drifting. `std/db` on `--wasm` is `E300`. |

## E900–E999 — runtime sandbox

| Code | Meaning |
|---|---|
| `E901` | fuel exhausted |
| `E902` | memory limit exceeded |
| `E903` | capability denied (no grant: sandbox net/fs-root, `--allow proc` absent, …) — fallible where the API is fallible (proc/db) |
| `E904` | I/O or external failure (fs/net read, spawn failure, sqlite errors, closed db handle) — fallible trap on the battery APIs |
| `E905` | mock miss: no `*.mock` entry for the key (also `E905`-class for net mocks) |

## Exit codes (CLI, not diagnostics)

| Code | Meaning |
|---|---|
| 0 | success / clean |
| 1 | diagnostics or failed operation |
| 2 | usage error |
| 3 | required external tool unavailable (SMT solver for `--prove`) |

## Acting on codes (agent recipe)

- `E090` → re-`slice` the symbol, take the fresh hash, retry.
- `E201` → apply the row's `fix.ins` (or `check --fix`/`auto_fix`).
- `E112` → add `req i < xs.len()` matching the diagnostic's hint.
- `E210` → wrap the sink argument in `redact(...)` (only if the
  content truly must not reach the sink).
- `E230`/`E221` → the attached counterexample is a concrete
  failing input — reproduce it as a `test` first, then fix.
- `E232` → strengthen with Tier-1 tests; do not claim proof.
- `E903` → add the grant (`--allow …`) or a mock scope; never
  bypass by shelling out.
