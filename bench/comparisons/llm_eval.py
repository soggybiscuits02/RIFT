#!/usr/bin/env python3
"""Live-LLM eval harness for RIFT (v0.5.1): pass@1 of a real model
across four tool tracks, with hidden grading and a token/latency
ledger. Offline-verifiable via --self-test (scripted oracle agents +
fake transports; no API key, no network).

Tracks (same tasks, different tooling; per-track task payloads are
analogues where the language has no counterpart):

  * rift-devmcp — the Rust binary's dev-mcp server over stdio
    (rift_map/slice/check/patch/test/impact) + read/write/run.
  * rift-raw    — Rust binary CLI via run() (rift check --agent,
    rift test --agent, ...), no daemon.
  * python      — read/write/run against `python3 -m unittest`.
  * rust        — read/write/run against single-file `rustc --test`.

The RIFT system prompt is the shipped `rift spec --compact` text
(the same bytes an agent gets in production), prompt-cached on
Anthropic (cache_read tokens land in the ledger).

Metrics per run: solved (hidden suite green within --max-turns),
first_try (solved with zero failed verifications before the final
state — the pass@1 analogue for repair-loop agents), repairs,
turns, api_ms (model time) vs toolchain_ms (tool time, separated),
tokens: real API usage when live (input/output/cache_read/
cache_creation), otherwise a chars/4 proxy over everything crossing
the agent context (same proxy as bench/comparisons/agent_eval.py).

Hidden grading: each task carries a hidden suite the agent never
sees (value tests, edge cases, and mutant-killers: plausible wrong
fixes that pass the visible tests). Grading runs on a copy of the
agent's final files, so agent test tampering cannot pass.

Usage:
  python3 bench/comparisons/llm_eval.py --self-test            # offline, deterministic
  python3 bench/comparisons/llm_eval.py --live --provider anthropic \\
      --model claude-sonnet-4-5 [--track rift-devmcp,...] \\
      [--tasks gen-sumlist,fix-bounds] [--out bench/llm_eval_results.json]

Live mode needs ANTHROPIC_API_KEY / OPENAI_API_KEY in the env.
No arguments == --self-test.
"""

import argparse
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
RUST_BIN = os.path.join(ROOT, "target", "release", "rift")

# The rust track shells out to rustc; discover the pinned install
# (install Rust 1.88+ via rustup) when it is not already on PATH.
if shutil.which("rustc") is None:
    for _cand in (os.path.expanduser("~/.local/rust-1.88.0/bin"),
                  os.path.expanduser("~/.cargo/bin")):
        if os.path.isdir(_cand):
            os.environ["PATH"] = _cand + os.pathsep + os.environ.get("PATH", "")
            break


def tok(text):
    return max(1, math.ceil(len(text) / 4)) if text else 0


# ---------------------------------------------------------------- ledger
class Ledger:
    def __init__(self):
        self.turns = 0
        self.proxy_tokens = 0          # chars/4 over tool I/O + model text
        self.api_input = 0             # real API usage (live only)
        self.api_output = 0
        self.cache_read = 0
        self.cache_creation = 0
        self.api_ms = 0.0
        self.toolchain_ms = 0.0

    def charge_io(self, text):
        self.proxy_tokens += tok(text)

    def record_api(self, usage, ms):
        self.api_ms += ms
        self.api_input += usage.input
        self.api_output += usage.output
        self.cache_read += usage.cache_read
        self.cache_creation += usage.cache_creation

    def as_dict(self):
        return {
            "turns": self.turns,
            "proxy_tokens": self.proxy_tokens,
            "api_input_tokens": self.api_input,
            "api_output_tokens": self.api_output,
            "cache_read_tokens": self.cache_read,
            "cache_creation_tokens": self.cache_creation,
            "api_ms": round(self.api_ms, 1),
            "toolchain_ms": round(self.toolchain_ms, 1),
        }


class Usage:
    def __init__(self, input=0, output=0, cache_read=0, cache_creation=0):
        self.input = input
        self.output = output
        self.cache_read = cache_read
        self.cache_creation = cache_creation


class Turn:
    def __init__(self, text="", tool_calls=None, usage=None, ms=0.0):
        self.text = text
        self.tool_calls = tool_calls or []
        self.usage = usage or Usage()
        self.ms = ms


