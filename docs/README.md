# RIFT docs

For people using and building RIFT. The normative language definition is
the [spec](spec.md); this tree teaches and indexes it. To wire RIFT into an
agent harness, start with the [skill](../skills/rift/SKILL.md).

| Page | Covers |
| :--- | :--- |
| [guide/getting-started.md](guide/getting-started.md) | Install both toolchains, first program, caches, the warm daemon |
| [guide/language-tour.md](guide/language-tour.md) | Syntax with real snippets: fns/effects, types, structs/enums, match, closures, ownership, contracts, inline tests |
| [guide/editing-loop.md](guide/editing-loop.md) | map→slice→patch/tx→test protocol, `expect_hash`/`lock_spec`/`verify_mode` guards |
| [guide/verification.md](guide/verification.md) | Tiers 0/1/2, `@verify`/`@total`/`@equiv`, blame, mutation, exit codes |
| [guide/effects-capabilities.md](guide/effects-capabilities.md) | Effect tags, `!Err(T)`, mock scopes, sandbox grants, `@secret` |
| [reference/cli.md](reference/cli.md) | All subcommands, flags, exit codes, NDJSON agent-row shape |
| [reference/stdlib.md](reference/stdlib.md) | Core builtins + v0.5 battery (`regex`/`proc`/`db`) signatures |
| [reference/devmcp-tools.md](reference/devmcp-tools.md) | The editing tools: parameters, response shapes, failure semantics |
| [reference/errors.md](reference/errors.md) | Every `E###` by family, plus the agent recipe per code |
| [reference/backends.md](reference/backends.md) | Interpreter / native / threaded / WASI, `--release`, `--emit-c`, caches |
| [spec.md](spec.md) | **Normative** language definition (§11 = accepted Rust-only divergences) |
| [architecture.md](architecture.md) | Compiler design: two engines, RIR, backends, roadmap |
| [rust-port.md](rust-port.md) | Port status and parity discipline |
| [invariants.md](invariants.md) | Architecture invariants and the review checklist (normative) |
| [style.md](style.md) | House style: formatting, file rules, commits |
| [releasing.md](releasing.md) | Version lines and release steps |
| [targets.md](targets.md) | Targets/backends matrix and platform status |
| [agents/harness-integration.md](agents/harness-integration.md) | MCP / daemon-socket / CLI paths for agent builders |
| [cheatsheet.md](cheatsheet.md) | One page to paste into context (or `rift spec --compact`) |

## Which toolchain?

| | Rust binary `rift` 0.5.x | Python `python3 -m rift` 0.4.x (frozen) |
| :--- | :--- | :--- |
| Subcommands | **26** (incl. `refactor`) | 25 |
| Dev-mcp tools | **10** (incl. `rift_refactor`) | 9 |
| `std/{proc,regex,db}`, `!Proc` | Yes | `E104` |
| Everything else | Byte-identical output, C, diagnostics | Frozen reference |

Prefer the static binary (`./tools/build-rift.sh`). Pages mark Rust-only
items explicitly. Code blocks are real RIFT (from `examples/*.rf` or verified
probes) unless marked illustrative.
