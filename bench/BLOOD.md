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

RIFT and Blood made almost the exact same language bet (typed
effects, refinements/contracts, property testing, model checking,
native + Wasm). Where they differ is *where the leverage sits*:
Blood bet on a self-hosting LLVM compiler, batteries-included std,
and proving the language at scale; **RIFT bet on token-minimal
canonical syntax + Tier-2 SMT (`@verify(bv)`, `@total`) + the
compiler-as-agent-harness** (`dev-mcp`, `slice`/`patch`/`tx`,
`--blame`, `mutate`, `@tool`, `--fuel`/`.rlog`). This file records
installing Blood and measuring both bets against each other.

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

## Audit: what the first table actually measured

The first version of this report had a tier-labelling bug worth a
paragraph, because bench.py is asymmetric:

- **fib "interpreter" row = Python.** `bench.py:103` times
  `./rift run bench/fib.rf` — the Python launcher (best-of-5,
  10,862 ms). It is *not* the Rust VM.
- **vec "interpreter" rows = Rust binary.** `bench.py:174` times
  `target/release/rift run` (11,861 ms boxed / 11,379 ms unboxed
  workload).
- Re-measured fresh this session via the Python launcher
  (median-of-2, incl. ~80 ms startup): fib 12,412 ms, vec 14,821 ms.

So the "~7× interpreter gap" splits in two: on **fib** it compared
Blood-wasm to RIFT's *Python* interpreter (unfair tier); on **vec**
it compared Blood-wasm to the *Rust* VM — and the gap survived.
That makes vec the interesting data point: the Rust interpreter is
only ~1.25× faster than the Python one on the data-loop workload
(11,861 vs 14,821 ms) while Blood's wasm interpreter does the same
work in 1,637 ms. **The Rust VM has a real profiling opportunity**
(boxed `Val` dispatch in the interpreter loop is the prime suspect,
the same cost the unboxed cgen path eliminated natively). Rust-interp
fib was never recorded; measure it with `target/release/rift run
bench/fib.rf` wherever the binary can be built (see Bootstrap).
Update: this PR lands the first VM fixes — dense `Vec<Option<Value>>`
register file (was `RefCell<HashMap<i64, Value>>` per operand), dense
`Vec<Option<i64>>` alloc sizes, and a per-frame block cache (was
re-cloning the target block's whole instruction list on every loop
backedge). `Value` itself stays a ~40-byte enum (its `Int(i128)`
payload is load-bearing for u64-range parity; Rc-boxing `Str`/`Bytes`
is the follow-up if clone cost shows up in the profile). The Rust
changes are parse-checked (tree-sitter) but **not yet cargo-verified**
— no Rust toolchain is reachable from this sandbox; `cargo test
--release` + the vec interp row are the acceptance test.

## Speed results (corrected)

Identical workloads (`bench/fib.rf`, `bench/vec_sum.rf` → outputs
`531330` / `499500000` verified everywhere), warmup discarded,
medians/best-of-N as noted. RIFT compiled columns from
[`RESULTS.md`](RESULTS.md); Blood column from `bench/blood/`.

| workload | Blood interp (wasm) | RIFT interp Python | RIFT interp Rust | RIFT native -O2 | RIFT --release -O3 | RIFT WASI |
|---|---:|---:|---:|---:|---:|---:|
| fib 30×fib(22) | **1,787 ms** | 10,862 ms (best-of-5) | not recorded | 6.2 ms | **1.1 ms** | 43.8 ms |
| vec_sum 1M boxed | **1,637 ms** | 14,821 ms (fresh median) | 11,861 ms | 531 ms | 583 ms | 1,725 ms |
| vec_sum 1M unboxed | (same Blood src) | — | 11,379 ms | **4.4 ms** | 3.9 ms | 54.8 ms |

Reading it honestly:

- **Interpreter vs interpreter:** Blood's (wasm-hosted, compiled
  from Rust) interpreter is ~6–7× faster than RIFT's Python
  interpreter and ~7× faster than the Rust VM on vec. The fib
  Python comparison flatters nobody; the vec Rust comparison is
  the real signal (see audit above).
- **Compiled tier:** RIFT native/release (1.1 ms fib, 4.4 ms vec)
  is 30–400× faster than Blood *interpreted* — expected,
  interpreted vs compiled is not a language contest. Blood native
  (LLVM -O3 + ThinLTO, x86-64-v3) remains **unmeasured** — the
  binary could not enter this sandbox. It should land in the same
  ms class as RIFT native; `blood run bench/blood/fib.blood` on a
  machine with native Blood closes the cell.