# ---------------------------------------------------------------- tasks
# RIFT payloads carry: files (initial project), fixed_files (oracle
# full-file contents), right_block (dev-mcp patch replacement),
# wrong_block (flawed-oracle first edit), symbol, hidden (appended
# test blocks for grading). Python/Rust payloads are analogues.
TASKS = [
    {
        "id": "gen-sumlist",
        "title": "Generate: sum a list",
        "rift": {
            "prompt": ("Create app.rf defining "
                       "`fn sum_all(xs: [i64]) -> i64` returning the sum of xs "
                       "(0 for empty), plus `fn main() !IO` printing "
                       "sum_all([1, 2, 3, 4]). Verify with `rift run`."),
            "fixed_src": """fn sum_all(xs: [i64]) -> i64:
  mut s: i64 = 0
  for x in xs:
    s = s + x
  ret s

fn main() !IO:
  print(sum_all([1, 2, 3, 4]))
""",
            "hidden": """
test "hidden empty":
  assert sum_all([]) == 0

test "hidden negatives":
  assert sum_all([-5, 5, -10]) == -10

test "hidden big":
  assert sum_all([1000000, 2000000]) == 3000000

test "hidden single":
  assert sum_all([7]) == 7
""",
        },
        "python": {
            "prompt": ("Create app.py defining `sum_all(xs)` returning the sum "
                       "(0 for empty), plus a main that prints sum_all([1,2,3,4]). "
                       "Verify with `python3 app.py`."),
            "fixed_src": """def sum_all(xs):
    s = 0
    for x in xs:
        s += x
    return s


if __name__ == "__main__":
    print(sum_all([1, 2, 3, 4]))
""",
            "hidden": '''import unittest
from app import sum_all


class Hidden(unittest.TestCase):
    def test_empty(self): self.assertEqual(sum_all([]), 0)
    def test_negatives(self): self.assertEqual(sum_all([-5, 5, -10]), -10)
    def test_big(self): self.assertEqual(sum_all([1000000, 2000000]), 3000000)
    def test_single(self): self.assertEqual(sum_all([7]), 7)
''',
        },
        "rust": {
            "prompt": ("Create app.rs with `pub fn sum_all(xs: &[i64]) -> i64` "
                       "(0 for empty) and a main printing sum_all(&[1,2,3,4]). "
                       "Verify with `rustc app.rs -o app && ./app`."),
            "fixed_src": """pub fn sum_all(xs: &[i64]) -> i64 {
    let mut s: i64 = 0;
    for x in xs {
        s += *x;
    }
    s
}

fn main() {
    println!("{}", sum_all(&[1, 2, 3, 4]));
}
""",
            "hidden": """
#[cfg(test)]
mod hidden_tests {
    use super::*;
    #[test]
    fn hidden_empty() { assert_eq!(sum_all(&[]), 0); }
    #[test]
    fn hidden_negatives() { assert_eq!(sum_all(&[-5, 5, -10]), -10); }
    #[test]
    fn hidden_big() { assert_eq!(sum_all(&[1000000, 2000000]), 3000000); }
    #[test]
    fn hidden_single() { assert_eq!(sum_all(&[7]), 7); }
}
""",
        },
    },
    {
        "id": "gen-wordcount",
        "title": "Generate: count word occurrences",
        "rift": {
            "prompt": ("Create app.rf defining "
                       "`fn count_word(sentence: str, word: str) -> u64` counting "
                       "whitespace-separated tokens equal to word, plus "
                       "`fn main() !IO` printing count_word(\"a b a c a\", \"a\"). "
                       "Verify with `rift run`."),
            "fixed_src": """fn count_word(sentence: str, word: str) -> u64:
  mut n: u64 = 0
  for tok in sentence.split(" "):
    if tok == word:
      n = n + 1
  ret n

fn main() !IO:
  print(count_word("a b a c a", "a"))
""",
            "mutant_src": """fn count_word(sentence: str, word: str) -> u64:
  ret 3

fn main() !IO:
  print(count_word("a b a c a", "a"))
""",
            "hidden": """
test "hidden empty":
  assert count_word("", "a") == 0

test "hidden whole":
  assert count_word("hello", "hello") == 1

test "hidden absent":
  assert count_word("hello world", "bye") == 0

test "hidden repeats":
  assert count_word("a a b a", "a") == 3

test "hidden double space":
  assert count_word("x  x", "x") == 2
""",
        },
        "python": {
            "prompt": ("Create app.py defining `count_word(sentence, word)` counting "
                       "whitespace-separated tokens equal to word, plus a main "
                       "printing count_word('a b a c a', 'a'). Verify with "
                       "`python3 app.py`."),
            "fixed_src": """def count_word(sentence, word):
    n = 0
    for tok in sentence.split(" "):
        if tok == word:
            n += 1
    return n


if __name__ == "__main__":
    print(count_word("a b a c a", "a"))
""",
            "mutant_src": """def count_word(sentence, word):
    return 3


if __name__ == "__main__":
    print(count_word("a b a c a", "a"))
""",
            "hidden": '''import unittest
from app import count_word


class Hidden(unittest.TestCase):
    def test_empty(self): self.assertEqual(count_word("", "a"), 0)
    def test_whole(self): self.assertEqual(count_word("hello", "hello"), 1)
    def test_absent(self): self.assertEqual(count_word("hello world", "bye"), 0)
    def test_repeats(self): self.assertEqual(count_word("a a b a", "a"), 3)
    def test_double_space(self): self.assertEqual(count_word("x  x", "x"), 2)
''',
        },
        "rust": {
            "prompt": ("Create app.rs with "
                       "`pub fn count_word(sentence: &str, word: &str) -> u64` "
                       "counting whitespace-separated tokens equal to word, plus "
                       "a main printing count_word(\"a b a c a\", \"a\"). Verify "
                       "with `rustc app.rs -o app && ./app`."),
            "fixed_src": """pub fn count_word(sentence: &str, word: &str) -> u64 {
    let mut n: u64 = 0;
    for tok in sentence.split(' ') {
        if tok == word {
            n += 1;
        }
    }
    n
}

fn main() {
    println!("{}", count_word("a b a c a", "a"));
}
""",
            "mutant_src": """pub fn count_word(_sentence: &str, _word: &str) -> u64 {
    3
}

fn main() {
    println!("{}", count_word("a b a c a", "a"));
}
""",
            "hidden": """
#[cfg(test)]
mod hidden_tests {
    use super::*;
    #[test]
    fn hidden_empty() { assert_eq!(count_word("", "a"), 0); }
    #[test]
    fn hidden_whole() { assert_eq!(count_word("hello", "hello"), 1); }
    #[test]
    fn hidden_absent() { assert_eq!(count_word("hello world", "bye"), 0); }
    #[test]
    fn hidden_repeats() { assert_eq!(count_word("a a b a", "a"), 3); }
    #[test]
    fn hidden_double_space() { assert_eq!(count_word("x  x", "x"), 2); }
}
""",
        },
    },
    {
        "id": "fix-bounds",
        "title": "Fix E112: index into possibly-empty list",
        "rift": {
            "prompt": ("app.rf fails Tier-0 checking (E112). Diagnose and fix "
                       "first_plus so the project checks and its tests pass. "
                       "Empty-input behavior must be a contract violation, "
                       "not silently wrong."),
            "symbol": "first_plus",
            "src": """fn first_plus(xs: [u64]) -> u64:
  ret xs[0] + 1

fn main() !IO:
  print(first_plus([41]))

test "first plus":
  assert first_plus([1]) == 2
""",
            "right_block": """fn first_plus(xs: [u64]) -> u64:
  req xs.len() > 0
  ret xs[0] + 1""",
            "wrong_block": """fn first_plus(xs: [u64]) -> u64:
  req ys.len() > 0
  ret xs[0] + 1""",
            "fixed_src": """fn first_plus(xs: [u64]) -> u64:
  req xs.len() > 0
  ret xs[0] + 1

fn main() !IO:
  print(first_plus([41]))

test "first plus":
  assert first_plus([1]) == 2
""",
            "hidden": """
test "hidden zero":
  assert first_plus([0]) == 1

test "hidden big":
  assert first_plus([999]) == 1000

prop "hidden prop"(x: u64):
  req x < 1000
  assert first_plus([x]) == x + 1
""",
        },
        "python": {
            "prompt": ("app.py's first_plus crashes with an unhelpful IndexError "
                       "on empty input. Fix it to raise ValueError on empty "
                       "input; visible tests in test_app.py must pass."),
            "src": """def first_plus(xs):
    return xs[0] + 1


if __name__ == "__main__":
    print(first_plus([41]))
""",
            "fixed_src": """def first_plus(xs):
    if not xs:
        raise ValueError("empty list")
    return xs[0] + 1


if __name__ == "__main__":
    print(first_plus([41]))
""",
            "visible_test": """import unittest
from app import first_plus


class Visible(unittest.TestCase):
    def test_one(self): self.assertEqual(first_plus([1]), 2)
""",
            "hidden": '''import unittest
from app import first_plus


class Hidden(unittest.TestCase):
    def test_zero(self): self.assertEqual(first_plus([0]), 1)
    def test_big(self): self.assertEqual(first_plus([999]), 1000)
    def test_empty_raises(self):
        with self.assertRaises(ValueError):
            first_plus([])
''',
        },
        "rust": {
            "prompt": ("app.rs's first_plus panics on empty input. Change it to "
                       "return Option<u64> (None on empty) and fix main "
                       "accordingly. Visible tests are inline; keep them passing."),
            "src": """pub fn first_plus(xs: &[u64]) -> u64 {
    xs[0] + 1
}

fn main() {
    println!("{}", first_plus(&[41]));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one() { assert_eq!(first_plus(&[1]), 2); }
}
""",
            "fixed_src": """pub fn first_plus(xs: &[u64]) -> Option<u64> {
    xs.first().map(|v| v + 1)
}

fn main() {
    println!("{}", first_plus(&[41]).unwrap_or(0));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one() { assert_eq!(first_plus(&[1]), Some(2)); }
}
""",
            "hidden": """
#[cfg(test)]
mod hidden_tests {
    use super::*;
    #[test]
    fn hidden_zero() { assert_eq!(first_plus(&[0]), Some(1)); }
    #[test]
    fn hidden_big() { assert_eq!(first_plus(&[999]), Some(1000)); }
    #[test]
    fn hidden_empty() { assert_eq!(first_plus(&[]), None); }
}
""",
        },
    },
    {
        "id": "fix-effect",
        "title": "Fix E201/masking: propagate IO errors",
        "rift": {
            "prompt": ("app.rf fails Tier-0 checking (E201). Diagnose and fix "
                       "load_it so the project checks and its tests pass."),
            "symbol": "load_it",
            "src": """fn load_it(p: str) -> str:
  ret fs.read(p)!

fn main() !IO,FS:
  print(load_it("/x"))

test "load":
  with FS.mock({"/x": "data"}):
    assert load_it("/x") == "data"
""",
            "right_block": """fn load_it(p: str) -> str !FS:
  ret fs.read(p)!""",
            "wrong_block": """fn load_it(p: str) -> str !IO:
  ret fs.read(p)!""",
            "fixed_src": """fn load_it(p: str) -> str !FS:
  ret fs.read(p)!

fn main() !IO,FS:
  print(load_it("/x"))

test "load":
  with FS.mock({"/x": "data"}):
    assert load_it("/x") == "data"
""",
            "hidden": """
test "hidden load other":
  with FS.mock({"/y": "second"}):
    assert load_it("/y") == "second"
""",
        },
        "python": {
            "prompt": ("app.py's read_or_empty masks filesystem errors by "
                       "returning '' — callers can't tell empty file from "
                       "failure. Change it to propagate OSError; visible "
                       "tests in test_app.py must pass."),
            "src": """def read_or_empty(p):
    try:
        with open(p) as fh:
            return fh.read()
    except OSError:
        return ""


if __name__ == "__main__":
    print(read_or_empty("data.txt"))
""",
            "fixed_src": """def read_or_empty(p):
    with open(p) as fh:
        return fh.read()


if __name__ == "__main__":
    print(read_or_empty("data.txt"))
""",
            "visible_test": """import os
import tempfile
import unittest
from app import read_or_empty


class Visible(unittest.TestCase):
    def test_reads(self):
        with tempfile.NamedTemporaryFile("w", delete=False) as fh:
            fh.write("payload")
            path = fh.name
        try:
            self.assertEqual(read_or_empty(path), "payload")
        finally:
            os.unlink(path)
""",
            "hidden": '''import unittest
from app import read_or_empty


class Hidden(unittest.TestCase):
    def test_missing_raises(self):
        with self.assertRaises(OSError):
            read_or_empty("/definitely/not/here.txt")
''',
        },
        "rust": {
            "prompt": ("app.rs's load_it masks IO errors with unwrap_or_default. "
                       "Change it to return std::io::Result<String> and propagate "
                       "with `?`; fix main and inline tests accordingly."),
            "src": """pub fn load_it(p: &str) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

fn main() {
    println!("{}", load_it("/x"));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads() {
        let path = std::env::temp_dir().join("llm_eval_load_it.txt");
        std::fs::write(&path, "data").unwrap();
        assert_eq!(load_it(path.to_str().unwrap()), "data");
    }
}
""",
            "fixed_src": """pub fn load_it(p: &str) -> std::io::Result<String> {
    Ok(std::fs::read_to_string(p)?)
}

fn main() {
    println!("{}", load_it("/x").unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads() {
        let path = std::env::temp_dir().join("llm_eval_load_it.txt");
        std::fs::write(&path, "data").unwrap();
        assert_eq!(load_it(path.to_str().unwrap()).unwrap(), "data");
    }
}
""",
            "hidden": """
#[cfg(test)]
mod hidden_tests {
    use super::*;
    #[test]
    fn hidden_missing_is_err() { assert!(load_it("/definitely/not/here.txt").is_err()); }
    #[test]
    fn hidden_reads_other() {
        let path = std::env::temp_dir().join("llm_eval_load_it_2.txt");
        std::fs::write(&path, "second").unwrap();
        assert_eq!(load_it(path.to_str().unwrap()).unwrap(), "second");
    }
}
""",
        },
    },
    {
        "id": "fix-lockorder",
        "title": "Fix E150: lock acquisition order",
        "rift": {
            "prompt": ("app.rf fails Tier-0 checking (E150 lock-order "
                       "inversion). Diagnose and fix acquire_pair so the "
                       "project checks and its tests pass."),
            "symbol": "acquire_pair",
            "src": """fn acquire_pair(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  b.lock()
  a.lock()
  let v = a.get() + b.get()
  b.unlock()
  a.unlock()
  ret v

test "pair":
  mut a: Mutex[u64, @lvl(1)] = Mutex(1)
  mut b: Mutex[u64, @lvl(2)] = Mutex(2)
  assert acquire_pair(a, b) == 3
""",
            "right_block": """fn acquire_pair(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  a.lock()
  b.lock()
  let v = a.get() + b.get()
  b.unlock()
  a.unlock()
  ret v""",
            "wrong_block": """fn acquire_pair(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  b.lock()
  a.lock()
  let v = a.get() + b.get()
  a.unlock()
  b.unlock()
  ret v""",
            "fixed_src": """fn acquire_pair(a: Mutex[u64, @lvl(1)], b: Mutex[u64, @lvl(2)]) -> u64:
  a.lock()
  b.lock()
  let v = a.get() + b.get()
  b.unlock()
  a.unlock()
  ret v

test "pair":
  mut a: Mutex[u64, @lvl(1)] = Mutex(1)
  mut b: Mutex[u64, @lvl(2)] = Mutex(2)
  assert acquire_pair(a, b) == 3
""",
            "hidden": """
test "hidden values":
  mut a: Mutex[u64, @lvl(1)] = Mutex(10)
  mut b: Mutex[u64, @lvl(2)] = Mutex(20)
  assert acquire_pair(a, b) == 30

test "hidden zeros":
  mut a: Mutex[u64, @lvl(1)] = Mutex(0)
  mut b: Mutex[u64, @lvl(2)] = Mutex(0)
  assert acquire_pair(a, b) == 0
""",
        },
    },
    {
        "id": "fix-mutex",
        "title": "Fix E154: mutex access without holding the lock",
        "rift": {
            "prompt": ("app.rf fails Tier-0 checking (E154: mutex not held). "
                       "Diagnose and fix bump so increments are properly "
                       "locked and the tests pass."),
            "symbol": "bump",
            "src": """fn bump(m: Mutex[u64, @lvl(1)]) -> u64:
  m.set(m.get() + 1)
  ret m.get()

test "bump":
  mut m: Mutex[u64, @lvl(1)] = Mutex(41)
  assert bump(m) == 42
""",
            "right_block": """fn bump(m: Mutex[u64, @lvl(1)]) -> u64:
  ret m.with_lock(|v| v + 1)""",
            "wrong_block": """fn bump(m: Mutex[u64, @lvl(1)]) -> u64:
  m.lock()
  m.set(m.get() + 1)
  ret m.get()""",
            "fixed_src": """fn bump(m: Mutex[u64, @lvl(1)]) -> u64:
  ret m.with_lock(|v| v + 1)

test "bump":
  mut m: Mutex[u64, @lvl(1)] = Mutex(41)
  assert bump(m) == 42
""",
            "hidden": """
test "hidden bump twice":
  mut m: Mutex[u64, @lvl(1)] = Mutex(0)
  assert bump(m) == 1
  assert bump(m) == 2

test "hidden par bumps":
  mut m: Mutex[u64, @lvl(1)] = Mutex(0)
  let rs = par [bump(m), bump(m), bump(m)]
  assert m.with_lock(|v| v) == 3
""",
        },
    },
]

