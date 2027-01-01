# Targets & backends

What `rift build` can emit, and where each lane stands. Semantics are locked
across backends (see [spec](spec.md) cross-backend rules); anything a backend
cannot support fails loudly with `E300`, never silently.

| Target | Command | Needs | Status |
| :--- | :--- | :--- | :--- |
| Interpreter (Rust VM) | `rift run` | — | Primary dev loop; decoded-instruction VM |
| Interpreter (Python) | `python3 -m rift run` | Python ≥3.9 | Frozen v0.4 reference |
| Native | `rift build` | `gcc`/`cc`/`clang` on PATH | C11 via gcc/clang; scalar + unboxed-list specialization; hash-indexed dicts |
| Native threaded | `rift build --threaded` | pthreads C compiler | Real `par` threads; conflicts with wasm/record/replay/trace (`E095`) |
| Native release | `rift build --release` | as native | `-O3`, no fuel/depth metering, TCO, proof-guided elision (documented parity exception) |
| WASI | `rift build --wasm` | `zig cc` (or `ziglang` pip) | Runs under Node in tests |
| C source | `rift build --emit-c` | — | Byte-identical C from either engine (except the documented unboxed-list path, spec §11) |
| Zipapp | `rift build --zipapp` | Python toolchain | Single-file self-contained executable |

## Platforms

| Platform | CI coverage | Notes |
| :--- | :--- | :--- |
| Linux x86-64 | Full (test, rust, native benches) | Primary development and benchmark platform |
| Windows x86-64 | Build + `cargo test` + smoke (`windows-build` job) | No AF_UNIX daemon lane yet; experimental |
| macOS | Builds from source | No dedicated CI lane yet |

## Honest limits

- Native/WASI are a subset: unsupported constructs error `E300` at build time.
- No LLVM/Cranelift backend; native code is RIR → C → system compiler.
- `async` contracts and branching contract expressions are
  interpreter-enforced (native covers straight-line contracts).
- Tier-2 proofs cover the modelled subset; unmodelled constructs report
  `unsupported`, never a silent pass (`E232`).

See [reference/backends.md](reference/backends.md) for flags, caches, and
the `--release`/`--emit-c` details.
