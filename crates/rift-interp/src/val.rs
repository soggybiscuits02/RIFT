//! Runtime values and Python-semantics helpers.
//!
//! Values mirror the Python interpreter's object shapes: lists and
//! dicts are shared references (Rf<RefCell>), enums are ("__enum__",
//! name) tuples, ranges are lazy, closures are ("__closure__", fn,
//! captures) tuples. All formatting (`fmt_value`, `str`, `repr`),
//! equality, hashing (FNV-1a tagged encoding) and arithmetic follow
//! `runtime.py` / `interp.py` byte-for-byte where observable.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use rift_core::json::{py_float_repr, py_str_repr, Json};

use crate::trap::RiftTrap;


/// Insertion-ordered pairs with a lazy hash index (Python-dict
/// style). The index maps `fmt_value(freeze_key(k))` to the pair
/// position and is a pure accelerator: hits are verified with
/// `py_eq`, misses fall back to the legacy linear scan, so exact
/// Python-dict equality semantics (including cross-type numeric
/// equality) are preserved. Rebuilt after removal (positions
/// shift); `set` self-heals entries missed by lookups.
#[derive(Debug)]
pub struct DictData {
    pairs: Vec<(Value, Value)>,
    index: HashMap<String, usize>,
}

impl DictData {
    pub fn new() -> Self {
        DictData { pairs: Vec::new(), index: HashMap::new() }
    }

    pub fn from_pairs(pairs: Vec<(Value, Value)>) -> Self {
        let mut d = DictData { pairs, index: HashMap::new() };
        d.rebuild_index();
        d
    }

    fn key_id(key: &Value) -> String {
        // Numeric normalization mirrors num_eq: Bool is Int 0/1 and
        // integral Floats (|f| < 1.5e38) equal the corresponding Int,
        // so they must share an id for index-absence to be sound.
        match key {
            Value::Bool(b) => fmt_value(&Value::Int(if *b { 1 } else { 0 })),
            Value::Float(f) if f.fract() == 0.0 && f.abs() < 1.5e38 => {
                fmt_value(&Value::Int(*f as i128))
            }
            _ => fmt_value(&freeze_key(key)),
        }
    }

    pub fn rebuild_index(&mut self) {
        self.index.clear();
        for (i, (k, _)) in self.pairs.iter().enumerate() {
            self.index.entry(Self::key_id(k)).or_insert(i);
        }
    }

    fn find_pos(&self, key: &Value) -> Option<usize> {
        match self.index.get(&Self::key_id(key)) {
            Some(&pos) => {
                if pos < self.pairs.len() && py_eq(&self.pairs[pos].0, key) {
                    return Some(pos);
                }
                // Stale/colliding entry: fall back to the legacy scan.
                self.pairs.iter().position(|(k, _)| py_eq(k, key))
            }
            None => {
                if self.index.len() == self.pairs.len() {
                    // Index covers every pair (maintained by set /
                    // remove / from_pairs): absence here proves
                    // absence there. This is what makes inserts O(1)
                    // instead of a scan-to-confirm-absence -- the
                    // remaining quadratic after adding the index.
                    None
                } else {
                    self.pairs.iter().position(|(k, _)| py_eq(k, key))
                }
            }
        }
    }

    pub fn get(&self, key: &Value) -> Option<Value> {
        self.find_pos(key).map(|pos| self.pairs[pos].1.clone())
    }

    pub fn contains_key(&self, key: &Value) -> bool {
        self.find_pos(key).is_some()
    }

    /// Insert or replace, matching legacy `dset`: an existing key
    /// keeps its first-inserted key object and position.
    pub fn set(&mut self, key: Value, val: Value) {
        if let Some(pos) = self.find_pos(&key) {
            self.pairs[pos].1 = val;
            let id = Self::key_id(&self.pairs[pos].0);
            self.index.insert(id, pos);
        } else {
            let id = Self::key_id(&key);
            self.index.insert(id, self.pairs.len());
            self.pairs.push((key, val));
        }
    }

    pub fn remove(&mut self, key: &Value) -> bool {
        match self.find_pos(key) {
            Some(pos) => {
                self.pairs.remove(pos);
                self.rebuild_index();
                true
            }
            None => false,
        }
    }
}

impl std::ops::Deref for DictData {
    type Target = Vec<(Value, Value)>;
    fn deref(&self) -> &Self::Target {
        &self.pairs
    }
}

impl std::ops::DerefMut for DictData {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.pairs
    }
}

#[derive(Debug, Clone)]
pub enum Value {
    None,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    List(Rc<RefCell<Vec<Value>>>),
    /// Insertion-ordered string/general pairs, Python-dict style.
    /// Keys are arbitrary hashable Values; struct/task/mutex dicts
    /// use Str keys. `DictData` carries a verified hash index over
    /// the pairs (linear-scan fallback preserves `py_eq` semantics
    /// exactly) so large maps are O(1) per op, not quadratic.
    Dict(Rc<RefCell<DictData>>),
    Range(i128, i128), // [lo, hi)
    Enum(String),
    Closure {
        func: String,
        captures: Rc<RefCell<Vec<(String, Value)>>>,
    },
    Ptr(u64),
}

impl Value {
    pub fn list_new(items: Vec<Value>) -> Value {
        Value::List(Rc::new(RefCell::new(items)))
    }

    pub fn dict_new() -> Value {
        Value::Dict(Rc::new(RefCell::new(DictData::new())))
    }

    pub fn dict_from_pairs(pairs: Vec<(Value, Value)>) -> Value {
        Value::Dict(Rc::new(RefCell::new(DictData::from_pairs(pairs))))
    }

    pub fn dict_from_strs(pairs: Vec<(String, Value)>) -> Value {
        Value::dict_from_pairs(
            pairs.into_iter().map(|(k, v)| (Value::Str(k), v)).collect(),
        )
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Value::None)
    }
}

// ------------------------------------------------------------- dict access
pub fn dget(pairs: &[(Value, Value)], key: &Value) -> Option<Value> {
    pairs.iter().find(|(k, _)| py_eq(k, key)).map(|(_, v)| v.clone())
}

pub fn dset(pairs: &mut Vec<(Value, Value)>, key: Value, val: Value) {
    if let Some(e) = pairs.iter_mut().find(|(k, _)| py_eq(k, &key)) {
        e.1 = val;
    } else {
        pairs.push((key, val));
    }
}

pub fn dget_str(d: &Value, name: &str) -> Option<Value> {
    match d {
        Value::Dict(rc) => rc.borrow().get(&Value::Str(name.to_string())),
        _ => None,
    }
}

pub fn dset_str(d: &Value, name: &str, val: Value) {
    if let Value::Dict(rc) = d {
        rc.borrow_mut().set(Value::Str(name.to_string()), val);
    }
}

pub fn dhas_str(d: &Value, name: &str) -> bool {
    dget_str(d, name).is_some()
}

/// The `__type__` tag of a struct-shaped dict, if a string.
pub fn dtype(d: &Value) -> Option<String> {
    match dget_str(d, "__type__") {
        Some(Value::Str(s)) => Some(s),
        _ => None,
    }
}

pub fn is_task_dict(v: &Value) -> bool {
    matches!(dtype(v), Some(ref t) if t == "Task")
}

pub fn is_mutex_dict(v: &Value) -> bool {
    matches!(dtype(v), Some(ref t) if t == "Mutex")
}

/// `dict(captures)`-style ordered slot storage used by the machine:
/// insertion order preserved, re-set keeps original position.
pub type Slots = Vec<(String, Value)>;