- **Coincidence worth noting:** Blood interpreted vec (1.64 s) ≈
  RIFT boxed WASI (1.73 s) — both are "everything boxed" tiers.
  RIFT's unboxed `~[T]` path (4.4 ms) is the thing Blood's LLVM
  backend would need to match.

### Same-session re-run (2026-12-30, both sides back-to-back)

`bench.py` (full) and `bench/blood/blood_vs_rift.mjs` run within
minutes of each other on this machine; outputs verified identical.

| workload | Blood interp (wasm) | RIFT interp (Python) | ratio |
|---|---:|---:|---:|
| fib 30×fib(22) | **1,815.9 ms** | 11,610.8 ms | Blood 6.4× faster |
| vec_sum 1M | **1,699.0 ms** | 14,122.9 ms | Blood 8.3× faster |

Blood load: 1,189 ms / 344 MiB (both runs ±5% stable).
Check latency, same session: Blood wasm `check()` warm median
**410.7 ms** (in-process) vs RIFT Python `rift check` **3.0 ms**
internal (80.1 ms subprocess wall incl. interpreter startup) —
~137× internal, ~5× wall-to-wall.

Compiled-tier perspective (tier mismatch flagged — Blood native
still unmeasurable here): RIFT fib release 1.2 ms is ~1,500× the
Blood *interpreted* time; RIFT unboxed vec native 4.4 ms (committed
RESULTS.md) vs Blood interpreted 1,699 ms ≈ 386×. The honest
same-tier statements are the interpreter rows above and the
check-latency rows; the compiled Blood cell awaits a machine
where both release artifacts are reachable.

## Check latency

| path | fib.blood / fib.rf class workload | notes |
|---|---:|---|
| Blood wasm `check()` (in-process, warm) | ~383–396 ms median | full check per call; the wasm build has no cross-call incremental reuse |
| RIFT Python `rift check` (subprocess) | 66–88 ms wall | tool-internal check time 2.3–4.0 ms; wall is ~80 ms interpreter startup |
| RIFT agent edit round-trip (`patch --verify --agent`) | 65.2 ms | best wall, RESULTS.md agent section |
| RIFT Rust daemon (auto-spawned by `check`) | <1 ms warm round-trip | documented in SPEC.md §check; not measurable here (no Rust binary in sandbox) |

Blood's headline claim — ~0.2 s incremental check of a one-line
change across its 3.6M-line codebase — rests on its store-backed
incremental DB, which the wasm build does not exercise the same
way; unverified here either way. RIFT's comparable number is the
daemon warm path, also unverified in this sandbox. Both need their
native binaries on a real machine for a fair race.

## Token economy (where RIFT's bet shows)

Comment-stripped sources, equivalent programs. Metrics: bytes,
whitespace words, chars/4 (the agent_eval proxy), and a GPT-style
pre-tokenizer piece count (proxy — the real tiktoken BPE file host
is egress-blocked here, so counts are labelled `pretok`).

| pair | metric | RIFT | Blood | Blood/RIFT |
|---|---|---:|---:|---:|
| fib | bytes / pretok | 152 / 63 | 256 / 100 | 1.68× / 1.59× |
| vec_sum | bytes / pretok | 138 / 52 | 320 / 121 | 2.32× / 2.33× |
| derive+effect¹ | bytes / pretok | 182 / 62 | 278 / 88 | 1.53× / 1.42× |

¹ `bench/blood/derive.rf` vs `derive.blood`: same struct, JSON
encode + CLI round-trip + effectful `main`. Both check clean and
run (`{"host":"localhost","port":8080}`).

Blood spends its tokens on explicitness that pays off elsewhere
(`pub`, braces, full service paths like `std.sys.Stdio.write_out`,
`needs {...} fails {...}` annotations). RIFT's canonical syntax is
1.4–2.3× cheaper to emit and to read back per edit — the whole
point of the token-minimal bet, and the reason `spec --compact`
(8.2 KB) plus slice-scoped contexts can carry a whole edit loop.

## Tier-2: static proof vs runtime trap (probed, verbatim)

**RIFT** (`./rift check --prove`, python engine + z3):

```text
@verify(bv) fn neg(x: i64) -> i64: req x <= 0; ens res >= 0; ret 0 - x
  → E230 ens unproven: res >= 0 counterexample={'x': -9223372036854775808}

@verify(bv) fn dv(a: i64, b: i64) -> i64: req b != 0; ret a / b
  → E230 signed division INT_MIN / -1 overflows counterexample={'a': -9223372036854775808, 'b': -1}

@total(dec n) fn countdown(n: u64) -> u64: ... countdown(n + 1)
  → E221 @total: recursive call must strictly decrease dec n … counterexample={'n': 1}
@total(dec n) fn countdown(...) { countdown(n - 1) }  → proved
```