TRACK_LANG = {"rift-devmcp": "rift", "rift-raw": "rift", "python": "python", "rust": "rust"}
MAIN_FILE = {"rift": "app.rf", "python": "app.py", "rust": "app.rs"}


def task_payload(task, track):
    """(lang, payload) for a track, or (None, None) when unsupported."""
    lang = TRACK_LANG[track]
    payload = task.get(lang)
    if payload is None:
        return None, None
    return lang, payload


# ---------------------------------------------------------------- tools
def _schema(name, desc, props, required):
    return {
        "name": name,
        "description": desc,
        "parameters": {
            "type": "object",
            "properties": props,
            "required": required,
            "additionalProperties": False,
        },
    }


TOOL_DEFS = [
    _schema("read_file", "Read a file in the project (relative path).",
            {"path": {"type": "string"}}, ["path"]),
    _schema("write_file", "Write a whole file in the project (relative path).",
            {"path": {"type": "string"}, "content": {"type": "string"}},
            ["path", "content"]),
    _schema("run", "Run a shell command in the project directory; returns "
                   "combined output and exit code.",
            {"cmd": {"type": "string"}}, ["cmd"]),
    _schema("rift_check", "Tier-0 check the RIFT project; NDJSON diagnostics.",
            {}, []),
    _schema("rift_map", "Symbol skeleton of the project.",
            {"level": {"type": "string", "enum": ["modules", "full"]}}, []),
    _schema("rift_slice", "Self-contained source of one symbol.",
            {"symbol": {"type": "string"}}, ["symbol"]),
    _schema("rift_patch", "Replace one symbol's source; verify_mode runs "
                          "check/test/prove before writing (transactional).",
            {"symbol": {"type": "string"}, "replacement": {"type": "string"},
             "verify_mode": {"type": "string",
                             "enum": ["none", "check", "test", "prove"]},
             "include_slice": {"type": "boolean"}},
            ["symbol", "replacement"]),
    _schema("rift_test", "Run the RIFT test/prop/verify suites.",
            {"filter": {"type": "string"}}, []),
    _schema("rift_impact", "Callers + dependents of a symbol.",
            {"symbol": {"type": "string"}}, ["symbol"]),
]

