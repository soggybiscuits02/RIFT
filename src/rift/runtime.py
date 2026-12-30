"""RIFT runtime context (`RiftCtx`) and capability handlers.

Every effect (!FS, !Net, !Clock, !Rand, !IO, !Log) dispatches through
the pinned Ctx vtable. That single indirection buys O(1) mocking
(`with FS.mock(...)`), sandbox denial (E903), and deterministic
record/replay (.rlog) with zero changes to compiled code.
"""
from __future__ import annotations

import json
import os
import random
import time
import urllib.request
from dataclasses import dataclass, field


class RiftTrap(Exception):
    def __init__(self, code: str, msg: str, sym: str = "", fallible: bool = False,
                 detail: dict = None):
        super().__init__(msg)
        self.code = code
        self.msg = msg
        self.sym = sym
        self.fallible = fallible
        self.detail = detail or {}

    def attach_blame(self, blame):
        # Idempotent: first attachment wins, so the innermost failing
        # frame's slice is the one that ships.
        if "blame" not in self.detail:
            self.detail["blame"] = blame

    def to_agent(self, file: str = "") -> str:
        d = {"id": self.code, "sym": self.sym, "msg": self.msg}
        if file:
            d["loc"] = file
        d.update({k: v for k, v in self.detail.items() if k != "bindings"})
        if "bindings" in self.detail:
            d["bindings"] = self.detail["bindings"]
        return json.dumps(d, separators=(",", ":"), ensure_ascii=False)


class PtrVal:
    """Opaque FFI handle (Ptr). Identity is the address; no arithmetic."""
    __slots__ = ("addr",)

    def __init__(self, addr=0):
        self.addr = int(addr)

    def __eq__(self, other):
        return isinstance(other, PtrVal) and self.addr == other.addr

    def __hash__(self):
        return hash(("PtrVal", self.addr))

    def __repr__(self):
        return f"ptr(0x{self.addr:x})"


# --- hashable-key freezing (Map/Set keys; structs are dicts in the
# interp and therefore unhashable natively, so keys are frozen to a
# canonical tuple form and thawed at display/iteration boundaries).
_FROZEN_DICT = "__frozen_dict__"
_FROZEN_LIST = "__frozen_list__"


def _freeze(v):
    if isinstance(v, dict):
        items = tuple(sorted(((_freeze(k), _freeze(x)) for k, x in v.items()),
                             key=repr))
        return (_FROZEN_DICT, items)
    if isinstance(v, list):
        return (_FROZEN_LIST, tuple(_freeze(x) for x in v))
    if isinstance(v, (bytes, bytearray)):
        return ("__frozen_bytes__", bytes(v))
    return v


def _thaw(v):
    if isinstance(v, tuple) and len(v) == 2:
        if v[0] == _FROZEN_DICT:
            return {_thaw(k): _thaw(x) for k, x in v[1]}
        if v[0] == _FROZEN_LIST:
            return [_thaw(x) for x in v[1]]
        if v[0] == "__frozen_bytes__":
            return v[1]
    return v


def _is_frozen(v):
    return isinstance(v, tuple) and len(v) == 2 and v[0] in (
        _FROZEN_DICT, _FROZEN_LIST, "__frozen_bytes__")


def fmt_value(v, _depth=0) -> str:
    # Tasks are cyclic (slots hold a __task self-reference); never
    # recurse into them, and cap depth for any other cyclic value.
    if isinstance(v, PtrVal):
        return f"ptr(0x{v.addr:x})"
    if isinstance(v, dict) and v.get("__type__") == "Task":
        _st = "done" if v.get("done") else f"state={v.get('state', 0)}"
        return f"Task({_st})"
    if _depth > 8:
        return "..."
    if v is None:
        return "None"
    if v is True:
        return "true"
    if v is False:
        return "false"
    if isinstance(v, tuple) and len(v) == 2 and v[0] == "__enum__":
        return v[1]
    if isinstance(v, float):
        return repr(v)
    if isinstance(v, str):
        return v
    if isinstance(v, (bytes, bytearray)):
        return v.decode("utf-8", "replace")
    if isinstance(v, list):
        return "[" + ", ".join(fmt_value(x, _depth + 1) for x in v) + "]"
    if isinstance(v, dict):
        items = [(k, x) for k, x in v.items() if k != "__type__"]
        def _kk(k):
            return fmt_value(_thaw(k), _depth + 1) if _is_frozen(k) else f"{k}"
        return "{" + ", ".join(f"{_kk(k)}: {fmt_value(x, _depth + 1)}" for k, x in items) + "}"
    return str(v)


