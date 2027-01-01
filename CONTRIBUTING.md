# Contributing to RIFT

Thanks for helping improve RIFT. RIFT is pre-1.0: shared surfaces between the
two engines are parity-locked, and Rust-only surfaces are marked as such
(see [docs/spec.md](docs/spec.md) §11).

## Pull requests

Pull requests are welcome. Keep them focused: one behavior change, with tests
next to the behavior and docs updated in the same commit.

The rules that matter most:

1. **Backend + engine parity is non-negotiable.** Interpreter, native, and
   WASI output — traps included — must agree byte-for-byte, and both CLIs
   must agree on diagnostics and generated C. Add parity coverage in
   `tests/test_backends.py` for backend-affecting changes.
2. **Nothing degrades silently.** Unsupported constructs fail loudly with a
   diagnostic code (`E300`, `E232`, …), never a guessed stub.
3. **Numbers are measured, not asserted.** Performance claims need a
   same-runner receipt following [bench/README.md](bench/README.md).
4. **Golden freshness.** AST, `fmt`, or diagnostic-shape changes require
   regenerating `tests/golden/corpus.json` (`python3 tests/export_golden.py`).

Run the checks before opening a PR:

```sh
cargo test --release
python3 -m unittest discover -s tests
python3 tests/export_golden.py --check
```

## Filing an issue

Include the minimal `.rf` program (or command), the exact command you ran,
and the NDJSON output (`--agent`) — that is usually enough to reproduce.
For feature requests, describe the user-visible problem and desired
behavior. Use the issue templates.

## Security vulnerabilities

Do not file security problems as public issues. Report them privately
through [GitHub Security Advisories](.github/SECURITY.md).

## License

RIFT is [MIT licensed](LICENSE).
