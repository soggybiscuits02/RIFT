#!/usr/bin/env python3
"""Head-to-head agent eval: RIFT tooling vs raw file editing.

Same scripted competent-editor strategy on both sides (read context ->
apply a plausible first edit -> run tests -> fix -> retest); only the
tooling differs:

  * RIFT agent: `rift map` + `rift slice` for context, `rift_patch`
    with Tier-0 verify (bad edits rejected in-memory with an NDJSON
    diagnosis, file untouched), `rift test --agent` NDJSON output.
  * Baseline agent: read whole files, blind text edits, human-mode
    `rift test` output.  No verify step — a Tier-0-invalid first edit
    lands on disk and costs a full extra read/edit/test cycle.

Metrics per run: tokens (chars/4 of everything crossing the agent
context: reads, slices, diagnoses, test output, and text written),
turns (tool calls), wall-clock (real, incl. test subprocesses).

These are scripted agents, so the numbers isolate the *tooling*
differential (context size + verify), not LLM capability.  Drop in a
real model by replacing RiftAgent/BaseAgent tool calls with LLM turns:
the task set, meter, and goal checks stay the same.

Usage: python3 bench/agent_eval.py [--json out.json]
"""
import json
import math
import os
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "src"))
LAUNCHER = os.path.join(ROOT, "rift")


def tok(text):
    return max(1, math.ceil(len(text) / 4))


# ---------------------------------------------------------------- tasks
TASKS = [
    {
        "id": "bounds-e112",
        "title": "Index into possibly-empty list (E112)",
        "symbol": "first_plus",
        "wrong": """fn first_plus(xs: [u64]) -> u64:
  req ys.len() > 0
  ret xs[0] + 1""",
        "right": """fn first_plus(xs: [u64]) -> u64:
  req xs.len() > 0
  ret xs[0] + 1""",
        "src": """fn first_plus(xs: [u64]) -> u64:
  ret xs[0] + 1

fn main() !IO:
  print(first_plus([41]))

test "first plus":
  assert first_plus([1]) == 2

prop "first plus prop"(x: u64):
  req x < 100
  assert first_plus([x]) == x + 1
""",
    },
    {
        "id": "effect-e201",
        "title": "Missing !FS effect on fs.read (E201)",
        "symbol": "load_it",
        "wrong": """fn load_it(p: str) -> str !IO:
  ret fs.read(p)!""",
        "right": """fn load_it(p: str) -> str !FS:
  ret fs.read(p)!""",
        "src": """fn load_it(p: str) -> str:
  ret fs.read(p)!

fn main() !IO,FS:
  print(load_it("/x"))

test "load":
  with FS.mock({"/x": "data"}):
    assert load_it("/x") == "data"
""",
    },
    {
        "id": "race-e151",
        "title": "Two par branches mutate one list (E151)",
        "symbol": "both",
        "wrong": """fn both() -> u64:
  mut ys = [0]
  let rs = par [bump(ys), bump(ys)]
  mut t = 0
  for v in rs:
    t = t + v
  ret t""",
        "right": """fn both() -> u64:
  mut m: Mutex[[u64], @lvl(1)] = Mutex([0])
  let rs = par [bump_m(m), bump_m(m)]
  mut t = 0
  for v in rs:
    t = t + v
  ret t""",
        "src": """fn bump(xs: [u64]) -> u64:
  req xs.len() > 0
  xs[0] = xs[0] + 1
  ret xs[0]

fn bump_m(m: Mutex[[u64], @lvl(1)]) -> u64:
  let xs = m.get()
  m.lock()
  if xs.len() > 0:
    xs[0] = xs[0] + 1
    m.unlock()
    ret xs[0]
  m.unlock()
  ret 0

fn both() -> u64:
  mut xs = [0]
  let rs = par [bump(xs), bump(xs)]
  mut t = 0
  for v in rs:
    t = t + v
  ret t

test "both":
  assert both() == 3
""",
    },
    {
        "id": "overflow-e152",
        "title": "Unchecked u64 addition overflows (E152, runtime only)",
        "symbol": "add",
        "wrong": """fn add(a: u64, b: u64) -> u64:
  ret a + b + 1""",
        "right": """fn add(a: u64, b: u64) -> u64:
  if a > 9223372036854775807 - b:
    ret 9223372036854775807
  ret a + b""",
        "src": """fn add(a: u64, b: u64) -> u64:
  ret a + b

prop "add identity"(a: u64):
  req a < 9223372036854775807
  assert add(a, 0) == a

prop "add commutes"(a: u64, b: u64):
  assert add(a, b) == add(b, a)
""",
    },
    {
        "id": "derive-e103",
        "title": "to_json() without @derive(Json) (E103)",
        "symbol": "User",
        "wrong": """@derive(Eq)
type User:
  id: u64
  name: str""",
        "right": """@derive(Json)
type User:
  id: u64
  name: str""",
        "src": """type User:
  id: u64
  name: str

fn main() !IO:
  let u = User(7, "ada")
  print(u.to_json())

test "json":
  assert User(7, "ada").to_json() == "{\\"id\\":7,\\"name\\":\\"ada\\"}"
""",
    },
    {
        "id": "lockorder-e150",
        "title": "Lock acquisition inverts @lvl order (E150)",
        "symbol": "grab",
        "wrong": """fn grab(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  b.lock()
  a.lock()
  let v = a.get() + b.get()
  b.unlock()
  a.unlock()
  ret v""",
        "right": """fn grab(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  a.lock()
  b.lock()
  let v = a.get() + b.get()
  b.unlock()
  a.unlock()
  ret v""",
        "src": """fn grab(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  b.lock()
  a.lock()
  let v = a.get() + b.get()
  a.unlock()
  b.unlock()
  ret v

test "grab":
  mut a: Mutex[u64, @lvl(1)] = Mutex(1)
  mut b: Mutex[u64, @lvl(2)] = Mutex(2)
  assert grab(a, b) == 3
""",
    },
]


