# Closing the interpreter gap vs Blood — research & plan

**Question:** Blood's interpreter (wasm build) runs RIFT's bench
workloads in 1.8 s (fib) / 1.7 s (vec 1M). RIFT's Rust VM measured
11.9 s on vec (Python interp 14.8 s). How do we match — and
plausibly beat — Blood on the interpreter tier?

**Answer in one line:** Blood lowers each function *once* into
packed machine words and steps an index; RIFT's VM re-discovers
every instruction's shape from string-keyed JSON on every step.
Decode-once typed instructions (Phase 2 below) remove the entire
cost class; Phase 1 micro-fixes landed in this PR.

## What Blood does (from `anomalyco/blood`, `compiler/eval/bytecode.blood`)

- Each `BirFunction` is lowered **once** into packed `u64` words:
  bits 0–8 op, 8–16 sub, 16–32 dst, 32–48 a, 48–64 b. "The VM steps
  a word and an index instead of a ~100 B `BirInst`."
- Ops 2–35 are pure scalar/slot words eligible for a `vm_leaf`
  fast path (wrapping add/sub/mul, compares, load/store, …);
  36–55 heap/call fast words; 56+ terminators.
- Anything not covered falls back to the slow `BirInst` evaluator
  (`BC_SLOW`/`BC_SCALAR`) — coverage can grow incrementally
  without correctness risk.
- Measured here: 1,816 ms fib / 1,699 ms vec *inside WebAssembly*.
  Native Blood would be faster still; a native Rust VM should
  land at or below these numbers once it stops paying discovery
  costs (wasm handicaps Blood ~1.3–2× vs native code).

## What RIFT's VM pays per instruction today

`crates/rift-interp/src/machine.rs` executes RIR as `Json` objects.
Per instruction, before any real work happens:

| cost | site | notes |
|---|---|---|
| `Json::get("op")` linear scan + `String` clone | `istr` machine.rs:1062, call at step_once | `Json::get` is a linear pair scan (`json.rs:29`) |
| `iint(inst,"dst")` + per-op `iint`/`opt_reg` gets | machine.rs:1046+, exec_inst | 3–6 linear scans with string compares per inst |
| `e.sym.clone()` allocation | exec_inst head | per inst |
| slot key `Value::Str(name.to_string())` allocation + linear `py_eq` scan | slot_get/slot_set | **fixed in Phase 1** |
| `istr` clones for slot/binop names | load/store/binop arms | **fixed in Phase 1** (borrowed `&str`) |
| `Value` clone per reg read | `reg()` | ~40 B enum memcpy (Int payload is i128) |
| block clone per entry | step_once `need_load` | **fixed previously** (per-frame blk_cache) |
| `HashMap` register file | `reg`/`set_reg` | **fixed previously** (dense `Vec<Option<Value>>`) |
| `sizes_map` rebuilt **per call frame** (string parse!) | ExecFrame ctors | fib does ~1.7M calls → 1.7M parses; Phase 2 caches per function |

vec_sum's loop is ~8 insts × 1M iterations ≈ 8M insts; at
11,861 ms that's ~1.5 µs/inst of pure discovery overhead. Blood
runs the same shape at ~210 ns/inst *in wasm*.

## Phase 1 — landed in this PR (micro, semantics-identical)

- `slot_get`/`slot_set`: allocation-free `&str` scan of Str keys
  (was `Value::Str(name.to_string())` + `py_eq` per access).
- Hot `istr` sites (step_once op dispatch, `load`/`store` slot,
  `binop` operator) borrow `&str` out of the `Json` instead of
  cloning a `String` per instruction.
- (Previous commits on this branch: dense `Vec` register file and
  alloc sizes, per-frame block cache.)

Expected gain: removes 3–5 allocations and several string scans
per inst — plausibly 1.3–2×, i.e. vec ~6–9 s. Not enough alone;
the JSON discovery itself remains.

## Phase 2 — decode-once typed instructions (the real fix)

Mirror Blood's architecture, Rust-idiomatically:

