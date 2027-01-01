#!/usr/bin/env python3
"""Head-to-head agent eval: RIFT tooling vs raw file editing.

Same scripted competent-editor strategy on every track (gather context
-> apply a plausible first edit -> run tests -> fix -> retest); only
the tooling differs:

  * rift-daemon: one warm `rift daemon` process for the whole eval.
    `rift_map` once, then `rift_patch` with verify_mode="test"
    (Tier-0 check + write + tests in a single socket call) and
    include_slice=true (failures carry the symbol slice inline, so no
    extra slice turn). The Tier-2 task uses verify_mode="prove":
    the wrong edit is refuted statically with an E230 counterexample.
  * rift-baseline: whole-file reads, blind text edits, cold
    human-mode `rift test` subprocesses.
  * python-live: analogous tasks in Python, whole-file reads + blind
    edits + `python3 -m unittest` subprocesses. Executed live.
  * rust-structural: token/turn FLOOR from equivalent Rust sources
    (reads + edits only; compiler/test output excluded). No
    rustc/cargo in this sandbox (`command -v cargo` is empty), so no
    Rust wall-clock is reported -- never estimated.

Tokens = ceil(chars/4) of everything crossing the agent context.
Turns = tool calls. Wall includes real socket/subprocess time.

Tasks: 6 single-file fix-its, 1 Tier-2 @verify(bv) task, 2 multi-file
projects (5 modules, ~70 functions each). Narrative + tables:
bench/comparisons/AGENT_EVAL.md. Raw data: bench/comparisons/agent_eval_results.json.

Usage: python3 bench/comparisons/agent_eval.py [--json out.json] [--quick]
"""
import json
import math
import os
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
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




# ---------------------------------------------------------------- Tier-2 task
TIER2_TASK = {
    "id": "tier2-bv-satadd",
    "title": "@verify(bv) saturation proof (E152 statically, E230)",
    "symbol": "sat_add",
    "wrong": """@verify(bv)
fn sat_add(a: u64, b: u64) -> u64:
  req a <= 100
  ens res >= a
  ens res >= b
  ret a + b""",
    "right": """@verify(bv)
fn sat_add(a: u64, b: u64) -> u64:
  req a <= 9223372036854775807
  req b <= 9223372036854775807
  ens res >= a
  ens res >= b
  if a > 9223372036854775807 - b:
    ret 9223372036854775807
  ret a + b""",
    "src": """@verify(bv)
fn sat_add(a: u64, b: u64) -> u64:
  ens res >= a
  ens res >= b
  ret a + b

fn main() !IO:
  print(sat_add(40, 2))

test "saturates at max":
  assert sat_add(9223372036854775807, 1) == 9223372036854775807
  assert sat_add(40, 2) == 42
""",
}

# ------------------------------------------------------------- multi-file
_PAD_TEMPLATES = [
    "fn {n}(x: u64) -> u64:\n  ret x * {k} + {i}",
    "fn {n}(x: u64) -> u64:\n  ret x * x - x",
    "fn {n}(a: u64, b: u64) -> u64:\n  if a > b:\n    ret a - b\n  ret b - a",
    "fn {n}(x: u64) -> u64:\n  ret x % 97",
    "fn {n}(xs: [u64]) -> u64:\n  ret xs.len()",
    "fn {n}(x: u64) -> u64:\n  mut y = x + 7\n  y = y * 2\n  ret y",
    "fn {n}(s: str) -> u64:\n  ret s.len()",
    "fn {n}(x: u64) -> u64:\n  ret x / 3 + x % 3",
    "fn {n}(a: u64, b: u64) -> u64:\n  ret a * b % 10007",
    "fn {n}(x: u64) -> u64:\n  if x < 10:\n    ret x + 100\n  ret x - 10",
    "fn {n}(xs: [u64]) -> u64:\n  mut t = 0\n  for v in xs:\n    t = t + v\n  ret t",
    "fn {n}(x: u64) -> u64:\n  ret x ^ 23130",
]


