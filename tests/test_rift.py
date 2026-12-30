"""RIFT v0.1 test suite: lexer -> parser -> Tier-0 checker -> RIR ->
interpreter -> CLI, plus agent surfaces (map/slice/patch/fmt/mcp)."""
import json
import os
import subprocess
import sys
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "src"))

from rift.fmt import format_source
from rift.interp import Machine
from rift.lexer import LexError, lex
from rift.parser import parse_source
from rift.rir import lower_program, run_fuel_pass, run_perceus_pass
from rift.runtime import Ctx, RiftTrap
from rift.types import prepare_program

LAUNCHER = os.path.join(ROOT, "rift")
RIFTD_BIN = os.path.join(ROOT, "target", "release", "riftd")
RIFT_BIN = os.path.join(ROOT, "target", "release", "rift")


def compile_src(src, module="main"):
    f = parse_source(src, module, f"{module}.rf")
    prog, chk = prepare_program({module: f})
    diags = chk.check_program()
    return prog, chk, diags


def machine_for(src, ctx=None, module="main"):
    prog, chk, diags = compile_src(src, module)
    assert not diags, [d.to_agent("x.rf") for d in diags]
    fns = lower_program(prog, chk)
    return Machine(prog, fns, ctx or Ctx(fuel=10_000_000), enforce_contracts=True), prog, fns


def cli(args, cwd, stdin=None):
    return subprocess.run([sys.executable, LAUNCHER] + args, cwd=cwd,
                          input=stdin, capture_output=True, text=True, timeout=60)


class TestLexer(unittest.TestCase):
    def test_indent_dedent(self):
        toks = lex("fn f():\n  ret 1\n")
        kinds = [t.kind for t in toks]
        self.assertIn("Indent", kinds)
        self.assertIn("Dedent", kinds)

    def test_tab_rejected_e002(self):
        with self.assertRaises(LexError) as cm:
            lex("fn f():\n\tret 1\n")
        self.assertEqual(cm.exception.code, "E002")

    def test_odd_indent_e003(self):
        with self.assertRaises(LexError) as cm:
            lex("fn f():\n   ret 1\n")
        self.assertEqual(cm.exception.code, "E003")


class TestChecker(unittest.TestCase):
    def codes(self, src):
        _p, _c, diags = compile_src(src)
        return [d.id for d in diags], diags

    def test_clean_program(self):
        codes, _ = self.codes('''
fn add(a: u64, b: u64) -> u64:
  ens res == a + b
  ret a + b
''')
        self.assertEqual(codes, [])

    def test_bounds_unproven_e112_and_req_proves(self):
        codes, _ = self.codes('''
fn bad(xs: [u64], i: u64) -> u64:
  ret xs[i]
''')
        self.assertIn("E112", codes)
        codes, _ = self.codes('''
fn ok(xs: [u64], i: u64) -> u64:
  req i < xs.len()
  ret xs[i]
''')
        self.assertNotIn("E112", codes)

    def test_missing_effect_e201_with_fix(self):
        _codes, diags = self.codes('''
fn eff() -> str:
  ret fs.read("/x")
''')
        d = [x for x in diags if x.id == "E201"][0]
        self.assertEqual(d.need, "!FS")
        self.assertEqual(d.fix_ins, " !FS")
        nd = json.loads(d.to_agent("main.rf"))
        self.assertEqual(nd["fix"]["ins"], " !FS")
        self.assertIn("offset", nd["fix"])

    def test_secret_leak_e210_and_redact_ok(self):
        codes, _ = self.codes('''
fn leak(@secret pw: str) -> void !IO:
  print(pw)
''')
        self.assertIn("E210", codes)
        codes, _ = self.codes('''
fn ok(@secret pw: str) -> void !IO:
  print(redact(pw))
''')
        self.assertNotIn("E210", codes)

    def test_borrow_escape_e140(self):
        codes, _ = self.codes('''
fn esc(~xs: [u64]) -> [u64]:
  ret xs
''')
        self.assertIn("E140", codes)

    def test_own_use_after_move_e141(self):
        codes, _ = self.codes('''
fn take(own x: u64) -> u64:
  ret x

fn use_it(own y: u64) -> u64:
  let a = take(y)
  ret y
''')
        self.assertIn("E141", codes)

    def test_immutable_assign_e121(self):
        codes, _ = self.codes('''
fn f() -> u64:
  let x = 1
  x = 2
  ret x
''')
        self.assertIn("E121", codes)
        codes, _ = self.codes('''
fn f() -> u64:
  mut x = 1
  x = 2
  ret x
''')
        self.assertNotIn("E121", codes)

    def test_non_exhaustive_e110(self):
        codes, _ = self.codes('''
fn f(x: enum[A, B]) -> u64:
  match x:
    A -> 1
''')
        self.assertIn("E110", codes)

    def test_refined_range(self):
        codes, _ = self.codes('''
type Port: u16 where 1..=65535

fn mk(p: u64) -> Port:
  ret p
''')
        self.assertIn("E112", codes)
        codes, _ = self.codes('''
type Port: u16 where 1..=65535

fn mk() -> Port:
  ret 8080
''')
        self.assertNotIn("E112", codes)

    def test_missing_param_type_e120(self):
        codes, _ = self.codes('''
fn f(x) -> u64:
  ret x
''')
        self.assertIn("E120", codes)


class TestRIR(unittest.TestCase):
    def test_fuel_ticks_entry_and_loop(self):
        src = '''
fn count(n: u64) -> u64:
  mut s: u64 = 0
  for i in 0..n:
    s = s + i
  ret s
'''
        _m, _prog, fns = machine_for(src)
        fn = fns["main::count"]
        self.assertEqual(fn["blocks"]["0"]["insts"][0]["op"], "fueltick")
        headers = [b for b in fn["blocks"].values()
                   if b.get("term", {}).get("back")]
        self.assertTrue(headers)
        # loop header block (jump target) starts with a fueltick
        target = headers[0]["term"]["to"]
        self.assertEqual(fn["blocks"][str(target)]["insts"][0]["op"], "fueltick")

    def test_perceus_reuse_alloc_and_own_no_dup(self):
        fn = {"symbol": "t", "params": [], "param_slots": [], "slots": [],
              "slot_modes": {}, "val_sizes": {"1": 64, "3": 64},
              "val_modes": {"1": "arc", "2": "arc", "3": "own"},
              "entry": 0,
              "blocks": {"0": {"insts": [
                  {"op": "alloc", "dst": 1, "size": 64, "mode": "arc"},
                  {"op": "const", "dst": 2, "val": 3},
                  {"op": "binop", "dst": 3, "bin": "+", "a": 1, "b": 2},
                  {"op": "alloc", "dst": 3, "size": 64, "mode": "own"},
              ], "term": {"kind": "ret", "val": 3}}}}
        run_perceus_pass(fn)
        ops = [i["op"] for i in fn["blocks"]["0"]["insts"]]
        # own-mode alloc: no Dup emitted for val 3 uses (it is the ret val,
        # and its mode is own so the pass never emits dup/drop for it)
        self.assertNotIn("dup", [o for o in ops])
        fn2 = {"symbol": "t2", "params": [], "param_slots": [], "slots": [],
               "slot_modes": {}, "val_sizes": {"1": 64, "5": 64},
               "val_modes": {"1": "arc", "5": "arc"},
               "entry": 0,
               "blocks": {"0": {"insts": [
                   {"op": "alloc", "dst": 1, "size": 64, "mode": "arc"},
                   {"op": "const", "dst": 2, "val": 3},
                   {"op": "binop", "dst": 4, "bin": "+", "a": 1, "b": 2},
                   {"op": "alloc", "dst": 5, "size": 64, "mode": "arc"},
                   {"op": "const", "dst": 6, "val": 4},
                   {"op": "binop", "dst": 7, "bin": "+", "a": 5, "b": 6},
               ], "term": {"kind": "ret", "val": 7}}}}
        run_perceus_pass(fn2)
        ops2 = [i["op"] for i in fn2["blocks"]["0"]["insts"]]
        self.assertIn("drop", ops2)
        self.assertIn("reusealloc", ops2)


class TestInterp(unittest.TestCase):
    def test_fib_and_loops(self):
        m, _p, _f = machine_for('''
fn fib(n: u64) -> u64:
  if n < 2:
    ret n
  ret fib(n - 1) + fib(n - 2)

fn sum_to(n: u64) -> u64:
  mut s: u64 = 0
  for i in 0..n:
    s = s + i
  ret s
''')
        self.assertEqual(m.call_checked("main::fib", [15]), 610)
        self.assertEqual(m.call_checked("main::sum_to", [101]), 5050)

    def test_tail_match_and_opt(self):
        m, _p, _f = machine_for('''
fn classify(x: u64) -> str:
  match x:
    0 -> "zero"
    1 -> "one"
    _ -> "many"

fn maybe(flag: bool) -> u64?:
  if flag:
    ret Some(7)
  ret None
''')
        self.assertEqual(m.call_checked("main::classify", [0]), "zero")
        self.assertEqual(m.call_checked("main::classify", [9]), "many")
        self.assertEqual(m.call_checked("main::maybe", [True]), 7)
        self.assertIsNone(m.call_checked("main::maybe", [False]))

    def test_req_violation_trap(self):
        m, _p, _f = machine_for('''
fn first(xs: [u64], i: u64) -> u64:
  req i < xs.len()
  ret xs[i]
''')
        with self.assertRaises(RiftTrap) as cm:
            m.call_checked("main::first", [[1, 2], 5])
        self.assertEqual(cm.exception.code, "E171")

    def test_mock_fs_and_json(self):
        m, _p, _f = machine_for('''
use std/{fs, json}

type Item:
  name: str
  price: f64

fn totalAbove(path: str, min: f64) -> f64? !FS:
  let raw = fs.read(path)?
  let items = json.decode[[Item]](raw)?
  mut s: f64 = 0.0
  for it in items:
    if it.price > min:
      s = s + it.price
  ret s

fn main() !IO,FS:
  with FS.mock({"/a.json": """[{"name":"a","price":10.0},{"name":"b","price":2.0}]"""}):
    print(totalAbove("/a.json", 5.0)!)
''')
        ctx = m.ctx
        m.call_checked("main::main", [])
        self.assertEqual(ctx.out, ["10.0"])

    def test_fuel_trap_e901(self):
        m, _p, _f = machine_for('''
fn loop() -> u64:
  mut s: u64 = 0
  for i in 0..999999999:
    s = s + i
  ret s
''', ctx=Ctx(fuel=1000))
        with self.assertRaises(RiftTrap) as cm:
            m.call_checked("main::loop", [])
        self.assertEqual(cm.exception.code, "E901")

    def test_filter_map_lambda(self):
        m, _p, _f = machine_for('''
fn scaled(xs: [u64]) -> [u64]:
  ret xs.iter().filter(|v| v > 5).map(|v| v * 2)
''')
        self.assertEqual(m.call_checked("main::scaled", [[1, 10, 3, 20]]), [20, 40])


class TestDerive(unittest.TestCase):
    SRC = '''
@derive(Eq, Hash, Json, Cli)
type User:
  id: u64
  name: str
  role: enum[Admin, Member, Guest]

fn main() !IO:
  let a = User(7, "ada", Admin)
  print(a.to_json())
'''

    def test_generated_functions_registered(self):
        prog, _chk, diags = compile_src(self.SRC)
        self.assertEqual([d.id for d in diags], [])
        for name in ("User__eq", "User__hash", "User__to_json",
                     "User__from_json", "User__to_cli", "User__from_cli"):
            self.assertIn(name, prog.fn_by_short)

    def test_eq_hash_json_cli_roundtrip(self):
        m, prog, _f = machine_for('''
@derive(Eq, Hash, Json, Cli)
type User:
  id: u64
  name: str
  role: enum[Admin, Member, Guest]

fn roundtrip(u: User) -> bool:
  let j = User.from_json(u.to_json())!
  let c = User.from_cli(u.to_cli())!
  ret j == u and c == u and j.hash() == u.hash() and c.hash() == u.hash()

fn main() !IO:
  let a = User(7, "ada", Admin)
  print(roundtrip(a))
  print(a.eq(User(7, "ada", Admin)))
  print(a.equals(a))
  print(a.hash() == User(8, "ada", Admin).hash())
  print(User__eq(a, a))
  print(User__hash(a) == a.hash())
''')
        m.call_checked("main::main", [])
        self.assertEqual(m.ctx.out, ["true", "true", "true", "false", "true", "true"])

    def test_json_and_cli_failures_return_none(self):
        m, _p, _f = machine_for('''
@derive(Json, Cli)
type User:
  id: u64
  name: str

fn main() !IO:
  print(User.from_json("not json") == None)
  print(User.from_json("{\\"id\\":1}") == None or User.from_json("{\\"id\\":1,\\"name\\":\\"x\\"}")!.name == "x")
  print(User.from_cli(["--id", "1"]) == None)
  print(User.from_cli(["--nope", "1", "--id", "1", "--name", "x"]) == None)
  print(User.from_cli(["--id", "x", "--name", "y"]) == None)
  print(User.from_cli(["--name", "y", "--id", "3"])!.id)
''')
        m.call_checked("main::main", [])
        self.assertEqual(m.ctx.out, ["true", "true", "true", "true", "true", "3"])

    def test_cli_field_types(self):
        m, _p, _f = machine_for('''
@derive(Eq, Json, Cli)
type Inner:
  x: i64

@derive(Eq, Json, Cli)
type Weird:
  ok: bool
  ratio: f64
  tags: [str]
  inner: Inner
  nick: str?

fn main() !IO:
  let w = Weird(true, 1.5, ["a", "b"], Inner(-3), None)
  print(Weird.from_cli(w.to_cli())! == w)
  print(Weird.from_json(w.to_json())! == w)
  let w2 = Weird(false, 2.5, [], Inner(1), Some("zed"))
  print(Weird.from_cli(w2.to_cli())!.nick!)
  print(Weird.from_cli(["--ok", "yes"]) == None)
''')
        m.call_checked("main::main", [])
        self.assertEqual(m.ctx.out, ["true", "true", "zed", "true"])

    def test_unsupported_trait_e180(self):
        _codes, diags = [(d.id, d) for d in compile_src('''
@derive(Sql)
type A:
  id: u64
''')[2]], None
        codes = [c for c, _d in _codes]
        self.assertEqual(codes, ["E180"])

    def test_missing_derive_method_e103(self):
        codes, _ = TestChecker().codes('''
type B:
  id: u64

fn main() !IO:
  let b = B(1)
  print(b.to_cli())
''')
        self.assertIn("E103", codes)

    def test_collision_with_handwritten_e180(self):
        _p, _c, diags = compile_src('''
@derive(Eq)
type U:
  id: u64

fn U__eq(a: U, b: U) -> bool:
  ret true
''')
        self.assertEqual([d.id for d in diags], ["E180"])

    def test_derive_on_enum_eq_hash_json(self):
        m, _p, _f = machine_for('''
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
  print(Color__eq(Green, Green))
''')
        m.call_checked("main::main", [])
        self.assertEqual(m.ctx.out, ["true", "false", "true", '"Green"',
                                     "true", "true", "true"])

    def test_derive_cli_on_enum_e180(self):
        _p, _c, diags = compile_src('''
@derive(Cli)
enum Role:
  Admin
  Member
''')
        self.assertEqual([d.id for d in diags], ["E180"])

    def test_map_key_requires_derive_e188(self):
        _p, _c, diags = compile_src('''
type Point:
  x: i64
  y: i64

fn main() !IO:
  mut m: Map[Point, i64] = {}
  print(1)
''')
        self.assertTrue(diags)
        self.assertEqual({d.id for d in diags}, {"E188"})

    def test_map_key_list_field_struct_e188(self):
        _p, _c, diags = compile_src('''
@derive(Eq, Hash)
type Bag:
  ys: [i64]

fn main() !IO:
  mut m: Map[Bag, i64] = {}
  print(1)
''')
        self.assertTrue(diags)
        self.assertEqual({d.id for d in diags}, {"E188"})

    def test_set_key_list_type_e188(self):
        _p, _c, diags = compile_src('''
fn main() !IO:
  let s: Set[[i64]] = {[1, 2]}
  print(1)
''')
        self.assertTrue(diags)
        self.assertEqual({d.id for d in diags}, {"E188"})

    def test_match_result_nonexhaustive_e110(self):
        _p, _c, diags = compile_src('''
fn f(x: i64) -> Result[i64, str]:
  ret Ok(x)

fn main() !IO:
  match f(1):
    Ok(v) -> print(v)
''')
        self.assertEqual({d.id for d in diags}, {"E110"})

    def test_match_payloadless_variant_e111(self):
        _p, _c, diags = compile_src('''
enum Color:
  Red
  Green

fn main() !IO:
  match Green:
    Red(v) -> print(v)
    Green -> print("g")
''')
        self.assertIn("E111", {d.id for d in diags})

    def test_err_payload_constraint_e202(self):
        _p, _c, diags = compile_src('''
fn g(x: i64) -> Result[i64, str] !Err(i64):
  ret Err("e")

fn f(x: i64) -> i64 !Err(i64):
  ret x

fn main() !IO:
  print(1)
''')
        self.assertEqual({d.id for d in diags if d.id == "E202"},
                         {"E202"})
        self.assertEqual(sum(1 for d in diags if d.id == "E202"), 2)

    def test_fn_type_mismatch_e101(self):
        _p, _c, diags = compile_src('''
fn apply(f: fn(i64) -> i64, x: i64) -> i64:
  ret f(x)

fn bad(v: str) -> i64:
  ret 1

fn main() !IO:
  print(apply(bad, 41))
''')
        self.assertIn("E101", {d.id for d in diags})

    def test_fn_type_annotation_parses_and_checks(self):
        _m, _p, _f = machine_for('''
fn inc(v: i64) -> i64:
  ret v + 1

fn apply(f: fn(i64) -> i64, x: i64) -> i64:
  ret f(x)

fn main() !IO:
  print(apply(inc, 41))
''')

    def test_match_unknown_variant_e111(self):
        _p, _c, diags = compile_src('''
enum Color:
  Red
  Green

fn main() !IO:
  match Green:
    Purple -> print("p")
    _ -> print("x")
''')
        self.assertIn("E111", {d.id for d in diags})

    def test_derive_on_alias_rejected_e180(self):
        _p, _c, diags = compile_src('''
@derive(Eq)
type Port: u64
''')
        self.assertEqual([d.id for d in diags], ["E180"])

    def test_hash_deterministic_and_stable(self):
        m, _p, _f = machine_for('''
@derive(Hash)
type P:
  x: i64
  y: str

fn main() !IO:
  print(P(1, "a").hash())
  print(P(1, "a").hash())
  print(hash([1, 2, 3]))
  print(hash("ada"))
''')
        m.call_checked("main::main", [])
        out = m.ctx.out
        self.assertEqual(out[0], out[1])
        self.assertNotEqual(out[0], out[2])