pub fn slot_get(slots: &Slots, name: &str) -> Option<Value> {
    slots.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

pub fn slot_set(slots: &mut Slots, name: &str, val: Value) {
    if let Some(e) = slots.iter_mut().find(|(k, _)| k == name) {
        e.1 = val;
    } else {
        slots.push((name.to_string(), val));
    }
}

// ------------------------------------------------------------- type names
pub fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::None => "NoneType",
        Value::Bool(_) => "bool",
        Value::Int(_) => "int",
        Value::Float(_) => "float",
        Value::Str(_) => "str",
        Value::Bytes(_) => "bytes",
        Value::List(_) => "list",
        Value::Dict(_) => "dict",
        Value::Range(_, _) => "range",
        Value::Enum(_) | Value::Closure { .. } => "tuple",
        Value::Ptr(_) => "PtrVal",
    }
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::None => false,
        Value::Bool(b) => *b,
        Value::Int(i) => *i != 0,
        Value::Float(f) => *f != 0.0,
        Value::Str(s) => !s.is_empty(),
        Value::Bytes(b) => !b.is_empty(),
        Value::List(rc) => !rc.borrow().is_empty(),
        Value::Dict(rc) => !rc.borrow().is_empty(),
        Value::Range(lo, hi) => hi > lo,
        Value::Enum(_) => true,
        Value::Closure { .. } => true,
        Value::Ptr(_) => true,
    }
}

pub fn is_hashable(v: &Value) -> bool {
    match v {
        Value::List(_) | Value::Dict(_) | Value::Closure { .. } => false,
        _ => true,
    }
}

/// Freeze a Map/Set key to its canonical hashable form (mirrors
/// `runtime.py:_freeze`): dicts/lists become tagged tuples
/// ("__frozen_dict__", sorted-pairs) / ("__frozen_list__", elems)
/// encoded as Enum-tagged… actually as List pairs — see below: the
/// frozen forms use `Value::Enum(tag)` is NOT usable, so freezing
/// produces a 2-elem List [Str(tag), List(payload)] for list forms
/// and [Str(tag), List of [k, v] pairs-as-List] for dict forms.
pub fn freeze_key(v: &Value) -> Value {
    match v {
        Value::Dict(rc) => {
            let pairs = rc.borrow();
            let mut items: Vec<Value> = pairs
                .iter()
                .map(|(k, x)| {
                    let kk = freeze_key(k);
                    let xv = freeze_key(x);
                    Value::List(Rc::new(RefCell::new(vec![kk, xv])))
                })
                .collect();
            items.sort_by(|a, b| fmt_value(a).cmp(&fmt_value(b)));
            Value::List(Rc::new(RefCell::new(vec![
                Value::Str("__frozen_dict__".to_string()),
                Value::list_new(items),
            ])))
        }
        Value::List(rc) => {
            let elems = rc.borrow().iter().map(freeze_key).collect();
            Value::List(Rc::new(RefCell::new(vec![
                Value::Str("__frozen_list__".to_string()),
                Value::list_new(elems),
            ])))
        }
        Value::Bytes(b) => Value::List(Rc::new(RefCell::new(vec![
            Value::Str("__frozen_bytes__".to_string()),
            Value::Bytes(b.clone()),
        ]))),
        _ => v.clone(),
    }
}

fn frozen_tag(v: &Value) -> Option<&'static str> {
    if let Value::List(rc) = v {
        let b = rc.borrow();
        if b.len() == 2 {
            if let Value::Str(t) = &b[0] {
                return match t.as_str() {
                    "__frozen_dict__" => Some("__frozen_dict__"),
                    "__frozen_list__" => Some("__frozen_list__"),
                    "__frozen_bytes__" => Some("__frozen_bytes__"),
                    _ => None,
                };
            }
        }
    }
    None
}

pub fn is_frozen_key(v: &Value) -> bool {
    frozen_tag(v).is_some()
}

pub fn thaw_key(v: &Value) -> Value {
    match frozen_tag(v) {
        Some("__frozen_dict__") => {
            if let Value::List(rc) = v {
                let b = rc.borrow();
                if let Value::List(pc) = &b[1] {
                    let pairs: Vec<(Value, Value)> = pc
                        .borrow()
                        .iter()
                        .filter_map(|pair| {
                            if let Value::List(pr) = pair {
                                let pb = pr.borrow();
                                if pb.len() == 2 {
                                    return Some((thaw_key(&pb[0]), thaw_key(&pb[1])));
                                }
                            }
                            None
                        })
                        .collect();
                    return Value::dict_from_pairs(pairs);
                }
            }
            v.clone()
        }
        Some("__frozen_list__") => {
            if let Value::List(rc) = v {
                let b = rc.borrow();
                if let Value::List(ec) = &b[1] {
                    return Value::list_new(ec.borrow().iter().map(thaw_key).collect());
                }
            }
            v.clone()
        }
        Some("__frozen_bytes__") => {
            if let Value::List(rc) = v {
                let b = rc.borrow();
                if let Value::Bytes(bb) = &b[1] {
                    return Value::Bytes(bb.clone());
                }
            }
            v.clone()
        }
        _ => v.clone(),
    }
}