def _pads(mod, count):
    out = []
    for i in range(count):
        t = _PAD_TEMPLATES[i % len(_PAD_TEMPLATES)]
        out.append(t.format(n=f"pad_{mod}_{i:02d}", k=3 + i, i=i + 1))
    return "\n\n".join(out) + "\n"


def mf_project_a():
    """Bounds bug in auth.rs against a 5-module, ~70-fn project."""
    files = {
        "models.rf": """type Account:
  id: u64
  cents: u64

type Session:
  token: str
  user: u64

""" + _pads("models", 12),
        "auth.rf": """fn current_user(tokens: [str]) -> str:
  ret tokens[0]

fn is_admin(acct: Account) -> bool:
  ret acct.id == 0

test "current user":
  assert current_user(["ada"]) == "ada"

""" + _pads("auth", 12),
        "ledger.rf": """fn balance(acct: Account) -> u64:
  ret acct.cents

fn transfer(acct: Account, amt: u64) -> u64:
  if amt <= acct.cents:
    ret acct.cents - amt
  ret acct.cents

""" + _pads("ledger", 13),
        "api.rf": """fn login(tokens: [str]) -> str:
  ret current_user(tokens)

""" + _pads("api", 12),
        "cli.rf": """fn main() !IO:
  print(login(["ada"]))

""" + _pads("cli", 13),
    }
    return {
        "id": "mf-bounds",
        "title": "Multi-file: unproven index in auth (E112)",
        "files": files,
        "symbol": "current_user",
        "wrong": """fn current_user(tokens: [str]) -> str:
  req ys.len() > 0
  ret tokens[0]""",
        "right": """fn current_user(tokens: [str]) -> str:
  req tokens.len() > 0
  ret tokens[0]""",
    }


def mf_project_b():
    """Missing @derive(Json) in models, surfaced in ledger."""
    files = {
        "models.rf": """type Account:
  id: u64
  cents: u64

""" + _pads("models", 13),
        "auth.rf": """fn is_admin(acct: Account) -> bool:
  ret acct.id == 0

fn label(acct: Account) -> str:
  ret "acct"

""" + _pads("auth", 12),
        "ledger.rf": """fn report(acct: Account) -> str:
  ret acct.to_json()

fn balance(acct: Account) -> u64:
  ret acct.cents

test "report json":
  assert report(Account(7, 250)) == "{\\"id\\":7,\\"cents\\":250}"

""" + _pads("ledger", 12),
        "api.rf": """fn show(acct: Account) -> str:
  ret report(acct)

""" + _pads("api", 13),
        "cli.rf": """fn main() !IO:
  print(show(Account(7, 250)))

""" + _pads("cli", 12),
    }
    return {
        "id": "mf-derive",
        "title": "Multi-file: missing @derive(Json) in models (E103)",
        "files": files,
        "symbol": "Account",
        "wrong": """@derive(Eq)
type Account:
  id: u64
  cents: u64""",
        "right": """@derive(Json)
type Account:
  id: u64
  cents: u64""",
    }


MF_TASKS_BUILDERS = [mf_project_a, mf_project_b]

