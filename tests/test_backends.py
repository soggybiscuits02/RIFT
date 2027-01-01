"""Cross-backend consistency tests: interpreter == native == WASI.

Skips automatically when gcc / zig / node are unavailable.
These tests pin the locked semantics:
  - i64 integers never wrap: overflow traps E152 on every backend
  - division by zero traps E152 on every backend
  - call depth is bounded (E153 past the limit)
  - runtime errors format identically: ERROR <code> msg (at symbol)
  - JSON decode/encode, structs, enums agree across backends
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "src"))

from rift.cli import main as rift_main  # noqa: E402
from rift.runtime import RiftTrap  # noqa: E402
from rift.parser import parse_source  # noqa: E402
from rift.rir import lower_program  # noqa: E402
from rift.runtime import Ctx  # noqa: E402
from rift.types import prepare_program  # noqa: E402

HAS_GCC = shutil.which("gcc") is not None
HAS_ZIG = shutil.which("zig") is not None or bool(os.environ.get("PYTHONPATH"))
NODE = shutil.which("node")

REQUIREMENTS_ENV = os.environ.copy()
if not HAS_ZIG and os.path.isdir("/tmp/zigpkg"):
    REQUIREMENTS_ENV["PYTHONPATH"] = "/tmp/zigpkg"

WASI_RUNNER = r"""
const fs = require('fs');
const { WASI } = require('wasi');
const wasi = new WASI({ version: 'preview1', args: process.argv.slice(3) });
(async () => {
  const bytes = fs.readFileSync(process.argv[2]);
  const { instance } = await WebAssembly.instantiate(bytes, { wasi_snapshot_preview1: wasi.wasiImport });
  const t0 = Date.now();
  const rc = wasi.start(instance);
  process.stderr.write(`__RIFT_TIME_MS__=${Date.now() - t0}\n`);
  process.exitCode = rc;
})().catch(e => { console.error(e); process.exit(1); });
"""



def run_interpreted(src, fuel=10_000_000, mem=10_000_000):
    """Run a .rf source in the interpreter; return (stdout_lines, error_or_None)."""
    with tempfile.TemporaryDirectory() as td:
        path = os.path.join(td, "prog.rf")
        with open(path, "w") as fh:
            fh.write(src)
        old_cwd = os.getcwd()
        os.chdir(td)
        try:
            from rift.interp import Machine
            from rift.rir import lower_program
            from rift.runtime import Ctx
            with open(path) as fh:
                f = parse_source(fh.read(), "prog", path)
            prog, chk = prepare_program({"prog": f})
            chk.check_program()
            fns = lower_program(prog, chk)
            ctx = Ctx()
            out = ctx.out
            m = Machine(prog, fns, ctx, enforce_contracts=True)
            err = None
            try:
                m.call_checked("prog::main", [])
            except RiftTrap as e:
                err = e
            return out, err
        finally:
            os.chdir(old_cwd)


def _build(src, kind):
    """Compile src to native binary or wasm; return path."""
    from rift.cgen import compile_c, generate_c
    f = parse_source(src, "prog", "prog.rf")
    prog, chk = prepare_program({"prog": f})
    diags = chk.check_program()
    if diags:
        raise AssertionError(f"check errors: {[d.id for d in diags]}")
    fns = lower_program(prog, chk)
    csrc = generate_c(prog, fns, "prog::main")
    td = tempfile.mkdtemp(prefix="rift-be-")
    out = os.path.join(td, "prog" + (".wasm" if kind == "wasi" else ""))
    compile_c(csrc, out, kind)
    if kind == "native":
        os.chmod(out, 0o755)
    return out


def run_native(path, env=None):
    e = dict(os.environ)
    if env:
        e.update(env)
    p = subprocess.run([path], capture_output=True, text=True, env=e, timeout=60)
    return [l for l in p.stdout.splitlines() if l.strip()], p.stderr.strip(), p.returncode


def run_wasi(path, env=None):
    with tempfile.TemporaryDirectory() as td:
        js = os.path.join(td, "run.js")
        with open(js, "w") as fh:
            fh.write(WASI_RUNNER)
        cmd = ["node", "--experimental-wasi-unstable-preview1", js, path]
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    return lines, p.stderr.strip(), p.returncode


def all_backends(src):
    """Yield (name, lines, stderr, rc) for every available backend."""
    lines, err = run_interpreted(src)
    interp_err = None
    if err is not None:
        interp_err = f"ERROR {err.code} {err.msg} (at {err.sym})"
    yield "interp", lines, interp_err, (0 if err is None else 1)
    if HAS_GCC:
        path = _build(src, "native")
        yield "native", *run_native(path)
        shutil.rmtree(os.path.dirname(path), ignore_errors=True)
    if HAS_ZIG and NODE:
        path = _build(src, "wasi")
        yield "wasi", *run_wasi(path)
        shutil.rmtree(os.path.dirname(path), ignore_errors=True)


def norm_err(stderr, rc):
    """Normalize an error line for cross-backend comparison."""
    if not stderr:
        return None
    line = [l for l in stderr.splitlines() if l.startswith("ERROR")]
    return line[0] if line else None


class TestCrossBackend(unittest.TestCase):
    def assert_all_agree(self, src, expected_lines=None):
        results = {}
        for name, lines, stderr, rc in all_backends(src):
            results[name] = (lines, norm_err(stderr, rc), rc)
        base = results["interp"]
        for name, (lines, err, rc) in results.items():
            self.assertEqual(lines, base[0], f"{name} stdout differs from interp")
            self.assertEqual(err, base[1], f"{name} error differs from interp")
            if expected_lines is not None:
                self.assertEqual(lines, expected_lines, f"{name} output")
        return results

    def test_overflow_traps_everywhere(self):
        src = """\
fn main() !IO:
  mut x = 9223372036854775807
  mut y = x + 1
  print(y)
"""
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertIsNotNone(err, f"{name} should trap on overflow")
            self.assertTrue(err.startswith("ERROR E152"), f"{name}: {err}")

    def test_div_by_zero_traps_everywhere(self):
        src = """\
fn main() !IO:
  mut x = 10
  mut y = 0
  print(x / y)
"""
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertIsNotNone(err and err.split()[1] if err else None, f"{name} should trap")
            self.assertTrue(err.startswith("ERROR E152"), f"{name}: {err}")

    def test_truncating_division(self):
        src = """\
fn main() !IO:
  print(-7 / 2)
  print(7 / -2)
  print(-7 % 2)
"""
        self.assert_all_agree(src, ["-3", "-3", "-1"])

    def test_call_depth_bounded(self):
        src = """\
fn boom(n: u64) -> u64:
  boom(n + 1)

fn main() !IO:
  print(boom(0))
"""
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertIsNotNone(err, f"{name} should trap on unbounded recursion")
            self.assertTrue(err.startswith("ERROR E163"), f"{name}: {err}")

    def test_json_struct_enum_agree(self):
        src = """\
use std/{fs, json}

type User:
  id: u64
  name: str
  role: enum[Admin, Member, Guest]

fn main() !IO,FS:
  with FS.mock({"/u.json": "{\\"id\\":1,\\"name\\":\\"ada\\",\\"role\\":\\"Admin\\"}"}):
    let raw = fs.read("/u.json")!
    print(raw)
    let u = json.decode[User](raw)!
    print(u.name)
    print(u.id)
    print(u.role)
    print(json.encode(u))
"""
        self.assert_all_agree(src, [
            '{"id":1,"name":"ada","role":"Admin"}',
            "ada", "1", "Admin",
            '{"id":1,"name":"ada","role":"Admin"}',
        ])

    def test_map_set_agree_everywhere(self):
        src = """\
fn main() !IO:
  mut m: Map[str, i64] = {"a": 1, "b": 2}
  let k: str = "c"
  m.insert(k, 3)
  m[k] = 3
  let nums: Map[i64, str] = {10: "x", 20: "y"}
  print(m)
  print(nums)
  print(m["a"] + m[k])
  print(m.get("zz"))
  print(m.contains("b"))
  print(m.keys())
  print(m.values())
  print(m.remove("a"))
  print(m.remove("a"))
  print(m)
  mut s: Set[i64] = {1, 2, 3}
  print(s)
  print(s.contains(2))
  print(s.insert(2))
  print(s.insert(4))
  print(s.keys())
  print(s.remove(1))
  print(s)
  print(hash(m))
