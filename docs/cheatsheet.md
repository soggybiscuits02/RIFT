# Cheatsheet

One page to paste into context. Normative detail: [SPEC.md](../SPEC.md).
Machine version: `rift spec --compact`.

## Surface (ground truth)

| | Rust binary 0.5.0 | Python 0.4.0 (frozen) |
|---|---|---|
| Subcommands | **26** (incl. `refactor`) | 25 |
| Dev-mcp tools | **10** (incl. `rift_refactor`) | 9 |
| Battery `std/{proc,regex,db}`, `!Proc` | yes | `E104` |

## Syntax skeleton

```rift
use std/{fs, json}

type Item:                 # struct (positional literals)
  name: str
  price: f64

fn totalAbove(path: str, min: f64) -> f64? !FS:   # effects AFTER -> T
  req path.len() > 0
  let raw = fs.read(path)?
  mut s: f64 = 0.0
  for it in items:
    if it.price > min:
      s = s + it.price
  ret s

fn main() !IO,FS:          # comma form for multiple effects
  with FS.mock({"/a.json": "[...]"}):
    print(totalAbove("/a.json", 5.0)!)
```

- 2-space indent, `:` opens blocks, `ret` returns, tabs = `E002`.
- `expr?` propagates None/Err · `expr!` unwraps (traps) · `match` arms `Pat -> expr`.
- 20 hard keywords: `fn let mut type enum if else for in match ret use pub test prop req ens with as await`.

## Effects

`!FS !Net !IO !Log !Clock !Rand !Unsafe !Err !Proc` (missing = `E201`, fix inserts tag).
`!Err(T)` ⇒ return `Result[_, T]` (`E202`). `@secret` → sink = `E210` (wrap `redact(...)`).
Grants: `--allow fs:PATH|net|proc[:bin,...]`; denied = `E903`; mock miss = `E905`.

## Stdlib one-liners

Core: `print(x)!IO` · `fs.read/write/exists!FS` · `net.get/post!Net` ·
`clock.now()!Clock` · `rand.int(a,b)!Rand` · `env(k)!IO` (secret!) ·
`json.encode/decode` (pure; decode fail `E160`) · `len/hash/str/redact` pure.

Battery (Rust): `regex.is_match/find/find_all/replace(pat, subj[, repl])` pure,
`Match{text,start,end,groups}` byte spans, bad pat `E152` ·
`proc.run(cmd,args)!Proc -> ProcOut{code,stdout,stderr}` (execvp, no shell) ·
`db.open/exec/query/close!FS` parameterized, `DbVal=Null|Int|Float|Text`, WASI `E300`.

## Verification

| Tier | Command | Catches |
|---|---|---|
| 0 | `rift check` | types, effects, bounds (`E112`), locks (`E150`) |
| 1 | `rift test` | `test` asserts, `prop` fuzz+shrink, `verify` interleavings |
| 2 | `rift check --prove` | `@verify`/`@total` SMT; `E230` cex / `E232` unknown; no solver → exit 3 |

`@equiv` (old, new) differential; `rift mutate` survivors only; `--blame` causal slice.

## Editing (agent loop)

`map → impact → slice → patch|tx|refactor → test(blame)` — verify-first,
write-only-when-clean, rollback on failure. `expect_hash` (`E090`),
`lock_spec` (`E092`), `verify_mode=check|test|prove|none`, `auto_fix`, `include_slice`.

## Exit codes

`0` clean · `1` diagnostics/failure · `2` usage · `3` no solver.
Agent rows: `{"id","loc","sym","msg","have","need","fix{offset,ins}"}`; clean summary row has no `id`.