# ------------------------------------------------------------------ python
PY_TASKS = [
    {
        "id": "py-bounds",
        "symbol": "first_plus",
        "src": '''def first_plus(xs):
    return xs[0] + 1
''',
        "wrong": '''def first_plus(xs):
    if len(xs) > 1:
        return xs[0] + 1
    return 0
''',
        "right": '''def first_plus(xs):
    if xs:
        return xs[0] + 1
    return 0
''',
        "test": '''import unittest
from app import first_plus

class T(unittest.TestCase):
    def test_empty(self): self.assertEqual(first_plus([]), 0)
    def test_one(self): self.assertEqual(first_plus([1]), 2)
    def test_many(self): self.assertEqual(first_plus([41]), 42)

if __name__ == "__main__":
    unittest.main()
''',
    },
    {
        "id": "py-io-error",
        "symbol": "load_it",
        "src": '''def load_it(p):
    with open(p) as fh:
        return fh.read()
''',
        "wrong": '''def load_it(p):
    try:
        with open(p) as fh:
            return fh.read()
    except KeyError:
        return ""
''',
        "right": '''def load_it(p):
    try:
        with open(p) as fh:
            return fh.read()
    except FileNotFoundError:
        return ""
''',
        "test": '''import os
import tempfile
import unittest
from app import load_it

class T(unittest.TestCase):
    def test_missing(self): self.assertEqual(load_it("/nonexistent/x.txt"), "")
    def test_present(self):
        d = tempfile.mkdtemp()
        p = os.path.join(d, "f.txt")
        with open(p, "w") as fh:
            fh.write("data")
        self.assertEqual(load_it(p), "data")

if __name__ == "__main__":
    unittest.main()
''',
    },
    {
        "id": "py-race",
        "symbol": "Counter",
        "src": '''import threading
import time

class Counter:
    def __init__(self):
        self.n = 0

    def bump(self):
        v = self.n
        time.sleep(0)
        self.n = v + 1
        return self.n
''',
        "wrong": '''import threading
import time

class Counter:
    def __init__(self):
        self.n = 0

    def bump(self):
        lock = threading.Lock()
        with lock:
            v = self.n
            time.sleep(0)
            self.n = v + 1
            return self.n
''',
        "right": '''import threading
import time

class Counter:
    def __init__(self):
        self.n = 0
        self.lock = threading.Lock()

    def bump(self):
        with self.lock:
            v = self.n
            time.sleep(0)
            self.n = v + 1
            return self.n
''',
        "test": '''import threading
import unittest
from app import Counter

class T(unittest.TestCase):
    def test_no_lost_update(self):
        c = Counter()
        ts = [threading.Thread(target=c.bump) for _ in range(20)]
        for t in ts: t.start()
        for t in ts: t.join()
        self.assertEqual(c.n, 20)

if __name__ == "__main__":
    unittest.main()
''',
    },
    {
        "id": "py-overflow",
        "symbol": "add",
        "src": '''I64_MAX = 9223372036854775807

def add(a, b):
    return a + b
''',
        "wrong": '''I64_MAX = 9223372036854775807

def add(a, b):
    return a + b + 1
''',
        "right": '''I64_MAX = 9223372036854775807

def add(a, b):
    return min(a + b, I64_MAX)
''',
        "test": '''import unittest
from app import add, I64_MAX

class T(unittest.TestCase):
    def test_identity(self): self.assertEqual(add(5, 0), 5)
    def test_saturates(self): self.assertEqual(add(I64_MAX, 1), I64_MAX)
    def test_normal(self): self.assertEqual(add(20, 22), 42)

if __name__ == "__main__":
    unittest.main()
''',
    },
    {
        "id": "py-derive",
        "symbol": "User",
        "src": '''from dataclasses import dataclass

@dataclass
class User:
    id: int
    name: str

def main_json():
    return User(7, "ada").to_json()
''',
        "wrong": '''from dataclasses import dataclass

@dataclass
class User:
    id: int
    name: str

    def to_json(self):
        return str(self.__dict__)

def main_json():
    return User(7, "ada").to_json()
''',
        "right": '''import json
from dataclasses import asdict, dataclass

@dataclass
class User:
    id: int
    name: str

    def to_json(self):
        return json.dumps(asdict(self), separators=(",", ":"))

def main_json():
    return User(7, "ada").to_json()
''',
        "test": '''import unittest
from app import main_json

class T(unittest.TestCase):
    def test_json(self):
        self.assertEqual(main_json(), '{\\"id\\":7,\\"name\\":\\"ada\\"}')

if __name__ == "__main__":
    unittest.main()
''',
    },
    {
        "id": "py-lockorder",
        "symbol": "grab",
        "src": '''import threading

def grab(a, b):
    with b:
        with a:
            return a.value + b.value
''',
        "wrong": '''import threading

def grab(a, b):
    with a:
        with b:
            return a.value
''',
        "right": '''import threading

def grab(a, b):
    with a:
        with b:
            return a.value + b.value
''',
        "test": '''import threading
import unittest
from app import grab

ORDER = []

class LockBox:
    def __init__(self, v, tag):
        self.value = v
        self.tag = tag
        self.lk = threading.Lock()
    def __enter__(self):
        self.lk.acquire()
        ORDER.append(self.tag)
        return self
    def __exit__(self, *a):
        self.lk.release()

class T(unittest.TestCase):
    def test_order_and_value(self):
        ORDER.clear()
        la, lb = LockBox(1, "a"), LockBox(2, "b")
        v = grab(la, lb)
        self.assertEqual(ORDER, ["a", "b"])  # documented protocol: a before b
        self.assertEqual(v, 3)

if __name__ == "__main__":
    unittest.main()
''',
    },
]

