# Integration prompt — wire RIFT into this harness

> **How to use:** paste everything below the line into your coding
> agent (Claude Code, Cursor, Copilot, a custom loop, …) with access
> to this project. It is written for an agent starting cold: it
> installs/verifies the toolchain, picks the best integration path
> your harness supports, wires it, and proves it with smoke tests
> before reporting back.

---

You are integrating **RIFT v0.5.1** (Rust binary; the Python engine is
frozen at v0.4 — the `std/{proc,regex,db}` battery, `rift refactor`,
and the `rift_refactor` tool below are Rust-binary only) into this
project's agent harness.
RIFT is a programming language + toolchain built for AI coding
agents: canonical formatting, content-addressed caching, NDJSON
diagnostics with machine-applicable fixes, and verified,
symbol-level editing over MCP/CLI/socket. Your job: make this
harness able to **read, edit, and verify `.rf` code through RIFT**
(never raw whole-file text edits when RIFT tools are available),
then prove the integration works. Work autonomously; report at the
end (format at the bottom).

## Step 0 — Get a working `rift` command

Try in order, stop at the first that prints `rift 0.5.1` (the Python
toolchain prints `rift 0.4.0` and lacks the v0.5 surfaces — prefer
the static binary):

```sh
rift --version                                   # static binary already on PATH
pip install .  # in a RIFT clone                # Python toolchain, then `rift` on PATH
./scripts/build-rift.sh && ./target/release/rift --version   # build the static binary
PYTHONPATH=<rift-clone>/src python3 -m rift --version        # no-install fallback
```

Record the working invocation as **RIFT_CMD** (e.g. `rift`,
`<abs path>/rift`, or `python3 -m rift` with its env). Every command
below uses `RIFT_CMD`. If none work, stop and report the exact
errors — do not fake the integration.

## Step 1 — Learn the surface (2 minutes, do not skip)

```sh
RIFT_CMD spec --compact     # the 1-file language/tool spec — read it fully
RIFT_CMD map .              # this project's skeleton (~60 tokens)
```

Note the project layout and at least one real symbol name from
`map` output — you'll need it for smoke tests.

## Step 2 — Pick ONE integration path

Decision rules, in order:

- **A. MCP dev server (default)** — if your harness can register MCP
  servers, use this. One persistent stdio process exposes the whole
  loop as tools.
- **B. Warm daemon socket** — if MCP config is out of reach but you
  can run code: a unix-socket server, ~1 ms/call, same tool table.
- **C. CLI subprocess** — last resort (any language). `--agent`
  NDJSON on stdout; `check` even auto-spawns the warm daemon behind
  path B after the first call.

Do not implement more than one path unless asked.

### Path A — `rift dev-mcp`

Register this server in wherever your harness keeps MCP server
config (adapt the shell touchpoints to your harness; keep command,
args, and env identical):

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

- Server name: `rift-dev-mcp`, protocol `2024-11-05`.
- If `RIFT_CMD` is not literally `rift`, substitute the full
  command (split into `command` + leading `args`); keep `dev-mcp .`
  semantics. Use the project's absolute path instead of `.` if your
  harness's working directory may differ from the project root.
- `RIFT_LOCK_SPEC=1` is the recommended default: it makes any edit
  that weakens a locked `req`/`ens`/`@total`/`@verify`/`@equiv`
  header fail with `E092` instead of silently changing a contract.

### Path B — warm daemon socket

```sh
RIFT_CMD daemon /tmp/rift.sock . &   # background; same tool table as MCP
```

Protocol: newline-delimited JSON over AF_UNIX —
request `{"id": 1, "tool": "rift_patch", "arguments": {...}}`,
response `{"id": 1, "result": {...}}`. The server detects
out-of-band file edits (stat fingerprint + content hash) before
serving cached items, so external tools can coexist. Python
harnesses can use the shipped one-shot client instead of hand-rolling
sockets: `from rift.devmcp import daemon_call` →
`daemon_call("/tmp/rift.sock", tool, arguments)`.

### Path C — CLI subprocess

Every command takes `--agent` (or set `RIFT_AGENT=1` in the child
env): one JSON object per line on stdout. **Exit codes: `0` ok ·
`1` diagnostics/tests failed · `2` usage · `3` solver missing.**
Minimal driver (Python shown; port mechanically):