pub fn decode_replace(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Python `s[:n]` (code-point slice).
pub fn str_head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ------------------------------------------------------------- formatting
pub fn fmt_value(v: &Value) -> String {
    fmt_at(v, 0)
}

fn fmt_at(v: &Value, depth: usize) -> String {
    if let Value::Ptr(addr) = v {
        return format!("ptr(0x{:x})", addr);
    }
    if is_task_dict(v) {
        let done = matches!(dget_str(v, "done"), Some(Value::Bool(true)));
        if done {
            return "Task(done)".to_string();
        }
        let st = dget_str(v, "state").unwrap_or(Value::Int(0));
        return format!("Task(state={})", py_str(&st));
    }
    if depth > 8 {
        return "...".to_string();
    }
    match v {
        Value::None => "None".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Enum(name) => name.clone(),
        Value::Float(f) => py_float_repr(*f),
        Value::Str(s) => s.clone(),
        Value::Bytes(b) => decode_replace(b),
        Value::List(rc) => {
            let items = rc.borrow();
            let parts: Vec<String> = items.iter().map(|x| fmt_at(x, depth + 1)).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Dict(rc) => {
            let pairs = rc.borrow();
            let parts: Vec<String> = pairs
                .iter()
                .filter(|(k, _)| !matches!(k, Value::Str(s) if s == "__type__"))
                .map(|(k, x)| {
                    let ks = if is_frozen_key(k) {
                        fmt_at(&thaw_key(k), depth + 1)
                    } else {
                        py_str(k)
                    };
                    format!("{}: {}", ks, fmt_at(x, depth + 1))
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        _ => py_str(v),
    }
}

/// Python `str(v)`.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        _ => py_repr(v),
    }
}

/// Python `repr(v)`.
pub fn py_repr(v: &Value) -> String {
    repr_at(v, 0)
}

fn repr_at(v: &Value, depth: usize) -> String {
    if depth > 200 {
        return "...".to_string();
    }
    match v {
        Value::None => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Int(i) => format!("{}", i),
        Value::Float(f) => py_float_repr(*f),
        Value::Str(s) => py_str_repr(s),
        Value::Bytes(b) => bytes_repr(b),
        Value::List(rc) => {
            let items = rc.borrow();
            let parts: Vec<String> = items.iter().map(|x| repr_at(x, depth + 1)).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Dict(rc) => {
            let pairs = rc.borrow();
            let parts: Vec<String> = pairs
                .iter()
                .map(|(k, x)| {
                    let tk = if is_frozen_key(k) { thaw_key(k) } else { k.clone() };
                    format!("{}: {}", repr_at(&tk, depth + 1), repr_at(x, depth + 1))
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::Range(lo, hi) => format!("range({}, {})", lo, hi),
        Value::Enum(name) => format!("('__enum__', {})", py_str_repr(name)),
        Value::Closure { func, captures } => {
            let caps: Vec<(Value, Value)> = captures
                .borrow()
                .iter()
                .map(|(k, val)| (Value::Str(k.clone()), val.clone()))
                .collect();
            format!(
                "('__closure__', {}, {})",
                py_str_repr(func),
                repr_at(&Value::dict_from_pairs(caps), depth + 1)
            )
        }
        Value::Ptr(addr) => format!("ptr(0x{:x})", addr),
    }
}

pub fn bytes_repr(b: &[u8]) -> String {
    let has_single = b.contains(&b'\'');
    let has_double = b.contains(&b'"');
    let quote = if has_single && !has_double { b'"' } else { b'\'' };
    let mut out = String::from("b");
    out.push(quote as char);
    for &c in b {
        match c {
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'\\' => out.push_str("\\\\"),
            x if x == quote => {
                out.push('\\');
                out.push(quote as char);
            }
            0x20..=0x7e => out.push(c as char),
            _ => out.push_str(&format!("\\x{:02x}", c)),
        }
    }
    out.push(quote as char);
    out
}

/// Python tuple `repr` of an argument tuple (replay-mismatch text).
pub fn py_tuple_repr(args: &[Value]) -> String {
    let parts: Vec<String> = args.iter().map(py_repr).collect();
    match parts.len() {
        0 => "()".to_string(),
        1 => format!("({},)", parts[0]),
        _ => format!("({})", parts.join(", ")),
    }
}

// ------------------------------------------------------------- equality
fn int_float_eq(i: i128, f: f64) -> bool {
    if f.is_nan() || f.fract() != 0.0 {
        return false;
    }
    if f.abs() >= 1.5e38 {
        return false;
    }
    (f as i128) == i
}

fn num_pair(a: &Value, b: &Value) -> Option<(Result<i128, f64>, Result<i128, f64>)> {
    fn as_num(v: &Value) -> Option<Result<i128, f64>> {
        match v {
            Value::Int(i) => Some(Ok(*i)),
            Value::Bool(x) => Some(Ok(if *x { 1 } else { 0 })),
            Value::Float(f) => Some(Err(*f)),
            _ => None,
        }
    }
    Some((as_num(a)?, as_num(b)?))
}

fn num_eq(a: &Value, b: &Value) -> Option<bool> {
    let (x, y) = num_pair(a, b)?;
    Some(match (x, y) {
        (Ok(i), Ok(j)) => i == j,
        (Err(f), Err(g)) => f == g,
        (Ok(i), Err(f)) => int_float_eq(i, f),
        (Err(f), Ok(i)) => int_float_eq(i, f),
    })
}

pub fn py_eq(a: &Value, b: &Value) -> bool {
    py_eq_at(a, b, 0)
}

fn py_eq_at(a: &Value, b: &Value, depth: usize) -> bool {
    if depth > 500 {
        return false;
    }
    // identity shortcut (CPython PyObject_RichCompareBool)
    match (a, b) {
        (Value::List(x), Value::List(y)) if Rc::ptr_eq(x, y) => return true,
        (Value::Dict(x), Value::Dict(y)) if Rc::ptr_eq(x, y) => return true,
        _ => {}
    }
    if let Some(eq) = num_eq(a, b) {
        return eq;
    }
    match (a, b) {
        (Value::None, Value::None) => true,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bytes(x), Value::Bytes(y)) => x == y,
        (Value::Enum(x), Value::Enum(y)) => x == y,
        (Value::Ptr(x), Value::Ptr(y)) => x == y,
        (Value::Range(l1, h1), Value::Range(l2, h2)) => l1 == l2 && h1 == h2,
        (Value::List(x), Value::List(y)) => {
            let xb = x.borrow();
            let yb = y.borrow();
            xb.len() == yb.len() && xb.iter().zip(yb.iter()).all(|(p, q)| py_eq_at(p, q, depth + 1))
        }
        (Value::Dict(x), Value::Dict(y)) => {
            let xb = x.borrow();
            let yb = y.borrow();
            if xb.len() != yb.len() {
                return false;
            }
            xb.iter().all(|(k, v)| match dget(&yb, k) {
                Some(w) => py_eq_at(v, &w, depth + 1),
                None => false,
            })
        }
        (Value::Closure { func: f1, captures: c1 }, Value::Closure { func: f2, captures: c2 }) => {
            f1 == f2 && {
                let b1 = c1.borrow();
                let b2 = c2.borrow();
                b1.len() == b2.len()
                    && b1.iter().all(|(k, v)| {
                        b2.iter()
                            .find(|(k2, _)| k2 == k)
                            .map(|(_, w)| py_eq_at(v, w, depth + 1))
                            .unwrap_or(false)
                    })
            }
        }
        _ => false,
    }
}

/// Python `<` semantics; Err(msg) is the CPython TypeError text.
/// NaN involvement yields Ok(false) for every ordering op, handled
/// by the caller via `py_compare_op`.
pub fn py_lt(a: &Value, b: &Value) -> Result<bool, String> {
    py_cmp_at(a, b, 0).map(|o| o == Ordering::Less)
}

fn py_cmp_at(a: &Value, b: &Value, depth: usize) -> Result<Ordering, String> {
    if depth > 500 {
        return Ok(Ordering::Equal);
    }
    if let Some((x, y)) = num_pair(a, b) {
        return Ok(match (x, y) {
            (Ok(i), Ok(j)) => i.cmp(&j),
            (Err(f), Err(g)) => f.partial_cmp(&g).unwrap_or(Ordering::Equal),
            (Ok(i), Err(f)) => cmp_int_float(i, f),
            (Err(f), Ok(i)) => cmp_int_float(i, f).reverse(),
        });
    }
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => Ok(x.cmp(y)),
        (Value::Bytes(x), Value::Bytes(y)) => Ok(x.cmp(y)),
        (Value::List(x), Value::List(y)) => {
            let xb = x.borrow();
            let yb = y.borrow();
            for (p, q) in xb.iter().zip(yb.iter()) {
                if !py_eq_at(p, q, depth + 1) {
                    return py_cmp_at(p, q, depth + 1);
                }
            }
            Ok(xb.len().cmp(&yb.len()))
        }
        (Value::Enum(x), Value::Enum(y)) => {
            // tuple compare: ('__enum__', x) vs ('__enum__', y)
            Ok(x.cmp(y))
        }
        _ => Err(format!(
            "'<' not supported between instances of '{}' and '{}'",
            py_type_name(a),
            py_type_name(b)
        )),
    }
}

fn cmp_int_float(i: i128, f: f64) -> Ordering {
    if f.is_nan() {
        return Ordering::Less; // arbitrary; callers screen NaN
    }
    if f == f64::INFINITY {
        return Ordering::Less;
    }
    if f == f64::NEG_INFINITY {
        return Ordering::Greater;
    }
    if f.fract() == 0.0 && f.abs() < 1.5e38 {
        return i.cmp(&(f as i128));
    }
    // compare i with floor(f) / fractional part
    let fl = f.floor();
    if fl.abs() < 1.5e38 {
        let fi = fl as i128;
        match i.cmp(&fi) {
            Ordering::Equal => Ordering::Less, // i == floor(f) < f (non-integral)
            other => other,
        }
    } else if f > 0.0 {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

/// Full ordering-op result with Python NaN behaviour.
pub fn py_compare_op(op: &str, a: &Value, b: &Value) -> Result<Value, String> {
    match op {
        "==" => Ok(Value::Bool(py_eq(a, b))),
        "!=" => Ok(Value::Bool(!py_eq(a, b))),
        "<" | "<=" | ">" | ">=" => {
            if let Some((x, y)) = num_pair(a, b) {
                let nan = matches!(x, Err(f) if f.is_nan()) || matches!(y, Err(f) if f.is_nan());
                if nan {
                    return Ok(Value::Bool(false));
                }
            }
            let lt = py_lt(a, b)?;
            let eq = py_eq(a, b);
            Ok(Value::Bool(match op {
                "<" => lt,
                "<=" => lt || eq,
                ">" => !lt && !eq,
                _ => !lt || eq,
            }))
        }
        _ => Err(format!("unknown compare op '{}'", op)),
    }
}

// ------------------------------------------------------------- sequences
pub fn py_len(v: &Value) -> Result<i128, String> {
    match v {
        Value::Str(s) => Ok(s.chars().count() as i128),
        Value::Bytes(b) => Ok(b.len() as i128),
        Value::List(rc) => Ok(rc.borrow().len() as i128),
        Value::Dict(rc) => Ok(rc.borrow().len() as i128),
        Value::Range(lo, hi) => Ok((*hi - *lo).max(0)),
        Value::Enum(_) => Ok(2),
        Value::Closure { .. } => Ok(3),
        _ => Err(format!("object of type '{}' has no len()", py_type_name(v))),
    }
}

pub fn py_iter(v: &Value) -> Result<Vec<Value>, String> {
    match v {
        Value::List(rc) => Ok(rc.borrow().clone()),
        Value::Str(s) => Ok(s.chars().map(|c| Value::Str(c.to_string())).collect()),
        Value::Bytes(b) => Ok(b.iter().map(|x| Value::Int(*x as i128)).collect()),
        Value::Dict(rc) => Ok(rc
            .borrow()
            .iter()
            .map(|(k, _)| if is_frozen_key(k) { thaw_key(k) } else { k.clone() })
            .collect()),
        Value::Range(lo, hi) => Ok((*lo..*hi).map(Value::Int).collect()),
        Value::Enum(name) => Ok(vec![Value::Str("__enum__".to_string()), Value::Str(name.clone())]),
        Value::Closure { func, captures } => Ok(vec![
            Value::Str("__closure__".to_string()),
            Value::Str(func.clone()),
            Value::dict_from_strs(captures.borrow().clone()),
        ]),
        _ => Err(format!("'{}' object is not iterable", py_type_name(v))),
    }
}

/// Python `item in container`.
pub fn py_contains(container: &Value, item: &Value) -> Result<bool, String> {
    match container {
        Value::List(rc) => Ok(rc.borrow().iter().any(|x| py_eq(x, item))),
        Value::Str(s) => match item {
            Value::Str(sub) => Ok(sub.is_empty() || s.contains(sub.as_str())),
            _ => Err(format!(
                "'in <string>' requires string as left operand, not {}",
                py_type_name(item)
            )),
        },
        Value::Bytes(b) => match item {
            Value::Int(i) => Ok(*i >= 0 && *i < 256 && b.contains(&(*i as u8))),
            Value::Bool(x) => Ok(b.contains(&(*x as u8))),
            Value::Bytes(sub) => {
                if sub.is_empty() {
                    Ok(true)
                } else if sub.len() > b.len() {
                    Ok(false)
                } else {
                    Ok(b.windows(sub.len()).any(|w| w == sub.as_slice()))
                }
            }
            _ => Err(format!("a bytes-like object is required, not '{}'", py_type_name(item))),
        },
        Value::Dict(rc) => {
            if !is_hashable(item) {
                return Err(format!("unhashable type: '{}'", py_type_name(item)));
            }
            Ok(rc.borrow().get(item).is_some())
        }
        Value::Range(lo, hi) => Ok(match item {
            Value::Int(i) => i >= lo && i < hi,
            Value::Bool(x) => {
                let i = if *x { 1 } else { 0 };
                i >= *lo && i < *hi
            }
            Value::Float(f) => {
                f.is_finite() && f.fract() == 0.0 && *f >= *lo as f64 && *f < *hi as f64
            }
            _ => false,
        }),
        Value::Enum(_) | Value::Closure { .. } => {
            Ok(py_iter(container)?.iter().any(|x| py_eq(x, item)))
        }
        _ => Err(format!("argument of type '{}' is not iterable", py_type_name(container))),
    }
}

/// Python `arr[idx]` (contracts `_eval` index) — Err is CPython text.
pub fn py_index(arr: &Value, idx: &Value) -> Result<Value, String> {
    fn intlike(v: &Value) -> Option<i128> {
        match v {
            Value::Int(i) => Some(*i),
            Value::Bool(b) => Some(if *b { 1 } else { 0 }),
            _ => None,
        }
    }
    match arr {
        Value::List(rc) => {
            let i = intlike(idx).ok_or_else(|| {
                format!("list indices must be integers or slices, not {}", py_type_name(idx))
            })?;
            let items = rc.borrow();
            let n = items.len() as i128;
            let j = if i < 0 { i + n } else { i };
            if j < 0 || j >= n {
                return Err("list index out of range".to_string());
            }
            Ok(items[j as usize].clone())
        }
        Value::Str(s) => {
            let i = intlike(idx).ok_or_else(|| {
                format!("string indices must be integers, not {}", py_type_name(idx))
            })?;
            let chars: Vec<char> = s.chars().collect();
            let n = chars.len() as i128;
            let j = if i < 0 { i + n } else { i };
            if j < 0 || j >= n {
                return Err("string index out of range".to_string());
            }
            Ok(Value::Str(chars[j as usize].to_string()))
        }
        Value::Bytes(b) => {
            let i = intlike(idx).ok_or_else(|| {
                format!("indices must be integers or slices, not {}", py_type_name(idx))
            })?;
            let n = b.len() as i128;
            let j = if i < 0 { i + n } else { i };
            if j < 0 || j >= n {
                return Err("index out of range".to_string());
            }
            Ok(Value::Int(b[j as usize] as i128))
        }
        Value::Dict(rc) => {
            if !is_hashable(idx) {
                return Err(format!("unhashable type: '{}'", py_type_name(idx)));
            }
            match rc.borrow().get(idx) {
                Some(v) => Ok(v),
                None => Err(py_repr(idx)),
            }
        }
        Value::Range(lo, hi) => {
            let i = intlike(idx).ok_or_else(|| {
                format!("'{}' object cannot be interpreted as an integer", py_type_name(idx))
            })?;
            let n = hi - lo;
            let j = if i < 0 { i + n } else { i };
            if j < 0 || j >= n {
                return Err("range object index out of range".to_string());
            }
            Ok(Value::Int(lo + j))
        }
        Value::Enum(_) | Value::Closure { .. } => {
            let i = intlike(idx).ok_or_else(|| {
                format!("tuple indices must be integers or slices, not {}", py_type_name(idx))
            })?;
            let elems = py_iter(arr)?;
            let n = elems.len() as i128;
            let j = if i < 0 { i + n } else { i };
            if j < 0 || j >= n {
                return Err("tuple index out of range".to_string());
            }
            Ok(elems[j as usize].clone())
        }
        _ => Err(format!("'{}' object is not subscriptable", py_type_name(arr))),
    }
}

// ------------------------------------------------------------- coercions
fn parse_int_literal(s: &str) -> Option<i128> {
    // Python int(str): strip ws, optional sign, digits with single
    // underscores between digits (ASCII digits approximation).
    let t = s.trim();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1i128, rest),
        None => (1i128, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i128 = 0;
    let mut prev_underscore = true; // leading underscore invalid
    let mut last = false;
    for c in digits.chars() {
        if c == '_' {
            if prev_underscore {
                return None;
            }
            prev_underscore = true;
            last = false;
            continue;
        }
        let d = c.to_digit(10)? as i128;
        value = value
            .checked_mul(10)
            .and_then(|v| if sign < 0 { v.checked_sub(d) } else { v.checked_add(d) })
            .unwrap_or(if sign < 0 { i128::MIN } else { i128::MAX });
        prev_underscore = false;
        last = true;
    }
    if !last {
        return None;
    }
    Some(value)
}

/// Python `int(v)`; Err is the CPython exception text.
pub fn py_int(v: &Value) -> Result<i128, String> {
    match v {
        Value::Int(i) => Ok(*i),
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::Float(f) => {
            if f.is_nan() {
                Err("cannot convert float NaN to integer".to_string())
            } else if f.is_infinite() {
                Err("cannot convert float infinity to integer".to_string())
            } else {
                Ok(*f as i128)
            }
        }
        Value::Str(s) => parse_int_literal(s)
            .ok_or_else(|| format!("invalid literal for int() with base 10: {}", py_str_repr(s))),
        Value::Bytes(b) => {
            let s = decode_replace(b);
            parse_int_literal(&s)
                .ok_or_else(|| format!("invalid literal for int() with base 10: {}", bytes_repr(b)))
        }
        _ => Err(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            py_type_name(v)
        )),
    }
}

/// Python `float(v)`; Err is the CPython exception text.
pub fn py_float(v: &Value) -> Result<f64, String> {
    match v {
        Value::Float(f) => Ok(*f),
        Value::Int(i) => Ok(*i as f64),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::Str(s) => parse_float_literal(s)
            .ok_or_else(|| format!("could not convert string to float: {}", py_str_repr(s))),
        Value::Bytes(b) => parse_float_literal(&decode_replace(b))
            .ok_or_else(|| format!("could not convert string to float: {}", bytes_repr(b))),
        _ => Err(format!(
            "float() argument must be a string or a real number, not '{}'",
            py_type_name(v)
        )),
    }
}

fn parse_float_literal(s: &str) -> Option<f64> {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    match lower.as_str() {
        "inf" | "+inf" | "infinity" | "+infinity" => return Some(f64::INFINITY),
        "-inf" | "-infinity" => return Some(f64::NEG_INFINITY),
        "nan" | "+nan" | "-nan" => return Some(f64::NAN),
        _ => {}
    }
    // validate underscores as in int literals, then strip them
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    if body.is_empty() {
        return None;
    }
    let mut prev_underscore = true;
    let mut any_digit = false;
    let mut clean = String::with_capacity(t.len());
    for (idx, c) in t.chars().enumerate() {
        if c == '_' {
            if prev_underscore || idx + 1 >= t.len() {
                return None;
            }
            prev_underscore = true;
            continue;
        }
        if c.is_ascii_digit() {
            any_digit = true;
            prev_underscore = false;
        }
        clean.push(c);
    }
    if !any_digit || prev_underscore {
        return None;
    }
    clean.parse::<f64>().ok()
}

// ------------------------------------------------------------- arithmetic
enum Num {
    I(i128),
    F(f64),
}

fn as_num(v: &Value) -> Option<Num> {
    match v {
        Value::Int(i) => Some(Num::I(*i)),
        Value::Bool(b) => Some(Num::I(if *b { 1 } else { 0 })),
        Value::Float(f) => Some(Num::F(*f)),
        _ => None,
    }
}

fn num_pair2(a: &Value, b: &Value) -> Option<(Num, Num)> {
    Some((as_num(a)?, as_num(b)?))
}

fn num_to_f64(n: &Num) -> f64 {
    match n {
        Num::I(i) => *i as f64,
        Num::F(f) => *f,
    }
}

fn unsupported(op: &str, a: &Value, b: &Value) -> String {
    format!(
        "unsupported operand type(s) for {}: '{}' and '{}'",
        op,
        py_type_name(a),
        py_type_name(b)
    )
}

/// Python `a + b` — Err is the CPython TypeError text.
pub fn py_add(a: &Value, b: &Value) -> Result<Value, String> {
    if let Some((x, y)) = num_pair2(a, b) {
        return Ok(match (x, y) {
            (Num::I(i), Num::I(j)) => Value::Int(i.wrapping_add(j)),
            (x, y) => Value::Float(num_to_f64(&x) + num_to_f64(&y)),
        });
    }
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => Ok(Value::Str(format!("{}{}", x, y))),
        (Value::Bytes(x), Value::Bytes(y)) => {
            let mut out = x.clone();
            out.extend_from_slice(y);
            Ok(Value::Bytes(out))
        }
        (Value::List(x), Value::List(y)) => {
            let mut out = x.borrow().clone();
            out.extend(y.borrow().iter().cloned());
            Ok(Value::list_new(out))
        }
        _ => Err(unsupported("+", a, b)),
    }
}

pub fn py_sub(a: &Value, b: &Value) -> Result<Value, String> {
    if let Some((x, y)) = num_pair2(a, b) {
        return Ok(match (x, y) {
            (Num::I(i), Num::I(j)) => Value::Int(i.wrapping_sub(j)),
            (x, y) => Value::Float(num_to_f64(&x) - num_to_f64(&y)),
        });
    }
    Err(unsupported("-", a, b))
}

pub fn py_mul(a: &Value, b: &Value) -> Result<Value, String> {
    if let Some((x, y)) = num_pair2(a, b) {
        return Ok(match (x, y) {
            (Num::I(i), Num::I(j)) => Value::Int(i.wrapping_mul(j)),
            (x, y) => Value::Float(num_to_f64(&x) * num_to_f64(&y)),
        });
    }
    fn seq_repeat(seq: &Value, n: i128) -> Value {
        if n <= 0 {
            return match seq {
                Value::Str(_) => Value::Str(String::new()),
                Value::Bytes(_) => Value::Bytes(Vec::new()),
                _ => Value::list_new(Vec::new()),
            };
        }
        let n = n as usize;
        match seq {
            Value::Str(s) => Value::Str(s.repeat(n)),
            Value::Bytes(b) => Value::Bytes(b.repeat(n)),
            Value::List(rc) => {
                let items = rc.borrow();
                let mut out = Vec::with_capacity(items.len() * n);
                for _ in 0..n {
                    out.extend(items.iter().cloned());
                }
                Value::list_new(out)
            }
            _ => unreachable!(),
        }
    }
    fn is_seq(v: &Value) -> bool {
        matches!(v, Value::Str(_) | Value::Bytes(_) | Value::List(_))
    }
    fn intlike(v: &Value) -> Option<i128> {
        match v {
            Value::Int(i) => Some(*i),
            Value::Bool(b) => Some(if *b { 1 } else { 0 }),
            _ => None,
        }
    }
    if is_seq(a) {
        return match intlike(b) {
            Some(n) => Ok(seq_repeat(a, n)),
            None => Err(format!(
                "can't multiply sequence by non-int of type '{}'",
                py_type_name(b)
            )),
        };
    }
    if is_seq(b) {
        return match intlike(a) {
            Some(n) => Ok(seq_repeat(b, n)),
            None => Err(format!(
                "can't multiply sequence by non-int of type '{}'",
                py_type_name(a)
            )),
        };
    }
    Err(unsupported("*", a, b))
}

/// Python true division `/`.
pub fn py_truediv(a: &Value, b: &Value) -> Result<Value, String> {
    if let Some((x, y)) = num_pair2(a, b) {
        let (xf, yf) = (num_to_f64(&x), num_to_f64(&y));
        if yf == 0.0 {
            let both_int = matches!(x, Num::I(_)) && matches!(y, Num::I(_));
            return Err(if both_int {
                "division by zero".to_string()
            } else {
                "float division by zero".to_string()
            });
        }
        return Ok(Value::Float(xf / yf));
    }
    Err(unsupported("/", a, b))
}

/// Python `%` (sign follows divisor; str/bytes printf).
pub fn py_mod(a: &Value, b: &Value) -> Result<Value, String> {
    match a {
        Value::Str(_) => py_str_mod(a, b),
        Value::Bytes(raw) => {
            let f: String = raw.iter().map(|&c| c as char).collect();
            match py_str_mod(&Value::Str(f), b) {
                Ok(Value::Str(s)) => Ok(Value::Bytes(
                    s.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'?' }).collect(),
                )),
                Ok(other) => Ok(other),
                Err(e) => Err(e),
            }
        }
        _ => {
            if let Some((x, y)) = num_pair2(a, b) {
                return Ok(match (x, y) {
                    (Num::I(i), Num::I(j)) => {
                        if j == 0 {
                            return Err("integer modulo by zero".to_string());
                        }
                        Value::Int(i.rem_euclid(j))
                    }
                    (x, y) => {
                        let (xf, yf) = (num_to_f64(&x), num_to_f64(&y));
                        if yf == 0.0 {
                            return Err("float modulo".to_string());
                        }
                        Value::Float(xf.rem_euclid(yf))
                    }
                });
            }
            Err(unsupported("%", a, b))
        }
    }
}

pub fn py_bitand(a: &Value, b: &Value) -> Result<Value, String> {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => Ok(Value::Bool(*x && *y)),
        _ => {
            if let (Some(Num::I(i)), Some(Num::I(j))) = (as_num(a), as_num(b)) {
                Ok(Value::Int(i & j))
            } else {
                Err(unsupported("&", a, b))
            }
        }
    }
}

pub fn py_bitxor(a: &Value, b: &Value) -> Result<Value, String> {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => Ok(Value::Bool(*x ^ *y)),
        _ => {
            if let (Some(Num::I(i)), Some(Num::I(j))) = (as_num(a), as_num(b)) {
                Ok(Value::Int(i ^ j))
            } else {
                Err(unsupported("^", a, b))
            }
        }
    }
}

/// Python `a op b` for the operators contracts accept (raw semantics).
pub fn py_binop_raw(op: &str, a: &Value, b: &Value) -> Result<Value, String> {
    match op {
        "+" => py_add(a, b),
        "-" => py_sub(a, b),
        "*" => py_mul(a, b),
        "/" => py_truediv(a, b),
        "%" => py_mod(a, b),
        "&" => py_bitand(a, b),
        "^" => py_bitxor(a, b),
        "==" | "!=" | "<" | "<=" | ">" | ">=" => py_compare_op(op, a, b),
        _ => Err(format!("__unknown_op__:{}", op)),
    }
}

// ------------------------------------------------------------- %-format
fn format_args(arg: &Value) -> Vec<Value> {
    match arg {
        Value::Enum(name) => vec![Value::Str("__enum__".to_string()), Value::Str(name.clone())],
        Value::Closure { func, captures } => vec![
            Value::Str("__closure__".to_string()),
            Value::Str(func.clone()),
            Value::dict_from_strs(captures.borrow().clone()),
        ],
        _ => vec![arg.clone()],
    }
}

struct FmtSpec {
    key: Option<String>,
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
    alt: bool,
    width: Option<i128>,
    prec: Option<i128>,
    conv: char,
}

fn pad_signed(sign: &str, body: &str, width: Option<i128>, left: bool, zero: bool) -> String {
    let w = width.unwrap_or(0) as usize;
    let total = sign.len() + body.len();
    if width.is_none() || total >= w {
        return format!("{}{}", sign, body);
    }
    let padn = w - total;
    if left {
        format!("{}{}{}", sign, body, " ".repeat(padn))
    } else if zero {
        format!("{}{}{}", sign, "0".repeat(padn), body)
    } else {
        format!("{}{}{}", " ".repeat(padn), sign, body)
    }
}

fn pad_plain(s: &str, spec: &FmtSpec) -> String {
    let w = spec.width.unwrap_or(0) as usize;
    let len = s.chars().count();
    if spec.width.is_none() || len >= w {
        return s.to_string();
    }
    let padn = w - len;
    if spec.left {
        format!("{}{}", s, " ".repeat(padn))
    } else if spec.zero {
        format!("{}{}", "0".repeat(padn), s)
    } else {
        format!("{}{}", " ".repeat(padn), s)
    }
}

fn fmt_int_body(spec: &FmtSpec, value: i128) -> String {
    let neg = value < 0;
    let mag = value.unsigned_abs();
    let mut digits = match spec.conv {
        'x' => format!("{:x}", mag),
        'X' => format!("{:X}", mag),
        'o' => format!("{:o}", mag),
        _ => format!("{}", mag),
    };
    if let Some(p) = spec.prec {
        let p = p as usize;
        if value == 0 && p == 0 {
            digits = String::new();
        } else if digits.len() < p {
            digits = format!("{}{}", "0".repeat(p - digits.len()), digits);
        }
    }
    let mut prefix = String::new();
    if neg {
        prefix.push('-');
    } else if ['d', 'i', 'u'].contains(&spec.conv) {
        if spec.plus {
            prefix.push('+');
        } else if spec.space {
            prefix.push(' ');
        }
    }
    if spec.alt {
        match spec.conv {
            'x' => prefix.push_str("0x"),
            'X' => prefix.push_str("0X"),
            'o' => prefix.push_str("0o"),
            _ => {}
        }
    }
    let zero = spec.zero && spec.prec.is_none();
    pad_signed(&prefix, &digits, spec.width, spec.left, zero)
}

fn fmt_float_body(spec: &FmtSpec, v: f64, conv: char) -> String {
    let upper = conv == 'F' || conv == 'E' || conv == 'G';
    let body = match conv {
        'f' | 'F' => {
            if v.is_nan() {
                if upper { "NAN".to_string() } else { "nan".to_string() }
            } else if v.is_infinite() {
                if upper { "INF".to_string() } else { "inf".to_string() }
            } else {
                format!("{:.*}", spec.prec.unwrap_or(6).max(0) as usize, v.abs())
            }
        }
        'e' | 'E' => {
            if v.is_nan() {
                if upper { "NAN".to_string() } else { "nan".to_string() }
            } else if v.is_infinite() {
                if upper { "INF".to_string() } else { "inf".to_string() }
            } else {
                let p = spec.prec.unwrap_or(6).max(0) as usize;
                let raw = format!("{:.*e}", p, v.abs());
                let (mant, exp) = raw.split_once('e').unwrap();
                let e: i32 = exp.parse().unwrap_or(0);
                let esign = if e < 0 { "-" } else { "+" };
                let mut m = mant.to_string();
                if spec.alt && !m.contains('.') {
                    m.push('.');
                }
                format!("{}e{}{:02}", m, esign, e.abs())
            }
        }
        _ => {
            // 'g' / 'G'
            if v.is_nan() {
                if upper { "NAN".to_string() } else { "nan".to_string() }
            } else if v.is_infinite() {
                if upper { "INF".to_string() } else { "inf".to_string() }
            } else {
                let mut p = spec.prec.unwrap_or(6);
                if p == 0 {
                    p = 1;
                }
                let p = p.max(1) as usize;
                let av = v.abs();
                let exp = if av == 0.0 { 0 } else { av.log10().floor() as i32 };
                let mut s = if exp < -4 || exp >= p as i32 {
                    let raw = format!("{:.*e}", p - 1, av);
                    let (mant, ex) = raw.split_once('e').unwrap();
                    let e: i32 = ex.parse().unwrap_or(0);
                    let esign = if e < 0 { "-" } else { "+" };
                    format!("{}e{}{:02}", mant, esign, e.abs())
                } else {
                    let decimals = (p as i32 - 1 - exp).max(0) as usize;
                    format!("{:.*}", decimals, av)
                };
                if !spec.alt {
                    // strip trailing zeros in mantissa
                    let (mant, suffix) = match s.find('e') {
                        Some(idx) => (s[..idx].to_string(), s[idx..].to_string()),
                        None => (s.clone(), String::new()),
                    };
                    let mant = if mant.contains('.') {
                        let t = mant.trim_end_matches('0').trim_end_matches('.').to_string();
                        t
                    } else {
                        mant
                    };
                    s = format!("{}{}", mant, suffix);
                }
                if upper {
                    s = s.to_ascii_uppercase();
                }
                s
            }
        }
    };
    let neg = v.is_sign_negative() && !(v.is_nan());
    let sign = if neg {
        "-"
    } else if spec.plus {
        "+"
    } else if spec.space {
        " "
    } else {
        ""
    };
    // zero padding applies to finite numeric bodies
    let zero = spec.zero && !body.eq_ignore_ascii_case("inf") && !body.eq_ignore_ascii_case("nan");
    pad_signed(sign, &body, spec.width, spec.left, zero)
}

/// Python `fmt % arg`.
pub fn py_str_mod(fmt_v: &Value, arg: &Value) -> Result<Value, String> {
    let fmt = match fmt_v {
        Value::Str(s) => s.clone(),
        _ => unreachable!(),
    };
    let chars: Vec<char> = fmt.chars().collect();
    let is_mapping_arg = matches!(arg, Value::Dict(_));
    let mut args = format_args(arg);
    let mut argi = 0usize;
    let mut out = String::new();
    let mut i = 0usize;
    // track whether any mapping-style spec appeared
    let mut saw_mapping = false;
    let mut saw_positional = false;
    while i < chars.len() {
        let c = chars[i];
        if c != '%' {
            out.push(c);
            i += 1;
            continue;
        }
        let spec_start = i;
        i += 1;
        if i >= chars.len() {
            return Err("incomplete format".to_string());
        }
        if chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        let mut spec = FmtSpec {
            key: None,
            left: false,
            plus: false,
            space: false,
            zero: false,
            alt: false,
            width: None,
            prec: None,
            conv: '?',
        };
        if chars[i] == '(' {
            // mapping key
            let mut key = String::new();
            i += 1;
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == ')' {
                    closed = true;
                    i += 1;
                    break;
                }
                key.push(chars[i]);
                i += 1;
            }
            if !closed {
                return Err("incomplete format key".to_string());
            }
            if strings_contain_paren(&key) {
                // CPython: "not enough arguments for format string" if no mapping
            }
            spec.key = Some(key);
            saw_mapping = true;
        }
        while i < chars.len() && "#0- +".contains(chars[i]) {
            match chars[i] {
                '#' => spec.alt = true,
                '0' => spec.zero = true,
                '-' => spec.left = true,
                ' ' => spec.space = true,
                '+' => spec.plus = true,
                _ => {}
            }
            i += 1;
        }
        // width
        if i < chars.len() && chars[i] == '*' {
            i += 1;
            let v = next_arg(&mut args, &mut argi, is_mapping_arg)?;
            let w = py_int(&v).map_err(|_| "an integer is required for the width".to_string())?;
            if w < 0 {
                spec.left = true;
                spec.width = Some(-w);
            } else {
                spec.width = Some(w);
            }
            saw_positional = true;
        } else {
            let mut w: Option<i128> = None;
            while i < chars.len() && chars[i].is_ascii_digit() {
                w = Some(w.unwrap_or(0) * 10 + (chars[i] as i128 - '0' as i128));
                i += 1;
            }
            spec.width = w;
        }
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            if i < chars.len() && chars[i] == '*' {
                i += 1;
                let v = next_arg(&mut args, &mut argi, is_mapping_arg)?;
                let p = py_int(&v)
                    .map_err(|_| "an integer is required for the precision".to_string())?;
                spec.prec = Some(if p < 0 { 0 } else { p });
                saw_positional = true;
            } else {
                let mut p: i128 = 0;
                let mut any = false;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    p = p * 10 + (chars[i] as i128 - '0' as i128);
                    any = true;
                    i += 1;
                }
                spec.prec = Some(if any { p } else { 0 });
            }
        }
        // length modifiers (ignored)
        while i < chars.len() && "hlL".contains(chars[i]) {
            i += 1;
        }
        if i >= chars.len() {
            return Err("incomplete format".to_string());
        }
        let conv = chars[i];
        spec.conv = conv;
        i += 1;
        if !"diouxXeEfFgGrsca".contains(conv) && conv != 'u' {
            return Err(format!(
                "unsupported format character '{}' ({:#x}) at index {}",
                conv, conv as u32, spec_start as i128 + 1
            ));
        }
        // fetch value
        let value: Value = if let Some(key) = &spec.key {
            if !is_mapping_arg {
                return Err("format requires a mapping".to_string());
            }
            match dget_str(arg, key) {
                Some(v) => v,
                None => return Err(py_str_repr(key)),
            }
        } else {
            saw_positional = true;
            next_arg(&mut args, &mut argi, is_mapping_arg)?
        };
        let rendered = render_spec(&spec, &value)?;
        out.push_str(&rendered);
    }
    if saw_mapping && !is_mapping_arg {
        return Err("format requires a mapping".to_string());
    }
    if !is_mapping_arg && saw_positional && argi < args.len() {
        return Err("not all arguments converted during string formatting".to_string());
    }
    let _ = saw_mapping;
    Ok(Value::Str(out))
}

