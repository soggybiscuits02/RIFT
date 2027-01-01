# Tools

Repository tooling that is not part of the `rift` binary.

| Script | What it does |
| :--- | :--- |
| [`build-rift.sh`](build-rift.sh) | Build the single-file native `rift` binary (`crates/rift-cli`); prefers a fully static glibc binary via `crt-static`, falls back to dynamic. Lands at `target/release/rift`. |

Prerequisites: a Rust toolchain ≥1.88 (`cargo`). For the Python reference
toolchain, see `./install.sh` at the repository root.