```python
import json, subprocess

def rift(*args):
    p = subprocess.run([*RIFT_CMD.split(), *args],
                       capture_output=True, text=True)
    rows = [json.loads(x) for x in p.stdout.splitlines() if x.strip()]
    return p.returncode, rows

rc, rows = rift("check", "--agent", "main.rf")
for d in rows:            # diagnostic rows carry "id"; the summary row does not
    if "id" in d:
        print(d["id"], d.get("loc"), d["msg"], "| need:", d.get("need", ""))
```

Set `RIFT_NO_DAEMON=1` in sandboxed/CI environments if socket
creation is forbidden; behavior is identical, just uncached.

## Step 3 — Wire the editing loop (all paths)

Once connected, drive edits **only** through these tools/commands,
in this order. This is the core protocol — a patch that fails
verification never touches a file, so retrying is cheap and safe.

1. `rift_map` — orient. `level="modules"` for counts-only on huge
   projects; `module=`/`query=` to scope.
2. `rift_slice` — read one symbol's current source (includes its
   content hash in the header).
3. `rift_patch` — replace the symbol's **full** source:
   - `verify_mode="test"` (check + run suites in the same call) for
     normal edits; `"check"` while iterating; `"prove"` when the
     touched fns carry `@verify`/`@total`; never `"none"` in
     automation unless a human asked for a blind write.
   - `expect_hash`: pass the hash from the slice header. A mismatch
     returns `E090` instead of clobbering someone else's edit.
   - `include_slice=true`: failures return the symbol's current
     slice inline — use it, don't re-read the file.
   - `auto_fix=true`: apply safe checker fixes (e.g. missing
     `!IO` effect tag, E201) to your replacement before verifying.
4. `rift_test` with `blame=true` — failures include the causal
   blame slice (last 16 branch/store/call events with symbol +
   line), which usually points at the exact frame to fix.
5. `rift_tx` — for multi-symbol changes (signature change + caller
   updates): applies all patches in memory, verifies the **whole
   program**, writes everything or nothing (`rolled_back: true` on
   failure). Prefer this over sequential `rift_patch` calls.
6. `rift_check` — standalone diagnostics (`auto_fix` writes fixes
   then re-checks). `rift_impact` before renaming/changing a
   symbol; for the rename itself use `rift_refactor` (Rust binary:
   whole-program verified rename with rollback, `dry_run=true` to
   preview). `rift_equiv` to prove a refactor preserves behavior;
   `rift_mutate` to find boundaries your tests miss.

CLI equivalents exist for every tool (`map`, `slice`, `impact`,
`patch --verify`, `check`, `test --agent --blame`, `equiv`,
`mutate`) for harness code paths that shell out.

## Contracts you can rely on

**Tools** (MCP names; daemon `tool` field identical):
`rift_map`, `rift_slice`, `rift_impact`, `rift_patch`, `rift_tx`,
`rift_check`, `rift_test`, `rift_equiv`, `rift_mutate`, and (Rust
binary only) `rift_refactor`.

**Response shapes.** Over MCP `tools/call`, the payload arrives as
JSON text in `content[0].text` (plus `structuredContent` where
applicable). `rift_map`/`rift_slice` return **plain text**;
everything else returns a JSON object. Failures are data, never
transport errors: `{"ok": false, "id": "...", "msg": "..."}` —
branch on `ok`/`id`, not on exceptions.

**Diagnostics** (CLI `--agent` and `rift_check` results): rows are
`{"id", "loc", "sym", "msg", "have", "need", "fix"?, "candidates"?}`
where `fix = {"line", "col", "offset", "ins"}` is a **byte-offset
insertion** you may apply directly. Exit code 1 = diagnostics
present. `check` on a clean target prints one summary row
(`{"ok": true, ...}`) and no diagnostic rows.

**Env knobs:** `RIFT_AGENT=1` (NDJSON everywhere) ·
`RIFT_NO_DAEMON=1` (no auto-daemon for `check`) ·
`RIFT_DAEMON_SOCK` (your socket path) · `RIFT_LOCK_SPEC=1`
(contract-weakening edits fail E092). Everything is deterministic:
seeded RNG/clock, canonical formatting — safe to cache, diff, and
script against.