fn strings_contain_paren(_s: &str) -> bool {
    false
}

fn next_arg(args: &mut Vec<Value>, argi: &mut usize, is_mapping: bool) -> Result<Value, String> {
    if is_mapping {
        return Err("not enough arguments for format string".to_string());
    }
    if *argi >= args.len() {
        return Err("not enough arguments for format string".to_string());
    }
    let v = args[*argi].clone();
    *argi += 1;
    Ok(v)
}

fn render_spec(spec: &FmtSpec, value: &Value) -> Result<String, String> {
    match spec.conv {
        's' => {
            let mut s = py_str(value);
            if let Some(p) = spec.prec {
                s = s.chars().take(p.max(0) as usize).collect();
            }
            Ok(pad_plain(&s, spec))
        }
        'r' => {
            let mut s = py_repr(value);
            if let Some(p) = spec.prec {
                s = s.chars().take(p.max(0) as usize).collect();
            }
            Ok(pad_plain(&s, spec))
        }
        'd' | 'i' | 'u' | 'x' | 'X' | 'o' => {
            let iv = match value {
                Value::Int(n) => *n,
                Value::Bool(b) => *b as i128,
                Value::Float(f) => *f as i128,
                _ => {
                    return Err(format!(
                        "%d format: a real number is required, not {}",
                        py_type_name(value)
                    ))
                }
            };
            let mut sp = FmtSpec {
                key: spec.key.clone(),
                left: spec.left,
                plus: spec.plus,
                space: spec.space,
                zero: spec.zero,
                alt: spec.alt,
                width: spec.width,
                prec: spec.prec,
                conv: if spec.conv == 'u' { 'd' } else { spec.conv },
            };
            sp.conv = spec.conv;
            if spec.conv == 'u' {
                sp.conv = 'd';
            }
            Ok(fmt_int_body(&sp, iv))
        }
        'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
            let fv = match value {
                Value::Int(n) => *n as f64,
                Value::Bool(b) => *b as i128 as f64,
                Value::Float(f) => *f,
                _ => {
                    return Err(format!(
                        "%{} format: a real number is required, not {}",
                        if spec.conv.is_ascii_uppercase() { "f".to_string() } else { spec.conv.to_string() },
                        py_type_name(value)
                    ))
                }
            };
            Ok(fmt_float_body(spec, fv, spec.conv))
        }
        'c' => {
            let s = match value {
                Value::Int(n) => {
                    if *n < 0 || *n > 0x10FFFF {
                        return Err("%c requires int or char".to_string());
                    }
                    match char::from_u32(*n as u32) {
                        Some(c) => c.to_string(),
                        None => "\u{fffd}".to_string(),
                    }
                }
                Value::Str(s) if s.chars().count() == 1 => s.clone(),
                _ => return Err("%c requires int or char".to_string()),
            };
            Ok(pad_plain(&s, spec))
        }
        _ => unreachable!(),
    }
}