# ------------------------------------------------------- rust (structural)
RUST_SOURCES = {
    "bounds-e112": """fn first_plus(xs: &[u64]) -> u64 {
    xs[0] + 1
}

fn main() {
    println!("{}", first_plus(&[41]));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first() {
        assert_eq!(first_plus(&[1]), 2);
    }
}
""",
    "effect-e201": """fn load_it(p: &str) -> String {
    std::fs::read_to_string(p).unwrap()
}

fn main() {
    println!("{}", load_it("/x"));
}
""",
    "race-e151": """fn bump(xs: &mut Vec<u64>) -> u64 {
    xs[0] += 1;
    xs[0]
}

fn both() -> u64 {
    let mut ys = vec![0];
    // two threads sharing &mut ys would not compile; needs a Mutex
    bump(&mut ys)
}
""",
    "overflow-e152": """fn add(a: u64, b: u64) -> u64 {
    a + b
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity() {
        assert_eq!(add(5, 0), 5);
    }
}
""",
    "derive-e103": """struct User {
    id: u64,
    name: String,
}

fn main() {
    // no serde_json without implementing serialization by hand
    println!("{}", User(7, "ada".into()).id);
}
""",
    "lockorder-e150": """use std::sync::Mutex;

fn grab(a: &Mutex<u64>, b: &Mutex<u64>) -> u64 {
    let _b = b.lock().unwrap();
    let _a = a.lock().unwrap();
    *a.lock().unwrap()
}

fn main() {}
""",
}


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


def run_cli_test(d, target_arg, agent_mode=False):
    t0 = time.perf_counter()
    args = [sys.executable, LAUNCHER, "test"] + (["--agent"] if agent_mode else []) + [target_arg]
    r = subprocess.run(args, cwd=d, capture_output=True, text=True, timeout=180)
    return r.returncode == 0, r.stdout + r.stderr, time.perf_counter() - t0


class DaemonAgent:
    """RIFT via one warm `rift daemon`: map once, then patch with
    verify_mode=test/prove + include_slice (no slice turn, no test
    subprocess turn)."""

    name = "rift-daemon"

    def __init__(self, meter, sock):
        self.m = meter
        self.sock = sock
        self._mapped = set()

    def _call(self, tool, arguments):
        from rift.devmcp import daemon_call
        t0 = time.perf_counter()
        res = daemon_call(self.sock, tool, arguments, timeout=60)
        self.m.wall += time.perf_counter() - t0
        if isinstance(res, str):
            self.m.charge(res)
        else:
            self.m.charge(json.dumps(res, separators=(",", ":")))
        return res

    def open_context(self, d, symbol=None):
        # Uniform scoped discovery: O(modules) map, then the one slice
        # the agent actually needs (patch failures re-include it inline).
        if d in self._mapped:
            return
        self._mapped.add(d)
        self._call("rift_map", {"target": d, "level": "modules"})
        if symbol:
            self._call("rift_slice", {"target": d, "symbol": symbol})

    def patch(self, d, symbol, new_src, mode):
        self.m.charge(new_src, turn=False)
        res = self._call("rift_patch", {
            "symbol": symbol, "replacement": new_src, "target": d,
            "verify_mode": mode, "include_slice": True})
        # the call itself is the turn (response already charged above by _call
        # with turn=True default in charge? _call charges turn=True) -- ok
        return res

    def test(self, d):
        res = self._call("rift_test", {"target": d})
        return bool(res.get("ok"))


