# Style

House style for RIFT sources, docs, and commits.

## RIFT sources (`*.rf`)

- Always canonical form: 2-space indent, `:` opens blocks, no `;` or braces.
  Run `./rift fmt` (or `rift fmt`) before committing example/test snippets;
  tests embed sources as strings — keep them formatted too.
- One canonical format, byte-exact and idempotent (it maximizes KV-cache
  reuse for agents). If `fmt` output changes, regenerate the golden corpus.

## Python (`src/rift/`, frozen)

- Stdlib only; Python ≥3.9 compatible. Match surrounding style: dense,
  heavily commented at decision points. Frozen at v0.4 — shared-surface
  changes need the Rust mirror in the same commit (see
  [invariants](invariants.md)).

## Rust (`crates/`)

- Zero external crates. In-tree equivalents only (BLAKE2b, JSON).
- Mirror the Python engine's structure where parity applies; comments at
  decision points explain *why*, matching the Python originals.

## Text files & line endings

- LF everywhere: `.gitattributes` pins `* text=auto eol=lf`. CRLF in embedded
  texts (`runtime_c.txt` parity) breaks exact-shape tests — never relax a
  test to normalize line endings; fix the file.

## Docs

- Normative docs carry `Status: normative` in lines 1–5.
- Links are relative and must resolve; run a link check before PR.
- Numbers carry their lane, host, and run ID (see [bench/README.md](../bench/README.md)).
- No stale inventories: prefer links to the owning doc over copied tables.

## Commits

- Message states what/why, with measured evidence where relevant.
- One behavior change per commit where practical; docs and tests land with
  the code, not after.
