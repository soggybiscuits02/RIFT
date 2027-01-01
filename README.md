<div align="center">

# RIFT

[![CI](https://github.com/soggybiscuits02/RIFT/actions/workflows/ci.yml/badge.svg)](https://github.com/soggybiscuits02/RIFT/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

**A programming language built for AI coding agents.**

[Get started](#get-started) · [Guide](docs/README.md) · [Examples](examples/README.md) · [Agent skill](skills/rift/SKILL.md)

</div>

> [!WARNING]
> **RIFT is pre-1.0.** The Rust binary (`rift 0.5.1`) is the primary toolchain;
> the Python engine is frozen at v0.4. Shared surfaces between the two engines
> are byte-identical and parity-locked; Rust-only surfaces are marked as such
> (see [docs/spec.md](docs/spec.md) §11). Native/WASI subsets fail loudly
> (`E300`) where unsupported — never silently.

RIFT is a small language with a toolchain designed around the agent loop:
symbol-level editing instead of whole-file dumps, NDJSON diagnostics with
exact byte spans and machine-applicable fixes, tiered verification from
zero-cost Tier-0 proofs to optional SMT, and one semantics locked across
interpreter, native, and WASI backends.

- **Edit → verify in milliseconds.** A warm daemon serves check/test over a
  socket (~2 ms calls); the full edit→check→test cycle measures **8.8 ms**
  end-to-end. Cold check at 10k lines: **~66 ms** fresh process — ~9× faster
  than Blood's native cold-store check, same-runner (see
  [agent-loop receipts](#agent-loop-receipts--speed--size--ram)).
- **Machine-readable feedback.** Diagnostics are NDJSON with exact byte spans,
  `have`/`need`, did-you-mean candidates, and safe fixes the compiler applies
  itself (`rift check --fix`). Typed holes (`???`, E183) name the expected
  type and in-scope completions.
- **Verification you can dial up.** Tier-0 (inference, intervals, effects,
  ownership, lock-order) on every edit; Tier-1 property fuzzing with
  shrinking; Tier-2 SMT on demand — `@verify`, `@total(dec x)` termination,
  `@equiv` differential equivalence. Failures return counterexamples, never
  silence (`E232`).
- **One semantics, every backend.** What an agent verifies is what ships:
  Python interp ≡ Rust interp ≡ native ≡ WASI, traps included.
- **Deterministic by default.** Seeded replay (`.rlog`), fuel/memory caps,
  canonical byte-exact formatting — safe to cache, diff, and replay.
- **Small where it counts.** One 6.65 MB static binary (zero dependencies in
  both engines); native outputs ~26 KB; `hello` compiles to 21,536 bytes.

## Get started

Build the static binary (no Python required), or use the Python reference
toolchain:

```sh
git clone https://github.com/soggybiscuits02/RIFT.git && cd RIFT

# Option A — static Rust binary (primary)
./tools/build-rift.sh            # cargo build -p rift-cli --release (static glibc when available)
cp target/release/rift ~/.local/bin/
rift --version                   # rift 0.5.1

# Option B — Python reference toolchain (frozen v0.4)
./install.sh --venv .venv        # or: pip install .
. .venv/bin/activate

rift init myapp && cd myapp
rift run main.rf                 # interpret
rift test main.rf                # check + inline tests
rift build -o app main.rf        # native binary (gcc/clang)
```

Or paste this prompt into your coding agent:

```text
Set up RIFT from https://github.com/soggybiscuits02/RIFT and read skills/rift/SKILL.md.
```

| Platform | Needs | Status |
| :--- | :--- | :--- |
| Linux x86-64 | Rust 1.88+ (to build), gcc/cc/clang (native backend) | Primary; full CI |
| Windows x86-64 | Rust 1.88+ | CI build + cargo test + smoke; experimental |
| macOS | Rust 1.88+ | Builds from source; no CI lane yet |

Optional, detected at runtime: `zig` (WASI builds; or `pip install ziglang`),
`node` (running WASI modules), a z3-compatible solver or `pip install
z3-solver` (Tier-2 proofs; the `import z3` fallback always works). No
environment variables are required — `RIFT_AGENT=1`, `RIFT_NO_DAEMON=1`,
`RIFT_LOCK_SPEC=1`, and `RIFT_DAEMON_SOCK` are opt-in knobs only. See
[docs/targets.md](docs/targets.md) for the full matrix.

## Examples

Start with [examples/README.md](examples/README.md); every snippet below is
runnable with `rift test`.

### Fib with an inline test

Tests live next to the code that owns them:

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

### Prove termination

`@total(dec n)` tells the Tier-2 prover the decreasing measure; `check
--prove` discharges it (and panic-freedom) with SMT:

```rift
@total(dec n)
fn countdown(n: u64) -> u64:
  if n == 0:
    ret 0
  ret countdown(n - 1)
```

### Export a function as an agent tool

`@tool` functions become MCP tools or OpenAI/Anthropic/JSON-Schema tools:

```rift
@tool
pub fn add(a: i64, b: i64) -> i64:
  ret a + b
```

```sh
rift tools --format=openai main.rf    # also: anthropic, jsonschema, mcp
rift dev-mcp .                        # serve the editing loop over MCP stdio
rift daemon /tmp/rift.sock .          # same tools, warm socket (~2 ms/call)
```

## Built for agents

RIFT sits inside an agent loop four ways — pick by how your harness talks.
`check` auto-spawns a warm daemon on first use, so even plain CLI calls get
warm round-trips after the first one.

| Path | Use when | Cost |
| :--- | :--- | :--- |
| CLI + `--agent` | any language, subprocess per call | cold ~2 ms (binary) |
| `rift dev-mcp` (MCP stdio) | your harness speaks MCP | one persistent process |
| `rift daemon` (unix socket) | custom harness, lowest latency | ~2 ms/call, warm |
| `rift mcp` / `rift tools` | expose your own RIFT fns as tools | per-program server / schema export |

The editing loop is symbol-level and verified in a single call:
`map` (~60-token project skeleton) → `slice`/`impact` (one symbol + callers)
→ `patch`/`rift_tx` (verified in memory, written only when clean; stale
guards and spec locking fail loudly) → `test --blame` (failures carry the
causal blame slice). Nothing is written on failure. Full protocol:
[skills/rift/SKILL.md](skills/rift/SKILL.md) and
[docs/agents/harness-integration.md](docs/agents/harness-integration.md).

## Verification in tiers

- **Tier-0 (every edit, zero solver):** HM-lite inference, interval/length
  lattice, effects (`!IO`, `!FS`, `!Unsafe`, …), `@secret` taint, `own`/`~T`
  ownership, lock-order (`E150`) and `par`-disjointness (`E151`) proofs.
- **Tier-1:** `prop` fuzzing with delta-shrinking, bounded `verify`
  exploration of `par` interleavings, mutation testing that reports only
  surviving mutants.
- **Tier-2 (opt-in):** SMT via `@verify` (QF_LIA lengths/slices),
  `@verify(bv)` exact 64-bit overflow, `@total(dec x)`, `@equiv(ref)`
  value-equivalence — with compositional callee summaries and a fuzz
  fallback when the solver answers `unknown` (`E232`, never a silent pass).
- **Contracts everywhere:** `req`/`ens`/`old()` enforced on every backend
  (native covers straight-line contract expressions; `async` + branching
  stay interpreter-enforced until parity coverage lands).

Explicit limits, always loud: native/WASI unsupported constructs fail with
`E300`; Tier-2 covers the modelled subset; `@total` is direct-recursion
only; `--release` drops fuel/depth metering by design. Full list:
[docs/spec.md](docs/spec.md) §10 — no silent degradation anywhere.

## Agent-loop receipts — speed · size · RAM

The edit→check→test→verify cycle, measured end-to-end on one CI runner in
one run, sanity-verified (protocol + raw JSON:
[bench/comparisons/AGENT_LOOP.md](bench/comparisons/AGENT_LOOP.md)):

| Lane | one cycle | 100 cycles |
|---|---|---:|
| **RIFT binary + auto-daemon** | **8.8 ms** (2 checks + 2 test runs) | **~0.9 s** |
| Blood wasm check-only (same run) | 237 ms (checks only) | ~24 s |

Cold check (fresh process, ~10k lines): RIFT ~66 ms vs Blood native
cold-store ~576 ms (~9×) — the like-for-like native comparison. Blood's
native warm-store check is ~10 ms per invocation (spawn) vs RIFT's
persistent daemon (~1.6 ms warm). Wasm-tier figures (Blood wasm warm check
~412 ms, loaded RSS 522 MiB vs RIFT daemon 5.9 MiB) are recorded in the
receipts, labelled by tier, and deliberately not headlined: daemons vs VMs
in a browser are not the contest. Footprint: 6.65 MB static binary (hello
native binary 21,536 bytes) vs 39.8 MB wasm package / 150 MB native tarball;
compiled outputs ~26 KB vs Blood's 106–125 KB. Every number is labelled by
lane and host in the receipts — including lanes where Blood is ahead
(compiled Map; fib interpreter warm; compiled vec_sum now at parity via
automatic unboxing, 17 ms vs 11 ms same-runner). Methodology:
[bench/README.md](bench/README.md); comparison documents:
[bench/comparisons/](bench/comparisons/).

## Repository

| Directory | Contents |
| :--- | :--- |
| [`docs/`](docs/README.md) | Guide, reference, spec, invariants |
| [`examples/`](examples/README.md) | Small runnable programs |
| [`bench/`](bench/README.md) | Benchmark workloads, harness, receipts methodology |
| [`crates/`](docs/architecture.md#two-implementations-one-semantics) | Rust workspace: core checker, RIR, interpreter, C codegen, CLI, daemon |
| [`src/rift/`](docs/rust-port.md) | Python reference toolchain (frozen v0.4) |
| [`tests/`](tests/test_backends.py) | Python suites, cross-backend parity, golden oracle |
| [`skills/rift/`](skills/rift/SKILL.md) | Instructions for coding agents |
| [`tools/`](tools/README.md) | Build tooling |

## Issues and license

Bug reports and ideas are welcome in [issues](https://github.com/soggybiscuits02/RIFT/issues).
Include the minimal `.rf` program, the command you ran, and the NDJSON
output (`--agent`). Report security problems
[privately](.github/SECURITY.md).

RIFT is [MIT licensed](LICENSE).