// ------------------------------------------------------------- hashing
/// interp's FNV-1a tagged `hash_value` (mirrors cgen's `hash_value`).
pub fn hash_value(v: &Value, sym: &str) -> Result<i128, RiftTrap> {
    struct Hasher(u64);
    impl Hasher {
        fn feed(&mut self, bts: &[u8]) {
            for &b in bts {
                self.0 ^= b as u64;
                self.0 = self.0.wrapping_mul(1099511628211);
            }
        }
        fn feed_u64(&mut self, x: u64) {
            self.feed(&x.to_le_bytes());
        }
        fn feed_str(&mut self, s: &str) {
            let b = s.as_bytes();
            self.feed_u64(b.len() as u64);
            self.feed(b);
        }
        fn val(&mut self, v: &Value, sym: &str) -> Result<(), RiftTrap> {
            match v {
                Value::None => self.feed(b"\x00"),
                Value::Bool(b) => {
                    self.feed(b"\x01");
                    self.feed(if *b { b"\x01" } else { b"\x00" });
                }
                Value::Int(i) => {
                    self.feed(b"\x02");
                    self.feed_u64(*i as u64);
                }
                Value::Float(f) => {
                    self.feed(b"\x03");
                    self.feed(&f.to_bits().to_le_bytes());
                }
                Value::Str(s) => {
                    self.feed(b"\x04");
                    self.feed_str(s);
                }
                Value::Bytes(b) => {
                    self.feed(b"\x05");
                    self.feed_u64(b.len() as u64);
                    self.feed(b);
                }
                Value::Enum(name) => {
                    self.feed(b"\x08");
                    self.feed_str(name);
                }
                Value::List(_) | Value::Range(_, _) => {
                    let seq = py_iter(v).unwrap();
                    self.feed(b"\x06");
                    self.feed_u64(seq.len() as u64);
                    for e in &seq {
                        self.val(e, sym)?;
                    }
                }
                Value::Closure { .. } => {
                    let seq = py_iter(v).unwrap();
                    self.feed(b"\x06");
                    self.feed_u64(seq.len() as u64);
                    for e in &seq {
                        self.val(e, sym)?;
                    }
                }
                Value::Dict(rc) => {
                    self.feed(b"\x07");
                    let tname = dtype(v).unwrap_or_else(|| "dict".to_string());
                    self.feed_str(&tname);
                    let pairs = rc.borrow();
                    let items: Vec<&(Value, Value)> = pairs
                        .iter()
                        .filter(|(k, _)| !matches!(k, Value::Str(s) if s == "__type__"))
                        .collect();
                    self.feed_u64(items.len() as u64);
                    for (k, val) in items {
                        self.feed_str(&py_str(k));
                        self.val(val, sym)?;
                    }
                }
                Value::Ptr(_) => {
                    return Err(RiftTrap::new(
                        "E153",
                        format!("hash: unsupported value {}", str_head(&fmt_value(v), 40)),
                        sym,
                    ))
                }
            }
            Ok(())
        }
    }
    let mut h = Hasher(14695981039346656037u64);
    h.val(v, sym)?;
    Ok((h.0 & ((1u64 << 63) - 1)) as i128)
}

