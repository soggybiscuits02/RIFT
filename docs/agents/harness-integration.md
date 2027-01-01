# Harness integration (for agent builders)

Three supported paths, best first. All three reach the same
handlers; pick by what your harness can do. The paste-ready
agent-ready version of this page is the
[skill](../../skills/rift/SKILL.md) — drop it into your coding
agent verbatim.

## Path A — MCP stdio: `rift dev-mcp` (recommended)

One stdio process serves the whole editing loop
([tools](../reference/devmcp-tools.md), MCP `2024-11-05`):

```json
{
  "mcpServers": {
    "rift": {
      "command": "rift",
      "args": ["dev-mcp", "."],
      "env": { "RIFT_LOCK_SPEC": "1" }
    }
  }
}
```

Drive edits **only** through the tools (never raw whole-file text
edits): `rift_map` → `rift_impact` → `rift_slice` →
`rift_patch`/`rift_tx`/`rift_refactor` → `rift_test(blame=true)`.
See [editing loop](../guide/editing-loop.md) for the protocol.

## Path B — warm daemon socket (custom harnesses)

Newline-delimited JSON over a unix socket, ~1 ms/call:

```sh
rift daemon /tmp/rift.sock . &
```

```python
import socket, json
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect("/tmp/rift.sock")
def call(tool, **args):
    s.sendall((json.dumps({"id": 1, "tool": tool, "arguments": args}) + "\n").encode())
    buf = b""
    while b"\n" not in buf:
        buf += s.recv(65536)
    return json.loads(buf)["result"]
```

`rift check` auto-spawns a per-target daemon (same protocol);
external tools can attach to the cached-item store concurrently.

## Path C — CLI subprocess

```python
import subprocess, json, os
def rift(*args, agent=False):
    cmd = ["rift"] + (["--agent"] if agent else []) + list(args)
    r = subprocess.run(cmd, capture_output=True, text=True)
    if agent:
        return [json.loads(l) for l in r.stdout.splitlines() if l.strip()], r.returncode
    return r.stdout, r.returncode

rows, rc = rift("check", ".", agent=True)          # NDJSON diagnostics
out, rc = rift("test", "--agent", "--blame", "main.rf")
```

Parse `--agent` rows defensively: the clean summary row has **no**
`id`; failure rows carry `fix{offset, ins}` for machine-applied
fixes. Exit codes: 0 clean / 1 diagnostics / 2 usage / 3 no solver.

## Token economics (why bother)

Measured on 9 scripted agent tasks (warm daemon vs cold CLI,
same pass rate): **3.84× fewer tokens, 1.9× fewer turns, 4.2×
faster wall-clock** ([bench](../../bench/comparisons/AGENT_EVAL.md)). The
mechanisms:

- `rift_map` at `level="modules"` = O(modules) orientation,
  ~10× smaller than reading files; scope with `module=`/`query=`.
- `rift_slice` returns one symbol + deps, with its hash — no
  whole-file reads, no re-reads after failed patches
  (`include_slice`).
- Verify-in-call (`verify_mode="test"`) folds check+test+write
  into one round-trip; `auto_fix` applies `E201` fixes locally.
- Canonical `fmt` maximizes KV-cache reuse across turns
  (comment-only edits are cache-free via content hashing).

## Ground rules for harness code

- **Branch on `ok`/`id`, never on exceptions.** Tool failures are
  data (`{"ok": false, "id": "E090", ...}`).
- **Never bypass the sandbox by shelling out.** `proc.run` needs
  a `--allow proc` grant / mock scope; `E903` is the design.
- **Pass `expect_hash`** from the last slice you saw; parallel
  agents then fail loudly (`E090`) instead of clobbering.
- **`target` absolute** when the harness cwd ≠ project root.
- Smoke-test the wire before trusting it: `tools/list` →
  `rift_check` → `rift_slice` → a patch with
  `verify_mode="test"` (see the skill's harness section).