~~Honest limit found while probing:~~ adding
`req x != -9223372036854775807 - 1` used to report
`E232 smt unknown/timeout` (`unproved_fuzz_ok`) instead of proving.
Root cause (found via `--emit-smt`): the signed bv overflow goal
compared a 64-bit `extract` against a 128-bit `sign_extend` —
ill-sorted SMT-LIB that parse-fails, and the harness maps parse
failure to `unknown`. *Every* signed bv `+`/`-`/`*` overflow
obligation was silently E232. Fixed in this PR (prove.py +
prove.rs): signed add/sub now use native 64-bit sign predicates,
unsigned add uses `(bvuge (bvadd a b) a)`, signed `*` compares
full 128-bit products. `neg` with the INT64_MIN exclusion now
reports **proved**; without it, both the ens and the overflow
obligation refute with counterexample `x = -9223372036854775808`
(verified: the interpreter traps E152 on exactly that input).
Residual limit: hard signed-mul overflow queries can still hit
the 2 s timeout → E232 (inherent to 128-bit BV multiplication).

**Blood** (wasm checker + evaluator, same shapes):

```text
fn ident(x: i64) -> i64 ensures { r => r > 0 } { x }
  → check ok=true;  ident(-5) at runtime: failed "ensures_violation"

fn dv(a: i64, b: i64) -> i64 { a / b }
  → check ok=true;  dv(10, 0): failed "division_by_zero"
                    dv(INT64_MIN, -1): failed "integer_overflow"
```

Blood's contracts are runtime-checked (its refinement types cover
things like bounded char types, but `ensures{...}` and division
safety are traps, not proofs). RIFT's Tier-2 refutes INT64_MIN
negation/division and non-termination *statically*, with
counterexamples, before the program ever runs. This is the sharpest
technical difference between the two languages today.

## Agent surface (the compiler-as-harness bet)

RIFT (verified in-tree): 25 CLI verbs incl. `slice`, `patch`,
`mutate`, `equiv`, `sandbox`, `record`/`replay`, `spec`, `daemon`,
`dev-mcp`; **10 dev-mcp tools** (`rift_slice`, `rift_patch`,
`rift_tx`, `rift_map`, `rift_check`, `rift_test`, `rift_impact`,
`rift_refactor`, `rift_mutate`, `rift_equiv`); transactional edits
with rollback; `--blame` failure attribution; mutation testing;
`@tool` MCP export of RIFT functions; `--fuel`/`--mem` sandboxing
with `.rlog` deterministic replay; auto-fixable diagnostics.

