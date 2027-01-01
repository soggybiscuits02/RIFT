# Dev-MCP tools reference

The coding loop itself, served over MCP stdio (`rift dev-mcp`),
over the warm daemon socket (`rift daemon`), or by the
auto-daemon behind `rift check` — identical handlers.

- **Protocol:** MCP `2024-11-05`; server name `rift-dev-mcp`.
- **Engines:** Python serves 9 tools; the Rust binary serves **11**
  (adds `rift_refactor`, `rift_repair`).
- **Payloads:** `tools/call` returns the JSON payload as
  `content[0].text` (plus `structuredContent` where applicable).
  `rift_map`/`rift_slice` return **plain text**; everything else
  returns a JSON object. Failures are data:
  `{"ok": false, "id": "E090", "msg": ...}` — branch on `ok`/`id`.
- **`target`** (every tool): project file or directory; defaults
  to the server's working directory. Pass absolute paths when the
  harness cwd differs from the project root.

## Tools

| Tool | Required | Optional props | Returns |
|---|---|---|---|
| `rift_map` | — | `level` (`full`\|`modules`), `module`, `query` | text listing (counts-only at `modules`) |
| `rift_impact` | `symbol` | `target` | direct callers, transitive dependents, affected tests |
| `rift_slice` | `symbol` | `target` | symbol source text **+ content hash header** |
| `rift_patch` | `symbol`, `replacement` | `verify_mode`, `verify` (legacy), `include_slice`, `auto_fix`, `expect_hash`, `lock_spec` | `{ok, patched, hash, diagnostics}` (+ `test`/`prove` when run) |
| `rift_tx` | `patches[]` | `verify_mode`, `lock_spec`, `filter` | `{ok, applied, hashes, diagnostics, rolled_back}` |
| `rift_refactor` *(Rust)* | `symbol` (+ `new_name` for `op=rename`, `param`+`default` for `add_param`, `new_ret` for `change_ret`) | `op` (`rename`\|`add_param`\|`change_ret`), `position`, `verify_mode`, `dry_run`, `lock_spec`, `filter` | `{ok, renamed\|param_added\|ret_changed, to, op, files, edits, diagnostics, rolled_back}` |
| `rift_equiv` | `old`, `new` | `prove`, `iterations` (200), `seed` (0) | `{ok, status, tier2, iterations, counterexample, old_outcome, new_outcome}` |
| `rift_check` | — | `symbol`, `auto_fix`, `include_slice`, `lock_spec` | NDJSON-shaped diagnostics |
| `rift_mutate` | `symbol` | `max_mutants` (20) | surviving mutants only |
| `rift_test` | — | `filter`, `blame` | summary + failures (race schedules for `verify`) |
| `rift_repair` *(Rust)* | `symbol` | `test`, `diagnostic`, `budget_chars` (6000), `include_callers`, `include_callees` | `{ok, symbol, failure, contracts, slice, callers, callees, affected_tests, budget_chars, used_chars, truncated, omitted}` |

Symbols may be bare (`add`) or qualified (`mod::add`); resolution
is by short name with module preference.

## `verify_mode` semantics (patch / tx / refactor)

| Mode | Behavior |
|---|---|
| `check` (default) | Tier-0 whole-program (patch: patched file; tx/refactor: whole program) in memory; write only when clean |
| `test` | check + run test/prop/verify suites in memory before writing (tx/refactor) or after writing (patch) |
| `prove` | check + Tier-2 obligations of the touched/renamed symbols |
| `none` | blind write — human-requested only |

Any verification failure: nothing is written (patch/tx/refactor
roll the store back; `rolled_back: true` on tx/refactor).
`rift_patch` legacy boolean `verify` maps `true → check`,
`false → none`.

## Failure & guard codes

| Code | Meaning |
|---|---|
| `E090` | patch rejected — stale `expect_hash`, bad replacement, or store error (msg carries detail) |
| `E091` | symbol not found |
| `E092` | `lock_spec` — edit would change a locked contract header |
| (diagnostics array) | Tier-0/Tier-2 failures as NDJSON-shaped rows with `fix` insertions where safe |

`include_slice=true` attaches the symbol's current slice to
patch/check failures — apply the correction from it instead of
re-reading files. `auto_fix=true` (patch/check) applies safe
`E201`-style fixes + fmt to the candidate text and writes only if
the result checks clean (`auto_fixed` count reported).

## Daemon socket protocol

Newline-delimited JSON, one request per line:

```json
{"id": 1, "tool": "rift_patch", "arguments": {"symbol": "add", "replacement": "..."}}
{"id": 1, "result": {...}}
```

`rift daemon <socket> [target]` serves persistently (~1 ms/call,
detects out-of-band file edits). `rift check` auto-spawns a
per-target daemon (`$TMPDIR/rift-daemon-<hash>.sock`, 15-min idle
exit; `RIFT_DAEMON_IDLE_SECS`, `RIFT_DAEMON_SOCK`).

## Public `@tool` MCP server (different thing)

`rift mcp` exposes **your own** `@tool`-annotated pub fns as an
MCP server (`--schema` prints the tools JSON); `rift tools
--format=mcp|openai|anthropic|jsonschema` exports their schemas
for SDKs. Do not confuse with `rift dev-mcp` (the editing loop).
