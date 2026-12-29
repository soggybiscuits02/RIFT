# Contributing to RIFT

Thanks for helping build the agent-native language. This file covers
setup and review expectations; [AGENTS.md](AGENTS.md) is the detailed
engineering handbook (invariants, error-code map, definition of
done) — read it before your first PR.

## Setup

```sh
git clone https://github.com/soggybiscuits02/RIFT.git
cd RIFT
./install.sh --venv .venv        # or: python3 -m venv .venv && .venv/bin/pip install -e .
. .venv/bin/activate
python3 -m unittest discover -s tests    # 125 tests, ~10s
./rift run examples/hello.rf
```

Requirements: Python ≥ 3.9, **zero runtime dependencies** (stdlib
only — new deps need strong justification). Optional: `gcc` (native
backend tests), `zig` + `node` (WASI tests; `pip install ziglang`
works), `z3-solver` pip package or a solver binary (Tier-2 tests).
Backend tests skip gracefully when tools are missing; CI installs
them all.

## Ground rules

- **Backend parity is sacred.** Interpreter == native == WASI
  (stdout and trap lines byte-identical). Semantic changes need
  `tests/test_backends.py` coverage.
- **Never silently degrade.** Unsupported → loud error
  (`E300`/`E095`/`E904`/`E232`…), TODO comment, or explicit fallback
  documented in SPEC.md — never a guessed stub.
- **Bump `CACHE_VERSION`** in `src/rift/cli.py` when RIR shape or
  runtime semantics change (currently `rir-v9`).
- **Regenerate the golden corpus** (`python3 tests/export_golden.py`)
  when AST, `fmt`, token-stream, or diagnostic shapes change.
- **UTF-8 byte spans** everywhere (lexer, store, fix offsets,
  columns). Hashes are over canonical source bytes, never JSON.
- **Benchmarks:** quote numbers only from `bench/bench.py` runs on
  your machine (see BENCHMARKS.md honesty rules). No Rust timings
  without a toolchain.
- Keep `src/rift/` stdlib-only and Python ≥3.9 compatible.
- Run `./rift fmt` on any `.rf` you touch (formatter is canonical
  and idempotent; CI checks examples).

## Pull requests

- One logical change per PR; describe *what* and *why*, with
  measured evidence for performance claims.
- Include tests with the change (core tests in
  `tests/test_rift.py`, parity tests in `tests/test_backends.py`).
- Update docs you invalidated: SPEC.md, ARCHITECTURE.md, README.md,
  AGENTS.md, `src/rift/spec_text.py` (compact spec), CHANGELOG.md
  under [Unreleased].
- CI must be green: full test suite + native/WASI smoke on
  Python 3.9–3.12.

## Reporting bugs

Open an issue with: RIFT version (`rift spec` header or git rev),
the `.rf` reproducer, backend(s) involved, and expected vs actual
output (include the exact `ERROR …` line). For security issues see
[SECURITY.md](SECURITY.md) — please don't file those publicly.

## License

By contributing you agree your contributions are licensed under the
MIT License (see [LICENSE](LICENSE)).
