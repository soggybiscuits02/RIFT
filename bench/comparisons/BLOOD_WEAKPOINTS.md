# Blood compiler weak points — and how RIFT exploits them

_Dated 2026-12-29 (session). Method: Blood v0.0.28 sources at `dev`
(fetched via GitHub API: `compiler/eval/{bytecode,vm_exec,value}.blood`,
`compiler/llvm/box_prim.blood`, `compiler/emit/{libllvm,cc}.blood`,
`std/{vec,map,sort}.blood`, `bench/README.md`, `bench/manifest.json`,
top-level README) plus empirical probes through `@sigmasd/blood-wasm`
(the real v0.0.28 compiler compiled to WASM; `evaluate` runs programs
on Blood's bytecode VM). RIFT numbers are same-machine where noted;
committed figures come from `bench/comparisons/RESULTS.md`. Blood *native* codegen
could not be run here (release binary unreachable from the sandbox) —
every native-side claim below is source-derived and labelled as such._

## TL;DR

Blood is a serious, sophisticated compiler — and its interpreter, check
latency, and startup are where it bleeds:

1. **The VM is a research vehicle, not a speed vehicle.** Every heap
   mutation goes through a persistent, budget-billed heap with an undo
   log; every instruction ticks step budgets, deadlines and coverage
   counters. Scalar int loops are legitimately fast (packed `u64`
   words), but stdlib containers are *interpreted Blood code on top of
   that heap*: a `Map` lookup costs ~24 µs, a 200k closure-key sort
   doesn't finish inside the evaluate budget at all.
2. **Floats fall off the fast path.** Ops outside the integer scalar
   set (2..35) replay through the slow `BirInst` path with frame
   sync. Mandelbrot — the benchmark everyone screenshots — is Blood
   VM's worst lane (~1.4 µs per inner iteration vs 0.5 µs int loop).
3. **Checked arithmetic and trapping indexing are unconditional** in
   the VM (re-masking + overflow fault check per ALU op), because the
   language defaults to checked (`@overflow(wrap)` is the opt-in
   escape). No proof-based elision anywhere in the interpreter.
4. **Check/rebuild latency is Blood's soft underbelly.** Warm wasm
   check: 412 ms repeated-check median (same-runner CI run
   53106181347; range 293–412 ms across runners). Their README touts
   ~0.2 s to check a one-line change in their own tree (unverified
   here). RIFT: 1.62 ms daemon warm median measured same-runner;
   cold fresh-process 66 ms @10k lines / 363 ms @50k (Rust binary).
   That is a ~250× warm win on the loop agents actually live in
   ([`LATENCY.md`](LATENCY.md) §1).
5. **Startup and size.** Wasm load 813 ms / 522 MiB RSS (same-runner
   CI run 53106181347; sandbox read 1.19 s / 344 MiB); native tarball
   ~150 MB with a clang-23 hunt (`compiler/emit/cc.blood`). Their own
   CLI-suite notes admit sub-5 ms lanes are spawn-dominated — startup
   cost *is* the benchmark there, and RIFT's hello binary is 21.6 KB.

RIFT's counters, in order: **Phase 2 decode-once Rust VM** (typed ops,
no per-instruction JSON scans, no re-masking, direct heap stores —
structurally cheaper per heap op than Blood's persistent heap),
**native-map lanes** (RIFT `Map` is a host dict; Blood's is
interpreted), **proof-elided checks in cgen** (user `req`/`@verify`
facts — Blood elides only via internal buf facts), and **publishing
the latency table** (check / noop-rebuild / build / binary size).

## How Blood's compiler actually works (the strong parts)

Don't fight where they're strong:

- **Native backend is genuinely sophisticated.** libLLVM driven
  in-process via FFI (`compiler/emit/libllvm.blood`): hot shards at
  `-O3`, cold shards at `-O1`, size tiers `-Os`/`-Oz`, SLP + loop
  vectorization at `-O2`/`-O3`, an object cache with per-shard opt
  levels, clang children as fallback (`compiler/emit/cc.blood` looks
  for `clang-23` on PATH). There are also direct x64/ARM64 backends
  (`compiler/dev_x64`, `dev_arm64`) for dev mode. RIFT native (RIR→C→
  gcc) will not broadly out-optimize this on dense numeric code, and
  `std.Box<T>` native representation is a proper tagged-pointer
  scheme (`compiler/llvm/box_prim.blood`) — primitives are *not*
  naively boxed natively.
- **The packed-bytecode scalar core is good.** Functions lower once
  to `u64` words (op/sub/dst/a/b bitfields); scalar ops 2–35 have a
  fast path with a `[u64; 32]` scratch register window and a leaf
  fast path (`compiler/eval/vm_exec.blood`). fib through the VM in
  1.8 s is a legitimate interpreter number.
- **Bench methodology is honest.** Parity gates (SHA-256 of stdout or
  no timing), ABBA interleaving, bootstrap CIs, no crowning under
  noise. Beating them requires real numbers, not vibes.
- **Incremental store exists** (`compiler/store_v2`, `compiler/query`)
  — the 0.2 s one-line check is evidence it works, just not fast
  enough to beat a daemon.

## Measured costs (this session)

Blood VM via `blood-wasm` `evaluate` (warmup discarded, median of
reps). RIFT Python-interp probes run the same workloads through
`./rift run`; RIFT native via `gcc` single-step C build.

| Operation | Blood VM | RIFT Python interp | RIFT native |
|---|---|---|---|
| loop iter (inc+cmp+branch) | ~0.50 µs | ~6.9 µs | — |
| arith iter (`s += i*i`) | ~0.74 µs | ~8.2 µs | — |
| fn call+return (in loop) | ~+0.7 µs | — | fib30 total 6.2 ms |
| `Vec` push | ~1.2 µs | — | vec unboxed total 3.9 ms |
| `Vec` random read | ~0.75 µs | — | — |
| struct alloc + 2 field reads | ~1.0 µs | — | — |
| `str` clone+push (amortized) | ~3.2 µs | — | — |
| `Map` lookup (u64→u64, 20k entries) | **~24 µs** | host dict | — |
| sort 200k (`sort_by_key`, closure) | **> step budget** | — | — |
| mandelbrot 250² inner iter | ~1.4 µs (2.27 s total) | — | **0.24 s user (~9×, sandbox session)** |
| recursion depth | **host-capped < 10k** | explicit frame stack | native stack |

Committed cross-checks (`bench/comparisons/RESULTS.md`): Blood VM fib 1815.9 ms
vs RIFT native 6.2 ms; vec_sum 1M Blood VM 1699.0 ms vs RIFT native
(unboxed) 3.9 ms. RIFT Rust-interp numbers predate Phase 1/1.5 and
need a local re-run (no toolchain in sandbox).

Latency/size (same session): Blood warm wasm `check` ~410 ms
in-process; RIFT check 5.2 ms internal (`rift check` self-report),
daemon round-trip <1 ms documented. Blood README claims ~0.2 s
incremental check for a one-line edit in their tree. RIFT hello:
build 0.39 s wall *including* Python interpreter startup, binary
21.6 KB. Blood wasm load: 1.19 s, 344 MiB resident.

## Weak points, with evidence

### W1. The VM heap is persistent, billed, and undo-logged
`compiler/eval/value.blood`: the `Heap` is cells + banks
(`Vec<Vec<Val>>`) + diff chains (`HeapEntry::Diff`/`Prefix`/`View`)
with `heap_reserve` charging `Spend` (host bytes vs `bytes_max`,
native allocs vs `@budget`) *before* every mutation, plus an undo
log (`HeapUndo`) so transactions can roll back. This machinery buys
snapshots/rollback/budgeting for evaluate/comptime — and taxes every
store, push and index in every evaluated program. RIFT's VM stores
are direct `Vec<Value>` writes. Per heap-op, Blood pays
reserve-check + undo entry + diff bookkeeping; RIFT pays a store.

### W2. Stdlib containers and algorithms are interpreted Blood code
`std/map.blood` is a 31 KB Swiss-table-style map written in Blood;
`std/sort.blood` sorts via closure keys; `std/vec.blood` wraps
`@intrinsic` buf ops but the generic logic is still Blood. In the VM
that means dozens of bytecode ops + heap-cell traffic per container
op. Measured: `Map.lookup` ≈ 24 µs (≈50 loop iterations), 200k
insert + 1M lookup blows the evaluate step budget outright, sort of
200k with a closure key never finishes. Any workload whose hot loop
is "call stdlib" is 10–50× scalar cost in Blood's interpreter. (In
native code these compile away properly — this weak point is the
VM/evaluate/dev path, which is exactly the path the wasm playground,
`blood` evaluate-style flows, and agent tooling exercise.)