class TestFuzz(unittest.TestCase):
    def test_prop_shrinks_to_minimal(self):
        from rift.fuzz import run_prop
        src = '''
fn dec(x: u64) -> u64:
  req x >= 10
  ret x + 1

prop "dec decreases" (x: u64):
  assert dec(x) < x
'''
        prog, chk, diags = compile_src(src)
        self.assertEqual([d.id for d in diags], [])
        fns = lower_program(prog, chk)

        def make_machine(seed):
            return Machine(prog, fns, Ctx(fuel=1_000_000, seed=seed,
                                          deterministic=True),
                           enforce_contracts=True)
        decl = None
        for f in prog.modules.values():
            for it in f.items:
                if getattr(it, "kind", "") == "prop":
                    decl = it
        ptys = [chk.tyref_to_ty(p.ty) for p in decl.params]
        res = run_prop(make_machine, prog, "main::" + decl.name,
                       iterations=200, seed=1, decl=decl, param_tys=ptys)
        self.assertFalse(res["ok"])
        ce = res["counterexample_values"]
        self.assertEqual(len(ce), 1)
        self.assertGreaterEqual(ce[0], 10)   # req floor respected
        self.assertLessEqual(ce[0], 20)      # shrunk close to minimal


class TestFmt(unittest.TestCase):
    def test_idempotent_and_canonicalizes(self):
        messy = "fn f(a: u64)->u64:\n  ret   a+1\n"
        once = format_source(messy)
        self.assertIn("ret a + 1", once)
        self.assertEqual(format_source(once), once)


