# RIFT

A programming language optimized for AI coding agents — canonical formatting,
tiered verification, content-addressed caching, and NDJSON diagnostics with
machine-applicable fixes. Two implementations ship (a frozen Python reference
and a zero-dependency Rust port as one static binary) and must stay
byte-identical on every shared surface. **Goal:** seconds from edit to
complete verdict (types, effects, contracts, reaching tests) through the
`rift` tool alone.

## Route

Read [skills/rift/SKILL.md](skills/rift/SKILL.md) before writing `.rf` or
driving a harness, and [docs/invariants.md](docs/invariants.md) before
changing semantics in either engine.

- **Write RIFT (syntax, idioms, agent driving):** [skills/rift/SKILL.md](skills/rift/SKILL.md), [docs/guide/language-tour.md](docs/guide/language-tour.md)
- **Language definition (normative):** [docs/spec.md](docs/spec.md) — §11 lists the accepted Rust-only divergences
- **Compiler design:** [docs/architecture.md](docs/architecture.md); port status: [docs/rust-port.md](docs/rust-port.md), [crates/port.md](crates/port.md)
- **Invariants & review checklist:** [docs/invariants.md](docs/invariants.md) (parity, byte spans, hashing, `CACHE_VERSION`, golden freshness, measurement honesty)
- **Style:** [docs/style.md](docs/style.md) — formatting, LF endings, commit rules
- **Targets/backends:** [docs/targets.md](docs/targets.md)
- **Releasing:** [docs/releasing.md](docs/releasing.md)
- **Security:** [.github/SECURITY.md](.github/SECURITY.md)
- **Open work:** GitHub Issues (roadmap: [docs/architecture.md](docs/architecture.md#roadmap-in-order))
- **Doc freshness:** keep this file ≤ 8 KiB, zero stale paths; normative docs carry `Status: normative` in lines 1–5.

## Workflow

```sh
cargo test --release                                   # Rust workspace (primary toolchain)
python3 -m unittest discover -s tests                  # Python suite + parity probes
python3 tests/export_golden.py --check                 # golden freshness (AST/fmt/diag changes)
./tools/build-rift.sh                                  # static binary -> target/release/rift
```

- Runtime dependencies: **none** — Python ≥3.9 stdlib only; Rust workspace is
  path-dependencies only (zero external crates is a feature).
- Optional tools are detected at runtime: `gcc/cc/clang` (native), `zig`
  (WASI; or `pip install ziglang`), `node` (WASI tests), an SMT solver or
  `pip install z3-solver` (Tier-2; the `import z3` fallback is mandatory —
  Tier-2 must work in Python-only environments).
- CI (`.github/workflows/ci.yml`) runs the Python suite, `cargo test`, and
  the Windows build; backend tests skip cleanly when tools are absent.

## Finish gate

- [ ] `cargo test --release` and `python3 -m unittest discover -s tests` green.
- [ ] Backend-affecting change → parity test in `tests/test_backends.py` (both engines).
- [ ] RIR/semantics change → `CACHE_VERSION` bumped in **both** engines (see invariants).
- [ ] AST/fmt/diag change → golden regenerated (`tests/export_golden.py`).
- [ ] Rust-only surface → Python untouched; divergence documented in [docs/spec.md](docs/spec.md) §11 + `crates/port.md`.
- [ ] Perf claim → measured same-runner and recorded as a receipt (see [bench/README.md](bench/README.md)); never asserted.
- [ ] Docs updated in the same commit as the behavior (spec, architecture, README, this file, `spec_text.py` if the compact spec changes).

## Invariants (short form — full text in docs/invariants.md)

- **Parity:** Python interp ≡ Rust interp ≡ native ≡ WASI — byte-identical
  stdout and trap lines; CLIs agree on diagnostics, C, and agent JSON.
- **Never silently degrade:** unsupported constructs fail loudly (`E300`,
  `E092`, `E095`, `E232`, …). A TODO is acceptable; a guessed stub is not.
- **Byte spans everywhere; hashes over canonical bytes, never JSON.**
- **`src/rift/` is frozen at v0.4.** Shared surfaces stay parity-bound;
  Rust-only v0.5.x surfaces (`std/{proc,regex,db}`, `rift refactor`, …) are
  documented in spec §11.
- **Measurement honesty:** numbers only from tools actually executed, same
  machine, same methodology — labelled by lane, host, and run.
