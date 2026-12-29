# Security Policy

## Supported versions

| Version | Supported |
|---|---|
| 0.1.x | ✅ security fixes on a best-effort basis |
| < 0.1.0 | ❌ upgrade to 0.1.x |

RIFT is pre-1.0; treat APIs and the CLI surface as evolving. Security
fixes land on the latest 0.1.x release branch and in `main`.

## Reporting a vulnerability

Please report privately — do **not** open a public issue.

- Preferred: [GitHub Private Vulnerability Reporting](https://github.com/soggybiscuits02/RIFT/security/advisories/new)
  (“Report a vulnerability” on the Security tab).
- Include: affected version/commit, a minimal `.rf` reproducer (or
  header/input for `bindgen`), the expected vs actual behavior, and
  the backend(s) involved (interpreter / native / WASI / threaded).

We aim to acknowledge reports within a week and to ship a fix or a
documented workaround as soon as practical. Credit is given in the
release notes unless you prefer anonymity. There is no bug bounty;
please don't test on third-party systems you don't own.

## Security model (what RIFT does and doesn't promise)

RIFT's sandboxing story is about **agent-executed code**, and its
boundaries are explicit:

- **Interpreter sandbox.** `rift sandbox` / `rift run` execute with
  declared capabilities only: fuel (`E901`) and memory (`E902`) caps,
  call-depth cap (`E163`), and effect gating — `!Unsafe` is denied by
  default (`E903`, opt-in via `--allow`), secrets cannot reach IO
  sinks (`E210`), and `extern fn` calls trap `E904` in the
  interpreter unless mocked (`Unsafe.mock`). This is the hostile-code
  boundary.
- **Native/WASI binaries are trusted code.** `rift build` output
  honors fuel/mem/env limits and contract/shape traps, but a binary
  built with `!Unsafe`/`extern fn` executes native code with the
  privileges of the user running it. The `!Unsafe` declaration is a
  *disclosure* mechanism (Tier-0 refuses to omit it, `E201`), not a
  sandbox. Audit `extern fn` declarations and `bindgen` output
  before linking them into anything you ship.
- **`bindgen` output is a starting point, not a proof.** Generated
  declarations assume simple C prototypes; review types before use
  (see the `# TODO(rift-bindgen)` markers it emits).
- **Daemon / MCP sockets are local-trust.** `rift daemon` serves a
  unix socket; `rift dev-mcp` serves stdio. Anyone who can reach the
  socket can invoke patch/test within the target project. Run them
  per-user, inside your trust boundary — the same posture as an LSP
  server.
- **No network egress by design in the interpreter** beyond declared
  `!Net` capabilities; note the reference implementation itself only
  reaches the network for pip installs of optional tooling
  (ziglang/z3-solver) at your explicit request.

### Known limitations (documented, not hidden)

- Contract enforcement on native builds covers straight-line
  `req`/`ens` expressions on regular functions; `async` functions and
  branching contract expressions are interpreter-enforced only
  (SPEC.md §Cross-backend). This is a parity gap, not a sandbox hole.
- FFI marshalling trusts the declared C signature to match the
  `extern fn` declaration (as in C itself); a lying declaration is
  undefined behavior in the linked binary.
- The SMT prover runs external solvers when configured; solver
  binaries are invoked with generated SMT-LIB only.

## Hardening checklist for embedders

1. Run untrusted RIFT with `rift sandbox --fuel=N --mem=M` and no
   `--allow` grants beyond what the program declares.
2. Deny `!Unsafe` unless the program's `extern fn` set is reviewed.
3. Generate bindings with `rift bindgen`, review TODOs, and pin the
   linked objects/libraries by hash in your build.
4. Serve `rift daemon` on a per-user socket with restrictive
   permissions; never expose it on a shared host.