class TestCLI(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, name, text):
        p = os.path.join(self.dir, name)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w") as fh:
            fh.write(text)
        return p

    def test_init_run_test(self):
        r = cli(["init", "proj"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        proj = os.path.join(self.dir, "proj")
        r = cli(["run", "main.rf"], cwd=proj)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("55", r.stdout)
        r = cli(["test", "main.rf"], cwd=proj)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("1/1", r.stdout)

    def test_check_agent_ndjson(self):
        self.write("bad.rf", 'fn eff() -> str:\n  ret fs.read("/x")\n')
        r = cli(["check", "bad.rf", "--agent"], cwd=self.dir)
        self.assertEqual(r.returncode, 1)
        d = json.loads(r.stdout.strip().splitlines()[0])
        self.assertEqual(d["id"], "E201")
        self.assertEqual(d["fix"]["ins"], " !FS")

    def test_cache_second_check_hits(self):
        self.write("main.rf", 'fn main() !IO:\n  print(1)\n')
        r1 = cli(["run", "main.rf"], cwd=self.dir)
        self.assertEqual(r1.returncode, 0, r1.stderr)
        r2 = cli(["check", "main.rf", "--agent"], cwd=self.dir)
        d = json.loads(r2.stdout.strip().splitlines()[-1])
        self.assertTrue(d["ok"])
        self.assertGreaterEqual(d["cache"]["hits"], 1)

    def test_sandbox_fuel_and_net_denied(self):
        self.write("loop.rf", '''
fn main() !IO:
  mut s: u64 = 0
  for i in 0..999999999:
    s = s + i
  print(s)
''')
        r = cli(["sandbox", "loop.rf", "--fuel=5000", "--agent"], cwd=self.dir)
        self.assertEqual(r.returncode, 1)
        d = json.loads(r.stdout.strip().splitlines()[-1])
        self.assertEqual(d["id"], "E901")

        self.write("net.rf", '''
fn main() !IO,Net:
  print(net.get("https://example.com"))
''')
        r = cli(["sandbox", "net.rf", "--agent"], cwd=self.dir)
        self.assertEqual(r.returncode, 1)
        self.assertIn("E903", r.stdout)

    def test_map_slice_patch(self):
        self.write("main.rf", '''type User:
  id: u64
  name: str

fn greet(u: User) -> str:
  ret u.name

fn main() !IO:
  print(greet(User(7, "ada")))
''')
        r = cli(["map", "main.rf"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("fn greet", r.stdout)
        r = cli(["slice", "greet", "main.rf"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("type User:", r.stdout)
        self.assertIn("fn greet", r.stdout)

        new_fn = 'fn greet(u: User) -> str:\n  ret "hi " + u.name\n'
        r = cli(["patch", "greet", "main.rf", "--expect-hash=b2_deadbeef",
                 "--from", "-"], cwd=self.dir, stdin=new_fn)
        self.assertEqual(r.returncode, 1)
        r = cli(["patch", "greet", "main.rf", "--from", "-"], cwd=self.dir,
                stdin=new_fn)
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        r = cli(["run", "main.rf"], cwd=self.dir)
        self.assertIn("hi ada", r.stdout)

    def test_patch_verify_rejects_bad_edit_without_writing(self):
        self.write("main.rf", 'fn fib(n: u64) -> u64:\n  ret n\n\nfn main() !IO:\n  print(fib(10))\n')
        bad = 'fn fib(n: u64) -> u64:\n  ret fs.read("/x")\n'
        r = cli(["patch", "fib", "main.rf", "--from", "-", "--verify", "--agent"],
                cwd=self.dir, stdin=bad)
        self.assertEqual(r.returncode, 1)
        d = json.loads(r.stdout.strip().splitlines()[0])
        self.assertEqual(d["id"], "E201")
        with open(os.path.join(self.dir, "main.rf")) as fh:
            self.assertIn("ret n", fh.read())  # untouched on failed verify
        good = 'fn fib(n: u64) -> u64:\n  ret n + 1\n'
        r = cli(["patch", "fib", "main.rf", "--from", "-", "--verify", "--agent"],
                cwd=self.dir, stdin=good)
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        with open(os.path.join(self.dir, "main.rf")) as fh:
            self.assertIn("ret n + 1", fh.read())

    def test_record_replay(self):
        self.write("data.txt", "payload-data")
        self.write("main.rf", '''
fn main() !IO,FS:
  print(fs.read("data.txt"))
''')
        r = cli(["record", "main.rf", "--out", "t.rlog"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("payload-data", r.stdout)
        r = cli(["replay", "main.rf", "--trace", "t.rlog"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("payload-data", r.stdout)

    def test_mcp_schema_and_call(self):
        self.write("tool.rf", '''@tool
pub fn add(a: u64, b: u64) -> u64:
  ret a + b
''')
        r = cli(["mcp", "tool.rf", "--schema"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        schema = json.loads(r.stdout)
        self.assertEqual(schema["tools"][0]["name"], "add")
        self.assertEqual(schema["tools"][0]["inputSchema"]["properties"]["a"],
                         {"type": "integer"})
        reqs = ('{"jsonrpc":"2.0","id":1,"method":"tools/call",'
                '"params":{"name":"add","arguments":{"a":2,"b":40}}}\n')
        r = cli(["mcp", "tool.rf"], cwd=self.dir, stdin=reqs)
        self.assertEqual(r.returncode, 0, r.stderr)
        resp = json.loads(r.stdout.strip().splitlines()[-1])
        self.assertEqual(resp["result"]["structuredContent"], 42)

    def test_build_zipapp_runs(self):
        self.write("main.rf", 'fn main() !IO:\n  print("built-ok")\n')
        r = cli(["build", "main.rf", "-o", "app"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        r2 = subprocess.run([os.path.join(self.dir, "app")], cwd=self.dir,
                            capture_output=True, text=True, timeout=30)
        self.assertEqual(r2.returncode, 0, r2.stderr)
        self.assertIn("built-ok", r2.stdout)

    def test_eval_and_spec(self):
        r = cli(["eval", "20 + 22"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("42", r.stdout)
        r = cli(["spec", "--compact"], cwd=self.dir)
        self.assertEqual(r.returncode, 0)
        self.assertIn("E201", r.stdout)
        self.assertIn("20 hard", r.stdout)

    def test_import_py_runs(self):
        self.write("sample.py", '''
def total_above(prices: list, threshold: float) -> float:
    s = 0.0
    for p in prices:
        if p > threshold:
            s = s + p
    return s

def main() -> None:
    print(total_above([1.0, 5.0], 2.0))
''')
        r = cli(["import-py", "sample.py", "-o", "sample.rf"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        r = cli(["run", "sample.rf"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("5.0", r.stdout)

    def test_fmt_check_mode(self):
        p = self.write("main.rf", 'fn main() !IO:\n  print( 1 )\n')
        r = cli(["fmt", "main.rf", "--check"], cwd=self.dir)
        self.assertEqual(r.returncode, 1)
        r = cli(["fmt", "main.rf"], cwd=self.dir)
        self.assertEqual(r.returncode, 0, r.stderr)
        with open(p) as fh:
            self.assertIn("print(1)", fh.read())
        r = cli(["fmt", "main.rf", "--check"], cwd=self.dir)
        self.assertEqual(r.returncode, 0)


class TestPar(unittest.TestCase):
    """Deterministic par + Mutex[@lvl]: Tier-0 lock-order (E150) and
    disjointness (E151) checks, sequential runtime semantics, and
    verify-time interleaving exploration with schedule + replay."""

    def test_lock_order_inversion_e150(self):
        src = """\
fn bad(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  b.lock()
  a.lock()
  a.unlock()
  b.unlock()
  ret 0
"""
        _prog, _chk, diags = compile_src(src)
        ids = [d.id for d in diags]
        self.assertIn("E150", ids)
        d = [x for x in diags if x.id == "E150"][0]
        self.assertIn("@lvl(>2)", d.need)

    def test_lock_order_ascending_ok(self):
        src = """\
fn both(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  a.lock()
  b.lock()
  b.unlock()
  a.unlock()
  ret 7

fn total() -> u64:
  mut a: Mutex[u64, @lvl(1)] = Mutex(0)
  mut b: Mutex[u64, @lvl(2)] = Mutex(0)
  ret both(a, b)
"""
        machine, _prog, _fns = machine_for(src)
        self.assertEqual(machine.call("main::total", []), 7)

    def test_par_shared_mutable_e151(self):
        src = """\
fn bump(xs: [u64]) -> u64:
  req xs.len() > 0
  xs[0] = xs[0] + 1
  ret xs[0]

fn total() -> u64:
  mut xs = [0]
  let rs = par [bump(xs), bump(xs)]
  ret rs.sum()
"""
        _prog, _chk, diags = compile_src(src)
        self.assertIn("E151", [d.id for d in diags])

    def test_par_shared_capability_e151(self):
        src = """\
fn w(path: str) -> u64 !FS:
  fs.write(path, "x")
  ret 1

fn total() -> u64 !FS:
  let rs = par [w("/a"), w("/b")]
  ret rs.sum()
"""
        _prog, _chk, diags = compile_src(src)
        self.assertIn("E151", [d.id for d in diags])

    def test_par_mutex_counter(self):
        src = """\
fn inc(m: Mutex[u64, @lvl(1)]) -> u64:
  m.lock()
  m.set(m.get() + 1)
  m.unlock()
  ret m.get()

fn total() -> u64:
  mut m: Mutex[u64, @lvl(1)] = Mutex(0)
  let rs = par [inc(m), inc(m)]
  ret m.get() * 10 + rs.sum()
"""
        machine, _prog, _fns = machine_for(src)
        self.assertEqual(machine.call("main::total", []), 23)

    def test_par_disjoint_reads_ok(self):
        # read-only sharing of one binding across branches is fine
        src = """\
fn part(xs: [u64], k: u64) -> u64:
  ret xs.sum() + k

fn total() -> u64:
  let xs = [10, 20]
  let rs = par [part(xs, 1), part(xs, 2)]
  ret rs.sum()
"""
        machine, _prog, _fns = machine_for(src)
        self.assertEqual(machine.call("main::total", []), 63)

    def test_verify_mutex_guarded_passes_exploration(self):
        src = """\
fn bump(m: Mutex[[u64], @lvl(1)]) -> u64:
  let xs = m.get()
  m.lock()
  if xs.len() > 0:
    xs[0] = xs[0] + 1
    m.unlock()
    ret xs[0]
  m.unlock()
  ret 0

verify "mutex-guarded increments compose":
  mut m: Mutex[[u64], @lvl(1)] = Mutex([0])
  let rs = par [bump(m), bump(m)]
  assert rs.len() == 2
  assert m.get().sum() == 2
"""
        from rift.fuzz import run_verify
        machine, prog, fns = machine_for(src)
        def make_machine(seed):
            return Machine(prog, fns, Ctx(fuel=10_000_000, seed=int(seed),
                                          deterministic=True),
                           enforce_contracts=True)
        res = run_verify(make_machine, "main::test_mutex_guarded_increments_compose",
                         seeds=range(2))
        self.assertTrue(res["ok"], res)

    def test_verify_race_schedule_and_replay(self):
        src = """\
fn bump(m: Mutex[[u64], @lvl(1)]) -> u64:
  let xs = m.get()
  if xs.len() > 0:
    xs[0] = xs[0] + 1
    ret xs[0]
  ret 0

fn main() !IO:
  mut m: Mutex[[u64], @lvl(1)] = Mutex([0])
  let rs = par [bump(m), bump(m)]
  print(rs)

verify "shared list increments compose":
  mut m: Mutex[[u64], @lvl(1)] = Mutex([0])
  let rs = par [bump(m), bump(m)]
  assert rs.len() == 2
  assert m.get().sum() == 2
"""
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "race.rf"), "w") as fh:
                fh.write(src)
            r = cli(["test", "race.rf", "--agent"], cwd=d)
            self.assertEqual(r.returncode, 1, r.stderr)
            lines = [json.loads(x) for x in r.stdout.strip().splitlines() if x.strip()]
            fail = [x for x in lines if x.get("pass") is False][0]
            self.assertEqual(fail["err"], "E170")
            self.assertTrue(fail["schedule"])
            self.assertEqual(fail["trace"], "race.rlog")
            self.assertTrue(os.path.exists(os.path.join(d, "race.rlog")))
            r2 = cli(["replay", "race.rf", "--trace", "race.rlog"], cwd=d)
            self.assertEqual(r2.returncode, 1)
            self.assertIn("E170", r2.stderr)


class TestAsync(unittest.TestCase):
    """Stackless async: async fn -> Task[T] (RIR state machine +
    poll), statement-position await in async fns, taskawait drive
    loops elsewhere, .poll() -> T? (None while suspended)."""

    LEAF = """\
async fn leaf(x: u64) -> u64:
  ret x + 1

async fn relay(t: Task[u64]) -> u64:
  let v = await t
  ret v * 10
"""

    def test_await_basic(self):
        src = self.LEAF + """\
fn total() -> u64:
  mut t = leaf(41)
  ret await t
"""
        machine, _p, _f = machine_for(src)
        self.assertEqual(machine.call("main::total", []), 42)

    def test_poll_pending_then_ready(self):
        src = self.LEAF + """\
fn enc(b: bool) -> u64:
  if b:
    ret 1
  ret 0

fn total() -> u64:
  mut t = relay(leaf(5))
  let was_pending = t.poll() == None
  let v = await t
  let done_now = t.poll() == v
  ret enc(was_pending) * 100 + enc(done_now) * 10 + v
"""
        machine, _p, _f = machine_for(src)
        self.assertEqual(machine.call("main::total", []), 170)

    def test_relay_chain_and_reawait(self):
        src = self.LEAF + """\
async fn twice(t: Task[u64]) -> u64:
  let a = await t
  let b = await t
  ret a + b

fn total() -> u64:
  mut a = relay(relay(leaf(1)))
  mut b = twice(leaf(5))
  let x = await a
  let y = await b
  ret x + y
"""
        machine, _p, _f = machine_for(src)
        self.assertEqual(machine.call("main::total", []), 212)

    def test_await_in_while_async_and_plain_while(self):
        src = """\
async fn leaf(x: u64) -> u64:
  ret x + 1

async fn sum3(t: Task[u64]) -> u64:
  mut acc = 0
  mut i = 0
  while i < 3:
    let v = await t
    acc = acc + v
    i = i + 1
  ret acc

fn plain(x: u64) -> u64:
  mut acc = 0
  mut i = 0
  while i < 3:
    acc = acc + x
    i = i + 1
  ret acc

fn total() -> u64:
  mut t = sum3(leaf(10))
  let a = await t
  ret a + plain(11)
"""
        machine, _p, _f = machine_for(src)
        self.assertEqual(machine.call("main::total", []), 66)

    def test_await_shape_errors_e167(self):
        src = """\
async fn leaf(x: u64) -> u64:
  ret x + 1

async fn nested(t: Task[u64]) -> u64:
  ret (await t) + 1

async fn contracted(x: u64) -> u64:
  req x > 0
  ret x

fn main() !IO:
  print(await 42)
"""
        _p, _c, diags = compile_src(src)
        e167 = [d for d in diags if d.id == "E167"]
        self.assertGreaterEqual(len(e167), 3)

    def test_await_effects_e201(self):
        src = """\
async fn writer(p: str) -> u64 !FS:
  fs.write(p, "x")
  ret 1

fn total() -> u64:
  mut t = writer("/tmp/x")
  ret await t
"""
        _p, _c, diags = compile_src(src)
        self.assertIn("E201", [d.id for d in diags])
        # creating the task is effect-free; only the await requires !FS
        self.assertEqual(len([d for d in diags if d.id == "E201"]), 1)

    def test_par_awaited_tasks_run(self):
        src = self.LEAF + """\
fn total() -> u64:
  mut a = leaf(1)
  mut b = leaf(2)
  let rs = par [await a, await b]
  ret rs.sum()
"""
        machine, _p, _f = machine_for(src)
        self.assertEqual(machine.call("main::total", []), 5)

    def test_fmt_async_roundtrip(self):
        src = self.LEAF + """\

async fn sum3(t: Task[u64]) -> u64:
  mut acc = 0
  let v = await t
  acc = acc + v
  ret acc

fn main() !IO:
  mut t = sum3(leaf(41))
  print(await t)
"""
        self.assertEqual(format_source(src, "main"), src)

    def test_verify_async_race_schedule_and_replay(self):
        src = """\
async fn leaf(x: u64) -> u64:
  ret x + 1

async fn tick(m: Mutex[[u64], @lvl(1)]) -> u64:
  let xs = m.get()
  mut w = leaf(0)
  let v = await w
  if xs.len() > 0:
    xs[0] = xs[0] + 1
    ret xs[0]
  ret 0

fn main() !IO:
  mut m: Mutex[[u64], @lvl(1)] = Mutex([0])
  mut a = tick(m)
  mut b = tick(m)
  let rs = par [await a, await b]
  print(rs)
  print(m.get().sum())

verify "async increments compose":
  mut m: Mutex[[u64], @lvl(1)] = Mutex([0])
  mut a = tick(m)
  mut b = tick(m)
  let rs = par [await a, await b]
  assert rs.len() == 2
  assert m.get().sum() == 2
"""
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "arace.rf"), "w") as fh:
                fh.write(src)
            r = cli(["run", "arace.rf"], cwd=d)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("[1, 2]", r.stdout)
            r = cli(["test", "arace.rf", "--agent"], cwd=d)
            self.assertEqual(r.returncode, 1, r.stderr)
            lines = [json.loads(x) for x in r.stdout.strip().splitlines() if x.strip()]
            fail = [x for x in lines if x.get("pass") is False][0]
            self.assertEqual(fail["err"], "E170")
            self.assertTrue(fail["schedule"])
            self.assertEqual(fail["trace"], "race.rlog")
            r2 = cli(["replay", "arace.rf", "--trace", "race.rlog"], cwd=d)
            self.assertEqual(r2.returncode, 1)
            self.assertIn("E170", r2.stderr)



def _equiv_machine(src):
    prog, chk, diags = compile_src(src)
    assert not diags, [d.id for d in diags]
    fns = lower_program(prog, chk)

    def make_machine(seed):
        return Machine(prog, fns, Ctx(fuel=1_000_000, seed=seed,
                                      deterministic=True),
                       enforce_contracts=True)
    return make_machine, prog


class TestEquiv(unittest.TestCase):
    def test_fuzz_divergent_shrunk(self):
        from rift.equiv import run_equiv_fuzz
        mm, prog = _equiv_machine('''
fn pos_or_zero(x: i64) -> i64:
  if x > 5:
    ret 1
  ret 0

fn always_zero(x: i64) -> i64:
  ret 0
''')
        r = run_equiv_fuzz(mm, prog, "main::pos_or_zero",
                           "main::always_zero", iterations=200, seed=0)
        self.assertEqual(r["status"], "divergent")
        self.assertEqual(r["counterexample"], ["6"])
        self.assertEqual(r["old_outcome"], "1")
        self.assertEqual(r["new_outcome"], "0")

    def test_fuzz_trap_divergence(self):
        from rift.equiv import run_equiv_fuzz
        mm, prog = _equiv_machine('''
fn raw_div(x: i64) -> i64:
  ret 10 / x

fn safe_div(x: i64) -> i64:
  if x == 0:
    ret 0
  ret 10 / x
''')
        r = run_equiv_fuzz(mm, prog, "main::raw_div", "main::safe_div",
                           iterations=200, seed=0)
        self.assertEqual(r["status"], "divergent")
        self.assertEqual(r["counterexample"], ["0"])
        self.assertTrue(r["old_outcome"].startswith("trap E152"))
        self.assertEqual(r["new_outcome"], "0")

    def test_fuzz_req_domain_equivalent(self):
        from rift.equiv import run_equiv_fuzz
        mm, prog = _equiv_machine('''
fn f(x: i64) -> i64:
  req x > 0
  ret x * 2

fn g(x: i64) -> i64:
  req x > 0
  if x <= 0:
    ret -1
  ret x + x
''')
        r = run_equiv_fuzz(mm, prog, "main::f", "main::g",
                           iterations=200, seed=0)
        self.assertEqual(r["status"], "equivalent")
        self.assertGreaterEqual(r["skipped"], 1)

    def test_tier2_proved(self):
        from rift.equiv import run_equiv
        from rift.prove import solver_available
        if not solver_available():
            self.skipTest("no SMT solver")
        mm, prog = _equiv_machine('''
fn inc_v1(x: i64) -> i64:
  ret x + 1

fn inc_v2(x: i64) -> i64:
  ret 1 + x
''')
        r = run_equiv(mm, prog, "main::inc_v1", "main::inc_v2", prove=True)
        self.assertEqual(r["status"], "proved")
        self.assertEqual(r["tier2"], "proved")
        self.assertTrue(r["ok"] if "ok" in r else True)

    def test_tier2_refuted_shrunk(self):
        from rift.equiv import run_equiv
        from rift.prove import solver_available
        if not solver_available():
            self.skipTest("no SMT solver")
        mm, prog = _equiv_machine('''
fn inc_v1(x: i64) -> i64:
  ret x + 1

fn inc_bad(x: i64) -> i64:
  ret x + 2
''')
        r = run_equiv(mm, prog, "main::inc_v1", "main::inc_bad", prove=True)
        self.assertEqual(r["status"], "refuted")
        self.assertEqual(r["tier2"], "refuted")
        self.assertEqual(r["counterexample"], ["0"])

    def test_tier2_unsupported_falls_back_to_fuzz(self):
        from rift.equiv import run_equiv
        from rift.prove import solver_available
        if not solver_available():
            self.skipTest("no SMT solver")
        mm, prog = _equiv_machine('''
fn wrap_v1(x: i64) -> [i64]:
  ret [x]

fn wrap_v2(x: i64) -> [i64]:
  ret [x + 0]
''')
        r = run_equiv(mm, prog, "main::wrap_v1", "main::wrap_v2", prove=True)
        self.assertEqual(r["tier2"], "unsupported")
        self.assertEqual(r["status"], "equivalent")

    def test_equiv_attr_unknown_target_e186(self):
        codes, _ = TestChecker().codes('''
@equiv(nope)
fn f(x: i64) -> i64:
  ret x
''')
        self.assertEqual(codes, ["E186"])

    def test_equiv_attr_arity_mismatch_e187(self):
        codes, _ = TestChecker().codes('''
fn g(x: i64, y: i64) -> i64:
  ret x + y

@equiv(g)
fn f(x: i64) -> i64:
  ret x
''')
        self.assertEqual(codes, ["E187"])

    def test_equiv_attr_self_e187(self):
        codes, _ = TestChecker().codes('''
@equiv(f)
fn f(x: i64) -> i64:
  ret x
''')
        self.assertEqual(codes, ["E187"])

    def test_equiv_attr_ok(self):
        codes, _ = TestChecker().codes('''
fn g(x: i64) -> i64:
  ret x + 1

@equiv(g)
fn f(x: i64) -> i64:
  ret 1 + x
''')
        self.assertEqual(codes, [])

    def test_equiv_cli_agent(self):
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "main.rf"), "w") as fh:
                fh.write("fn a(x: i64) -> i64:\n  ret x + 1\n\n"
                         "fn b(x: i64) -> i64:\n  ret 1 + x\n")
            import contextlib
            import io
            import types as _types
            from rift.cli import cmd_equiv
            ns = _types.SimpleNamespace(
                target=d, old="a", new="b", all=False, prove=False,
                fuel=None, iterations=50, seed=0, agent=True)
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                rc = cmd_equiv(ns)
            self.assertEqual(rc, 0)
            obj = json.loads(buf.getvalue().strip().splitlines()[0])
            self.assertEqual(obj["status"], "equivalent")
            self.assertEqual(obj["old"], "main::a")


class TestArity(unittest.TestCase):
    def test_call_too_few_args_e128(self):
        codes, _ = TestChecker().codes('''
fn f(a: i64, b: i64) -> i64:
  ret a + b

fn main() !IO:
  print(f(1))
''')
        self.assertEqual(codes, ["E128"])

    def test_call_too_many_args_e128(self):
        codes, _ = TestChecker().codes('''
fn f(a: i64, b: i64) -> i64:
  ret a + b

fn main() !IO:
  print(f(1, 2, 3))
''')
        self.assertEqual(codes, ["E128"])

    def test_struct_ctor_arity_e128(self):
        codes, _ = TestChecker().codes('''
type P:
  x: i64
  y: i64

fn main() !IO:
  print(P(1))
''')
        self.assertEqual(codes, ["E128"])


class TestTx(unittest.TestCase):
    SRC = '''fn bonus(x: i64) -> i64:
  ret x / 10

fn total_v1(x: i64) -> i64:
  ret x + bonus(x)

fn main() !IO:
  print(total_v1(100))

test "total":
  assert total_v1(100) == 110
'''

    def _setup(self, d, src=None):
        p = os.path.join(d, "main.rf")
        with open(p, "w") as fh:
            fh.write(src or self.SRC)
        return p

    def test_tx_atomic_commit(self):
        with tempfile.TemporaryDirectory() as d:
            p = self._setup(d)
            from rift.devmcp import DevMcp
            dev = DevMcp(d)
            r = dev.call("rift_tx", {"target": d, "patches": [
                {"symbol": "bonus",
                 "replacement": "fn bonus(x: i64, rate: i64) -> i64:\n"
                                "  ret x * rate / 100"},
                {"symbol": "total_v1",
                 "replacement": "fn total_v1(x: i64) -> i64:\n"
                                "  ret x + bonus(x, 10)"}]})
            self.assertTrue(r["ok"], r)
            self.assertEqual(r["applied"], ["main::bonus", "main::total_v1"])
            self.assertFalse(r["rolled_back"])
            self.assertIn("rate", open(p).read())

    def test_tx_rollback_on_cascade(self):
        with tempfile.TemporaryDirectory() as d:
            p = self._setup(d)
            before = open(p).read()
            from rift.devmcp import DevMcp
            dev = DevMcp(d)
            r = dev.call("rift_tx", {"target": d, "patches": [
                {"symbol": "bonus",
                 "replacement": "fn bonus(x: i64, rate: i64) -> i64:\n"
                                "  ret x * rate / 100"}]})
            self.assertFalse(r["ok"], r)
            self.assertTrue(r["rolled_back"])
            self.assertEqual(r["applied"], [])
            ids = [x.get("id") for x in r.get("diagnostics", [])]
            self.assertIn("E128", ids)
            self.assertEqual(open(p).read(), before)
            m = dev.call("rift_map", {"target": d})
            self.assertIn("fn bonus(x: i64)", str(m))

    def test_tx_test_mode_rollback(self):
        with tempfile.TemporaryDirectory() as d:
            p = self._setup(d)
            before = open(p).read()
            from rift.devmcp import DevMcp
            dev = DevMcp(d)
            r = dev.call("rift_tx", {"target": d, "verify_mode": "test",
                                     "patches": [
                {"symbol": "bonus",
                 "replacement": "fn bonus(x: i64) -> i64:\n  ret x / 5"}]})
            self.assertFalse(r["ok"], r)
            self.assertTrue(r["rolled_back"])
            self.assertFalse(r["test"]["ok"])
            self.assertEqual(open(p).read(), before)

    def test_tx_lock_spec_blocks_weakening(self):
        with tempfile.TemporaryDirectory() as d:
            src = '''@verify
fn clamped(x: i64) -> i64:
  req x >= 0
  ens res >= 0
  ret x

fn main() !IO:
  print(clamped(3))
'''
            p = self._setup(d, src)
            before = open(p).read()
            from rift.cli import _spec_lock_diags, load_program
            prog, _c, _f, _r, _dg, _fm = load_program(d)
            _spec_lock_diags(prog, d)  # create .rift-spec.lock
            from rift.devmcp import DevMcp
            dev = DevMcp(d)
            r = dev.call("rift_tx", {"target": d, "lock_spec": True,
                                     "patches": [
                {"symbol": "clamped",
                 "replacement": "@verify\nfn clamped(x: i64) -> i64:\n"
                                "  req x >= 0\n  ens res >= -100\n  ret x"}]})
            self.assertFalse(r["ok"], r)
            self.assertTrue(r["rolled_back"])
            ids = [x.get("id") for x in r.get("diagnostics", [])]
            self.assertIn("E092", ids)
            self.assertEqual(open(p).read(), before)

    def test_tx_rejects_empty_and_duplicate(self):
        with tempfile.TemporaryDirectory() as d:
            self._setup(d)
            from rift.devmcp import DevMcp
            dev = DevMcp(d)
            r = dev.call("rift_tx", {"target": d, "patches": []})
            self.assertFalse(r["ok"])
            r = dev.call("rift_tx", {"target": d, "patches": [
                {"symbol": "bonus", "replacement": "fn bonus(x: i64) -> i64:\n  ret x"},
                {"symbol": "bonus", "replacement": "fn bonus(x: i64) -> i64:\n  ret x"}]})
            self.assertFalse(r["ok"])
            self.assertIn("duplicate", r.get("error", ""))

    def test_tx_prove_mode_rollback(self):
        from rift.prove import solver_available
        if not solver_available():
            self.skipTest("no SMT solver")
        with tempfile.TemporaryDirectory() as d:
            src = '''@verify(bv)
fn sat_add(a: u64, b: u64) -> u64:
  ens res >= a
  ret a + b

fn main() !IO:
  print(sat_add(1, 2))
'''
            p = self._setup(d, src)
            before = open(p).read()
            from rift.devmcp import DevMcp
            dev = DevMcp(d)
            r = dev.call("rift_tx", {"target": d, "verify_mode": "prove",
                                     "patches": [
                {"symbol": "sat_add",
                 "replacement": "@verify(bv)\nfn sat_add(a: u64, b: u64) -> u64:\n"
                                "  ens res >= a\n  ret a - b"}]})
            self.assertFalse(r["ok"], r)
            self.assertTrue(r["rolled_back"])
            self.assertEqual(open(p).read(), before)


@unittest.skipUnless(os.path.exists(RIFTD_BIN), "rust riftd binary required")
class TestRiftdTxEquiv(unittest.TestCase):
    """Rust riftd parity for slice-9 tools (rift_tx / rift_equiv):
    same payloads and statuses as the Python DevMcp."""

    SRC = """\
fn bonus(x: i64) -> i64:
  ret x / 10

fn total_v1(x: i64) -> i64:
  ret x + bonus(x)

fn main() !IO:
  print(total_v1(100))

test "total":
  assert total_v1(100) == 110
"""

    def _daemon(self, d):
        import socket
        import time as _time
        sock = os.path.join(d, "riftd.sock")
        proc = subprocess.Popen([RIFTD_BIN, "daemon", sock, d],
                                stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL)
        self.addCleanup(lambda: (proc.terminate(), proc.wait()))
        for _ in range(100):
            if os.path.exists(sock):
                break
            _time.sleep(0.05)

        def call(tool, args):
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(sock)
            s.sendall((json.dumps({"id": 1, "tool": tool,
                                    "arguments": args}) + "\n").encode())
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
            s.close()
            return json.loads(buf)["result"]

        return call

    def _proj(self, d, src=None):
        with open(os.path.join(d, "main.rf"), "w") as fh:
            fh.write(src if src is not None else self.SRC)

    def test_equiv_divergent_and_equivalent(self):
        with tempfile.TemporaryDirectory() as d:
            self._proj(d)
            call = self._daemon(d)
            r = call("rift_equiv", {"target": d, "old": "bonus",
                                     "new": "total_v1", "iterations": 50})
            self.assertEqual(r["status"], "divergent", r)
            self.assertEqual(r["counterexample"], ["1"])
            self.assertFalse(r["ok"])
            r = call("rift_equiv", {"target": d, "old": "bonus",
                                     "new": "bonus", "iterations": 30})
            self.assertEqual(r["status"], "equivalent", r)
            self.assertTrue(r["ok"])

    def test_equiv_prove_refuted(self):
        from rift.prove import solver_available
        if not solver_available():
            self.skipTest("z3 solver unavailable")
        src = (self.SRC.replace("ret x / 10", "ret x + 1")
               .replace("ret x + bonus(x)", "ret x + 2"))
        with tempfile.TemporaryDirectory() as d:
            self._proj(d, src)
            call = self._daemon(d)
            r = call("rift_equiv", {"target": d, "old": "bonus",
                                     "new": "total_v1", "prove": True})
            if r.get("tier2") == "solver-missing":
                self.skipTest("rust riftd cannot locate libz3")
            self.assertEqual(r["status"], "refuted", r)
            self.assertEqual(r["tier2"], "refuted")
            self.assertEqual(r["counterexample"], ["0"])

    def test_tx_commit_and_cascade_rollback(self):
        with tempfile.TemporaryDirectory() as d:
            self._proj(d)
            path = os.path.join(d, "main.rf")
            call = self._daemon(d)
            r = call("rift_tx", {"target": d, "patches": [
                {"symbol": "bonus",
                 "replacement": "fn bonus(x: i64) -> i64:\n  ret x / 10 + 0\n"}]})
            self.assertTrue(r["ok"], r)
            self.assertEqual(r["applied"], ["main::bonus"])
            self.assertIn("+ 0", open(path).read())
            before = open(path).read()
            r = call("rift_tx", {"target": d, "patches": [
                {"symbol": "bonus",
                 "replacement": "fn bonus(x: i64, y: i64) -> i64:\n  ret x / 10 + y\n"}]})
            self.assertFalse(r["ok"], r)
            self.assertTrue(r["rolled_back"])
            self.assertIn("E128", [x["id"] for x in r["diagnostics"]])
            self.assertEqual(open(path).read(), before)


class TestDidYouMean(unittest.TestCase):
    """Did-you-mean candidates on Tier-0 diagnostics (v0.4 #2): E103
    no-field, E104 unknown fn/method, and typed-hole candidate lists
    carry the exact valid set in the agent NDJSON."""

    SRC = """\
type Point:
  x: i64
  y: i64

fn dist2(p: Point) -> i64:
  ret p.x * p.x + p.y * p.y

fn main() !IO:
  let p = Point(1, 2)
  print(p.z)
  print(dist(p))
  print(p.lenght())
  let q: Point = ???
  print(q)
"""

    def _by_id(self, src):
        _, _, diags = compile_src(src)
        out = {}
        for dg in diags:
            out.setdefault(dg.id, []).append(dg)
        return out

    def test_field_candidates(self):
        by = self._by_id(self.SRC)
        e103 = [d for d in by["E103"] if "has no field" in d.msg][0]
        self.assertEqual(e103.candidates, ["x", "y"])
        agent = json.loads(e103.to_agent("main.rf"))
        self.assertEqual(agent["candidates"], ["x", "y"])

    def test_unknown_function_candidates(self):
        by = self._by_id(self.SRC)
        e104 = [d for d in by["E104"] if "unknown function" in d.msg][0]
        self.assertIn("dist2", e104.candidates)
        self.assertIn("clock.now", e104.candidates)
        self.assertEqual(e104.candidates[0], "dist2")  # current module first

    def test_unknown_method_candidates(self):
        by = self._by_id(self.SRC)
        e104 = [d for d in by["E104"] if "has no method" in d.msg][0]
        self.assertEqual(e104.candidates, ["dist2"])

    def test_hole_candidates_effect_filtered(self):
        by = self._by_id(self.SRC)
        hole = by["E183"][0]
        self.assertIn("p", hole.candidates)
        # fs.read needs !FS; main only allows !IO here
        self.assertNotIn("std::fs.read", hole.candidates)

    def test_clean_diags_have_no_candidates_key(self):
        _, _, diags = compile_src("fn main() -> i64:\n  ret 1\n")
        for dg in diags:
            self.assertNotIn("candidates",
                             json.loads(dg.to_agent("main.rf")))

    @unittest.skipUnless(os.path.exists(RIFTD_BIN),
                         "rust riftd binary required")
    def test_rust_parity_candidates(self):
        import socket
        import time as _time
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "main.rf"), "w") as fh:
                fh.write(self.SRC)
            sock = os.path.join(d, "riftd.sock")
            proc = subprocess.Popen([RIFTD_BIN, "daemon", sock, d],
                                    stdout=subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL)
            self.addCleanup(lambda: (proc.terminate(), proc.wait()))
            for _ in range(100):
                if os.path.exists(sock):
                    break
                _time.sleep(0.05)
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(sock)
            s.sendall((json.dumps({"id": 1, "tool": "rift_check",
                                    "arguments": {"target": d}})
                       + "\n").encode())
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
            s.close()
            r = json.loads(buf)["result"]
            objs = [json.loads(x) for x in r["diagnostics"]]

            def cands(pred):
                return [o.get("candidates") for o in objs if pred(o)][0]

            self.assertEqual(
                cands(lambda o: "has no field" in o.get("msg", "")),
                ["x", "y"])
            self.assertEqual(
                cands(lambda o: "has no method" in o.get("msg", "")),
                ["dist2"])
            self.assertIn("std::json.decode",
                          cands(lambda o: o.get("id") == "E183"))


class TestDialect(unittest.TestCase):
    """Dialect tolerance (v0.4 #4): Python-accented RIFT (def/return/
    elif/null/True, missing colons) loads, runs, and canonicalizes
    via --fix/auto_fix; canonical source is never rewritten."""

    DIALECT = """\
def classify(x: i64) -> str
  if x < 0
    return "neg"
  elif x == 0
    return "zero"
  elif x < 10
    return "small"
  else
    return "big"

def main() !IO
  print(classify(0 - 5))
  print(classify(0))
  print(classify(7))
  print(classify(42))
  let n = null
  print(n)
  let t = True
  print(t)
"""

    CANONICAL = """\
fn classify(x: i64) -> str:
  if x < 0:
    ret "neg"
  else if x == 0:
    ret "zero"
  else if x < 10:
    ret "small"
  else:
    ret "big"

fn main() !IO:
  print(classify(0 - 5))
  print(classify(0))
  print(classify(7))
  print(classify(42))
  let n = None
  print(n)
  let t = true
  print(t)
"""

    def test_dialect_runs(self):
        from rift.cli import load_program
        from rift.interp import Machine
        from rift.rir import lower_program
        from rift.runtime import Ctx
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "main.rf"), "w") as fh:
                fh.write(self.DIALECT)
            prog, checker, _f, _r, diags, _fm = load_program(d)
            self.assertEqual(diags, [])
            fns = lower_program(prog, checker)
            m = Machine(prog, fns, Ctx(fuel=10_000_000, seed=0,
                                       deterministic=True,
                                       fs_root=os.getcwd(),
                                       net_allowed=False),
                        enforce_contracts=True)
            m.call("main::main", [])
            self.assertEqual(m.ctx.out,
                             ["neg", "zero", "small", "big", "None",
                              "true"])

    def test_normalize_identity_on_canonical(self):
        from rift.dialect import normalize_for_fix, normalize_source
        src = ("fn f(x: i64) -> str:\n"
               "  ret \"def return null True elif: no\"\n")
        self.assertEqual(normalize_source(src, full=True), src)
        self.assertEqual(normalize_for_fix(self.CANONICAL), self.CANONICAL)
        self.assertEqual(normalize_source(self.CANONICAL), self.CANONICAL)

    def test_full_normalize_shape(self):
        from rift.dialect import normalize_source
        out = normalize_source(self.DIALECT, full=True)
        self.assertNotIn("elif", out)
        self.assertNotIn("return", out)
        self.assertIn("classify(x: i64) -> str:", out)
        self.assertIn("None", out)
        self.assertIn("true", out)

    def test_apply_safe_fixes_gate(self):
        # dialect text missing !IO: the fix gate normalizes, then
        # E201 insertions apply on the normalized text.
        from rift.cli import apply_safe_fixes
        from rift.dialect import parse_source_dialect
        src = "def main()\n  print(1)\n"
        fixed, n = apply_safe_fixes(src, [])
        self.assertGreaterEqual(n, 1)
        self.assertIn("fn main() !IO", fixed)
        parse_source_dialect(fixed, "main", "main.rf")  # parses clean

    def test_nested_elif_chain(self):
        from rift.dialect import parse_source_dialect
        src = ("fn g(x: i64) -> i64:\n"
               "  if x > 0:\n"
               "    if x < 5:\n"
               "      ret 1\n"
               "    elif x < 9:\n"
               "      ret 2\n"
               "    else:\n"
               "      ret 3\n"
               "  ret 0\n")
        parse_source_dialect(src, "main", "main.rf")  # must not raise

    @unittest.skipUnless(os.path.exists(RIFTD_BIN),
                         "rust riftd binary required")
    def test_rust_parity_dialect_check(self):
        import socket
        import time as _time
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "main.rf"), "w") as fh:
                fh.write(self.DIALECT)
            sock = os.path.join(d, "riftd.sock")
            proc = subprocess.Popen([RIFTD_BIN, "daemon", sock, d],
                                    stdout=subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL)
            self.addCleanup(lambda: (proc.terminate(), proc.wait()))
            for _ in range(100):
                if os.path.exists(sock):
                    break
                _time.sleep(0.05)
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(sock)
            s.sendall((json.dumps({"id": 1, "tool": "rift_check",
                                    "arguments": {"target": d}})
                       + "\n").encode())
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
            s.close()
            r = json.loads(buf)["result"]
            self.assertTrue(r["ok"], r)


@unittest.skipUnless(os.path.exists(RIFT_BIN), "native rift binary required (scripts/build-rift.sh)")
class TestRiftCli(unittest.TestCase):
    """v0.4 #1: the single static `rift` binary mirrors the Python
    CLI (run/check/test/equiv/build/fmt/eval) with byte-identical
    agent output, auto-daemonizes `check`, and shares the
    content-addressed native object cache with Python builds."""

    SRC = """\
fn fib(n: u64) -> u64:
  if n < 2:
    ret n
  ret fib(n - 1) + fib(n - 2)

fn inc_v1(x: i64) -> i64:
  ret x + 1

fn inc_bad(x: i64) -> i64:
  ret x + 2

fn absent_v1(x: i64) -> i64:
  if x < 0:
    ret 0 - x
  ret x

fn absent_v2(x: i64) -> i64:
  if x < 0:
    ret 0 - x
  ret x

fn main() !IO:
  print(fib(10))

test "fib(10) == 55":
  assert fib(10) == 55
"""

    def _proj(self, src=None):
        import shutil
        d = tempfile.mkdtemp()
        self.addCleanup(lambda: shutil.rmtree(d, ignore_errors=True))
        with open(os.path.join(d, "main.rf"), "w") as fh:
            fh.write(src or self.SRC)
        return d

    def _rift(self, args, cwd, stdin=None, env=None):
        e = dict(os.environ)
        if env:
            e.update(env)
        return subprocess.run([RIFT_BIN] + args, cwd=cwd, input=stdin,
                              capture_output=True, text=True, timeout=120, env=e)

    def test_run_and_eval(self):
        d = self._proj()
        r = self._rift(["run", d], cwd="/")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout, "55\n")
        r = self._rift(["eval", "1 + 2 * 3"], cwd=d)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout, "7\n")

    def test_check_agent_parity_and_errors(self):
        d = self._proj()
        a = self._rift(["check", "--agent", "--no-daemon", d], cwd="/")
        b = cli(["check", "--agent", d], cwd="/")
        self.assertEqual(a.returncode, 0, a.stderr)
        ja, jb = json.loads(a.stdout), json.loads(b.stdout)
        ja.pop("ms"); jb.pop("ms")
        self.assertEqual(ja, jb)
        # error diagnostics are identical modulo the Rust-only
        # v0.5 battery names (db.*/proc.*/regex.*) that may appear
        # in did-you-mean candidate lists (Python frozen at v0.4)
        bad = self._proj("fn main() !IO:\n  print(nope_fn(1))\n")
        a = self._rift(["check", "--agent", "--no-daemon", bad], cwd="/")
        b = cli(["check", "--agent", bad], cwd="/")
        self.assertEqual(a.returncode, 1)
        ja, jb = json.loads(a.stdout), json.loads(b.stdout)

        def _strip_battery(x):
            if isinstance(x, list):
                return [_strip_battery(v) for v in x
                        if not (isinstance(v, str)
                                and v.split(".", 1)[0] in ("db", "proc", "regex"))]
            if isinstance(x, dict):
                return {k: _strip_battery(v) for k, v in x.items()}
            return x

        self.assertEqual(_strip_battery(ja), jb)

    def test_blame_parity(self):
        d = self._proj("""\
fn helper(x: i64) -> i64:
  if x > 10:
    ret x * 2
  ret x + 1

fn calc(x: i64) -> i64:
  let y = helper(x)
  let z = y + 5
  if z > 20:
    ret z / 0
  ret z

test "calc fails":
  let r = calc(3)
  assert r == 999
""")
        a = self._rift(["test", "--agent", "--blame", d], cwd="/",
                       env={"RIFT_NO_DAEMON": "1"})
        b = cli(["test", "--agent", "--blame", d], cwd="/")
        self.assertEqual(a.returncode, 1)
        self.assertEqual(b.returncode, 1)
        ja = [json.loads(x) for x in a.stdout.splitlines() if x.strip()]
        jb = [json.loads(x) for x in b.stdout.splitlines() if x.strip()]
        ja[-1].pop("ms"); jb[-1].pop("ms")
        self.assertEqual(ja, jb)
        self.assertEqual(ja[0]["blame"][0]["ev"], "call")
        self.assertEqual(ja[0]["blame"][0]["callee"], "main::calc")

    def test_check_auto_daemon_warm(self):
        d = self._proj()
        sock = os.path.join(d, "auto.sock")
        env = {"RIFT_DAEMON_SOCK": sock, "RIFT_DAEMON_IDLE_SECS": "2"}
        r1 = self._rift(["check", "--agent", d], cwd="/", env=env)
        self.assertEqual(r1.returncode, 0, r1.stderr)
        self.assertTrue(os.path.exists(sock), "daemon socket created")
        r2 = self._rift(["check", "--agent", d], cwd="/", env=env)
        self.assertEqual(r2.returncode, 0, r2.stderr)
        j1, j2 = json.loads(r1.stdout), json.loads(r2.stdout)
        self.assertTrue(j1["ok"] and j2["ok"])
        self.assertLess(j2["ms"], j1["ms"],
                        "warm daemon check should beat cold spawn+load")

    def test_test_and_equiv_parity(self):
        d = self._proj()
        r = self._rift(["test", d], cwd="/")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("1/1 passed", r.stdout)
        # Tier-2 proved pair: agent JSON identical to Python CLI
        a = self._rift(["equiv", "--agent", "--prove", d,
                        "absent_v1", "absent_v2"], cwd="/")
        b = cli(["equiv", "--agent", "--prove", d,
                 "absent_v1", "absent_v2"], cwd="/")
        self.assertEqual(a.returncode, 0, a.stderr)
        self.assertEqual(a.stdout, b.stdout)
        # divergent pair exits 1 both engines
        a = self._rift(["equiv", d, "inc_v1", "inc_bad"], cwd="/")
        self.assertEqual(a.returncode, 1)
        self.assertIn("DIVERGENT main::inc_v1 != main::inc_bad at (0)", a.stdout)

    def test_build_native_and_cache(self):
        import shutil
        if not (shutil.which("gcc") or shutil.which("cc")):
            self.skipTest("no C compiler")
        d = self._proj()
        cache = os.path.join(d, "cache")
        env = {"RIFT_CACHE_DIR": cache}
        out = os.path.join(d, "app")
        r = self._rift(["build", d, "-o", out], cwd="/", env=env)
        self.assertEqual(r.returncode, 0, r.stderr)
        run = subprocess.run([out], capture_output=True, text=True, timeout=60)
        self.assertEqual(run.stdout, "55\n")
        objs = [f for f in os.listdir(os.path.join(cache, "native"))
                if f.endswith(".o")]
        self.assertTrue(objs, "content-addressed object cached")
        # second build reuses the cached object (mtime unchanged)
        obj = os.path.join(cache, "native", objs[0])
        mtime = os.path.getmtime(obj)
        import time as _t; _t.sleep(1.05)
        r = self._rift(["build", d, "-o", out], cwd="/", env=env)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(os.path.getmtime(obj), mtime)

    def test_fmt_stdin_and_patch(self):
        r = self._rift(["fmt", "-"], cwd="/",
                       stdin="fn main() !IO:\n  print( 1 )\n")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("print(1)", r.stdout)
        d = self._proj()
        new_fib = "fn fib(n: u64) -> u64:\n  ret n\n"
        r = self._rift(["patch", "main::fib", d, "--from", "-"],
                       cwd="/", stdin=new_fib)
        self.assertEqual(r.returncode, 0, r.stderr)
        r = self._rift(["run", d], cwd="/")
        self.assertEqual(r.stdout, "10\n")

    def test_tools_and_mcp_schema_parity(self):
        # Option C: the formerly Python-only (E095) surfaces are
        # native now and byte-identical to the Python CLI.
        d = self._proj('@tool\npub fn add(a: u64, b: u64) -> u64:\n'
                       '  ret a + b\n\n'
                       '@tool\npub fn neg(x: i64) -> i64:\n  req x != 0\n'
                       '  ret -x\n')
        for args in (["tools"], ["tools", "--format", "openai"],
                     ["tools", "--format", "anthropic"],
                     ["tools", "--format", "jsonschema"],
                     ["mcp", "--schema"]):
            a = self._rift(args + [d], cwd="/")
            b = cli(args + [d], cwd="/")
            self.assertEqual(a.returncode, 0, a.stderr + b.stderr)
            self.assertEqual(a.stdout, b.stdout, args)
            self.assertEqual(a.stderr, b.stderr, args)

    def test_mcp_stdio_parity(self):
        d = self._proj('@tool\npub fn add(a: u64, b: u64) -> u64:\n'
                       '  ret a + b\n\n'
                       '@tool\npub fn neg(x: i64) -> i64:\n  req x != 0\n'
                       '  ret -x\n')
        reqs = "\n".join([
            '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}',
            '{"jsonrpc":"2.0","id":2,"method":"ping"}',
            '{"jsonrpc":"2.0","id":3,"method":"tools/list"}',
            '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":40}}}',
            '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"neg","arguments":{"x":0}}}',
            '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"nope","arguments":{}}}',
            '{"jsonrpc":"2.0","id":7,"method":"bogus"}',
            '{"jsonrpc":"2.0","method":"bogus"}',
        ]) + "\n"
        a = self._rift(["mcp", d], cwd="/", stdin=reqs)
        b = cli(["mcp", d], cwd="/", stdin=reqs)
        self.assertEqual(a.returncode, 0, a.stderr)
        # v0.5.x: Rust binary reports its release version; Python frozen at 0.4.0
        self.assertEqual(a.stdout.replace('"0.5.1"', '"0.4.0"'), b.stdout)

    def test_bindgen_import_migrate_parity(self):
        d = self._proj()
        with open(os.path.join(d, "x.h"), "w") as fh:
            fh.write("double cos(double x);\nchar *strdup(const char *s);\n"
                     "int printf_like(const char *fmt, ...);\n")
        a = self._rift(["bindgen", "x.h"], cwd=d)
        b = cli(["bindgen", "x.h"], cwd=d)
        self.assertEqual(a.returncode, 0, a.stderr)
        self.assertEqual(a.stdout, b.stdout)
        with open(os.path.join(d, "s.py"), "w") as fh:
            fh.write('def total(prices: list, t: float) -> float:\n'
                     '    s = 0.0\n    for p in prices:\n'
                     '        if p > t:\n            s = s + p\n'
                     '    return s\n')
        a = self._rift(["import-py", "s.py"], cwd=d)
        b = cli(["import-py", "s.py"], cwd=d)
        self.assertEqual(a.returncode, 0, a.stderr)
        self.assertEqual(a.stdout, b.stdout)
        with open(os.path.join(d, "s.ts"), "w") as fh:
            fh.write('function add(a: number, b: number): number {\n'
                     '  return a + b;\n}\n')
        a = self._rift(["import-ts", "s.ts"], cwd=d)
        b = cli(["import-ts", "s.ts"], cwd=d)
        self.assertEqual(a.returncode, 0, a.stderr)
        self.assertEqual(a.stdout, b.stdout)
        with open(os.path.join(d, "old.rf"), "w") as fh:
            fh.write('fn main() !IO:\n  println("hi")\n')
        a = self._rift(["migrate", "."], cwd=d)
        b = cli(["migrate", "."], cwd=d)
        self.assertEqual(a.returncode, 0, a.stderr)
        self.assertEqual(a.stdout, b.stdout)

    def test_build_zipapp_runs(self):
        d = self._proj('fn main() !IO:\n  print("zip-ok")\n')
        out = os.path.join(d, "app")
        r = self._rift(["build", d, "-o", out, "--zipapp"], cwd="/")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("zipapp", r.stdout)
        run = subprocess.run([out], cwd=d, capture_output=True, text=True,
                             timeout=60)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stdout, "zip-ok\n")

    def test_check_daemon_file_target_and_parse_rows(self):
        # The check auto-daemon must (a) render load-failure rows as
        # diagnostics (not an E000 repr blob) and (b) honor a file
        # target as just that file, like the in-process Python path.
        d = self._proj('fn main() !IO:\n  print(1)\n')
        with open(os.path.join(d, "broken.rf"), "w") as fh:
            fh.write('fn broken(:\n')
        r = self._rift(["check", os.path.join(d, "main.rf")], cwd="/")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        r = self._rift(["check", d], cwd="/")
        self.assertEqual(r.returncode, 1)
        self.assertIn("E010", r.stderr)
        self.assertNotIn("E000 ([", r.stderr)
        b = cli(["check", d], cwd="/")
        self.assertEqual(b.returncode, 1)
        self.assertEqual(r.stderr, b.stderr)



class TestDevMcp(unittest.TestCase):
    """rift dev-mcp: coding tools over MCP stdio for any agent harness."""

    SRC = """\
fn add(a: u64, b: u64) -> u64:
  ret a + b

fn main() !IO:
  print(add(1, 2))

test "add works":
  assert add(1, 2) == 3
"""

    def test_dev_mcp_session(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            with open(path, "w") as fh:
                fh.write(self.SRC)
            proc = subprocess.Popen(
                [sys.executable, LAUNCHER, "dev-mcp", d],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

            def rpc(obj):
                proc.stdin.write(json.dumps(obj) + "\n")
                proc.stdin.flush()
                return json.loads(proc.stdout.readline())

            def call(name, args, i):
                r = rpc({"jsonrpc": "2.0", "id": i, "method": "tools/call",
                         "params": {"name": name, "arguments": args}})
                return r["result"]

            try:
                init = rpc({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                            "params": {}})
                self.assertEqual(init["result"]["serverInfo"]["name"], "rift-dev-mcp")
                tools = rpc({"jsonrpc": "2.0", "id": 2,
                             "method": "tools/list"})["result"]["tools"]
                self.assertEqual([t["name"] for t in tools],
                                 ["rift_map", "rift_impact", "rift_slice",
                                  "rift_patch", "rift_tx", "rift_equiv",
                                  "rift_check", "rift_mutate",
                                  "rift_test"])
                r = call("rift_map", {}, 3)
                self.assertIn("fn add(a: u64, b: u64)", r["content"][0]["text"])
                r = call("rift_slice", {"symbol": "add"}, 4)
                self.assertIn("ret a + b", r["content"][0]["text"])
                r = call("rift_check", {}, 5)
                self.assertTrue(r["structuredContent"]["ok"])
                # bad patch: rejected in memory, file untouched
                r = call("rift_patch", {"symbol": "add", "replacement":
                                        "fn add(a: u64, b: u64) -> u64:\n  ret a + \"x\"\n"}, 6)
                sc = r["structuredContent"]
                self.assertFalse(sc["ok"])
                self.assertEqual(sc["diagnostics"][0]["id"], "E101")
                with open(path) as fh:
                    self.assertIn("ret a + b", fh.read())
                # type-clean but wrong patch lands; test tool reports it
                r = call("rift_patch", {"symbol": "add", "replacement":
                                        "fn add(a: u64, b: u64) -> u64:\n  ret a + b + 100\n"}, 7)
                self.assertTrue(r["structuredContent"]["ok"])
                r = call("rift_test", {}, 8)
                sc = r["structuredContent"]
                self.assertFalse(sc["ok"])
                self.assertEqual(sc["failures"][0]["id"], "E170")
            finally:
                proc.stdin.close()
                proc.wait(timeout=10)
            self.assertEqual(proc.returncode, 0)

    def test_prop_req_parses_filters_and_formats(self):
        src = """\
fn first_plus(xs: [u64]) -> u64:
  req xs.len() > 0
  ret xs[0] + 1

prop "first plus"(x: u64):
  req x < 100
  assert first_plus([x]) == x + 1
"""
        _p, _c, diags = compile_src(src)
        self.assertEqual([d.id for d in diags], [])
        self.assertEqual(format_source(src, "main"), src)
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "app.rf"), "w") as fh:
                fh.write(src)
            r = cli(["test", "app.rf"], cwd=d)
            self.assertEqual(r.returncode, 0, r.stderr + r.stdout)



def _solver_or_skip(case):
    from rift.prove import solver_available
    if not solver_available():
        case.skipTest("no SMT solver (z3 binary or python z3 package)")


def _prove_entry(src, suffix):
    from rift.prove import prove_program
    prog, _chk, _diags = compile_src(src)
    for entry in prove_program(prog, only_marked=True):
        if entry["symbol"].endswith(suffix):
            return entry
    raise AssertionError(f"no prove entry for {suffix}")


class TestOldSnapshots(unittest.TestCase):
    """old(x): pre-call snapshots, shallow-copied, ens-only (E168)."""

    def test_old_len_survives_body_mutation(self):
        src = """\
fn grow(xs: [u64], v: u64) -> u64:
  req xs.len() < 10
  ens res == old(xs).len() + 1
  xs.push(v)
  ret xs.len()

fn main() !IO:
  mut ys = [1, 2]
  print(grow(ys, 9))
  print(ys.len())
"""
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "app.rf"), "w") as fh:
                fh.write(src)
            r = cli(["run", "app.rf"], cwd=d)
            self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
            self.assertEqual(r.stdout, "3\n3\n")  # ens held; caller list mutated

    def test_old_general_expr(self):
        src = """\
fn bump(x: u64) -> u64:
  req x < 100
  ens res == old(x + 1) + 1
  ret x + 2
"""
        _p, _c, diags = compile_src(src)
        self.assertEqual([d.id for d in diags], [])
        m, _prog, _fns = machine_for(src)
        self.assertEqual(m.call_checked("main::bump", [5]), 7)

    def test_old_outside_ens_e168(self):
        for src in (
            "fn f(x: u64) -> u64:\n  req old(x) > 0\n  ret x\n",
            "fn f(x: u64) -> u64:\n  ret old(x)\n",
            "fn f(x: u64) -> u64:\n  ens res == old(old(x))\n  ret x\n",
        ):
            _p, _c, diags = compile_src(src)
            self.assertIn("E168", [d.id for d in diags], src)


class TestTier2Prove(unittest.TestCase):
    """Tier-2 SMT: lens/slice axioms, @verify(bv), E230/E232."""

    def test_lia_ens_proved(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@verify
fn window(xs: [u64], lo: u64, hi: u64) -> [u64]:
  req lo <= hi
  req hi <= xs.len()
  ens res.len() == hi - lo
  ret xs.slice(lo, hi)
""", "::window")
        self.assertEqual(e["status"], "proved", e["detail"])
        self.assertEqual(e["mode"], "int")

    def test_lia_ens_refuted_counterexample(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@verify
fn window(xs: [u64], lo: u64, hi: u64) -> [u64]:
  req hi <= xs.len()
  ens res.len() == hi - lo
  ret xs.slice(lo, hi)
""", "::window")
        self.assertEqual(e["status"], "refuted")
        ce = [o for o in e["detail"] if o["kind"] == "ens"][0]["counterexample"]
        self.assertIn("xs_len", ce)
        self.assertGreater(ce["lo"], ce["hi"])  # the only way the ens can fail

    def test_bounds_obligation_refuted(self):
        _solver_or_skip(self)
        # Tier-0 also flags this (E112); prove_program is exercised
        # directly, as `check --prove` gates on Tier-0-clean programs.
        e = _prove_entry("""\
@verify
fn get2(xs: [u64]) -> u64:
  ens res >= 0
  ret xs[2]
""", "::get2")
        bounds = [o for o in e["detail"] if o["kind"] == "bounds"]
        self.assertTrue(bounds)
        self.assertEqual(bounds[0]["status"], "refuted")
        self.assertIn("xs_len", bounds[0]["counterexample"])

    def test_bv_overflow_proved_and_refuted(self):
        _solver_or_skip(self)
        good = _prove_entry("""\
@verify(bv)
fn addc(a: u64, b: u64) -> u64:
  req a <= 100
  req b <= 100
  ens res <= 200
  ret a + b
""", "::addc")
        self.assertEqual(good["status"], "proved", good["detail"])
        self.assertEqual(good["mode"], "bv")
        bad = _prove_entry("""\
@verify(bv)
fn addc(a: u64, b: u64) -> u64:
  ens res >= a
  ret a + b
""", "::addc")
        self.assertEqual(bad["status"], "refuted")
        ovf = [o for o in bad["detail"] if o["kind"] == "overflow"][0]
        ce = ovf["counterexample"]
        self.assertGreaterEqual(ce["a"] + ce["b"], 1 << 64)

    def test_bv_sdiv_intmin_counterexample(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@verify(bv)
fn sdiv(a: i64, b: i64) -> i64:
  req b != 0
  ens res == a / b
  ret a / b
""", "::sdiv")
        ovf = [o for o in e["detail"] if o["kind"] == "overflow"]
        self.assertEqual(len(ovf), 1)
        self.assertEqual(ovf[0]["counterexample"],
                         {"a": -9223372036854775808, "b": -1})

    def test_bv_signed_overflow_not_e232(self):
        # Regression: the signed bv overflow goal compared a 64-bit
        # extract against a 128-bit sign_extend (ill-sorted SMT-LIB),
        # which parse-failed into E232 for every signed +/-/*.
        _solver_or_skip(self)
        guarded = _prove_entry("""\
@verify(bv)
fn neg(x: i64) -> i64:
  req x <= 0
  req x != -9223372036854775807 - 1
  ens res >= 0
  ret 0 - x
""", "::neg")
        self.assertEqual(guarded["status"], "proved", guarded["detail"])
        exposed = _prove_entry("""\
@verify(bv)
fn neg(x: i64) -> i64:
  req x <= 0
  ens res >= 0
  ret 0 - x
""", "::neg")
        self.assertEqual(exposed["status"], "refuted")
        ovf = [o for o in exposed["detail"] if o["kind"] == "overflow"][0]
        self.assertEqual(ovf["status"], "refuted")
        self.assertEqual(ovf["counterexample"]["x"], -9223372036854775808)

    def test_bv_signed_add_mul_overflow_refuted(self):
        _solver_or_skip(self)
        add = _prove_entry("""\
@verify(bv)
fn dbl(x: i64) -> i64:
  req x >= 0
  ens res >= 0
  ret x + x
""", "::dbl")
        ovf = [o for o in add["detail"] if o["kind"] == "overflow"][0]
        self.assertEqual(ovf["status"], "refuted")
        self.assertEqual(ovf["counterexample"]["x"], 4611686018427387904)
        mul = _prove_entry("""\
@verify(bv)
fn dbl2(x: i64) -> i64:
  req x >= 0
  ens res >= 0
  ret x * 2
""", "::dbl2")
        ovf = [o for o in mul["detail"] if o["kind"] == "overflow"][0]
        self.assertEqual(ovf["status"], "refuted")
        self.assertEqual(ovf["counterexample"]["x"], 4611686018427387904)

    def test_old_len_and_pop_axioms_proved(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@verify
fn grow(xs: [u64], v: u64) -> u64:
  req xs.len() < 10
  ens res == old(xs).len() + 1
  xs.push(v)
  ret xs.len()
""", "::grow")
        self.assertEqual(e["status"], "proved", e["detail"])
        e = _prove_entry("""\
@verify
fn popit(xs: [u64]) -> u64:
  req xs.len() > 0
  ens res == old(xs).len() - 1
  xs.pop()
  ret xs.len()
""", "::popit")
        self.assertEqual(e["status"], "proved", e["detail"])
        e = _prove_entry("""\
@verify
fn shrink(xs: [u64]) -> u64:
  req xs.len() > 0
  ens res == old(xs).len() - 1
  let y = xs.pop()
  ret xs.len()
""", "::shrink")
        self.assertEqual(e["status"], "proved", e["detail"])

    def test_branch_and_early_ret_proved(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@verify
fn sign(x: i64) -> i64:
  req x >= -100
  req x <= 100
  ens res >= 0
  if x < 0:
    ret -x
  ret x
""", "::sign")
        self.assertEqual(e["status"], "proved", e["detail"])

    def test_divzero_refuted(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@verify
fn zerodiv(a: u64, b: u64) -> u64:
  ens res == a / b
  ret a / b
""", "::zerodiv")
        dz = [o for o in e["detail"] if o["kind"] == "divzero"][0]
        self.assertEqual(dz["status"], "refuted")
        self.assertEqual(dz["counterexample"]["b"], 0)

    def test_model_value_parsing(self):
        from rift.prove import _model_pairs, _parse_smt_value
        text = """(model
  (define-fun a () Int (- 5))
  (define-fun b () (_ BitVec 64) #x0000000000000007)
  (define-fun c () (_ BitVec 64) (_ bv3 64))
  (define-fun d () Int 42)
)"""
        pairs = _model_pairs(text)
        self.assertEqual(_parse_smt_value(pairs["a"]), -5)
        self.assertEqual(_parse_smt_value(pairs["b"]), 7)
        self.assertEqual(_parse_smt_value(pairs["c"]), 3)
        self.assertEqual(_parse_smt_value(pairs["d"]), 42)

    def test_cli_prove_e230(self):
        _solver_or_skip(self)
        src = """\
@verify
fn window(xs: [u64], lo: u64, hi: u64) -> [u64]:
  req hi <= xs.len()
  ens res.len() == hi - lo
  ret xs.slice(lo, hi)
"""
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "app.rf"), "w") as fh:
                fh.write(src)
            r = cli(["check", "app.rf", "--prove", "--agent"], cwd=d)
            self.assertEqual(r.returncode, 1)
            rows = [json.loads(x) for x in r.stdout.splitlines() if x.startswith("{")]
            diags = [x for x in rows if x.get("id") == "E230"]
            self.assertEqual(len(diags), 1)
            self.assertGreater(diags[0]["counterexample"]["lo"],
                               diags[0]["counterexample"]["hi"])



class TestDevMcpV2(unittest.TestCase):
    """dev-mcp upgrades: verify_mode test/prove, include_slice, freshness."""

    SRC = """\
fn add(a: u64, b: u64) -> u64:
  ret a + b

test "add works":
  assert add(1, 2) == 3
"""

    def _dev(self, d):
        from rift.devmcp import DevMcp
        with open(os.path.join(d, "app.rf"), "w") as fh:
            fh.write(self.SRC)
        return DevMcp(d)

    def test_patch_test_mode_and_slice_on_tier0_failure(self):
        with tempfile.TemporaryDirectory() as d:
            dev = self._dev(d)
            # Tier-0 failure: slice of the on-disk symbol rides along,
            # and the rejected text does not poison the cached store.
            r = dev.call("rift_patch", {
                "symbol": "add", "target": d, "include_slice": True,
                "replacement": "fn add(a: u64, b: u64) -> u64:\n  ret a + \"x\"\n"})
            self.assertFalse(r["ok"])
            self.assertEqual(r["diagnostics"][0]["id"], "E101")
            self.assertIn("ret a + b", r["slice"])
            self.assertIn("fn add(a: u64, b: u64)", dev.call("rift_map", {"target": d}))
            # test mode: clean-but-wrong patch applies, tests fail in-call
            r = dev.call("rift_patch", {
                "symbol": "add", "target": d, "verify_mode": "test",
                "include_slice": True,
                "replacement": "fn add(a: u64, b: u64) -> u64:\n  ret a + b + 100\n"})
            self.assertFalse(r["ok"])
            self.assertTrue(r["applied"])
            self.assertFalse(r["test"]["ok"])
            self.assertIn("+ 100", r["slice"])
            # correct patch passes check+test in one call
            r = dev.call("rift_patch", {
                "symbol": "add", "target": d, "verify_mode": "test",
                "replacement": "fn add(a: u64, b: u64) -> u64:\n  ret a + b\n"})
            self.assertTrue(r["ok"])
            self.assertTrue(r["test"]["ok"])

    def test_external_edit_freshness(self):
        import time
        with tempfile.TemporaryDirectory() as d:
            dev = self._dev(d)
            self.assertIn("ret a + b\n", dev.call("rift_slice", {"symbol": "add", "target": d}))
            time.sleep(0.02)
            with open(os.path.join(d, "app.rf"), "w") as fh:
                fh.write(self.SRC.replace("ret a + b", "ret a + b + 5"))
            sl = dev.call("rift_slice", {"symbol": "add", "target": d})
            self.assertIn("+ 5", sl)

    def test_patch_prove_mode_e230(self):
        from rift.prove import solver_available
        if not solver_available():
            self.skipTest("no SMT solver")
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "sat.rf"), "w") as fh:
                fh.write("""\
@verify(bv)
fn sat_add(a: u64, b: u64) -> u64:
  ens res >= a
  ret a + b
""")
            from rift.devmcp import DevMcp
            dev = DevMcp(d)
            r = dev.call("rift_patch", {
                "symbol": "sat_add", "target": d, "verify_mode": "prove",
                "replacement": """\
@verify(bv)
fn sat_add(a: u64, b: u64) -> u64:
  req a <= 9223372036854775807
  req b <= 9223372036854775807
  ens res >= a
  if a > 9223372036854775807 - b:
    ret 9223372036854775807
  ret a + b
"""})
            self.assertTrue(r["ok"], r)
            self.assertEqual(r["prove"]["status"], "proved")
            r = dev.call("rift_patch", {
                "symbol": "sat_add", "target": d, "verify_mode": "prove",
                "replacement": """\
@verify(bv)
fn sat_add(a: u64, b: u64) -> u64:
  req a <= 100
  ens res >= a
  ret a + b
"""})
            self.assertFalse(r["ok"])
            ids = [x["id"] for x in r["prove"]["detail"]]
            self.assertIn("E230", ids)
            ovf = [x for x in r["prove"]["detail"] if x["kind"] == "overflow"][0]
            self.assertGreaterEqual(
                ovf["counterexample"]["a"] + ovf["counterexample"]["b"], 1 << 64)

    def test_daemon_socket_roundtrip(self):
        import threading
        import time as _time
        from rift.devmcp import daemon_call, serve_daemon
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "app.rf"), "w") as fh:
                fh.write(self.SRC)
            sock = os.path.join(d, "riftd.sock")
            th = threading.Thread(target=serve_daemon, args=(sock, d), daemon=True)
            th.start()
            for _ in range(100):
                if os.path.exists(sock):
                    break
                _time.sleep(0.05)
            r = daemon_call(sock, "rift_patch", {
                "symbol": "add", "verify_mode": "test", "target": d,
                "replacement": "fn add(a: u64, b: u64) -> u64:\n  ret a + b + 100\n"})
            self.assertFalse(r["ok"])
            self.assertFalse(r["test"]["ok"])
            r = daemon_call(sock, "rift_patch", {
                "symbol": "add", "verify_mode": "test", "target": d,
                "replacement": "fn add(a: u64, b: u64) -> u64:\n  ret a + b\n"})
            self.assertTrue(r["ok"])

    def test_check_include_slice(self):
        with tempfile.TemporaryDirectory() as d:
            dev = self._dev(d)
            with open(os.path.join(d, "app.rf"), "w") as fh:
                fh.write(self.SRC.replace("ret a + b", "ret a + \"x\""))
            r = dev.call("rift_check", {"target": d, "symbol": "add",
                                        "include_slice": True})
            self.assertFalse(r["ok"])
            self.assertIn("ret a", r["slice"])



