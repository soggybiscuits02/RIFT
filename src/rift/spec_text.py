SPEC_COMPACT = r"""RIFT v0.4 — compact spec for agents (full text: docs/spec.md)

KEYWORDS (20 hard): fn let mut type enum if else for in match ret use pub test prop req ens with as await
CONTEXTUAL: where own verify old extern async (while/assert are parser-contextual too)
BLOCKS: indentation (2 spaces), `:` opens. No `;`, no braces for blocks.
SIGILS: ? propagate, ! effect/force-unwrap, @attr/@secret/@tool/@verify/@total/@derive/@dep/@c_import, ~ borrow view, .. / ..= range.

IMPORTS: use std/{fs, json}   use std/net/http   (tree groups, one line)
TYPES:  u8 u16 u32 u64 i8 i16 i32 i64 f32 f64 bool str bytes void
        [T] list   T? optional   ~[T] second-class view   own T linear
        vec[f32, 8] SIMD   enum[Admin, Member] inline   Port refined (below)
        Map[K,V]/Set[T] dict+set literals (keys must be hashable -> E188; m.get(k,default) fallback; s.add alias), Result[T,E] Ok/Err + try (E184/E185)
        fn(T...) -> R function types (params, lets, struct fields; named fn used as value = closure over it)
STRUCT: type User: <newline indented fields `name: Type`>   (canonical block form)
        or inline: type Item: { name: str, price: f64 }
REFINED: type Port: u16 where 1..=65535      type NonEmpty: str where _.len() > 0
ENUM:   enum Role: <newline indented variants>
FN:     [pub] fn name[T: Ord](params) -> Ret !Effects:
          req <expr>        (optional precondition lines, first in body)
          ens <expr>        (postcondition; `res` = result, `old(x)` = pre-call x)
          body...
PARAMS: [~|own] name: Type   @secret name: Type (taint: cannot reach !IO/!Net/!FS/!Log sink; use redact(x))
        Missing type annotation = E120. Signatures explicit; bodies infer (HM-lite).
EFFECTS: !FS !Net !IO !Log !Clock !Rand !Unsafe !Err — pure fn has no ! clause.
        !Err(T) pins the error payload: return must be Result[_, T] (else E202).
FFI: extern fn name(params) -> Ret !Unsafe   (native import; !Unsafe mandatory -> E201+fix;
        @sym("csym") renames; @secret blocked E210; build --link-obj foo.o --link lib;
        interp traps E904 unless Unsafe.mock(...); types: i64/u64/i32/u32/f32/f64/bool/
        str (NUL-checked), return-only str?, Ptr/Ptr? opaque void*, void)
        Calling a fn whose effects are undeclared here = E201 (agent fix inserts ` !Eff`).
        with FS.mock({"/path": "..."}):   swaps capability handler in O(1) (also Net.mock).
VALUES: literals 1 1.5 "s" 'multi-line' true false None
        lists [1, 2]  dicts {"k": v}  indexing xs[i] (bounds: E112 unless req i < xs.len())
        struct literal positional: Item("a", 1.0)  fields via .name
CONTROL: if/else, for x in xs:, for i in 0..n, while (contextual), match subject:
           Variant -> expr      _ -> expr      Pattern: <block>
         Patterns: literal, _ , lowercase bind, Uppercase variant, None, true/false,
         payload forms Ok(v) Err(e) Some(x) (binds payload; _ discards).
         Non-exhaustive enum/Result/Opt match = E110; pattern/subject mismatch = E111.
ERROR/OPT: T? optional=None; expr? propagates None (also fallible call failure under ? -> None);
        expr! force-unwraps (trap E150 if None). Some(x) wraps.
BUILTINS: print(x)!IO  fs.read/write/exists!FS  net.get/post!Net  http.get!Net
        json.decode[T](s) pure  json.encode(x) pure  clock.now()!Clock  rand.int(lo,hi)!Rand
        rand.float()!Rand  env("K")!IO (secret-tainted)  log.info(x)!Log  len(x)
        redact(x) declassifies taint  str(x)  hash(x) (deterministic 63-bit FNV-1a)  abort!"E161"
        methods: xs.len() xs.push(v) xs.filter(|v| ...) xs.map(|v| ...) xs.sum() xs.iter()
        xs.contains(v) s.split(",") s.join? no: list.join(",") s.upper() s.lower() s.strip()
LAMBDA: |a, b| expr   (captures by value at creation)
TESTS:  test "name": body      prop "name"(x: u64): body (fuzz+shrink; req filters inputs)
        verify "name": body   (bounded exploration over seeded rand/clock trajectories;
                               par bodies also DFS-explore scheduler interleavings ->
                               failure NDJSON carries shrunk "schedule" + "trace":"race.rlog")
ATTRS:  @tool (pub fn -> MCP tool)  @verify (Tier-2 SMT)  @total(dec x) termination variant (Tier-2: self-calls + whiles must decrease dec x, or increase a counter to its bound; E221 counterexample; proved @total fns skip fuel/depth metering in native builds)  @equiv(ref) differential equivalence vs another fn (rift equiv / rift_equiv: Tier-1 differential fuzz with shrunk counterexample, --prove Tier-2 Z3; checker validates target + signature E186/E187; call arity mismatches are E128)
        @derive(Eq, Hash, Json, Cli) on structs; Eq/Hash/Json on enums (Cli on enum = E180) -> Type__eq/hash/to_json/from_json/to_cli/from_cli
        methods a.eq(b) a.hash() a.to_json() a.to_cli() + static Type.from_json(s) Type.from_cli(args); Cli tokens: --field value (None on bad input)
        @dep("std/http@1") single-file scripting directive
PRECEDENCE: or < and < range(..) < == != < < <= > >= < + - < * / % & ^ < unary < postfix (? ! call index field)
ASYNC: async fn f(...) -> T call -> Task[T] (body not run); t.poll() -> T? (None while suspended);
        await t (task var only, E167) drives t + dependency chain to T. In async fn, await must be a
        whole statement. await/poll need the async fn's effects (E201); creation is effect-free.
PAR: par [e0, e1, ...] -> [v0, v1, ...] sequential branch order by default (deterministic
        replay); --threaded native builds only: real pthreads + pthread_mutex_t, per-thread
        fuel/mem merged at join; --threaded+--wasm/--trace/record/replay -> E095.
        Branches must be disjoint (E151:
        no write races read/write, no shared mutating cap op). Mutex[T, @lvl(N)] via Mutex(v),
        .lock()/.unlock()/.get()/.set(v); acquiring L while holding >=L is E150 lock_order_inversion.
MEMORY: default T = Perceus ARC (no 'a lifetimes). own T linear zero-RC. ~T second-class:
        cannot be returned (E140), stored in heap fields/lists (E140), or used after move chain.
        Passing own to ~ param borrows (no move); other reads of own move it (E141).
TIERS: 0 rift check (types+effects+interval lattice, <15ms target) | 1 rift test (prop fuzz/shrink, verify)
       2 rift check --prove (@verify -> SMT-LIB2 z3/bitwuzla if installed; @total needs dec variant, E220)
ERRORS: E001-E099 lex/parse/stale-hash (E090 patch) | E100-E199 type/refine/own (E112 bounds, E140 escape, E168 old() misuse,
        E150 lock-order, E151 par-disjointness, E167 await-shape, E183 typed hole ??? (expected type + candidates printed))
        E200-E299 effect/taint/contract (E201 effect, E202 !Err(T) drift, E210 secret) | E900-E999 runtime (E901 fuel,
        E902 mem, E903 cap-denied, E904 io-fail, E905 mock-miss)
PROVE: @verify (QF_LIA) / @verify(bv) (QF_BV exact 64-bit) via `rift check --prove`: ens/assert/index/overflow/divzero obligations checked individually (2s timeout); sat -> E230 with counterexample model, unknown -> E232. Lengths modelled with len__x vars (push +1, pop -1 guarded, xs.slice(lo,hi) clamped). old(e) in ens = pre-call snapshot (shallow copy); E168 outside ens. @total adds termination obligations (kind=termination, E221) + panic-freedom on the modelled subset.
BUILD: rift build --release = -O3 + no fuel/depth metering (production profile; traps E901/E163 do not fire); Tier-2-proved @verify/@total fns additionally skip overflow/div checks in native code. Tail-recursive scalar fns become loops under --release/@total (TCO). --emit-c writes the generated C (OUT.c) instead of compiling; --zipapp/--lib packs a single-file self-contained executable.
FIX/MUTATE/TOOLS: `rift check --fix [--dry-run]` applies safe E201 effect-tag insertions + fmt then re-checks; `rift mutate <symbol> [target]` reports only surviving mutants; `rift tools --format=mcp|openai|anthropic|jsonschema` exports @tool fns. Shebang scripts: first line `#!/usr/bin/env rift run` is preserved by fmt and ignored by the lexer.
CLI: rift init|check|run|build|test|sandbox|fmt|map|slice|patch|equiv|record|replay|mcp|spec|eval|migrate|import-py|import-ts|bindgen|tools|mutate|dev-mcp|daemon
        check auto-daemonizes (warm socket; RIFT_NO_DAEMON=1 opts out). run/test --blame attaches the causal blame slice (last 16 branch/store/call events) to failure records; --lock-spec (or RIFT_LOCK_SPEC=1) refuses contract-weakening edits (E092).
DEV-MCP: rift dev-mcp [target] exposes tools rift_map, rift_slice, rift_patch (verify-first: Tier-0 checked in memory, written only when clean, auto_fix applies safe E201 fixes first; NDJSON diagnostics otherwise), rift_tx (atomic multi-symbol: whole-program verify in memory, write-all-or-rollback), rift_equiv (differential fuzz + optional Tier-2 prove), rift_check (auto_fix), rift_test, rift_mutate over MCP stdio; `rift daemon <socket> [target]` serves the same handlers warm (~1ms/call).
        --agent (or RIFT_AGENT=1): single-line NDJSON diagnostics with loc/sym/have/need/fix.
        --fuel=N --mem=BYTES --sandbox --allow=fs:PATH / --allow=net:HOST --seed=N
ENTRY: fn main() !IO: ...   run via `rift run main.rf`. Manifest rift.rf is valid RIFT (app:/target:/caps: as let-less key lines are roadmap; rift.rf is a normal .rf file that is checked).
"""