"""
        self.assert_all_agree(src, [
            "{a: 1, b: 2, c: 3}", "{10: x, 20: y}", "4", "None", "true",
            "[a, b, c]", "[1, 2, 3]", "true", "false", "{b: 2, c: 3}",
            "{1: true, 2: true, 3: true}", "true", "false", "true",
            "[1, 2, 3, 4]", "true", "{2: true, 3: true, 4: true}",
            "3807400437052947028",
        ])

    def test_struct_map_keys_agree_everywhere(self):
        src = """\
@derive(Eq, Hash)
type Point:
  x: i64
  y: i64

fn main() !IO:
  mut m: Map[Point, i64] = {}
  m.insert(Point(1, 2), 42)
  m[Point(3, 4)] = 7
  print(m.get(Point(1, 2), 0))
  print(m[Point(3, 4)])
  print(m.len())
  print(m.contains(Point(1, 2)))
  print(m.contains(Point(9, 9)))
"""
        self.assert_all_agree(src, ["42", "7", "2", "true", "false"])

    def test_enum_set_keys_agree_everywhere(self):
        src = """\
@derive(Eq, Hash)
enum Color:
  Red
  Green
  Blue

fn main() !IO:
  mut s: Set[Color] = {Red, Green}
  print(s.contains(Red))
  print(s.contains(Color.Blue))
  print(s.contains(Color.Red))
  s.add(Blue)
  print(s.len())
  print(s.remove(Green))
  print(s.contains(Green))
"""
        self.assert_all_agree(src, ["true", "false", "true", "3", "true", "false"])

    def test_set_add_and_map_get_default_agree_everywhere(self):
        src = """\
fn main() !IO:
  mut s: Set[i64] = {1, 2}
  s.add(3)
  s.add(2)
  print(s.len())
  print(s.contains(3))
  let m: Map[str, i64] = {"a": 1}
  print(m.get("a", 9))
  print(m.get("zz", 9))
  print(m.get("zz"))
"""
        self.assert_all_agree(src, ["3", "true", "1", "9", "None"])

    def test_err_effect_and_typed_err_agree_everywhere(self):
        src = """\
type MyErr:
  code: i64

fn pos(x: i64) -> Result[i64, MyErr] !Err(MyErr):
  if x >= 0:
    ret Ok(x)
  ret Err(MyErr(7))

fn helper(x: i64) -> Result[i64, MyErr] !Err(MyErr):
  let v = try pos(x)
  ret Ok(v + 1)

fn plain(x: i64) -> Result[i64, str] !Err:
  if x >= 0:
    ret Ok(x)
  ret Err("neg")

fn main() !IO,Err:
  print(plain(-1))
  print(plain(5))
  match f_helper(-1):
    Ok(v) -> print(v)
    Err(e) -> print(e.code)
"""
        # swap placeholder name for the typed helper
        src = src.replace("f_helper", "helper")
        exp = ["{tag: Err, value: neg}", "{tag: Ok, value: 5}", "7"]
        self.assert_all_agree(src, exp)

    def test_fn_types_and_named_fn_values_agree_everywhere(self):
        src = """\
type Box:
  f: fn(i64) -> i64
  n: i64

fn inc(v: i64) -> i64:
  ret v + 1

fn dbl(v: i64) -> i64:
  ret v * 2

fn apply(f: fn(i64) -> i64, x: i64) -> i64:
  ret f(x)

fn main() !IO:
  print(apply(inc, 41))
  print(apply(dbl, 21))
  let b = Box(dbl, 21)
  print(b.f(b.n))
  let g: fn(i64) -> i64 = inc
  print(g(10))
"""
        self.assert_all_agree(src, ["42", "42", "42", "11"])

    def test_result_match_payload_agree_everywhere(self):
        src = """\
fn f(x: i64) -> Result[i64, str]:
  if x >= 0:
    ret Ok(x)
  ret Err("neg")

fn main() !IO:
  match f(3):
    Ok(v) -> print(v)
    Err(e) -> print(e)
  match f(-1):
    Ok(v) -> print(v)
    Err(e) -> print(e)
  match f(9):
    Ok(_) -> print("any-ok")
    Err(_) -> print("any-err")
  match f(4):
    Ok -> print("bare-ok")
    Err -> print("bare-err")
"""
        self.assert_all_agree(src, ["3", "neg", "any-ok", "bare-ok"])

    def test_opt_match_payload_agree_everywhere(self):
        src = """\
fn maybe(flag: bool) -> u64?:
  if flag:
    ret Some(7)
  ret None

fn main() !IO:
  match maybe(true):
    Some(v) -> print(v)
    None -> print("none")
  match maybe(false):
    Some(v) -> print(v)
    None -> print("none")
  match maybe(true):
    Some -> print("bare-some")
    None -> print("bare-none")
"""
        self.assert_all_agree(src, ["7", "none", "bare-some"])

    def test_stmt_match_does_not_fall_through(self):
        src = """\
enum Color:
  Red
  Green

fn main() !IO:
  match Green:
    Red -> print("red")
    Green -> print("green")
  match 5:
    0 -> print("z")
    _ -> print("m")
"""
        self.assert_all_agree(src, ["green", "m"])

    def test_result_try_agree_everywhere(self):
        src = """\
use std/{fs, json}

fn read_or(path: str) -> Result[str, str] !FS:
  let raw: str = fs.read(path)
  ret Ok(raw)

fn try_read(path: str) -> Result[str, str] !FS:
  let raw: str = try read_or(path)
  ret Ok(raw)

fn parse_or(s: str) -> Result[i64, str]:
  let v: i64 = json.decode(s)
  ret Ok(v)

fn try_parse(s: str) -> Result[i64, str]:
  let v: i64 = try parse_or(s)
  ret Ok(v)

fn main() !IO,FS:
  print(try_read("/nonexistent-xyz-123.txt"))
  with FS.mock({"/a.txt": "hello"}):
    print(try_read("/a.txt"))
  let bad = try_parse("not json")
  print(bad.is_err())
  print(bad.unwrap_or(3))
  print(try_parse("41"))
  let ok_r = Ok(7)
  print(ok_r)
  print(ok_r.is_ok())
  print(ok_r.unwrap_or(0))
  let e: Result[i64, str] = Err("x")
  print(e.is_err())
  print(e.unwrap_or(9))
"""
        self.assert_all_agree(src, [
            "{tag: Err, value: {code: E904, msg: !FS read: file not found: /nonexistent-xyz-123.txt}}",
            "{tag: Ok, value: hello}", "true", "3",
            "{tag: Ok, value: 41}", "{tag: Ok, value: 7}", "true", "7",
            "true", "9",
        ])

    def test_missing_key_traps_everywhere(self):
        src = """\
fn main() !IO:
  let m: Map[str, i64] = {"a": 1}
  print(m["zz"])
"""
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err.startswith("ERROR E150 key not found: 'zz'"), f"{name}: {err}")

    def test_closures_agree_everywhere(self):
        src = """\
fn main() !IO:
  let base: i64 = 40
  let f = |x| x + base
  print(f)
  print(hash(f))
  print([1, 2, 3].map(|x| x + base))
  print([1, 2, 3, 4].filter(|x| x > 2))
  print(f(2))
  let dbl = |x| x * 2
  print([1, 2, 3].map(dbl))
  let seven = || 7
  print(seven())
  let add = |a| |b| a + b
  print(add(3)(4))
  mut x: i64 = 1
  let snap = |y| y + x
  x = 100
  print(snap(1))
  let fs = [dbl, dbl]
  let g = fs[1]
  print(g(5))
"""
        self.assert_all_agree(src, [
            "('__closure__', 'prog::main::__lambda_0', {'base#1': 40})",
            "6075278606267833724", "[41, 42, 43]", "[3, 4]", "42",
            "[2, 4, 6]", "7", "7", "2", "10",
        ])

    def test_with_lock_agrees_everywhere(self):
        src = """\
fn main() !IO:
  mut m: Mutex[u64, @lvl(1)] = Mutex(7)
  print(m.with_lock(|v| v + 1))
  print(m.get())
"""
        self.assert_all_agree(src, ["8", "8"])

    def test_closure_trap_agrees_everywhere(self):
        src = """\
fn main() !IO:
  print([1, 0].map(|x| 10 / x))
