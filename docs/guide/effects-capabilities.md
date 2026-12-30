# Effects, capabilities & mocks

Every side effect is a declared capability on the function
signature. There is no ambient authority: calling an effectful fn
without declaring (or mock-satisfying) the effect is a Tier-0
error, and the sandbox denies ungranted capabilities at run time.

## The effect list

`!FS !Net !IO !Log !Clock !Rand !Unsafe !Err !Proc`

| Effect | Gates | Notes |
|---|---|---|
| `!FS` | `fs.read/write/exists`, `db.*` | sandbox-rooted (below) |
| `!Net` | `net.get/post`, `http.get/post` | sandbox denies unless `--allow net` |
| `!IO` | `print` | never mock-intercepted — always real output |
| `!Log` | `log.info` | |
| `!Clock` | `clock.now` | deterministic under `--seed`/replay |
| `!Rand` | `rand.int/float` | seeded; `test`/`prop` harness grants all |
| `!Unsafe` | `extern fn` calls | FFI boundary; also the legacy grant name in checks |
| `!Err` | typed error channel | `!Err(T)` pins `Result[_, T]` (`E202`) |
| `!Proc` | `proc.run` (v0.5, Rust binary) | also needs a `--allow proc` grant (§ grants) |

Pure functions have no `!` clause. Missing declarations are `E201`
with an agent fix that inserts the missing tag
(`rift check --agent` → `fix.ins = " !IO"`; `check --fix` /
dev-mcp `auto_fix` applies it).

Multiple effects use the comma form in one clause:
`fn main() !IO,FS:` (space-separated `!IO !FS` is `E010`).

## Typed errors: `!Err(T)` and fallible traps

Battery/stdlib failures (bad regex `E152`, proc/db failures
`E903`/`E904`, `json.decode` `E160`) are **fallible traps**, not
`Err` values — deliberately, so callers aren't forced into
`Result` plumbing. Inside a `Result`-returning fn declared
`!Err(T)`, the presult conversion turns these traps into
`Err(...)` values instead of unwinding. Signature drift
(`!Err(T)` but return type isn't `Result[_, T]`) is `E202`.

## Mocks — hermetic capability scopes

`with CAP.mock({...}):` swaps the capability handler in O(1) for
the dynamic extent. Mocks are checked first in dispatch (except
`print`, which always reaches the real output channel).

| Scope | Key | Value | Miss |
|---|---|---|---|
| `FS.mock` | path | file contents (`str`) | reads fail `E904`-style |
| `Net.mock` | URL | response body | `E905` |
| `IO.mock` | env var name | value (for `env(...)`) | `E905` |
| `Proc.mock` (Rust) | joined command line, e.g. `"git status"` | `ProcOut(code, stdout, stderr)` | `E905` |
| `DB.mock` (Rust) | SQL text | rows `[[DbVal]]` (query) or count `u64` (exec) | `E905` |

```rift
use std/{fs, json}

fn main() !IO,FS:
  with FS.mock({"/a.json": "[{\"name\":\"a\",\"price\":10.0}]"}):
    print(totalAbove("/a.json", 5.0)!)
```

Tests (`test`/`prop`/`verify` blocks) run with all capabilities
available through the sandbox harness. Prefer mock scopes in
tests — real `proc.run` inside a harness will be denied by design
(below), and hermetic tests replay identically everywhere.

## Sandbox & grants

- `rift sandbox` runs interpreted with the sandbox on: filesystem
  access rooted at the project dir, **network denied** unless
  granted.
- `--allow fs:PATH` widens the fs root (paths are normalized;
  `:memory:` db paths bypass it). `--allow net` (or `net:HOST`)
  enables networking.
- **`--allow proc[:binary,...]`** (v0.5, Rust binary) grants real
  `proc.run`: bare `proc` = any binary; `proc:git,ls` = allowlist
  matched on the command as given or its basename. No grant →
  fallible `E903`. Native binaries bake the grant at build time
  (`rift build --allow proc:echo`); an ungranted native binary
  denies with the same `E903`.
- Fuel (`--fuel N`) and memory (`--mem BYTES`) bound every run:
  `E901` / `E902`. `record`/`replay` (`.rlog`) capture traces —
  including capability calls — for deterministic re-execution.

## Taint: `@secret`

`@secret` parameters (and every `env(...)` result) are
taint-tracked. A secret flowing into an `!IO/!Net/!FS/!Log` sink
argument is `E210` unless wrapped in `redact(...)`:

```rift
fn ok(@secret pw: str) -> void !IO:
  print(redact(pw))        # ok — redacted at the sink
```

The sink set includes `db.exec`/`db.query` params on the Rust
binary: pass `Text(redact(pw))` or a `.len()`-derived value, never
the secret itself. `redact()` replaces the value with a
fixed placeholder — it is a *declassification to nothing*, so use
it only where the content genuinely must not reach the sink.