// ------------------------------------------------------------- JSON conv
pub fn from_json_raw(j: &Json) -> Value {
    match j {
        Json::Null => Value::None,
        Json::Bool(b) => Value::Bool(*b),
        Json::Int(i) => Value::Int(*i),
        Json::Float(f) => Value::Float(*f),
        Json::Str(s) => Value::Str(s.clone()),
        Json::Array(items) => Value::list_new(items.iter().map(from_json_raw).collect()),
        Json::Object(pairs) => Value::dict_from_pairs(
            pairs.iter().map(|(k, v)| (Value::Str(k.clone()), from_json_raw(v))).collect(),
        ),
    }
}

/// interp `_to_json`.
pub fn result_ok_value(v: Value) -> Value {
    Value::dict_from_strs(vec![
        ("__type__".to_string(), Value::Str("Result".to_string())),
        ("tag".to_string(), Value::Str("Ok".to_string())),
        ("value".to_string(), v),
    ])
}

pub fn result_err_of(v: Value) -> Value {
    Value::dict_from_strs(vec![
        ("__type__".to_string(), Value::Str("Result".to_string())),
        ("tag".to_string(), Value::Str("Err".to_string())),
        ("value".to_string(), v),
    ])
}

pub fn result_err_value(code: &str, msg: &str) -> Value {
    let detail = Value::dict_from_strs(vec![
        ("code".to_string(), Value::Str(code.to_string())),
        ("msg".to_string(), Value::Str(msg.to_string())),
    ]);
    result_err_of(detail)
}

