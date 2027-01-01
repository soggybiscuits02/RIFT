# RIFT v0.4 — Locked Specification

Status: normative (v0.4 language definition; v0.5.x Rust-only divergences in §11).

RIFT is a programming language optimized for AI coding agents: minimal
tokens, canonical byte-exact formatting, explicit effects/contracts,
tiered verification, and a single-binary toolchain (`rift`).

This document is the normative v0.4 spec for the implementations in
`src/rift/` (Python reference) and `crates/` (Rust port) — both
byte-identical on every shared surface (see rust-port.md). Where the
implementation is a deliberate subset, it says so under
*limitations* (§10). **v0.5** (Rust binary `0.5.0`; the Python engine
stays frozen at v0.4) adds Rust-only surfaces — the
`std/{proc,regex,db}` battery, the `!Proc` effect, whole-program
rename refactor, and eleventh dev-mcp tool(s) — specified in §11.
Byte-identity continues to hold everywhere both engines exist.

## 1. Lexical structure

- Source is UTF-8. Indentation is significant: **2 spaces** per level.
  Tabs are `E002`; odd indentation is `E003`; inconsistent dedent `E004`.
- `#` comments run to end of line. Blank/comment-only lines emit no
  indent tokens.
- Strings: `"..."` with escapes `\" \\ \n \t \r`; `"""..."""` raw
  multiline. Unterminated string is `E005`.
- Integers decimal with `_` separators (overflow `E006`); floats `1.5`.
- **20 hard keywords** (cannot be identifiers):
  `fn let mut type enum if else for in match ret use pub test prop req ens with as await`
- **Contextual keywords** (act as keywords only in their slot):
  `where own verify old extern async par` (+ parser-contextual
  `while`, `assert`).
- Sigils: `?` propagate/optional, `!` effect or force-unwrap, `@`
  attribute/capability, `~` borrow view, `..`/`..=` ranges.
- No semicolons. Blocks open with `:` + newline + indent; they close
  by dedent. Braces are only for dict literals and inline type/enum
  shorthand, never for blocks.

## 2. Grammar (core)

```ebnf
File       := Import* TopItem*
Import     := "use" Ident ("/" Ident)* ("/{" PathList "}")? NEWLINE
TopItem    := Attr* ("pub")? (FnDef | TypeDef | EnumDef | TestDef)
Attr       := "@" Ident ("(" ArgList ")")? NEWLINE
FnDef      := "fn" Ident Generics? "(" Params ")" ("->" Type)? Effects? ":" Block
Generics   := "[" Ident (":" Type)? ("," Ident (":" Type)?)* "]"
Params     := Param ("," Param)*
Param      := Attr* ("~" | "own")? Ident (":" Type)?
Effects    := "!" Ident ("," Ident)*        # "!Err" may carry "(Type)": !Err(T)
Block      := NEWLINE INDENT Contract* Stmt* DEDENT
Contract   := ("req" | "ens") Expr NEWLINE
TypeDef    := "type" Ident ":" (StructBlock | "{" Fields "}" | Type ("where" Expr)?)
EnumDef    := "enum" Ident ":" (VariantsBlock | Variant ("," Variant)*)
TestDef    := ("test" | "prop" | "verify") Str ("(" Params ")")? ":" Block
Type       := ("~" | "own")? (Prim | "[" Type "]" | "enum" "[" Idents "]"
              | "vec" "[" Type "," Int "]" | Ident ("[" TypeArgs "]")?) "?"?
              | "fn" "(" (Type ("," Type)*)? ")" "->" Type
Stmt       := "let" Bind | "mut" Bind | "ret" Expr? | "if" Expr ":" Block ("else" (":" Block | If))?
            | "for" Ident "in" Expr ":" Block | "while" Expr ":" Block
            | "match" Expr ":" CaseBlock | "with" Expr ":" Block
            | "assert" Expr | Assign | Expr
Case       := Pattern "->" (Expr NEWLINE | ":" Block)
Pattern    := "_" | LowerIdent | UpperIdent | Int | Float | Str | "true" | "false" | "None"
              | UpperIdent "(" (Pattern | "_") ")"   # payload: Ok(v) Err(e) Some(x)
Expr       := OrExpr with Pratt precedence:
  or < and < range(.., ..=) < == != < < <= > >= < + - < * / % & ^ < unary(!,-,not) < postfix
Postfix    := "?" | "!" | "(" Args ")" | "[" Expr "]" | "." Ident | "[" TypeArgs "]" "(" Args ")"
Atom       := literal | Ident | "(" Expr ")" | "[" ExprList "]" | "{" Pairs "}"
            | "|" Params "|" Expr | "match" ... | "old" "(" Expr ")"
```

Contracts (`req`/`ens`) are the first indented lines of a function
body. `ens` binds `res` (the result) and `old(x)` (pre-call value).

## 3. Types

Primitives: `u8 u16 u32 u64 i8 i16 i32 i64 f32 f64 bool str bytes void`.
Composites: `[T]`, `T?`, `~[T]`, `own T`, `vec[T, N]`, `Map[K, V]`,
`Set[T]`, `Result[T, E]`, named structs, named/inline enums, refined
aliases, and function types `fn(T1, T2) -> R` (empty params `fn() -> R`).

- **Boundary signatures are explicit**: every parameter needs a type
  (`E120` otherwise). Bodies use HM-lite local inference with
  unification.
- **Refinements**: `type Port: u16 where 1..=65535`,
  `type NonEmpty: str where _.len() > 0`. Tier-0 proves assignments
  with the interval/length lattice; unprovable -> `E112`. A runtime
  constructor check (`refine` RIR op) re-validates at runtime.
