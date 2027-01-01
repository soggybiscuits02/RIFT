# Language tour

A working tour of RIFT syntax and semantics. The normative
definition is [../spec.md](../spec.md) (§§1–6); this page is the
readable version. Every snippet here is real, runnable RIFT
(mostly lifted from `examples/*.rf`).

## Program shape

- A **module is a file** (`.rf`). A project is a directory of
  modules plus an optional `rift.rf` manifest (itself valid RIFT).
- Indentation is significant: **2 spaces** per level, `:` opens a
  block, newlines terminate statements. Tabs are rejected (`E002`).
- Top-level items: `fn`, `type`, `enum`, `extern fn`, `test`,
  `prop`, `verify` blocks — plus `use` import lines at the top.
- Cross-module calls resolve by **short name** (imports are not
  visibility gates — SPEC §10.6); `mod::Type` qualifies types.

```rift
use std/{fs, json}          # std groups import as fs.* / json.*

type Item:
  name: str
  price: f64
```

## Functions — signatures carry effects

```rift
fn fib(n: u64) -> u64:                 # pure: no ! clause
  if n < 2:
    ret n
  ret fib(n - 1) + fib(n - 2)

fn totalAbove(path: str, min: f64) -> f64? !FS:   # effects AFTER -> T
  req path.len() > 0                   # contract (see verification.md)
  let raw = fs.read(path)?             # ? propagates None/Err upward
  mut s: f64 = 0.0
  for it in items:
    if it.price > min:
      s = s + it.price
  ret s

fn main() !IO,FS:                      # multiple effects: comma form
  ...
```

- Header grammar: `fn name(params) -> RetType !Effect,Effect:`.
  `!Effect` before `->` is a parse error (`E010`); space-separated
  effects (`!IO !FS`) are also `E010` — use the comma form.
- `!IO` on `main` is conventional, not magic: entry-point
  discovery just looks for `fn main`.
- `expr?` propagates `None`/`Err` out of the current function
  (the return type must be `Option`/`Result`); `expr!` unwraps
  an `Option`/`Result`, trapping on `None`/`Err`.
- `mut x: T = v` declares a mutable local; `let x = v` is immutable
  (rebinding a `let` is `E121`).
- Prefix annotations exist: `@secret pw: str` (taint, §effects),
  `own x: T` / `~x: T` (ownership, below).

## Types

Primitives: `i64 u64 i32 u32 i16 u16 i8 u8 f64 f32 bool str`, plus
`()` (unit/void), `auto` (inferred hole `???`, `E183` when it
cannot be resolved).

Collections: `[T]` lists, `Map[K, V]`, `Set[T]` (dict/set literals;
keys must be hashable or `E188`).

**Refinements** — named types with range contracts, checked
statically and at boundaries:

```rift
type Port: u16 where 1..=65535
```

**Structs** — fields declared in a block, constructed
**positionally**:

```rift
@derive(Eq, Hash, Json, Cli)
type User:
  id: u64
  name: str
  role: enum[Admin, Member, Guest]

fn main() !IO:
  let a = User(7, "ada", Admin)        # positional literal
  let b = User.from_json(a.to_json())! # derived codecs; ! unwraps Result
  print(b.name)                        # field access
```

`@derive(Eq, Hash, Json, Cli)` on structs (and `Eq, Hash, Json` on
enums) generates `==`/`hash()`/`to_json`/`from_json`/`to_cli`/
`from_cli`. Rust-only `@derive(Sql)` on flat scalar structs
generates `Type.create_sql()` / `Type.insert_sql()` /
`a.to_sql_params() -> [DbVal]` / `Type.from_row(row) -> Type?`
over `std/db`. Unsupported derives are `E180`.

**Enums** — variants may be qualified (`Color.Red`). The builtin
`DbVal` (Rust binary) is the one payload enum: variants construct
with payloads (`Int(5)`) and match with bindings (`Int(n)`); user
enums are payload-less (binding a payload is `E111`).

**Function types** — `fn(T...) -> R` annotates params, lets, and
struct fields; named fns are values (closures over them work);
fn-typed struct fields are callable.

