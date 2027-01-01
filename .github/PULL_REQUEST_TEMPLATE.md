## What and why

<!-- What changed, and the problem it solves. -->

Closes #

## Verification

<!-- Exact commands you ran and their result, e.g. `cargo test --release` and `python3 -m unittest discover -s tests`. -->

```sh

```

## Checklist

- [ ] Focused test added or updated (backend-affecting changes need parity coverage in `tests/test_backends.py`).
- [ ] `cargo test --release` and `python3 -m unittest discover -s tests` pass.
- [ ] `CACHE_VERSION` bumped in both engines if RIR/runtime semantics changed (see `docs/invariants.md`).
- [ ] Golden regenerated (`python3 tests/export_golden.py`) if AST/fmt/diagnostics changed.
- [ ] Docs updated in the same commit (spec, architecture, README as applicable).
- [ ] Performance claims are measured receipts, not assertions.
- [ ] No local paths, machine names, secrets, or generated files (caches, build outputs) in the diff.