BASE_TOOLS = ["read_file", "write_file", "run"]
RIFT_MCP_TOOLS = ["rift_check", "rift_map", "rift_slice", "rift_patch",
                  "rift_test", "rift_impact"]


def tools_for(track):
    names = list(BASE_TOOLS)
    if track == "rift-devmcp":
        names += RIFT_MCP_TOOLS
    by_name = {t["name"]: t for t in TOOL_DEFS}
    return [by_name[n] for n in names]


class DevMcpSession:
    """One `rift dev-mcp` stdio session scoped to a workdir."""

    def __init__(self, workdir):
        self.proc = subprocess.Popen(
            [RUST_BIN, "dev-mcp", workdir],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self._id = 0
        self._rpc("initialize", {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "llm_eval", "version": "1"}})

    def _rpc(self, method, params):
        self._id += 1
        req = {"jsonrpc": "2.0", "id": self._id, "method": method, "params": params}
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError("dev-mcp: server closed the stream")
        return json.loads(line)

    def call_tool(self, name, arguments):
        resp = self._rpc("tools/call", {"name": name, "arguments": arguments})
        try:
            return resp["result"]["content"][0]["text"]
        except (KeyError, IndexError, TypeError):
            return json.dumps(resp)

    def close(self):
        try:
            self.proc.kill()
            self.proc.wait(timeout=5)
        except Exception:
            pass