class BaseAgent:
    """Cold whole-file baseline: read everything, blind edits, human
    `rift test` subprocess. Works for single-file and multi-file."""

    name = "rift-baseline"

    def __init__(self, meter):
        self.m = meter

    def read_project(self, d, files):
        for fname in files:
            t0 = time.perf_counter()
            with open(os.path.join(d, fname), encoding="utf-8") as fh:
                content = fh.read()
            self.m.wall += time.perf_counter() - t0
            self.m.charge(content)

    def apply(self, d, symbol, new_src):
        from rift.cli import _store_for
        t0 = time.perf_counter()
        store = _store_for(d)
        item = store.resolve(symbol)
        path = item.abspath
        with open(path, encoding="utf-8") as fh:
            raw = fh.read().encode("utf-8")
        lo, hi = item.byte_span
        repl = new_src if new_src.endswith("\n") else new_src + "\n"
        content = (raw[:lo] + repl.encode("utf-8") + raw[hi:]).decode("utf-8")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(content)
        self.m.wall += time.perf_counter() - t0
        self.m.charge(new_src)

    def test(self, d, target_arg):
        ok, out, dt = run_cli_test(d, target_arg, agent_mode=False)
        self.m.wall += dt
        self.m.charge(out)
        return ok


def _replace_block(text, symbol, new_block):
    """Replace the top-level def/class block named `symbol` in Python source."""
    lines = text.splitlines(keepends=True)
    start = None
    for i, ln in enumerate(lines):
        if ln.startswith(f"def {symbol}(") or ln.startswith(f"class {symbol}"):
            start = i
            break
    if start is None:
        raise ValueError(f"symbol {symbol} not found")
    # include immediately-preceding decorator lines in the replaced span
    def_index = start
    while start > 0 and lines[start - 1].startswith("@"):
        start -= 1
    end = len(lines)
    for j in range(def_index + 1, len(lines)):
        if lines[j].startswith("def ") or lines[j].startswith("class "):
            end = j
            break
    if not new_block.endswith("\n"):
        new_block += "\n"
    return "".join(lines[:start]) + new_block + "".join(lines[end:])


class PyAgent:
    name = "python-live"

    def __init__(self, meter):
        self.m = meter

    def read(self, d):
        t0 = time.perf_counter()
        with open(os.path.join(d, "app.py"), encoding="utf-8") as fh:
            content = fh.read()
        self.m.wall += time.perf_counter() - t0
        self.m.charge(content)
        return content

    def apply(self, d, symbol, new_block):
        t0 = time.perf_counter()
        path = os.path.join(d, "app.py")
        with open(path, encoding="utf-8") as fh:
            content = fh.read()
        content = _replace_block(content, symbol, new_block)
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(content)
        self.m.wall += time.perf_counter() - t0
        self.m.charge(new_block)

    def test(self, d):
        t0 = time.perf_counter()
        r = subprocess.run([sys.executable, "-m", "unittest", "test_app"],
                           cwd=d, capture_output=True, text=True, timeout=120)
        self.m.wall += time.perf_counter() - t0
        self.m.charge(r.stdout + r.stderr)
        return r.returncode == 0


# ---------------------------------------------------------------- runners
def _result(task_id, title, agent_name, ok, meter):
    return {"task": task_id, "title": title, "agent": agent_name,
            "pass": ok, "tokens": meter.tokens, "turns": meter.turns,
            "wall_ms": round(meter.wall * 1000, 1) if meter.wall else None}


def run_single(task, agent_kind, sock=None):
    fname = "app.rf"
    with tempfile.TemporaryDirectory() as d:
        with open(os.path.join(d, fname), "w", encoding="utf-8") as fh:
            fh.write(with_filler(task["src"]))
        meter = Meter()
        if agent_kind == "daemon":
            agent = DaemonAgent(meter, sock)
            agent.open_context(d, task["symbol"])
            mode = task.get("verify_mode", "test")
            agent.patch(d, task["symbol"], task["wrong"], mode)
            r = agent.patch(d, task["symbol"], task["right"], mode)
            ok = bool(r.get("ok"))
            if ok and mode == "prove":
                ok = agent.test(d)
        else:
            agent = BaseAgent(meter)
            agent.read_project(d, [fname])
            agent.apply(d, task["symbol"], task["wrong"])
            ok = agent.test(d, fname)
            if not ok:
                agent.read_project(d, [fname])
                agent.apply(d, task["symbol"], task["right"])
                ok = agent.test(d, fname)
        return _result(task["id"], task["title"], agent.name, ok, meter)


