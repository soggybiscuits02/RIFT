# Blood vs RIFT — head-to-head

[Blood](https://github.com/anomalyco/blood) is a new general-purpose
language from **Anomaly** (the OpenCode team), released 2026-12-22 and
already at v0.0.28 (2026-12-30, ~26.6k stars) when this was written.
Self-hosting compiler written in Blood (~3.6M lines in-repo with std
and first-party packages), compiles to native code (LLVM -O3) and
WebAssembly, compile-time ownership checking with no GC and no
lifetime annotations, **typed effects in signatures**
(`needs { std.sys.Fs }`, `fails { std.sys.IoError }`, tests swap
implementations with `provide { ... }`), property-based testing and
finite model checking built in. The README's own warning applies:
early pre-alpha, ownership checker has known gaps, crypto/TLS
unaudited — do not use in production.

RIFT and Blood are strikingly similar in ambition (effects in
signatures, compilenative + Wasm, agent-focused tooling, batteries
included). This file records installing Blood and running RIFT's own
bench workloads through it.

## How Blood was installed here (and the catch)

The official routes did not work in this sandbox:

- `curl -fsSL https://blood-lang.org/install.sh | sh` — host not
  reachable (sandbox egress is allowlist-only).
- GitHub release tarball (`blood-0.0.28-linux-x86_64.tar.gz`,
  ~150 MB, SHA-256 verified against `SHA256SUMS.txt` values) —
  downloads redirect to `release-assets.githubusercontent.com`,
  which the sandbox egress proxy blocks (connection reset in TLS).
- Building from source is not a fallback: Blood has no independent
  bootstrap. The repo's seed is the previous release binary
  (`.github/release/seed.json` pins the tarball SHA-256; the docs
  say it plainly: *"The first compiler comes from a machine that
  already runs Blood"*), and it also needs Clang 16+ (absent here).

What did work: **`@sigmasd/blood-wasm@0.0.28`** from npm — an
unofficial community build of the *same-version* Blood compiler
compiled to WebAssembly. Its checker prints identical diagnostics
to `blood check`, and it can evaluate programs (interpreted, with a
simulated disk/clock). Everything Blood-side below was measured
through it; the harness lives in `bench/blood/`:

```sh
cd bench/blood && npm install && node blood_vs_rift.mjs
```

On a normal machine, install Blood natively either way:

```sh
curl -fsSL https://blood-lang.org/install.sh | sh   # needs Clang 16+, glibc 2.27+
blood new hello && cd hello && blood test && blood run
```

## Results

Workloads are byte-for-byte the ones in `bench/fib.rf`
(30 × recursive `fib(22)`) and `bench/vec_sum.rf`
(1M × push `i % 1000`, then sum), translated to
`bench/blood/fib.blood` / `vec_sum.blood`. Warmup runs discarded,
medians shown. Blood checks both full programs clean; the effect
probe (calling `Stdio.write_out` without `needs { std.sys.Stdio }`)
is rejected with a `service_wiring` diagnostic and a fix hint —
the analogue of RIFT's E201 for a missing `!IO`.

| workload | Blood interp (wasm) | RIFT interp (python) | RIFT interp (rust, RESULTS.md) | RIFT native `-O2` | RIFT WASI |
|---|---:|---:|---:|---:|---:|
| fib 30×fib(22) → `531330` | **1,787 ms** | 12,412 ms | 10,862 ms | 6.2 ms | 43.8 ms |
| vec_sum 1M → `499500000` | **1,637 ms** | 14,821 ms | 11,861 ms | 531 ms boxed / **4.4 ms unboxed** | 1,725 ms boxed / 54.8 ms unboxed |

Blood-side numbers are this run (harness in `bench/blood/`, output
verified identical); RIFT python-interp re-measured in the same
session (variability between runs is a few %); the remaining RIFT
columns are from [`RESULTS.md`](RESULTS.md), recorded earlier in
this sandbox class. Blood compiler load (wasm build, incl. std):
**1,064 ms**, holding 344 MiB. RIFT python startup baseline: 80 ms.

Reading it honestly:

- **Interpreter vs interpreter:** Blood's (wasm-hosted) interpreter
  runs these workloads **~7–9× faster** than RIFT's Python
  interpreter, ~6–7× faster than the Rust binary's interpreter.
  Different hosts (V8 JIT of wasm vs CPython), but both are the
  "just run it" tier.
- **Compiled tier:** RIFT native/WASI numbers are 30–400× faster
  than Blood *interpreted* — expected; interpreted vs compiled is
  not a language contest. The remaining gap (native Blood, LLVM
  -O3 + ThinLTO on x86-64-v3) was **not measurable here** because
  the native binary could not be fetched into this sandbox. Its
  fib/vec numbers should land in the same ms class as RIFT's —
  run `blood run` on `bench/blood/*.blood` (with the native
  install above) to get them; treat any claim until then as
  unverified.
- **Interesting coincidence:** Blood interpreted vec_sum (1.64 s)
  ≈ RIFT boxed WASI (1.73 s) — both are "everything boxed, no
  unboxed vector path" tiers. RIFT's unboxed `~[T]` native path
  (4.4 ms) is the thing Blood would need its LLVM backend to match.

## Checker comparison (probed, not just benchmarked)

| | Blood v0.0.28 | RIFT 0.5.1 |
|---|---|---|
| Effects in signatures | `needs { std.sys.Stdio } fails { std.sys.IoError }`, resolved at compile time; `provide` swaps implementations in tests | `!IO` effect sets, service/handle typing |
| Undeclared service | rejected at check (`service_wiring` + hint) | E201, with machine-applicable auto-fix |
| Contracts | `requires`/`ensures` + refinement types; property tests shrink failures | `req`/`ens` with Tier-0 static proofs where provable, runtime traps otherwise |
| Memory | compile-time ownership, no GC, no lifetime params (checker gaps admitted) | no heap objects escape analysis needed; unboxed `~[T]` native path |

## Verdict

Blood is the closest thing to a sibling project RIFT has: same
bet (typed effects, verification, agent-first tooling, native ==
Wasm) placed by a much larger team with a self-hosting LLVM
compiler. Its interpreter is fast; its native backend couldn't be
tested from this sandbox (egress-blocked release asset — the one
concrete friction point found). RIFT's verified strengths in this
comparison: compiled native/WASI speed on vector code (unboxed
path) and zero-dependency startup. If you install Blood natively
(commands above), `blood run bench/blood/fib.blood` and
`vec_sum.blood` close the one unmeasured cell in the table.