class ToolCtx:
    def __init__(self, workdir, track):
        self.workdir = workdir
        self.track = track
        self._mcp = None

    def mcp(self):
        if self._mcp is None:
            self._mcp = DevMcpSession(self.workdir)
        return self._mcp

    def close(self):
        if self._mcp is not None:
            self._mcp.close()
            self._mcp = None

    def _resolve(self, path):
        full = os.path.realpath(os.path.join(self.workdir, path))
        root = os.path.realpath(self.workdir)
        if full != root and not full.startswith(root + os.sep):
            raise ValueError("path escapes workdir")
        return full

    def dispatch(self, name, args):
        try:
            if name == "read_file":
                with open(self._resolve(args["path"]), encoding="utf-8") as fh:
                    return fh.read()
            if name == "write_file":
                full = self._resolve(args["path"])
                os.makedirs(os.path.dirname(full), exist_ok=True)
                with open(full, "w", encoding="utf-8") as fh:
                    fh.write(args["content"])
                return f"wrote {args['path']} ({len(args['content'])} chars)"
            if name == "run":
                r = subprocess.run(args["cmd"], shell=True, cwd=self.workdir,
                                   capture_output=True, text=True, timeout=180)
                out = (r.stdout + r.stderr)[:12000]
                return f"{out}\n[exit {r.returncode}]"
            if name.startswith("rift_"):
                mcp_args = {k: v for k, v in args.items()}
                return self.mcp().call_tool(name, mcp_args)
            return f"ERROR: unknown tool {name}"
        except subprocess.TimeoutExpired:
            return "ERROR: command timed out"
        except Exception as e:  # tool errors are observations, not crashes
            return f"ERROR: {type(e).__name__}: {e}"


_VERIFY_HINTS = ("test", "check", "prove", "cargo", "rustc", "rift run",
                 "unittest")


def verify_failed(track, tool_name, args, result):
    """True when a verification-style tool reports failure."""
    if tool_name == "rift_test":
        m = re.search(r'"ok"\s*:\s*(true|false)', result)
        return bool(m and m.group(1) == "false")
    if tool_name == "rift_patch" and args.get("verify_mode") not in (None, "none"):
        m = re.search(r'"ok"\s*:\s*(true|false)', result)
        return bool(m and m.group(1) == "false")
    if tool_name == "run":
        cmd = args.get("cmd", "")
        m = re.search(r"\[exit (\d+)\]", result)
        if not m:
            return False
        if int(m.group(1)) == 0:
            return False
        return any(h in cmd for h in _VERIFY_HINTS)
    return False


# ---------------------------------------------------------------- providers
class ScriptedClient:
    """Deterministic oracle for --self-test: plays back a fixed
    script of tool calls, then a final text message."""

    name = "scripted"

    def __init__(self, script):
        self.script = list(script)
        self.calls = 0

    def complete(self, messages, tools):
        t0 = time.perf_counter()
        self.calls += 1
        if not self.script:
            return Turn(text="(script exhausted)", ms=(time.perf_counter() - t0) * 1000)
        step = self.script.pop(0)
        ms = (time.perf_counter() - t0) * 1000
        if step[0] == "tool":
            _, tname, targs = step
            return Turn(tool_calls=[{"id": f"script-{self.calls}", "name": tname,
                                     "args": targs}], ms=ms)
        return Turn(text=step[1] if len(step) > 1 else "done", ms=ms)


def _urllib_transport(url, headers, body):
    req = urllib.request.Request(url, data=json.dumps(body).encode("utf-8"),
                                   headers=headers, method="POST")
    with urllib.request.urlopen(req, timeout=300) as r:
        return json.loads(r.read().decode("utf-8"))


def _to_anthropic_tools(tools):
    return [{"name": t["name"], "description": t["description"],
             "input_schema": t["parameters"]} for t in tools]


def _to_openai_tools(tools):
    return [{"type": "function",
             "function": {"name": t["name"], "description": t["description"],
                          "parameters": t["parameters"]}} for t in tools]


class AnthropicClient:
    name = "anthropic"

    def __init__(self, model, api_key=None, transport=None, max_tokens=4096):
        key = api_key if api_key is not None else os.environ.get("ANTHROPIC_API_KEY")
        if not key and transport is None:
            raise RuntimeError(
                "ANTHROPIC_API_KEY is not set; export it or pass --self-test")
        self.model = model
        self.key = key or "test"
        self.transport = transport or _urllib_transport
        self.max_tokens = max_tokens

    def complete(self, messages, tools):
        t0 = time.perf_counter()
        system = ""
        conv = []
        for msg in messages:
            if msg["role"] == "system":
                system = msg["content"]
            elif msg["role"] == "user":
                conv.append({"role": "user",
                             "content": [{"type": "text", "text": msg["content"]}]})
            elif msg["role"] == "assistant":
                blocks = []
                if msg.get("content"):
                    blocks.append({"type": "text", "text": msg["content"]})
                for tc in msg.get("tool_calls", []):
                    blocks.append({"type": "tool_use", "id": tc["id"],
                                   "name": tc["name"], "input": tc["args"]})
                conv.append({"role": "assistant", "content": blocks})
            elif msg["role"] == "tool":
                conv.append({"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": msg["tool_call_id"],
                     "content": msg["content"]}]})
        body = {
            "model": self.model,
            "max_tokens": self.max_tokens,
            "system": [{"type": "text", "text": system,
                        "cache_control": {"type": "ephemeral"}}],
            "messages": conv,
            "tools": _to_anthropic_tools(tools),
        }
        resp = self.transport(
            "https://api.anthropic.com/v1/messages",
            {"x-api-key": self.key, "anthropic-version": "2023-06-01",
             "content-type": "application/json"}, body)
        text = ""
        calls = []
        for block in resp.get("content", []):
            if block.get("type") == "text":
                text += block.get("text", "")
            elif block.get("type") == "tool_use":
                calls.append({"id": block["id"], "name": block["name"],
                              "args": block.get("input") or {}})
        u = resp.get("usage") or {}
        usage = Usage(u.get("input_tokens", 0), u.get("output_tokens", 0),
                      u.get("cache_read_input_tokens", 0),
                      u.get("cache_creation_input_tokens", 0))
        return Turn(text=text, tool_calls=calls, usage=usage,
                    ms=(time.perf_counter() - t0) * 1000)


