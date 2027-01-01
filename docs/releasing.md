# Releasing

How RIFT versions are cut and published.

## Version lines

| Line | Engine | Status |
| :--- | :--- | :--- |
| `0.4.x` | Python (`src/rift/`, `rift 0.4.x`) | **Frozen.** Bug-fix parity surface only; no new features. |
| `0.5.x` | Rust binary (`rift --version` → `0.5.x`) | **Primary.** New features land here (spec §11 divergences). |

Shared surfaces stay byte-identical between engines; Rust-only surfaces are
marked in [spec §11](spec.md) and [crates/port.md](../crates/port.md).

## Release steps

1. Bump the binary version (crate workspace version in `crates/rift-cli/`)
   and any user-visible version strings; keep the Python line at `0.4.x`.
2. If RIR shape or runtime semantics changed on a shared surface, bump
   `CACHE_VERSION` in **both** engines (see [invariants](invariants.md)).
3. Run the full gate: `cargo test --release`,
   `python3 -m unittest discover -s tests`,
   `python3 tests/export_golden.py --check`. CI must be green on all jobs
   (test / rust / windows-build).
4. Write `releases/vX.Y.Z.md` (see `releases/v0.5.1.md` for the shape):
   what changed, breaking notes, and the verification run IDs.
5. Tag `vX.Y.Z` and publish a GitHub Release from the tag with the notes
   file as the body; attach the static binary when built via
   `tools/build-rift.sh` (record its SHA-256 in the notes).

## Compatibility promise

Pre-1.0, but deliberate: within a minor line, shared-surface behavior
(compiler output, diagnostics, trap lines, `--emit-c` bytes) does not change
silently — any intentional change is a release-note entry.
