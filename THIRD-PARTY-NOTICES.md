# Third-party notices

RIFT itself has **zero runtime dependencies** in both implementations:

- **Python (`src/rift/`)** — standard library only (Python ≥3.9). See
  `pyproject.toml` (`dependencies = []`).
- **Rust (`crates/`)** — the workspace depends only on its own path crates
  (`rift-core`, `rift-rir`, `rift-interp`, `rift-cgen`, `riftd`, `rift-cli`).
  BLAKE2b and JSON are implemented in-tree.

Optional external tools are detected at runtime and are not bundled:

| Tool | Used for | License |
| :--- | :--- | :--- |
| gcc / cc / clang | native backend compilation | GPL / Apache-2.0 (upstream) |
| zig (`zig cc`) | WASI backend compilation | MIT (upstream) |
| node | running WASI modules in tests | MIT (upstream) |
| z3 / bitwuzla / cvc5, or the `z3-solver` pip package | Tier-2 SMT proofs | MIT / upstream terms |
| system `sqlite3` | `std/db` linking | public domain (upstream) |

Test-only Python packages (e.g. `pyyaml`, installed by CI) are not runtime
dependencies of RIFT.