- **Generics**: `fn sort[T: Ord](xs: ~[T])` — parsed, bounds recorded;
  execution is type-erased (monomorphisation is a native-codegen
  concern, roadmap).
- Structs are nominal; construction is positional `Item("a", 1.0)`.
  Enum values are bare variants; `Some(x)`/`None` are the `T?` values
  (runtime: raw value / `None`). Qualified variants (`Color.Red`)
  work as values and in patterns.
- **Function values**: a named `fn` used as a value denotes a closure
  over it (`let g = inc`, `apply(inc, 41)`); parameters, `let`
  annotations, and struct fields may be typed `fn(T...) -> R`, and a
  fn-typed field is callable (`b.f(x)`). Calls are checked against
  the annotated signature (`E101` on mismatch). Match patterns may
  bind payloads: `Ok(v)`, `Err(e)`, `Some(x)` (with `_` discarding);
  a payload pattern on a payload-less variant or a scalar subject
  is `E111`, a missing variant is `E110`.
- **Maps, sets, results**: `Map[K, V]` literals use `{k: v, ...}`
  (`{}` is an empty map), `Set[T]` literals use `{a, b, ...}`; indexing
  a map by a missing key traps `E150` (`key not found: <repr>`), and
  map methods are `get` (returns `V?`), `keys`, `values`, `contains`,
  `insert` (true iff the key is new), `remove` (true iff removed),
  and `get(k, default)` (the default when absent; plain `get(k)`
  returns `V?`); set methods are `contains`, `insert`, `add` (alias
  of `insert`), `remove`, `keys`. Sets are
  maps to `true` at runtime. `Result[T, E]` values are built with
  `Ok(x)` / `Err(e)` (unless user fns of those names exist); methods
  `is_ok`, `is_err`, `unwrap_or(d)`. The prefix `try e` (E184 unless
  `e` and the enclosing return type are both `Result[_, E]` with
  matching `E`) unwraps an `Ok` payload, returns an `Err` unchanged,
  and converts a fallible trap raised inside `e` into a synthetic
  `Err({code, msg})` value; `?` on a `Result` is `E185` (use `try`).
- **Derives**: `@derive(Eq, Hash, Json, Cli[, Sql])` on a struct type
  (and `Eq`, `Hash`, `Json` on a payload-less enum) lowers
  (AST-to-AST, in `prepare_program`) to generated functions
  `Type__eq` / `Type__hash` / `Type__to_json` / `Type__from_json` /
  `Type__to_cli` / `Type__from_cli` / `Type__create_sql` /
  `Type__insert_sql` / `Type__to_sql_params` / `Type__from_row`, callable directly or via methods
  (`a.eq(b)`, `a.hash()`, `a.to_json()`, `a.to_cli()`) and static
  constructors (`Type.from_json(s)`, `Type.from_cli(args)`).
  `Eq` is fieldwise structural equality (name equality on enums);
  `Hash` is FNV-1a over a
  canonical tagged encoding (63-bit, identical on every backend;
  also available as the pure builtin `hash(x)`); `Json` delegates to
  `json.encode` / `json.decode[Type]` (`from_json` returns `T?`,
  `None` on malformed input); `Cli` emits `--field value` token
  pairs in declaration order and parses them back in any order
  (each field required exactly once; `None` on unknown/missing
  flags or bad values; scalar fields are raw tokens, list/struct/
  opt fields are JSON tokens, `None` shows as `null`). `Sql`
  (Rust binary only) on flat scalar structs (int/float/bool/str
  fields, each optionally `?`) generates `Type.create_sql()` /
  `Type.insert_sql()` (parameterized) / `a.to_sql_params() ->
  [DbVal]` / `Type.from_row(row) -> Type?` over `std/db` (table =
  snake_cased type name; columns = fields, all nullable; `u64`
  values above `i64::MAX` wrap at the db boundary). Unknown
  traits, non-struct/enum targets, `Cli`/`Sql` on an enum, `Sql`
  on non-scalar fields,
  hand-written collisions
  with generated names, and calling a derive that was not declared
  are `E180`/`E103` diagnostics, never silent no-ops.
- **Parallelism**: `par [e0, e1, ...]` evaluates branches and returns
  `[v0, v1, ...]` in branch order. Tier-0 requires branches to be
  disjoint (`E151 shared_mutable_state`): each branch's read/write
  sets over locals (through call summaries) and mutating capability
  ops (`fs.write`, `net.post`, `http.post`) are compared pairwise —
  a write may not race another branch's read or write, and two
  branches may not both perform the same mutating capability.
  Read-only sharing and independent `own` moves are allowed.
  `Mutex[T, @lvl(N)]` (constructed `Mutex(v)`, methods `lock()` /
  `unlock()` / `get()` / `set(v)`, plus the scoped
  `m.with_lock(|v| expr) -> R`) makes shared mutation legal when
  access is lock-guarded. Calling `get`/`set` on a mutex variable
  whose lock is not held (plain-variable receivers; field/computed
  receivers are untracked), and leaving a lock held at fn exit,
  are Tier-0 `E154` diagnostics in the Rust binary (the frozen
  Python checker accepts unheld access). Locks form a static acquisition stack:
  acquiring level `L` while holding max `M >= L` is
  `E150 lock_order_inversion` (fix: acquire in ascending `@lvl`
  order), as is an unlock that does not match the stack top.
  On every backend branches execute in branch order (native C is
  sequential; deterministic single-core semantics). In `verify`
  tests the interpreter instead runs a cooperative scheduler:
  calls, lock/unlock, capability and memory ops are preemption
  points, contended locks block, and bounded DFS over schedules
  (then shrink) either proves the body under all explored
  interleavings or fails with `{"err": ..., "schedule": [[task,
  event], ...], "trace": "race.rlog"}` in `--agent` NDJSON; the
  exact interleaving is written to `race.rlog` so
  `rift replay <prog> --trace race.rlog` reproduces it.