1. **`DecodedFn` wrapper** built once per function when the
   `Machine` is constructed (`Machine.fns: HashMap<String, Rc<DecodedFn>>`):
   - `inner: RirFn` behind `Deref<Target = RirFn>` so existing
     field accesses (`fn_rc.symbol`, `.entry`, `.param_slots`, …)
     compile unchanged; `ExecFrame.fn_rc: Rc<DecodedFn>`.
   - `insts: HashMap<i64, Rc<Vec<DecodedInst>>>` decoded blocks
     (replaces per-frame clone+cache; decode once per machine).
   - `sizes: Rc<[Option<i64>]>` computed once (kills per-call
     `sizes_map` string parses — fib's 1.7M calls amortize to 1).
   - `slot_index: HashMap<String, u32>` name → dense slot id,
     from `fn.slots` ∪ `param_slots`.
2. **`DecodedInst` enum** for the hot core, decoded from the Json
   insts at load: `Const{dst,val}`, `Load{dst,slot:u32}`,
   `Store{slot:u32,src}`, `Binop{op,dst,a,b}`, `Unop{…}`,
   `IndexGet{dst,arr,idx,elided}`, `IndexSet{…}`,
   `Call{…}`, `Jump`/`Branch` as terminators. Operands are
   `i32`/`u32` ids — matching on the enum discriminant is a jump
   table; no hashing, no string compares, no per-inst allocs.
3. **Slow-path fallback** (`DecodedInst::Slow(Json)` → existing
   `exec_inst`): any op not yet decoded (contracts, snapcopy,
   par forks, rich method payloads) executes exactly as today.
   This is Blood's `BC_SLOW` pattern — decode coverage grows
   op-by-op with zero correctness risk, and parity tests
   (`tests.test_backends` interp==native) guard every step.
4. **Slots become indexed**: frame slots `Vec<Option<Value>>`
   addressed by the decoded `u32`; name-based access from
   task/closure machinery goes through `DecodedFn.slot_index`
   (closures capture by name today — keep them on the slow path
   until capture semantics are indexed too).

Migration order: (a) DecodedFn + sizes/block caching only
(mechanical, ~50 lines, kills fib's per-call parse cost);
(b) scalar core ops (const/load/store/binop/unop/compare);
(c) indexget/indexset/len/method-push; (d) calls.
Each step: `cargo test --release` + bench.py Rust-interp row +
backends parity suite before/after.

## Phase 3 — afterwards, if profiling still shows a gap

- **Take, don't clone**, single-use temps: decode computes
  use-counts per reg; `reg_take` moves the `Value` out for
  unique uses (most temps in straight-line RIR are single-use).
- **Frame pooling** for fib-style recursion (reuse `ExecFrame`
  allocations across calls).
- Python interpreter parity: the Python VM has the identical
  JSON-discovery costs; a tuple-decode there would cut the
  14.8 s column too, but `src/rift/` is frozen at v0.4 — only if
  the freeze is lifted.

## Expected outcome & acceptance

- vec Rust-interp: 11,861 ms → **~1.2–2 s** (Phase 2; native
  typed ops should meet/beat Blood's wasm 1,699 ms).
- fib Rust-interp: first measurement lands via bench.py's new
  Rust row; per-call `sizes_map` elimination alone should show.
- Acceptance: `cargo test --release` green, `tests.test_backends`
  interp/native/WASI outputs byte-identical, bench.py full run
  committed with all rows present. (Update 2026-12-29: all three
  now hold in CI — the `rust` job compiles the workspace and runs
  cargo tests; the `test` job builds the binary so the cross-backend
  parity tests execute instead of skipping. Getting there surfaced
  and fixed latent compile errors (mutate.rs js() arity,
  SCHED_OPS.contains typing, cur_dec shape) plus a Windows link
  failure (ungated dlopen FFI) and two parity breaks (emit-C
  _WIN32 guard, solver-availability semantics). Interp bench
  numbers are harvested from rust-job annotations until a local
  `cargo bench` run replaces them.)

## Phase 2a landed (2026-12-29)

`DecodedInst`/`DecodedFn` implemented in `crates/rift-interp/src/machine.rs`:
decode-once per function per Machine (symbol-keyed cache — within a
Machine symbol identity equals content identity post-lowering;
process-global content-hash cache is the Phase 2b follow-up).
Typed `BinKind` with int/float fast lanes mirroring `Machine::binop`
trap codes/messages exactly (E152 overflow detail included),
decoded terminators with pre-resolved targets, `Slow` fallback to
the unchanged JSON `exec_inst` for call/callval/method/task/sched/
refine/mock ops. Decoded execution is disabled while sched/trace
mode is active. Slot ops remain name-based (frame slot order is
insertion-based; index resolution deferred — `bindings_json`
observability). Verification (2026-12-29): compiles and passes
`cargo test --release` in CI after two E0308 fixes in the decoded
wiring (block() tuple shape, SCHED_OPS.contains(&op)). Bench
numbers: rust-job annotation measurements (`bench/fib.rf`,
`bench/vec_sum.rf` via `rift run`, CI runner) recorded in
`bench/latency_receipts.json`; local `cargo bench` before/after
deltas still pending.