"""
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err.startswith("ERROR E152"), f"{name}: {err}")

    def test_env_mock_agrees_everywhere(self):
        # IO.mock swaps the env() handler; print still reaches the
        # real output channel inside the scope on every backend.
        src = """\
fn main() !IO:
  with IO.mock({"K": "hello", "N": "3"}):
    print(redact(env("K") == "hello"))
    print(env("K").len())
    print(env("N").len())
"""
        self.assert_all_agree(src, ["true", "5", "1"])

    def test_env_mock_miss_traps_everywhere(self):
        src = """\
fn main() !IO:
  with IO.mock({"K": "v"}):
    print(env("ZZ").len())
"""
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err.startswith("ERROR E905 mock !IO miss: no entry for 'ZZ'"), f"{name}: {err}")

    def test_derive_agrees_everywhere(self):
        # @derive(Eq, Hash, Json, Cli): generated functions must produce
        # byte-identical results (incl. the exact hash) on all backends.
        src = """\
@derive(Eq, Hash, Json, Cli)
type User:
  id: u64
  name: str
  role: enum[Admin, Member, Guest]

fn main() !IO:
  let a = User(7, "ada", Admin)
  let b = User(7, "ada", Admin)
  print(a == b)
  print(a.eq(b))
  print(a.hash())
  print(a.to_json())
  print(User.from_json(a.to_json())!.name)
  print(User.from_json("bad") == None)
  for tok in a.to_cli():
    print(tok)
  print(User.from_cli(a.to_cli())!.id)
"""
        self.assert_all_agree(src, [
            "true", "true", "1775702568134085288",
            '{"id":7,"name":"ada","role":"Admin"}',
            "ada", "true",
            "--id", "7", "--name", "ada", "--role", "Admin",
            "7",
        ])

    def test_enum_derive_agrees_everywhere(self):
        # @derive(Eq, Hash, Json) on a payload-less enum: Eq is name
        # equality, Hash/Json delegate to the builtins; identical on
        # py-interp, rs-interp and gcc-native.
        src = """\
@derive(Eq, Hash, Json)
enum Color:
  Red
  Green
  Blue

fn main() !IO:
  print(Red.eq(Red))
  print(Red.eq(Blue))
  print(Blue.hash() == hash(Blue))
  print(Green.to_json())
  print(Color.from_json("\\"Blue\\"") == Blue)
  print(Color.from_json("nope") == None)
  print(json.decode[Color]("\\"Red\\"") == Red)
"""
        self.assert_all_agree(src, ["true", "false", "true", '"Green"',
                                     "true", "true", "true"])

    def test_par_mutex_agrees_everywhere(self):
        # par + Mutex[@lvl]: sequential branch order must produce
        # byte-identical output on interp/native/WASI.
        src = """\
fn inc(m: Mutex[u64, @lvl(1)]) -> u64:
  m.lock()
  m.set(m.get() + 1)
  m.unlock()
  ret m.get()

fn main() !IO:
  mut m: Mutex[u64, @lvl(1)] = Mutex(0)
  let rs = par [inc(m), inc(m)]
  print(rs)
  print(m.get())
"""
        self.assert_all_agree(src, ["[1, 2]", "2"])

    def test_async_agrees_everywhere(self):
        # async fn -> Task[T]: poll-pending, await-drive and par of
        # awaited tasks must agree byte-for-byte on all backends.
        src = """\
async fn leaf(x: u64) -> u64:
  ret x + 1

async fn relay(t: Task[u64]) -> u64:
  let v = await t
  ret v * 10

fn enc(b: bool) -> u64:
  if b:
    ret 1
  ret 0

fn main() !IO:
  mut t = relay(leaf(5))
  let was_pending = t.poll() == None
  let v = await t
  let done_now = t.poll() == v
  print(enc(was_pending) * 100 + enc(done_now) * 10 + v)
  mut a = leaf(1)
  mut b = leaf(2)
  let rs = par [await a, await b]
  print(rs)
"""
        self.assert_all_agree(src, ["170", "[2, 3]"])

    def test_fuel_trap_identical(self):
        src = """\
fn main() !IO:
  mut i = 0
  while i < 1000000:
    i = i + 1
  print(i)
"""
        # interpreter honours ctx fuel via CLI --fuel (set small)
        lines, err = run_interpreted_fuel(src, fuel=100)
        self.assertIsNotNone(err)
        self.assertEqual(err.code, "E901")
        if HAS_GCC:
            path = _build(src, "native")
            lines, stderr, rc = run_native(path, env={"RIFT_FUEL": "100"})
            self.assertIn("ERROR E901", stderr)
            shutil.rmtree(os.path.dirname(path), ignore_errors=True)


    def test_slice_pop_agree_everywhere(self):
        src = """fn main() !IO:
  mut xs = [1, 2, 3, 4]
  print(xs.slice(1, 3).len())
  print(xs.slice(3, 99).len())
  print(xs.slice(2, 1).len())
  print(xs.pop())
  print(xs.len())
  print(xs.slice(0, 2).sum())
