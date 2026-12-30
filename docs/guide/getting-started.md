# Getting started

RIFT ships as **two interchangeable toolchains** with byte-identical
behavior on every shared surface:

| Toolchain | Version | Surface |
|---|---|---|
| Static Rust binary (`rift`) | **0.5.0** | 26 subcommands, 10 dev-mcp tools, `std/{proc,regex,db}` battery, `rift refactor` |
| Python reference (`python3 -m rift`) | 0.4.0 (frozen) | 25 subcommands, 9 dev-mcp tools, no battery |

**Prefer the Rust binary.** Everything below assumes `rift` on PATH
is the static binary (`rift --version` prints `rift 0.5.0`); where
the engines differ, the docs say so.

## Install

Option A — static binary (recommended, no Python required):

```sh
./scripts/install-rust.sh    # pinned Rust 1.88.0 -> ~/.local/rust-1.88.0 (skip if cargo exists)
./scripts/build-rift.sh      # -> target/release/rift (~6 MB, cold start ~2 ms)
cp target/release/rift ~/.local/bin/
rift --version               # rift 0.5.0
```

Option B — Python reference (zero dependencies, Python ≥ 3.9):

```sh
./install.sh                              # user install into ~/.local/bin
PYTHONPATH=<clone>/src python3 -m rift --version   # no-install fallback (0.4.0)
```

Optional runtime tools, detected at run time (suites skip cleanly
without them): `gcc`/`cc`/`clang` (native builds), `zig cc`
(WASI builds), `node` (WASI runs), `z3` (Tier-2 proofs — without a
solver, `--prove` exits 3).

## Your first program

```sh
rift init myapp            # scaffolds main.rf + rift.rf
cd myapp
rift check .               # Tier-0 check (auto-daemonizes, ~1 ms warm)
rift run .                 # interpreted run
rift test .                # inline test/prop/verify blocks
rift build . -o myapp.bin  # native binary (RIR -> C -> gcc)
./myapp.bin
```

A complete program (`examples/hello.rf`):

```rift
fn fib(n: u64) -> u64:
  if n < 2:
    ret n
  ret fib(n - 1) + fib(n - 2)

fn main() !IO:
  print(fib(10))
  print("hello from RIFT")

test "fib(10) == 55":
  assert fib(10) == 55
```

Note the shape: `fn main() !IO:` is the entry point; `!IO` declares
the `print` capability (missing declarations are `E201`); `test`
blocks live in the same file and run under `rift test`. The
[language tour](language-tour.md) covers the rest of the syntax.

## The three commands you'll run constantly

```sh
rift check --agent .     # NDJSON diagnostics, machine-applicable fixes
rift map .               # symbol skeleton WITHOUT reading every file
rift spec --compact      # the 1-file spec (safe to paste into context)
```

`rift check` **auto-daemonizes**: the first call spawns a detached
warm daemon per target (AF_UNIX socket under `$TMPDIR`, idle-exit
15 min); later calls are ~1 ms. `RIFT_NO_DAEMON=1` opts out;
`RIFT_DAEMON_SOCK` overrides the socket path.

## Caches (and the one trap)

- RIR bundles: `<project>/.rift/cache/` (per-project).
- Native objects: `~/.rift/cache/native/<hash>.o`
  (`RIFT_CACHE_DIR` overrides; `RIFT_NO_NATIVE_CACHE=1` disables).
- **Trap (mostly disarmed):** the `run --native` binary cache is
  keyed by *source* content plus a codegen epoch (`CGEN_EPOCH`),
  so upgrading the `rift` binary after a cgen change recompiles
  instead of reusing a stale binary. When debugging hand-compiled
  C or bisecting a codegen bug, clear both anyway:
  `rm -rf ~/.rift/cache ./.rift`.

## Where to go next

- Writing code → [language tour](language-tour.md)
- Editing with an agent → [editing loop](editing-loop.md)
- Proving correctness → [verification](verification.md)
- Effects, mocks, sandbox → [effects & capabilities](effects-capabilities.md)
- Exact flags / signatures / error codes → [reference](../reference/cli.md)