class TestMapScopeImpact(unittest.TestCase):
    """Scoped map (modules/query/module) + rift_impact call graph."""

    PROJ = {
        "ledger.rf": """\
fn debit(cents: u64, amt: u64) -> u64:
  if amt <= cents:
    ret cents - amt
  ret cents

fn apply_twice(cents: u64) -> u64:
  ret debit(debit(cents, 10), 5)

test "debit works":
  assert debit(100, 40) == 60
""",
        "api.rf": """\
fn charge(cents: u64) -> u64:
  ret apply_twice(cents)
""",
    }

    def _proj(self, d):
        for name, src in self.PROJ.items():
            with open(os.path.join(d, name), "w") as fh:
                fh.write(src)
        from rift.devmcp import DevMcp
        return DevMcp(d)

    def test_map_scoping(self):
        with tempfile.TemporaryDirectory() as d:
            dev = self._proj(d)
            mods = dev.call("rift_map", {"target": d, "level": "modules"})
            self.assertEqual(mods, "# mod api: 1 fns, 0 types\n# mod ledger: 3 fns, 0 types")
            one = dev.call("rift_map", {"target": d, "module": "ledger"})
            self.assertIn("fn debit", one)
            self.assertNotIn("charge", one)
            q = dev.call("rift_map", {"target": d, "query": "DEBIT"})
            self.assertIn("fn debit", q)
            self.assertIn('test "debit works"', q)
            self.assertNotIn("apply_twice", q)
            full = dev.call("rift_map", {"target": d})
            self.assertIn("# mod api", full)

    def test_impact(self):
        with tempfile.TemporaryDirectory() as d:
            dev = self._proj(d)
            r = dev.call("rift_impact", {"target": d, "symbol": "debit"})
            self.assertEqual(r["symbol"], "ledger::debit")
            self.assertEqual(r["direct"],
                             ["ledger::apply_twice", "ledger::test_debit_works"])
            self.assertEqual(r["transitive"], ["api::charge"])
            self.assertEqual(r["affected_tests"], ["ledger::test_debit_works"])
            r = dev.call("rift_impact", {"target": d, "symbol": "ledger::debit"})
            self.assertEqual(r["symbol"], "ledger::debit")
            r = dev.call("rift_impact", {"target": d, "symbol": "charge"})
            self.assertEqual(r["direct"], [])
            r = dev.call("rift_impact", {"target": d, "symbol": "nope"})
            self.assertEqual(r["id"], "E091")

    def test_cli_map_and_impact(self):
        with tempfile.TemporaryDirectory() as d:
            self._proj(d)
            r = cli(["map", ".", "--level", "modules"], cwd=d)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("# mod ledger: 3 fns, 0 types", r.stdout)
            r = cli(["impact", "debit", ".", "--agent"], cwd=d)
            self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
            obj = json.loads(r.stdout.strip().splitlines()[-1])
            self.assertEqual(obj["affected_tests"], ["ledger::test_debit_works"])