- **Async**: `async fn f(...) -> T` is stackless: calling it creates a
  `Task[T]` without running the body; the body lowers to a poll
  function with an explicit state slot (`__tstate`: 0 = entry,
  1..N = await sites), all locals persisted in the task between
  polls. `task.poll()` advances one poll slice and returns `T?`
  (`None` while suspended at an `await` whose task is not done).
  `await t` (operand must be a task *variable*, `E167`) drives the
  task — and its dependency chain — to completion and yields `T`;
  inside an `async fn` the await must be a whole statement
  (`let x = await t`, `x = await t`, `ret await t`, bare `await t`),
  otherwise `E167`. Creating a task is effect-free; `await`/`poll`
  require the async fn's effects (`E201`). Contracts on async fns
  are `E167` in v1. Poll slices are ordinary scheduled execution:
  under `verify`, `par` branches awaiting different tasks interleave
  at call/lock/memory/`await` points like any other ops. Tasks are
  single-driver values: awaiting/polling the same task from two
  `par` branches is `E151`.

## 4. Memory model (no `'a` lifetimes, ever)

| Form | Meaning | Cost |
|---|---|---|
| `T` (default) | Perceus-style ARC value semantics, copy-on-write, static reuse | dup/drop only when analysis requires |
| `own T` | linear, move-only, single owner | zero RC header, zero dup/drop |
| `~T` | second-class lexical view | zero RC; **cannot escape**: not returnable (`E140`), not storable in heap fields/lists (`E140`) |

Reading an `own` binding moves it; a second read is `E141`. Passing an
`own` value to a `~` parameter borrows instead of moving. Because
`~T` can never escape its lexical frame, no lifetime parameters exist.

## 5. Effects, capabilities, taint

Every side effect is a declared capability on the signature:
`!FS !Net !IO !Log !Clock !Rand !Unsafe !Err !Proc` (`!Proc` is
v0.5, Rust binary only — it gates `proc.run`, §11). Pure functions have no
`!` clause. Calling a function whose effects are not declared (and not
currently satisfied by a `with …mock` scope) is `E201`, with an agent
fix that inserts the missing effect. `!Err` may pin the error
payload: `!Err(T)` requires the return type `Result[_, T]` (else
`E202`), so typed failures are part of the signature.

`@secret` parameters (and `env(...)` results) are taint-tracked:
flowing into an `!IO/!Net/!FS/!Log` sink argument is `E210` unless
wrapped in `redact(...)`. Tests (`test`/`prop`/`verify`) run with all
capabilities available through the sandbox harness.

`with FS.mock({"/path": "contents"})` swaps the capability handler
in O(1). `print` is never
mock-intercepted: it always reaches the real output channel, so
output inside a mock scope still prints. All capability calls dispatch through the pinned `Ctx`
vtable (see architecture.md), which is also what makes sandboxed
denial (`E903`), deterministic `record`/`replay` (`.rlog`), and
MCP `@tool` firewalls possible without recompiling.

### FFI: `extern fn`

Native code is imported, never assumed. A declaration at column 0:

```
extern fn cos(x: f64) -> f64 !Unsafe
@sym("sqlite3_open")   # optional: C symbol differs from the Rift name
extern fn db_open(path: str, out: Ptr) -> i32 !Unsafe
```

- `extern` is a contextual keyword (like `async`); the declaration
  has no body and no contracts. Every `extern fn` **must** declare
  `!Unsafe` — a missing gate is `E201` with fix `!Unsafe` inserted,
  so `rift sandbox`/`rift mcp` can never silently invoke native
  symbols (`!Unsafe` is denied by default, `E903`, unless granted).
- `@secret` parameters cannot cross the boundary (`E210`; pass
  `redact(...)` output instead), and `~T` borrows are rejected.
- Link with `rift build --link-obj foo.o --link sqlite3` (same flags
  on `rift run --native/--threaded`). Both are native-only: with
  `--wasm` they fail loudly with `E095`.
- The interpreter never calls native code: an unmocked `extern fn`
  traps `E904`. Tests may supply a fake:
  `with Unsafe.mock({"cos": |x: f64| 42.0}): ...`.
- Marshalling (C11): `i64/u64/i32/u32` ↔ exact-width C ints (narrowing
  args are range-checked, `E152`); `f64/f32` ↔ `double/float`;
  `bool` ↔ `_Bool`; omitted `->` ↔ `void`; `str` params are
  NUL-terminated UTF-8 (interior NUL traps `E153`), `str` returns are
  copied (`NULL` traps `E153`); return-only `str?` maps `NULL` to
  `None`; `Ptr`/`Ptr?` ↔ `void*` opaque handles (no arithmetic, no
  dereference; `Ptr` traps on `NULL`, `Ptr?` maps `NULL` to `None`).
  Other types (lists, structs, `str?` params, `i64?` returns) are
  rejected at Tier-0 with `E101`. `rift bindgen <header.h>` generates
  declarations from simple C prototypes (function pointers, varargs,
  and struct-by-value become `# TODO(rift-bindgen)` comments, never
  guessed signatures); double-pointer out-params (e.g.
  `sqlite3_open(const char*, sqlite3**)`) need a tiny C shim exposing
  handle-returning wrappers, which bindgen then binds directly.

## 6. Verification tiers

