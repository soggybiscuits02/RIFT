# The editing loop (for agents)

RIFT's toolchain is built so an agent edits **symbols**, never raw
file text. Every edit path is verify-first: a patch that fails
verification **writes nothing**. This page is the protocol; the
tool signatures are in [dev-mcp tools](../reference/devmcp-tools.md)
and the CLI mirrors are in [CLI reference](../reference/cli.md).

## The loop

1. **Orient** — `rift_map` (or `rift map`): project skeleton.
   On huge projects start with `level="modules"` (one count line
   per module, O(modules)), then scope with `module=`/`query=`.
   ~10× smaller than reading files.
2. **Impact** — `rift_impact(symbol)`: direct callers, transitive
   dependents, affected tests. Run this before changing any
   signature.
3. **Slice** — `rift_slice(symbol)`: the symbol's current source
   text **including its content hash** in the header.
4. **Edit** — `rift_patch` (one symbol) or `rift_tx` (many).
   Send the **whole item, attributes included** (`@verify`,
   `@tool`, `@derive`, contract lines — spans include them;
   forgetting them silently deletes them).
5. **Verify in the same call** — pick `verify_mode`:
   `check` (Tier-0 in memory, write only when clean) while
   iterating; `test` (check + run suites) for normal landings;
   `prove` when touched fns carry `@verify`/`@total`;
   `none` only for human-requested blind writes.
6. **Test with blame** — `rift_test(blame=true)`: failures carry
   the causal blame slice (last 16 branch/store/call events),
   which usually names the exact frame to fix.

## Guards (all failures are data, never crashes)

- **`expect_hash`** — pass the hash from the slice header. A
  mismatch means someone else edited first: `E090`, nothing
  written. Fixes blind-patch clobbering between parallel agents.
- **`include_slice=true`** — failures return the symbol's current
  slice inline. Use it; don't re-read the file.
- **`auto_fix=true`** — applies safe checker fixes (missing `!IO`
  effect tags, `E201`) to your replacement *before* verifying;
  writes only if the fixed text checks clean.
- **`lock_spec=true`** (or `--lock-spec`/`RIFT_LOCK_SPEC=1`) —
  refuses edits that weaken locked `req`/`ens`/`@total`/`@verify`/
  `@equiv` headers: `E092`.
- **`verify_mode` failures roll back** — `rift_patch` restores
  the in-memory store; `rift_tx` restores *all* files and returns
  `rolled_back: true`. Retry is always safe; there is no partial
  state to clean up.

## Multi-symbol changes: `rift_tx`, not sequential patches

`rift_tx` applies every `{symbol, replacement, expect_hash?}` in
memory, Tier-0-checks the **whole program together** (so a
signature change + its callers land or fail as one), optionally
runs suites (`test`) or Tier-2 obligations (`prove`) in memory,
then writes all touched files or none. Signature refactors belong
here, not in a sequence of single patches.

## Renames: `rift_refactor` (Rust binary only)

Whole-program symbol rename: declaration + same-module refs +
qualified `mod::name` refs + bare refs in modules without their
own same-named symbol (third-module bare refs only when the name
is defined in exactly one module — ambiguous short-name resolution
is left alone). Verified whole-program before writing; CLI mirror:
`rift refactor rename <sym> <new-name> [target] [--dry-run]
[--no-verify]`. Use `rift_impact` first to preview blast radius.
`op="add_param"` (`param` + `default` spliced at every call site,
`position=start|end`) and `op="change_ret"` (declared return type
only) run in the same verify/rollback transaction; CLI mirror:
`rift refactor add-param|change-ret ...`.

## CLI equivalents

Every tool has a CLI mirror for harness code paths that shell out:
`map`, `impact`, `slice`, `patch --verify`, `check --agent`,
`test --agent --blame`, `equiv`, `mutate`, `refactor rename`.
CLI `--agent` emits NDJSON diagnostics with machine-applicable
fixes (byte `offset` + insertion text) — see
[CLI reference](../reference/cli.md) for the row shape and exit
codes (0 clean / 1 diagnostics / 2 usage / 3 no solver).

## Response-shape rules

- Over MCP `tools/call`, payloads arrive as JSON text in
  `content[0].text` (plus `structuredContent` where applicable).
- `rift_map`/`rift_slice` return **plain text** — don't `json.loads`
  them. Everything else is a JSON object; failures look like
  `{"ok": false, "id": "E090", "msg": ...}` — branch on `ok`/`id`.

## Why this is cheap (measured)

Warm daemon vs cold CLI on 9 scripted agent tasks: **3.84× fewer
tokens, 1.9× fewer turns, 4.2× faster wall** — same pass rate
([bench/comparisons/AGENT_EVAL.md](../../bench/comparisons/AGENT_EVAL.md), 2026-12-29
sandbox methodology). The wins come from `map`/`slice` context
budgeting and verify-in-call (no separate fix-up round-trips).