pub fn as_result(v: &Value) -> Option<(bool, Value)> {
    if let Value::Dict(rc) = v {
        let d = rc.borrow();
        let get = |key: &str| {
            d.iter()
                .find(|(k, _)| matches!(k, Value::Str(s) if s == key))
                .map(|(_, val)| val.clone())
        };
        if !matches!(get("__type__"), Some(Value::Str(s)) if s == "Result") {
            return None;
        }
        let val = get("value").unwrap_or(Value::None);
        return match get("tag") {
            Some(Value::Str(s)) if s == "Ok" => Some((true, val)),
            Some(Value::Str(s)) if s == "Err" => Some((false, val)),
            _ => None,
        };
    }
    None
}

pub fn to_json(v: &Value) -> Json {
    match v {
        Value::Enum(name) => Json::Str(name.clone()),
        Value::Dict(rc) => {
            let pairs = rc.borrow();
            Json::Object(
                pairs
                    .iter()
                    .filter(|(k, _)| !matches!(k, Value::Str(s) if s == "__type__"))
                    .map(|(k, x)| (py_str(k), to_json(x)))
                    .collect(),
            )
        }
        Value::List(_) | Value::Range(_, _) | Value::Closure { .. } => {
            Json::Array(py_iter(v).unwrap().iter().map(to_json).collect())
        }
        Value::Bytes(b) => Json::Str(decode_replace(b)),
        Value::None => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::Int(*i),
        Value::Float(f) => Json::Float(*f),
        Value::Str(s) => Json::Str(s.clone()),
        Value::Ptr(_) => Json::Null, // Python raises TypeError here (crash path)
    }
}

