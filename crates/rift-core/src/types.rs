//! Tier-0 static checker (docs/rust-port.md §3.1 "types") — close
//! transcription of `types.py`: HM-lite inference + interval/length
//! lattice + effect & @secret-taint flow + second-class ~T escape
//! + own-move checks. Diagnostics are NDJSON-ready and must match
//! the Python oracle byte-for-byte, including fresh type-variable
//! numbering (`'t3`) that leaks into messages — so the allocation
//! order here mirrors Python's exactly.

use crate::ast::*;
use crate::diag::Diagnostic;
use crate::json::py_str_repr;
use crate::span::Span;
use std::collections::{BTreeSet, HashMap, HashSet};

pub const ANY_I: (i128, i128) = (-1_000_000_000_000_000_000_000_000_000_000, 1_000_000_000_000_000_000_000_000_000_000);

pub fn all_effects() -> BTreeSet<String> {
    ["FS", "Net", "IO", "Log", "Clock", "Rand", "Unsafe", "Err", "Crypto", "Env", "Proc"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}
fn sink_effects() -> BTreeSet<String> {
    ["IO", "Net", "FS", "Log"].iter().map(|s| s.to_string()).collect()
}
fn mutating_cap_ops() -> BTreeSet<String> {
    ["fs.write", "net.post", "http.post"].iter().map(|s| s.to_string()).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Int(bool, u8), // signed, bits
    Float(u8),
    Bool,
    Str,
    Bytes,
    Void,
    Any,
    Var(u32),
    List(Box<Ty>),
    Opt(Box<Ty>),
    Struct(String),
    Enum(String, Vec<String>), // name ("inline" for anonymous), variants
    Refined(Box<Ty>, (i128, i128), i128, String), // base, (lo,hi), min_len, name
    VecT(Box<Ty>, i128),
    Mutex(Box<Ty>, i128),
    Task(Box<Ty>, Vec<String>), // elem, effects (sorted, deduped)
    Ptr,
    Fn(Vec<Ty>, Box<Ty>),
    Dict(Box<Ty>, Box<Ty>),
    Set(Box<Ty>),
    Result(Box<Ty>, Box<Ty>),
}

pub const T_ANY: Ty = Ty::Any;
pub const T_VOID: Ty = Ty::Void;
pub const T_BOOL: Ty = Ty::Bool;
pub const T_STR: Ty = Ty::Str;
pub const T_BYTES: Ty = Ty::Bytes;
pub const T_U64: Ty = Ty::Int(false, 64);
pub const T_I64: Ty = Ty::Int(true, 64);
pub const T_F64: Ty = Ty::Float(64);

fn ty_has_var(t: &Ty) -> bool {
    match t {
        Ty::Var(_) => true,
        Ty::Opt(a) => ty_has_var(a),
        Ty::List(a) => ty_has_var(a),
        Ty::VecT(a, _) => ty_has_var(a),
        Ty::Refined(b, _, _, _) => ty_has_var(b),
        Ty::Mutex(a, _) => ty_has_var(a),
        Ty::Task(a, _) => ty_has_var(a),
        Ty::Dict(k, v) => ty_has_var(k) || ty_has_var(v),
        Ty::Set(a) => ty_has_var(a),
        Ty::Result(a, b) => ty_has_var(a) || ty_has_var(b),
        Ty::Fn(args, ret) => args.iter().any(ty_has_var) || ty_has_var(ret),
        _ => false,
    }
}

pub fn ty_str(t: &Ty) -> String {
    match t {
        Ty::Int(signed, bits) => format!("{}{}", if *signed { "i" } else { "u" }, bits),
        Ty::Float(bits) => format!("f{}", bits),
        Ty::Bool => "bool".to_string(),
        Ty::Str => "str".to_string(),
        Ty::Bytes => "bytes".to_string(),
        Ty::Void => "void".to_string(),
        Ty::Any => "any".to_string(),
        Ty::Var(id) => format!("'t{}", id),
        Ty::List(e) => format!("[{}]", ty_str(e)),
        Ty::Opt(e) => format!("{}?", ty_str(e)),
        Ty::Struct(n) => n.clone(),
        Ty::Enum(n, _) => n.clone(),
        Ty::Refined(base, _, _, name) => {
            if name.is_empty() {
                ty_str(base)
            } else {
                name.clone()
            }
        }
        Ty::VecT(e, n) => format!("vec[{}, {}]", ty_str(e), n),
        Ty::Mutex(e, lvl) => format!("Mutex[{}, @lvl({})]", ty_str(e), lvl),
        Ty::Task(e, _) => format!("Task[{}]", ty_str(e)),
        Ty::Fn(params, ret) => format!(
            "fn({}) -> {}",
            params.iter().map(ty_str).collect::<Vec<_>>().join(", "),
            ty_str(ret)
        ),
        Ty::Dict(k, v) => format!("Map[{}, {}]", ty_str(k), ty_str(v)),
        Ty::Set(e) => format!("Set[{}]", ty_str(e)),
        Ty::Result(t, e) => format!("Result[{}, {}]", ty_str(t), ty_str(e)),
        Ty::Ptr => "('ptr',)".to_string(), // Python ty_str falls through to str(t)
    }
}


fn py_tuple_repr(items: &[String]) -> String {
    if items.len() == 1 {
        format!("({},)", items[0])
    } else {
        format!("({})", items.join(", "))
    }
}

/// Python `str(tuple)` — leaks into extern-boundary `have` fields.
pub fn py_tuple_repr_ty(t: &Ty) -> String {
    match t {
        Ty::Int(signed, bits) => format!(
            "('int', {}, {})",
            if *signed { "True" } else { "False" },
            bits
        ),
        Ty::Float(bits) => format!("('float', {})", bits),
        Ty::Bool => "('bool',)".to_string(),
        Ty::Str => "('str',)".to_string(),
        Ty::Bytes => "('bytes',)".to_string(),
        Ty::Void => "('void',)".to_string(),
        Ty::Any => "('any',)".to_string(),
        Ty::Var(id) => format!("('var', {})", id),
        Ty::Ptr => "('ptr',)".to_string(),
        Ty::Dict(k, v) => format!("('dict', {}, {})", py_tuple_repr_ty(k), py_tuple_repr_ty(v)),
        Ty::Set(e) => format!("('set', {})", py_tuple_repr_ty(e)),
        Ty::Result(t, e) => format!("('result', {}, {})", py_tuple_repr_ty(t), py_tuple_repr_ty(e)),
        Ty::List(e) => format!("('list', {})", py_tuple_repr_ty(e)),
        Ty::Opt(e) => format!("('opt', {})", py_tuple_repr_ty(e)),
        Ty::Struct(n) => format!("('struct', {})", py_str_repr(n)),
        Ty::Enum(n, vs) => format!(
            "('enum', {}, {})",
            py_str_repr(n),
            py_tuple_repr(&vs.iter().map(|v| py_str_repr(v)).collect::<Vec<_>>())
        ),
        Ty::Refined(base, (lo, hi), min_len, name) => format!(
            "('refined', {}, ({}, {}), {}, {})",
            py_tuple_repr_ty(base),
            lo,
            hi,
            min_len,
            py_str_repr(name)
        ),
        Ty::VecT(e, n) => format!("('vec', {}, {})", py_tuple_repr_ty(e), n),
        Ty::Mutex(e, lvl) => format!("('mutex', {}, {})", py_tuple_repr_ty(e), lvl),
        Ty::Task(e, effs) => format!(
            "('task', {}, {})",
            py_tuple_repr_ty(e),
            py_tuple_repr(&effs.iter().map(|x| py_str_repr(x)).collect::<Vec<_>>())
        ),
        Ty::Fn(params, ret) => format!(
            "('fn', {}, {})",
            py_tuple_repr(&params.iter().map(py_tuple_repr_ty).collect::<Vec<_>>()),
            py_tuple_repr_ty(ret)
        ),
    }
}

fn is_int_ty(t: &Ty) -> bool {
    matches!(t, Ty::Int(_, _))
}

pub fn int_bounds(t: &Ty) -> (i128, i128) {
    match t {
        Ty::Refined(base, range, _, _) if is_int_ty(base) => *range,
        Ty::Int(signed, bits) => {
            let bits = *bits as u32;
            if *signed {
                (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
            } else {
                (0, (1i128 << bits) - 1)
            }
        }
        _ => ANY_I,
    }
}

fn base_of(t: &Ty) -> Ty {
    match t {
        Ty::Refined(base, _, _, _) => (**base).clone(),
        other => other.clone(),
    }
}

#[derive(Debug, Clone)]
pub struct ValInfo {
    pub ty: Ty,
    pub own: String,   // arc | own | ~
    pub taint: String, // public | secret
    pub interval: Option<(i128, i128)>,
    pub lt_len_of: HashSet<String>,
    pub min_len: i128,
    pub moved: bool,
    pub mutable: bool,
}

impl ValInfo {
    pub fn of(ty: Ty) -> Self {
        Self::of_taint(ty, "arc", "public")
    }
    pub fn of_taint(ty: Ty, own: &str, taint: &str) -> Self {
        let mut v = ValInfo {
            ty: ty.clone(),
            own: own.to_string(),
            taint: taint.to_string(),
            interval: None,
            lt_len_of: HashSet::new(),
            min_len: 0,
            moved: false,
            mutable: true,
        };
        let b = base_of(&ty);
        if is_int_ty(&b) {
            v.interval = Some(int_bounds(&ty));
        }
        if let Ty::Refined(_, _, min_len, _) = &ty {
            v.min_len = *min_len;
        }
        v
    }
}

fn iv_join(a: Option<(i128, i128)>, b: Option<(i128, i128)>) -> Option<(i128, i128)> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some((alo, ahi)), Some((blo, bhi))) => Some((alo.min(blo), ahi.max(bhi))),
    }
}

#[derive(Debug, Clone)]
pub struct FnSig {
    pub params: Vec<(String, Ty, String, bool)>, // (name, Ty, own, secret)
    pub ret: Ty,
    pub effects: BTreeSet<String>,
    pub err_ty: Option<Ty>, // !Err(T) payload constraint (E202)
    pub ret_own: String,
    pub decl: Option<FnDef>,
}

impl FnSig {
    fn decl_is_async(&self) -> bool {
        self.decl.as_ref().map(|d| d.is_async).unwrap_or(false)
    }
}

#[derive(Debug, Default)]
pub struct Prog {
    pub structs: HashMap<String, HashMap<String, Ty>>,
    pub struct_fields: Vec<(String, Vec<(String, Ty)>)>, // insertion-ordered
    /// v0.5 builtin battery structs (ProcOut/Match), kept out of
    /// `struct_fields` so cgen descriptor tables (and thus emitted
    /// C for v0.4 programs) stay unchanged. `struct_field_ty`
    /// consults this after user structs.
    pub builtin_structs: Vec<(String, Vec<(String, Ty)>)>,
    /// Enums whose variants may carry one payload (construction
    /// `Int(5)` + payload patterns). v0.5: only builtin `DbVal`;
    /// user enums keep v0.4 payload-less semantics (E104/E111).
    pub payload_enums: HashSet<String>,
    pub enums: HashMap<String, Vec<String>>,
    pub refined: HashMap<String, Ty>,
    pub fns: HashMap<String, FnSig>,
    pub fn_by_short: HashMap<String, String>,
    pub modules: Vec<(String, FileAst)>,
}

impl Prog {
    pub fn struct_field_ty(&self, name: &str) -> Option<&Vec<(String, Ty)>> {
        self.struct_fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, f)| f)
            .or_else(|| {
                self.builtin_structs
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, f)| f)
            })
    }
}

pub type Env = HashMap<String, ValInfo>;

fn clone_env(env: &Env) -> Env {
    env.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

const DERIVE_METHOD_SUFFIX: [(&str, &str); 11] = [
    ("eq", "eq"),
    ("equals", "eq"),
    ("hash", "hash"),
    ("to_json", "to_json"),
    ("from_json", "from_json"),
    ("to_cli", "to_cli"),
    ("from_cli", "from_cli"),
    ("create_sql", "create_sql"),
    ("insert_sql", "insert_sql"),
    ("to_sql_params", "to_sql_params"),
    ("from_row", "from_row"),
];
const DERIVE_TRAIT_FOR_METHOD: [(&str, &str); 11] = [
    ("eq", "Eq"),
    ("equals", "Eq"),
    ("hash", "Hash"),
    ("to_json", "Json"),
    ("from_json", "Json"),
    ("to_cli", "Cli"),
    ("from_cli", "Cli"),
    ("create_sql", "Sql"),
    ("insert_sql", "Sql"),
    ("to_sql_params", "Sql"),
    ("from_row", "Sql"),
];
const DERIVE_STATIC_METHODS: [&str; 5] = ["from_json", "from_cli", "create_sql", "insert_sql", "from_row"];

fn derive_suffix(method: &str) -> Option<&'static str> {
    DERIVE_METHOD_SUFFIX.iter().find(|(m, _)| *m == method).map(|(_, s)| *s)
}
fn derive_trait(method: &str) -> Option<&'static str> {
    DERIVE_TRAIT_FOR_METHOD.iter().find(|(m, _)| *m == method).map(|(_, s)| *s)
}

fn json_prim(name: &str) -> Option<Ty> {
    Some(match name {
        "u8" => Ty::Int(false, 8),
        "u16" => Ty::Int(false, 16),
        "u32" => Ty::Int(false, 32),
        "u64" => T_U64,
        "i8" => Ty::Int(true, 8),
        "i16" => Ty::Int(true, 16),
        "i32" => Ty::Int(true, 32),
        "i64" => T_I64,
        "int" => T_I64,
        "f32" => Ty::Float(32),
        "f64" => T_F64,
        "float" => T_F64,
        "bool" => T_BOOL,
        "str" => T_STR,
        "bytes" => T_BYTES,
        "void" => T_VOID,
        _ => return None,
    })
}

pub struct Checker {
    pub prog: Prog,
    pub diags: Vec<Diagnostic>,
    next_var: u32,
    subst: HashMap<u32, Ty>,
    pub proven_safe: HashSet<u32>,
    pub pattern_kinds: HashMap<u32, String>,
    pub fn_field_calls: HashSet<u32>,
    slot_modes: HashMap<String, HashMap<String, String>>,
    cur_sym: String,
    cur_ret: Ty,
    cur_effect_end: i64,
    generic_map: HashMap<String, Ty>,
    held_locks: Vec<i128>,
    /// Per-variable held counts, parallel to `held_locks`' level
    /// stack, for the E154 get/set-on-unheld check. Both are
    /// saved/restored together at branch/loop boundaries (the
    /// snapshot sites name `held_locks` explicitly).
    held_vars: HashMap<String, usize>,
    cur_is_async: bool,
    await_stmt_ok: bool,
    mutex_levels: HashMap<u32, i128>,
    summary_cache: HashMap<String, (BTreeSet<usize>, BTreeSet<usize>, BTreeSet<String>)>,
    refined_done: bool,
    contract_ctx: Option<&'static str>,
    hole_expected: Option<Ty>,
}

impl Checker {
    pub fn new(prog: Prog) -> Self {
        let mut c = Checker {
            prog,
            diags: Vec::new(),
            next_var: 0,
            subst: HashMap::new(),
            proven_safe: HashSet::new(),
            pattern_kinds: HashMap::new(),
            fn_field_calls: HashSet::new(),
            slot_modes: HashMap::new(),
            cur_sym: String::new(),
            cur_ret: T_VOID,
            cur_effect_end: 0,
            generic_map: HashMap::new(),
            held_locks: Vec::new(),
            held_vars: HashMap::new(),
            cur_is_async: false,
            await_stmt_ok: false,
            mutex_levels: HashMap::new(),
            summary_cache: HashMap::new(),
            refined_done: false,
            contract_ctx: None,
            hole_expected: None,
        };
        c.register_builtins();
        c
    }

