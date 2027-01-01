# Security Policy

> [!WARNING]
> **RIFT is pre-1.0.** Capability boundaries (effects, sandbox grants, mock
> scopes) are enforced by the checker and runtimes, but treat the toolchain
> as young: do not expose untrusted code execution without the sandbox
> (`rift sandbox`, fuel/memory caps) and explicit grants.

## Report a vulnerability

Report it privately through [GitHub Security Advisories](https://github.com/soggybiscuits02/RIFT/security/advisories/new). Please don't open a public issue. Include:

- The component and its version (`rift --version` or `python3 -m rift --version`) or commit.
- Your operating system and architecture.
- The smallest `.rf` program or command that shows the problem, and what an attacker could do with it (e.g. escaping the sandbox, effect/capability bypass, codegen breaking memory safety, crashes on untrusted source).

We'll acknowledge your report, work on a fix with you, and agree when to make it public. Only the latest release gets fixes.

## What's in scope

- **Checker:** missed effect/ownership errors, ways around `!Unsafe`/capability checks, unsound Tier-2 claims presented as proofs.
- **Runtimes:** fuel/memory/capability enforcement, sandbox escapes, deterministic replay integrity.
- **Codegen:** native/WASI output that breaks memory safety or backend parity (traps included).
- **Tooling:** daemon/MCP handlers that write outside the verified-patch contract, installer/build scripts.

## What RIFT does and doesn't protect

- **Effects are declarations, enforced everywhere:** calling without declaring is `E201`; `!Unsafe` gates FFI; capability grants (`--allow proc:...`) are explicit, denial is `E903`.
- **The sandbox is limits, not isolation:** fuel/memory caps and seeded determinism bound execution, but `rift run` is not an OS sandbox. For untrusted agent-generated code, run in a container/VM as well.
- **Native code is trusted:** `extern fn` and `--link` run with your privileges. That's the point of `!Unsafe` — and why it must never be granted implicitly.