Blood v0.0.28 CLI (per `skills/blood/SKILL.md` verb table):
`new`, `guide`, `show`, `load`, `check`, `lint [--fix]`, `rewrite`,
`map`, `test` (with `--fuzz`/`--shrink-probes`/`--replay` — real
kinship to RIFT's replay), `build`, `run`, `bench`, `profile`,
`pkg`, `cache`, `toolchain`, `update`, `lsp`. It has structure
browsing (`map`/`show`) and test replay, but **no** slice/patch/tx
edit transactions, no blame attribution, no mutation operator, no
`@tool`-style MCP export, no fuel/mem sandbox limits, no session
`.rlog`. Its agent story is the bundled skill file + LSP; RIFT's is
the compiler itself speaking NDJSON/tools. This is Blood's clearest
gap *for the agent use-case specifically* — unsurprising, given
Anomaly sells agents separately (OpenCode) rather than embedding
the harness in the language.

## Bootstrap & stability

| | Blood v0.0.28 | RIFT 0.5.1 |
|---|---|---|
| From-source build | needs a **seed binary** (previous release tarball, SHA-pinned in `.github/release/seed.json`); no independent bootstrap | `cargo build --release` — but needs a Rust toolchain fetched from rustup hosts (egress-blocked *here*, fine on a normal machine) |
| External deps | self-contained repo (batteries in-tree) | **zero crates.io dependencies** (path deps only across the 6 workspace crates); one optional system lib (`libsqlite3` for `std/db`, clean E903 stub if absent) |
| Correctness evidence | 3.6M lines of own code, CI gates, admitted checker gaps | 239 Python differential/parity tests + 30 Rust tests green at merge; interpreter/native/WASI outputs asserted byte-equal |
| Stability | pre-alpha, breaking changes per release, `blood rewrite` migrations | v0.4 Python frozen; Rust binary additive-only surfaces so far |

## Next measurements (need a machine with both toolchains)

```sh
# native Blood vs RIFT --release (fills the compiled-tier cell)
curl -fsSL https://blood-lang.org/install.sh | sh
cargo build --release            # in a RIFT checkout
blood run bench/blood/fib.blood  # LLVM -O3
target/release/rift run bench/fib.rf   # Rust interp (the missing fib number)
target/release/rift build --release bench/vec_sum.rf -o /tmp/vec_rel && /tmp/vec_rel

# Track 3: LLM eval (bench/llm_eval.py)
python3 bench/llm_eval.py --self-test        # 35/35 expected once the Rust binary exists
export ANTHROPIC_API_KEY=...                  # or OPENAI_API_KEY
python3 bench/llm_eval.py --live --provider anthropic --model <model> \
    --track rift-devmcp,python,rust --tasks gen-sumlist --keep \
    --out bench/llm_eval_results.json        # 1-task sanity first; --keep preserves raw turns/workdirs
```

(`--self-test` cannot run in this sandbox: it correctly refuses to
start without `target/release/rift`. It passed 35/35 in a sandbox
that had the binary. A `blood` llm_eval track would need native
Blood — the wasm REPL lacks the file/tool semantics the other
tracks exercise.)

## Closing the interpreter gap

Blood's VM lowers each function once into packed `u64` instruction
words (`compiler/eval/bytecode.blood`); RIFT's VM re-discovers
every instruction from string-keyed JSON per step. Full research,
cost catalogue, and the phased fix (Phase 1 micro-fixes landed;
Phase 2 = decode-once typed instructions with a slow-path
fallback, targeting ≤ Blood's 1.7 s in native code):
[`INTERP_SPEEDUP.md`](INTERP_SPEEDUP.md).

## Verdict

Blood is the closest thing to a sibling project RIFT has: same bet
(typed effects, verification, agent-first tooling, native ==
Wasm) placed by a much larger team with a self-hosting LLVM
compiler. Measured here: its interpreter is fast (and exposes a
real optimisation opportunity in RIFT's Rust VM); its contracts
trap at runtime where RIFT's Tier-2 refutes statically; it spends
1.4–2.3× RIFT's tokens per equivalent program; and its toolchain
has no agent edit-surface and no from-source bootstrap. RIFT's
verified strengths in this comparison: compiled native/WASI speed
on vector code (unboxed path), Tier-2 SMT proofs with
counterexamples, token-minimal syntax, and the compiler-as-harness
agent surface. The one cell neither side can fill from this
sandbox — native Blood vs RIFT `--release` — needs a machine where
both release artifacts are reachable; commands above.

## Compiler weak-point audit

See [`BLOOD_WEAKPOINTS.md`](BLOOD_WEAKPOINTS.md) for the source-level
audit of Blood's compiler (persistent billed VM heap, interpreted
stdlib containers, float slow-path replay, unconditional checked
arithmetic, evaluate budgets/depth caps, check-latency and
startup/size costs), same-session op-cost measurements, and the
lane-by-lane exploitation roadmap (Phase 2 decode-once, native-map
and sort lanes, proof-elided checks, latency table).

## Latency receipts

[`LATENCY.md`](LATENCY.md) (+ [`latency_receipts.json`](latency_receipts.json)):
same-session check-latency curves at 1 file / 10k / 50k LOC (RIFT cold
fresh-process vs Blood warm wasm — Blood's ~400 ms warm floor at every
size vs RIFT's 3.0 ms small-file floor), the documented incremental
lane, split output-binary vs toolchain-footprint sizes, and split
host-backed vs pure-language (Phase 2 placeholder) container rows.
Corpora regenerate via `bench/gen_latency_corpus.py`.

## Agent-loop benchmark (speed · size · RAM)

[`AGENT_LOOP.md`](AGENT_LOOP.md) (+ [`agentloop_receipts.json`](agentloop_receipts.json),
harnesses `agentloop_bench.py` / `blood/agentloop.mjs`): the
edit→check→test→verify cycle measured end-to-end — RIFT warm full
cycle 8.2 ms vs Blood wasm check-only cycle 214 ms (~26×; ~85× vs
check+eval), per-check 0.9 ms vs ~107 ms, RAM 24 MB warm peak vs
517 MiB post-load, and split toolchain/output sizes. This is the
benchmark the wedge advertises; caveats (daemon-proxy lane, native
Blood unmeasured) labelled inside.