| Tier | Trigger | Engine | Cost target |
|---|---|---|---|
| 0 | `rift check` | HM inference + interval/length lattice + effect/taint flow + `~T`/`own` rules | linear, no solver |
| 1 | `rift test` | `prop` fuzzing from signatures + req filtering + delta-shrinking; `verify` bounded exploration over seeded trajectories; contract enforcement at every call boundary; `equiv` differential fuzzing (old vs new fn on identical seeded machines, req-filtered inputs, shrunk counterexamples) | bounded iterations |
| 2 | `rift check --prove` | `@verify` (QF_LIA) / `@verify(bv)` (QF_BV, exact 64-bit) -> SMT-LIB2 via z3/bitwuzla/cvc5 binary or the `z3` Python package; `@total(dec x)` = termination (direct self-calls decrease `x`, whiles decrease `x` or raise a counter to its bound; `E221`) + panic-freedom on the modelled subset; `@equiv(ref)` = value-equivalence to `ref` over shared inputs (both bodies symbolically executed over the same params; `sat` refutes with a counterexample that must reproduce under the interpreter) | opt-in only |

Contracts are enforced at runtime on every call boundary when
contracts are enabled (`run`/`test`/`mcp`): violated `req` is `E171`,
violated `ens` is `E172`, both with captured bindings.

`old(e)` inside `ens` reads a pre-call snapshot: `e` is evaluated at
call entry (collections shallow-copied, so body mutation cannot
rewrite it) and stored in the contract environment. `old()` outside
`ens`, or nested `old(old(...))`, is `E168`.

Tier-2 (`@verify`) models bodies by straight-line symbolic execution
(let/assign/ret/assert, simple `if`s, early returns): integer mode
is QF_LIA with explicit `len__x` length variables (literals, `push`
+1, `pop` guarded −1, clamped `xs.slice(lo, hi)`); `@verify(bv)` is
QF_BV over 64-bit words with narrow-type range assertions. Every
`ens`, `assert`, index, overflow (`+ - *`, `INT_MIN / -1`) and
division-by-zero becomes an individual obligation under a 2s solver
timeout: `unsat` proves it, `sat` yields `E230` with the filtered
counterexample model (params and `<param>_len`), `unknown` yields
`E232` — never a silent pass. Constructs outside the modelled subset
(loop bodies without an `inv`, struct fields) count as `unsupported`
and downgrade the fn status instead of being dropped. A `while`
whose first body statement is `inv <expr>` (Rust binary only)
is modelled Hoare-style: base (entry) and step (preservation)
by one iteration become `invariant` obligations, and
`inv and not-cond` over final-state terms joins the continuation
path — body asserts (e.g. index bounds) and post-loop obligations
over non-loop-assigned vars can then use it, while loop-assigned
vars are poisoned after the loop as usual. User calls are handled by
compositional opaque summaries: the callee's `req` clauses become
caller obligations (proved before its `ens` is assumed), the result
is a fresh variable constrained by the return-type invariants
(refined ranges honored in both modes) and by the modelled `ens`
clauses with `old(param)` rewritten to the caller's pre-call
argument, branch-local assumptions are guard-wrapped on merge, and
only mutable (collection) arguments are havoced — so messy callees
(loop bodies, `extern`s) stay summarised while their callers remain
provable. On `E232` (SMT unknown) the prover falls back to Tier-1
prop-fuzzing (256 executed req-valid cases): a shrunk counterexample
refutes (`E230`), a clean run is reported as `unproved_fuzz_ok`
(still `E232`, with a `fuzz:{cases,skipped,passed}` payload) —
never `proved`, so fuzzing can never elide runtime checks in cgen
(only SMT `unsat` does); `@total` termination is diagnostic-only
under fuzzing, and unmocked effects (`!FS`, `!Net`, ...) or
unsupported parameter types degrade to a clean `fuzz_skipped`.

`@equiv(ref)` on a fn declares it equivalent to `ref` (same module, or
`mod::fn`); the checker requires the target to exist with matching
arity and concrete parameter types (`E186` / `E187` otherwise).
`rift check --prove` discharges it as a Tier-2 obligation alongside
`@verify`. `rift equiv old new [--prove]` (CLI exit 0/1/2 =
equivalent-or-proved / divergent-or-refuted / unresolved-error) and
the `rift_equiv` tool run first-class equivalence: Tier-2 proof when
`--prove` is set (falling back to fuzz when the modelled subset
cannot decide), else Tier-1 differential fuzzing.

## 7. Errors and the agent protocol

Codes: `E001–E099` lex/parse/stale-hash (`E090`), `E100–E199`
type/refinement/ownership (`E112` bounds, `E121` immutable assign, `E168` `old()` misuse,
`E140` borrow escape, `E141` use-after-move), `E200–E299`
effect/taint/contract (`E201`, `E210`, `E220` missing `@total` variant,
`E221` termination refuted, `E230` SMT counterexample, `E232` SMT unknown), `E900–E999` runtime
sandbox (`E901` fuel, `E902` mem, `E903` cap-denied, `E904` io-fail,
`E905` mock-miss).

`--agent`/`RIFT_AGENT=1` emits one NDJSON object per diagnostic with
`loc`, `sym`, `msg`, `have`, `need`, and a machine-applicable `fix`
(byte `offset` + insertion text). Test failures carry captured
bindings; prop failures carry the shrunk minimal counterexample.

## 8. CLI

One binary: `rift init|check|run|sandbox|record|replay|test|equiv|
build|fmt|map|impact|slice|patch|tools|mutate|bindgen|mcp|dev-mcp|
daemon|spec|eval|migrate|import-py|import-ts` (25 subcommands; the
v0.5 Rust binary adds `refactor` — 26).