class TestUtf8ByteOffsets(unittest.TestCase):
    """All spans/fix offsets are UTF-8 byte offsets (Rust-port parity)."""

    def test_fix_offset_is_byte_offset(self):
        src = "# café ☃☃☃\nfn load(p: str) -> str:\n  ret fs.read(p)!\n"
        _p, _c, diags = compile_src(src)
        d201 = [d for d in diags if d.id == "E201"]
        self.assertTrue(d201)
        fix = json.loads(d201[0].to_agent("app.rf"))["fix"]
        b = src.encode("utf-8")
        off = fix["offset"]
        # insertion point is a byte offset: the byte there is the ':'
        # of the fn header (inserting " !FS" before it yields !FS effect)
        self.assertEqual(b[off:off + 1], b":")
        applied = (b[:off] + fix["ins"].encode() + b[off:]).decode()
        self.assertIn("-> str !FS:", applied)

    def test_patch_splice_with_unicode(self):
        src = ("# ünïcode ☃ comment\n"
               "fn greet() -> str:\n"
               "  ret \"héllo ☃\"\n\n"
               "fn main() !IO:\n"
               "  print(greet())\n")
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(src)
            from rift.devmcp import DevMcp
            dev = DevMcp(d)
            r = dev.call("rift_patch", {
                "symbol": "greet", "target": d,
                "replacement": "fn greet() -> str:\n  ret \"salut ☃☃\"\n"})
            self.assertTrue(r["ok"], r)
            out = cli(["run", "app.rf"], cwd=d)
            self.assertEqual(out.stdout, "salut ☃☃\n")
            sl = dev.call("rift_slice", {"symbol": "greet", "target": d})
            self.assertIn("salut ☃☃", sl)