"""
        self.assert_all_agree(src, ["2", "1", "0", "4", "3", "3"])

def run_interpreted_fuel(src, fuel):
    f = parse_source(src, "prog", "prog.rf")
    prog, chk = prepare_program({"prog": f})
    chk.check_program()
    fns = lower_program(prog, chk)
    from rift.interp import Machine
    from rift.runtime import Ctx
    out = []
    ctx = Ctx(fuel=fuel)
    m = Machine(prog, fns, ctx, enforce_contracts=True)
    err = None
    try:
        m.call_checked("prog::main", [])
    except RiftTrap as e:
        err = e
    return out, err


class TestFFINative(unittest.TestCase):
    """extern fn marshalling on the native backend (libm + custom .o),
    interp E904, and threaded-par cross-backend parity."""

    def _csrc(self, src, threaded=False):
        from rift.cgen import generate_c
        f = parse_source(src, "prog", "prog.rf")
        prog, chk = prepare_program({"prog": f})
        diags = chk.check_program()
        if diags:
            raise AssertionError(f"check errors: {[d.id for d in diags]}")
        fns = lower_program(prog, chk)
        return generate_c(prog, fns, "prog::main", threaded=threaded)

    def _build_ex(self, src, link_args=(), threaded=False):
        from rift.cgen import compile_c
        csrc = self._csrc(src, threaded=threaded)
        td = tempfile.mkdtemp(prefix="rift-ffi-")
        out = os.path.join(td, "prog")
        compile_c(csrc, out, "native", link_args=link_args,
                  threaded=threaded)
        os.chmod(out, 0o755)
        return out

    @unittest.skipUnless(HAS_GCC, "gcc required")
    def test_libm_cos(self):
        src = ("extern fn cos(x: f64) -> f64 !Unsafe\n\n"
               "fn main() !IO,Unsafe:\n  print(cos(0.0))\n")
        path = self._build_ex(src, link_args=("-lm",))
        try:
            lines, err, rc = run_native(path)
        finally:
            shutil.rmtree(os.path.dirname(path), ignore_errors=True)
        self.assertEqual(rc, 0, err)
        self.assertEqual(lines, ["1.0"])

    @unittest.skipUnless(HAS_GCC, "gcc required")
    def test_custom_object_str_ptr(self):
        helper_c = r'''
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
static char buf[128];
const char *greet(const char *name) {
    const char *pre = "hello ";
    size_t n = strlen(pre);
    memcpy(buf, pre, n); memcpy(buf + n, name, strlen(name) + 1);
    return buf;
}
const char *maybe_greet(const char *name) {
    if (!name || !*name) return NULL;
    return greet(name);
}
void *box_long(long long v) { long long *p = (long long*)malloc(sizeof(long long)); *p = v; return p; }
long long unbox_long(void *p) { return *(const long long*)p; }
void *null_ptr(void) { return NULL; }
'''
        src = ("extern fn greet(name: str) -> str !Unsafe\n"
               "extern fn maybe_greet(name: str) -> str? !Unsafe\n"
               "extern fn box_long(v: i64) -> Ptr !Unsafe\n"
               "extern fn unbox_long(p: Ptr) -> i64 !Unsafe\n"
               "extern fn null_ptr() -> Ptr? !Unsafe\n\n"
               "fn main() !IO,Unsafe:\n"
               '  print(greet("rift"))\n'
               '  print(maybe_greet("ffi"))\n'
               '  print(maybe_greet(""))\n'
               "  let p = box_long(123456789)\n"
               "  print(unbox_long(p))\n"
               "  print(null_ptr())\n")
        with tempfile.TemporaryDirectory() as td:
            cpath = os.path.join(td, "helper.c")
            opath = os.path.join(td, "helper.o")
            with open(cpath, "w") as fh:
                fh.write(helper_c)
            p = subprocess.run(["gcc", "-c", "-O2", cpath, "-o", opath],
                               capture_output=True, text=True, timeout=60)
            self.assertEqual(p.returncode, 0, p.stderr)
            path = self._build_ex(src, link_args=(opath,))
            try:
                lines, err, rc = run_native(path)
            finally:
                shutil.rmtree(os.path.dirname(path), ignore_errors=True)
        self.assertEqual(rc, 0, err)
        self.assertEqual(lines, ["hello rift", "hello ffi", "None",
                                 "123456789", "None"])

    def test_interp_e904(self):
        src = ("extern fn cos(x: f64) -> f64 !Unsafe\n\n"
               "fn main() !IO,Unsafe:\n  print(cos(0.0))\n")
        _lines, err = run_interpreted(src)
        self.assertIsNotNone(err)
        self.assertEqual(err.code, "E904")

    def test_threaded_wasm_and_link_wasi_e095(self):
        from rift.cgen import CodegenError, compile_c
        src = ("fn inc(m: Mutex[u64, @lvl(1)]) -> u64:\n"
               "  m.lock()\n  m.set(m.get() + 1)\n  m.unlock()\n"
               "  ret m.get()\n\n"
               "fn main() !IO:\n"
               "  mut m: Mutex[u64, @lvl(1)] = Mutex(0)\n"
               "  let rs = par [inc(m), inc(m)]\n  print(rs)\n")
        csrc_thr = self._csrc(src, threaded=True)
        with tempfile.TemporaryDirectory() as td:
            out = os.path.join(td, "x.wasm")
            with self.assertRaises(CodegenError) as cm:
                compile_c(csrc_thr, out, "wasi", threaded=True)
            self.assertIn("E095", str(cm.exception))
            with self.assertRaises(CodegenError) as cm:
                compile_c(csrc_thr, out, "wasi", link_args=("foo.o",))
            self.assertIn("E095", str(cm.exception))

    def test_threaded_par_mutex_parity(self):
        # The incremented value is captured *inside* the lock: reading
        # m.get() after unlock races other workers (each return would
        # be a legitimate but possibly duplicated counter value, so
        # the sum is nondeterministic by construction).
        src = ("fn inc(m: Mutex[u64, @lvl(1)]) -> u64:\n"
               "  m.lock()\n  m.set(m.get() + 1)\n  let v = m.get()\n"
               "  m.unlock()\n  ret v\n\n"
               "fn main() !IO:\n"
               "  mut m: Mutex[u64, @lvl(1)] = Mutex(0)\n"
               "  let rs = par [inc(m), inc(m), inc(m), inc(m), inc(m)]\n"
               "  mut total: u64 = 0\n"
               "  for v in rs:\n"
               "    total = total + v\n"
               "  print(total)\n"
               "  print(m.get())\n")
        expected = ["15", "5"]
        # interp + sequential native + WASI: identical order-insensitive
        # aggregates (sum 1..5 == 15, counter == 5) on every backend.
        for name, lines, stderr, rc in all_backends(src):
            self.assertEqual(lines, expected, name)
            self.assertEqual(rc, 0, f"{name}: {stderr}")
        # threaded native: real pthreads, same aggregates.
        if HAS_GCC:
            path = self._build_ex(src, threaded=True)
            try:
                lines, err, rc = run_native(path)
            finally:
                shutil.rmtree(os.path.dirname(path), ignore_errors=True)
            self.assertEqual(rc, 0, err)
            self.assertEqual(lines, expected)


class TestThreadedTraps(unittest.TestCase):
    """Traps inside --threaded par workers record into the branch arg
    header and re-trap deterministically at join (branch order):
    identical ERROR line, prior stdout flushed, rc=1 — never a lost
    trap or abort() from a worker thread."""

    def _build_threaded(self, src):
        from rift.cgen import compile_c, generate_c
        f = parse_source(src, "prog", "prog.rf")
        prog, chk = prepare_program({"prog": f})
        diags = chk.check_program()
        if diags:
            raise AssertionError(f"check errors: {[d.id for d in diags]}")
        fns = lower_program(prog, chk)
        csrc = generate_c(prog, fns, "prog::main", threaded=True)
        td = tempfile.mkdtemp(prefix="rift-thrtrap-")
        out = os.path.join(td, "prog")
        compile_c(csrc, out, "native", threaded=True)
        os.chmod(out, 0o755)
        return out

    @unittest.skipUnless(HAS_GCC, "gcc required")
    def test_threaded_relock_same_thread_traps_e166_not_hangs(self):
        # Tier-0 E150 catches straight-line double locks; through a
        # helper the lock is dynamic. The threaded runtime's
        # per-thread held stack must trap E166 immediately instead
        # of deadlocking on pthread_mutex_lock.
        src = ("fn grab(m: Mutex[u64, @lvl(1)]) -> u64:\n"
               "  m.lock()\n  let v = m.get()\n  m.unlock()\n  ret v\n\n"
               "fn main() !IO:\n"
               "  mut m: Mutex[u64, @lvl(1)] = Mutex(7)\n"
               "  m.lock()\n  print(grab(m))\n  m.unlock()\n")
        path = self._build_threaded(src)
        try:
            lines, err, rc = run_native(path)
        finally:
            shutil.rmtree(os.path.dirname(path), ignore_errors=True)
        self.assertEqual(lines, [])
        self.assertEqual(rc, 1)
        self.assertIn("ERROR E166 mutex already locked (deadlock)", err)

    @unittest.skipUnless(HAS_GCC, "gcc required")
    def test_divzero_in_worker_propagates(self):
        src = ("fn boom() -> i64:\n"
               "  mut z: i64 = 0\n"
               "  ret 10 / z\n\n"
               "fn ok() -> i64:\n"
               "  ret 7\n\n"
               "fn main() !IO:\n"
               '  print("before")\n'
               "  let rs = par [ok(), boom()]\n"
               "  print(rs)\n"
               '  print("after")\n')
        path = self._build_threaded(src)
        try:
            lines, err, rc = run_native(path)
        finally:
            shutil.rmtree(os.path.dirname(path), ignore_errors=True)
        self.assertEqual(lines, ["before"])
        self.assertEqual(rc, 1)
        self.assertIn("ERROR E152 division by zero (at prog::boom)", err)

    @unittest.skipUnless(HAS_GCC, "gcc required")
    def test_fuel_exhaustion_in_worker_propagates(self):
        src = ("fn spin() -> i64:\n"
               "  mut i: i64 = 0\n"
               "  while i >= 0:\n"
               "    i = i + 1\n"
               "  ret i\n\n"
               "fn main() !IO:\n"
               '  print("start")\n'
               "  let rs = par [spin()]\n"
               "  print(rs)\n")
        path = self._build_threaded(src)
        try:
            lines, err, rc = run_native(path, env={"RIFT_FUEL": "2000"})
        finally:
            shutil.rmtree(os.path.dirname(path), ignore_errors=True)
        self.assertEqual(lines, ["start"])
        self.assertEqual(rc, 1)
        self.assertIn("ERROR E901 fuel exhausted (at prog::spin)", err)

    @unittest.skipUnless(HAS_GCC, "gcc required")
    def test_mem_limit_in_worker_propagates(self):
        src = ("type Item:\n"
               "  a: i64\n"
               "  b: i64\n\n"
               "fn grow() -> i64:\n"
               "  mut s: i64 = 0\n"
               "  mut i: i64 = 0\n"
               "  while i < 10000000:\n"
               "    let it = Item(i, i + 1)\n"
               "    s = s + it.a\n"
               "    i = i + 1\n"
               "  ret s\n\n"
               "fn main() !IO:\n"
               '  print("start")\n'
               "  let rs = par [grow()]\n"
               "  print(rs)\n")
        path = self._build_threaded(src)
        try:
            lines, err, rc = run_native(path, env={"RIFT_MEM": "100000"})
        finally:
            shutil.rmtree(os.path.dirname(path), ignore_errors=True)
        self.assertEqual(lines, ["start"])
        self.assertEqual(rc, 1)
        self.assertIn("ERROR E902 memory limit exceeded (at prog::grow)", err)


class TestBindgenSqlite(unittest.TestCase):
    """Live end-to-end: bindgen-generated bindings over a C shim
    wrapping the real libsqlite3 (handle-returning API, since FFI v1
    has no out-params)."""

    SHIM_H = """