Two entry points ship with identical agent/human rendering:
`python3 -m rift` (the full surface) and the single static native
binary `rift` (`crates/rift-cli`, built by `tools/build-rift.sh`;
~6 MB, no interpreter startup — cold start ~2 ms). The native
binary implements the full surface — including the `mcp` public
`@tool` server, `tools`, `bindgen`, `migrate`, `import-py`/
`import-ts`, and `build --zipapp|--lib` packaging — with
byte-identical output (zero-Python parity; `E095` remains only for
the threaded/wasm/trace mode conflicts).

- `check [--prove] [--emit-smt] [--fix] [--dry-run]` — Tier-0 (+Tier-2
  obligations). Plain `check` auto-daemonizes: the first invocation
  spawns a detached `rift daemon` for the target (per-target AF_UNIX
  socket under `$TMPDIR`; `RIFT_DAEMON_SOCK` overrides) and later
  invocations answer over it (warm round-trip <1 ms; the daemon
  idle-exits after 15 minutes — `RIFT_DAEMON_IDLE_SECS`, 0 disables).
  `check --no-daemon` / `RIFT_NO_DAEMON=1` forces the in-process path.
  `--fix` applies only checker-guaranteed insertions
  (`E201` effect tags) plus canonical fmt, writes, and re-checks;
  unfixable diagnostics still fail loudly.
- `run|record|replay|sandbox [--fuel=N] [--mem=BYTES] [--allow=fs:PATH] [--allow=net:HOST] [--seed=N] [--native] [--threaded] [--blame] [--link-obj=FILE]... [--link=LIB]...`
  `--threaded` lowers `par` to real pthreads (native only, implies
  `--native` on `run`); combined with `--wasm`, `--trace`, `record`,
  or `replay` it fails loudly with `E095` — threaded execution opts
  out of deterministic replay by design.
- `test [file] [filter] [--iterations=N] [--blame]` — `test`/`prop`/`verify`.
  `--blame` (also on `run|record|replay|sandbox`) attaches the causal
  blame slice — the last 16 branch/store/call events with the
  failing frame's symbol and source line — to failure records and
  agent-mode trap JSON.
- `equiv <old> <new> [--all] [--prove] [--fuel=N] [--iterations=N] [--seed=N]` — differential equivalence of two fns (or, with `--all`, every `@equiv` pair in the program): Tier-1 fuzz feeds identical req-valid inputs to fresh identical seeded machines and greedily shrinks any divergence (value, trap code, or captured output); `--prove` first tries the Tier-2 SMT proof and only believes a refutation that reproduces under the interpreter. Exit 0 = equivalent/proved, 1 = divergent/refuted, 2 = unresolved (unsupported / solver-missing) or error; `--agent` emits one JSON object.
- `bindgen <header.h> [-o OUT]` — generate `extern fn` declarations
  from simple C prototypes (unsupported constructs → TODO comments).
- `build [--release] [--wasm] [--emit-c] [--zipapp|--lib] [-o OUT] [--threaded] [--link-obj=FILE]... [--link=LIB]...`
  — native binary (`--wasm`: WASI module; `--emit-c`: write the
  generated C source to `OUT.c` instead of compiling — byte-identical
  across engines; `--zipapp`/`--lib`: single-file self-contained
  Python executable). `--release` is an opt-in
  production profile: `-O3`, no fuel/depth metering (`E901`/`E163`
  do not fire), tail-recursive scalar fns lowered to loops (TCO).
  Tier-2-proved `@verify`/`@total` fns additionally skip overflow /
  div-zero checks in native code (proofs make them unreachable);
  unproved release code keeps every arithmetic trap. `--link-obj`/
  `--link` wire native objects/libraries into `extern fn` calls
  (native only). Native compilation goes through the
  content-addressed object cache: the generated C compiles once
  per unique body to `~/.rift/cache/native/<blake2b>.o`
  (`RIFT_CACHE_DIR` overrides the base; `RIFT_NO_NATIVE_CACHE=1`
  disables) and later builds across projects only link. The Rust
  key additionally mixes a codegen epoch (`CGEN_EPOCH`, bumped when
  compile/link assumptions change), so an upgraded binary can
  never reuse a stale object; the frozen Python key has no epoch
  (one recompile per body when crossing engines).
- `tools [--format=mcp|openai|anthropic|jsonschema]` — export `@tool`
  fns as MCP tools or OpenAI/Anthropic tool schemas.
