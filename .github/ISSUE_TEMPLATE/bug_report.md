---
name: Bug report
about: Report a bug, crash, or parity difference between engines/backends
title: ""
labels: bug
---

> **Before filing:** search open and closed issues for duplicates. Describe the problem, version, and minimal reproduction only — no patches or prescribed fixes, please; we reproduce independently. See [CONTRIBUTING.md](https://github.com/soggybiscuits02/RIFT/blob/main/CONTRIBUTING.md). Security issue? Report it privately via [SECURITY.md](https://github.com/soggybiscuits02/RIFT/blob/main/.github/SECURITY.md).

**Tool & version**
Output of `rift --version` (or `python3 -m rift --version`), or the commit you built:

**Platform**
OS / architecture (e.g. Linux x86_64, Windows x86_64):

**Minimal reproduction**
```rift
"smallest standalone program"
```
```sh
# command you ran, e.g. rift check --agent repro.rf
```

**Expected vs actual**
Expected behavior, actual behavior, and the full diagnostic output (NDJSON with `--agent` is ideal). If engines/backends disagree, say which outputs differ (interpreter / native / WASI; Rust binary / Python).