void *sq_open_memory(void);
int sq_exec(void *db, const char *sql);
long long sq_query_count(void *db, const char *sql);
void sq_close(void *db);
"""

    SHIM_C = r"""
typedef struct sqlite3 sqlite3;
typedef struct sqlite3_stmt sqlite3_stmt;
int sqlite3_open(const char *filename, sqlite3 **ppDb);
int sqlite3_exec(sqlite3 *db, const char *sql, int (*cb)(void*,int,char**,char**), void *arg, char **errmsg);
int sqlite3_prepare_v2(sqlite3 *db, const char *zSql, int nByte, sqlite3_stmt **ppStmt, const char **pzTail);
int sqlite3_step(sqlite3_stmt *stmt);
long long sqlite3_column_int64(sqlite3_stmt *stmt, int iCol);
int sqlite3_finalize(sqlite3_stmt *stmt);
int sqlite3_close(sqlite3 *db);
void *sq_open_memory(void) { sqlite3 *db = 0; sqlite3_open(":memory:", &db); return db; }
int sq_exec(void *db, const char *sql) { return sqlite3_exec((sqlite3*)db, sql, 0, 0, 0); }
long long sq_query_count(void *db, const char *sql) {
    sqlite3_stmt *st = 0;
    if (sqlite3_prepare_v2((sqlite3*)db, sql, -1, &st, 0) != 0) return -1;
    long long v = -1;
    if (sqlite3_step(st) == 100) v = sqlite3_column_int64(st, 0);
    sqlite3_finalize(st);
    return v;
}
void sq_close(void *db) { sqlite3_close((sqlite3*)db); }
"""

    def _find_sqlite(self):
        import glob as _g
        for pat in ("/usr/lib/*/libsqlite3.so.0", "/lib/*/libsqlite3.so.0",
                    "/usr/lib/libsqlite3.so.0", "/lib/libsqlite3.so.0"):
            hits = _g.glob(pat)
            if hits:
                return hits[0]
        return None

    @unittest.skipUnless(HAS_GCC, "gcc required")
    def test_bindgen_sqlite_live(self):
        lib = self._find_sqlite()
        if not lib:
            self.skipTest("libsqlite3.so.0 not found")
        from rift.bindgen import bindgen_header
        from rift.cgen import compile_c, generate_c
        with tempfile.TemporaryDirectory() as td:
            cpath = os.path.join(td, "shim.c")
            opath = os.path.join(td, "shim.o")
            with open(cpath, "w") as fh:
                fh.write(self.SHIM_C)
            p = subprocess.run(["gcc", "-c", "-O2", cpath, "-o", opath],
                               capture_output=True, text=True, timeout=60)
            self.assertEqual(p.returncode, 0, p.stderr)
            src = bindgen_header(self.SHIM_H, "shim.h") + (
                "\nfn main() !IO,Unsafe:\n"
                "  let db = sq_open_memory()\n"
                '  print(sq_exec(db, "CREATE TABLE t (id INTEGER)"))\n'
                '  print(sq_exec(db, "INSERT INTO t VALUES (10), (20), (30)"))\n'
                '  print(sq_query_count(db, "SELECT COUNT(*) FROM t"))\n'
                '  print(sq_query_count(db, "SELECT SUM(id) FROM t"))\n'
                "  sq_close(db)\n")
            f = parse_source(src, "prog", "prog.rf")
            prog, chk = prepare_program({"prog": f})
            diags = chk.check_program()
            self.assertEqual([d.id for d in diags], [])
            fns = lower_program(prog, chk)
            csrc = generate_c(prog, fns, "prog::main")
            out = os.path.join(td, "prog")
            compile_c(csrc, out, "native", link_args=(opath, lib))
            os.chmod(out, 0o755)
            lines, err, rc = run_native(out)
        self.assertEqual(rc, 0, err)
        self.assertEqual(lines, ["0", "0", "3", "60"])


class TestScalarFastPath(unittest.TestCase):
    """Scalar-signature specialization: eligible fns get unboxed
    helpers; traps must remain bit-identical across backends."""

    def assert_all_agree(self, src, expected_lines=None):
        results = {}
        for name, lines, stderr, rc in all_backends(src):
            results[name] = (lines, norm_err(stderr, rc), rc)
        base = results["interp"]
        for name, (lines, err, rc) in results.items():
            self.assertEqual(lines, base[0], f"{name} stdout differs")
            self.assertEqual(err, base[1], f"{name} error differs")
            if expected_lines is not None:
                self.assertEqual(lines, expected_lines, f"{name} output")
        return results

    def test_scalar_recursion_u64(self):
        src = ("fn count(n: u64) -> u64:\n"
               "  if n == 0:\n"
               "    ret 0\n"
               "  ret count(n - 1) + 1\n\n"
               "fn main() !IO:\n"
               "  print(count(100))\n")
        self.assert_all_agree(src, ["100"])

    def test_scalar_overflow_traps_identically(self):
        src = ("fn boom(x: i64) -> i64:\n"
               "  ret x + 1\n\n"
               "fn main() !IO:\n"
               "  print(boom(9223372036854775807))\n")
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err and err.startswith("ERROR E152 integer overflow"),
                            f"{name}: {err}")

    def test_scalar_divzero_traps_identically(self):
        src = ("fn dv(x: i64) -> i64:\n"
               "  ret 10 / x\n\n"
               "fn main() !IO:\n"
               "  print(dv(0))\n")
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err and err.startswith("ERROR E152 division by zero"),
                            f"{name}: {err}")

    def test_scalar_float_and_bool(self):
        src = ("fn poly(x: f64) -> f64:\n"
               "  ret x * x + 1.5\n\n"
               "fn both(a: bool, b: bool) -> bool:\n"
               "  ret a and b\n\n"
               "fn main() !IO:\n"
               "  print(poly(2.0))\n"
               "  print(both(true, false))\n")
        self.assert_all_agree(src, ["5.5", "false"])

    def test_scalar_depth_trap(self):
        src = ("fn down(n: i64) -> i64:\n"
               "  if n <= 0:\n"
               "    ret 0\n"
               "  ret down(n - 1)\n\n"
               "fn main() !IO:\n"
               "  print(down(100000))\n")
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err and err.startswith("ERROR E163"),
                            f"{name}: {err}")


RUST_BIN = os.path.join(ROOT, "target", "release", "rift")


@unittest.skipUnless(os.path.exists(RUST_BIN), "Rust binary required")
class TestUnboxedLists(unittest.TestCase):
    """Rust-only unboxed ~[T] cgen (docs/spec.md sec.11 divergence):
    scalar-path fns over ~[i64] params/locals emit flat UL_*
    storage instead of boxed Val lists. Behavior must match the
    interpreter exactly, including mutation visibility through
    the Val* adapter copy-back."""

    def _rust_run(self, src):
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "app.rf")
            with open(target, "w") as fh:
                fh.write(src)
            env = dict(os.environ)
            env["RIFT_NO_DAEMON"] = "1"
            a = subprocess.run([RUST_BIN, "run", target], cwd=td,
                               capture_output=True, text=True, timeout=300, env=env)
            self.assertEqual(a.returncode, 0, a.stderr)
            bpath = os.path.join(td, "app")
            b = subprocess.run([RUST_BIN, "build", target, "-o", bpath], cwd=td,
                               capture_output=True, text=True, timeout=300, env=env)
            self.assertEqual(b.returncode, 0, b.stderr)
            c = subprocess.run([bpath], cwd=td, capture_output=True, text=True, timeout=60)
            self.assertEqual(c.returncode, 0, c.stderr)
            self.assertEqual(c.stdout, a.stdout)
            return a.stdout

    def _check(self, src, expected):
        out = self._rust_run(src)
        self.assertEqual(out.splitlines(), expected)
        lines, err = run_interpreted(src)
        self.assertIsNone(err)
        self.assertEqual(lines, expected)

    def test_ul_param_sum(self):
        self._check("""fn sum(xs: ~[i64]) -> i64:
  mut s: i64 = 0
  for x in xs:
    s = s + x
  ret s