## Gotchas (each one bites exactly once)

- **Replacement text is the whole item, attributes included.** The
  symbol span includes its `@tool`/`@verify`/etc. lines — a
  replacement that forgets them silently deletes them. Copy the
  slice, edit the body, send it all back.
- **Slice before you patch, always.** The hash in the slice header
  is your `expect_hash`; patching blind invites E090 surprises (or
  worse, clobbering with `verify_mode="none"`).
- **`rift_map`/`rift_slice` are text; the rest are JSON.** Don't
  `json.loads` a slice.
- **A failed patch wrote nothing.** Retry with the corrected
  replacement (or the `include_slice` payload) — no cleanup needed,
  no partial state. `rift_tx` failure likewise rolls back all files.
- **`target` defaults to the server's project dir.** If your
  harness cwd differs from the project root, pass absolute `target`
  paths explicitly in every call.
- **First `check` is slower** (it spawns the warm daemon); ~1 ms
  after. Don't mistake the cold call for the steady-state cost.
- **The v0.5 std battery is Rust-binary only.** `regex.*` is
  pattern-first (`regex.replace(pat, subj, repl)`); `proc.run`
  needs a `!Proc` signature **and** a `--allow proc[:binary,...]`
  grant at run/build time (else fallible `E903`); `db.*` binds
  parameters by value (never interpolate SQL) and has no WASI
  build. In tests prefer `Proc.mock`/`DB.mock` scopes — real
  `proc.run` in a sandbox harness will be denied by design.
  v0.5.1 also Rust-only: `@derive(Sql)` CRUD over `std/db`, `inv <expr>`
  loop invariants for Tier-2, `E154` on unheld `Mutex.get/.set` (use
  `with_lock`), and `rift_refactor` ops `add_param`/`change_ret`.

## Step 4 — Verify (must pass before you report success)

Run these and keep the outputs for your report:

```sh
RIFT_CMD --version                       # expect: rift 0.5.1 (Rust binary; Python prints 0.4.0)
RIFT_CMD spec --compact | head -3        # expect: RIFT v0.5.1 — compact spec…
RIFT_CMD check --agent .                 # expect: exit 0 + {"ok":true,…} on a clean tree
```

Plus, on your chosen path:

- **Path A:** MCP `initialize` → `serverInfo.name == "rift-dev-mcp"`;
  `tools/list` → exactly the 10 tools above on the Rust binary
  (9 on the Python engine, which has no `rift_refactor`);
  `tools/call rift_check`
  on the project → `{"ok": true, "diagnostics": []}` (or real
  diagnostics on a dirty tree — either proves the wire works);
  `tools/call rift_slice` on the symbol from Step 1 → its source.
- **Path B:** raw socket or `daemon_call` round-trip of `rift_check`
  and `rift_slice`, same expectations as A.
- **Path C:** the Step-2 driver snippet runs; introduce a deliberate
  error in a **scratch copy** (e.g. drop `!IO` from a `main`) and
  confirm one `E201` row with a `fix` insertion, exit 1.
- **Write smoke test (all paths):** in a throwaway copy of the
  project, `rift_patch` a trivially safe change (e.g. add `+ 0` to a
  return) with `verify_mode="test"` → `ok: true`, file changed;
  then a deliberately broken replacement (e.g. wrong return type)
  → `ok: false` with diagnostics **and the file byte-identical**.
  Report both outcomes verbatim.

If any check fails, fix the wiring (not the project code) and
re-run. If you are blocked (permissions, no MCP config access, no
toolchain), switch to the next path down and say so explicitly in
your report — do not silently no-op.

## Report format

End with a short report containing:

1. **Path chosen** (A/B/C) and why; the exact `RIFT_CMD`.
2. **Files changed** to wire it (config paths, harness code files)
   with the key snippets inline.
3. **Smoke results**: the verbatim outputs from Step 4.
4. **Defaults you set**: lock-spec on/off, daemon socket path,
   anything environment-specific.
5. **Blockers/degradations**, if any — stated plainly, with the
   fallback you used.
