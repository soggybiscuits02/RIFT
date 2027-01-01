#!/usr/bin/env python3
"""With/without eval for the rift_repair capsule (bet 5 proof).

Same bug-fix tasks, two information arms:

- `capsule`: one `rift_repair` call (slice + contracts +
  failure record + callers) — the compiler already searched.
- `search`: the manual loop an agent otherwise runs —
  rift_map, rift_slice, rift_impact, rift_slice(callers),
  rift_test — counted call by call.

Modes:
- Proxy (default, no LLM needed): measures retrieval cost —
  tool turns, response chars fetched (≈ tokens), wall time —
  for assembling the same information. Solve rate is n/a in
  proxy mode (nothing writes a fix); it prices the *search*,
  which is the part the capsule eliminates.
- Live (`--agent-cmd 'cmd ...'` or $REPAIR_EVAL_AGENT): an
  external agent receives {task, mode, workdir} JSON on stdin
  and must print {fixed, tokens_in, tokens_out, turns} JSON on
  stdout. The harness then verifies the fix by running the
  task's test suite. Prices solve rate + real token usage.

Usage: python3 bench/comparisons/repair_eval.py RIFT_BIN [--agent]
Prints one `repair_eval {json}` line (CI annotation channel).
"""
import json
import os
import subprocess
import sys
import tempfile
import time

TASKS = [
    {
        "name": "halve_ens",
        "symbol": "halve",
        "test": "halve works",
        "src": """fn halve(x: i64) -> i64:
  req x > 0
  ens res * 2 == x
  ret x / 2

test "halve works":
  assert halve(10) == 5
  assert halve(7) == 3
""",
    },
    {
        "name": "clamp_ens",
        "symbol": "clamp",
        "test": "clamp caps",
        "src": """fn clamp(x: i64) -> i64:
  req x >= 0
  ens res <= 100
  ret x

test "clamp caps":
  assert clamp(50) == 50
  assert clamp(150) == 100
""",
    },
    {
        "name": "sum_to_off_by_one",
        "symbol": "sum_to",
        "test": "sum to four",
        "src": """fn sum_to(n: i64) -> i64:
  mut s: i64 = 0
  for i in 0..n:
    s = s + i
  ret s

test "sum to four":
  assert sum_to(4) == 10
""",
    },
    {
        "name": "discount_wrong_op",
        "symbol": "discount",
        "test": "discount ten pct",
        "src": """fn discount(p: i64) -> i64:
  req p >= 0
  ret p * 80 / 100

test "discount ten pct":
  assert discount(200) == 180
""",
    },
]


class DevMcp:
    def __init__(self, rift_bin, workdir):
        env = dict(os.environ)
        env["RIFT_NO_DAEMON"] = "1"
        self.proc = subprocess.Popen(
            [rift_bin, "dev-mcp", workdir], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, text=True, env=env)
        self.next_id = 0
        self.turns = 0
        self.chars = 0
        self._rpc({"method": "initialize", "params": {}})

    def _rpc(self, obj):
        self.next_id += 1
        obj = {"jsonrpc": "2.0", "id": self.next_id, **obj}
        self.proc.stdin.write(json.dumps(obj) + "\n")
        self.proc.stdin.flush()
        return json.loads(self.proc.stdout.readline())

    def call(self, name, arguments):
        t0 = time.perf_counter()
        r = self._rpc({"method": "tools/call",
                       "params": {"name": name, "arguments": arguments}})
        wall = time.perf_counter() - t0
        res = r["result"]
        if "structuredContent" in res:
            payload = res["structuredContent"]
        else:
            payload = json.loads(res["content"][0]["text"])
        self.turns += 1
        self.chars += len(json.dumps(payload))
        return payload, wall

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=30)
        except Exception:
            self.proc.kill()


def proxy_arm(rift_bin, task, workdir):
    """Retrieval cost of assembling the repair context by hand."""
    m = DevMcp(rift_bin, workdir)
    wall = 0.0
    try:
        _, w = m.call("rift_map", {})
        wall += w
        sl, w = m.call("rift_slice", {"symbol": task["symbol"]})
        wall += w
        imp, w = m.call("rift_impact", {"symbol": task["symbol"]})
        wall += w
        for caller in imp.get("direct", []):
            _, w = m.call("rift_slice", {"symbol": caller})
            wall += w
        _, w = m.call("rift_test", {"filter": task["test"]})
        wall += w
    finally:
        m.close()
    return {"mode": "search", "turns": m.turns, "chars": m.chars,
            "wall_s": round(wall, 3), "solve_rate": None}


def capsule_arm(rift_bin, task, workdir):
    m = DevMcp(rift_bin, workdir)
    try:
        cap, wall = m.call("rift_repair", {"symbol": task["symbol"],
                                            "test": task["test"]})
    finally:
        m.close()
    return {"mode": "capsule", "turns": m.turns, "chars": m.chars,
            "wall_s": round(wall, 3), "solve_rate": None,
            "used_chars": cap.get("used_chars")}


def live_arm(agent_cmd, task, mode, workdir):
    req = json.dumps({"task": task["name"], "symbol": task["symbol"],
                      "mode": mode, "workdir": workdir})
    t0 = time.perf_counter()
    p = subprocess.run(agent_cmd, input=req, capture_output=True, text=True,
                       timeout=1800)
    wall = time.perf_counter() - t0
    try:
        out = json.loads(p.stdout.strip().splitlines()[-1])
    except Exception:
        out = {}
    return {"mode": mode, "turns": out.get("turns"),
            "tokens_in": out.get("tokens_in"), "tokens_out": out.get("tokens_out"),
            "wall_s": round(wall, 3), "agent_fixed": out.get("fixed")}


def verify_fixed(rift_bin, workdir):
    env = dict(os.environ)
    env["RIFT_NO_DAEMON"] = "1"
    p = subprocess.run([rift_bin, "test", workdir], capture_output=True,
                       text=True, timeout=600, env=env,
                       cwd=workdir)
    return p.returncode == 0


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: repair_eval.py RIFT_BIN", file=sys.stderr)
        return 2
    rift_bin = os.path.abspath(sys.argv[1])
    agent_cmd = os.environ.get("REPAIR_EVAL_AGENT")
    results = {"mode": "live" if agent_cmd else "proxy-retrieval",
               "tasks": {}}
    for task in TASKS:
        with tempfile.TemporaryDirectory() as td:
            app = os.path.join(td, "app.rf")
            with open(app, "w") as fh:
                fh.write(task["src"])
            if agent_cmd:
                arms = {}
                for mode in ("capsule", "search"):
                    # fresh copy per arm so fixes don't leak across
                    with tempfile.TemporaryDirectory() as atd:
                        aapp = os.path.join(atd, "app.rf")
                        with open(aapp, "w") as fh:
                            fh.write(task["src"])
                        arm = live_arm(
                            agent_cmd.split(), task, mode, atd)
                        arm["fixed"] = verify_fixed(rift_bin, atd)
                        arms[mode] = arm
                results["tasks"][task["name"]] = arms
            else:
                appdir = td
                results["tasks"][task["name"]] = {
                    "capsule": capsule_arm(rift_bin, task, appdir),
                    "search": proxy_arm(rift_bin, task, appdir),
                }
    print("repair_eval " + json.dumps(results))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