class TestExternFFI(unittest.TestCase):
    """extern fn FFI: Tier-0 gate (E201/E210/E101), interp E904, mock
    dispatch, fmt round-trip, CLI E095 guards."""

    def test_missing_unsafe_e201_with_fix(self):
        _p, _c, diags = compile_src("extern fn cos(x: f64) -> f64\n")
        e201 = [d for d in diags if d.id == "E201"]
        self.assertEqual(len(e201), 1)
        agent = json.loads(e201[0].to_agent("t.rf"))
        self.assertEqual(agent["fix"]["ins"], " !Unsafe")

    def test_secret_param_e210(self):
        _p, _c, diags = compile_src(
            "extern fn leak(@secret k: str) -> str !Unsafe\n")
        self.assertIn("E210", [d.id for d in diags])

    def test_unmarshallable_types_e101(self):
        _p, _c, diags = compile_src(
            "extern fn f(xs: [u64]) -> u64 !Unsafe\n")
        self.assertIn("E101", [d.id for d in diags])
        _p, _c, diags = compile_src(
            "extern fn g(s: str?) -> u64 !Unsafe\n")
        self.assertIn("E101", [d.id for d in diags])
        _p, _c, diags = compile_src(
            "extern fn h() -> i64? !Unsafe\n")
        self.assertIn("E101", [d.id for d in diags])

    def test_interp_e904_unmocked(self):
        src = ("extern fn cos(x: f64) -> f64 !Unsafe\n\n"
               "fn main() !IO,Unsafe:\n  print(cos(0.0))\n")
        with tempfile.TemporaryDirectory() as td:
            path = os.path.join(td, "app.rf")
            with open(path, "w") as fh:
                fh.write(src)
            p = cli(["run", path], cwd=td)
            self.assertEqual(p.returncode, 1)
            self.assertIn("E904", p.stderr)

    def test_mock_dispatch_in_tests(self):
        src = ("extern fn cos(x: f64) -> f64 !Unsafe\n\n"
               'test "mocked cos":\n'
               '  with Unsafe.mock({"cos": |x: f64| 42.0}):\n'
               "    assert cos(0.0) == 42.0\n")
        with tempfile.TemporaryDirectory() as td:
            path = os.path.join(td, "app.rf")
            with open(path, "w") as fh:
                fh.write(src)
            p = cli(["test", path], cwd=td)
            self.assertEqual(p.returncode, 0, p.stderr + p.stdout)

    def test_fmt_roundtrip_and_sym_forms(self):
        canon = ('@sym(my_cos)\n'
                 'extern fn cos(x: f64) -> f64 !Unsafe\n\n'
                 'fn main() !IO,Unsafe:\n  print(cos(0.0))\n')
        self.assertEqual(format_source(canon), canon)
        # quoted form parses to the same symbol
        quoted = canon.replace("@sym(my_cos)", '@sym("my_cos")')
        _p, _c, diags = compile_src(quoted)
        self.assertEqual([d.id for d in diags], [])

    def test_threaded_wasm_e095_cli(self):
        src = ("fn inc(m: Mutex[u64, @lvl(1)]) -> u64:\n"
               "  m.lock()\n  m.set(m.get() + 1)\n  m.unlock()\n"
               "  ret m.get()\n\n"
               "fn main() !IO:\n"
               "  mut m: Mutex[u64, @lvl(1)] = Mutex(0)\n"
               "  let rs = par [inc(m), inc(m)]\n  print(rs)\n")
        with tempfile.TemporaryDirectory() as td:
            path = os.path.join(td, "app.rf")
            with open(path, "w") as fh:
                fh.write(src)
            p = cli(["build", path, "-o", os.path.join(td, "x"),
                     "--threaded", "--wasm", "--agent"], cwd=td)
            self.assertEqual(p.returncode, 1)
            self.assertEqual(json.loads(p.stdout.strip())["id"], "E095")

    def test_threaded_record_replay_e095_cli(self):
        src = "fn main() !IO:\n  print(1)\n"
        with tempfile.TemporaryDirectory() as td:
            path = os.path.join(td, "app.rf")
            with open(path, "w") as fh:
                fh.write(src)
            for cmd in ("record", "replay"):
                p = cli([cmd, path, "--threaded", "--agent"], cwd=td)
                self.assertEqual(p.returncode, 1, cmd)
                self.assertEqual(json.loads(p.stdout.strip())["id"],
                                 "E095", cmd)