def run_tier2(agent_kind, sock=None):
    task = dict(TIER2_TASK)
    task["verify_mode"] = "prove"
    return run_single(task, agent_kind, sock=sock)


def run_mf(task, agent_kind, sock=None):
    with tempfile.TemporaryDirectory() as d:
        for fname, src in task["files"].items():
            with open(os.path.join(d, fname), "w", encoding="utf-8") as fh:
                fh.write(src)
        meter = Meter()
        if agent_kind == "daemon":
            agent = DaemonAgent(meter, sock)
            agent.open_context(d, task["symbol"])
            agent.patch(d, task["symbol"], task["wrong"], "test")
            r = agent.patch(d, task["symbol"], task["right"], "test")
            ok = bool(r.get("ok"))
        else:
            agent = BaseAgent(meter)
            files = sorted(task["files"])
            agent.read_project(d, files)
            agent.apply(d, task["symbol"], task["wrong"])
            ok = agent.test(d, ".")
            if not ok:
                agent.read_project(d, files)
                agent.apply(d, task["symbol"], task["right"])
                ok = agent.test(d, ".")
        return _result(task["id"], task["title"], agent.name, ok, meter)


def run_py(task):
    with tempfile.TemporaryDirectory() as d:
        with open(os.path.join(d, "app.py"), "w", encoding="utf-8") as fh:
            fh.write(task["src"])
        with open(os.path.join(d, "test_app.py"), "w", encoding="utf-8") as fh:
            fh.write(task["test"])
        meter = Meter()
        agent = PyAgent(meter)
        agent.read(d)
        agent.apply(d, task["symbol"], task["wrong"])
        ok = agent.test(d)
        if not ok:
            agent.read(d)
            agent.apply(d, task["symbol"], task["right"])
            ok = agent.test(d)
        return _result(task["id"], task["id"], agent.name, ok, meter)


def run_rust_structural(task):
    """Token/turn FLOOR for an equivalent Rust baseline: reads + edits
    only (no compiler/test output exists to measure). No wall-clock."""
    src = RUST_SOURCES[task["id"]]
    tokens = 2 * tok(src) + tok(task["wrong"]) + tok(task["right"])
    return {"task": task["id"], "title": task["title"], "agent": "rust-structural",
            "pass": None, "tokens": tokens, "turns": 6, "wall_ms": None,
            "note": "floor: excludes compiler/test output; no rustc in sandbox"}


def _start_daemon():
    d = tempfile.mkdtemp(prefix="riftd-eval-")
    sock = os.path.join(d, "riftd.sock")
    env = dict(os.environ)
    # Tier-2 prove inside the daemon needs the same solver the parent
    # sees: if `import z3` works here, expose its location to the child.
    try:
        import z3 as _z3
        pkg_parent = os.path.dirname(os.path.dirname(_z3.__file__))
        pp = env.get("PYTHONPATH", "")
        if pkg_parent not in pp.split(os.pathsep):
            env["PYTHONPATH"] = pkg_parent + (os.pathsep + pp if pp else "")
    except Exception:
        pass
    riftd_bin = env.get("RIFT_DAEMON_BIN")
    if riftd_bin:
        # Rust daemon (docs/rust-port.md §5) in front, hidden Python daemon
        # behind it for test/prove/mutate proxying (§5.3).
        proxy_sock = os.path.join(d, "python-proxy.sock")
        proxy = subprocess.Popen([sys.executable, LAUNCHER, "daemon", proxy_sock, "."],
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                 env=env)
        for _ in range(100):
            if os.path.exists(proxy_sock):
                break
            time.sleep(0.05)
        proc = subprocess.Popen([riftd_bin, "daemon", sock, ".",
                                 "--python-sock", proxy_sock],
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                env=env)
        proc.proxy_proc = proxy
    else:
        proc = subprocess.Popen([sys.executable, LAUNCHER, "daemon", sock, "."],
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                env=env)
    for _ in range(100):
        if os.path.exists(sock):
            break
        time.sleep(0.05)
    return proc, sock


