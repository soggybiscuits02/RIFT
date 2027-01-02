"""Per-symbol RIR cache (Bet 1): `lower_cached` writes one
entry per top-level fn (sharded `.rift/cache/shard_<hh>.json`).
A body-only
edit rebuilds only its own entry; interface/type edits rebuild
exactly their (transitive) users; cached output always equals a
fresh `lower_program`. Mirrored in crates/rift-interp (cache.rs).
"""
import json
import os
import sys
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "src"))

from rift.cli import lower_cached
from rift.parser import parse_source
from rift.rir import lower_program
from rift.types import prepare_program


def load(src, module="main"):
    f = parse_source(src, module, f"{module}.rf")
    prog, chk = prepare_program({module: f})
    diags = chk.check_program()
    assert not diags, [d.to_agent("x.rf") for d in diags]
    return prog, chk


def fn_entries(root):
    """Entry keys across all shard files."""
    d = os.path.join(root, ".rift", "cache")
    keys = set()
    if os.path.isdir(d):
        for n in os.listdir(d):
            if n.startswith("shard_"):
                try:
                    with open(os.path.join(d, n)) as fh:
                        keys.update(json.load(fh))
                except Exception:
                    pass
    return keys


def strip_spans(x):
    """RIR modulo inst spans: hit entries keep the spans of the
    run that stored them (an edit elsewhere shifts byte offsets),
    as comment-only edits already did under the bundle cache."""
    if isinstance(x, dict):
        return {k: strip_spans(v) for k, v in x.items() if k != "span"}
    if isinstance(x, list):
        return [strip_spans(v) for v in x]
    return x


SRC = '''
type Point:
  x: u64
  y: u64

fn helper(p: Point) -> u64:
  ret p.x + p.y

fn double(v: u64) -> u64:
  ret helper(Point(v, 1)) * 2 + 100

fn main() !IO:
  print(double(41))
'''


class TestPerSymbolCache(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp(prefix="rift-cache-test-")

    def assertRirEqual(self, a, b):
        self.assertEqual(strip_spans(a), strip_spans(b))

    def cached(self, src):
        prog, chk = load(src)
        return lower_cached(prog, chk, self.root, [])

    def fresh(self, src):
        prog, chk = load(src)
        return lower_program(prog, chk)

    def test_cold_equals_lower_program(self):
        fns, hit, _keys, _bk = self.cached(SRC)
        self.assertFalse(hit)
        self.assertEqual(fns, self.fresh(SRC))
        self.assertEqual(len(fn_entries(self.root)), 3)

    def test_warm_hit_all(self):
        fns1, _h, _k, _b = self.cached(SRC)
        before = fn_entries(self.root)
        fns2, hit, _k2, _b2 = self.cached(SRC)
        self.assertTrue(hit)
        self.assertEqual(fns1, fns2)
        self.assertEqual(fn_entries(self.root), before)

    def test_body_edit_rebuilds_only_own_entry(self):
        self.cached(SRC)
        before = fn_entries(self.root)
        edited = SRC.replace("ret p.x + p.y\n", "ret p.x + p.y + 1\n")
        fns, hit, _k, _b = self.cached(edited)
        self.assertFalse(hit)
        self.assertRirEqual(fns, self.fresh(edited))
        after = fn_entries(self.root)
        self.assertEqual(len(after - before), 1)  # helper only

    def test_type_edit_rebuilds_users_not_callers(self):
        self.cached(SRC)
        before = fn_entries(self.root)
        edited = SRC.replace("  y: u64\n", "  z: u64\n").replace("p.y", "p.z")
        fns, _hit, _k, _b = self.cached(edited)
        self.assertRirEqual(fns, self.fresh(edited))
        after = fn_entries(self.root)
        # helper (uses .y) + double (dep iface + Point) rebuild;
        # main (calls double, whose signature is unchanged) hits.
        self.assertEqual(len(after - before), 2)

    def test_interface_edit_rebuilds_callers(self):
        self.cached(SRC)
        before = fn_entries(self.root)
        edited = SRC.replace("fn double(v: u64)", "fn double(w: u64)")
        edited = edited.replace("Point(v, 1)", "Point(w, 1)")
        fns, _hit, _k, _b = self.cached(edited)
        self.assertRirEqual(fns, self.fresh(edited))
        after = fn_entries(self.root)
        # double (own text) + main (dep interface changed);
        # helper untouched.
        self.assertEqual(len(after - before), 2)

    def test_lambda_group_roundtrip(self):
        src = '''
fn scaled(xs: [u64]) -> [u64]:
  ret xs.iter().filter(|v| v > 5).map(|v| v * 2)

fn other(v: u64) -> u64:
  ret v + 1

fn main() !IO:
  print(scaled([1, 10, 3, 20]))
  print(other(41))
'''
        fns, _h, _k, _b = self.cached(src)
        self.assertEqual(fns, self.fresh(src))
        self.assertTrue(any("__lambda_" in s for s in fns))
        fns2, hit, _k2, _b2 = self.cached(src)
        self.assertTrue(hit)
        self.assertEqual(fns, fns2)
        before = fn_entries(self.root)
        edited = src.replace("ret v + 1", "ret v + 2")
        fns3, _h3, _k3, _b3 = self.cached(edited)
        self.assertRirEqual(fns3, self.fresh(edited))
        self.assertEqual(len(fn_entries(self.root) - before), 1)

    def test_stale_entry_rejected(self):
        # A corrupted/foreign entry under the right key must miss
        # and re-lower, never serve wrong RIR.
        fns, _h, _k, _b = self.cached(SRC)
        from rift.cli import _cache_plan
        prog, _chk = load(SRC)
        decls, dirty = _cache_plan(prog)
        self.assertFalse(dirty)
        for _mod, _decl, _sym, _ik, key in decls:
            p = os.path.join(self.root, ".rift", "cache", f"shard_{key[:2]}.json")
            with open(p) as fh:
                data = json.load(fh)
            data[key] = {"key": key, "fns": {"bogus::x": {}}}
            with open(p, "w") as fh:
                json.dump(data, fh)
        fns2, hit, _k2, _b2 = self.cached(SRC)
        self.assertFalse(hit)
        self.assertEqual(fns2, fns)


if __name__ == "__main__":
    unittest.main()