class TestBindgen(unittest.TestCase):
    """rift bindgen: C prototypes -> extern fn decls; unsupported
    constructs become TODO comments, never guessed signatures."""

    SAMPLE = """
typedef struct sqlite3 sqlite3;
typedef unsigned long long myflags;
double cos(double x);
char *strdup(const char *s);
int sqlite3_open(const char *filename, sqlite3 **ppDb);
int sqlite3_exec(sqlite3 *db, const char *sql, int (*cb)(void*,int,char**,char**), void *arg, char **errmsg);
const char *sqlite3_errmsg(sqlite3 *db);
myflags get_flags(void);
int printf_like(const char *fmt, ...);
int point_sum(struct Point p);
void cleanup(void *ptr);
unsigned char *raw_bytes(const unsigned char *in, size_t len);
"""

    def test_mapping_and_todos(self):
        from rift.bindgen import bindgen_header
        out = bindgen_header(self.SAMPLE, "sample.h")
        self.assertIn("extern fn cos(x: f64) -> f64 !Unsafe", out)
        self.assertIn("extern fn strdup(s: str) -> str !Unsafe", out)
        self.assertIn("extern fn sqlite3_open(filename: str, ppDb: Ptr) -> i32 !Unsafe", out)
        self.assertIn("extern fn sqlite3_errmsg(db: Ptr) -> str !Unsafe", out)
        self.assertIn("extern fn get_flags() -> u64 !Unsafe", out)
        self.assertIn("extern fn cleanup(ptr: Ptr) !Unsafe", out)
        self.assertIn("extern fn raw_bytes(in_: Ptr, len: u64) -> Ptr !Unsafe", out)
        # unsupported: fn-pointer param, varargs, struct-by-value
        self.assertIn("sqlite3_exec skipped", out)
        self.assertIn("printf_like skipped", out)
        self.assertIn("point_sum skipped", out)
        # and the generated bindings pass Tier-0 cleanly
        _p, _c, diags = compile_src(out)
        self.assertEqual([d.id for d in diags], [])

    def test_cli_bindgen(self):
        with tempfile.TemporaryDirectory() as td:
            hpath = os.path.join(td, "x.h")
            with open(hpath, "w") as fh:
                fh.write("double cos(double x);\n")
            p = cli(["bindgen", hpath], cwd=td)
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertIn("extern fn cos(x: f64) -> f64 !Unsafe", p.stdout)