def main():
    out_path = None
    if "--json" in sys.argv:
        out_path = sys.argv[sys.argv.index("--json") + 1]
    quick = "--quick" in sys.argv
    results = []

    def emit(r):
        results.append(r)
        wall = f"{r['wall_ms']:.0f}ms" if r["wall_ms"] is not None else "  n/a "
        print(f"{r['task']:<18} {r['agent']:<16} pass={r['pass']} "
              f"tokens={r['tokens']:>6} turns={r['turns']} wall={wall}")

    proc, sock = _start_daemon()
    try:
        for task in TASKS:
            emit(run_single(task, "daemon", sock=sock))
            emit(run_single(task, "base"))
        emit(run_tier2("daemon", sock=sock))
        emit(run_tier2("base"))
        for builder in MF_TASKS_BUILDERS:
            task = builder()
            emit(run_mf(task, "daemon", sock=sock))
            emit(run_mf(task, "base"))
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        proxy = getattr(proc, "proxy_proc", None)
        if proxy is not None:
            proxy.terminate()
            try:
                proxy.wait(timeout=5)
            except Exception:
                proxy.kill()

    if not quick:
        for task in PY_TASKS:
            emit(run_py(task))
        for task in TASKS:
            emit(run_rust_structural(task))

    print()
    tracks = {}
    for r in results:
        tracks.setdefault(r["agent"], []).append(r)
    for name, rs in tracks.items():
        passed = sum(1 for r in rs if r["pass"])
        toks = sum(r["tokens"] for r in rs)
        turns = sum(r["turns"] for r in rs)
        wall = sum(r["wall_ms"] for r in rs if r["wall_ms"] is not None)
        print(f"{name:<16} pass {passed}/{len(rs)}  tokens {toks}  turns {turns}  wall {wall:.0f}ms")

    def total(name, task_ids=None):
        rs = [r for r in results if r["agent"] == name
              and (task_ids is None or r["task"] in task_ids)]
        return {"pass": sum(1 for r in rs if r["pass"]), "tasks": len(rs),
                "tokens": sum(r["tokens"] for r in rs),
                "turns": sum(r["turns"] for r in rs),
                "wall_ms": round(sum(r["wall_ms"] for r in rs if r["wall_ms"] is not None), 1)}

    single_ids = [t["id"] for t in TASKS]
    summary = {
        "rift-daemon": total("rift-daemon"),
        "rift-baseline": total("rift-baseline"),
        "python-live": total("python-live"),
        "rust-structural-floor": total("rust-structural"),
        "single6-daemon": total("rift-daemon", single_ids),
        "single6-baseline": total("rift-baseline", single_ids),
    }
    d6, b6 = summary["single6-daemon"], summary["single6-baseline"]
    if d6["tokens"] and b6["tokens"]:
        print(f"\nsingle-file 6 tasks: daemon tokens {d6['tokens']} vs baseline "
              f"{b6['tokens']} ({b6['tokens'] / d6['tokens']:.2f}x fewer), "
              f"turns {d6['turns']} vs {b6['turns']}, wall "
              f"{d6['wall_ms']:.0f}ms vs {b6['wall_ms']:.0f}ms")
    if out_path:
        payload = {
            "tasks": results, "totals": summary,
            "method": ("scripted competent editors; tokens=ceil(chars/4) of context crossings; "
                       "rift-daemon via warm unix-socket daemon (verify_mode=test/prove, "
                       "include_slice); rust-structural is a read+edit token FLOOR with no "
                       "wall-clock (no rustc/cargo in sandbox)"),
            "rust_note": "command -v cargo rustc: empty in sandbox; Rust numbers are structural floors only",
        }
        with open(out_path, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, indent=2)
        print(f"wrote {out_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