/// runtime `jsonable` (trace recording).
pub fn jsonable(v: &Value) -> Json {
    match v {
        Value::Ptr(addr) => Json::Object(vec![("__ptr__".to_string(), Json::Int(*addr as i128))]),
        Value::Enum(name) => Json::Object(vec![("__enum__".to_string(), Json::Str(name.clone()))]),
        Value::Dict(rc) => {
            let pairs = rc.borrow();
            Json::Object(
                pairs
                    .iter()
                    .map(|(k, x)| {
                        let ks = if is_frozen_key(k) {
                            py_str(&thaw_key(k))
                        } else {
                            py_str(k)
                        };
                        (ks, jsonable(x))
                    })
                    .collect(),
            )
        }
        Value::List(_) | Value::Closure { .. } => {
            Json::Array(py_iter(v).unwrap().iter().map(jsonable).collect())
        }
        Value::Range(_, _) => Json::Str(py_str(v)),
        Value::Bytes(b) => Json::Str(py_repr(&Value::Bytes(b.clone()))),
        Value::None => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::Int(*i),
        Value::Float(f) => Json::Float(*f),
        Value::Str(s) => Json::Str(s.clone()),
    }
}

/// contracts `_shallow`.
pub fn shallow(v: &Value) -> Value {
    match v {
        Value::List(rc) => Value::list_new(rc.borrow().clone()),
        Value::Dict(rc) => Value::dict_from_pairs(rc.borrow().pairs.clone()),
        _ => v.clone(),
    }
}
