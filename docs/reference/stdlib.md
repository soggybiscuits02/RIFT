# Standard library reference

Signatures are shown as checker-registered (`name(args) !Effects ->
Ret`). Import std groups with `use std/{fs, json, ...}`; bare names
`len`, `print`, `env`, … need no import. All engines implement the
first table; the v0.5 battery (second table) is **Rust binary only**
— the Python engine reports `E104` for those names.

## Core builtins (both engines)

| Name | Signature | Notes |
|---|---|---|
| `print` | `(any) !IO -> ()` | **Never mock-intercepted** — always real output |
| `log.info` | `(any) !Log -> ()` | |
| `fs.read` | `(path: str) !FS -> str` | sandboxed root; read failure traps `E904` |
| `fs.write` | `(path: str, data: any) !FS -> ()` | |
| `fs.exists` | `(path: str) !FS -> bool` | |
| `net.get` / `http.get` | `(url: str) !Net -> str` | sandbox: denied unless `--allow net` |
| `net.post` / `http.post` | `(url: str, body: any) !Net -> str` | |
| `clock.now` | `() !Clock -> u64` | deterministic under `--seed`/record-replay |
| `rand.int` | `(lo: u64, hi: u64) !Rand -> u64` | seeded PRNG |
| `rand.float` | `() !Rand -> f64` | in `[0, 1)` |
| `env` | `(name: str) !IO -> str` | **result is `@secret`-tainted** |
| `json.encode` | `(any) -> str` | pure |
| `json.decode` | `(str) -> any` | pure; failure is fallible `E160`; typed form `json.decode[[T]](s)?` |
| `len` | `(any) -> u64` | lists/maps/sets/strings |
| `hash` | `(any) -> u64` | stable content hash |
| `redact` | `(any) -> any` | declassifies a secret to a placeholder (E210 fix) |
| `str` | `(any) -> str` | display conversion |
| `abort` | `(msg: str) !Unsafe -> ()` | unconditional trap |

Methods (not builtins): `xs.len()`, `xs.push(v)`, `xs.slice(lo,hi)`
(clamped), `m.get(k, default)`, `s.add(v)`, `m.with_lock(|v| ...)`
(scoped mutex lock; unheld `get`/`set` is `E154`, Rust binary),
derived-type codecs (`to_json`/`from_json`/`to_cli`/`from_cli`/`hash`,
plus Rust-only `@derive(Sql)` CRUD: `create_sql`/`insert_sql`/
`to_sql_params`/`from_row` over `std/db`).

## v0.5 battery — Rust binary only

Failures are fallible traps (convertible to `Err` values inside
`!Err(T)` functions). There is deliberately **no `Err` effect** on
these signatures — that would force `E201` on every caller.

### `std/regex` — pure, no effects

Pattern-first argument order everywhere. Engine: PikeVM
(leftmost-first, linear time — ReDoS-safe), `.` excludes `\n`.

| Name | Signature |
|---|---|
| `regex.is_match` | `(pat: str, subj: str) -> bool` |
| `regex.find` | `(pat: str, subj: str) -> Match?` |
| `regex.find_all` | `(pat: str, subj: str) -> [Match]` |
| `regex.replace` | `(pat: str, subj: str, repl: str) -> str` |

```rift
type Match:              # registered builtin struct
  text: str              # == groups[0]
  start: u64             # byte offset of match start
  end: u64               # byte offset (exclusive)
  groups: [str]          # [whole, g1, g2, ...]; non-participating = ""
```

- Replacement template: `$0`–`$9` = groups (`$0` = whole match),
  `$$` = literal `$`.
- Bad pattern → fallible `E152` (`bad regex pattern '[': ...`).
- Fuel charge is sized by subject length before matching.

### `std/proc` — `!Proc`

| Name | Signature |
|---|---|
| `proc.run` | `(cmd: str, args: [str]) !Proc -> ProcOut` |

```rift
type ProcOut:
  code: i64        # exit code; -1 if killed by signal
  stdout: str
  stderr: str
```

- Direct `execvp` — **never a shell**, stdin is null, argv is the
  list as given. Well-formed but failing binaries are data
  (`code != 0`), not traps.
- Grant required: `--allow proc` (any) or `--allow proc:git,ls`
  (match on command-as-given or basename). Ungranted → fallible
  `E903`; spawn failure → fallible `E904` (with OS error text).
- Native binaries bake the grant at build time; no grant = deny.
- `with Proc.mock({"git status": ProcOut(0, "clean", "")}):`
  intercepts by joined command line; a miss is `E905`.

### `std/db` — `!FS`, system SQLite

Linked at build time from the system sqlite3 (probe:
`-lsqlite3`, else an `INPUT(...)` linker shim for the versioned
soname; never dlopen). `rift build` auto-appends `-lsqlite3` when
`db.*` is used. **No WASI build** (`--wasm` fails `E300`).

| Name | Signature |
|---|---|
| `db.open` | `(path: str) !FS -> i64` (handle id) |
| `db.exec` | `(h: i64, sql: str, params: [DbVal]) !FS -> u64` (rows changed) |
| `db.query` | `(h: i64, sql: str, params: [DbVal]) !FS -> [[DbVal]]` |
| `db.close` | `(h: i64) !FS -> ()` |

```rift
enum DbVal:             # the builtin payload enum
  Null
  Int(i64)
  Float(f64)
  Text(str)
```

- Parameters bind **by value only** — there is no interpolation;
  hostile strings are stored verbatim (verified by probe).
- `:memory:` paths bypass the fs sandbox root; other paths are
  sandbox-normalized. Multi-statement `exec` is supported (params
  bind to the first statement).
- Column values map to `DbVal` by SQLite type; constructing
  `Int(5)` and matching `Int(n)` use the payload-enum machinery
  (§ language tour). User enums remain payload-less (`E111`).
- Failures (bad SQL, closed handle, …) are fallible `E904`.
- `with DB.mock({"SELECT ...": [[Int(1), Text("x")]], "INSERT ...": 1}):`
  keyed by SQL text; query mocks return rows, exec mocks the
  changed-count; a miss is `E905`.
- `@secret` values in `params` are `E210` at `db.exec`/`db.query`;
  wrap with `redact(...)`.

## Mocks summary

| Scope | Key | Value | Miss |
|---|---|---|---|
| `FS.mock` | path | contents | io failure |
| `Net.mock` | URL | response | `E905`-class |
| `IO.mock` | env name | value for `env(...)` | — |
| `Proc.mock` | joined cmdline | `ProcOut` | `E905` |
| `DB.mock` | SQL text | rows / count | `E905` |

Mock scopes nest (dynamic extent); the innermost matching scope
wins. `print` bypasses all mocks by design.