**Option/Result** — `T?` is `Option[T]` (`None`/`Some(x)`);
`Result[T, E]` is `Ok(v)`/`Err(e)`; `try` with `?` propagates.
`!Err(T)` in a signature pins the error payload type (`E202` if
the return type is not `Result[_, T]`).

**Ownership** — default is Perceus ARC (no lifetime annotations,
ever). `own T` is linear/zero-RC; `~T` is a second-class borrow
view: functions taking `~T` don't move, but a `~T` cannot be
returned, stored in heap fields/lists (`E140`), or used after its
owner moves (`E141`).

## Control flow & patterns

```rift
match u.role:
  Admin -> Some(u)        # arms: Pattern -> expression
  _ -> None
```

Patterns: literals, `_`, lowercase binds, `Uppercase` variants,
`None`, `true`/`false`, payload forms `Ok(v)` `Err(e)` `Some(x)`
`Int(n)`. Non-exhaustive enum/Result/Option match is `E110`;
pattern/subject mismatch is `E111`. Guards like
`x if x > 0 -> ...` are supported forms — see SPEC §2/§3.

`if`/`else`, `for x in xs:`, `while` (parser-contextual), `par [...]`
(parallel branches, disjointness proven — `E151`), `with ...mock(...):`
(capability scopes), `async fn` + `Task[T]` + `await t` / `t.poll()`.

```rift
fn inc(m: Mutex[u64, @lvl(1)]) -> u64:
  m.lock()
  m.set(m.get() + 1)
  let v = m.get()
  m.unlock()
  ret v

fn main() !IO:
  mut m: Mutex[u64, @lvl(1)] = Mutex(0)
  let rs = par [inc(m), inc(m)]
  print(rs)
```

`Mutex[T, @lvl(N)]` carries a static lock level; acquiring level
`L` while holding `>= L` is `E150` lock-order inversion.
`m.with_lock(|v| expr)` is the scoped form; `get`/`set` without
holding the lock is `E154` (Rust binary).

## Collections & common methods

- Lists: indexing `xs[i]` (bounds are Tier-0 proven or `E112` —
  guard with `req i < xs.len()` or an `if`), `xs.len()`, `push`,
  slicing `xs.slice(lo, hi)` (clamped).
- `Map.get(k, default)` fallback form; `Set.add` (alias `s.add`).
- Strings: `len()`, indexing yields 1-char strings, `+` concat.
- Iteration: `for x in xs:` over lists/maps/sets; `map`/`filter`
  callbacks on lists.

## Contracts in one paragraph

`req` (precondition) and `ens` (postcondition, `res` = result,
`old(e)` = pre-call snapshot) lines sit between the header and the
body. They are enforced at run time on every backend, drive
Tier-0 refinements (a `req i < xs.len()` makes indexing legal),
and become Tier-2 proof obligations under `@verify`. Full detail:
[verification](verification.md). Contract violations trap `E171`
(req) / `E172` (ens) at run time.

## Tests live in the source

```rift
test "fib(10) == 55":
  assert fib(10) == 55

prop "add commutes on samples":
  assert add(2, 3) == add(3, 2)

verify "mutex-guarded increments compose":
  mut m: Mutex[u64, @lvl(1)] = Mutex(0)
  let rs = par [inc(m), inc(m), inc(m)]
  assert m.with_lock(|v| v) == 3
```

`rift test` runs all three suites; `verify` blocks explore every
`par` interleaving (Tier-1) — see [verification](verification.md).

## Dialect tolerance

Python-accented slips (`def` for `fn`, `True`/`None`, missing
colons) load with warnings and canonicalize instead of hard-failing
— handy when an LLM drafts Python-flavored RIFT. The Rust
loader additionally rewrites `nil` -> `None`, match-arm `=>` ->
`->`, and strips trailing `;` (dialect fallback only; canonical
programs are never rewritten). `rift fmt`
rewrites to canonical form; formatting is idempotent and
byte-exact (that is what makes content hashes stable).

## Keywords

20 hard keywords: `fn let mut type enum if else for in match ret
use pub test prop req ens with as await`. Contextual:
`where own verify old extern async` (+ `while`/`assert` are
parser-contextual). The one-file version of all of the above is
`rift spec --compact`.
