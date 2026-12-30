# RIFT documentation — for agents (and the humans driving them)

This tree is the learn-by-reading path for RIFT: **guide** pages
teach the workflow, **reference** pages give exact signatures and
codes, and this index tells you which page to open for which job.
It is written to be pasted into an agent's context wholesale.

## Which toolchain? (read this first)

| | Rust binary `rift` 0.5.0 | Python `python3 -m rift` 0.4.0 |
|---|---|---|
| Subcommands | **26** (incl. `refactor`) | 25 |
| Dev-mcp tools | **10** (incl. `rift_refactor`) | 9 |
| `std/{proc,regex,db}`, `!Proc` | ✅ | `E104` |
| Everything else | byte-identical output, C, diagnostics | (frozen reference) |

Prefer the static binary (`./scripts/build-rift.sh`). Pages mark
Rust-only items explicitly. The normative language definition is
[SPEC.md](../SPEC.md); this tree teaches and indexes it, it does
not replace it. The paste-ready integration prompt is
[prompt.md](../prompt.md); port internals live in
[crates/port.md](../crates/port.md).

## Reading paths by goal

| Goal | Read |
|---|---|
| "I have never seen RIFT" | [getting started](guide/getting-started.md) → [language tour](guide/language-tour.md) |
| "I need to edit code with an agent" | [editing loop](guide/editing-loop.md) → [verification](guide/verification.md) |
| "I need effects, mocks, sandboxing" | [effects & capabilities](guide/effects-capabilities.md) |
| "I'm wiring RIFT into a harness" | [harness integration](agents/harness-integration.md) |
| "Exact flag / signature / code?" | [reference](reference/cli.md) · [stdlib](reference/stdlib.md) · [tools](reference/devmcp-tools.md) · [errors](reference/errors.md) · [backends](reference/backends.md) |
| "One page for my context window" | [cheatsheet](cheatsheet.md) (or `rift spec --compact`) |

## File map

**Guide**

- [Getting started](guide/getting-started.md) — install both
  toolchains, first program, caches, the warm daemon.
- [Language tour](guide/language-tour.md) — syntax with real
  snippets: fns/effects, types, structs/enums, match, closures,
  ownership, contracts, inline tests.
- [Editing loop](guide/editing-loop.md) — map→slice→patch/tx→test
  protocol, `expect_hash`/`lock_spec`/`verify_mode` guards.
- [Verification](guide/verification.md) — tiers 0/1/2, `@verify`/
  `@total`/`@equiv`, blame, mutation, exit codes.
- [Effects & capabilities](guide/effects-capabilities.md) —
  effect tags, `!Err(T)`, mock scopes, sandbox grants, `@secret`.

**Reference**

- [CLI](reference/cli.md) — all 26 subcommands, flags, exit codes,
  NDJSON agent-row shape.
- [Standard library](reference/stdlib.md) — core builtins +
  v0.5 battery (`regex`/`proc`/`db`) signatures and failure modes.
- [Dev-mcp tools](reference/devmcp-tools.md) — the 10 editing
  tools: parameters, response shapes, failure semantics; daemon
  socket protocol; `@tool` server distinction.
- [Error codes](reference/errors.md) — every `E###` by family,
  plus the agent recipe per code.
- [Backends & builds](reference/backends.md) — interpreter /
  native / threaded / WASI, `--release`, `--emit-c`, caches,
  sqlite auto-linking, honest limits.

**For agent builders**

- [Harness integration](agents/harness-integration.md) — MCP /
  daemon-socket / CLI paths with client snippets, token-economics
  measurements, ground rules.
- [Cheatsheet](cheatsheet.md) — one-page tables: surface truth,
  syntax skeleton, effects, stdlib, verification, exit codes.

## Conventions

- Code blocks are real RIFT (from `examples/*.rf` or verified
  probes) unless marked illustrative.
- "Rust binary only" always means: Python engine frozen at v0.4
  rejects it (`E104` / unknown tool / no such subcommand).
- Numbers quoted (speedups, counts) are measured or probed
  against the 0.5.0 binary — see the linked methodology notes.
