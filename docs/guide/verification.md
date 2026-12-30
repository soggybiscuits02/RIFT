# Verification tiers

RIFT checks the same program at three depths. All three run on
every backend (interpreter, native, threaded, WASI); only their
*depth* differs.

## Tier 0 — `rift check` (types + effects + refinements)

Always on, always fast (target <15 ms with the warm daemon).
Catches, among others:

- unknown names/functions (`E104`, with did-you-mean candidates),
- missing effect declarations (`E201`) — `--agent` rows carry an
  insertion fix; `check --fix` applies safe effect-tag fixes + fmt,
- `!Err(T)` return-type drift (`E202`),
- `@secret` flowing into a sink (`E210`, fix: wrap `redact(...)`),
- unproven index bounds (`E112`) — discharge with a `req` guard
  (`req i < xs.len()`) or a branch,
- match exhaustiveness (`E110`) and pattern/type fit (`E111`),
- lock-order inversion (`E150`), `par` branch overlap (`E151`),
- ownership escapes (`E140`/`E141`), immutable assignment (`E121`).

Contracts participate here: `req` lines refine the lattice inside
the body (that's how `first(xs, i)` in `examples/contracts.rf`
indexes legally), and `ens` shapes are checked for well-formedness.

## Tier 1 — `rift test` (fuzz + exploration)

Runs `test`/`prop`/`verify` blocks:

- **`test`** — named assertions with captured bindings on failure.
- **`prop`** — property samples fuzzed under fuel with greedy
  delta-shrinking; failures return the shrunk minimal
  counterexample. `--iterations N` controls sample count.
- **`verify`** (block form) — bounded exploration of **every
  `par` interleaving**; race failures return a shrunk schedule
  (replayable via `record`/`replay` `.rlog` files).

`rift_test` tool / `rift test --agent --blame`: blame attaches the
causal slice (last 16 branch/store/call events, ring-buffered) to
failure records — in the interpreter this is exact; byte-identical
to the Python engine's blame output.

## Tier 2 — `rift check --prove` (SMT)

`@verify` (and `@verify(bv)`) turn `req`/`ens`/`assert`/index/
overflow/divide-by-zero obligations into SMT-LIB2 queries
(QF_LIA; QF_BV is exact 64-bit) sent to `z3`/`bitwuzla` if found on
PATH (2 s timeout per obligation). Outcomes per obligation:

- `proved` — discharged. Proved fns skip overflow/div checks in
  native code; under `--release` they also skip metering.
- `refuted` (`E230`) — a counterexample model is returned. For
  `@equiv` a counterexample is believed only after it reproduces
  under the interpreter with both fns' `req`s satisfied.
- `unknown` (`E232`) — solver couldn't decide; **never a silent
  pass** — treat as "not proven" and fall back to fuzz evidence.

`inv <expr>` as the first statement of a `while` body (Rust
binary) makes the loop Hoare-provable: base/entry and step/
preservation become `invariant` obligations, and `inv` +
not-exit-condition facts join the continuation path (body index
asserts over non-loop-assigned vars can then discharge;
loop-assigned vars stay poisoned after the loop). A refuted
`inv` is `E230` with a counterexample; constructs outside the
modelled subset still downgrade to `unsupported`, never a
silent pass.

`@total` (direct recursion + `dec x` variant) adds termination
obligations (`E221` when refuted; `E220` when the dec variant is
missing). Lengths are modelled (`len__x` vars; push/pop/slice
semantics), `old(e)` in `ens` is the pre-call snapshot, and
callee summaries are compositional.

- No solver installed → exit **3** (clean, no partial results).
- `--emit-smt` dumps the generated SMT-LIB2 for inspection.

## Equivalence — `@equiv` / `rift equiv` / `rift_equiv`

Differential equivalence of two fns: Tier-1 fuzz with identical
inputs to fresh identical machines (greedy-shrunk counterexample
on divergence) plus optional Tier-2 prove (`--prove` runs proof
first, fuzz fallback when the modelled subset can't decide).
Verdict: `proved | equivalent | divergent | refuted | error`,
with old/new outcomes attached. Malformed targets are checker
diagnostics (`E186`/`E187`).

## Mutation testing — `rift mutate`

Generates operator/int-literal mutants of a symbol's AST, runs the
suites (plus the fn's own contracts as oracle) against each, and
reports **only survivors** — the boundaries your tests miss.
`--max-mutants N` (default 20). Tool: `rift_mutate`.

## Contracts at run time

Independent of tiers: `req`/`ens` are enforced on every execution
path (interpreter, native workers, threaded). Violations trap
`E171` (req) / `E172` (ens). Unguarded trapping contract
expressions are a known interp/native divergence point — guard
contract expressions so they cannot trap (see SPEC §10).

## Which tier when (agent recipe)

| Situation | Run |
|---|---|
| Every edit | Tier-0 via patch/tx `verify_mode="check"` |
| Before landing | `verify_mode="test"` (suites in the same call) |
| Touched fns carry `@verify`/`@total` | `verify_mode="prove"` or `rift check --prove` |
| Refactor must not change behavior | `rift_equiv` (fuzz; `prove=true` for Tier-2) |
| "Are my tests any good?" | `rift_mutate` — survivors are the todo list |
| Test failure, unclear cause | `rift_test` with `blame=true` |