### W3. Floats (and most non-int ops) take the slow replay path
`bytecode.blood`: scalar fast ops are integers 2–35 plus a handful of
(mem)buf/str ops; terminators 56–60. Everything else is `BC_SLOW`
(0) → `vm_scalar_slow` → `eval_scalar` on the `BirInst`, with
fast/slow frame-state sync (`vm_fast_fail_sync`, scratch-window
flush). Mandelbrot inner iteration measures ~1.4 µs vs 0.5 µs for an
int loop — the float ops replay step by step. Floats are *the*
screenshot benchmark (mandelbrot, raytracer, n-body); Blood VM is
structurally bad at it.

### W4. Checked arithmetic, always, everywhere (VM)
`vm_scalar_fast` re-derives the operand width mask per op
(`mask = MAX >> (64 - w)`), kind-checks both operands
(`f.kinds[a] is .Bits`), and funnels through `vm_int_alu`, which
returns an `AluFault` on overflow → slow path / trap
(`checked_mul` etc.). Width is re-decoded from the packed word on
every instruction because values live width-erased in `u64` words.
There is no "proven-safe, skip the check" lane in the interpreter.
Native does better (buf facts exist for buffer checks,
`compiler/emit/buf_facts_cache*`), but the language default is
checked arithmetic with `@overflow(wrap)` as the manual opt-out —
the safety tax is paid by default in every backend we've inspected.

