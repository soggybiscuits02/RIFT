//! RIR (RIFT IR) lowering + optimisation passes — Rust transcription
//! of `src/rift/rir.py` (M4a, docs/rust-port.md §6).
//!
//! RIR is a register IR: expression temporaries are SSA ValIds,
//! named locals are explicit slots (phi-free). The structures here
//! mirror the Python dicts 1:1 — insertion-ordered maps and inst
//! key order preserved — so the emitted JSON is byte-identical.

mod lower;
mod passes;

pub use lower::Lowerer;
pub use passes::{run_fuel_pass, run_perceus_pass};

use rift_core::Span;
use rift_core::json::Json;
use rift_core::types::{Checker, Prog};

#[derive(Debug, Clone)]
pub struct RirBlock {
    pub insts: Vec<Json>,
    pub term: Json, // Json::Null until terminated
}

impl Default for RirBlock {
    fn default() -> Self {
        RirBlock {
            insts: Vec::new(),
            term: Json::Null,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RirFn {
    pub symbol: String,
    pub params: Vec<String>,
    pub param_slots: Vec<String>,
    pub slots: Vec<String>,
    pub slot_modes: Vec<(String, String)>,
    pub val_sizes: Vec<(String, i64)>,
    pub val_modes: Vec<(String, String)>,
    pub blocks: Vec<(i64, RirBlock)>,
    pub entry: i64,
    pub extern_sym: Option<String>,
    pub next_val: i64,
    pub next_block: i64,
}

impl RirFn {
    pub fn new_fn(symbol: &str, params: Vec<String>) -> Self {
        RirFn {
            symbol: symbol.to_string(),
            params,
            param_slots: Vec::new(),
            slots: Vec::new(),
            slot_modes: Vec::new(),
            val_sizes: Vec::new(),
            val_modes: Vec::new(),
            blocks: Vec::new(),
            entry: 0,
            extern_sym: None,
            next_val: 0,
            next_block: 0,
        }
    }

    pub fn block(&self, bid: i64) -> Option<&RirBlock> {
        self.blocks.iter().find(|(b, _)| *b == bid).map(|(_, blk)| blk)
    }

    pub fn block_mut(&mut self, bid: i64) -> &mut RirBlock {
        self.blocks
            .iter_mut()
            .find(|(b, _)| *b == bid)
            .map(|(_, blk)| blk)
            .expect("block exists")
    }

    pub fn set_slot_mode(&mut self, slot: &str, mode: &str) {
        set_kv_str(&mut self.slot_modes, slot, mode);
    }

    pub fn slot_mode(&self, slot: &str) -> &str {
        self.slot_modes
            .iter()
            .find(|(k, _)| k == slot)
            .map(|(_, v)| v.as_str())
            .unwrap_or("arc")
    }

    pub fn set_val_mode(&mut self, dst: i64, mode: &str) {
        set_kv_str(&mut self.val_modes, &dst.to_string(), mode);
    }

    pub fn set_val_size(&mut self, dst: i64, size: i64) {
        let key = dst.to_string();
        if let Some(e) = self.val_sizes.iter_mut().find(|(k, _)| *k == key) {
            e.1 = size;
        } else {
            self.val_sizes.push((key, size));
        }
    }

    pub fn to_json(&self) -> Json {
        let mut pairs: Vec<(String, Json)> = vec![
            ("symbol".into(), Json::Str(self.symbol.clone())),
            (
                "params".into(),
                Json::Array(self.params.iter().map(|s| Json::Str(s.clone())).collect()),
            ),
            (
                "param_slots".into(),
                Json::Array(
                    self.param_slots.iter().map(|s| Json::Str(s.clone())).collect(),
                ),
            ),
            (
                "slots".into(),
                Json::Array(self.slots.iter().map(|s| Json::Str(s.clone())).collect()),
            ),
            ("slot_modes".into(), obj_strs(&self.slot_modes)),
            (
                "val_sizes".into(),
                Json::Object(
                    self.val_sizes
                        .iter()
                        .map(|(k, v)| (k.clone(), Json::Int(*v as i128)))
                        .collect(),
                ),
            ),
            ("val_modes".into(), obj_strs(&self.val_modes)),
            (
                "blocks".into(),
                Json::Object(
                    self.blocks
                        .iter()
                        .map(|(bid, blk)| {
                            (
                                bid.to_string(),
                                Json::Object(vec![
                                    ("insts".into(), Json::Array(blk.insts.clone())),
                                    ("term".into(), blk.term.clone()),
                                ]),
                            )
                        })
                        .collect(),
                ),
            ),
            ("entry".into(), Json::Int(self.entry as i128)),
        ];
        if let Some(x) = &self.extern_sym {
            pairs.push(("extern".into(), Json::Str(x.clone())));
        }
        Json::Object(pairs)
    }
}

fn set_kv_str(map: &mut Vec<(String, String)>, key: &str, val: &str) {
    if let Some(e) = map.iter_mut().find(|(k, _)| k == key) {
        e.1 = val.to_string();
    } else {
        map.push((key.to_string(), val.to_string()));
    }
}

fn obj_strs(m: &[(String, String)]) -> Json {
    Json::Object(
        m.iter()
            .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
            .collect(),
    )
}

/// `[start, end, line, col]` — Python's span list form.
pub fn span_json(sp: &Span) -> Json {
    Json::Array(vec![
        Json::Int(sp.start as i128),
        Json::Int(sp.end as i128),
        Json::Int(sp.line as i128),
        Json::Int(sp.col as i128),
    ])
}

pub fn sp_opt(sp: Option<&Span>) -> Json {
    match sp {
        Some(s) => span_json(s),
        None => Json::Null,
    }
}

/// Ordered inst key/value list (Python dict literal order).
pub type Inst = Vec<(String, Json)>;

pub fn inst(pairs: Vec<(&str, Json)>) -> Inst {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub fn jobj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(inst(pairs))
}

pub fn jstr(s: &str) -> Json {
    Json::Str(s.to_string())
}

pub fn jint(v: i64) -> Json {
    Json::Int(v as i128)
}

pub fn jstrs(v: &[String]) -> Json {
    Json::Array(v.iter().map(|s| Json::Str(s.clone())).collect())
}

/// Lower a whole program to RIR:`lower_program` in rir.py —
/// lowering followed by the Perceus and Fuel passes per function.
pub fn lower_program(prog: &Prog, checker: &Checker) -> Vec<(String, RirFn)> {
    let mut lw = Lowerer::new(prog, checker);
    let mut fns = lw.lower_program();
    for (_, fn_) in fns.iter_mut() {
        run_perceus_pass(fn_);
        run_fuel_pass(fn_);
    }
    fns
}