fn main() !IO:
  mut xs: ~[i64] = [1, 2, 3, 4]
  print(str(sum(xs)))
""", ["10"])

    def test_ul_mutation_visible_to_caller(self):
        self._check("""fn add1(xs: ~[i64]) -> i64:
  xs.push(9)
  mut t: i64 = 0
  for x in xs:
    t = t + x
  ret t

fn main() !IO:
  mut xs: ~[i64] = [1, 2]
  let s = add1(xs)
  print(str(s))
  print(str(xs.len()))
""", ["12", "3"])

    def test_ul_local_build_slice_indexset(self):
        self._check("""fn f(n: i64) -> i64:
  mut ys: ~[i64] = [10, 20, 30, 40]
  ys[1] = 99
  ys.push(50)
  let w = ys.slice(1, 4)
  mut t: i64 = 0
  for x in w:
    t = t + x
  mut u: i64 = 0
  for x in ys:
    u = u + x
  ret t + u

fn main() !IO:
  print(str(f(3)))
""", ["398"])

    def _emit_c(self, src):
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "app.rf")
            with open(target, "w") as fh:
                fh.write(src)
            cpath = os.path.join(td, "app.c")
            env = dict(os.environ)
            env["RIFT_NO_DAEMON"] = "1"
            r = subprocess.run([RUST_BIN, "build", target, "--emit-c", "-o", cpath],
                               cwd=td, capture_output=True, text=True,
                               timeout=300, env=env)
            self.assertEqual(r.returncode, 0, r.stderr)
            with open(cpath) as fh:
                return fh.read()

    def test_ul_emission_engages(self):
        c = self._emit_c("""fn sum(xs: ~[i64]) -> i64:
  mut s: i64 = 0
  for x in xs:
    s = s + x
  ret s

fn main() !IO:
  mut xs: ~[i64] = [1, 2, 3]
  print(str(sum(xs)))
""")
        self.assertIn("UL_i64", c)
        self.assertIn("ul_from_val_i64", c)

    def test_boxed_param_stays_boxed(self):
        # Heap [i64] params keep the boxed ABI (mutations stay
        # visible through the shared Val list): no UL section.
        c = self._emit_c("""fn sum(xs: [i64]) -> i64:
  mut s: i64 = 0
  for x in xs:
    s = s + x
  ret s

fn main() !IO:
  mut xs: [i64] = [1, 2, 3]
  print(str(sum(xs)))
""")
        self.assertNotIn("UL_i64", c)

    _AUTO_UNBOX_SRC = """fn main() !IO:
  mut xs: [i64] = []
  for i in 0..1000:
    xs.push(i % 1000)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
"""

    def test_auto_unbox_engages_for_plain_list_local(self):
        # A plain [i64] local in a void main (no ~ annotation, no
        # helper) engages the unboxed-list scalar path automatically.
        c = self._emit_c(self._AUTO_UNBOX_SRC)
        self.assertIn("UL_i64", c)
        self.assertIn("ul_from_val_i64", c)
        self.assertIn("main_s", c)

    def test_auto_unbox_parity(self):
        self._check(self._AUTO_UNBOX_SRC, ["499500"])

    def test_plain_void_helper_stays_boxed(self):
        # Void scalar helpers that never touch a list keep the boxed
        # ABI (emit-C parity with the Python emitter preserved).
        c = self._emit_c("""fn shout(n: i64) !IO:
  print(n)

fn main() !IO:
  shout(7)
""")
        self.assertNotIn("shout_s", c)

    def test_auto_unbox_overflow_trap_preserved(self):
        src = """fn main() !IO:
  mut xs: [i64] = [9223372036854775807, 1]
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
"""
        _lines, err = run_interpreted(src)
        self.assertTrue(err is not None and err.code == "E152"
                        and "overflow" in err.msg, f"interp: {err}")
        path = _build(src, "native")
        _l2, err2, rc = run_native(path)
        self.assertEqual(rc, 1)
        self.assertTrue(err2 and err2.startswith("ERROR E152 integer overflow"),
                        f"native: {err2}")

    def test_auto_unbox_index_trap_preserved(self):
        # Tier-0 proves `i < xs.len()` at the `if`, then the slice
        # invalidates the proof: runtime E150 on every backend,
        # including the Rust scalar (unboxed) emitter.
        src = """fn main() !IO:
  mut xs: [i64] = [10, 20, 30]
  mut i: i64 = 2
  if i < xs.len():
    xs = xs.slice(0, 2)
    print(xs[i])
"""
        _lines, err = run_interpreted(src)
        self.assertTrue(err is not None and err.code == "E150", f"interp: {err}")
        path = _build(src, "native")
        _l2, err2, rc = run_native(path)
        self.assertEqual(rc, 1)
        self.assertTrue(err2 and err2.startswith("ERROR E150"), f"native: {err2}")
        # Rust-native leg (scalar emitter): build errors must surface.
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "app.rf")
            with open(target, "w") as fh:
                fh.write(src)
            env = dict(os.environ)
            env["RIFT_NO_DAEMON"] = "1"
            bpath = os.path.join(td, "app")
            b = subprocess.run([RUST_BIN, "build", target, "-o", bpath], cwd=td,
                               capture_output=True, text=True, timeout=300, env=env)
            self.assertEqual(b.returncode, 0, b.stderr)
            c = subprocess.run([bpath], cwd=td, capture_output=True, text=True, timeout=60)
            self.assertNotEqual(c.returncode, 0)
            self.assertTrue(c.stderr.startswith("ERROR E150"),
                            f"rust-native: {c.stderr}")

    def _rust_build_run(self, src, td):
        target = os.path.join(td, "app.rf")
        with open(target, "w") as fh:
            fh.write(src)
        env = dict(os.environ)
        env["RIFT_NO_DAEMON"] = "1"
        bpath = os.path.join(td, "app")
        b = subprocess.run([RUST_BIN, "build", target, "-o", bpath], cwd=td,
                           capture_output=True, text=True, timeout=300, env=env)
        self.assertEqual(b.returncode, 0, b.stderr)
        return subprocess.run([bpath], cwd=td, capture_output=True,
                              text=True, timeout=60)

    def test_negative_guarded_index_traps(self):
        # `i < xs.len()` proves no lower bound: a negative guarded
        # index must trap E150 on every backend. The checker marks
        # it elided (lt_len_of); the interp must not wrap
        # Python-style, and the scalar emitter's sound elision
        # additionally requires a nonneg proof for the idx slot.
        src = """fn main() !IO:
  mut xs: [i64] = [10, 20, 30]
  mut i: i64 = 0 - 1
  if i < xs.len():
    print(xs[i])
"""
        _lines, err = run_interpreted(src)
        self.assertTrue(err is not None and err.code == "E150", f"interp: {err}")
        path = _build(src, "native")
        _l2, err2, rc = run_native(path)
        self.assertEqual(rc, 1)
        self.assertTrue(err2 and err2.startswith("ERROR E150"), f"native: {err2}")
        with tempfile.TemporaryDirectory() as td:
            c = self._rust_build_run(src, td)
            self.assertNotEqual(c.returncode, 0)
            self.assertTrue(c.stderr.startswith("ERROR E150"),
                            f"rust-native: {c.stderr}")

    def test_negative_guarded_indexset_traps(self):
        # Same negative-index trap for indexset (interp must not
        # wrap-assign Python-style).
        src = """fn main() !IO:
  mut xs: [i64] = [10, 20, 30]
  mut i: i64 = 0 - 1
  if i < xs.len():
    xs[i] = 99
  print(xs[0])
"""
        _lines, err = run_interpreted(src)
        self.assertTrue(err is not None and err.code == "E150", f"interp: {err}")
        path = _build(src, "native")
        _l2, err2, rc = run_native(path)
        self.assertEqual(rc, 1)
        self.assertTrue(err2 and err2.startswith("ERROR E150"), f"native: {err2}")
        with tempfile.TemporaryDirectory() as td:
            c = self._rust_build_run(src, td)
            self.assertNotEqual(c.returncode, 0)
            self.assertTrue(c.stderr.startswith("ERROR E150"),
                            f"rust-native: {c.stderr}")

    def test_while_guarded_index_sum(self):
        # Positive control for scalar bounds-check elision: a
        # while-loop guard plus a nonneg induction variable makes
        # the check redundant; semantics must match interpreted.
        src = """fn main() !IO:
  mut xs: [i64] = [10, 20, 30, 40]
  mut s: i64 = 0
  mut i: i64 = 0
  while i < xs.len():
    s = s + xs[i]
    i = i + 1
  print(s)