@dataclass
class Ctx:
    fuel: int = None                 # None = unlimited
    mem_limit: int = None            # bytes, None = unlimited
    mem_used: int = 0
    trace_mode: int = 0              # 0 off, 1 record, 2 replay
    trace: list = field(default_factory=list)
    replay_log: list = field(default_factory=list)
    replay_idx: int = 0
    seed: int = 0
    deterministic: bool = False
    clock_fixed: int = None
    fs_root: str = None              # sandbox jail root (cwd default)
    net_allowed: bool = True
    out: list = field(default_factory=list)    # print() lines
    logs: list = field(default_factory=list)   # log.info lines
    _rng: random.Random = field(default=None, repr=False)
    _clock_tick: int = field(default=1_700_000_000, repr=False)
    mocks: list = field(default_factory=list)  # [(effect, handler)]
    caps: dict = field(default_factory=dict, repr=False)
    blame: bool = False              # causal blame ring capture (machine.py parity)

    def __post_init__(self):
        if self._rng is None:
            self._rng = random.Random(self.seed)
        if not self.caps:
            self.caps = {
                "FS": RealFS(self), "Net": RealNet(self), "IO": RealIO(self),
                "Log": RealLog(self), "Clock": RealClock(self),
                "Rand": RealRand(self), "Unsafe": RealUnsafe(self),
                "Err": RealUnsafe(self), "Crypto": RealUnsafe(self),
                "Env": RealIO(self),
            }

    # ---- fuel / mem ---------------------------------------------------
    def charge_fuel(self, cost: int, sym: str):
        if self.fuel is None:
            return
        self.fuel -= cost
        if self.fuel < 0:
            raise RiftTrap("E901", "fuel exhausted", sym,
                           detail={"fuel": 0})

    def charge_mem(self, n: int, sym: str):
        self.mem_used += n
        if self.mem_limit is not None and self.mem_used > self.mem_limit:
            raise RiftTrap("E902", f"memory limit {self.mem_limit}B exceeded "
                                   f"(used {self.mem_used}B)", sym,
                           detail={"mem_limit": self.mem_limit})

    def free_mem(self, n: int):
        self.mem_used = max(0, self.mem_used - n)

    # ---- capability dispatch ------------------------------------------
    def handler(self, effect: str):
        for eff, h in reversed(self.mocks):
            if eff == effect:
                return h
        h = self.caps.get(effect)
        if h is None:
            raise RiftTrap("E903", f"capability !{effect} denied (no handler)",
                           fallible=True)
        return h

    def dispatch(self, effect: str, op: str, args: tuple, sym: str = ""):
        if self.trace_mode == 2:  # replay
            if self.replay_idx >= len(self.replay_log):
                raise RiftTrap("E910", "replay log exhausted (trace mismatch)",
                               sym, detail={"op": op})
            entry = self.replay_log[self.replay_idx]
            self.replay_idx += 1
            if entry.get("eff") != effect or entry.get("op") != op:
                raise RiftTrap("E910",
                               f"replay mismatch: expected {entry.get('eff')}.{entry.get('op')}, "
                               f"got {effect}.{op} (args {args!r})", sym)
            return entry.get("result")
        h = self.handler(effect)
        if op == "print" and isinstance(h, MockHandler):
            # print is the observation channel: dict-mocks replace
            # external IO (env/fs/net), never the program's own output
            h = self.caps.get(effect, h)
        fn = getattr(h, op, None)
        if fn is None:
            raise RiftTrap("E903", f"capability !{effect} has no operation '{op}'",
                           sym, fallible=True)
        result = fn(*args)
        if self.trace_mode == 1:  # record
            self.trace.append({"eff": effect, "op": op,
                               "args": [jsonable(a) for a in args],
                               "result": jsonable(result)})
        return result

    def push_mock(self, effect: str, handler):
        self.mocks.append((effect, handler))

    def pop_mock(self, effect: str):
        for i in range(len(self.mocks) - 1, -1, -1):
            if self.mocks[i][0] == effect:
                del self.mocks[i]
                return


def jsonable(v):
    if isinstance(v, PtrVal):
        return {"__ptr__": v.addr}
    if isinstance(v, tuple) and len(v) == 2 and v[0] == "__enum__":
        return {"__enum__": v[1]}
    if isinstance(v, dict):
        return {str(_thaw(k)): jsonable(x) for k, x in v.items()}
    if isinstance(v, (list, tuple)):
        return [jsonable(x) for x in v]
    if isinstance(v, (str, int, float, bool)) or v is None:
        return v
    return str(v)


def unjsonable(v):
    if isinstance(v, dict) and set(v.keys()) == {"__enum__"}:
        return ("__enum__", v["__enum__"])
    if isinstance(v, dict):
        return {k: unjsonable(x) for k, x in v.items()}
    if isinstance(v, list):
        return [unjsonable(x) for x in v]
    return v