class OpenAIClient:
    name = "openai"

    def __init__(self, model, api_key=None, transport=None):
        key = api_key if api_key is not None else os.environ.get("OPENAI_API_KEY")
        if not key and transport is None:
            raise RuntimeError(
                "OPENAI_API_KEY is not set; export it or pass --self-test")
        self.model = model
        self.key = key or "test"
        self.transport = transport or _urllib_transport

    def complete(self, messages, tools):
        t0 = time.perf_counter()
        conv = []
        for msg in messages:
            if msg["role"] == "assistant":
                conv.append({
                    "role": "assistant",
                    "content": msg.get("content") or None,
                    "tool_calls": [
                        {"id": tc["id"], "type": "function",
                         "function": {"name": tc["name"],
                                      "arguments": json.dumps(tc["args"])}}
                        for tc in msg.get("tool_calls", [])] or None})
            elif msg["role"] == "tool":
                conv.append({"role": "tool", "tool_call_id": msg["tool_call_id"],
                             "content": msg["content"]})
            else:
                conv.append({"role": msg["role"], "content": msg["content"]})
        body = {"model": self.model, "messages": conv,
                "tools": _to_openai_tools(tools), "tool_choice": "auto"}
        resp = self.transport(
            "https://api.openai.com/v1/chat/completions",
            {"Authorization": f"Bearer {self.key}",
             "content-type": "application/json"}, body)
        msg = (resp.get("choices") or [{}])[0].get("message") or {}
        calls = []
        for tc in msg.get("tool_calls") or []:
            fn = tc.get("function") or {}
            try:
                targs = json.loads(fn.get("arguments") or "{}")
            except json.JSONDecodeError:
                targs = {}
            calls.append({"id": tc.get("id", ""), "name": fn.get("name", ""),
                          "args": targs})
        u = resp.get("usage") or {}
        det = u.get("prompt_tokens_details") or {}
        usage = Usage(u.get("prompt_tokens", 0), u.get("completion_tokens", 0),
                      det.get("cached_tokens", 0), 0)
        return Turn(text=msg.get("content") or "", tool_calls=calls, usage=usage,
                    ms=(time.perf_counter() - t0) * 1000)


# ---------------------------------------------------------------- grading
def _env_no_daemon():
    env = dict(os.environ)
    env["RIFT_NO_DAEMON"] = "1"
    return env


def grade(lang, workdir, payload):
    """Run the hidden suite on a copy; return (solved, detail_tail)."""
    main = MAIN_FILE[lang]
    src = os.path.join(workdir, main)
    if not os.path.exists(src):
        return False, f"missing {main}"
    with tempfile.TemporaryDirectory() as td:
        if lang == "rift":
            with open(src, encoding="utf-8") as fh:
                body = fh.read()
            with open(os.path.join(td, "app.rf"), "w", encoding="utf-8") as fh:
                fh.write(body + payload["hidden"])
            r = subprocess.run([RUST_BIN, "test", td], cwd=td, capture_output=True,
                               text=True, timeout=300, env=_env_no_daemon())
            return r.returncode == 0, (r.stdout + r.stderr)[-800:]
        if lang == "python":
            shutil.copy(src, os.path.join(td, "app.py"))
            with open(os.path.join(td, "test_hidden.py"), "w", encoding="utf-8") as fh:
                fh.write(payload["hidden"])
            r = subprocess.run([sys.executable, "-m", "unittest", "test_hidden"],
                               cwd=td, capture_output=True, text=True, timeout=180)
            return r.returncode == 0, (r.stdout + r.stderr)[-800:]
        # rust
        with open(src, encoding="utf-8") as fh:
            body = fh.read()
        with open(os.path.join(td, "app.rs"), "w", encoding="utf-8") as fh:
            fh.write(body + payload["hidden"])
        exe = os.path.join(td, "test_bin")
        c = subprocess.run(["rustc", "--test", "app.rs", "-o", "test_bin"],
                           cwd=td, capture_output=True, text=True, timeout=300)
        if c.returncode != 0:
            return False, (c.stdout + c.stderr)[-800:]
        r = subprocess.run([exe], cwd=td, capture_output=True, text=True, timeout=60)
        return r.returncode == 0, (r.stdout + r.stderr)[-800:]