"""
        lines, err = run_interpreted(src)
        self.assertTrue(err is None, f"interp: {err}")
        self.assertEqual(lines, ["100"])
        path = _build(src, "native")
        lines2, err2, rc2 = run_native(path)
        self.assertEqual(rc2, 0, f"native: {err2}")
        self.assertEqual(lines2, ["100"])
        with tempfile.TemporaryDirectory() as td:
            c = self._rust_build_run(src, td)
            self.assertEqual(c.returncode, 0, c.stderr)
            self.assertEqual(c.stdout, "100\n")

    def test_range_loop_fusion_matches_interp(self):
        # Range-loop fusion: the scalar emitter iterates lo+idx
        # without materializing the range list. Results must match
        # the interpreter for inclusive/negative/empty/variable
        # bounds, nesting, and pushes into narrow lists.
        cases = [
            ("incl", """fn main() !IO:
  mut s: i64 = 0
  for i in 2..=5:
    s = s + i
  print(s)
"""),
            ("neg_lo", """fn main() !IO:
  mut s: i64 = 0
  for i in -2..3:
    s = s + i
  print(s)
"""),
            ("empty", """fn main() !IO:
  mut s: i64 = 0
  for i in 5..2:
    s = s + i
  print(s)
"""),
            ("var_bounds", """fn main() !IO:
  mut lo: i64 = 3
  mut hi: i64 = 7
  mut s: i64 = 0
  for i in lo..hi:
    s = s + i
  print(s)
"""),
            ("nested", """fn main() !IO:
  mut s: i64 = 0
  for i in 1..4:
    for j in 1..4:
      s = s + i * j
  print(s)
"""),
            ("push_u8", """fn main() !IO:
  mut xs: [u8] = []
  for i in 0..10:
    xs.push(i % 256)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
"""),
            ("reversed_accum", """fn main() !IO:
  mut s: i64 = 100
  for i in 0..5:
    s = s - i
  print(s)
"""),
        ]
        for label, src in cases:
            with self.subTest(label=label):
                lines, err = run_interpreted(src)
                self.assertTrue(err is None, f"interp: {err}")
                with tempfile.TemporaryDirectory() as td:
                    c = self._rust_build_run(src, td)
                    self.assertEqual(c.returncode, 0, c.stderr)
                    self.assertEqual(c.stdout.splitlines(), lines)

    def test_narrow_u8_proven_stays_narrow(self):
        # Bet 2 (types choose layout): the loop-carried proof
        # (range -> indexget -> slot load -> % 256) is in u8 range,
        # so the local keeps narrow UL_u8 storage.
        c = self._emit_c("""fn main() !IO:
  mut xs: [u8] = []
  for i in 0..10:
    xs.push(i % 256)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
""")
        # (the range-temp __arr slot is legitimately UL_i64)
        xs_decls = [ln.strip() for ln in c.splitlines()
                    if "slot_xs" in ln and " = " in ln]
        self.assertTrue(
            any(ln.startswith("UL_u8 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))
        self.assertTrue(
            not any(ln.startswith("UL_i64 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))

    def test_narrow_u8_const_mod_proven(self):
        # Isolation probe: % range propagation without slot loads.
        c = self._emit_c("""fn main() !IO:
  mut xs: [u8] = []
  xs.push(200 % 256)
  xs.push(3)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
""")
        xs_decls = [ln.strip() for ln in c.splitlines()
                    if "slot_xs" in ln and " = " in ln]
        self.assertTrue(
            any(ln.startswith("UL_u8 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))
        self.assertTrue(
            not any(ln.startswith("UL_i64 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))

    def test_narrow_u8_proven_parity(self):
        self._check("""fn main() !IO:
  mut xs: [u8] = []
  for i in 0..10:
    xs.push(i % 256)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
""", ["45"])

    def test_narrow_u8_unproven_widens(self):
        # 300 is not provably in u8 range: the slot widens to
        # UL_i64 storage (still unboxed) instead of truncating,
        # matching the interpreter's 300 exactly.
        src = """fn main() !IO:
  mut xs: [u8] = [1]
  xs.push(300)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
"""
        c = self._emit_c(src)
        xs_decls = [ln.strip() for ln in c.splitlines()
                    if "slot_xs" in ln and " = " in ln]
        self.assertTrue(
            any(ln.startswith("UL_i64 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))
        self.assertTrue(
            not any(ln.startswith("UL_u8 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))
        self._check(src, ["301"])

    def test_narrow_i32_proven_stays_narrow(self):
        c = self._emit_c("""fn main() !IO:
  mut xs: [i32] = []
  for i in 0..10:
    xs.push(i)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
""")
        self.assertIn("UL_i32 * slot_xs", c)
        self.assertNotIn("UL_i64 * slot_xs", c)

    def test_narrow_i32_parity_and_wide_value(self):
        self._check("""fn main() !IO:
  mut xs: [i32] = []
  for i in 0..10:
    xs.push(i)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
""", ["45"])
        # Out-of-i32-range value: widened slot, interpreter-exact.
        self._check("""fn main() !IO:
  mut xs: [i32] = []
  xs.push(3000000000)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
""", ["3000000000"])

    def test_narrow_u32_parity(self):
        self._check("""fn main() !IO:
  mut xs: [u32] = []
  for i in 0..10:
    xs.push(i % 100000)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
""", ["45"])

    def test_narrow_param_boundary_parity(self):
        # Parity: a boxed list holding an out-of-range element
        # (300 in ~[u8]) must neither trap nor truncate natively —
        # narrow params ride wide UL_i64 storage, exactly matching
        # the interpreter.
        self._check("""fn total(xs: ~[u8]) -> i64:
  mut s: i64 = 0
  for x in xs:
    s = s + x
  ret s

fn build() -> [u8]:
  mut ys: [u8] = [1]
  ys.push(300)
  ret ys

fn main() !IO:
  print(total(build()))
""", ["301"])

    def test_narrow_callee_mutation_parity(self):
        # Callee pushes out-of-range into a ~[u8] param; the scalar
        # caller must observe 300 (its narrow local cannot hold it:
        # the caller bails to the boxed path — parity over speed).
        self._check("""fn fill(xs: ~[u8]) !IO:
  xs.push(300)

fn main() !IO:
  mut xs: [u8] = [1]
  fill(xs)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
""", ["301"])

    def test_narrow_readonly_call_stays_scalar(self):
        # Read-only ~[u8] callee: scalar caller passes its narrow
        # local via a widening copy and stays on the scalar path.
        src = """fn sum(xs: ~[u8]) -> i64:
  mut s: i64 = 0
  for x in xs:
    s = s + x
  ret s

fn main() !IO:
  mut xs: [u8] = []
  for i in 0..10:
    xs.push(i % 256)
  print(sum(xs))
"""
        c = self._emit_c(src)
        xs_decls = [ln.strip() for ln in c.splitlines()
                    if "slot_xs" in ln and " = " in ln]
        self.assertTrue(
            any(ln.startswith("UL_u8 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))
        self.assertIn("ul_widen_u8", c)
        self._check(src, ["45"])

    def test_narrow_aliasing_parity(self):
        # Two locals alias one list: push through ys is visible in xs.
        self._check("""fn main() !IO:
  mut xs: [u8] = [1, 2]
  mut ys: [u8] = xs
  ys.push(3)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
  print(ys.len())
""", ["6", "3"])

    def test_narrow_negative_mod_widens_parity(self):
        # Truncating %: (0-5) % 256 == -5, not provably in u8 range,
        # so the slot widens; the value is preserved exactly.
        src = """fn main() !IO:
  mut xs: [u8] = []
  xs.push((0 - 5) % 256)
  xs.push(7 % 256)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
"""
        c = self._emit_c(src)
        xs_decls = [ln.strip() for ln in c.splitlines()
                    if "slot_xs" in ln and " = " in ln]
        self.assertTrue(
            any(ln.startswith("UL_i64 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))
        self.assertTrue(
            not any(ln.startswith("UL_u8 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))
        self._check(src, ["2"])

    def test_narrow_i32_negative_stays_narrow(self):
        src = """fn main() !IO:
  mut xs: [i32] = []
  xs.push(0 - 5)
  mut s: i64 = 0
  for x in xs:
    s = s + x
  print(s)