    fn register_builtins(&mut self) {
        fn sig(params: &[Ty], ret: Ty, effs: &[&str]) -> FnSig {
            FnSig {
                params: params
                    .iter()
                    .enumerate()
                    .map(|(i, t)| (format!("p{}", i), t.clone(), "arc".to_string(), false))
                    .collect(),
                ret,
                effects: effs.iter().map(|s| s.to_string()).collect(),
                err_ty: None,
                ret_own: "arc".to_string(),
                decl: None,
            }
        }
        let b: Vec<(&str, FnSig)> = vec![
            ("print", sig(&[T_ANY], T_VOID, &["IO"])),
            ("log.info", sig(&[T_ANY], T_VOID, &["Log"])),
            ("fs.read", sig(&[T_STR], T_STR, &["FS"])),
            ("fs.write", sig(&[T_STR, T_ANY], T_VOID, &["FS"])),
            ("fs.exists", sig(&[T_STR], T_BOOL, &["FS"])),
            ("net.get", sig(&[T_STR], T_STR, &["Net"])),
            ("net.post", sig(&[T_STR, T_ANY], T_STR, &["Net"])),
            ("http.get", sig(&[T_STR], T_STR, &["Net"])),
            ("http.post", sig(&[T_STR, T_ANY], T_STR, &["Net"])),
            ("clock.now", sig(&[], T_U64, &["Clock"])),
            ("rand.int", sig(&[T_U64, T_U64], T_U64, &["Rand"])),
            ("rand.float", sig(&[], T_F64, &["Rand"])),
            ("env", sig(&[T_STR], T_STR, &["IO"])),
            ("json.encode", sig(&[T_ANY], T_STR, &[])),
            ("json.decode", sig(&[T_STR], T_ANY, &[])),
            ("len", sig(&[T_ANY], T_U64, &[])),
            ("hash", sig(&[T_ANY], T_U64, &[])),
            ("redact", sig(&[T_ANY], T_ANY, &[])),
            ("str", sig(&[T_ANY], T_STR, &[])),
            ("abort", sig(&[T_STR], T_VOID, &["Unsafe"])),
        ];
        // v0.5 std batteries (Rust-only — Python src/rift is frozen
        // at v0.4.0). Failures are fallible traps (E152 bad regex,
        // E904 spawn/db), the codebase idiom for builtins (cf.
        // json.decode / fs.read): `!Err` presult converts them to
        // Err values inside Result-returning !Err(T) fns, so the
        // sigs carry no Err effect (which would force E201/E202 on
        // every caller).
        fn dbval_ty() -> Ty {
            Ty::Enum(
                "DbVal".to_string(),
                ["Null", "Int", "Float", "Text"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            )
        }
        let v05: Vec<(&str, FnSig)> = vec![
            (
                "proc.run",
                sig(
                    &[T_STR, Ty::List(Box::new(T_STR))],
                    Ty::Struct("ProcOut".to_string()),
                    &["Proc"],
                ),
            ),
            ("regex.is_match", sig(&[T_STR, T_STR], T_BOOL, &[])),
            (
                "regex.find",
                sig(
                    &[T_STR, T_STR],
                    Ty::Opt(Box::new(Ty::Struct("Match".to_string()))),
                    &[],
                ),
            ),
            (
                "regex.find_all",
                sig(
                    &[T_STR, T_STR],
                    Ty::List(Box::new(Ty::Struct("Match".to_string()))),
                    &[],
                ),
            ),
            ("regex.replace", sig(&[T_STR, T_STR, T_STR], T_STR, &[])),
            ("db.open", sig(&[T_STR], T_I64, &["FS"])),
            (
                "db.exec",
                sig(
                    &[T_I64, T_STR, Ty::List(Box::new(dbval_ty()))],
                    T_U64,
                    &["FS"],
                ),
            ),
            (
                "db.query",
                sig(
                    &[T_I64, T_STR, Ty::List(Box::new(dbval_ty()))],
                    Ty::List(Box::new(Ty::List(Box::new(dbval_ty())))),
                    &["FS"],
                ),
            ),
            ("db.close", sig(&[T_I64], T_VOID, &["FS"])),
        ];
        for (name, s) in b.into_iter().chain(v05) {
            self.prog.fns.insert(format!("std::{}", name), s);
        }
        // Battery types, registered like user types but kept in
        // `builtin_structs` so v0.4 programs' emitted C (struct
        // descriptor tables) is unchanged.
        let reg_battery = |prog: &mut Prog, name: &str, fields: Vec<(&str, Ty)>| {
            if prog.struct_field_ty(name).is_none() {
                let converted: Vec<(String, Ty)> =
                    fields.into_iter().map(|(n, t)| (n.to_string(), t)).collect();
                prog.structs
                    .insert(name.to_string(), converted.iter().cloned().collect());
                prog.builtin_structs.push((name.to_string(), converted));
            }
        };
        reg_battery(
            &mut self.prog,
            "ProcOut",
            vec![("code", T_I64), ("stdout", T_STR), ("stderr", T_STR)],
        );
        reg_battery(
            &mut self.prog,
            "Match",
            vec![
                ("text", T_STR),
                ("start", T_U64),
                ("end", T_U64),
                ("groups", Ty::List(Box::new(T_STR))),
            ],
        );
        self.prog
            .enums
            .entry("DbVal".to_string())
            .or_insert_with(|| {
                ["Null", "Int", "Float", "Text"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            });
        self.prog.payload_enums.insert("DbVal".to_string());
    }

    pub fn fresh(&mut self) -> Ty {
        let v = Ty::Var(self.next_var);
        self.next_var += 1;
        v
    }

    pub fn resolve(&self, t: &Ty) -> Ty {
        match t {
            Ty::Var(id) => match self.subst.get(id) {
                Some(bound) => self.resolve(bound),
                None => t.clone(),
            },
            Ty::List(e) => Ty::List(Box::new(self.resolve(e))),
            Ty::Opt(e) => Ty::Opt(Box::new(self.resolve(e))),
            Ty::Refined(b, r, m, n) => Ty::Refined(Box::new(self.resolve(b)), *r, *m, n.clone()),
            Ty::Mutex(e, l) => Ty::Mutex(Box::new(self.resolve(e)), *l),
            Ty::Dict(k, v) => Ty::Dict(Box::new(self.resolve(k)), Box::new(self.resolve(v))),
            Ty::Set(e) => Ty::Set(Box::new(self.resolve(e))),
            Ty::Result(t, e) => Ty::Result(Box::new(self.resolve(t)), Box::new(self.resolve(e))),
            Ty::Task(e, effs) => Ty::Task(Box::new(self.resolve(e)), effs.clone()),
            other => other.clone(),
        }
    }

    pub fn diag(
        &mut self,
        id: &str,
        sym: &str,
        span: Span,
        msg: String,
        have: &str,
        need: &str,
        fix_ins: Option<String>,
        fix_at: Option<i64>,
    ) {
        self.diag_cands(id, sym, span, msg, have, need, fix_ins, fix_at, Vec::new());
    }

    pub fn diag_cands(
        &mut self,
        id: &str,
        sym: &str,
        span: Span,
        msg: String,
        have: &str,
        need: &str,
        fix_ins: Option<String>,
        fix_at: Option<i64>,
        candidates: Vec<String>,
    ) {
        self.diags.push(Diagnostic {
            id: id.to_string(),
            sym: sym.to_string(),
            span,
            msg,
            have: have.to_string(),
            need: need.to_string(),
            fix_ins,
            fix_at,
            candidates,
        });
    }

    /// Did-you-mean names for E104: defined fn short names, current
    /// module first, deduped, capped.
    fn fn_candidates(&self, module: Option<&str>) -> Vec<String> {
        let cur = module
            .map(|m| m.to_string())
            .unwrap_or_else(|| self.cur_sym.split("::").next().unwrap_or("").to_string());
        let mut qs: Vec<&String> = self.prog.fns.keys().collect();
        qs.sort_by(|a, b| {
            let ka = (a.split("::").next().unwrap_or("") != cur, a.as_str());
            let kb = (b.split("::").next().unwrap_or("") != cur, b.as_str());
            ka.cmp(&kb)
        });
        let mut names: Vec<String> = Vec::new();
        for q in qs {
            let (mod_name, short) = match q.rsplit_once("::") {
                Some((m, s)) => (m, s),
                None => (q.as_str(), q.as_str()),
            };
            if module.is_some() && Some(mod_name) != module {
                continue;
            }
            if !names.iter().any(|n| n == short) {
                names.push(short.to_string());
            }
            if names.len() >= 64 {
                break;
            }
        }
        names
    }

    fn dotted_candidates(&self, dotted: &str) -> Vec<String> {
        if let Some((prefix, _)) = dotted.split_once('.') {
            if self.prog.modules.iter().any(|(m, _)| m == prefix) {
                return self.fn_candidates(Some(prefix));
            }
            let pat = format!("std::{}.", prefix);
            let mut std: Vec<String> = self
                .prog
                .fns
                .keys()
                .filter(|q| q.starts_with(&pat))
                .map(|q| {
                    q.rsplit_once("::")
                        .map(|(_, s)| s.to_string())
                        .unwrap_or_else(|| q.clone())
                })
                .collect();
            if !std.is_empty() {
                std.sort();
                std.dedup();
                return std;
            }
        }
        self.fn_candidates(None)
    }

    /// Valid method names on a closed user type (struct/enum).
    fn method_candidates(&self, ot: &Ty) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (q, sig) in &self.prog.fns {
            if let Some(p0) = sig.params.first() {
                if self.resolve(&p0.1) == *ot {
                    out.push(q.rsplit("::").next().unwrap_or(q).to_string());
                }
            }
        }
        let tname = match ot {
            Ty::Struct(n) => Some(n.clone()),
            Ty::Enum(n, _) if n != "inline" => Some(n.clone()),
            _ => None,
        };
        if let Some(tn) = &tname {
            for (m, _) in DERIVE_METHOD_SUFFIX {
                if DERIVE_STATIC_METHODS.contains(&m) {
                    continue;
                }
                if self.derive_sig(tn, m).is_some()
                    && !out.iter().any(|x| x == m)
                {
                    out.push(m.to_string());
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    pub fn tyref_to_ty(&mut self, tr: Option<&TyRef>, mod_generic: Option<&HashMap<String, Ty>>) -> Ty {
        let tr = match tr {
            None => return self.fresh(),
            Some(t) => t,
        };
        let name = tr.name.as_str();
        let base: Ty = if tr.own == "~" && name == "list" {
            let inner = if tr.args.is_empty() {
                T_ANY
            } else {
                self.tyref_arg0(tr, mod_generic)
            };
            Ty::List(Box::new(inner))
        } else if name == "list" {
            let inner = if tr.args.is_empty() {
                T_ANY
            } else {
                self.tyref_arg0(tr, mod_generic)
            };
            Ty::List(Box::new(inner))
        } else if name == "enum" {
            let variants: Vec<String> = tr
                .args
                .iter()
                .filter_map(|a| match a {
                    TyArg::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            Ty::Enum("inline".to_string(), variants)
        } else if name == "Mutex" {
            let elem = if tr.args.is_empty() {
                T_ANY
            } else {
                self.tyref_arg0(tr, mod_generic)
            };
            let mut level: i128 = 0;
            for a in &tr.args[1..] {
                let text = match a {
                    TyArg::Attr(attr) => attr.text.as_str(),
                    _ => "",
                };
                if text.starts_with("@lvl(") && text.ends_with(')') {
                    level = text[5..text.len() - 1].parse::<i128>().unwrap_or(0);
                }
            }
            Ty::Mutex(Box::new(elem), level)
        } else if name == "Task" {
            let elem = if tr.args.is_empty() {
                T_ANY
            } else {
                self.tyref_arg0(tr, mod_generic)
            };
            Ty::Task(Box::new(elem), Vec::new())
        } else if name == "Map" {
            if tr.args.is_empty() {
                Ty::Dict(Box::new(T_ANY), Box::new(T_ANY))
            } else {
                let k = self.tyref_arg0(tr, mod_generic);
                let v = self.tyref_arg1(tr, mod_generic);
                let sp = tr.span;
                self.check_key_ty(&k, sp);
                Ty::Dict(Box::new(k), Box::new(v))
            }
        } else if name == "Set" {
            if tr.args.is_empty() {
                Ty::Set(Box::new(T_ANY))
            } else {
                let k = self.tyref_arg0(tr, mod_generic);
                let sp = tr.span;
                self.check_key_ty(&k, sp);
                Ty::Set(Box::new(k))
            }
        } else if name == "Result" {
            if tr.args.is_empty() {
                Ty::Result(Box::new(T_ANY), Box::new(T_ANY))
            } else {
                let t = self.tyref_arg0(tr, mod_generic);
                let e = self.tyref_arg1(tr, mod_generic);
                Ty::Result(Box::new(t), Box::new(e))
            }
        } else if name == "fn" {
            let mut parts: Vec<Ty> = Vec::new();
            for a in &tr.args {
                if let TyArg::Ref(r) = a {
                    parts.push(self.tyref_to_ty(Some(r), mod_generic));
                }
            }
            if parts.is_empty() {
                Ty::Fn(Vec::new(), Box::new(T_ANY))
            } else {
                let ret = parts.pop().unwrap();
                Ty::Fn(parts, Box::new(ret))
            }
        } else if name == "vec" {
            let elem = if tr.args.is_empty() {
                T_F64
            } else {
                self.tyref_arg0(tr, mod_generic)
            };
            let n = if tr.args.len() > 1 {
                match &tr.args[1] {
                    TyArg::Int(n) => *n,
                    _ => 8,
                }
            } else {
                8
            };
            Ty::VecT(Box::new(elem), n)
        } else if ["u8", "u16", "u32", "u64"].contains(&name) {
            Ty::Int(false, name[1..].parse::<u8>().unwrap_or(64))
        } else if ["i8", "i16", "i32", "i64"].contains(&name) {
            Ty::Int(true, name[1..].parse::<u8>().unwrap_or(64))
        } else if ["f32", "f64"].contains(&name) {
            Ty::Float(name[1..].parse::<u8>().unwrap_or(64))
        } else if name == "Ptr" {
            Ty::Ptr
        } else if name == "bool" {
            T_BOOL
        } else if name == "str" {
            T_STR
        } else if name == "bytes" {
            T_BYTES
        } else if name == "void" {
            T_VOID
        } else if let Some(r) = self.prog.refined.get(name).cloned() {
            r
        } else if let Some(vs) = self.prog.enums.get(name).cloned() {
            Ty::Enum(name.to_string(), vs)
        } else if let Some(mg) = mod_generic {
            if let Some(t) = mg.get(name) {
                t.clone()
            } else if self.prog.structs.contains_key(name) {
                Ty::Struct(name.to_string())
            } else if name.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
                && name.chars().count() <= 2
            {
                match self.generic_map.get(name) {
                    Some(t) => t.clone(),
                    None => {
                        let t = self.fresh();
                        self.generic_map.insert(name.to_string(), t.clone());
                        t
                    }
                }
            } else {
                Ty::Struct(name.to_string())
            }
        } else if self.prog.structs.contains_key(name) {
            Ty::Struct(name.to_string())
        } else if name.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
            && name.chars().count() <= 2
        {
            match self.generic_map.get(name) {
                Some(t) => t.clone(),
                None => {
                    let t = self.fresh();
                    self.generic_map.insert(name.to_string(), t.clone());
                    t
                }
            }
        } else {
            Ty::Struct(name.to_string())
        };
        if tr.opt {
            Ty::Opt(Box::new(base))
        } else {
            base
        }
    }

    fn tyref_arg0(&mut self, tr: &TyRef, mod_generic: Option<&HashMap<String, Ty>>) -> Ty {
        match &tr.args[0] {
            TyArg::Ref(inner) => self.tyref_to_ty(Some(inner), mod_generic),
            // Python: tr.args[0] is a TyRef; joiner-built args are TyRefs.
            // Non-TyRef args (int/attr) in elem position degrade to ANY —
            // unreachable for parser-produced types.
            _ => T_ANY,
        }
    }

    fn tyref_arg1(&mut self, tr: &TyRef, mod_generic: Option<&HashMap<String, Ty>>) -> Ty {
        if tr.args.len() < 2 {
            return T_ANY;
        }
        match &tr.args[1] {
            TyArg::Ref(inner) => self.tyref_to_ty(Some(inner), mod_generic),
            _ => T_ANY,
        }
    }

    pub fn unify(&mut self, sym: &str, a: Ty, b: Ty, span: Span) -> Ty {
        let a = self.resolve(&a);
        let b = self.resolve(&b);
        if a == b {
            return a;
        }
        if matches!(a, Ty::Any) || matches!(b, Ty::Any) {
            return if matches!(b, Ty::Any) { a } else { b };
        }
        if let Ty::Var(id) = a {
            self.subst.insert(id, b.clone());
            return b;
        }
        if let Ty::Var(id) = b {
            self.subst.insert(id, a.clone());
            return a;
        }
        let ab = base_of(&a);
        let bb = base_of(&b);
        let a_int = is_int_ty(&ab);
        let b_int = is_int_ty(&bb);
        if a_int && b_int {
            return if matches!(a, Ty::Refined(..)) {
                a
            } else if matches!(b, Ty::Refined(..)) {
                b
            } else {
                a
            };
        }
        if matches!(ab, Ty::Float(_)) && matches!(bb, Ty::Float(_)) {
            return a;
        }
        if matches!(ab, Ty::Float(_)) && b_int {
            return a;
        }
        if a_int && matches!(bb, Ty::Float(_)) {
            return b;
        }
        if let (Ty::List(x), Ty::List(y)) = (&ab, &bb) {
            let (x, y) = ((**x).clone(), (**y).clone());
            let inner = self.unify(sym, x, y, span);
            return Ty::List(Box::new(inner));
        }
        if let (Ty::Dict(x1, y1), Ty::Dict(x2, y2)) = (&ab, &bb) {
            let (x1, y1, x2, y2) = ((**x1).clone(), (**y1).clone(), (**x2).clone(), (**y2).clone());
            let k = self.unify(sym, x1, x2, span);
            let v = self.unify(sym, y1, y2, span);
            return Ty::Dict(Box::new(k), Box::new(v));
        }
        if let (Ty::Set(x), Ty::Set(y)) = (&ab, &bb) {
            let (x, y) = ((**x).clone(), (**y).clone());
            let inner = self.unify(sym, x, y, span);
            return Ty::Set(Box::new(inner));
        }
        if let (Ty::Result(x1, y1), Ty::Result(x2, y2)) = (&ab, &bb) {
            let (x1, y1, x2, y2) = ((**x1).clone(), (**y1).clone(), (**x2).clone(), (**y2).clone());
            let t = self.unify(sym, x1, x2, span);
            let e = self.unify(sym, y1, y2, span);
            return Ty::Result(Box::new(t), Box::new(e));
        }
        if let (Ty::Opt(x), Ty::Opt(y)) = (&ab, &bb) {
            let (x, y) = ((**x).clone(), (**y).clone());
            let inner = self.unify(sym, x, y, span);
            return Ty::Opt(Box::new(inner));
        }
        if matches!(ab, Ty::Opt(_)) {
            return a;
        }
        if matches!(bb, Ty::Opt(_)) {
            return b;
        }
        if let (Ty::Fn(ap, ar), Ty::Fn(bp, br)) = (&ab, &bb) {
            let (ap, ar, bp, br) = (ap.clone(), (**ar).clone(), bp.clone(), (**br).clone());
            if ap.len() != bp.len() {
                self.diag(
                    "E101",
                    sym,
                    span,
                    "type mismatch".to_string(),
                    &ty_str(&a),
                    &ty_str(&b),
                    None,
                    None,
                );
                return a;
            }
            let mut ps: Vec<Ty> = Vec::new();
            for (x, y) in ap.into_iter().zip(bp.into_iter()) {
                ps.push(self.unify(sym, x, y, span));
            }
            let r = self.unify(sym, ar, br, span);
            return Ty::Fn(ps, Box::new(r));
        }
        if matches!((&ab, &bb), (Ty::VecT(..), Ty::VecT(..))) {
            return a;
        }
        if matches!((&ab, &bb), (Ty::Enum(..), Ty::Enum(..))) {
            return a;
        }
        if let (Ty::Mutex(xe, xl), Ty::Mutex(ye, yl)) = (&ab, &bb) {
            let (xe, xl, ye, yl) = ((**xe).clone(), *xl, (**ye).clone(), *yl);
            let lvl = if xl != 0 { xl } else { yl };
            if xl != 0 && yl != 0 && xl != yl {
                self.diag(
                    "E101",
                    sym,
                    span,
                    "mutex lock-level mismatch".to_string(),
                    &format!("@lvl({})", xl),
                    &format!("@lvl({})", yl),
                    None,
                    None,
                );
                return a;
            }
            let inner = self.unify(sym, xe, ye, span);
            return Ty::Mutex(Box::new(inner), lvl);
        }
        if let (Ty::Task(xe, xeffs), Ty::Task(ye, yeffs)) = (&ab, &bb) {
            let (xe, ye) = ((**xe).clone(), (**ye).clone());
            let mut effs: Vec<String> = xeffs.clone();
            for e in yeffs {
                if !effs.contains(e) {
                    effs.push(e.clone());
                }
            }
            effs.sort();
            let inner = self.unify(sym, xe, ye, span);
            return Ty::Task(Box::new(inner), effs);
        }
        if let (Ty::Struct(xn), Ty::Struct(yn)) = (&ab, &bb) {
            if xn == yn {
                return a;
            }
        }
        self.diag(
            "E101",
            sym,
            span,
            "type mismatch".to_string(),
            &ty_str(&a),
            &ty_str(&b),
            None,
            None,
        );
        a
    }

    pub fn check_refined_assign(&mut self, sym: &str, ann: &Ty, val: &ValInfo, span: Span) {
        let ((lo, hi), min_len_req, name) = match ann {
            Ty::Refined(_, range, ml, name) => (*range, *ml, name.clone()),
            _ => return,
        };
        let ann_name = if name.is_empty() { "refined".to_string() } else { name };
        if is_int_ty(&base_of(ann)) {
            if let Some(interval) = val.interval {
                if interval.0 < lo || interval.1 > hi {
                    let tup = format!("({}, {})", interval.0, interval.1);
                    self.diag(
                        "E112",
                        sym,
                        span,
                        format!(
                            "value range {} not provably within {} [{}, {}]",
                            tup, ann_name, lo, hi
                        ),
                        &tup,
                        &format!("{}..={}", lo, hi),
                        None,
                        None,
                    );
                }
            }
        }
        if base_of(ann) == T_STR && min_len_req > 0 && val.min_len < min_len_req {
            self.diag(
                "E112",
                sym,
                span,
                "string length not provably > 0 for refined type".to_string(),
                &format!("len>={}", val.min_len),
                "len>0",
                None,
                None,
            );
        }
    }

    fn len_target(&self, expr: &Expr) -> Option<String> {
        if expr.kind == "call" {
            if let Some(a) = &expr.a {
                if a.kind == "field" && a.value.as_str() == Some("len") {
                    if let Some(base) = &a.a {
                        if base.kind == "var" {
                            return base.value.as_str().map(|s| s.to_string());
                        }
                    }
                }
            }
            return None;
        }
        if expr.kind == "var" {
            return expr.value.as_str().map(|s| s.to_string());
        }
        None
    }

    fn is_len_call(&self, expr: &Expr) -> bool {
        expr.kind == "call" && self.len_target(expr).is_some()
    }

    pub fn register_refined(&mut self) {
        if self.refined_done {
            return;
        }
        self.refined_done = true;
        let mut aliases: Vec<TypeDef> = Vec::new();
        for (_mod, f) in &self.prog.modules.clone() {
            for it in &f.items {
                if let Item::Type(t) = it {
                    if t.kind == "alias" {
                        aliases.push(t.clone());
                    }
                }
            }
        }
        for it in &aliases {
            let base = self.tyref_to_ty(it.base.as_ref(), None);
            let (mut lo, mut hi, mut min_len) = if is_int_ty(&base_of(&base)) {
                let b = int_bounds(&base);
                (b.0, b.1, 0i128)
            } else {
                (ANY_I.0, ANY_I.1, 0i128)
            };
            if let Some(w) = &it.where_ {
                if w.kind == "range" {
                    if let Some(a) = &w.a {
                        if let Some(v) = a.value.as_int() {
                            lo = v;
                        }
                    }
                    if let Some(b) = &w.b {
                        if let Some(v) = b.value.as_int() {
                            hi = v;
                        }
                    }
                } else if w.kind == "binop" {
                    if self.len_target(w).is_some() {
                        let op = w.value.as_str().unwrap_or("");
                        let k = w.b.as_ref().and_then(|b| b.value.as_int()).unwrap_or(0);
                        if op == ">" || op == ">=" {
                            min_len = if op == ">" { k + 1 } else { k };
                        }
                    } else if w.b.as_ref().map(|b| b.value.as_int()).is_some()
                        && w.a.as_ref().map(|a| a.kind == "var").unwrap_or(false)
                    {
                        let k = w.b.as_ref().and_then(|b| b.value.as_int()).unwrap_or(0);
                        match w.value.as_str().unwrap_or("") {
                            ">" => lo = lo.max(k + 1),
                            ">=" => lo = lo.max(k),
                            "<" => hi = hi.min(k - 1),
                            "<=" => hi = hi.min(k),
                            _ => {}
                        }
                    }
                }
            }
            self.prog.refined.insert(
                it.name.clone(),
                Ty::Refined(Box::new(base), (lo, hi), min_len, it.name.clone()),
            );
        }
    }
}

// ------------------------------------------------------------------ walks
fn walk_expr<'a>(e: &'a Expr, f: &mut impl FnMut(&'a Expr)) {
    f(e);
    if let Some(a) = &e.a {
        walk_expr(a, f);
    }
    if let Some(b) = &e.b {
        walk_expr(b, f);
    }
    for it in &e.items {
        match it {
            ExprItem::Expr(x) => walk_expr(x, f),
            ExprItem::Pair(x, y) => {
                walk_expr(x, f);
                walk_expr(y, f);
            }
            ExprItem::Case(c) => match &c.payload {
                CasePayload::Expr(x) => walk_expr(x, f),
                CasePayload::Block(stmts) => {
                    for s in stmts {
                        walk_stmt_exprs(s, f);
                    }
                }
            },
        }
    }
    if let Some(b) = &e.body {
        walk_expr(b, f);
    }
}

fn walk_stmt_exprs<'a>(s: &'a Stmt, f: &mut impl FnMut(&'a Expr)) {
    if let Some(e) = &s.expr {
        walk_expr(e, f);
    }
    if let Some(e) = &s.cond {
        walk_expr(e, f);
    }
    if let Some(e) = &s.target {
        walk_expr(e, f);
    }
    for t in &s.then {
        walk_stmt_exprs(t, f);
    }
    for t in &s.els {
        walk_stmt_exprs(t, f);
    }
    for c in &s.cases {
        match &c.payload {
            CasePayload::Expr(x) => walk_expr(x, f),
            CasePayload::Block(stmts) => {
                for t in stmts {
                    walk_stmt_exprs(t, f);
                }
            }
        }
    }
}

fn expr_contains_kind(e: &Expr, kind: &str) -> bool {
    let mut found = false;
    walk_expr(e, &mut |n| {
        if n.kind == kind {
            found = true;
        }
    });
    found
}

fn collect_stmts<'a>(stmts: &'a [Stmt], out: &mut Vec<&'a Stmt>) {
    for s in stmts {
        out.push(s);
        collect_stmts(&s.then, out);
        collect_stmts(&s.els, out);
        for c in &s.cases {
            if let CasePayload::Block(b) = &c.payload {
                collect_stmts(b, out);
            }
        }
    }
}

fn root_var_name(mut e: &Expr) -> Option<String> {
    loop {
        match e.kind.as_str() {
            "field" | "index" | "paren" => match &e.a {
                Some(a) => e = a,
                None => return None,
            },
            _ => break,
        }
    }
    if e.kind == "var" {
        e.value.as_str().map(|s| s.to_string())
    } else {
        None
    }
}

impl Checker {
    pub fn dotted_name(&self, expr: Option<&Expr>) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        let mut e = expr;
        while let Some(x) = e {
            if x.kind != "field" {
                break;
            }
            parts.push(x.value.as_str()?.to_string());
            e = x.a.as_deref();
        }
        match e {
            Some(root) if root.kind == "var" => {
                parts.push(root.value.as_str()?.to_string());
                parts.reverse();
                Some(parts.join("."))
            }
            _ => None,
        }
    }

    pub fn lookup_fn(&self, dotted: &str) -> Option<FnSig> {
        if let Some(s) = self.prog.fns.get(dotted) {
            return Some(s.clone());
        }
        if let Some(s) = self.prog.fns.get(&format!("std::{}", dotted)) {
            return Some(s.clone());
        }
        let short = dotted.rsplit('.').next().unwrap_or(dotted);
        if let Some(q) = self.prog.fn_by_short.get(short) {
            let qmod = q.rsplit("::").next().unwrap_or(q.as_str());
            let _ = qmod;
            let prefix = q.rsplit_once("::").map(|(p, _)| p).unwrap_or("");
            if !dotted.contains('.') || dotted.starts_with(&prefix.replace("::", ".")) {
                return self.prog.fns.get(q).cloned();
            }
        }
        if let Some(q) = self.prog.fn_by_short.get(short) {
            return self.prog.fns.get(q).cloned();
        }
        None
    }

    fn key_hashable(&self, t: &Ty) -> bool {
        match self.resolve(t) {
            Ty::Int(_, _) | Ty::Float(_) | Ty::Bool | Ty::Str | Ty::Bytes | Ty::Any | Ty::Var(_) => true,
            Ty::Opt(inner) => self.key_hashable(&inner),
            Ty::Refined(base, _, _, _) => self.key_hashable(&base),
            Ty::Enum(name, variants) => {
                let eff = if name == "inline" {
                    let owners: Vec<&String> = self
                        .prog
                        .enums
                        .iter()
                        .filter(|(n, vs)| variants.contains(n) || vs.as_slice() == variants.as_slice())
                        .map(|(n, _)| n)
                        .collect();
                    if owners.len() != 1 {
                        return false;
                    }
                    owners[0].clone()
                } else {
                    name.clone()
                };
                self.derive_sig(&eff, "eq").is_some() && self.derive_sig(&eff, "hash").is_some()
            }
            Ty::Struct(name) => {
                if self.derive_sig(&name, "eq").is_none() || self.derive_sig(&name, "hash").is_none() {
                    return false;
                }
                match self.prog.struct_fields.iter().find(|(n, _)| n == &name) {
                    Some((_n, fields)) => fields.iter().all(|(_fn, ft)| self.key_hashable(ft)),
                    None => false,
                }
            }
            _ => false,
        }
    }

    fn check_key_ty(&mut self, t: &Ty, span: Span) {
        let rt = self.resolve(t);
        if !self.key_hashable(&rt) {
            let cur = self.cur_sym.clone();
            self.diag(
                "E188",
                &cur,
                span,
                format!(
                    "Map/Set key type {} is not hashable (struct/enum keys require @derive(Eq, Hash); list/dict/set keys are mutable)",
                    ty_str(&rt)
                ),
                &ty_str(&rt),
                "hashable key",
                None,
                None,
            );
        }
    }

    fn derive_sig(&self, type_name: &str, method: &str) -> Option<FnSig> {
        let suffix = derive_suffix(method)?;
        let q = self.prog.fn_by_short.get(&format!("{}__{}", type_name, suffix))?;
        self.prog.fns.get(q).cloned()
    }

    pub fn is_fallible(&self, expr: &Expr) -> bool {
        if expr.kind == "call" {
            let dotted = self.dotted_name(expr.a.as_deref());
            if let Some(d) = &dotted {
                if ["fs.read", "fs.write", "net.get", "net.post", "http.get", "http.post", "json.decode"]
                    .contains(&d.as_str())
                {
                    return true;
                }
                if let Some(sig) = self.lookup_fn(d) {
                    if !sig.effects.is_empty() {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn check_derived_call(
        &mut self,
        sig: &FnSig,
        expr: &Expr,
        env: &mut Env,
        allowed: &BTreeSet<String>,
        receiver_taint: &str,
        skip_receiver: bool,
    ) -> ValInfo {
        let params: Vec<(String, Ty, String, bool)> = if skip_receiver {
            sig.params.iter().skip(1).cloned().collect()
        } else {
            sig.params.clone()
        };
        let mut taint = receiver_taint.to_string();
        for (i, a_item) in expr.items.iter().enumerate() {
            if let ExprItem::Expr(a) = a_item {
                let av = self.check_expr(a, env, allowed, true);
                if av.taint == "secret" || taint == "secret" {
                    taint = "secret".to_string();
                }
                if i < params.len() {
                    let pty = params[i].1.clone();
                    let cur = self.cur_sym.clone();
                    self.unify(&cur, av.ty.clone(), pty, a.span);
                }
            }
        }
        ValInfo::of_taint(self.resolve(&sig.ret), "arc", &taint)
    }

    // ------------------------------------------------------------ entry
    /// Slot mode recorded for a parameter of `sym` (RIR lowering).
    pub fn slot_mode_of(&self, sym: &str, param: &str) -> Option<String> {
        self.slot_modes
            .get(sym)
            .and_then(|m| m.get(param))
            .cloned()
    }

    /// Recorded Mutex construction level for a span start (RIR).
    pub fn mutex_level_of(&self, start: u32) -> i64 {
        self.mutex_levels.get(&start).copied().unwrap_or(0) as i64
    }

    pub fn check_program(&mut self) -> Vec<Diagnostic> {
        self.register_refined();
        let modules = self.prog.modules.clone();
        for (mod_name, f) in &modules {
            for it in &f.items {
                if let Item::Fn(fd) = it {
                    if fd.kind == "fn" {
                        check_err_constraint(self, mod_name, fd);
                    }
                }
            }
        }
        for (mod_name, f) in &modules {
            for it in &f.items {
                if let Item::Fn(fd) = it {
                    if fd.kind == "fn" {
                        self.check_fn(mod_name, fd);
                    }
                }
            }
        }
        for (mod_name, f) in &modules {
            for it in &f.items {
                if let Item::Fn(fd) = it {
                    if matches!(fd.kind.as_str(), "test" | "prop" | "verify") {
                        self.check_fn(mod_name, fd);
                    }
                }
            }
        }
        self.diags.clone()
    }

    fn check_equiv_attr(&mut self, sym: &str, mod_name: &str, decl: &FnDef, a: &Attr) {
        // @equiv(ref): differential-equivalence declaration. Verified
        // by `rift equiv` (Tier-1 fuzz / Tier-2 prove); the checker
        // only validates that the target exists and the signatures
        // are interchangeable (same arity, equal concrete param tys).
        if a.args.is_empty() {
            self.diag("E186", sym, decl.span, "@equiv needs a reference function name".to_string(), "missing target", "@equiv(fn)", None, None);
            return;
        }
        let refr = if a.args.len() == 1 {
            a.args[0].clone()
        } else if a.args.len() == 2 {
            format!("{}::{}", a.args[0], a.args[1])
        } else {
            self.diag("E186", sym, decl.span, format!("malformed @equiv target '{}'", a.args.join(" ")), &a.args.join(" "), "fn or mod::fn", None, None);
            return;
        };
        let qname = if refr.contains("::") { refr } else { format!("{}::{}", mod_name, refr) };
        if qname == sym {
            self.diag("E187", sym, decl.span, "@equiv target is the function itself".to_string(), &qname, "a different fn to compare against", None, None);
            return;
        }
        let ref_sig = match self.lookup_fn(&qname) {
            Some(s) => s,
            None => {
                self.diag("E186", sym, decl.span, format!("@equiv target '{}' not found", qname), &qname, "declared fn name (fn or mod::fn)", None, None);
                return;
            }
        };
        let own_params: Vec<(String, Ty, String, bool)> =
            self.lookup_fn(sym).map(|s| s.params).unwrap_or_default();
        if own_params.len() != ref_sig.params.len() {
            self.diag(
                "E187",
                sym,
                decl.span,
                format!("@equiv signature mismatch: '{}' takes {} params, '{}' takes {}", sym, own_params.len(), qname, ref_sig.params.len()),
                &format!("{} params", own_params.len()),
                &format!("{} params", ref_sig.params.len()),
                None,
                None,
            );
            return;
        }
        for ((on, oty, _, _), (_, rty, _, _)) in own_params.iter().zip(ref_sig.params.iter()) {
            if ty_has_var(oty) || ty_has_var(rty) {
                continue;
            }
            if *oty != *rty {
                self.diag(
                    "E187",
                    sym,
                    decl.span,
                    format!("@equiv signature mismatch: param '{}' is {} in '{}' but {} in '{}'", on, ty_str(oty), sym, ty_str(rty), qname),
                    &ty_str(oty),
                    &ty_str(rty),
                    None,
                    None,
                );
                return;
            }
        }
    }

    pub fn check_fn(&mut self, mod_name: &str, decl: &FnDef) {
        let sym = format!("{}::{}", mod_name, decl.name);
        self.cur_sym = sym.clone();
        self.cur_is_async = decl.is_async;
        self.await_stmt_ok = false;
        if self.cur_is_async && (!decl.reqs.is_empty() || !decl.enss.is_empty()) {
            self.diag(
                "E167",
                &sym,
                decl.span,
                "contracts (req/ens) on async fn are not supported yet; wrap the async fn in a plain fn".to_string(),
                "req/ens on async fn",
                "plain fn wrapper",
                None,
                None,
            );
        }
        for c in decl.reqs.iter().chain(decl.enss.iter()) {
            if expr_contains_kind(c, "await") {
                self.diag(
                    "E167",
                    &sym,
                    decl.span,
                    "await is not allowed inside req/ens contracts".to_string(),
                    "await in contract",
                    "plain contract expression",
                    None,
                    None,
                );
                break;
            }
        }
        for a in &decl.attrs {
            if a.name == "equiv" {
                self.check_equiv_attr(&sym, mod_name, decl, a);
                break;
            }
        }
        self.held_locks = Vec::new();
        self.held_vars = HashMap::new();
        self.generic_map = decl
            .generics
            .iter()
            .map(|(g, _)| {
                let t = self.fresh();
                (g.clone(), t)
            })
            .collect();
        self.cur_effect_end = decl.effect_span_end;
        let (ret_ty, _ret_own) = if decl.ret.is_none() {
            (T_VOID, "arc".to_string())
        } else {
            let r = decl.ret.as_ref().unwrap();
            let ro = if r.own == "~" {
                "~".to_string()
            } else if r.own == "own" {
                "own".to_string()
            } else {
                "arc".to_string()
            };
            let gm = self.generic_map.clone();
            let t = self.tyref_to_ty(Some(r), Some(&gm));
            if ro == "~" {
                self.diag(
                    "E140",
                    &sym,
                    decl.span,
                    "second-class borrow ~T cannot be a return type".to_string(),
                    "~T",
                    "T or own T",
                    Some("own T".to_string()),
                    None,
                );
            }
            (t, ro)
        };
        self.cur_ret = ret_ty.clone();
        let mut env: Env = HashMap::new();
        let mut modes: HashMap<String, String> = HashMap::new();
        for p in &decl.params {
            let ty = if p.ty.is_none() {
                self.diag(
                    "E120",
                    &sym,
                    p.span,
                    format!(
                        "parameter '{}' needs an explicit type (boundary signatures are explicit in RIFT)",
                        p.name
                    ),
                    "inferred",
                    "explicit type",
                    None,
                    None,
                );
                self.fresh()
            } else {
                let gm = self.generic_map.clone();
                self.tyref_to_ty(p.ty.as_ref(), Some(&gm))
            };
            let own = if p.own == "~" {
                "~"
            } else if p.own == "own" {
                "own"
            } else {
                "arc"
            };
            let mut v = ValInfo::of_taint(
                ty,
                own,
                if p.secret() { "secret" } else { "public" },
            );
            v.mutable = false;
            env.insert(p.name.clone(), v);
            modes.insert(p.name.clone(), own.to_string());
        }
        let contract_allowed: BTreeSet<String> = if decl.kind == "fn" {
            decl.effects.iter().cloned().collect()
        } else {
            all_effects()
        };
        // Lock state established by contract expressions never
        // leaks into the body check (mirrors the branch saves).
        let contract_locks = self.held_locks.clone();
        let contract_vars = self.held_vars.clone();
        self.contract_ctx = Some("req");
        for r in &decl.reqs {
            self.check_expr(r, &mut env, &contract_allowed, true);
            self.apply_predicate(r, &mut env, true);
        }
        self.contract_ctx = Some("ens");
        for e in &decl.enss {
            // Python: eenv = dict(env) (shallow) — moves inside ens
            // checks mark the shared ValInfos moved.
            let mut eenv = env.clone();
            eenv.insert("res".to_string(), ValInfo::of(ret_ty.clone()));
            self.check_expr(e, &mut eenv, &contract_allowed, true);
            for (k, v) in &eenv {
                if v.moved {
                    if let Some(orig) = env.get_mut(k) {
                        orig.moved = true;
                    }
                }
            }
        }
        self.contract_ctx = None;
        self.held_locks = contract_locks;
        self.held_vars = contract_vars;
        if decl.is_extern {
            self.check_extern(decl, &sym, &ret_ty);
            self.slot_modes.insert(sym.clone(), modes);
            self.generic_map = HashMap::new();
            return;
        }
        let allowed: BTreeSet<String> = if decl.kind != "fn" {
            all_effects()
        } else {
            decl.effects.iter().cloned().collect()
        };
        self.check_block(&decl.body, &mut env, &allowed, &sym);
        if !self.held_locks.is_empty() {
            let mx = *self.held_locks.iter().max().unwrap();
            self.diag(
                "E154",
                &sym,
                decl.span,
                format!(
                    "lock held at fn exit ({} @lvl({}) still held)",
                    self.held_locks.len(),
                    mx
                ),
                &format!("@lvl({}) held", mx),
                "unlock before return",
                None,
                None,
            );
        }
        self.slot_modes.insert(sym.clone(), modes);
        self.generic_map = HashMap::new();
    }

    fn check_extern(&mut self, decl: &FnDef, sym: &str, ret_ty: &Ty) {
        if !decl.effects.iter().any(|e| e == "Unsafe") {
            let ins = if decl.effects.is_empty() {
                " !Unsafe".to_string()
            } else {
                ", Unsafe".to_string()
            };
            let have = if decl.effects.is_empty() {
                "pure".to_string()
            } else {
                decl.effects.join(", ")
            };
            self.diag(
                "E201",
                sym,
                decl.span,
                "extern fn must declare !Unsafe (native code is outside the sandbox)".to_string(),
                &have,
                "!Unsafe",
                Some(ins),
                Some(decl.effect_span_end),
            );
        }

        fn ffi_base(ck: &Checker, ty: &Ty) -> (Ty, bool) {
            let r = ck.resolve(ty);
            match r {
                Ty::Opt(inner) => (ck.resolve(&inner), true),
                other => (other, false),
            }
        }
        fn ok_scalar(ty: &Ty, allow_void: bool) -> bool {
            matches!(ty, Ty::Int(..) | Ty::Float(_) | Ty::Bool | Ty::Str | Ty::Ptr)
                || (allow_void && *ty == T_VOID)
        }

        for p in &decl.params {
            if p.secret() {
                self.diag(
                    "E210",
                    sym,
                    p.span,
                    format!(
                        "@secret parameter '{}' cannot cross an extern fn boundary",
                        p.name
                    ),
                    "@secret",
                    "redact(...) before the call",
                    None,
                    None,
                );
            }
            if p.own == "~" {
                self.diag(
                    "E101",
                    sym,
                    p.span,
                    format!(
                        "borrowed parameter '{}' cannot cross an extern fn boundary",
                        p.name
                    ),
                    "~T",
                    "owned value",
                    None,
                    None,
                );
            }
            let pty = if p.ty.is_some() {
                let gm = self.generic_map.clone();
                self.tyref_to_ty(p.ty.as_ref(), Some(&gm))
            } else {
                T_ANY
            };
            let (base, is_opt) = ffi_base(self, &pty);
            if is_opt && base == T_STR {
                self.diag(
                    "E101",
                    sym,
                    p.span,
                    format!(
                        "optional str parameter '{}' is return-only at the FFI boundary",
                        p.name
                    ),
                    "str?",
                    "str",
                    None,
                    None,
                );
                continue;
            }
            if !ok_scalar(&base, false) {
                self.diag(
                    "E101",
                    sym,
                    p.span,
                    format!(
                        "parameter '{}' type cannot cross an extern fn boundary",
                        p.name
                    ),
                    &py_tuple_repr_ty(&base),
                    "i64/u64/i32/u32/f32/f64/bool/str/Ptr",
                    None,
                    None,
                );
            }
        }
        let (rbase, ropt) = ffi_base(self, ret_ty);
        if ropt && rbase != T_STR && rbase != Ty::Ptr {
            self.diag(
                "E101",
                sym,
                decl.span,
                "optional return at the FFI boundary is only supported for str?/Ptr?".to_string(),
                &py_tuple_repr_ty(ret_ty),
                "str? or Ptr?",
                None,
                None,
            );
        } else if !ok_scalar(&rbase, true) {
            self.diag(
                "E101",
                sym,
                decl.span,
                "return type cannot cross an extern fn boundary".to_string(),
                &py_tuple_repr_ty(ret_ty),
                "i64/u64/i32/u32/f32/f64/bool/str/Ptr/str?/Ptr?/void",
                None,
                None,
            );
        }
    }

    pub fn apply_predicate(&mut self, expr: &Expr, env: &mut Env, truth: bool) {
        if !truth {
            return;
        }
        if expr.kind == "binop" && expr.value.as_str() == Some("and") {
            if let Some(a) = &expr.a {
                self.apply_predicate(a, env, true);
            }
            if let Some(b) = &expr.b {
                self.apply_predicate(b, env, true);
            }
            return;
        }
        if expr.kind != "binop" {
            return;
        }
        let op = expr.value.as_str().unwrap_or("").to_string();
        let (lhs, rhs) = match (&expr.a, &expr.b) {
            (Some(a), Some(b)) => (a.as_ref(), b.as_ref()),
            _ => return,
        };
        if (op == "<" || op == "<=") && lhs.kind == "var" && self.is_len_call(rhs) {
            if let (Some(var), Some(arr)) = (lhs.value.as_str(), self.len_target(rhs)) {
                if let Some(info) = env.get_mut(var) {
                    info.lt_len_of.insert(arr.clone());
                }
                if let Some(info) = env.get_mut(&arr) {
                    info.min_len = info.min_len.max(1);
                }
            }
            return;
        }
        if (op == ">" || op == ">=") && self.is_len_call(lhs) && rhs.kind == "var" {
            if let (Some(arr), Some(var)) = (self.len_target(lhs), rhs.value.as_str()) {
                if let Some(info) = env.get_mut(var) {
                    info.lt_len_of.insert(arr.clone());
                }
                if let Some(info) = env.get_mut(&arr) {
                    info.min_len = info.min_len.max(1);
                }
            }
            return;
        }
        if (op == ">" || op == ">=") && self.is_len_call(lhs) && rhs.kind == "int" {
            if let Some(arr) = self.len_target(lhs) {
                if let Some(info) = env.get_mut(&arr) {
                    let k = rhs.value.as_int().unwrap_or(0);
                    let need = if op == ">" { k + 1 } else { k };
                    info.min_len = info.min_len.max(need);
                }
            }
            return;
        }
        let mut var_k: Option<(String, i128, String)> = None;
        if lhs.kind == "var" {
            if let (Some(v), Some(k)) = (lhs.value.as_str(), rhs.value.as_int()) {
                if rhs.kind == "int" {
                    var_k = Some((v.to_string(), k, op.clone()));
                }
            }
        }
        if var_k.is_none() && rhs.kind == "var" {
            if let (Some(v), Some(k)) = (rhs.value.as_str(), lhs.value.as_int()) {
                if lhs.kind == "int" {
                    let eff = match op.as_str() {
                        "<" => ">",
                        "<=" => ">=",
                        ">" => "<",
                        ">=" => "<=",
                        "==" => "==",
                        other => other,
                    };
                    var_k = Some((v.to_string(), k, eff.to_string()));
                }
            }
        }
        if let Some((var, k, eff_op)) = var_k {
            if let Some(info) = env.get_mut(&var) {
                let cur = info.interval.unwrap_or(ANY_I);
                let (mut lo, mut hi) = cur;
                match eff_op.as_str() {
                    ">" => lo = lo.max(k + 1),
                    ">=" => lo = lo.max(k),
                    "<" => hi = hi.min(k - 1),
                    "<=" => hi = hi.min(k),
                    "==" => {
                        lo = k;
                        hi = k;
                    }
                    _ => {}
                }
                info.interval = Some((lo, hi));
            }
        }
    }

    pub fn lookup_var(&mut self, env: &mut Env, name: &str, span: Span, consume: bool) -> ValInfo {
        let info = match env.get(name) {
            None => {
                let cur = self.cur_sym.clone();
                self.diag(
                    "E102",
                    &cur,
                    span,
                    format!("unknown identifier '{}'", name),
                    "unbound",
                    "declared binding",
                    None,
                    None,
                );
                return ValInfo::of(self.fresh());
            }
            Some(i) => i.clone(),
        };
        if info.moved {
            let cur = self.cur_sym.clone();
            self.diag(
                "E141",
                &cur,
                span,
                format!("use of moved `own` binding '{}'", name),
                "moved",
                "live value",
                None,
                None,
            );
        }
        let out = info.clone();
        if consume && info.own == "own" {
            if let Some(slot) = env.get_mut(name) {
                slot.moved = true;
            }
        }
        out
    }

    fn record_mutex_level(&mut self, expr: Option<&Expr>, ty: &Ty) {
        if let Some(e) = expr {
            let rt = self.resolve(ty);
            if let Ty::Mutex(_, level) = rt {
                if e.kind == "call" {
                    self.mutex_levels.insert(e.span.start, level);
                }
            }
        }
    }

    pub fn check_block(
        &mut self,
        stmts: &[Stmt],
        env: &mut Env,
        allowed: &BTreeSet<String>,
        sym: &str,
    ) {
        for (bi, st) in stmts.iter().enumerate() {
            let k = st.kind.as_str();
            self.await_stmt_ok = self.cur_is_async
                && matches!(k, "let" | "assign" | "ret" | "expr" | "assert")
                && st
                    .expr
                    .as_ref()
                    .map(|e| e.kind == "await")
                    .unwrap_or(false);
            match k {
                "let" => {
                    if let Some(e) = &st.expr {
                        let prev_hole = self.hole_expected.clone();
                        if let Some(ty) = &st.ty {
                            let gm = self.generic_map.clone();
                            self.hole_expected = Some(self.tyref_to_ty(Some(ty), Some(&gm)));
                        }
                        let mut v = self.check_expr(e, env, allowed, true);
                        self.hole_expected = prev_hole;
                        if let Some(ty) = &st.ty {
                            let gm = self.generic_map.clone();
                            let ann = self.tyref_to_ty(Some(ty), Some(&gm));
                            self.unify(sym, v.ty.clone(), ann.clone(), st.span);
                            self.check_refined_assign(sym, &ann, &v, st.span);
                            v.ty = ann.clone();
                            if is_int_ty(&base_of(&ann)) && v.interval.is_none() {
                                v.interval = Some(int_bounds(&ann));
                            }
                            self.record_mutex_level(Some(e), &ann);
                        }
                        if !st.own.is_empty() {
                            v.own = if st.own == "~" { "~".to_string() } else { "own".to_string() };
                        }
                        v.mutable = st.is_mut;
                        env.insert(st.name.clone(), v);
                    }
                }
                "ret" => {
                    if let Some(e) = &st.expr {
                        let prev_hole = self.hole_expected.clone();
                        self.hole_expected = Some(self.cur_ret.clone());
                        let v = self.check_expr(e, env, allowed, true);
                        self.hole_expected = prev_hole;
                        if v.own == "~" {
                            self.diag(
                                "E140",
                                sym,
                                st.span,
                                "cannot return second-class ~T borrow".to_string(),
                                "~T",
                                "owned value",
                                None,
                                None,
                            );
                        }
                        let rt = self.cur_ret.clone();
                        self.record_mutex_level(Some(e), &rt);
                        if matches!(rt, Ty::Opt(_)) && !matches!(self.resolve(&v.ty), Ty::Opt(_)) {
                            // implicit Some wrap
                        } else {
                            self.unify(sym, v.ty.clone(), rt.clone(), st.span);
                            self.check_refined_assign(sym, &rt, &v, st.span);
                        }
                    } else {
                        let rt = self.cur_ret.clone();
                        self.unify(sym, T_VOID, rt, st.span);
                    }
                }
                "expr" => {
                    if let Some(e) = &st.expr {
                        self.check_expr(e, env, allowed, true);
                    }
                }
                "assert" | "inv" => {
                    if let Some(e) = &st.expr {
                        let v = self.check_expr(e, env, allowed, true);
                        self.unify(sym, v.ty.clone(), T_BOOL, st.span);
                    }
                }
                "assign" => {
                    if let Some(e) = &st.expr {
                        let v = self.check_expr(e, env, allowed, true);
                        if let Some(t) = &st.target {
                            if t.kind == "var" {
                                if let Some(name) = t.value.as_str() {
                                    if let Some(info) = env.get(name) {
                                        let ity = info.ty.clone();
                                        self.record_mutex_level(Some(e), &ity);
                                    }
                                }
                            }
                        }
                        if let Some(t) = &st.target {
                            self.check_assign_target(t, &v, env, allowed);
                        }
                    }
                }
                "if" => {
                    if let Some(cond) = &st.cond {
                        let cv = self.check_expr(cond, env, allowed, true);
                        self.unify(sym, cv.ty.clone(), T_BOOL, st.span);
                        let mut tenv = clone_env(env);
                        self.apply_predicate(cond, &mut tenv, true);
                        let save = self.held_locks.clone();
                        let save_vars = self.held_vars.clone();
                        self.check_block(&st.then, &mut tenv, allowed, sym);
                        let then_locks = self.held_locks.clone();
                        let then_vars = self.held_vars.clone();
                        self.held_locks = save.clone();
                        self.held_vars = save_vars.clone();
                        let mut eenv = clone_env(env);
                        self.check_block(&st.els, &mut eenv, allowed, sym);
                        if then_locks == self.held_locks {
                            self.held_locks = then_locks;
                            self.held_vars = then_vars;
                        } else {
                            self.held_locks = save;
                            self.held_vars = save_vars;
                        }
                        self.merge_into(env, &tenv, &eenv);
                    }
                }
                "while" => {
                    if let Some(cond) = &st.cond {
                        let cv = self.check_expr(cond, env, allowed, true);
                        self.unify(sym, cv.ty.clone(), T_BOOL, st.span);
                        let mut wenv = clone_env(env);
                        self.apply_predicate(cond, &mut wenv, true);
                        let save = self.held_locks.clone();
                        let save_vars = self.held_vars.clone();
                        self.check_block(&st.then, &mut wenv, allowed, sym);
                        self.held_locks = save;
                        self.held_vars = save_vars;
                    }
                }
                "for" => {
                    let save = self.held_locks.clone();
                    let save_vars = self.held_vars.clone();
                    self.check_for(st, env, allowed, sym);
                    self.held_locks = save;
                    self.held_vars = save_vars;
                }
                "with" => {
                    let mut effs = allowed.clone();
                    if !st.mock_eff.is_empty() {
                        effs.insert(st.mock_eff.clone());
                        if let Some(e) = &st.expr {
                            if e.kind == "call" {
                                for a in e.expr_items() {
                                    self.check_expr(a, env, allowed, true);
                                }
                            }
                        }
                    } else if let Some(e) = &st.expr {
                        self.check_expr(e, env, allowed, true);
                    }
                    let mut wenv = clone_env(env);
                    let save = self.held_locks.clone();
                    let save_vars = self.held_vars.clone();
                    self.check_block(&st.then, &mut wenv, &effs, sym);
                    self.held_locks = save;
                    self.held_vars = save_vars;
                    let snap = env.clone();
                    self.merge_into(env, &wenv, &snap);
                }
                "match" => {
                    let save = self.held_locks.clone();
                    let save_vars = self.held_vars.clone();
                    if bi + 1 == stmts.len() && self.cur_ret != T_VOID {
                        let mv = self.check_match(
                            st.expr.as_deref(),
                            &st.cases,
                            env,
                            allowed,
                            sym,
                            true,
                            st.span,
                        );
                        let rt = self.cur_ret.clone();
                        self.unify(sym, mv.ty.clone(), rt, st.span);
                    } else {
                        self.check_match(
                            st.expr.as_deref(),
                            &st.cases,
                            env,
                            allowed,
                            sym,
                            false,
                            st.span,
                        );
                    }
                    self.held_locks = save;
                    self.held_vars = save_vars;
                }
                _ => {}
            }
        }
    }

    fn merge_into(&mut self, dst: &mut Env, a: &Env, b: &Env) {
        let names: Vec<String> = dst.keys().cloned().collect();
        for name in names {
            let ia = a.get(&name).cloned();
            let ib = b.get(&name).cloned();
            if ia.is_none() || ib.is_none() {
                continue;
            }
            let (ia, ib) = (ia.unwrap(), ib.unwrap());
            if let Some(d) = dst.get_mut(&name) {
                d.interval = iv_join(ia.interval, ib.interval);
                d.lt_len_of = ia
                    .lt_len_of
                    .intersection(&ib.lt_len_of)
                    .cloned()
                    .collect();
                d.min_len = ia.min_len.min(ib.min_len);
                d.taint = if ia.taint == "secret" || ib.taint == "secret" {
                    "secret".to_string()
                } else {
                    "public".to_string()
                };
                d.moved = ia.moved || ib.moved;
            }
        }
    }

    fn check_assign_target(
        &mut self,
        target: &Expr,
        val: &ValInfo,
        env: &mut Env,
        allowed: &BTreeSet<String>,
    ) {
        let cur = self.cur_sym.clone();
        if target.kind == "var" {
            let name = target.value.as_str().unwrap_or("").to_string();
            let info = env.get(&name).cloned();
            if let Some(info) = &info {
                if !info.mutable && !info.moved {
                    self.diag(
                        "E121",
                        &cur,
                        target.span,
                        format!(
                            "cannot assign to immutable binding '{}'; declare it with `mut`",
                            name
                        ),
                        "let",
                        "mut",
                        None,
                        None,
                    );
                }
            }
            if info.is_none() {
                self.diag(
                    "E102",
                    &cur,
                    target.span,
                    format!("assignment to unknown '{}'", name),
                    "",
                    "",
                    None,
                    None,
                );
                return;
            }
            let info = info.unwrap();
            self.unify(&cur, val.ty.clone(), info.ty.clone(), target.span);
            self.check_refined_assign(&cur, &info.ty, val, target.span);
        } else if target.kind == "field" {
            if let Some(a) = &target.a {
                let base = self.check_expr(a, env, allowed, false);
                let bt = self.resolve(&base.ty);
                if let Ty::Struct(sname) = &bt {
                    if let Some(fields) = self.prog.struct_field_ty(sname).cloned() {
                        let fname = target.value.as_str().unwrap_or("").to_string();
                        match fields.iter().find(|(n, _)| *n == fname) {
                            Some((_, fty)) => {
                                let fty = fty.clone();
                                self.unify(&cur, val.ty.clone(), fty, target.span);
                                if val.own == "~" {
                                    self.diag(
                                        "E140",
                                        &cur,
                                        target.span,
                                        "cannot store ~T borrow into a heap field".to_string(),
                                        "~T",
                                        "owned value",
                                        None,
                                        None,
                                    );
                                }
                            }
                            None => {
                                self.diag_cands(
                                    "E103",
                                    &cur,
                                    target.span,
                                    format!("'{}' has no field '{}'", sname, fname),
                                    "",
                                    "",
                                    None,
                                    None,
                                    fields.iter().map(|(n, _)| n.clone()).collect(),
                                );
                            }
                        }
                    }
                }
            }
        } else if target.kind == "index" {
            self.check_expr(target, env, allowed, true);
        }
    }

    fn check_for(&mut self, st: &Stmt, env: &mut Env, allowed: &BTreeSet<String>, sym: &str) {
        let it = match &st.expr {
            Some(e) => e.as_ref(),
            None => return,
        };
        let mut elem_ty = T_ANY;
        if it.kind == "range" {
            if let Some(a) = &it.a {
                self.check_expr(a, env, allowed, true);
            }
            if let Some(b) = &it.b {
                self.check_expr(b, env, allowed, true);
                // Python computes len_arr and a throwaway ValInfo with
                // lt_len_of — but never applies it to the loop var.
                let _len_arr = if self.is_len_call(b) {
                    self.len_target(b)
                } else {
                    None
                };
            }
            elem_ty = T_U64;
        } else {
            let v = self.check_expr(it, env, allowed, true);
            let bt = self.resolve(&v.ty);
            match &bt {
                Ty::List(e) => elem_ty = (**e).clone(),
                Ty::VecT(e, _) => elem_ty = (**e).clone(),
                Ty::Str | Ty::Bytes => elem_ty = bt.clone(),
                Ty::Any => elem_ty = self.fresh(),
                _ => {
                    self.diag(
                        "E104",
                        sym,
                        st.span,
                        "for-loop iterable is not a list/range/str".to_string(),
                        &ty_str(&bt),
                        "[T]",
                        None,
                        None,
                    );
                }
            }
        }
        let mut fenv = clone_env(env);
        let mut lv = ValInfo::of(elem_ty);
        lv.mutable = false;
        fenv.insert(st.var.clone(), lv);
        self.check_block(&st.then, &mut fenv, allowed, sym);
        let snap = env.clone();
        self.merge_into(env, &fenv, &snap);
    }

    fn pattern_resolution(
        &mut self,
        vname: &str,
        span: Span,
        sym: &str,
        st_ty: &Ty,
        is_opt: bool,
    ) -> Option<(String, Option<Ty>)> {
        let inner: Ty = if is_opt {
            match st_ty {
                Ty::Opt(i) => (**i).clone(),
                other => other.clone(),
            }
        } else {
            st_ty.clone()
        };
        if is_opt && vname == "Some" {
            return Some(("opt_some".to_string(), Some(inner)));
        }
        if let Ty::Result(t, e) = &inner {
            if vname == "Ok" {
                return Some(("result_ok".to_string(), Some((**t).clone())));
            }
            if vname == "Err" {
                return Some(("result_err".to_string(), Some((**e).clone())));
            }
        }
        if let Ty::Enum(_, vs) = &inner {
            if !vs.iter().any(|v| v == vname) {
                self.diag(
                    "E111",
                    sym,
                    span,
                    format!("variant '{}' is not part of {}", vname, ty_str(&inner)),
                    vname,
                    &ty_str(&inner),
                    None,
                    None,
                );
            }
            return Some(("enum".to_string(), None));
        }
        if matches!(inner, Ty::Any | Ty::Var(_)) {
            return None;
        }
        self.diag(
            "E111",
            sym,
            span,
            format!(
                "match pattern '{}' does not match subject type {}",
                vname,
                ty_str(st_ty)
            ),
            vname,
            &ty_str(st_ty),
            None,
            None,
        );
        None
    }

    pub fn check_match(
        &mut self,
        subj: Option<&Expr>,
        cases: &[MatchCase],
        env: &mut Env,
        allowed: &BTreeSet<String>,
        sym: &str,
        want_value: bool,
        span: Span,
    ) -> ValInfo {
        let subj_v = match subj {
            Some(e) => self.check_expr(e, env, allowed, true),
            None => ValInfo::of(T_ANY),
        };
        let st_ty = self.resolve(&subj_v.ty);
        let is_opt = matches!(st_ty, Ty::Opt(_));
        let inner = match &st_ty {
            Ty::Opt(i) => (**i).clone(),
            other => other.clone(),
        };
        let variants: Option<Vec<String>> = match &inner {
            Ty::Enum(_, vs) => Some(vs.clone()),
            _ => None,
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut has_wild = false;
        let result = if want_value { self.fresh() } else { T_VOID };
        for case in cases {
            let pat = &case.pattern;
            let patval = pat.value.as_str().unwrap_or("").to_string();
            let mut cenv = clone_env(env);
            match pat.kind.as_str() {
                "variant" => {
                    seen.insert(patval.clone());
                    let resolution =
                        self.pattern_resolution(&patval, pat.span, sym, &st_ty, is_opt);
                    match &resolution {
                        Some((pkind, pty)) => {
                            // v0.5: payload binds on payload-enum
                            // variants (e.g. `Int(n)` on DbVal) record
                            // the "enum_payload" kind; user-enum
                            // patterns keep the v0.4 E111 behaviour.
                            let pkind_eff = if pkind == "enum"
                                && !pat.args.is_empty()
                                && matches!(&inner, Ty::Enum(en, _) if self.prog.payload_enums.contains(en))
                            {
                                "enum_payload".to_string()
                            } else {
                                pkind.clone()
                            };
                            self.pattern_kinds
                                .insert(pat.span.start, pkind_eff.clone());
                            if !pat.args.is_empty() {
                                if matches!(
                                    pkind_eff.as_str(),
                                    "result_ok" | "result_err" | "opt_some" | "enum_payload"
                                ) {
                                    if pat.args.len() != 1 {
                                        self.diag(
                                            "E111",
                                            sym,
                                            pat.span,
                                            format!(
                                                "variant '{}' takes exactly one payload pattern",
                                                patval
                                            ),
                                            &pat.args.len().to_string(),
                                            "1",
                                            None,
                                            None,
                                        );
                                    } else {
                                        let sub = &pat.args[0];
                                        let subname =
                                            sub.value.as_str().unwrap_or("").to_string();
                                        if sub.kind == "bind" {
                                            cenv.insert(
                                                subname,
                                                ValInfo::of(
                                                    pty.clone().unwrap_or(T_ANY),
                                                ),
                                            );
                                        } else if sub.kind != "wild" {
                                            self.diag(
                                                "E111",
                                                sym,
                                                sub.span,
                                                "payload pattern must be a binding or '_'".to_string(),
                                                &sub.kind,
                                                "bind or _",
                                                None,
                                                None,
                                            );
                                        }
                                    }
                                } else {
                                    self.diag(
                                        "E111",
                                        sym,
                                        pat.span,
                                        format!("variant '{}' has no payload", patval),
                                        &patval,
                                        "payload-less variant",
                                        None,
                                        None,
                                    );
                                }
                            } else {
                                cenv.insert(patval.clone(), ValInfo::of(inner.clone()));
                            }
                        }
                        None => {
                            if !pat.args.is_empty() {
                                self.diag(
                                    "E111",
                                    sym,
                                    pat.span,
                                    format!("variant '{}' has no payload", patval),
                                    &patval,
                                    "payload-less variant",
                                    None,
                                    None,
                                );
                            } else {
                                cenv.insert(patval.clone(), ValInfo::of(inner.clone()));
                            }
                        }
                    }
                }
                "bind" => {
                    cenv.insert(patval.clone(), ValInfo::of(inner.clone()));
                    has_wild = true;
                }
                "wild" => {
                    has_wild = true;
                }
                "none" => {
                    seen.insert("None".to_string());
                }
                _ => {}
            }
            let cval = if case.is_block {
                match &case.payload {
                    CasePayload::Block(stmts) => {
                        self.check_block(stmts, &mut cenv, allowed, sym);
                        let mut cv = ValInfo::of(T_VOID);
                        if let Some(last) = stmts.last() {
                            if last.kind == "expr" {
                                if let Some(le) = &last.expr {
                                    cv = self.check_expr(le, &mut cenv, allowed, true);
                                }
                            }
                        }
                        cv
                    }
                    CasePayload::Expr(e) => self.check_expr(e, &mut cenv, allowed, true),
                }
            } else {
                match &case.payload {
                    CasePayload::Expr(e) => self.check_expr(e, &mut cenv, allowed, true),
                    CasePayload::Block(stmts) => {
                        self.check_block(stmts, &mut cenv, allowed, sym);
                        ValInfo::of(T_VOID)
                    }
                }
            };
            if want_value {
                self.unify(sym, cval.ty.clone(), result.clone(), pat.span);
            }
        }
        let need_list: Option<Vec<String>> = if is_opt {
            if let Some(vs) = &variants {
                let mut nl = vs.clone();
                nl.push("None".to_string());
                Some(nl)
            } else if matches!(inner, Ty::Result(_, _)) {
                Some(vec![
                    "Ok".to_string(),
                    "Err".to_string(),
                    "None".to_string(),
                ])
            } else {
                Some(vec!["Some".to_string(), "None".to_string()])
            }
        } else if matches!(st_ty, Ty::Result(_, _)) {
            Some(vec!["Ok".to_string(), "Err".to_string()])
        } else {
            variants.clone()
        };
        if let Some(need_list) = &need_list {
            if !has_wild {
                let missing: Vec<String> = need_list
                    .iter()
                    .filter(|v| {
                        !(seen.contains(*v)
                            || (is_opt && seen.contains("Some") && v.as_str() != "None"))
                    })
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    let mut sorted_have: Vec<String> = seen.iter().cloned().collect();
                    sorted_have.sort();
                    let have = if sorted_have.is_empty() {
                        "none".to_string()
                    } else {
                        sorted_have.join(", ")
                    };
                    self.diag(
                        "E110",
                        sym,
                        span,
                        format!("non-exhaustive match: missing {}", missing.join(", ")),
                        &have,
                        &need_list.join(", "),
                        None,
                        None,
                    );
                }
            }
        }
        ValInfo::of(self.resolve(&result))
    }
}

struct ScanState {
    pindex: HashMap<String, usize>,
    aliases: HashMap<String, String>,
    writes: BTreeSet<usize>,
    guarded: BTreeSet<usize>,
    caps: BTreeSet<String>,
    held: HashSet<usize>,
}

impl ScanState {
    fn root_idx(&self, e: Option<&Expr>) -> Option<usize> {
        let mut r = e.and_then(root_var_name)?;
        while let Some(next) = self.aliases.get(&r) {
            r = next.clone();
        }
        self.pindex.get(&r).copied()
    }
    fn mark_write(&mut self, idx: Option<usize>) {
        if let Some(i) = idx {
            if self.held.contains(&i) {
                self.guarded.insert(i);
            } else {
                self.writes.insert(i);
            }
        }
    }
}

#[derive(Default)]
struct BranchState {
    names: HashSet<String>,
    reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    guarded: BTreeSet<String>,
    caps: BTreeSet<String>,
}

fn scan_expr_summary(ck: &mut Checker, st: &mut ScanState, seen: &BTreeSet<String>, e: &Expr) {
    match e.kind.as_str() {
        "await" => {
            let r = st.root_idx(e.a.as_deref());
            st.mark_write(r);
        }
        "call" => {
            let dotted = ck.dotted_name(e.a.as_deref());
            if let Some(d) = &dotted {
                if mutating_cap_ops().contains(d) {
                    st.caps.insert(d.clone());
                }
            }
            let callee = match &e.a {
                Some(c) => c.as_ref(),
                None => return,
            };
            if callee.kind == "field" {
                let meth = callee.value.as_str().unwrap_or("").to_string();
                let ridx = st.root_idx(callee.a.as_deref());
                match meth.as_str() {
                    "lock" => {
                        if let Some(i) = ridx {
                            st.held.insert(i);
                        }
                    }
                    "unlock" => {
                        if let Some(i) = ridx {
                            st.held.remove(&i);
                        }
                    }
                    "set" | "push" | "append" => st.mark_write(ridx),
                    _ => {}
                }
                if let Some(aa) = &callee.a {
                    scan_expr_summary(ck, st, seen, aa);
                }
            } else {
                let plain = if callee.kind == "var" {
                    callee.value.as_str()
                } else {
                    None
                };
                if let Some(q) = ck.qname_of(dotted.as_deref().or(plain)) {
                    let (sw, sg, sc) = ck.fn_summary(&q, seen);
                    st.caps.extend(sc);
                    for (j, arg) in e.expr_items().iter().enumerate() {
                        let ridx = st.root_idx(Some(arg));
                        if ridx.is_none() {
                            continue;
                        }
                        if sw.contains(&j) {
                            st.mark_write(ridx);
                        } else if sg.contains(&j) {
                            st.guarded.insert(ridx.unwrap());
                        }
                    }
                }
            }
            for arg in e.expr_items() {
                scan_expr_summary(ck, st, seen, arg);
            }
        }
        "lambda" => {
            if let Some(b) = &e.body {
                scan_expr_summary(ck, st, seen, b);
            }
        }
        "match" => {
            if let Some(a) = &e.a {
                scan_expr_summary(ck, st, seen, a);
            }
            for it in &e.items {
                if let ExprItem::Case(c) = it {
                    match &c.payload {
                        CasePayload::Block(s) => scan_stmts_summary(ck, st, seen, s),
                        CasePayload::Expr(x) => scan_expr_summary(ck, st, seen, x),
                    }
                }
            }
        }
        _ => {
            if let Some(a) = &e.a {
                scan_expr_summary(ck, st, seen, a);
            }
            if let Some(b) = &e.b {
                scan_expr_summary(ck, st, seen, b);
            }
            for it in &e.items {
                match it {
                    ExprItem::Expr(x) => scan_expr_summary(ck, st, seen, x),
                    ExprItem::Pair(x, y) => {
                        scan_expr_summary(ck, st, seen, x);
                        scan_expr_summary(ck, st, seen, y);
                    }
                    ExprItem::Case(_) => {}
                }
            }
        }
    }
}

fn scan_stmts_summary(ck: &mut Checker, st: &mut ScanState, seen: &BTreeSet<String>, stmts: &[Stmt]) {
    for s in stmts {
        match s.kind.as_str() {
            "let" => {
                if let Some(e) = &s.expr {
                    scan_expr_summary(ck, st, seen, e);
                }
            }
            "ret" | "expr" | "assert" => {
                if let Some(e) = &s.expr {
                    scan_expr_summary(ck, st, seen, e);
                }
            }
            "assign" => {
                if let Some(t) = &s.target {
                    if t.kind == "field" || t.kind == "index" {
                        let r = st.root_idx(Some(t));
                        st.mark_write(r);
                    }
                }
                if let Some(e) = &s.expr {
                    scan_expr_summary(ck, st, seen, e);
                }
            }
            "if" => {
                if let Some(c) = &s.cond {
                    scan_expr_summary(ck, st, seen, c);
                }
                scan_stmts_summary(ck, st, seen, &s.then);
                scan_stmts_summary(ck, st, seen, &s.els);
            }
            "while" => {
                if let Some(c) = &s.cond {
                    scan_expr_summary(ck, st, seen, c);
                }
                scan_stmts_summary(ck, st, seen, &s.then);
            }
            "for" => {
                if let Some(e) = &s.expr {
                    scan_expr_summary(ck, st, seen, e);
                }
                scan_stmts_summary(ck, st, seen, &s.then);
            }
            "with" => {
                if let Some(e) = &s.expr {
                    scan_expr_summary(ck, st, seen, e);
                }
                scan_stmts_summary(ck, st, seen, &s.then);
            }
            "match" => {
                if let Some(e) = &s.expr {
                    scan_expr_summary(ck, st, seen, e);
                }
                for c in &s.cases {
                    match &c.payload {
                        CasePayload::Block(b) => scan_stmts_summary(ck, st, seen, b),
                        CasePayload::Expr(x) => scan_expr_summary(ck, st, seen, x),
                    }
                }
            }
            _ => {}
        }
    }
}

impl Checker {
    fn qname_of(&self, dotted: Option<&str>) -> Option<String> {
        let dotted = dotted?;
        if self.prog.fns.contains_key(dotted) {
            return Some(dotted.to_string());
        }
        let short = dotted.rsplit('.').next().unwrap_or(dotted);
        if let Some(q) = self.prog.fn_by_short.get(short) {
            return Some(q.clone());
        }
        let s = format!("std::{}", dotted);
        if self.prog.fns.contains_key(&s) {
            return Some(s);
        }
        None
    }

    pub fn fn_summary(
        &mut self,
        qname: &str,
        seen: &BTreeSet<String>,
    ) -> (BTreeSet<usize>, BTreeSet<usize>, BTreeSet<String>) {
        if seen.is_empty() {
            if let Some(r) = self.summary_cache.get(qname) {
                return r.clone();
            }
        }
        let empty = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let decl: Option<FnDef> = self.prog.fns.get(qname).and_then(|s| s.decl.clone());
        let decl = match decl {
            Some(d) => d,
            None => return empty,
        };
        if seen.contains(qname) {
            return empty;
        }
        let mut seen2 = seen.clone();
        seen2.insert(qname.to_string());
        let pindex: HashMap<String, usize> = decl
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| (p.name.clone(), i))
            .collect();
        let mut aliases: HashMap<String, String> = HashMap::new();
        let mut all_stmts: Vec<&Stmt> = Vec::new();
        collect_stmts(&decl.body, &mut all_stmts);
        for _ in 0..2 {
            for node in &all_stmts {
                if node.kind == "let" {
                    if let Some(e) = &node.expr {
                        if e.kind == "var" {
                            let mut root = e.value.as_str().unwrap_or("").to_string();
                            while let Some(next) = aliases.get(&root) {
                                root = next.clone();
                            }
                            if pindex.contains_key(&root) {
                                aliases.insert(node.name.clone(), root);
                            }
                        }
                    }
                }
            }
        }
        let mut st = ScanState {
            pindex,
            aliases,
            writes: BTreeSet::new(),
            guarded: BTreeSet::new(),
            caps: BTreeSet::new(),
            held: HashSet::new(),
        };
        scan_stmts_summary(self, &mut st, &seen2, &decl.body);
        let result = (st.writes, st.guarded, st.caps);
        if seen2.len() == 1 {
            self.summary_cache.insert(qname.to_string(), result.clone());
        }
        result
    }

    fn branch_rw(
        &mut self,
        expr: &Expr,
        env: &Env,
    ) -> (BTreeSet<String>, BTreeSet<String>, BTreeSet<String>, BTreeSet<String>) {
        let mut st = BranchState {
            names: env.keys().cloned().collect(),
            ..Default::default()
        };
        self.branch_rec(&mut st, expr, &BTreeSet::new());
        st.reads.retain(|r| !st.writes.contains(r) && !st.guarded.contains(r));
        (st.reads, st.writes, st.guarded, st.caps)
    }

    fn branch_rec(&mut self, st: &mut BranchState, e: &Expr, bound: &BTreeSet<String>) {
        match e.kind.as_str() {
            "var" => {
                let n = e.value.as_str().unwrap_or("");
                if st.names.contains(n) && !bound.contains(n) {
                    st.reads.insert(n.to_string());
                }
            }
            "lambda" => {
                let mut b2 = bound.clone();
                for p in &e.params {
                    b2.insert(p.name.clone());
                }
                if let Some(b) = &e.body {
                    self.branch_rec(st, b, &b2);
                }
            }
            "match" => {
                if let Some(a) = &e.a {
                    self.branch_rec(st, a, bound);
                }
                for it in &e.items {
                    if let ExprItem::Case(c) = it {
                        let mut b2 = bound.clone();
                        if c.pattern.kind == "bind" {
                            b2.insert(c.pattern.value.as_str().unwrap_or("").to_string());
                        }
                        match &c.payload {
                            CasePayload::Block(stmts) => {
                                let mut nodes: Vec<&Expr> = Vec::new();
                                for s in stmts {
                                    walk_stmt_exprs(s, &mut |n| nodes.push(n));
                                }
                                for n in nodes {
                                    self.branch_rec(st, n, &b2);
                                }
                            }
                            CasePayload::Expr(x) => self.branch_rec(st, x, &b2),
                        }
                    }
                }
            }
            "await" => {
                if let Some(a) = &e.a {
                    if let Some(r) = root_var_name(a) {
                        if st.names.contains(&r) && !bound.contains(&r) {
                            st.writes.insert(r);
                        }
                    }
                }
            }
            "call" => {
                let dotted = self.dotted_name(e.a.as_deref());
                if let Some(d) = &dotted {
                    if mutating_cap_ops().contains(d) {
                        st.caps.insert(d.clone());
                    }
                }
                let callee = match &e.a {
                    Some(c) => c.as_ref(),
                    None => return,
                };
                if callee.kind == "field" {
                    let meth = callee.value.as_str().unwrap_or("").to_string();
                    if let Some(aa) = &callee.a {
                        if let Some(r) = root_var_name(aa) {
                            if st.names.contains(&r)
                                && !bound.contains(&r)
                                && matches!(meth.as_str(), "push" | "append" | "set")
                            {
                                st.writes.insert(r);
                            }
                        }
                        self.branch_rec(st, aa, bound);
                    }
                } else {
                    let plain = if callee.kind == "var" {
                        callee.value.as_str()
                    } else {
                        None
                    };
                    if let Some(q) = self.qname_of(dotted.as_deref().or(plain)) {
                        let (sw, sg, sc) = self.fn_summary(&q, &BTreeSet::new());
                        st.caps.extend(sc);
                        for (j, arg) in e.expr_items().iter().enumerate() {
                            let r = match root_var_name(arg) {
                                Some(r) => r,
                                None => continue,
                            };
                            if !st.names.contains(&r) || bound.contains(&r) {
                                continue;
                            }
                            if sw.contains(&j) {
                                st.writes.insert(r);
                            } else if sg.contains(&j) {
                                st.guarded.insert(r);
                            }
                        }
                    }
                }
                for arg in e.expr_items() {
                    self.branch_rec(st, arg, bound);
                }
            }
            _ => {
                if let Some(a) = &e.a {
                    self.branch_rec(st, a, bound);
                }
                if let Some(b) = &e.b {
                    self.branch_rec(st, b, bound);
                }
                for it in &e.items {
                    match it {
                        ExprItem::Expr(x) => self.branch_rec(st, x, bound),
                        ExprItem::Pair(x, y) => {
                            self.branch_rec(st, x, bound);
                            self.branch_rec(st, y, bound);
                        }
                        ExprItem::Case(_) => {}
                    }
                }
            }
        }
    }

    fn check_await(&mut self, expr: &Expr, env: &mut Env, allowed: &BTreeSet<String>) -> ValInfo {
        let sp = expr.span;
        let cur = self.cur_sym.clone();
        let operand = expr.a.as_deref();
        let is_var = operand.map(|o| o.kind == "var").unwrap_or(false);
        if operand.is_none() || !is_var {
            let have = operand
                .map(|o| o.kind.clone())
                .unwrap_or_else(|| "none".to_string());
            self.diag(
                "E167",
                &cur,
                sp,
                "await operand must be a task variable (bind the task first)".to_string(),
                &have,
                "Task[T] variable",
                Some("let t = ".to_string()),
                Some(sp.start as i64),
            );
            if let Some(o) = operand {
                self.check_expr(o, env, allowed, false);
            }
            return ValInfo::of(self.fresh());
        }
        let operand = operand.unwrap();
        let ov = self.check_expr(operand, env, allowed, false);
        let ot = self.resolve(&ov.ty);
        let bt = base_of(&ot);
        let (elem, effs) = match &bt {
            Ty::Task(e, effs) => ((**e).clone(), effs.clone()),
            _ => {
                self.diag(
                    "E167",
                    &cur,
                    sp,
                    format!("await of non-task value of type {}", ty_str(&ot)),
                    &ty_str(&ot),
                    "Task[T]",
                    None,
                    None,
                );
                return ValInfo::of_taint(self.fresh(), "arc", &ov.taint);
            }
        };
        for eff in &effs {
            if !allowed.contains(eff) {
                let have = if allowed.is_empty() {
                    "pure".to_string()
                } else {
                    allowed.iter().cloned().collect::<Vec<_>>().join(",")
                };
                self.diag(
                    "E201",
                    &cur,
                    sp,
                    format!(
                        "awaiting runs !{} code; missing effect !{} in function signature",
                        eff, eff
                    ),
                    &have,
                    &format!("!{}", eff),
                    Some(format!(" !{}", eff)),
                    Some(self.cur_effect_end),
                );
            }
        }
        if self.cur_is_async && !self.await_stmt_ok {
            self.diag(
                "E167",
                &cur,
                sp,
                "await inside an async fn must be a whole statement (let x = await t / x = await t / ret await t / bare await t); hoist it out of the larger expression".to_string(),
                "nested await",
                "statement-position await",
                None,
                None,
            );
        }
        ValInfo::of_taint(elem, "arc", &ov.taint)
    }

    fn check_par(&mut self, expr: &Expr, env: &mut Env, allowed: &BTreeSet<String>) -> ValInfo {
        let sp = expr.span;
        let cur = self.cur_sym.clone();
        let branches = expr.expr_items();
        let infos: Vec<(BTreeSet<String>, BTreeSet<String>, BTreeSet<String>, BTreeSet<String>)> =
            branches.iter().map(|b| self.branch_rw(b, env)).collect();
        let elem = self.fresh();
        for b in &branches {
            let save = self.held_locks.clone();
            let save_vars = self.held_vars.clone();
            let bv = self.check_expr(b, env, allowed, true);
            self.held_locks = save;
            self.held_vars = save_vars;
            self.unify(&cur, bv.ty.clone(), elem.clone(), b.span);
        }
        let n = infos.len();
        let mut reported: HashSet<(usize, usize, String)> = HashSet::new();
        for i in 0..n {
            for j in 0..n {
                if i == j {
                    continue;
                }
                let mut bad: BTreeSet<String> = infos[i].1.clone();
                let mut union_j: BTreeSet<String> = infos[j].1.clone();
                union_j.extend(infos[j].0.iter().cloned());
                union_j.extend(infos[j].2.iter().cloned());
                bad = bad.intersection(&union_j).cloned().collect();
                if !bad.is_empty() {
                    let v = bad.iter().next().unwrap().clone();
                    let key = (i.min(j), i.max(j), v.clone());
                    if reported.contains(&key) {
                        continue;
                    }
                    reported.insert(key);
                    self.diag(
                        "E151",
                        &cur,
                        sp,
                        format!("par branches {} and {} share mutable '{}'", i, j, v),
                        &format!("branch {} writes {}", i, v),
                        "disjoint branches or a Mutex guard",
                        None,
                        None,
                    );
                }
            }
        }
        for i in 0..n {
            for j in (i + 1)..n {
                let capbad: BTreeSet<String> =
                    infos[i].3.intersection(&infos[j].3).cloned().collect();
                if !capbad.is_empty() {
                    let op = capbad.iter().next().unwrap().clone();
                    self.diag(
                        "E151",
                        &cur,
                        sp,
                        format!(
                            "par branches {} and {} both perform {} (shared mutating capability)",
                            i, j, op
                        ),
                        &op,
                        "one writer, or sequence the calls",
                        None,
                        None,
                    );
                }
            }
        }
        ValInfo::of(Ty::List(Box::new(self.resolve(&elem))))
    }

    pub fn check_expr(
        &mut self,
        expr: &Expr,
        env: &mut Env,
        allowed: &BTreeSet<String>,
        consume: bool,
    ) -> ValInfo {
        let sp = expr.span;
        let cur = self.cur_sym.clone();
        match expr.kind.as_str() {
            "hole" => {
                let expected = self.hole_expected.clone();
                let exp_s = match &expected {
                    Some(t) => ty_str(&self.resolve(t)),
                    None => "?".to_string(),
                };
                let mut cands: Vec<String> = Vec::new();
                let mut names: Vec<(String, Ty)> =
                    env.iter().map(|(n, v)| (n.clone(), v.ty.clone())).collect();
                names.sort_by(|a, b| a.0.cmp(&b.0));
                for (n, t) in &names {
                    if n.starts_with("__") {
                        continue;
                    }
                    let rt = self.resolve(t);
                    let ok = match &expected {
                        None => true,
                        Some(e) => {
                            let re = self.resolve(e);
                            rt == T_ANY || re == T_ANY || rt == re
                        }
                    };
                    if ok && cands.len() < 12 {
                        cands.push(format!("{}: {}", n, ty_str(&rt)));
                    }
                }
                let modname = cur.split("::").next().unwrap_or("").to_string();
                let mut cand_names: Vec<String> = cands
                    .iter()
                    .map(|c| c.split(':').next().unwrap_or("").to_string())
                    .collect();
                let mut fnames: Vec<String> = self.prog.fns.keys().cloned().collect();
                fnames.sort_by(|a, b| {
                    let ka = (a.split("::").next().unwrap_or("") != modname, a.clone());
                    let kb = (b.split("::").next().unwrap_or("") != modname, b.clone());
                    ka.cmp(&kb)
                });
                for q in &fnames {
                    if cands.len() >= 24 {
                        break;
                    }
                    let eff_ok = match self.prog.fns.get(q) {
                        Some(sig) => sig.effects.iter().all(|e| allowed.contains(e)),
                        None => true,
                    };
                    if !eff_ok {
                        continue;
                    }
                    let ok = match &expected {
                        None => true,
                        Some(e) => {
                            let re = self.resolve(e);
                            match self.prog.fns.get(q) {
                                Some(sig) => {
                                    let rr = self.resolve(&sig.ret);
                                    rr == T_ANY || re == T_ANY || rr == re
                                }
                                None => true,
                            }
                        }
                    };
                    if ok {
                        cands.push(q.clone());
                        cand_names.push(q.clone());
                    }
                }
                self.diag_cands(
                    "E183",
                    &cur,
                    sp,
                    format!(
                        "typed hole: expected {}, candidates: {}",
                        exp_s,
                        cands.join(", ")
                    ),
                    "???",
                    &exp_s,
                    None,
                    None,
                    cand_names,
                );
                ValInfo::of(T_ANY)
            }
            "int" => {
                let mut v = ValInfo::of(T_U64);
                if let Some(x) = expr.value.as_int() {
                    v.interval = Some((x, x));
                }
                v
            }
            "float" => ValInfo::of(T_F64),
            "str" => {
                let mut v = ValInfo::of(T_STR);
                v.min_len = expr.value.as_str().unwrap_or("").chars().count() as i128;
                v
            }
            "bool" => ValInfo::of(T_BOOL),
            "none" => {
                let f = self.fresh();
                ValInfo::of(Ty::Opt(Box::new(f)))
            }
            "var" => {
                let name = expr.value.as_str().unwrap_or("").to_string();
                if env.contains_key(&name) {
                    return self.lookup_var(env, &name, sp, consume);
                }
                if name
                    .chars()
                    .next()
                    .map(|c| c.is_uppercase())
                    .unwrap_or(false)
                {
                    let owners: Vec<String> = self
                        .prog
                        .enums
                        .iter()
                        .filter(|(_, vs)| vs.contains(&name))
                        .map(|(n, _)| n.clone())
                        .collect();
                    if owners.len() == 1 {
                        return ValInfo::of(Ty::Enum(
                            owners[0].clone(),
                            self.prog.enums[&owners[0]].clone(),
                        ));
                    }
                    return ValInfo::of(Ty::Enum("inline".to_string(), vec![name]));
                }
                if name == "res" {
                    return ValInfo::of(self.fresh());
                }
                if let Some(q) = self.prog.fn_by_short.get(&name).cloned() {
                    if let Some(sig) = self.prog.fns.get(&q).cloned() {
                        let ptys: Vec<Ty> =
                            sig.params.iter().map(|p| self.resolve(&p.1)).collect();
                        let ret = self.resolve(&sig.ret);
                        return ValInfo::of(Ty::Fn(ptys, Box::new(ret)));
                    }
                }
                self.diag(
                    "E102",
                    &cur,
                    sp,
                    format!("unknown identifier '{}'", name),
                    "unbound",
                    "declared binding",
                    None,
                    None,
                );
                ValInfo::of(self.fresh())
            }
            "paren" => match &expr.a {
                Some(a) => self.check_expr(a, env, allowed, consume),
                None => ValInfo::of(T_ANY),
            },
            "old" => {
                if self.contract_ctx != Some("ens") {
                    self.diag(
                        "E168",
                        &cur,
                        sp,
                        "old() is only allowed in ens clauses (it reads the pre-call snapshot)".to_string(),
                        "old() outside ens",
                        "ens old(x)",
                        None,
                        None,
                    );
                }
                let inner = expr.expr_items().into_iter().next().cloned();
                let inner = match inner {
                    None => {
                        self.diag(
                            "E168",
                            &cur,
                            sp,
                            "old() needs an argument".to_string(),
                            "old()",
                            "old(x)",
                            None,
                            None,
                        );
                        return ValInfo::of(self.fresh());
                    }
                    Some(i) => i,
                };
                if expr_contains_kind(&inner, "old") {
                    self.diag(
                        "E168",
                        &cur,
                        sp,
                        "nested old(old(...)) is not allowed".to_string(),
                        "old(old(...))",
                        "old(x)",
                        None,
                        None,
                    );
                }
                if inner.kind == "var" {
                    let n = inner.value.as_str().unwrap_or("").to_string();
                    let isp = inner.span;
                    return self.lookup_var(env, &n, isp, false);
                }
                self.check_expr(&inner, env, allowed, false)
            }
            "list" => {
                let elem = self.fresh();
                let mut taint = "public".to_string();
                let items = expr.expr_items();
                let min_len = items.len() as i128;
                for it in &items {
                    let iv = self.check_expr(it, env, allowed, true);
                    if iv.own == "~" {
                        self.diag(
                            "E140",
                            &cur,
                            it.span,
                            "cannot store ~T borrow in a list".to_string(),
                            "~T",
                            "owned value",
                            None,
                            None,
                        );
                    }
                    if iv.taint == "secret" || taint == "secret" {
                        taint = "secret".to_string();
                    }
                    self.unify(&cur, elem.clone(), iv.ty.clone(), sp);
                }
                let mut v = ValInfo::of_taint(
                    Ty::List(Box::new(self.resolve(&elem))),
                    "arc",
                    &taint,
                );
                v.min_len = min_len;
                v
            }
            "dict" => {
                let mut taint = "public".to_string();
                let kt = self.fresh();
                let vt = self.fresh();
                for it in &expr.items {
                    if let ExprItem::Pair(kk, vv) = it {
                        let kv = self.check_expr(kk, env, allowed, true);
                        let vvv = self.check_expr(vv, env, allowed, true);
                        self.unify(&cur, kv.ty.clone(), kt.clone(), kk.span);
                        self.unify(&cur, vvv.ty.clone(), vt.clone(), vv.span);
                        if kv.taint == "secret" || vvv.taint == "secret" {
                            taint = "secret".to_string();
                        }
                    }
                }
                let rkt: Ty = self.resolve(&kt);
                self.check_key_ty(&rkt, expr.span);
                ValInfo::of_taint(
                    Ty::Dict(Box::new(rkt), Box::new(self.resolve(&vt))),
                    "arc",
                    &taint,
                )
            }
            "setlit" => {
                let mut taint = "public".to_string();
                let et = self.fresh();
                for it in &expr.items {
                    if let ExprItem::Expr(x) = it {
                        let xv = self.check_expr(x, env, allowed, true);
                        self.unify(&cur, xv.ty.clone(), et.clone(), x.span);
                        if xv.taint == "secret" {
                            taint = "secret".to_string();
                        }
                    }
                }
                let ret_: Ty = self.resolve(&et);
                self.check_key_ty(&ret_, expr.span);
                ValInfo::of_taint(Ty::Set(Box::new(ret_)), "arc", &taint)
            }
            "try" => match &expr.a {
                Some(inner) => {
                    let iv = self.check_expr(inner, env, allowed, true);
                    let it = self.resolve(&iv.ty);
                    match it {
                        Ty::Result(ok_t, err_t) => {
                            let rt = self.resolve(&self.cur_ret.clone());
                            match rt {
                                Ty::Result(_, ret_err) => {
                                    self.unify(&cur, (*err_t).clone(), (*ret_err).clone(), sp);
                                }
                                _ => {
                                    self.diag(
                                        "E184",
                                        &cur,
                                        sp,
                                        "`try` requires a Result[_, E] return type".to_string(),
                                        &ty_str(&rt),
                                        "Result[_, E]",
                                        None,
                                        None,
                                    );
                                }
                            }
                            ValInfo::of_taint((*ok_t).clone(), "arc", &iv.taint)
                        }
                        _ => {
                            self.diag(
                                "E184",
                                &cur,
                                sp,
                                "`try` operand must be a Result[T, E]".to_string(),
                                &ty_str(&it),
                                "Result[T, E]",
                                None,
                                None,
                            );
                            iv
                        }
                    }
                }
                None => ValInfo::of(T_ANY),
            },
            "field" => {
                if let Some(a) = &expr.a {
                    let base = self.check_expr(a, env, allowed, false);
                    let bt = self.resolve(&base.ty);
                    if let Ty::Struct(sname) = &bt {
                        if let Some(fields) = self.prog.struct_field_ty(sname).cloned() {
                            let fname = expr.value.as_str().unwrap_or("").to_string();
                            match fields.iter().find(|(n, _)| *n == fname) {
                                Some((_, fty)) => {
                                    let fty = fty.clone();
                                    return ValInfo::of_taint(fty, "arc", &base.taint);
                                }
                                None => {
                                    self.diag_cands(
                                        "E103",
                                        &cur,
                                        sp,
                                        format!("'{}' has no field '{}'", sname, fname),
                                        sname,
                                        "known field",
                                        None,
                                        None,
                                        fields.iter().map(|(n, _)| n.clone()).collect(),
                                    );
                                    return ValInfo::of_taint(T_ANY, "arc", &base.taint);
                                }
                            }
                        }
                    }
                    if matches!(bt, Ty::Enum(..)) {
                        return ValInfo::of_taint(bt.clone(), "arc", &base.taint);
                    }
                    return ValInfo::of_taint(T_ANY, "arc", &base.taint);
                }
                ValInfo::of(T_ANY)
            }
            "index" => {
                let (a, b) = match (&expr.a, &expr.b) {
                    (Some(a), Some(b)) => (a.as_ref(), b.as_ref()),
                    _ => return ValInfo::of(T_ANY),
                };
                let av = self.check_expr(a, env, allowed, false);
                let iv = self.check_expr(b, env, allowed, true);
                let bt = self.resolve(&av.ty);
                if let Ty::Dict(kt, vt) = &bt {
                    let (kt, vt) = ((**kt).clone(), (**vt).clone());
                    self.unify(&cur, iv.ty.clone(), kt, sp);
                    return ValInfo::of_taint(vt, "arc", &av.taint);
                }
                self.unify(&cur, iv.ty.clone(), T_U64, sp);
                let mut safe = false;
                if a.kind == "var" && b.kind == "var" {
                    let an = a.value.as_str().unwrap_or("");
                    let bn = b.value.as_str().unwrap_or("");
                    if let Some(idx) = env.get(bn) {
                        if idx.lt_len_of.contains(an) {
                            safe = true;
                        }
                    }
                }
                if let Some(interval) = iv.interval {
                    if interval.0 >= 0 && interval.1 < av.min_len {
                        safe = true;
                    }
                }
                if matches!(bt, Ty::List(_)) && av.min_len > 0 {
                    if let Some(interval) = iv.interval {
                        if interval.1.abs() < av.min_len && interval.0 >= 0 {
                            safe = true;
                        }
                    }
                }
                if safe {
                    self.proven_safe.insert(sp.start);
                } else {
                    let have = match iv.interval {
                        Some((lo, hi)) => format!("({}, {})", lo, hi),
                        None => "None".to_string(),
                    };
                    self.diag(
                        "E112",
                        &cur,
                        sp,
                        "index bounds unproven at Tier-0; add `req i < xs.len()` or guard with if".to_string(),
                        &have,
                        "< arr.len()",
                        Some("req i < xs.len()".to_string()),
                        None,
                    );
                }
                let elem = match &bt {
                    Ty::List(e) => (**e).clone(),
                    Ty::VecT(e, _) => (**e).clone(),
                    Ty::Str | Ty::Bytes => bt.clone(),
                    _ => T_ANY,
                };
                ValInfo::of_taint(elem, "arc", &av.taint)
            }
            "binop" => {
                let (a, b) = match (&expr.a, &expr.b) {
                    (Some(a), Some(b)) => (a.as_ref(), b.as_ref()),
                    _ => return ValInfo::of(T_ANY),
                };
                let lv = self.check_expr(a, env, allowed, true);
                let rv = self.check_expr(b, env, allowed, true);
                let op = expr.value.as_str().unwrap_or("").to_string();
                if ["+", "-", "*", "/", "%"].contains(&op.as_str()) {
                    if is_int_ty(&base_of(&lv.ty)) || matches!(self.resolve(&lv.ty), Ty::Float(_)) {
                        self.unify(&cur, lv.ty.clone(), rv.ty.clone(), sp);
                    }
                    let ty = self.resolve(&lv.ty);
                    let taint = if lv.taint == "secret" || rv.taint == "secret" {
                        "secret"
                    } else {
                        "public"
                    };
                    let mut out = ValInfo::of_taint(
                        if ty == T_ANY { T_U64 } else { ty.clone() },
                        "arc",
                        taint,
                    );
                    if let (Some(li), Some(ri)) = (lv.interval, rv.interval) {
                        if is_int_ty(&base_of(&ty)) {
                            if op == "+" {
                                out.interval = Some((li.0 + ri.0, li.1 + ri.1));
                            } else if op == "-" {
                                out.interval = Some((li.0 - ri.1, li.1 - ri.0));
                            }
                        }
                    }
                    return out;
                }
                if ["==", "!=", "<", "<=", ">", ">=", "and", "or"].contains(&op.as_str()) {
                    if op != "and" && op != "or" {
                        self.unify(&cur, lv.ty.clone(), rv.ty.clone(), sp);
                    }
                    let taint = if lv.taint == "secret" || rv.taint == "secret" {
                        "secret"
                    } else {
                        "public"
                    };
                    return ValInfo::of_taint(T_BOOL, "arc", taint);
                }
                ValInfo::of(T_ANY)
            }
            "unop" => match &expr.a {
                Some(a) => {
                    let iv = self.check_expr(a, env, allowed, true);
                    if expr.value.as_str() == Some("!") {
                        self.unify(&cur, iv.ty.clone(), T_BOOL, sp);
                        return ValInfo::of(T_BOOL);
                    }
                    iv
                }
                None => ValInfo::of(T_ANY),
            },
            "range" => {
                let (a, b) = match (&expr.a, &expr.b) {
                    (Some(a), Some(b)) => (a.as_ref(), b.as_ref()),
                    _ => return ValInfo::of(T_ANY),
                };
                let av = self.check_expr(a, env, allowed, true);
                let bv = self.check_expr(b, env, allowed, true);
                self.unify(&cur, av.ty.clone(), T_U64, sp);
                self.unify(&cur, bv.ty.clone(), T_U64, sp);
                ValInfo::of(Ty::List(Box::new(T_U64)))
            }
            "opt" => match &expr.a {
                Some(inner) => {
                    let iv = self.check_expr(inner, env, allowed, true);
                    let rt = self.resolve(&self.cur_ret.clone());
                    if !matches!(rt, Ty::Opt(_)) {
                        if !self.is_fallible(inner) {
                            self.diag(
                                "E131",
                                &cur,
                                sp,
                                "`?` propagation requires a `T?` return type".to_string(),
                                &ty_str(&rt),
                                "T?",
                                None,
                                None,
                            );
                        }
                        return iv;
                    }
                    let it = self.resolve(&iv.ty);
                    if let Ty::Result(ok_t, _) = &it {
                        self.diag(
                            "E185",
                            &cur,
                            sp,
                            "`?` on Result: use `try` for Result propagation (`?` is for Option)".to_string(),
                            "Result[_, _]",
                            "try ...",
                            None,
                            None,
                        );
                        return ValInfo::of_taint((**ok_t).clone(), "arc", &iv.taint);
                    }
                    if let Ty::Opt(inner_ty) = it {
                        return ValInfo::of_taint(*inner_ty, "arc", &iv.taint);
                    }
                    iv
                }
                None => ValInfo::of(T_ANY),
            },
            "force" => match &expr.a {
                Some(inner) => {
                    let iv = self.check_expr(inner, env, allowed, true);
                    let it = self.resolve(&iv.ty);
                    if let Ty::Opt(inner_ty) = it {
                        return ValInfo::of_taint(*inner_ty, "arc", &iv.taint);
                    }
                    iv
                }
                None => ValInfo::of(T_ANY),
            },
            "lambda" => {
                let mut lenv = clone_env(env);
                let mut ptypes: Vec<Ty> = Vec::new();
                for p in &expr.params {
                    let ty = if p.ty.is_some() {
                        let gm = self.generic_map.clone();
                        self.tyref_to_ty(p.ty.as_ref(), Some(&gm))
                    } else {
                        self.fresh()
                    };
                    ptypes.push(ty.clone());
                    lenv.insert(
                        p.name.clone(),
                        ValInfo::of_taint(
                            ty,
                            if p.own == "~" { "~" } else { "arc" },
                            "public",
                        ),
                    );
                }
                let saved_async = self.cur_is_async;
                self.cur_is_async = false;
                let bv = match &expr.body {
                    Some(b) => self.check_expr(b, &mut lenv, allowed, true),
                    None => ValInfo::of(T_ANY),
                };
                self.cur_is_async = saved_async;
                ValInfo::of(Ty::Fn(ptypes, Box::new(bv.ty)))
            }
            "match" => {
                let cases: Vec<MatchCase> = expr
                    .items
                    .iter()
                    .filter_map(|it| match it {
                        ExprItem::Case(c) => Some(c.clone()),
                        _ => None,
                    })
                    .collect();
                self.check_match(expr.a.as_deref(), &cases, env, allowed, &cur, true, sp)
            }
            "await" => self.check_await(expr, env, allowed),
            "par" => self.check_par(expr, env, allowed),
            "call" => self.check_call(expr, env, allowed),
            _ => {
                self.diag(
                    "E199",
                    &cur,
                    sp,
                    format!("unsupported expression kind '{}'", expr.kind),
                    "",
                    "",
                    None,
                    None,
                );
                ValInfo::of(T_ANY)
            }
        }
    }

    fn check_call(&mut self, expr: &Expr, env: &mut Env, allowed: &BTreeSet<String>) -> ValInfo {
        let sp = expr.span;
        let cur = self.cur_sym.clone();
        let callee = match &expr.a {
            Some(c) => c.as_ref(),
            None => return ValInfo::of(T_ANY),
        };
        let dotted = self.dotted_name(Some(callee));
        // static @derive call: Type.from_json(s) / Type.from_cli(args)
        if callee.kind == "field" {
            if let Some(base) = &callee.a {
                if base.kind == "var" {
                    let bname = base.value.as_str().unwrap_or("").to_string();
                    let method = callee.value.as_str().unwrap_or("").to_string();
                    if (self.prog.structs.contains_key(&bname)
                        || self.prog.enums.contains_key(&bname))
                        && !env.contains_key(&bname)
                    {
                        if let Some(trait_) = derive_trait(&method) {
                            if !DERIVE_STATIC_METHODS.contains(&method.as_str()) {
                                self.diag(
                                    "E103",
                                    &cur,
                                    sp,
                                    format!(
                                        "'{}' is an instance @derive({}) method; call it on a value",
                                        method, trait_
                                    ),
                                    &bname,
                                    &format!("instance of {}", bname),
                                    None,
                                    None,
                                );
                                for a in expr.expr_items() {
                                    self.check_expr(a, env, allowed, true);
                                }
                                return ValInfo::of(T_ANY);
                            }
                            match self.derive_sig(&bname, &method) {
                                None => {
                                    self.diag(
                                        "E103",
                                        &cur,
                                        sp,
                                        format!(
                                            "'{}' does not derive {}; add @derive({}) to the type",
                                            bname, trait_, trait_
                                        ),
                                        &bname,
                                        &format!("@derive({})", trait_),
                                        None,
                                        None,
                                    );
                                    for a in expr.expr_items() {
                                        self.check_expr(a, env, allowed, true);
                                    }
                                    return ValInfo::of(T_ANY);
                                }
                                Some(sig) => {
                                    return self.check_derived_call(
                                        &sig, expr, env, allowed, "public", false,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        // method call: value.method(args)
        let a_kind = callee.a.as_ref().map(|a| a.kind.as_str());
        if callee.kind == "field"
            && (dotted.is_none()
                || matches!(a_kind, Some(k) if k != "var" && k != "field"))
        {
            return self.check_method_call(expr, env, allowed);
        }
        if callee.kind == "field" {
            let base_expr = callee.a.as_ref().unwrap();
            if base_expr.kind == "var" {
                let bname = base_expr.value.as_str().unwrap_or("");
                let is_mock = dotted
                    .as_deref()
                    .map(|d| d.ends_with(".mock"))
                    .unwrap_or(false);
                if !env.contains_key(bname)
                    && dotted
                        .as_deref()
                        .map(|d| self.lookup_fn(d).is_none())
                        .unwrap_or(false)
                    && is_mock
                {
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    return ValInfo::of(T_ANY);
                }
                if env.contains_key(bname) {
                    return self.check_method_call(expr, env, allowed);
                }
            }
            if let Some(d) = &dotted {
                if self.lookup_fn(d).is_some() {
                    return self.check_plain_call(expr, d, env, allowed);
                }
            }
            return self.check_method_call(expr, env, allowed);
        }
        if callee.kind == "var" {
            let name = callee.value.as_str().unwrap_or("").to_string();
            if name == "Some" {
                let arg = match expr.expr_items().first() {
                    Some(first) => self.check_expr(first, env, allowed, true),
                    None => ValInfo::of(T_ANY),
                };
                return ValInfo::of_taint(
                    Ty::Opt(Box::new(arg.ty.clone())),
                    "arc",
                    &arg.taint.clone(),
                );
            }
            if env.contains_key(&name) {
                let is_fn = env
                    .get(&name)
                    .map(|i| matches!(self.resolve(&i.ty), Ty::Fn(..)))
                    .unwrap_or(false);
                if is_fn {
                    let fv = self.lookup_var(env, &name, sp, true);
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    let ft = self.resolve(&fv.ty);
                    return ValInfo::of(match ft {
                        Ty::Fn(_, ret) => *ret,
                        _ => T_ANY,
                    });
                }
            }
            if self.lookup_fn(&name).is_some() {
                return self.check_plain_call(expr, &name, env, allowed);
            }
            if env.contains_key(&name) {
                let fv = self.lookup_var(env, &name, sp, true);
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                let fty = fv.ty.clone();
                return ValInfo::of(self.resolve(&fty));
            }
            if (name == "Ok" || name == "Err")
                && !self.prog.fn_by_short.contains_key(name.as_str())
                && expr.expr_items().len() == 1
            {
                let items = expr.expr_items();
                let av = self.check_expr(items[0], env, allowed, true);
                let ty = if name == "Ok" {
                    Ty::Result(Box::new(av.ty.clone()), Box::new(self.fresh()))
                } else {
                    Ty::Result(Box::new(self.fresh()), Box::new(av.ty.clone()))
                };
                return ValInfo::of_taint(ty, "arc", &av.taint);
            }
            // v0.5: payload-variant construction for payload enums
            // (today only builtin DbVal): `Int(5)` where `Int` is a
            // variant of exactly one payload enum and no fn/env/src
            // struct shadows it. User enums stay payload-less (E104).
            if !self.prog.fn_by_short.contains_key(name.as_str())
                && expr.expr_items().len() == 1
            {
                let mut cands: Vec<String> = Vec::new();
                for en in &self.prog.payload_enums {
                    if let Some(vs) = self.prog.enums.get(en) {
                        if vs.iter().any(|v| v == &name) {
                            cands.push(en.clone());
                        }
                    }
                }
                if cands.len() == 1 {
                    let items = expr.expr_items();
                    let av = self.check_expr(items[0], env, allowed, true);
                    let en = cands.remove(0);
                    let vs = self.prog.enums.get(&en).cloned().unwrap_or_default();
                    return ValInfo::of_taint(
                        Ty::Enum(en, vs),
                        "arc",
                        &av.taint.clone(),
                    );
                }
            }
            if name == "Mutex" {
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                self.mutex_levels.insert(sp.start, 0);
                return ValInfo::of(Ty::Mutex(Box::new(T_ANY), 0));
            }
            if self.prog.struct_field_ty(&name).is_some() {
                let fields = self.prog.struct_field_ty(&name).unwrap().clone();
                if expr.expr_items().len() != fields.len() {
                    self.diag(
                        "E128",
                        &cur,
                        sp,
                        format!("struct '{}' expects {} fields, got {}", name, fields.len(), expr.expr_items().len()),
                        &format!("{} args", expr.expr_items().len()),
                        &format!("{} args", fields.len()),
                        None,
                        None,
                    );
                }
                for (i, a) in expr.expr_items().iter().enumerate() {
                    let av = self.check_expr(a, env, allowed, true);
                    if av.own == "~" {
                        self.diag(
                            "E140",
                            &cur,
                            sp,
                            "cannot store ~T borrow in a struct field".to_string(),
                            "~T",
                            "owned value",
                            None,
                            None,
                        );
                    }
                    if i < fields.len() {
                        let fty = fields[i].1.clone();
                        self.unify(&cur, av.ty.clone(), fty, a.span);
                    }
                }
                return ValInfo::of(Ty::Struct(name));
            }
            self.diag_cands(
                "E104",
                &cur,
                sp,
                format!("unknown function '{}'", name),
                "none",
                "defined fn",
                None,
                None,
                self.fn_candidates(None),
            );
            for a in expr.expr_items() {
                self.check_expr(a, env, allowed, true);
            }
            return ValInfo::of(self.fresh());
        }
        // call on arbitrary expression (closure value, paren, ...)
        self.check_expr(callee, env, allowed, true);
        for a in expr.expr_items() {
            self.check_expr(a, env, allowed, true);
        }
        ValInfo::of(T_ANY)
    }

    fn inst(&mut self, vmap: &mut HashMap<u32, Ty>, t: &Ty) -> Ty {
        match t {
            Ty::Var(id) => match vmap.get(id) {
                Some(existing) => existing.clone(),
                None => {
                    let f = self.fresh();
                    vmap.insert(*id, f.clone());
                    f
                }
            },
            Ty::List(e) => Ty::List(Box::new(self.inst(vmap, e))),
            Ty::Opt(e) => Ty::Opt(Box::new(self.inst(vmap, e))),
            Ty::VecT(e, n) => Ty::VecT(Box::new(self.inst(vmap, e)), *n),
            Ty::Refined(b, r, m, n) => {
                Ty::Refined(Box::new(self.inst(vmap, b)), *r, *m, n.clone())
            }
            Ty::Mutex(e, l) => Ty::Mutex(Box::new(self.inst(vmap, e)), *l),
            Ty::Dict(k, v) => Ty::Dict(Box::new(self.inst(vmap, k)), Box::new(self.inst(vmap, v))),
            Ty::Set(e) => Ty::Set(Box::new(self.inst(vmap, e))),
            Ty::Result(t, e) => Ty::Result(Box::new(self.inst(vmap, t)), Box::new(self.inst(vmap, e))),
            Ty::Task(e, effs) => Ty::Task(Box::new(self.inst(vmap, e)), effs.clone()),
            other => other.clone(),
        }
    }

    fn check_plain_call(
        &mut self,
        expr: &Expr,
        dotted: &str,
        env: &mut Env,
        allowed: &BTreeSet<String>,
    ) -> ValInfo {
        let sp = expr.span;
        let cur = self.cur_sym.clone();
        let sig = self.lookup_fn(dotted);
        // json.decode[T] — type argument determines the return
        if dotted == "json.decode" {
            let arg = match expr.expr_items().first() {
                Some(first) => self.check_expr(first, env, allowed, true),
                None => ValInfo::of(T_STR),
            };
            let mut rt = T_ANY;
            if !expr.args.is_empty() {
                let tname = expr.args[0].clone();
                if self.prog.structs.contains_key(&tname) {
                    rt = Ty::Struct(tname.clone());
                } else if self.prog.enums.contains_key(&tname) {
                    rt = Ty::Enum(tname.clone(), self.prog.enums[&tname].clone());
                } else if let Some(p) = json_prim(&tname) {
                    rt = p;
                } else if tname.starts_with('[') && tname.ends_with(']') {
                    let inner = tname[1..tname.len() - 1].trim().to_string();
                    if let Some(p) = json_prim(&inner) {
                        rt = Ty::List(Box::new(p));
                    } else if self.prog.structs.contains_key(&inner) {
                        rt = Ty::List(Box::new(Ty::Struct(inner)));
                    } else if self.prog.enums.contains_key(&inner) {
                        rt = Ty::List(Box::new(Ty::Enum(
                            inner.clone(),
                            self.prog.enums[&inner].clone(),
                        )));
                    } else {
                        rt = Ty::List(Box::new(T_ANY));
                    }
                } else {
                    rt = Ty::Struct(tname);
                }
            }
            return ValInfo::of_taint(rt, "arc", &arg.taint.clone());
        }
        let sig = match sig {
            Some(s) => s,
            None => {
                self.diag_cands(
                    "E104",
                    &cur,
                    sp,
                    format!("unknown function '{}'", dotted),
                    "none",
                    "defined fn",
                    None,
                    None,
                    self.dotted_candidates(dotted),
                );
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                return ValInfo::of(self.fresh());
            }
        };
        if expr.expr_items().len() != sig.params.len() {
            self.diag(
                "E128",
                &cur,
                sp,
                format!("call to '{}' expects {} args, got {}", dotted, sig.params.len(), expr.expr_items().len()),
                &format!("{} args", expr.expr_items().len()),
                &format!("{} args", sig.params.len()),
                None,
                None,
            );
        }
        let is_async_decl = sig.decl_is_async();
        for eff in &sig.effects {
            if !allowed.contains(eff) && !is_async_decl {
                let have = if allowed.is_empty() {
                    "pure".to_string()
                } else {
                    allowed.iter().cloned().collect::<Vec<_>>().join(",")
                };
                self.diag(
                    "E201",
                    &cur,
                    sp,
                    format!("missing effect !{} in function signature", eff),
                    &have,
                    &format!("!{}", eff),
                    Some(format!(" !{}", eff)),
                    Some(self.cur_effect_end),
                );
            }
        }
        let is_sink = !sig.effects.is_disjoint(&sink_effects());
        let mut vmap: HashMap<u32, Ty> = HashMap::new();
        let ret_ty = self.inst(&mut vmap, &sig.ret);
        let iparams: Vec<(String, Ty, String, bool)> = sig
            .params
            .iter()
            .map(|(pn, pt, po, ps)| {
                let it = self.inst(&mut vmap, pt);
                (pn.clone(), it, po.clone(), *ps)
            })
            .collect();
        let mut ret_taint = "public".to_string();
        for (i, a) in expr.expr_items().iter().enumerate() {
            let consume = !(i < iparams.len() && iparams[i].2 == "~" && a.kind == "var");
            let av = self.check_expr(a, env, allowed, consume);
            if i < iparams.len() {
                let pty = iparams[i].1.clone();
                let psecret = iparams[i].3;
                self.unify(&cur, av.ty.clone(), pty, a.span);
                if av.taint == "secret" && is_sink && !psecret {
                    let effs = sig.effects.iter().cloned().collect::<Vec<_>>().join(",");
                    self.diag(
                        "E210",
                        &cur,
                        sp,
                        format!(
                            "@secret value flows into !{} sink '{}'; wrap with redact(...)",
                            effs, dotted
                        ),
                        "@secret",
                        "redact(...)",
                        Some("redact(...)".to_string()),
                        Some(sp.start as i64),
                    );
                }
            }
            if av.taint == "secret" || ret_taint == "secret" {
                ret_taint = "secret".to_string();
            }
        }
        if dotted == "redact" {
            return ValInfo::of_taint(T_ANY, "arc", "public");
        }
        if dotted == "len" {
            return ValInfo::of(T_U64);
        }
        if dotted == "env" {
            ret_taint = "secret".to_string();
        }
        let mut out = ValInfo::of_taint(self.resolve(&ret_ty), "arc", &ret_taint);
        out.own = sig.ret_own.clone();
        if is_async_decl {
            let inner = out.ty.clone();
            out.ty = Ty::Task(
                Box::new(inner),
                sig.effects.iter().cloned().collect(),
            );
            out.own = "arc".to_string();
        }
        out
    }

    fn held_inc(&mut self, name: &Option<String>) {
        if let Some(n) = name {
            *self.held_vars.entry(n.clone()).or_insert(0) += 1;
        }
    }

    fn held_dec(&mut self, name: &Option<String>) {
        if let Some(n) = name {
            if let Some(v) = self.held_vars.get_mut(n) {
                *v = v.saturating_sub(1);
            }
        }
    }

    /// E154: `.get()`/`.set()` on a mutex variable whose lock is
    /// not currently held. Only plain-variable receivers are
    /// tracked (identity is unknowable for computed receivers).
    fn check_held(&mut self, cur: &str, sp: Span, name: &Option<String>, op: &str) {
        if let Some(n) = name {
            if self.held_vars.get(n).copied().unwrap_or(0) == 0 {
                self.diag(
                    "E154",
                    cur,
                    sp,
                    format!(
                        "{}.{}() on unheld mutex `{}`: call {}.lock() first (or use {}.with_lock(...))",
                        n, op, n, n, n
                    ),
                    "unheld",
                    "held (lock()/with_lock)",
                    None,
                    None,
                );
            }
        }
    }

    fn check_method_call(
        &mut self,
        expr: &Expr,
        env: &mut Env,
        allowed: &BTreeSet<String>,
    ) -> ValInfo {
        let sp = expr.span;
        let cur = self.cur_sym.clone();
        let callee = match &expr.a {
            Some(c) => c.as_ref(),
            None => return ValInfo::of(T_ANY),
        };
        let method = callee.value.as_str().unwrap_or("").to_string();
        let obj_expr = match &callee.a {
            Some(a) => a.as_ref(),
            None => return ValInfo::of(T_ANY),
        };
        let obj = self.check_expr(obj_expr, env, allowed, false);
        let recv_name: Option<String> = if obj_expr.kind == "var" {
            obj_expr.value.as_str().map(|s| s.to_string())
        } else {
            None
        };
        let ot = self.resolve(&obj.ty);
        let taint = obj.taint.clone();
        if derive_suffix(&method).is_some() {
            let trait_ = derive_trait(&method).unwrap();
            if DERIVE_STATIC_METHODS.contains(&method.as_str()) {
                self.diag(
                    "E103",
                    &cur,
                    sp,
                    format!(
                        "'{}' is a static @derive({}) constructor; call it as Type.{}(...)",
                        method, trait_, method
                    ),
                    &ty_str(&ot),
                    "static Type call",
                    None,
                    None,
                );
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                return ValInfo::of_taint(T_ANY, "arc", &taint);
            }
            let sig = match &ot {
                Ty::Struct(n) => self.derive_sig(n, &method),
                Ty::Enum(n, _) if n != "inline" => self.derive_sig(n, &method),
                _ => None,
            };
            match sig {
                None => {
                    self.diag(
                        "E103",
                        &cur,
                        sp,
                        format!(
                            "'{}' does not derive {}; add @derive({}) to the type",
                            ty_str(&ot),
                            trait_,
                            trait_
                        ),
                        &ty_str(&ot),
                        &format!("@derive({})", trait_),
                        None,
                        None,
                    );
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    return ValInfo::of_taint(T_ANY, "arc", &taint);
                }
                Some(sig) => {
                    return self.check_derived_call(&sig, expr, env, allowed, &taint, true);
                }
            }
        }
        if let Ty::Dict(kt, vt) = &ot {
            let (kt, vt) = ((**kt).clone(), (**vt).clone());
            match method.as_str() {
                "get" => {
                    let items = expr.expr_items();
                    for (i, a) in items.iter().enumerate() {
                        let av = self.check_expr(a, env, allowed, true);
                        if i == 0 {
                            self.unify(&cur, av.ty.clone(), kt.clone(), a.span);
                        } else if i == 1 {
                            self.unify(&cur, av.ty.clone(), vt.clone(), a.span);
                        }
                    }
                    if items.len() > 1 {
                        return ValInfo::of_taint(vt.clone(), "arc", &taint);
                    }
                    return ValInfo::of_taint(Ty::Opt(Box::new(vt)), "arc", &taint);
                }
                "keys" => {
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    return ValInfo::of_taint(Ty::List(Box::new(kt)), "arc", &taint);
                }
                "values" => {
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    return ValInfo::of_taint(Ty::List(Box::new(vt)), "arc", &taint);
                }
                "contains" => {
                    for a in expr.expr_items() {
                        let av = self.check_expr(a, env, allowed, true);
                        self.unify(&cur, av.ty, kt.clone(), a.span);
                    }
                    return ValInfo::of_taint(T_BOOL, "arc", &taint);
                }
                "insert" => {
                    let items = expr.expr_items();
                    for (i, a) in items.iter().enumerate() {
                        let av = self.check_expr(a, env, allowed, true);
                        if i == 0 {
                            self.unify(&cur, av.ty.clone(), kt.clone(), a.span);
                        }
                        if i == 1 {
                            self.unify(&cur, av.ty.clone(), vt.clone(), a.span);
                        }
                    }
                    return ValInfo::of_taint(T_BOOL, "arc", &taint);
                }
                "remove" => {
                    for a in expr.expr_items() {
                        let av = self.check_expr(a, env, allowed, true);
                        self.unify(&cur, av.ty, kt.clone(), a.span);
                    }
                    return ValInfo::of_taint(T_BOOL, "arc", &taint);
                }
                _ => {}
            }
        }
        if let Ty::Set(et) = &ot {
            let et = (**et).clone();
            match method.as_str() {
                "contains" | "remove" => {
                    for a in expr.expr_items() {
                        let av = self.check_expr(a, env, allowed, true);
                        self.unify(&cur, av.ty, et.clone(), a.span);
                    }
                    return ValInfo::of_taint(T_BOOL, "arc", &taint);
                }
                "insert" => {
                    for a in expr.expr_items() {
                        let av = self.check_expr(a, env, allowed, true);
                        self.unify(&cur, av.ty, et.clone(), a.span);
                    }
                    return ValInfo::of_taint(T_BOOL, "arc", &taint);
                }
                "add" => {
                    for a in expr.expr_items() {
                        let av = self.check_expr(a, env, allowed, true);
                        self.unify(&cur, av.ty, et.clone(), a.span);
                    }
                    return ValInfo::of_taint(T_VOID, "arc", &taint);
                }
                "keys" => {
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    return ValInfo::of_taint(Ty::List(Box::new(et)), "arc", &taint);
                }
                _ => {}
            }
        }
        if let Ty::Result(ok_t, _err_t) = &ot {
            let ok_t = (**ok_t).clone();
            match method.as_str() {
                "is_ok" | "is_err" => {
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    return ValInfo::of_taint(T_BOOL, "arc", &taint);
                }
                "unwrap_or" => {
                    for a in expr.expr_items() {
                        let av = self.check_expr(a, env, allowed, true);
                        self.unify(&cur, av.ty.clone(), ok_t.clone(), a.span);
                    }
                    return ValInfo::of_taint(ok_t, "arc", &taint);
                }
                _ => {}
            }
        }
        if let Ty::Mutex(elem, level) = &ot {
            let (elem, level) = ((**elem).clone(), *level);
            match method.as_str() {
                "lock" => {
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    if !self.held_locks.is_empty()
                        && level <= *self.held_locks.iter().max().unwrap()
                    {
                        let mx = *self.held_locks.iter().max().unwrap();
                        self.diag(
                            "E150",
                            &cur,
                            sp,
                            format!(
                                "lock-order inversion: acquiring @lvl({}) while holding @lvl({})",
                                level, mx
                            ),
                            &format!("@lvl({})", level),
                            &format!("@lvl(>{})", mx),
                            None,
                            None,
                        );
                    } else {
                        self.held_locks.push(level);
                        self.held_inc(&recv_name);
                    }
                    return ValInfo::of_taint(T_VOID, "arc", &taint);
                }
                "unlock" => {
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    if self.held_locks.is_empty() || *self.held_locks.last().unwrap() != level {
                        let top = match self.held_locks.last() {
                            Some(v) => v.to_string(),
                            None => "none".to_string(),
                        };
                        self.diag(
                            "E150",
                            &cur,
                            sp,
                            format!(
                                "unlock @lvl({}) does not match the held lock stack (top: {})",
                                level, top
                            ),
                            &format!("@lvl({})", level),
                            &format!("@lvl({})", top),
                            None,
                            None,
                        );
                    } else {
                        self.held_locks.pop();
                        self.held_dec(&recv_name);
                    }
                    return ValInfo::of_taint(T_VOID, "arc", &taint);
                }
                "with_lock" => {
                    let mut ret = T_VOID;
                    let inverted = !self.held_locks.is_empty()
                        && level <= *self.held_locks.iter().max().unwrap();
                    if inverted {
                        let mx = *self.held_locks.iter().max().unwrap();
                        self.diag(
                            "E150",
                            &cur,
                            sp,
                            format!(
                                "lock-order inversion: acquiring @lvl({}) while holding @lvl({})",
                                level, mx
                            ),
                            &format!("@lvl({})", level),
                            &format!("@lvl(>{})", mx),
                            None,
                            None,
                        );
                    } else {
                        self.held_locks.push(level);
                        self.held_inc(&recv_name);
                    }
                    for a in expr.expr_items() {
                        let av = self.check_expr(a, env, allowed, true);
                        let rt = self.resolve(&av.ty);
                        if let Ty::Fn(_, r) = &rt {
                            ret = (**r).clone();
                        }
                    }
                    if !inverted && self.held_locks.last() == Some(&level) {
                        self.held_locks.pop();
                        self.held_dec(&recv_name);
                    }
                    return ValInfo::of_taint(ret, "arc", &taint);
                }
                "get" => {
                    for a in expr.expr_items() {
                        self.check_expr(a, env, allowed, true);
                    }
                    self.check_held(&cur, sp, &recv_name, "get");
                    return ValInfo::of_taint(elem, "arc", &taint);
                }
                "set" => {
                    for a in expr.expr_items() {
                        let av = self.check_expr(a, env, allowed, true);
                        self.unify(&cur, av.ty.clone(), elem.clone(), a.span);
                    }
                    self.check_held(&cur, sp, &recv_name, "set");
                    return ValInfo::of_taint(T_VOID, "arc", &taint);
                }
                _ => {}
            }
        }
        if let Ty::Task(elem, effs) = &ot {
            if method == "poll" {
                let (elem, effs) = ((**elem).clone(), effs.clone());
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                for eff in &effs {
                    if !allowed.contains(eff) {
                        let have = if allowed.is_empty() {
                            "pure".to_string()
                        } else {
                            allowed.iter().cloned().collect::<Vec<_>>().join(",")
                        };
                        self.diag(
                            "E201",
                            &cur,
                            sp,
                            format!(
                                "polling runs !{} code; missing effect !{} in function signature",
                                eff, eff
                            ),
                            &have,
                            &format!("!{}", eff),
                            Some(format!(" !{}", eff)),
                            Some(self.cur_effect_end),
                        );
                    }
                }
                return ValInfo::of_taint(Ty::Opt(Box::new(elem)), "arc", &taint);
            }
        }
        match method.as_str() {
            "len" => {
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                let mut v = ValInfo::of(T_U64);
                if obj.min_len != 0 {
                    v.interval = Some((obj.min_len, ANY_I.1));
                }
                v
            }
            "push" | "append" => {
                let mut t2 = taint.clone();
                for a in expr.expr_items() {
                    let av = self.check_expr(a, env, allowed, true);
                    if av.own == "~" {
                        self.diag(
                            "E140",
                            &cur,
                            sp,
                            "cannot push ~T borrow into a list".to_string(),
                            "~T",
                            "owned",
                            None,
                            None,
                        );
                    }
                    if av.taint == "secret" || t2 == "secret" {
                        t2 = "secret".to_string();
                    }
                }
                ValInfo::of_taint(T_VOID, "arc", &t2)
            }
            "slice" => {
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                if let Ty::List(e) = &ot {
                    let e = (**e).clone();
                    return ValInfo::of_taint(Ty::List(Box::new(e)), "arc", &taint);
                }
                ValInfo::of_taint(
                    if ot == T_STR {
                        T_STR
                    } else {
                        Ty::List(Box::new(T_ANY))
                    },
                    "arc",
                    &taint,
                )
            }
            "pop" => {
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                let elem = match &ot {
                    Ty::List(e) => (**e).clone(),
                    _ => T_ANY,
                };
                ValInfo::of_taint(Ty::Opt(Box::new(elem)), "arc", &taint)
            }
            "filter" | "map" => {
                let elem = match &ot {
                    Ty::List(e) => (**e).clone(),
                    _ => self.fresh(),
                };
                let mut lenv = clone_env(env);
                let lam = expr.expr_items().into_iter().next().cloned();
                let mut mapped = elem.clone();
                if let Some(l) = &lam {
                    if l.kind == "lambda" && !l.params.is_empty() {
                        lenv.insert(
                            l.params[0].name.clone(),
                            ValInfo::of(elem.clone()),
                        );
                        if let Some(body) = &l.body {
                            let bv = self.check_expr(body, &mut lenv, allowed, true);
                            mapped = if method == "map" { bv.ty.clone() } else { elem.clone() };
                        }
                    } else {
                        self.check_expr(l, env, allowed, true);
                    }
                }
                ValInfo::of_taint(
                    Ty::List(Box::new(self.resolve(&mapped))),
                    "arc",
                    &taint,
                )
            }
            "sum" => {
                let elem = match &ot {
                    Ty::List(e) => (**e).clone(),
                    _ => T_F64,
                };
                ValInfo::of_taint(elem, "arc", &taint)
            }
            "iter" => ValInfo::of_taint(
                if matches!(ot, Ty::List(_)) {
                    ot.clone()
                } else {
                    Ty::List(Box::new(T_ANY))
                },
                "arc",
                &taint,
            ),
            "contains" => {
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                ValInfo::of_taint(T_BOOL, "arc", &taint)
            }
            "keys" => ValInfo::of_taint(Ty::List(Box::new(T_STR)), "arc", &taint),
            "values" => ValInfo::of_taint(Ty::List(Box::new(T_ANY)), "arc", &taint),
            "get" => {
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                ValInfo::of_taint(T_ANY, "arc", &taint)
            }
            _ => {
                // calling a fn-typed struct field: b.f(args)
                if let Ty::Struct(sname) = &ot {
                    let ft = self
                        .prog
                        .struct_field_ty(sname)
                        .and_then(|fields| {
                            fields
                                .iter()
                                .find(|(n, _)| n == &method)
                                .map(|(_, t)| t.clone())
                        });
                    if let Some(ft) = ft {
                        if let Ty::Fn(params, ret) = self.resolve(&ft) {
                            self.fn_field_calls.insert(sp.start);
                            let (params, ret) = (params, (*ret).clone());
                            for (i, a) in expr.expr_items().iter().enumerate() {
                                let av = self.check_expr(a, env, allowed, true);
                                if i < params.len() {
                                    self.unify(&cur, av.ty.clone(), params[i].clone(), a.span);
                                }
                            }
                            return ValInfo::of_taint(ret, "arc", &taint);
                        }
                    }
                }
                if matches!(ot, Ty::Struct(_))
                    || matches!(&ot, Ty::Enum(n, _) if n != "inline")
                {
                    let cands = self.method_candidates(&ot);
                    let hs = ty_str(&ot);
                    self.diag_cands(
                        "E104",
                        &cur,
                        sp,
                        format!("'{}' has no method '{}'", hs, method),
                        &hs,
                        "known method",
                        None,
                        None,
                        cands,
                    );
                }
                for a in expr.expr_items() {
                    self.check_expr(a, env, allowed, true);
                }
                ValInfo::of_taint(T_ANY, "arc", &taint)
            }
        }
    }
}

/// files: [(module, FileAST)] — expand_derives runs first (mutating
/// the caller's ASTs, exactly like Python), then structs/enums ->
/// refined aliases -> struct fields -> fn signatures. Call
/// `checker.check_program()` afterwards.
pub fn prepare_program(files: &mut Vec<(String, FileAst)>) -> Checker {
    let derive_errors = crate::derive::expand_derives(files);
    let mut prog = Prog::default();
    prog.modules = files.clone();
    let mut raw_fields: Vec<(String, Vec<(String, TyRef)>)> = Vec::new();
    for (_mod, f) in files.iter() {
        for it in &f.items {
            match it {
                Item::Type(t) if t.kind == "struct" => {
                    prog.structs.insert(t.name.clone(), HashMap::new());
                    match raw_fields.iter_mut().find(|(n, _)| *n == t.name) {
                        Some((_, fields)) => *fields = t.fields.clone(),
                        None => raw_fields.push((t.name.clone(), t.fields.clone())),
                    }
                }
                Item::Enum(e) => {
                    prog.enums.insert(e.name.clone(), e.variants.clone());
                }
                _ => {}
            }
        }
    }
    let mut checker = Checker::new(prog);
    for de in &derive_errors {
        checker.diag(&de.code, &de.sym, de.span, de.msg.clone(), &de.have, &de.need, None, None);
    }
    checker.register_refined();
    for (name, fields) in raw_fields {
        let converted: Vec<(String, Ty)> = fields
            .iter()
            .map(|(fn_, ft)| (fn_.clone(), checker.tyref_to_ty(Some(ft), None)))
            .collect();
        checker
            .prog
            .structs
            .insert(name.clone(), converted.iter().cloned().collect());
        // Replace (not push) so a user type shadows a same-named
        // builtin battery struct; for plain user types raw_fields
        // already dedupes, so this is a no-op there.
        match checker
            .prog
            .struct_fields
            .iter_mut()
            .find(|(n, _)| *n == name)
        {
            Some(slot) => slot.1 = converted,
            None => checker.prog.struct_fields.push((name, converted)),
        }
    }
    for (mod_name, f) in files.iter() {
        for it in &f.items {
            if let Item::Fn(fd) = it {
                if fd.kind == "fn" {
                    let mut gmap: HashMap<String, Ty> = HashMap::new();
                    for (g, _) in &fd.generics {
                        let t = checker.fresh();
                        gmap.insert(g.clone(), t);
                    }
                    let mut params: Vec<(String, Ty, String, bool)> = Vec::new();
                    for p in &fd.params {
                        let ty = if p.ty.is_some() {
                            checker.tyref_to_ty(p.ty.as_ref(), Some(&gmap))
                        } else {
                            checker.fresh()
                        };
                        let own = if p.own == "~" {
                            "~"
                        } else if p.own == "own" {
                            "own"
                        } else {
                            "arc"
                        };
                        params.push((p.name.clone(), ty, own.to_string(), p.secret()));
                    }
                    let ret = if fd.ret.is_some() {
                        checker.tyref_to_ty(fd.ret.as_ref(), Some(&gmap))
                    } else {
                        T_VOID
                    };
                    let ret_own = if fd
                        .ret
                        .as_ref()
                        .map(|r| r.own == "~")
                        .unwrap_or(false)
                    {
                        "~"
                    } else {
                        "arc"
                    };
                    let err_ty = fd
                        .err_ty
                        .as_ref()
                        .map(|et| checker.tyref_to_ty(Some(et), Some(&gmap)));
                    let qname = format!("{}::{}", mod_name, fd.name);
                    checker.prog.fns.insert(
                        qname.clone(),
                        FnSig {
                            params,
                            ret,
                            effects: fd.effects.iter().cloned().collect(),
                            err_ty,
                            ret_own: ret_own.to_string(),
                            decl: Some(fd.clone()),
                        },
                    );
                    checker.prog.fn_by_short.insert(fd.name.clone(), qname);
                }
            }
        }
    }
    checker
}

fn check_err_constraint(ck: &mut Checker, mod_name: &str, fd: &FnDef) {
    // `!Err(T)` constrains the error payload of a Result return.
    let et = match &fd.err_ty {
        Some(e) => e,
        None => return,
    };
    let sym = format!("{}::{}", mod_name, fd.name);
    let declared = ck.tyref_to_ty(Some(et), None);
    let ret = match ck.prog.fns.get(&sym) {
        Some(s) => ck.resolve(&s.ret),
        None => return,
    };
    match ret {
        Ty::Result(_ok, err) => {
            let err_t = ck.resolve(&err);
            let d = ck.resolve(&declared);
            if err_t != d {
                ck.diag(
                    "E202",
                    &sym,
                    fd.span,
                    "!Err(T) payload differs from the Result error type".to_string(),
                    &ty_str(&declared),
                    &ty_str(&err_t),
                    None,
                    None,
                );
            }
        }
        other => {
            ck.diag(
                "E202",
                &sym,
                fd.span,
                "!Err(T) requires a Result[T, E] return type".to_string(),
                &ty_str(&other),
                "Result[T, E]",
                None,
                None,
            );
        }
    }
}

/// Convenience: prepare + check_program, returning all diagnostics
/// in checker order (derive errors first, then per-fn).
pub fn check_files(files: &mut Vec<(String, FileAst)>) -> Vec<Diagnostic> {
    let mut ck = prepare_program(files);
    ck.check_program()
}