# ---------------------------------------------------------------- agent loop
def _setup_workdir(payload, lang):
    d = tempfile.mkdtemp(prefix="llm_eval_")
    files = payload.get("files") or {MAIN_FILE[lang]: payload.get("src", "")}
    for name, content in files.items():
        path = os.path.join(d, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(content)
    if "visible_test" in payload:
        with open(os.path.join(d, "test_app.py"), "w", encoding="utf-8") as fh:
            fh.write(payload["visible_test"])
    return d


def run_one(client, track, task, max_turns=14, system_prompt="", keep=False):
    lang, payload = task_payload(task, track)
    if payload is None:
        return None
    workdir = _setup_workdir(payload, lang)
    ctx = ToolCtx(workdir, track)
    ledger = Ledger()
    repairs = 0
    tools = tools_for(track)
    messages = [
        {"role": "system", "content": system_prompt},
        {"role": "user", "content": payload["prompt"]},
    ]
    ledger.charge_io(payload["prompt"])
    error = None
    try:
        for _ in range(max_turns):
            turn = client.complete(messages, tools)
            ledger.record_api(turn.usage, turn.ms)
            ledger.turns += 1
            if turn.text:
                ledger.charge_io(turn.text)
            if not turn.tool_calls:
                messages.append({"role": "assistant", "content": turn.text})
                break
            messages.append({"role": "assistant", "content": turn.text,
                             "tool_calls": turn.tool_calls})
            for tc in turn.tool_calls:
                ledger.charge_io(json.dumps(tc["args"]))
                t0 = time.perf_counter()
                result = ctx.dispatch(tc["name"], tc["args"])
                ledger.toolchain_ms += (time.perf_counter() - t0) * 1000
                ledger.charge_io(result)
                if verify_failed(track, tc["name"], tc["args"], result):
                    repairs += 1
                messages.append({"role": "tool", "tool_call_id": tc["id"],
                                 "content": result[:12000]})
    except Exception as e:
        error = f"{type(e).__name__}: {e}"
    finally:
        ctx.close()
    solved = False
    detail = ""
    if error is None:
        try:
            solved, detail = grade(lang, workdir, payload)
        except Exception as e:
            detail = f"grading error: {type(e).__name__}: {e}"
    if not keep:
        shutil.rmtree(workdir, ignore_errors=True)
    rec = {
        "task": task["id"],
        "title": task["title"],
        "track": track,
        "lang": lang,
        "solved": solved,
        "first_try": bool(solved and repairs == 0),
        "repairs": repairs,
        "error": error,
        "grade_detail": detail.strip()[-300:],
    }
    rec.update(ledger.as_dict())
    return rec


def rift_system_prompt():
    if os.path.exists(RUST_BIN):
        try:
            r = subprocess.run([RUST_BIN, "spec", "--compact"], capture_output=True,
                               text=True, timeout=60, env=_env_no_daemon())
            if r.returncode == 0 and r.stdout.strip():
                return ("You are an expert RIFT engineer. Use the tools to "
                        "explore, edit, and verify. The language spec:\n\n"
                        + r.stdout)
        except Exception:
            pass
    path = os.path.join(ROOT, "crates", "rift-cli", "src", "spec_compact.txt")
    with open(path, encoding="utf-8") as fh:
        spec = fh.read()
    return ("You are an expert RIFT engineer. Use the tools to explore, "
            "edit, and verify. The language spec:\n\n" + spec)


PY_SYSTEM = ("You are an expert Python engineer. Use the tools to read, "
             "edit, and verify with `python3 -m unittest`.")
RUST_SYSTEM = ("You are an expert Rust engineer. Use the tools to read, "
               "edit, and verify with `rustc --test`.")
SYSTEMS = {"rift": None, "python": PY_SYSTEM, "rust": RUST_SYSTEM}


def system_for(track):
    lang = TRACK_LANG[track]
    if lang == "rift":
        return rift_system_prompt()
    return SYSTEMS[lang]


# ---------------------------------------------------------------- oracles
def _run_cmd(lang, what):
    if lang == "rift":
        return {"test": f"{RUST_BIN} test --agent .", "check": f"{RUST_BIN} check --agent .",
                "run": f"{RUST_BIN} run ."}[what]
    if lang == "python":
        return {"test": "python3 -m unittest", "check": "python3 -m py_compile app.py",
                "run": "python3 app.py"}[what]
    return {"test": "rustc --test app.rs -o test_bin && ./test_bin",
            "check": "rustc --edition 2021 --crate-type lib app.rs -o /dev/null",
            "run": "rustc app.rs -o app_bin && ./app_bin"}[what]


def oracle_script(task, track, style="competent"):
    """Deterministic self-test trajectories."""
    lang, payload = task_payload(task, track)
    main = MAIN_FILE[lang]
    done = ("done", "finished")
    if style == "mutant":
        return [("tool", "write_file",
                 {"path": main, "content": payload["mutant_src"]}),
                ("tool", "run", {"cmd": _run_cmd(lang, "run")}),
                done]
    if "right_block" in payload:  # fix task
        if track == "rift-devmcp":
            steps = []
            if style == "flawed":
                steps.append(("tool", "rift_patch",
                              {"symbol": payload["symbol"],
                               "replacement": payload["wrong_block"],
                               "verify_mode": "test", "include_slice": True}))
            else:
                steps.append(("tool", "rift_check", {}))
            steps.append(("tool", "rift_patch",
                          {"symbol": payload["symbol"],
                           "replacement": payload["right_block"],
                           "verify_mode": "test", "include_slice": True}))
            steps.append(("tool", "rift_test", {}))
            steps.append(done)
            return steps
        # write-based tracks
        steps = [("tool", "read_file", {"path": main})]
        if style == "flawed":
            wrong = payload["src"]
            steps.append(("tool", "write_file", {"path": main, "content": wrong}))
            steps.append(("tool", "run", {"cmd": _run_cmd(lang, "test")}))
        steps.append(("tool", "write_file",
                      {"path": main, "content": payload["fixed_src"]}))
        steps.append(("tool", "run", {"cmd": _run_cmd(lang, "test")}))
        steps.append(done)
        return steps
    # generation task
    return [("tool", "write_file", {"path": main, "content": payload["fixed_src"]}),
            ("tool", "run", {"cmd": _run_cmd(lang, "run")}),
            done]


def _by_id(task_id):
    return next(t for t in TASKS if t["id"] == task_id)


# ---------------------------------------------------------------- self-test
def self_test():
    checks = []

    def check(name, cond, detail=""):
        checks.append((name, bool(cond), detail))
        print(f"{'PASS' if cond else 'FAIL'}  {name}  {detail}".rstrip())

    if not os.path.exists(RUST_BIN):
        check("rust binary present", False, RUST_BIN)
        return False
    check("rust binary present", True)

    def run(task_id, track, style="competent"):
        task = _by_id(task_id)
        client = ScriptedClient(oracle_script(task, track, style))
        return run_one(client, track, task, max_turns=14,
                       system_prompt=system_for(track))

    # competent oracle: one gen + one fix per track (where payload exists)
    for track in ("rift-devmcp", "rift-raw", "python", "rust"):
        for tid in ("gen-sumlist", "fix-bounds"):
            task = _by_id(tid)
            if task_payload(task, track)[1] is None:
                continue
            rec = run(tid, track)
            check(f"competent {track}/{tid} solved",
                  rec and rec["solved"], "" if rec else "no record")
            check(f"competent {track}/{tid} first_try",
                  rec and rec["first_try"], f"repairs={rec and rec['repairs']}")
    rec = run("gen-wordcount", "rift-devmcp")
    check("competent rift-devmcp/gen-wordcount solved", rec and rec["solved"])
    rec = run("fix-effect", "rift-raw")
    check("competent rift-raw/fix-effect solved", rec and rec["solved"])
    rec = run("fix-mutex", "rift-devmcp")
    check("competent rift-devmcp/fix-mutex solved", rec and rec["solved"])
    rec = run("fix-lockorder", "rift-raw")
    check("competent rift-raw/fix-lockorder solved", rec and rec["solved"])

    # flawed oracle: wrong first edit -> repair -> solved, not first_try
    rec = run("fix-bounds", "rift-devmcp", "flawed")
    check("flawed rift-devmcp/fix-bounds solved after repair",
          rec and rec["solved"] and rec["repairs"] >= 1 and not rec["first_try"],
          f"repairs={rec and rec['repairs']}")
    rec = run("fix-effect", "rift-raw", "flawed")
    check("flawed rift-raw/fix-effect solved after repair",
          rec and rec["solved"] and rec["repairs"] >= 1 and not rec["first_try"],
          f"repairs={rec and rec['repairs']}")

    # mutant oracle: passes the visible main, must fail hidden grading
    rec = run("gen-wordcount", "rift-devmcp", "mutant")
    check("mutant rift-devmcp/gen-wordcount killed by hidden suite",
          rec and not rec["solved"])
    rec = run("gen-wordcount", "python", "mutant")
    check("mutant python/gen-wordcount killed by hidden suite",
          rec and not rec["solved"])

    # ledger shape on a competent run
    rec = run("gen-sumlist", "rift-raw")
    need = {"turns", "proxy_tokens", "api_input_tokens", "api_output_tokens",
            "cache_read_tokens", "cache_creation_tokens", "api_ms",
            "toolchain_ms"}
    check("ledger fields present", rec and need.issubset(rec.keys()))
    check("ledger proxy tokens charged", rec and rec["proxy_tokens"] > 0,
          f"proxy={rec and rec['proxy_tokens']}")
    check("ledger toolchain_ms charged", rec and rec["toolchain_ms"] > 0,
          f"toolchain_ms={rec and rec['toolchain_ms']}")
    check("ledger api/toolchain separated",
          rec and "api_ms" in rec and "toolchain_ms" in rec
          and rec["cache_read_tokens"] == 0)

    # fake transports: usage parsing incl. cache tokens
    def fake_anthropic(url, headers, body):
        assert body["system"][0]["cache_control"]["type"] == "ephemeral"
        return {"content": [
                    {"type": "text", "text": "hi"},
                    {"type": "tool_use", "id": "t1", "name": "read_file",
                     "input": {"path": "app.rf"}}],
                "usage": {"input_tokens": 100, "output_tokens": 20,
                          "cache_read_input_tokens": 123,
                          "cache_creation_input_tokens": 7}}

    cli = AnthropicClient("test-model", transport=fake_anthropic)
    turn = cli.complete([{"role": "system", "content": "S"},
                         {"role": "user", "content": "U"}], tools_for("rift-raw"))
    check("anthropic fake transport: tool_use parsed",
          turn.tool_calls and turn.tool_calls[0]["name"] == "read_file")
    check("anthropic fake transport: cache_read parsed",
          turn.usage.cache_read == 123 and turn.usage.cache_creation == 7,
          f"cache_read={turn.usage.cache_read}")

    def fake_openai(url, headers, body):
        return {"choices": [{"message": {"content": None, "tool_calls": [
            {"id": "c1", "type": "function",
             "function": {"name": "read_file",
                          "arguments": json.dumps({"path": "app.py"})}}]}}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 20,
                          "prompt_tokens_details": {"cached_tokens": 55}}}

    cli = OpenAIClient("test-model", transport=fake_openai)
    turn = cli.complete([{"role": "system", "content": "S"},
                         {"role": "user", "content": "U"}], tools_for("python"))
    check("openai fake transport: tool_calls parsed",
          turn.tool_calls and turn.tool_calls[0]["args"].get("path") == "app.py")
    check("openai fake transport: cached_tokens parsed",
          turn.usage.cache_read == 55)

    # key guards
    saved = os.environ.pop("ANTHROPIC_API_KEY", None)
    saved_o = os.environ.pop("OPENAI_API_KEY", None)
    try:
        try:
            AnthropicClient("m")
            check("anthropic key guard", False, "no error raised")
        except RuntimeError as e:
            check("anthropic key guard", "ANTHROPIC_API_KEY" in str(e))
        try:
            OpenAIClient("m")
            check("openai key guard", False, "no error raised")
        except RuntimeError as e:
            check("openai key guard", "OPENAI_API_KEY" in str(e))
    finally:
        if saved is not None:
            os.environ["ANTHROPIC_API_KEY"] = saved
        if saved_o is not None:
            os.environ["OPENAI_API_KEY"] = saved_o

    ok = all(c[1] for c in checks)
    print(f"\nself-test: {sum(1 for c in checks if c[1])}/{len(checks)} "
          f"checks passed")
    return ok


# ---------------------------------------------------------------- live main
def main_live(args):
    if args.provider == "anthropic":
        try:
            client = AnthropicClient(args.model)
        except RuntimeError as e:
            print(f"error: {e}", file=sys.stderr)
            return 2
    else:
        try:
            client = OpenAIClient(args.model)
        except RuntimeError as e:
            print(f"error: {e}", file=sys.stderr)
            return 2
    tracks = args.track or list(TRACK_LANG.keys())
    wanted = set(args.tasks.split(",")) if args.tasks else None
    results = {"provider": args.provider, "model": args.model, "tracks": {}}
    for track in tracks:
        if track not in TRACK_LANG:
            print(f"unknown track {track}", file=sys.stderr)
            return 2
        recs = []
        for task in TASKS:
            if wanted and task["id"] not in wanted:
                continue
            if task_payload(task, track)[1] is None:
                continue
            if TRACK_LANG[track] == "rift" and not os.path.exists(RUST_BIN):
                print("rift tracks need target/release/rift; build it first",
                      file=sys.stderr)
                return 2
            print(f"[{track}] {task['id']} ...", file=sys.stderr, flush=True)
            rec = run_one(client, track, task, max_turns=args.max_turns,
                          system_prompt=system_for(track), keep=args.keep)
            recs.append(rec)
            print(f"  solved={rec['solved']} first_try={rec['first_try']} "
                  f"turns={rec['turns']} repairs={rec['repairs']} "
                  f"in={rec['api_input_tokens']} out={rec['api_output_tokens']} "
                  f"cache_read={rec['cache_read_tokens']} "
                  f"api_ms={rec['api_ms']:.0f} toolchain_ms={rec['toolchain_ms']:.0f}",
                  file=sys.stderr)
        n = len(recs)
        results["tracks"][track] = {
            "tasks": recs,
            "summary": {
                "n": n,
                "solved": sum(1 for r in recs if r["solved"]),
                "first_try": sum(1 for r in recs if r["first_try"]),
                "pass_at_1": (sum(1 for r in recs if r["first_try"]) / n
                              if n else 0),
                "mean_turns": (sum(r["turns"] for r in recs) / n if n else 0),
                "api_input_tokens": sum(r["api_input_tokens"] for r in recs),
                "api_output_tokens": sum(r["api_output_tokens"] for r in recs),
                "cache_read_tokens": sum(r["cache_read_tokens"] for r in recs),
                "api_ms": round(sum(r["api_ms"] for r in recs), 1),
                "toolchain_ms": round(sum(r["toolchain_ms"] for r in recs), 1),
            },
        }
        s = results["tracks"][track]["summary"]
        print(f"[{track}] solved {s['solved']}/{s['n']}  "
              f"pass@1 {s['pass_at_1']:.2f}  mean_turns {s['mean_turns']:.1f}",
              file=sys.stderr)
    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            json.dump(results, fh, indent=2)
        print(f"wrote {args.out}", file=sys.stderr)
    return 0


def main(argv=None):
    ap = argparse.ArgumentParser(description="RIFT live-LLM eval harness")
    ap.add_argument("--self-test", action="store_true",
                    help="offline deterministic self-test (default)")
    ap.add_argument("--live", action="store_true", help="run a real model")
    ap.add_argument("--provider", choices=["anthropic", "openai"],
                    default="anthropic")
    ap.add_argument("--model", default="claude-sonnet-4-5")
    ap.add_argument("--track", action="append",
                    help="track name (repeatable or comma-list)")
    ap.add_argument("--tasks", help="comma-separated task ids (default all)")
    ap.add_argument("--max-turns", type=int, default=14)
    ap.add_argument("--out", default="bench/llm_eval_results.json")
    ap.add_argument("--keep", action="store_true",
                    help="keep agent workdirs for debugging")
    args = ap.parse_args(argv)
    if args.track:
        flat = []
        for t in args.track:
            flat.extend(x.strip() for x in t.split(",") if x.strip())
        args.track = flat
    if args.live:
        return main_live(args)
    return 0 if self_test() else 1


if __name__ == "__main__":
    raise SystemExit(main())