### W5. Evaluate budgets and depth caps
`evaluate` stops programs that "ran for too long" (step/deadline
budget in `EvalClock`); deep recursion traps with
`host_depth_limit` below 10k frames (measured). Recursive-descent
parsers, tree walks and deep folds — bread-and-butter agent-workload
code — hit walls in eval mode that a plain explicit-stack VM (RIFT
Rust) doesn't have.

### W6. Check/rebuild latency architecture
Blood's incremental story (store_v2 + query DB + object cache) is
real, but the numbers are what they are: ~412 ms warm in-process
check (wasm repeated-check median, CI v2), ~0.2 s claimed for a one-line incremental check in
their tree (README), and a `rebuild` bench suite
(`rebuild-http-sqlite`: cold/noop/edit_dep) whose existence signals
"noop rebuild latency" is a known pain category. Native builds add
shard planning + libLLVM/clang object compilation
(`compiler/emit/cc.blood`, `libllvm.blood`). Measured in CI
(run 53106181347): native cold-store check 576 ms @10k lines /
1482 ms @50k vs RIFT cold 66/363 ms; warm-store ~10 ms per
invocation (spawn) vs RIFT daemon 1.62 ms persistent. RIFT's daemon
model — warm process, content-addressed caches, ~1.6 ms round-trips
(5.9 MiB resident) — is
architecturally aimed at exactly this. For agent-driven development
(the audience both projects are courting), check latency *is* the
benchmark.

### W7. Startup, size, toolchain entanglement
Wasm: 813 ms load, 522 MiB RSS (same-runner CI v2; sandbox read
1.19 s / 344 MiB). Native distribution: ~150 MB tarball; native
builds in CI 231–371 ms post-warm-up (first-ever ~3.6 s store
init), artifacts 106–125 KB vs RIFT ~26 KB; builds hunt for clang-23 (`/usr/lib/llvm-23/bin/clang`,
Homebrew paths) or drive in-process libLLVM FFI. Their CLI-suite
README explicitly warns sub-5 ms workloads are spawn-dominated —
in their flagship "beats `wc`/`rg`" lanes, process spawn + startup
is a first-order term. A 21.6 KB native binary that starts
instantly wins those lanes by construction.

### W8. String ergonomics tax (minor)
No `str +`: concatenation is interpolation or `clone()` + `push`
(checker-enforced). Amortized append is fine (measured ~3.2 µs/byte
in VM, non-quadratic), but every intermediate string build pays an
owned-copy + heap-bank reserve. Minor vs W1–W4.

## The benchmarks people think matter — lane by lane

Blood's own registry (`bench/manifest.json`, 29 suites): CLI tools
vs incumbents (`bgrep`/`rg`, `bfd`/`fd`, `bjq`/`jq`, `bawk`/`mawk`,
`bdiff`, `bwc`/`wc`, `bsed`, `bsort`, `bdu`, `bhash`/`sha256sum`),
`compress` vs zstd/gzip, `bsqlite`, `blood-test` vs cargo/go/zig/bun,
`rebuild-http-sqlite`; planned: 1BRC (vs C/Rust), jsonbench (vs
serde_json), wasm size (vs rust-wasm32), zoekt. Plus the universal
screenshot set: fib, mandelbrot, vec/loop kernels, sort, hashmap.