# ---------------------------------------------------------------- handlers
class RealFS:
    def __init__(self, ctx: Ctx):
        self.ctx = ctx

    def _path(self, p: str) -> str:
        root = self.ctx.fs_root or os.getcwd()
        full = os.path.normpath(os.path.join(root, str(p))) \
            if not os.path.isabs(str(p)) else os.path.normpath(str(p))
        if self.ctx.fs_root is not None:
            rroot = os.path.normpath(self.ctx.fs_root)
            if not (full == rroot or full.startswith(rroot + os.sep)):
                raise RiftTrap("E903",
                               f"capability !FS denied: '{p}' escapes sandbox root",
                               fallible=True)
        return full

    def read(self, p):
        full = self._path(p)
        try:
            with open(full, "r", encoding="utf-8") as fh:
                return fh.read()
        except FileNotFoundError:
            raise RiftTrap("E904", f"!FS read: file not found: {p}", fallible=True)
        except OSError as e:
            raise RiftTrap("E904", f"!FS read failed: {e}", fallible=True)

    def write(self, p, data):
        full = self._path(p)
        try:
            os.makedirs(os.path.dirname(full) or ".", exist_ok=True)
            with open(full, "w", encoding="utf-8") as fh:
                fh.write(data if isinstance(data, str) else fmt_value(data))
        except OSError as e:
            raise RiftTrap("E904", f"!FS write failed: {e}", fallible=True)
        return None

    def exists(self, p):
        return os.path.exists(self._path(p))


class RealNet:
    def __init__(self, ctx: Ctx):
        self.ctx = ctx

    def _check(self, url):
        if not self.ctx.net_allowed:
            raise RiftTrap("E903",
                           f"capability !Net denied for '{url}' (sandbox)",
                           fallible=True)

    def get(self, url):
        self._check(url)
        try:
            with urllib.request.urlopen(str(url), timeout=5) as r:
                return r.read().decode("utf-8", "replace")
        except Exception as e:
            raise RiftTrap("E904", f"!Net get failed: {e}", fallible=True)

    def post(self, url, body):
        self._check(url)
        try:
            req = urllib.request.Request(
                str(url), data=(body if isinstance(body, bytes)
                                else str(body).encode()),
                method="POST")
            with urllib.request.urlopen(req, timeout=5) as r:
                return r.read().decode("utf-8", "replace")
        except Exception as e:
            raise RiftTrap("E904", f"!Net post failed: {e}", fallible=True)


class RealIO:
    def __init__(self, ctx: Ctx):
        self.ctx = ctx

    def print(self, v):
        self.ctx.out.append(fmt_value(v))
        return None

    def env(self, name):
        return os.environ.get(str(name), "")


class RealLog:
    def __init__(self, ctx: Ctx):
        self.ctx = ctx

    def info(self, msg):
        self.ctx.logs.append(fmt_value(msg))
        return None


class RealClock:
    def __init__(self, ctx: Ctx):
        self.ctx = ctx

    def now(self):
        if self.ctx.clock_fixed is not None:
            return self.ctx.clock_fixed
        if self.ctx.deterministic:
            self.ctx._clock_tick += 1
            return self.ctx._clock_tick
        return int(time.time())


class RealRand:
    def __init__(self, ctx: Ctx):
        self.ctx = ctx

    def int(self, lo, hi):
        lo, hi = int(lo), int(hi)
        if hi < lo:
            raise RiftTrap("E152", f"rand.int: empty range {lo}..{hi}")
        return self.ctx._rng.randint(lo, hi)

    def float(self):
        return self.ctx._rng.random()


class RealUnsafe:
    def __init__(self, ctx=None):
        self.ctx = ctx

    def abort(self, msg):
        raise RiftTrap("E161", f"abort: {fmt_value(msg)}")


class MockHandler:
    """In-memory capability handler built from a dict literal.

    FS.read(path) looks up `path`; Net.get(url) looks up `url`;
    writes mutate the map. Missing key -> E905 mock_miss (fallible,
    so `?` propagation turns it into None like a real IO failure).
    """

    def __init__(self, effect: str, mapping: dict):
        self.effect = effect
        self.map = {str(k): v for k, v in (mapping or {}).items()}

    def _lookup(self, key):
        k = str(key)
        if k not in self.map:
            raise RiftTrap("E905",
                           f"mock !{self.effect} miss: no entry for '{k}'",
                           fallible=True)
        return self.map[k]

    def read(self, path):
        v = self._lookup(path)
        return v if isinstance(v, str) else fmt_value(v)

    def get(self, url):
        v = self._lookup(url)
        return v if isinstance(v, str) else fmt_value(v)

    def post(self, url, body):
        return self.get(url)

    def write(self, path, data):
        self.map[str(path)] = data
        return None

    def exists(self, path):
        return str(path) in self.map

    def __getattr__(self, name):
        # any other op on a mock returns the stored value for arg0
        def _op(*args):
            if args:
                return self._lookup(args[0])
            raise RiftTrap("E905", f"mock !{self.effect} has no op '{name}'",
                           fallible=True)
        return _op