- `mutate [symbol] [target] [--max-mutants=N]` — AST mutation testing:
  operator/literal mutants of a symbol run against the test/prop
  suites (plus the fn's own contracts as oracle); only surviving
  mutants are reported.
- `fmt [--check] [--stdout]` — canonical, idempotent.
- `map` — ~signature skeleton. `slice <sym>` — self-contained buffer
  (target + transitive types + callee signatures). `patch <sym>
  [--expect-hash=H] [--from FILE|-] [--verify]` — symbol replacement,
  `E090` guard; `--verify` Tier-0-checks the patched program before
  writing (NDJSON diagnosis + exit 1, file untouched, on error).
- `refactor rename <sym> <new-name> [target] [--dry-run]
  [--no-verify]` — v0.5, Rust binary only: whole-program symbol
  rename (decl + same-module refs + qualified refs + bare refs in
  modules without their own same-named symbol), Tier-0 re-checked
  from disk before keeping the rewrite; originals restored on any
  diagnostic (§11).
- `mcp [--schema]` — `@tool` pub functions as MCP tools over stdio.
- `dev-mcp [target]` — MCP server exposing the coding loop itself:
  `rift_map` (scoped: `level="modules"` one count line per module,
  `module=`/`query=` filters — O(modules) discovery, not O(repo)),
  `rift_slice`, `rift_patch` (verify-first: Tier-0 checked in memory,
  written only when clean, else NDJSON diagnostics;
  `verify_mode="test"|"prove"` folds test/SMT verification into the
  patch call; `include_slice` attaches the symbol slice to failures),
  `rift_tx` (atomic multi-symbol transaction: every patch applied in memory, the WHOLE program Tier-0 checked together so signature changes + caller updates land or fail as one, files written only when verification passes — on any failure nothing is written and the store rolls back (`rolled_back:true`); `verify_mode="test"` runs the suites in memory before writing, `"prove"` Tier-2-checks patched symbols, `lock_spec` refuses locked-header changes with `E092`), `rift_equiv` (differential equivalence of two fns: Tier-1 fuzz plus optional Tier-2 `prove`; shrunk counterexamples with old/new outcomes), `rift_check`, `rift_test`, `rift_impact` (reverse call graph:
  direct/transitive dependents + affected tests), and v0.5's
  `rift_refactor` (Rust binary only: verified rename / add_param /
  change_ret across the whole program with `rift_tx`-style
  whole-program verification and rollback; `verify_mode`/`dry_run`
  as in §11). Any MCP-capable
  agent harness gets map/slice context budgeting and verified edits
  without shelling out. `rift map`/`rift impact` CLI mirror the tools.
- `daemon <socket> [target]` — the same handlers served by a
  persistent warm process over a unix socket (newline JSON); per-call
  latency ~1ms with no interpreter respawn or reindexing.
  `rift check` auto-spawns it per target (see `check`); it
  idle-exits after 15 minutes by default (`RIFT_DAEMON_IDLE_SECS`).
- `spec --compact` — the bundled 1-file agent spec.
- `eval '<expr>'` — one-shot expression evaluation.
- `import-py`/`import-ts` — subset transpilers (unsupported constructs
  become `# TODO(rift-import)` comments, never silent guesses).
- `migrate [--to=V] [--apply]` — deterministic scripted rewrites.

## 9. Semantics notes

- `expr?` propagates: `None` (or a fallible call's failure) from a
  `T?` function becomes `None`. `expr!` force-unwraps (`E150` on None).
- A `match` as the **last statement** of a function body is the
  return value (tail-match); elsewhere it is a statement.
- `let` bindings are immutable (`E121` on assignment); `mut` bindings
  are reassignable. Parameters and loop variables are immutable.
- Ranges are lazy. Integer division truncates. `for` over a list
  binds elements; over `0..n` binds indices (bounds proven for
  `req i < xs.len()`-style headers).
- `par` is sequential-by-default on every backend (branch order,
  100% interp == native == WASI parity, deterministic `.rlog`
  replay). `--threaded` (native builds only) extracts each branch
  to its own pthread with per-thread fuel/memory state merged at
  join, and `Mutex` becomes a real `pthread_mutex_t`; branch-order
  observability (e.g. result ordering) then follows the OS schedule,
  while Tier-0 `E150`/`E151` still guarantee data-race-free,
  lock-order-safe programs, so mutex-guarded results are identical.
  Traps inside a worker (`E901` fuel, `E902` memory, `E152`
  arithmetic, …) are recorded in the branch header and re-trapped
  deterministically at join in branch order: same ERROR line, same
  exit code, prior stdout flushed — workers never abort the process.
  Contract traps from workers propagate the same way.
- Modules are flat and order-independent: a directory is a namespace,
  files in a directory share a module, visibility is `pub` or private,
  and calls resolve by short name across modules.

## Cross-backend semantics (locked)

All three backends (interpreter, native, WASI) agree exactly:

- `int` is signed 64-bit and **never wraps**: overflow of `+ - *`,
  unary `-` of `INT64_MIN`, and `INT64_MIN / -1` trap `E152`.
  Division/modulo by zero traps `E152`. Division truncates toward
  zero; `%` takes the dividend's sign.
- Function calls and struct construction are arity-checked at Tier-0 (`E128` on too few / too many arguments) on every backend.
- Call depth is bounded at 1000 nested calls (`E163`); unbounded
  recursion traps instead of crashing the host.
- Runtime traps print to stderr as `ERROR <code> <msg> (at <sym>)`
  with exit code 1 (`E901` fuel, `E902` memory, `E903` capability
  denied, `E152` arithmetic, `E163` depth, ...).
- Fuel/memory limits are enforced identically (`--fuel`/`--mem`;
  `RIFT_FUEL`/`RIFT_MEM` env vars in native/WASI binaries).
- `req`/`ens` contracts are enforced at every call on all backends
  (violation: `E171` "req violated" / `E172` "ens violated");
  `old(e)` snapshots are taken (shallow-copied) at entry before the
  body runs. Native lowering compiles each contract expression
  as a helper check on regular fns (short-circuit `and`/`or`
  included, matching the interpreter evaluator); contracts on
  `async` fns remain checker-rejected with `E167`. One documented
  exception: a contract expression that itself traps (e.g. an
  unguarded division by zero) reports the underlying trap
  natively and `E171` "evaluation error" in the interpreter.
  Performance: scalar-signature functions
  (`i64/u64/f64/bool` params+return, scalar-only bodies) compile to
  unboxed C helpers behind the usual `Val*` wrapper — semantics
  identical, measured native fib22×30 ≈ 5.6ms vs raw C ≈ 2ms
  (sandbox, best-of-5 incl. startup; see bench/comparisons/RESULTS.md).

`tests/test_backends.py` runs the same programs on every available
backend and asserts byte-identical stdout and trap lines.

## 10. Limitations (explicit, not hidden)

1. **Execution engines**: RIR runs on three backends with locked
   cross-backend semantics (see "Cross-backend semantics" below):
   the register interpreter (`rift run`), native binaries via
   RIR -> C -> gcc (`rift build`, `rift run --native`), and WASI
   modules via the same C (`rift build --wasm`, zig cc
   `wasm32-wasi`). The native/WASI subset is explicit: constructs
   outside it fail codegen with `E300` instead of silently changing
   semantics. The native subset covers maps/sets (including dynamic
   keys), `Result`, `try`, and closures (including `callval`,
   `map`/`filter` callbacks, and `Mutex.with_lock`).
   Cranelift/LLVM remain roadmap for the Rust port.
2. **Tier-2 SMT** covers the modelled subset above plus opaque
   callee summaries (§6); full functional translation (deeper
   interprocedural summaries, array contents beyond lengths) is
   roadmap — loops are modelled only with an explicit `inv`
   invariant (Rust binary).
3. `@derive(...)` supports `Eq`, `Hash`, `Json`, `Cli` on struct
   types and `Eq`, `Hash`, `Json` on enums (see §3); `Sql` (Rust
   binary) is supported on flat scalar structs only. Other
   traits, `Cli`/`Sql` on enums, and `@derive` on aliases are
   rejected with `E180`.
4. `par`/`Mutex` and stackless `async`/`await` are lowered (see §3);
   native execution is sequential-branch-order and tasks are driven
   by explicit polls (deterministic), interleaving exploration
   happens in the interpreter under `verify`. True threaded native
   `par`, await inside larger expressions in async fns, and
   contracts on async fns are roadmap.
5. Manifest `rift.rf` is valid RIFT (comments + code); the structured
   `app:`/`target:` manifest form is roadmap.
6. Imports are resolved by short name (flat modules); `use` lines are
   checked for well-formedness, not enforced as visibility gates.
7. `rift build` (default) produces a native ELF via gcc; `--zipapp`
   produces a self-contained interpreter executable (Python runtime
   bundled by the zipapp format) for instant distribution.
8. **Equivalence checking** (`@equiv`, `rift equiv`, `rift_equiv`): Tier-1 fuzz is bounded (`--iterations`, default 200), so `equivalent` is strong evidence, not a proof — only `tier2="proved"` is a proof. Tier-2 covers the same modelled symexec subset as `@verify`: calls between the two fns, division, and other unmodelled constructs yield `unsupported` (with `--prove`, the verdict then falls back to fuzz). A Tier-2 `refuted` counterexample is believed only after it reproduces under the interpreter with both fns' `req`s satisfied.
9. **Capability stdlib batteries** (`regex`, `proc`, `db`): shipped
   in the v0.5 Rust binary (§11). The Python reference stays at the
   v0.4 subset — `env`/`fs`/`net`/`http`/`clock`/`rand` as
   effect-tagged builtins — and calls the battery `E104` unknown;
   native libraries remain reachable via `extern fn` +
   `rift build --link`. `std/db` is native-only (no WASI module;
   `--wasm` builds using it fail `E300`).

## 11. v0.5 addendum (Rust binary only)

The Rust binary is `0.5.1`; `src/rift/` (Python) is frozen at v0.4
and `CACHE_VERSION` stays `rir-v12` on both engines (the v0.4 RIR
is a strict subset; battery programs emit feature-gated C sections
and battery-free programs' C stays byte-identical to the Python
emitter — except programs engaging the unboxed-list scalar path
below (Rust cgen also unboxes plain homogeneous numeric
locals automatically in void-returning helpers that engage
that path; plain scalar void helpers stay boxed)). Everything in §§1–10 applies unchanged except:

- **`std/regex`** (pure; no effects): `is_match(pat, subj) -> bool`,
  `find(pat, subj) -> Match?`, `find_all(pat, subj) -> [Match]`,
  `replace(pat, subj, repl) -> str` — pattern-first argument order.
  `Match { text: str, start: u64, end: u64, groups: [str] }` with
  byte offsets and `groups[0]` = whole match (then captures;
  non-participating = `""`). Replacement expands `$0`–`$9` and `$$`.
  Engine is a PikeVM (leftmost-first, linear-time, ReDoS-safe);
  `.` excludes `\n`. A bad pattern is a fallible `E152` trap
  (convertible to a value inside `!Err(T)` functions).
- **`std/proc`**: `run(cmd, args) !Proc -> ProcOut { code: i64,
  stdout: str, stderr: str }`. Direct `execvp` — never a shell,
  stdin is null. Real execution requires a grant:
  `--allow proc` (any binary) or `--allow proc:git,ls` (allowlist
  matched on the command as given or its basename); ungranted is a
  fallible `E903`, spawn failure a fallible `E904`; a non-zero exit
  code is data, not a trap. Native binaries bake the grant at
  build time (`rift build --allow proc:...`); no grant = deny.
  `with Proc.mock({ "<joined cmdline>": ProcOut(...) })...`
  intercepts first (miss = `E905`).
- **`std/db`** (system SQLite via build-time link probe; never
  dlopen): `open(path) !FS -> i64`, `exec(h, sql, params) !FS ->
  u64` (rows changed), `query(h, sql, params) !FS -> [[DbVal]]`,
  `close(h) !FS -> ()`. `DbVal` is a payload enum — `Null |
  Int(i64) | Float(f64) | Text(str)` — constructed `Int(5)` and
  matched `Int(n)` (the first user-visible payload enum; user
  enums remain payload-less, `E111`). Parameters bind by value
  only (no SQL interpolation); `:memory:` paths bypass the fs
  sandbox. DB failures are fallible `E904`; `@secret` params are
  `E210` at `db.exec`/`db.query` unless `redact(...)`ed.
  `with DB.mock({ sql: rows-or-count })...` keyed by SQL text.
  `rift build` auto-appends `-lsqlite3` when `db.*` is used
  (versioned-soname hosts retry `-l:libsqlite3.so.0`).
- **Refactors**: `rift refactor rename <sym> <new-name> [target]`
  plus `add-param <sym> '<name: Type>' <default-expr> [target]
  [--position start|end]` (splices the new parameter into the
  declaration and the default expression at every recognized call
  site in one transaction) and `change-ret <sym> <new-ret-type>
  [target]` (rewrites the declared return type only; body `ret`s
  are the caller's to fix and verification reports mismatches),
  all taking `[--dry-run] [--no-verify]`; and the dev-mcp tool
  `rift_refactor {symbol, op=rename|add_param|change_ret,
  new_name, param, default, position, new_ret, verify_mode,
  dry_run, lock_spec, filter, target}` (the Rust binary's tenth tool at the time; the Python dev-mcp keeps nine). Scope: the declaration, same-module
  bare references, qualified `mod::name` references anywhere, and
  bare references in modules that do not define their own
  same-named symbol — third-module bare refs only when the name is
  defined in exactly one module (else short-name resolution is
  ambiguous and they are left alone). Field accesses (`.name`)
  are never rewritten. The dev-mcp tool verifies the whole program
  in memory first (`check` default; `test`/`prove` like
  `rift_tx`; `dry_run` plans + verifies without writing) and rolls
  back writing nothing on failure; the CLI writes then re-checks
  from disk and restores originals on any diagnostic.
- **Unboxed `~[T]` native codegen** (Rust cgen only; behavior
  identical on every backend): when a scalar-path function (the
  scalar fast path: scalar params/return) takes `~[T]` params or
  declares `[i64|u64|f64|u8|i32|u32]` / `~[i64|u64|f64|u8|i32|u32]` locals, native
  code lowers the list to a flat `(elems, len, cap)` C array
  instead of boxed `Val`s — `indexget`/`indexset`/`len`/`push`/
  `slice`/`range`/for-iteration become raw pointer ops, so
  1M-element loops run at hand-written-C speed (`bench/vec_ul_sum.rf`:
  native 4.4 ms vs 531 ms boxed; `bench/comparisons/RESULTS.md`). The `Val*`
  adapter converts at the boundary and copies back mutations
  (push/indexset) a callee makes to `~[T]` params, preserving
  caller-visible mutation semantics (two aliased mutable params
  to one call: last copy-back wins — pathological, documented).
  Element types also choose storage width (**layout selection**):
  `[u8]`/`[i32]`/`[u32]` lists use narrow flat arrays
  (`uint8_t`/`int32_t`/`uint32_t`) only when every store into the
  list is provably in-range (constant/range/`%` hull analysis over
  the function, flowing through locals/slots); a list with any
  unproven store widens to `UL_i64` storage — identical semantics,
  never a silent truncation. Narrow-element arithmetic promotes
  to `i64` (runtime integers are i64-domain; narrow types are
  range hints and never wrap, matching the interpreter). Narrow
  **params** (`~[u8]`/`~[i32]`/`~[u32]`) always ride `UL_i64`
  storage: boxed callers may hold out-of-range values (widths
  are checker-level there), and wide storage plus exact
  writeback preserves them — no boundary trap and no truncation
  anywhere. A scalar caller passing a narrow local to a narrow
  param widens a copy at the call site (`ul_widen_*`); when the
  callee mutates that param the caller leaves the scalar path
  instead, since mutation into narrow storage could not be
  written back exactly. `CGEN_EPOCH` `cg3` -> `cg4`. The scalar
  emitter also elides the runtime bounds check at an
  indexget/indexset when its own path-sensitive guard analysis
  proves `idx < len(arr)` from a dominating branch (killed by any
  intervening slot rebind or call) and a must-analysis proves the
  index slot is never negative — the RIR `elided` flag is never
  trusted (checker proofs go stale after a slice rebind, and
  `idx < len` alone does not prove `0 <= idx`; a negative guarded
  index still traps `E150` on every backend); under the same guard, loop-counter
  increments (`idx + 1`) skip their overflow check too. The
  emitter also
  fuses canonical range loops: when a `range` slot feeds only the
  generated len/indexget of its loop and every such indexget is
  elision-approved, the range list is never materialized and
  elements compute as `lo + idx` — identical semantics, no
  allocation. `CGEN_EPOCH` `cg4` -> `cg5`.
  Limits: heap `[T]` params stay boxed; list concatenation,
  `len` returned as `u64`, closures/captures, and
  non-scalar elements stay on the boxed path; `req`/`ens` fns
  never take the scalar path (pre-existing). Feature-gated UL
  runtime section; `CGEN_EPOCH` bumped `cg1` -> `cg2`.
  Interpreter semantics unchanged.
- **Repair capsule** (Rust dev-mcp only — the Rust binary's eleventh
  tool): `rift_repair {symbol, test?, diagnostic?, budget_chars?,
  include_callers?, include_callees?, target}` returns one budgeted
  object for fixing a failing function — its slice, `req`/`ens`
  contract lines, the failure record (a named test/prop/verify run
  now: trap id/msg plus variable bindings or the shrunk prop
  counterexample; or a caller-supplied diagnostic echoed verbatim),
  direct callers with signature + call-site lines, callee
  signatures, and affected tests. Parts are packed greedily
  (slice + failure + contracts first) under `budget_chars`
  (default 6000); anything dropped is named in `omitted` with
  `truncated: true`. `used_chars` reports the packed size so
  harnesses can price the capsule against search-and-read loops.
  Unknown symbol: `E091` (same as `rift_slice`). Python dev-mcp
  keeps nine tools.