class TestGoldenOracle(unittest.TestCase):
    """tests/golden/corpus.json is the Track-2 differential oracle:
    fmt text, byte-span tokens, BLAKE2b-16 hashes, ast_projection,
    NDJSON diagnostics. Fails when the committed golden goes stale."""

    def test_golden_corpus_fresh(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location(
            "export_golden", os.path.join(ROOT, "tests", "export_golden.py"))
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        with open(mod.GOLDEN_PATH, encoding="utf-8") as fh:
            self.assertEqual(fh.read(), mod.render())


class TestTotalTermination(unittest.TestCase):
    """@total(dec x): Tier-2 termination obligations (E221)."""

    def test_countdown_proved(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@total(dec n)
fn countdown(n: u64) -> u64:
  if n == 0:
    ret 0
  ret countdown(n - 1)
""", "::countdown")
        self.assertEqual(e["total"], "proved", e["detail"])
        self.assertEqual(e["status"], "proved", e["detail"])

    def test_growing_recursion_refuted(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@total(dec n)
fn grow(n: u64) -> u64:
  if n == 0:
    ret 0
  ret grow(n + 1)
""", "::grow")
        self.assertEqual(e["total"], "refuted", e["detail"])
        term = [o for o in e["detail"] if o["kind"] == "termination"]
        self.assertTrue(term and term[0]["status"] == "refuted")
        self.assertIn("n", term[0].get("counterexample", {}))

    def test_missing_dec_e220(self):
        e = _prove_entry("""\
@total
fn f(n: u64) -> u64:
  ret n
""", "::f")
        self.assertTrue(any("E220" in i for i in e["issues"]), e["issues"])
        self.assertEqual(e["status"], "failed")

    def test_ascending_counter_loop_proved(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@total(dec i)
fn count(n: u64) -> u64:
  mut i: u64 = 0
  mut s: u64 = 0
  while i < n:
    i = i + 1
    s = s + 1
  ret s
""", "::count")
        self.assertEqual(e["total"], "proved", e["detail"])

    def test_no_progress_loop_not_proved(self):
        _solver_or_skip(self)
        e = _prove_entry("""\
@total(dec i)
fn spin(n: u64) -> u64:
  mut i: u64 = 0
  while i < n:
    i = i
  ret i
""", "::spin")
        self.assertNotEqual(e["total"], "proved", e["detail"])


class TestMutate(unittest.TestCase):
    """rift mutate: surviving mutants expose untested boundaries."""

    SRC = """\
fn grade(x: i64) -> str:
  if x >= 50:
    ret "pass"
  ret "fail"

test "grade at boundary passes":
  assert grade(50) == "pass"
"""

    def test_surviving_boundary_mutant_reported(self):
        from rift.mutate import run_mutation
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            with open(path, "w") as fh:
                fh.write(self.SRC)
            r = run_mutation(path, "grade", max_mutants=20)
        self.assertEqual(r["symbol"], "app::grade")
        ops = [(s["orig"], s["mut"]) for s in r["survived"]]
        # 50 -> 49 survives: no test pins the fail side of the boundary.
        self.assertIn(("50", "49"), ops)
        # >= -> > is killed by the boundary test itself.
        self.assertNotIn((">=", ">"), ops)
        self.assertGreater(r["killed"], 0)

    def test_weak_suite_all_boundary_mutants_survive(self):
        from rift.mutate import run_mutation
        src = self.SRC.replace('assert grade(50) == "pass"',
                               'assert grade(75) == "pass"')
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            with open(path, "w") as fh:
                fh.write(src)
            r = run_mutation(path, "grade", max_mutants=20)
        self.assertFalse(r["ok"])
        self.assertTrue(any(s["op"] == ">=->>" for s in r["survived"]), r["survived"])

    def test_zero_tests_warning(self):
        # No test fns and no req/ens contracts: survivors mean
        # "nothing was watching", and the report must say so.
        from rift.mutate import run_mutation
        src = self.SRC.split('test "grade at boundary passes"')[0]
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            with open(path, "w") as fh:
                fh.write(src)
            r = run_mutation(path, "grade", max_mutants=20)
        self.assertEqual(r["tests_run"], 0)
        self.assertEqual(r.get("warning"), "zero_tests_covering_symbol")
        # With a covering test present, no warning.
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            with open(path, "w") as fh:
                fh.write(self.SRC)
            r2 = run_mutation(path, "grade", max_mutants=20)
        self.assertGreater(r2["tests_run"], 0)
        self.assertNotIn("warning", r2)


class TestToolsExport(unittest.TestCase):
    """rift tools --format=...: @tool fns for OpenAI/Anthropic SDKs."""

    SRC = """\
@tool
pub fn add(a: i64, b: i64) -> i64:
  ret a + b
"""

    def _tools(self, fmt):
        import io as _io
        import contextlib as _ctx
        from rift.cli import cmd_tools
        import types as _t
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            with open(path, "w") as fh:
                fh.write(self.SRC)
            ns = _t.SimpleNamespace(target=path, format=fmt, agent=False)
            buf = _io.StringIO()
            with _ctx.redirect_stdout(buf):
                rc = cmd_tools(ns)
            self.assertEqual(rc, 0)
            return json.loads(buf.getvalue())

    def test_openai_format(self):
        out = self._tools("openai")
        self.assertEqual(out[0]["type"], "function")
        fn = out[0]["function"]
        self.assertEqual(fn["name"], "add")
        self.assertEqual(set(fn["parameters"]["properties"]), {"a", "b"})

    def test_anthropic_format(self):
        out = self._tools("anthropic")
        self.assertEqual(out[0]["name"], "add")
        self.assertIn("input_schema", out[0])

    def test_mcp_format_default(self):
        out = self._tools("mcp")
        self.assertEqual(out["tools"][0]["name"], "add")


class TestCheckFix(unittest.TestCase):
    """rift check --fix: safe E201 insertions applied, then re-checked."""

    def test_fix_applies_effect_tag(self):
        from rift.cli import main as rift_cli_main
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            with open(path, "w") as fh:
                fh.write('fn main():\n  print("hi")\n')
            rc = rift_cli_main(["check", "--agent", "--fix", path])
            self.assertEqual(rc, 0)
            with open(path) as fh:
                self.assertIn("fn main() !IO:", fh.read())

    def test_fix_dry_run_does_not_write(self):
        from rift.cli import main as rift_cli_main
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "app.rf")
            original = 'fn main():\n  print("hi")\n'
            with open(path, "w") as fh:
                fh.write(original)
            rc = rift_cli_main(["check", "--agent", "--fix", "--dry-run", path])
            self.assertEqual(rc, 1)  # diag remains (not written)
            with open(path) as fh:
                self.assertEqual(fh.read(), original)


class TestShebang(unittest.TestCase):
    def test_fmt_preserves_shebang(self):
        from rift.fmt import format_source
        src = "#!/usr/bin/env rift run\nfn main() !IO:\n  print(1)\n"
        out = format_source(src)
        self.assertTrue(out.startswith("#!/usr/bin/env rift run\n"), out)

    def test_shebang_program_runs(self):
        _p, _c, diags = compile_src('#!/usr/bin/env rift run\nfn main() !IO:\n  print(7)\n')
        self.assertEqual([d.id for d in diags], [])


class TestMessyProofs(unittest.TestCase):
    """v0.4 #5: compositional callee summaries (prove the callee's
    req at the call site before assuming its ens; fresh result
    constrained by return-type invariants even without ens;
    old(param) rewritten to the caller's pre-call argument;
    havoc only mutable collection arguments) and the E232 ->
    Tier-1 fuzz fallback (counterexample refutes; a pass is only
    ever unproved_fuzz_ok, never proved)."""

    CLAMP = """\
fn clamp(x: i64) -> i64:
  req x >= 0
  ens res >= 0
  ens res <= 1000000
  ens res == old(x) + 1
  mut i = 0
  while i < x:
    i = i + 1
  ret x + 1
"""

    def _cli_env(self, args, cwd, extra_env):
        e = dict(os.environ)
        e.update(extra_env)
        return subprocess.run([sys.executable, LAUNCHER] + args, cwd=cwd,
                              capture_output=True, text=True, timeout=300,
                              env=e)

    def _proj(self, src):
        import shutil
        d = tempfile.mkdtemp()
        self.addCleanup(lambda: shutil.rmtree(d, ignore_errors=True))
        with open(os.path.join(d, "main.rf"), "w") as fh:
            fh.write(src)
        return d

    def test_summary_saves_caller_and_rewrites_old(self):
        _solver_or_skip(self)
        bump = _prove_entry(self.CLAMP + """
@verify
fn bump(x: i64) -> i64:
  req x >= 0
  ens res >= 1
  ens res <= 1000001
  ret clamp(x) + 1
""", "::bump")
        self.assertEqual(bump["status"], "proved", bump["detail"])
        # old(x) in clamp's ens becomes the caller's argument:
        # res == old(x) + 1 is exactly strong enough for step.
        step = _prove_entry(self.CLAMP + """
@verify
fn step(x: i64) -> i64:
  req x >= 0
  ens res == x + 1
  ret clamp(x)
""", "::step")
        self.assertEqual(step["status"], "proved", step["detail"])

    def test_summary_req_is_caller_obligation(self):
        _solver_or_skip(self)
        bad = _prove_entry(self.CLAMP + """
@verify
fn bad_req(x: i64) -> i64:
  req x >= 0
  ens res >= 0
  ret clamp(x - 1)
""", "::bad_req")
        self.assertEqual(bad["status"], "refuted")
        reqobs = [o for o in bad["detail"] if o["kind"] == "req"]
        self.assertEqual(len(reqobs), 1)
        self.assertIn("clamp", reqobs[0]["msg"])
        self.assertEqual(reqobs[0]["counterexample"], {"x": 0})

    def test_fresh_result_constrained_by_return_type(self):
        _solver_or_skip(self)
        # mkport has no ens at all; the u16 return-type invariant
        # alone (0 <= res <= 65535) must be enough for useport.
        e = _prove_entry("""\
fn mkport() -> u16:
  mut i: u64 = 0
  while i < 3:
    i = i + 1
  ret 8080

@verify
fn useport() -> u64:
  ens res <= 65535
  let p = mkport()
  ret p
""", "::useport")
        self.assertEqual(e["status"], "proved", e["detail"])

    def test_scalar_args_keep_facts_collection_args_havoced(self):
        _solver_or_skip(self)
        kept = _prove_entry(self.CLAMP + """
@verify
fn scalar_probe(x: i64) -> i64:
  req x >= 0
  ens res == x
  let y = clamp(x)
  ret x
""", "::scalar_probe")
        self.assertEqual(kept["status"], "proved", kept["detail"])
        # ...but a collection argument may be mutated by the callee:
        # xs.len() after grow(xs) is havoced, so the assert is
        # (correctly) unprovable.
        havoc = _prove_entry("""\
fn grow(xs: [i64]) -> [i64]:
  mut ys = xs
  ys.push(1)
  ret ys

@verify
fn havoc2(xs: [i64]) -> u64:
  ens res >= 0
  let n0 = xs.len()
  let ys = grow(xs)
  assert xs.len() == n0
  ret xs.len()
""", "::havoc2")
        self.assertEqual(havoc["status"], "refuted")

    def test_summary_old_len_binds_pre_havoc_post_len_fresh(self):
        _solver_or_skip(self)
        # grow2's ens mentions BOTH old(xs).len() (pre-call) and
        # xs.len() (post-call, after the callee pushed). old() must
        # bind to the pre-call length while ens xs.len() sees a
        # fresh post-call symbol aliased into the caller state --
        # binding xs.len() to the pre-call length instead would
        # turn the true ens into the false assumption
        # L == L + 1 and prove anything (baduse below).
        src = """\
fn grow2(xs: [i64]) -> u64:
  ens res == old(xs).len() + 1
  ens xs.len() == old(xs).len() + 1
  mut ys = xs
  ys.push(1)
  ret ys.len()

@verify
fn usegrow(xs: [i64]) -> u64:
  ens res == xs.len()
  let r = grow2(xs)
  ret r

@verify
fn baduse(xs: [i64]) -> u64:
  ens res == 777
  let r = grow2(xs)
  ret r
"""
        good = _prove_entry(src, "::usegrow")
        self.assertEqual(good["status"], "proved", good["detail"])
        bad = _prove_entry(src, "::baduse")
        self.assertEqual(bad["status"], "refuted")

    def test_branch_local_assumptions_are_guarded(self):
        _solver_or_skip(self)
        ok = _prove_entry(self.CLAMP + """
@verify
fn branchy_ok(x: i64) -> i64:
  req x >= 0
  req x <= 99
  ens res >= 0
  if x < 50:
    ret clamp(x)
  ret 0
""", "::branchy_ok")
        self.assertEqual(ok["status"], "proved", ok["detail"])
        bad = _prove_entry(self.CLAMP + """
@verify
fn branchy_bad(x: i64) -> i64:
  req x >= 0
  req x <= 99
  ens res >= 0
  if x < 50:
    ret clamp(x)
  ret x - 200
""", "::branchy_bad")
        self.assertEqual(bad["status"], "refuted")

    def test_fuzz_fallback_never_proves(self):
        d = self._proj(self.CLAMP + """
@verify
fn bump(x: i64) -> i64:
  req x >= 0
  ens res >= 1
  ens res <= 1000001
  ret clamp(x) + 1
""")
        r = self._cli_env(["check", "--prove", "--agent", d], "/",
                          {"RIFT_FORCE_SMT_UNKNOWN": "1"})
        self.assertEqual(r.returncode, 1)
        self.assertIn('"id":"E232"', r.stdout)
        summary = [json.loads(l) for l in r.stdout.splitlines()
                   if '"symbol"' in l][0]
        self.assertEqual(summary["status"], "unproved_fuzz_ok")
        self.assertEqual(summary["fuzz"]["passed"], True)
        self.assertEqual(summary["fuzz"]["cases"], 256)

    def test_fuzz_fallback_refutes_on_counterexample(self):
        d = self._proj("""\
@verify
fn liar(x: i64) -> i64:
  req x >= 0
  ens res == x + 2
  mut i = 0
  while i < x:
    i = i + 1
  ret x + 1
""")
        r = self._cli_env(["check", "--prove", "--agent", d], "/",
                          {"RIFT_FORCE_SMT_UNKNOWN": "1"})
        self.assertEqual(r.returncode, 1)
        self.assertIn("Tier-1 fuzz counterexample", r.stdout)
        summary = [json.loads(l) for l in r.stdout.splitlines()
                   if '"symbol"' in l][0]
        self.assertEqual(summary["status"], "refuted")
        self.assertEqual(summary["fuzz"]["passed"], False)

    def test_fuzz_fallback_skips_unmockable_cleanly(self):
        d = self._proj("""\
@verify
fn needs_fs(path: str) -> u64 !FS:
  ens res >= 0
  ret path.len()

@verify
fn via_task(t: Task[u64]) -> u64:
  ens res >= 0
  ret 0
""")
        r = self._cli_env(["check", "--prove", "--agent", d], "/",
                          {"RIFT_FORCE_SMT_UNKNOWN": "1"})
        self.assertEqual(r.returncode, 1)
        summaries = {json.loads(l)["symbol"]: json.loads(l)
                     for l in r.stdout.splitlines() if '"symbol"' in l}
        fs = summaries["main::needs_fs"]
        self.assertEqual(fs["status"], "unknown")
        self.assertTrue(fs["fuzz"]["skipped"])
        self.assertIn("unmocked effects", fs["fuzz"]["reason"])
        task = summaries["main::via_task"]
        self.assertEqual(task["status"], "unknown")
        self.assertIn("unsupported param type", task["fuzz"]["reason"])

    def test_total_never_proved_by_fuzz(self):
        _solver_or_skip(self)
        d = self._proj("""\
@total(dec(n))
fn countdown(n: u64) -> u64:
  if n == 0:
    ret 0
  ret countdown(n - 1)
""")
        # Real SMT proves termination...
        r = self._cli_env(["check", "--prove", d], "/", {})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("main::countdown: proved", r.stdout)
        # ...but under SMT-unknown the fuzz fallback (deep-but-
        # terminating recursion is sampled, resource traps are
        # skipped samples) must never claim a proof.
        r = self._cli_env(["check", "--prove", "--agent", d], "/",
                          {"RIFT_FORCE_SMT_UNKNOWN": "1"})
        self.assertEqual(r.returncode, 1)
        summary = [json.loads(l) for l in r.stdout.splitlines()
                   if '"symbol"' in l][0]
        self.assertEqual(summary["status"], "unproved_fuzz_ok")
        self.assertTrue(summary["fuzz"]["passed"])

    @unittest.skipUnless(os.path.exists(RIFT_BIN), "native rift binary required")
    def test_rust_binary_summary_parity(self):
        import shutil
        _solver_or_skip(self)
        d = self._proj(self.CLAMP + """
@verify
fn bump(x: i64) -> i64:
  req x >= 0
  ens res >= 1
  ens res <= 1000001
  ret clamp(x) + 1

@verify
fn bad_req(x: i64) -> i64:
  req x >= 0
  ens res >= 0
  ret clamp(x - 1)
""")
        env = dict(os.environ)
        env["PATH"] = os.path.dirname(shutil.which("z3") or "/nonexistent") \
            + os.pathsep + env.get("PATH", "")
        a = subprocess.run([RIFT_BIN, "check", "--prove", d],
                           cwd="/", capture_output=True, text=True,
                           timeout=300, env=env)
        b = self._cli_env(["check", "--prove", d], "/", {})
        self.assertEqual(a.returncode, b.returncode, a.stderr)
        self.assertEqual(a.stdout, b.stdout)
        self.assertIn("main::bump: proved", a.stdout)

    @unittest.skipUnless(os.path.exists(RIFT_BIN), "native rift binary required")
    def test_emit_c_parity(self):
        import shutil, tempfile
        src = """
fn inc(v: i64) -> i64:
  ret v + 1

fn main() !IO:
  print(inc(41))
"""
        with tempfile.TemporaryDirectory() as d:
            target = os.path.join(d, "app.rf")
            with open(target, "w") as fh:
                fh.write(src)
            py_c = os.path.join(d, "py", "app.c")
            rs_c = os.path.join(d, "rs", "app.c")
            for sub in ("py", "rs"):
                os.makedirs(os.path.join(d, sub))
            env = dict(os.environ)
            env["PYTHONPATH"] = os.path.join(ROOT, "src")
            env["RIFT_NO_DAEMON"] = "1"
            a = subprocess.run([sys.executable, "-m", "rift", "build", target,
                                "--emit-c", "-o", py_c],
                               cwd=d, capture_output=True, text=True,
                               timeout=300, env=env)
            self.assertEqual(a.returncode, 0, a.stderr)
            self.assertIn("(C source via RIR -> C)", a.stdout)
            b = subprocess.run([RIFT_BIN, "build", target,
                                "--emit-c", "-o", rs_c],
                               cwd=d, capture_output=True, text=True,
                               timeout=300, env=env)
            self.assertEqual(b.returncode, 0, b.stderr)
            with open(py_c, "rb") as fh:
                py_bytes = fh.read()
            with open(rs_c, "rb") as fh:
                rs_bytes = fh.read()
            self.assertEqual(py_bytes, rs_bytes)
            # the emitted C compiles and runs
            exe = os.path.join(d, "appbin")
            subprocess.run(["gcc", "-O1", "-o", exe, py_c, "-lm"],
                           check=True, capture_output=True, timeout=300)
            out = subprocess.run([exe], capture_output=True, text=True,
                                 timeout=60)
            self.assertEqual(out.stdout.strip(), "42")


if __name__ == "__main__":
    unittest.main(verbosity=2)
