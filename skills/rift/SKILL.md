---
name: rift
description: Write, test and ship RIFT code, or drive RIFT from an agent harness. Use when a task touches `.rf` files, the `rift` CLI (check/test/run/build/mutate/refactor), dev-mcp or the daemon, NDJSON diagnostics, or wiring RIFT tooling into an agent loop.
---

# RIFT

A language optimized for AI coding agents: canonical formatting, tiered
verification (Tier-0/1/2), content-addressed caching, and symbol-level
verified editing. Two engines ship — the Rust binary (`rift 0.5.1`, primary)
and the frozen Python reference (v0.4) — byte-identical on shared surfaces.

- **Before coding:** run `rift spec --compact` for the 1-file spec, and
  `rift map .` for a whole-project skeleton (~60 tokens). Prefer
  `rift slice <sym>` over reading whole files.
- **Inner loop:** `rift check` (auto-daemonizes; ~2 ms warm) →
  `rift test --blame` → `rift build`.
- **Never edit raw whole-file text when RIFT tools are available:** patch one
  symbol, verified in the same call (`rift_patch` / `rift_tx`).

> **Pre-1.0:** shared surfaces are parity-locked; Rust-only surfaces are
> marked (spec §11). Python engine frozen at v0.4.

## Write this

| Write | Not |
|---|---|
| 2-space indent blocks, `:` opens, no `;`/braces | braces/semicolons (dialect slips canonicalize with warnings — run `rift fmt`) |
| Declared effects: `fn f() !IO:`, `!FS`, `!Err(str)` | calling `@IO` fns from a pure fn (`E201`, with auto-fix) |
| `req`/`ens` leading the body; `res` in `ens`; `old(x)` snapshots | contracts after statements |
| `run ./rift fmt` before committing `.rf` | hand-formatted sources |
| Integers that trap on overflow (`E152`) — write `req` bounds | relying on wraparound |
| `with FS.mock({...}):` for hermetic tests | touching the real filesystem in tests |
| `match` with payload binds `Ok(v)`, `Err(e)`, `Some(x)` | bare-variant matching that drops payloads |
| `@tool pub fn` to export as MCP/OpenAI/Anthropic tools | hand-written tool schemas |
| `rift slice`/`rift map` for context | whole-file dumps |

## Workflow

```sh
rift check main.rf --agent        # NDJSON diagnostics: byte spans, have/need, fixes
rift check main.rf --fix          # apply safe fixes, then re-check
rift test main.rf --agent --blame # failures carry the causal blame slice
rift mutate fib main.rf           # surviving mutants only
rift build -o app main.rf         # native (gcc/clang); --release / --wasm / --emit-c / --zipapp
rift sandbox --fuel=1000000 main.rf
```

Exit codes: `0` ok · `1` diagnostics/tests failed · `2` usage · `3` solver
missing (Tier-2 only). Diagnostics are NDJSON under `--agent`:
`{"id":"E201","loc":"main.rf:2:3","sym":"main::main","msg":"...","have":"pure","need":"!IO","fix":{"line":2,"col":3,"offset":9,"ins":" !IO"}}`
— `fix.offset` is a UTF-8 **byte** insertion point; apply it directly.

## Driving RIFT from a harness

Four paths in — pick by how your harness talks:

| Path | Use when |
| :--- | :--- |
| CLI + `--agent` | any language, subprocess per call |
| `rift dev-mcp .` | your harness speaks MCP (`rift_map`, `rift_slice`, `rift_patch`, `rift_tx`, `rift_check`, `rift_test`, `rift_equiv`, `rift_mutate`, `rift_impact`, `rift_refactor`) |
| `rift daemon <socket> <target>` | custom harness, lowest latency (~1–2 ms/call) |
| `rift mcp` / `rift tools` | expose your own RIFT fns as tools |

Integration contract: deterministic (seeded RNG/clock, canonical format);
**never writes on failure** — `patch`/`rift_tx` verify in memory first
(`verify_mode`), stale edits fail with `E090` via `expect_hash`, and
`--lock-spec` refuses contract-weakening patches (`E092`). A failed patch
returns the refreshed slice inline (`include_slice`) — do not burn a
round-trip re-slicing. Env knobs: `RIFT_AGENT=1`, `RIFT_NO_DAEMON=1`,
`RIFT_DAEMON_SOCK`, `RIFT_LOCK_SPEC=1`.

Full protocol: [docs/guide/editing-loop.md](../../docs/guide/editing-loop.md),
[docs/agents/harness-integration.md](../../docs/agents/harness-integration.md),
[docs/reference/devmcp-tools.md](../../docs/reference/devmcp-tools.md).
Language definition: [docs/spec.md](../../docs/spec.md). Runnable surface:
[examples/](../../examples/).