FILLER = """

fn pad01(x: u64) -> u64:
  ret x * 3 + 1

fn pad02(x: u64) -> u64:
  ret x * x - x

fn pad03(a: u64, b: u64) -> u64:
  if a > b:
    ret a - b
  ret b - a

fn pad04(x: u64) -> u64:
  ret x % 97

fn pad05(xs: [u64]) -> u64:
  ret xs.len()

fn pad06(x: u64) -> u64:
  mut y = x + 7
  y = y * 2
  ret y

fn pad07(s: str) -> u64:
  ret s.len()

fn pad08(x: u64) -> u64:
  ret x / 3 + x % 3

fn pad09(a: u64, b: u64) -> u64:
  ret a * b % 10007

fn pad10(x: u64) -> u64:
  if x < 10:
    ret x + 100
  ret x - 10

fn pad11(xs: [u64]) -> u64:
  mut t = 0
  for v in xs:
    t = t + v
  ret t

fn pad12(x: u64) -> u64:
  ret x ^ 23130

fn pad13(a: u64, b: u64, c: u64) -> u64:
  ret a + b * c

fn pad14(x: u64) -> u64:
  ret 1000000 - x % 1000000

fn pad15(s: str) -> str:
  ret s

fn pad16(x: u64) -> u64:
  ret x * x * x % 97
"""


def with_filler(src):
    return src.rstrip("\n") + "\n" + FILLER


# ---------------------------------------------------------------- agents
class Meter:
    def __init__(self):
        self.tokens = 0
        self.turns = 0
        self.wall = 0.0

    def charge(self, text, turn=True):
        self.tokens += tok(text)
        if turn:
            self.turns += 1


def run_tests(d, fname, agent_mode):
    t0 = time.perf_counter()
    args = [sys.executable, LAUNCHER, "test"] + (["--agent"] if agent_mode else []) + [fname]
    r = subprocess.run(args, cwd=d, capture_output=True, text=True, timeout=120)
    dt = time.perf_counter() - t0
    return r.returncode == 0, r.stdout + r.stderr, dt


class RiftAgent:
    name = "rift"

    def __init__(self, meter):
        self.m = meter

    def open_context(self, d, fname, symbol):
        from rift.cli import _store_for
        store = _store_for(d)
        t0 = time.perf_counter()
        sl = store.slice(symbol)
        need_map = not getattr(self, "_mapped", False)
        mp = "\n".join(store.map_lines()) if need_map else ""
        self.m.wall += time.perf_counter() - t0
        if need_map:
            self._mapped = True
            self.m.charge(mp)
        self.m.charge(sl)

    def apply(self, d, fname, symbol, new_src):
        from rift.devmcp import DevMcp
        t0 = time.perf_counter()
        dev = DevMcp(d)
        res = dev.call("rift_patch", {"symbol": symbol, "replacement": new_src,
                                      "verify": True, "target": d})
        self.m.wall += time.perf_counter() - t0
        self.m.charge(new_src)
        self.m.charge(json.dumps(res, separators=(",", ":")), turn=False)
        return bool(res.get("ok"))

    def test(self, d, fname):
        ok, out, dt = run_tests(d, fname, agent_mode=True)
        self.m.wall += dt
        self.m.charge(out)
        return ok