| Lane | Blood | RIFT today | Status |
|---|---|---|---|
| fib (interp) | VM 1816 ms | Python 10862 ms; Rust TBD | lose until Phase 2 |
| fib (native) | unknown (LLVM) | 6.2 ms | likely competitive |
| mandelbrot (interp) | VM 2270 ms (250²) | Rust interp not run same-session here (native 0.24 s sandbox) | sandbox/native context only |
| mandelbrot (native) | unknown | 0.24 s user (250²) | win vs VM; vs native TBD |
| vec push/index | VM 1.2 µs / 0.75 µs per op | direct stores (Rust) | **structural edge** |
| hashmap | VM ~24 µs/lookup | host dict | **win (interp)**; native: Blood 6 ms vs RIFT 17 ms @20k (CI v2) |
| sort 200k | VM > budget | Rust std sort | **win (interp)**, add lane |
| loop/arith (interp) | VM 0.50/0.74 µs | Python 6.9/8.2 µs (sandbox); Rust: see LATENCY.md §1 | mixed — fib Blood ~1.1× ahead warm (CI v2) |
| check latency | 412 ms wasm warm (CI v2) / native cold-store 576 ms @10k, warm ~10 ms spawn / ~200 ms incr. claim | 1.62 ms daemon warm (5.9 MiB); 66 ms @10k cold | **win ~250× warm-wasm; ~9× cold native** |
| hello build+size | unknown; 150 MB dist | 0.39 s incl. Python; 21.6 KB | **win on size/startup** |
| CLI micro-tools | spawn-dominated lanes | 21.6 KB binary | winnable lanes |
| 1BRC / jsonbench | planned (not yet run!) | nothing yet | open lane — first mover wins the screenshot |

Note the last row: Blood's two most screenshot-friendly suites
(1BRC, jsonbench vs serde_json) are still `planned`. Whoever
publishes a credible number first owns that headline.

## Exploitation roadmap for RIFT (sequenced)

1. **Phase 2 decode-once Rust VM** (interp-speedup research note, preserved in `rift-benchmarks`):
   typed `DecodedInst`/`DecodedFn` with width and kind resolved at
   decode time — kills per-op re-masking (W4), JSON field scans, and
   kind re-checks; adds native f64 fast ops so there is no
   BC_SLOW-style replay tax (W3); keeps heap stores direct (W1).
   Targets: loop ≤0.25 µs/iter, mandelbrot-interp <1 s, fib/vec at or
   below Blood VM — then heap-heavy lanes (push/index/struct/Map)
   should *beat* Blood VM per-op because Blood pays reserve+undo.
2. **Bench lanes for the weak spots**: add mandelbrot, sort, hashmap
   and string-build to `bench/bench.py` *and*
   `bench/blood/blood_vs_rift.mjs` (same-session, labelled tiers).
   Blood VM's sort/map/float lanes are where RIFT interp can win
   today-once-Phase-2-lands; publish the table.
3. **Native elision from user proofs**: use `req`/`@verify` facts in
   cgen to drop bounds/overflow checks where proven (W4's native
   analogue; Blood's elision is internal buf-facts only). Pair with
   the existing unboxed `~[T]` lane (3.9 ms vec_sum) — that's the
   native story: *checked semantics, proof-priced checks*.
4. **Publish the latency table**: same-session check latency
   (Blood warm check vs RIFT internal vs daemon), noop-rebuild,
   hello build time + binary size. This is the agent-workflow
   benchmark; win it loudly in `bench/comparisons/BLOOD.md` and README.
5. **Claim an open lane**: a 1BRC-style read/aggregate or JSON-scan
   benchmark in RIFT native before Blood's `planned` suites land —
   first credible number owns the screenshot.
6. **Blood native, when obtainable** (user machine): fib/mandel/
   vec/sort native-vs-native. Until then every Blood-native claim
   stays labelled "source-derived, unmeasured" — we don't do
   insecurity marketing either.

## Caveats

- Blood native was not measured here (binary egress-blocked); the
  VM numbers are `blood-wasm` evaluate (the VM compiled to WASM) —
  op-cost *structure* is from source, absolute ns/op will differ
  natively, ratios within the VM are the signal.
- RIFT Rust-interp numbers predate Phase 1/1.5 (no toolchain in
  sandbox); Phase 2 acceptance is those numbers moving, measured
  with `cargo` locally.
- Blood is pre-1.0 and moving fast (v0.0.28); re-audit on bumps.
  Weak points W1/W2/W3/W5 are architectural (persistent billed heap,
  interpreted stdlib, slow-path replay, eval budgets) — not the kind
  that vanish in a patch release.