"""
        c = self._emit_c(src)
        xs_decls = [ln.strip() for ln in c.splitlines()
                    if "slot_xs" in ln and " = " in ln]
        self.assertTrue(
            any(ln.startswith("UL_i32 * slot_xs") for ln in xs_decls),
            "; ".join(xs_decls))
        self._check(src, ["-5"])


class TestContractParity(unittest.TestCase):
    """req/ens/old() lowered to native guards: identical traps and
    snapshot semantics on interp, native, native-threaded, WASI."""

    def assert_all_agree(self, src, expected_lines=None):
        results = {}
        for name, lines, stderr, rc in all_backends(src):
            results[name] = (lines, norm_err(stderr, rc), rc)
        base = results["interp"]
        for name, (lines, err, rc) in results.items():
            self.assertEqual(lines, base[0], f"{name} stdout differs")
            self.assertEqual(err, base[1], f"{name} error differs")
            if expected_lines is not None:
                self.assertEqual(lines, expected_lines, f"{name} output")
        return results

    def test_req_violation_e171_everywhere(self):
        src = ("fn half(x: i64) -> i64:\n"
               "  req x > 0\n"
               "  ens res * 2 == x\n"
               "  ret x / 2\n\n"
               "fn main() !IO:\n"
               "  print(half(0 - 3))\n")
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err and err.startswith("ERROR E171 req violated"),
                            f"{name}: {err}")

    def test_ens_violation_e172_everywhere(self):
        src = ("fn bad(x: i64) -> i64:\n"
               "  ens res > x\n"
               "  ret x\n\n"
               "fn main() !IO:\n"
               "  print(bad(5))\n")
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err and err.startswith("ERROR E172 ens violated"),
                            f"{name}: {err}")

    def test_req_and_guard_short_circuit(self):
        # `and` in req short-circuits like the interpreter evaluator:
        # the guarded division must not trap on the failing path.
        src = ("fn f(x: i64) -> i64:\n"
               "  req x != 0 and 10 / x > 1\n"
               "  ret x\n\n"
               "fn main() !IO:\n"
               "  print(f(5))\n"
               "  print(f(0))\n")
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err and err.startswith("ERROR E171 req violated"),
                            f"{name}: {err}")

    def test_req_or_guard_short_circuit(self):
        src = ("fn f(x: i64) -> i64:\n"
               "  req x == 0 or 10 / x > 1\n"
               "  ret x\n\n"
               "fn main() !IO:\n"
               "  print(f(0))\n"
               "  print(f(2))\n")
        self.assert_all_agree(src, ["0", "2"])

    def test_ens_and_or_guards(self):
        src = ("fn g(x: i64) -> i64:\n"
               "  ens res > 0 and (res == x + 1 or res == 0 - x)\n"
               "  ret x + 1\n\n"
               "fn main() !IO:\n"
               "  print(g(4))\n"
               "  print(g(0 - 5))\n")
        res = self.assert_all_agree(src)
        for name, (_l, err, _rc) in res.items():
            self.assertTrue(err and err.startswith("ERROR E172 ens violated"),
                            f"{name}: {err}")

    def test_old_snapshot_mutation(self):
        src = ("fn push1(xs: [i64]) -> [i64]:\n"
               "  ens xs.len() == old(xs).len() + 1\n"
               "  mut ys = xs\n"
               "  ys.append(9)\n"
               "  ret ys\n\n"
               "fn main() !IO:\n"
               "  let a = [1, 2]\n"
               "  print(push1(a).len())\n"
               "  print(a.len())\n")
        self.assert_all_agree(src, ["3", "3"])

    @unittest.skipUnless(HAS_GCC, "gcc required")
    def test_threaded_worker_contract_trap(self):
        src = ("fn w(x: i64) -> i64:\n"
               "  req x > 10\n"
               "  ret x\n\n"
               "fn main() !IO:\n"
               '  print("go")\n'
               "  let rs = par [w(3)]\n"
               "  print(rs)\n")
        from rift.cgen import compile_c, generate_c
        f = parse_source(src, "prog", "prog.rf")
        prog, chk = prepare_program({"prog": f})
        self.assertEqual([d.id for d in chk.check_program()], [])
        fns = lower_program(prog, chk)
        csrc = generate_c(prog, fns, "prog::main", threaded=True)
        with tempfile.TemporaryDirectory() as td:
            out = os.path.join(td, "prog")
            compile_c(csrc, out, "native", threaded=True)
            os.chmod(out, 0o755)
            lines, err, rc = run_native(out)
        self.assertEqual(lines, ["go"])
        self.assertEqual(rc, 1)
        self.assertIn("ERROR E171 req violated (at prog::w)", err)


def _build_release(src, proven=None, total_fns=None):
    """Compile src with the release profile; return (path, csrc)."""
    from rift.cgen import compile_c, generate_c
    f = parse_source(src, "prog", "prog.rf")
    prog, chk = prepare_program({"prog": f})
    diags = chk.check_program()
    if diags:
        raise AssertionError(f"check errors: {[d.id for d in diags]}")
    fns = lower_program(prog, chk)
    csrc = generate_c(prog, fns, "prog::main", release=True,
                      proven=proven, total_fns=total_fns)
    td = tempfile.mkdtemp(prefix="rift-rel-")
    out = os.path.join(td, "prog")
    compile_c(csrc, out, "native", release=True)
    os.chmod(out, 0o755)
    return out, csrc


@unittest.skipUnless(HAS_GCC, "gcc required for native builds")
class TestReleaseProfile(unittest.TestCase):
    """--release: -O3, no fuel/depth metering, TCO for tail calls.
    Overflow/div checks stay unless Tier-2 proved the fn."""

    def test_release_tco_deep_tail_recursion_loops(self):
        src = ("fn countdown(n: i64) -> i64:\n"
               "  if n <= 0:\n"
               "    ret 0\n"
               "  ret countdown(n - 1)\n\n"
               "fn main() !IO:\n"
               "  print(countdown(200000))\n")
        path, _csrc = _build_release(src)
        lines, err, rc = run_native(path)
        self.assertEqual((lines, rc), (["0"], 0), err)
        # debug build keeps the E163 depth trap at the same depth
        dbg = _build(src, "native")
        _lines, err, rc = run_native(dbg)
        self.assertEqual(rc, 1)
        self.assertIn("ERROR E163", err)

    def test_release_keeps_overflow_trap_without_proof(self):
        src = ("fn boom(x: i64) -> i64:\n"
               "  ret x + 1\n\n"
               "fn main() !IO:\n"
               "  print(boom(9223372036854775807))\n")
        path, _csrc = _build_release(src)
        _lines, err, rc = run_native(path)
        self.assertEqual(rc, 1)
        self.assertIn("ERROR E152 integer overflow", err)

    def test_release_elides_metering_calls(self):
        src = ("fn fib(n: u64) -> u64:\n"
               "  if n < 2:\n"
               "    ret n\n"
               "  ret fib(n - 1) + fib(n - 2)\n\n"
               "fn main() !IO:\n"
               "  print(fib(10))\n")
        _path, csrc = _build_release(src)
        # only the charge_fuel definition remains, no call sites
        self.assertEqual(csrc.count("charge_fuel("), 1)
        self.assertNotIn("++call_depth", csrc)

    def test_proof_elision_val_path(self):
        from rift.prove import prove_program, solver_available
        if not solver_available():
            self.skipTest("no SMT solver available")
        src = ("@verify\n"
               "fn inc(x: i64) -> i64:\n"
               "  req x >= 0\n"
               "  req x < 1000000\n"
               "  ret x + 1\n\n"
               "fn main() !IO:\n"
               "  print(inc(41))\n")
        f = parse_source(src, "prog", "prog.rf")
        prog, chk = prepare_program({"prog": f})
        self.assertEqual([d.id for d in chk.check_program()], [])
        proven = {r["symbol"] for r in prove_program(prog, only_marked=True)
                  if r["status"] == "proved"}
        self.assertIn("prog::inc", proven)
        path, csrc = _build_release(src, proven=proven)
        self.assertIn("mk_int(__a->i + __b->i)", csrc)
        lines, _err, rc = run_native(path)
        self.assertEqual((lines, rc), (["42"], 0))


if __name__ == "__main__":
    unittest.main()