class BaseAgent:
    name = "baseline"

    def __init__(self, meter):
        self.m = meter

    def open_context(self, d, fname, symbol):
        t0 = time.perf_counter()
        with open(os.path.join(d, fname), encoding="utf-8") as fh:
            content = fh.read()
        self.m.wall += time.perf_counter() - t0
        self.m.charge(content)

    def apply(self, d, fname, symbol, new_src):
        # blind span edit (locate via the store index, but no verify)
        from rift.cli import _store_for
        t0 = time.perf_counter()
        path = os.path.join(d, fname)
        with open(path, encoding="utf-8") as fh:
            content = fh.read()
        store = _store_for(d)
        item = store.resolve(symbol)
        raw = content.encode("utf-8")
        lo, hi = item.byte_span
        repl = new_src if new_src.endswith("\n") else new_src + "\n"
        content = (raw[:lo] + repl.encode("utf-8") + raw[hi:]).decode("utf-8")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(content)
        self.m.wall += time.perf_counter() - t0
        self.m.charge(new_src)
        return True

    def test(self, d, fname):
        ok, out, dt = run_tests(d, fname, agent_mode=False)
        self.m.wall += dt
        self.m.charge(out)
        return ok


def run_task(task, agent_cls):
    fname = "app.rf"
    with tempfile.TemporaryDirectory() as d:
        with open(os.path.join(d, fname), "w", encoding="utf-8") as fh:
            fh.write(with_filler(task["src"]))
        meter = Meter()
        agent = agent_cls(meter)
        agent.open_context(d, fname, task["symbol"])
        agent.apply(d, fname, task["symbol"], task["wrong"])
        ok = agent.test(d, fname)
        if not ok:
            agent.open_context(d, fname, task["symbol"])
            agent.apply(d, fname, task["symbol"], task["right"])
            ok = agent.test(d, fname)
        return {"task": task["id"], "title": task["title"], "agent": agent.name,
                "pass": ok, "tokens": meter.tokens, "turns": meter.turns,
                "wall_ms": round(meter.wall * 1000, 1)}


def main():
    out_path = None
    if "--json" in sys.argv:
        out_path = sys.argv[sys.argv.index("--json") + 1]
    results = []
    for task in TASKS:
        for cls in (RiftAgent, BaseAgent):
            r = run_task(task, cls)
            results.append(r)
            print(f"{r['task']:<16} {r['agent']:<9} pass={r['pass']} "
                  f"tokens={r['tokens']:>5} turns={r['turns']} wall={r['wall_ms']:.0f}ms")
    print()
    totals = {}
    for cls_name in ("rift", "baseline"):
        rs = [r for r in results if r["agent"] == cls_name]
        totals[cls_name] = {
            "pass": sum(1 for r in rs if r["pass"]),
            "tasks": len(rs),
            "tokens": sum(r["tokens"] for r in rs),
            "turns": sum(r["turns"] for r in rs),
            "wall_ms": round(sum(r["wall_ms"] for r in rs), 1),
        }
    rt, bt = totals["rift"], totals["baseline"]
    def ratio(a, b):
        return f"{b / a:.2f}x" if a else "-"
    print(f"RIFT     pass {rt['pass']}/{rt['tasks']}  tokens {rt['tokens']}  turns {rt['turns']}  wall {rt['wall_ms']:.0f}ms")
    print(f"baseline pass {bt['pass']}/{bt['tasks']}  tokens {bt['tokens']}  turns {bt['turns']}  wall {bt['wall_ms']:.0f}ms")
    print(f"RIFT advantage: {ratio(rt['tokens'], bt['tokens'])} fewer tokens, "
          f"{ratio(rt['turns'], bt['turns'])} fewer turns, "
          f"{ratio(rt['wall_ms'], bt['wall_ms'])} wall-clock")
    if out_path:
        payload = {"tasks": results, "totals": totals,
                   "method": "scripted competent-editor agents; tokens=ceil(chars/4) of context crossings"}
        with open(out_path, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, indent=2)
        print(f"wrote {out_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
