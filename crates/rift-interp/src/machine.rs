//! The RIR interpreter — transcription of `src/rift/interp.py`.
//!
//! Python uses generators (`yield from`) for scheduling points;
//! this port uses an explicit frame stack with the same semantics:
//! a frame steps until it yields, completes, or traps. Scheduler
//! activity (`_sched_active`) is reproduced exactly. Depth
//! accounting is balanced (+1 in execute_gen's entry, -1 when the
//! Exec frame pops — `owe`); an earlier Python double-decrement
//! (net -1 per call) drifted the counter negative under repeated
//! deep calls, disabling the E163 depth check — fixed in both
//! engines so MAX_DEPTH fires at true nesting depth.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rift_core::ast::FnDef;
use rift_core::json::Json;
use rift_core::types::Prog;
use rift_rir::{RirBlock, RirFn};

use crate::contracts::{eval_contract, make_old_env};
use crate::pyjson::py_json_loads;
use crate::runtime::{Ctx, MockHandler};
use crate::trap::{RiftTrap, TResult};
use crate::val::{
    dget, dget_str, dset, dset_str, dtype, fmt_value, from_json_raw, hash_value,
    is_mutex_dict, is_task_dict, py_compare_op, py_contains, py_int, py_iter, py_len, py_repr,
    py_str, shallow, str_head, to_json, truthy, Value,
};

pub const MAX_DEPTH: i64 = 1000;
pub const I64_MIN: i128 = i64::MIN as i128;
pub const I64_MAX: i128 = i64::MAX as i128;

const CAP_EFFECT: &[(&str, &str)] = &[
    ("fs", "FS"),
    ("net", "Net"),
    ("http", "Net"),
    ("clock", "Clock"),
    ("rand", "Rand"),
    ("log", "Log"),
    ("io", "IO"),
    ("env", "IO"),
    // v0.5 std batteries (Rust-only)
    ("proc", "Proc"),
    ("db", "DB"),
];

const SCHED_OPS: &[&str] = &[
    "call", "callval", "method", "lock", "unlock", "fueltick", "taskpoll", "taskawait",
    "taskcheck", "indexget", "indexset", "fieldget", "fieldset", "len",
];

// ------------------------------------------------------------------ records
#[derive(Debug, Clone)]
pub struct SchedRecord {
    pub task: i64,
    pub runnable: Vec<i64>,
    pub event: Option<Json>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum YieldEv {
    Sched(String),
    Wait(u64),
}

impl YieldEv {
    fn payload_json(&self) -> Json {
        match self {
            YieldEv::Sched(d) => Json::Str(d.clone()),
            YieldEv::Wait(id) => Json::Int(*id as i128),
        }
    }
}

#[derive(Debug)]
enum DoneVal {
    Val(Value),
    Poll(bool, Value),
}

enum FrameStep {
    Continue,
    Yield(YieldEv),
    Done(DoneVal),
}

// ------------------------------------------------------------------ frames
enum Pending {
    Call { dst: i64, propagate: bool, presult: bool, caller_sym: String, desc: String },
    CallVal { dst: i64, propagate: bool, presult: bool, desc: String },
    Poll { dst: i64, ready: i64 },
    Await { dst: i64 },
    Par { join: i64 },
}

struct ExecFrame {
    fn_rc: Rc<RirFn>,
    sym: String,
    // Dense register file: RIR temp ids are >= 0 and assigned densely
    // (fresh_val starts at 0), so an indexed Vec<Option<Value>> replaces
    // the hashed map — the hot loop pays a bounds check, not SipHash +
    // RefCell<HashMap> per operand. Unset slots read as Value::None,
    // matching the old get(...).unwrap_or(Value::None).
    regs: Rc<RefCell<Vec<Option<Value>>>>,
    slots: Rc<RefCell<Vec<(Value, Value)>>>,
    bid: i64,
    ip: usize,
    cur: Option<(i64, Rc<RirBlock>)>,
    // Phase 2 decoded program for this frame's function (None on
    // sched-par branch frames, which run the JSON path) and the
    // decoded block matching `bid`, refreshed alongside `cur`.
    dec: Option<Rc<DecodedFn>>,
    cur_dec: Option<(i64, Rc<DecodedBlock>)>,
    stop_bids: Vec<i64>,
    sizes: Vec<Option<i64>>,
    freed: Vec<i64>,
    owe: i64,
    pending: Option<Pending>,
    child: Option<DoneVal>,
}

struct CheckedFrame {
    fn_rc: Rc<RirFn>,
    qname: String,
    args: Vec<Value>,
    fill_sym: String,
    sync: bool,
    stage: u8,
    checks: bool,
    env: Vec<(String, Value)>,
    old: Option<Value>,
    decl_reqs: Vec<rift_core::ast::Expr>,
    decl_enss: Vec<rift_core::ast::Expr>,
    child: Option<DoneVal>,
}

struct CallValueFrame {
    fv: Value,
    args: Vec<Value>,
    sym: String,
    #[allow(dead_code)]
    propagate: bool,
    presult: bool,
    sync: bool,
    started: bool,
    child: Option<DoneVal>,
}

struct PollFrame {
    task: Value,
    sym: String,
    running: bool,
    child: Option<DoneVal>,
}

#[derive(PartialEq)]
enum AwaitStage {
    PollSelf,
    WaitSelf,
    AfterSelf,
    WaitWaiter,
}

struct AwaitFrame {
    task: Value,
    sym: String,
    stage: AwaitStage,
    child: Option<DoneVal>,
}

struct SchedParFrame {
    sym: String,
    branches: Vec<Vec<Frame>>,
    unfinished: Vec<bool>,
    blocked: HashMap<i64, u64>,
    last_ev: HashMap<i64, Json>,
    step: i64,
}

enum Frame {
    Exec(Box<ExecFrame>),
    Checked(Box<CheckedFrame>),
    CallValue(Box<CallValueFrame>),
    Poll(Box<PollFrame>),
    Await(Box<AwaitFrame>),
    SchedPar(Box<SchedParFrame>),
}

fn frame_is_sync(f: &Frame) -> bool {
    match f {
        Frame::Checked(c) => c.sync,
        Frame::CallValue(c) => c.sync,
        _ => false,
    }
}

fn frame_set_child(f: &mut Frame, v: DoneVal) {
    match f {
        Frame::Exec(e) => e.child = Some(v),
        Frame::Checked(c) => c.child = Some(v),
        Frame::CallValue(c) => c.child = Some(v),
        Frame::Poll(p) => p.child = Some(v),
        Frame::Await(a) => a.child = Some(v),
        Frame::SchedPar(_) => {}
    }
}

fn abandon_stack(m: &mut Machine, stack: &mut Vec<Frame>) {
    while let Some(mut f) = stack.pop() {
        apply_pop_hook(m, &mut f);
    }
}

fn apply_pop_hook(m: &mut Machine, f: &mut Frame) {
    match f {
        Frame::Exec(e) => {
            m.depth -= e.owe;
        }
        Frame::Poll(p) => {
            if p.running {
                dset_str(&p.task, "running", Value::Bool(false));
                p.running = false;
            }
        }
        Frame::SchedPar(s) => {
            for b in s.branches.iter_mut() {
                abandon_stack(m, b);
            }
        }
        _ => {}
    }
}

// ------------------------------------------------------------------ machine
pub struct Machine<'a> {
    pub prog: Option<&'a Prog>,
    pub fns: HashMap<String, Rc<RirFn>>,
    pub ctx: Ctx,
    pub enforce_contracts: bool,
    depth: i64,
    pub sched_choices: Option<Vec<i64>>,
    pub sched_record: Vec<SchedRecord>,
    cur_task: Option<i64>,
    blame_ring: std::collections::VecDeque<Json>,
    // Per-function caches computed once per Machine (RIR is
    // immutable after lowering): alloc sizes (was re-parsed from
    // strings on every call frame) and cloned blocks (was
    // re-cloned on every frame entry).
    sizes_cache: HashMap<String, Vec<Option<i64>>>,
    block_cache: HashMap<String, Vec<(i64, Rc<RirBlock>)>>,
    // Phase 2: decode-once typed instructions per function (see
    // DecodedFn below), computed at most once per Machine.
    decoded_cache: HashMap<String, Rc<DecodedFn>>,
}

impl<'a> Machine<'a> {
    fn blame_rec(&mut self, entry: Json) {
        if self.ctx.blame {
            self.blame_ring.push_back(entry);
            while self.blame_ring.len() > 16 {
                self.blame_ring.pop_front();
            }
        }
    }

    fn blame_attach(&self, t: &mut RiftTrap) {
        if self.ctx.blame && !self.blame_ring.is_empty() {
            let arr: Vec<Json> = self.blame_ring.iter().cloned().collect();
            t.attach_blame(Json::Array(arr));
        }
    }

    pub fn new(prog: Option<&'a Prog>, fns: Vec<(String, RirFn)>, ctx: Ctx, enforce: bool) -> Self {
        Machine {
            prog,
            fns: fns.into_iter().map(|(k, v)| (k, Rc::new(v))).collect(),
            ctx,
            enforce_contracts: enforce,
            depth: 0,
            sched_choices: None,
            sched_record: Vec::new(),
            cur_task: None,
            blame_ring: std::collections::VecDeque::new(),
            sizes_cache: HashMap::new(),
            block_cache: HashMap::new(),
            decoded_cache: HashMap::new(),
        }
    }

    pub fn from_map(
        prog: Option<&'a Prog>,
        fns: HashMap<String, Rc<RirFn>>,
        ctx: Ctx,
        enforce: bool,
    ) -> Self {
        Machine {
            prog,
            fns,
            ctx,
            enforce_contracts: enforce,
            depth: 0,
            sched_choices: None,
            sched_record: Vec::new(),
            cur_task: None,
            blame_ring: std::collections::VecDeque::new(),
            sizes_cache: HashMap::new(),
            block_cache: HashMap::new(),
            decoded_cache: HashMap::new(),
        }
    }

    fn sizes_for(&mut self, fn_rc: &RirFn) -> Vec<Option<i64>> {
        if let Some(s) = self.sizes_cache.get(&fn_rc.symbol) {
            return s.clone();
        }
        let s = sizes_map(fn_rc);
        self.sizes_cache.insert(fn_rc.symbol.clone(), s.clone());
        s
    }

    fn block_rc(&mut self, fn_rc: &Rc<RirFn>, bid: i64) -> Option<Rc<RirBlock>> {
        let entry = self
            .block_cache
            .entry(fn_rc.symbol.clone())
            .or_insert_with(|| {
                fn_rc
                    .blocks
                    .iter()
                    .map(|(b, blk)| (*b, Rc::new(blk.clone())))
                    .collect()
            });
        entry
            .iter()
            .find(|(b, _)| *b == bid)
            .map(|(_, rc)| rc.clone())
    }

    fn decoded_for(&mut self, fn_rc: &RirFn) -> Rc<DecodedFn> {
        if let Some(d) = self.decoded_cache.get(&fn_rc.symbol) {
            return d.clone();
        }
        let d = Rc::new(decode_fn(fn_rc));
        self.decoded_cache.insert(fn_rc.symbol.clone(), d.clone());
        d
    }

    fn decl_of(&self, qname: &str) -> Option<&FnDef> {
        self.prog
            .and_then(|p| p.fns.get(qname))
            .and_then(|s| s.decl.as_ref())
    }

    fn fn_by_short(&self, name: &str) -> Option<String> {
        self.prog.and_then(|p| p.fn_by_short.get(name).cloned())
    }

    pub fn sched_active(&self) -> bool {
        self.sched_choices.is_some() || self.ctx.trace_mode != 0
    }

    // ------------------------------------------------------------ entry
    pub fn call(&mut self, symbol: &str, args: Vec<Value>) -> TResult<Value> {
        let (fn_rc, resolved) = match self.fns.get(symbol) {
            Some(f) => (Some(f.clone()), symbol.to_string()),
            None => {
                let q = self.fn_by_short(symbol);
                let f = q.as_ref().and_then(|q| self.fns.get(q).cloned());
                (f, q.unwrap_or_else(|| symbol.to_string()))
            }
        };
        let r = match fn_rc {
            Some(f) => self.execute_root(&f, args, None),
            None => {
                let sym = resolved.clone();
                self.call_builtin(&resolved, &args, &[], &sym)
            }
        };
        match r {
            Err(mut t) => {
                self.blame_attach(&mut t);
                Err(t)
            }
            ok => ok,
        }
    }

    pub fn call_checked(&mut self, symbol: &str, args: Vec<Value>) -> TResult<Value> {
        let q = if self.fns.contains_key(symbol) {
            symbol.to_string()
        } else {
            self.fn_by_short(symbol).unwrap_or_else(|| symbol.to_string())
        };
        let decl = self.decl_of(&q).cloned();
        let decl = match decl {
            Some(d) if !(d.reqs.is_empty() && d.enss.is_empty()) => d,
            _ => return self.call(&q, args),
        };
        let mut env: Vec<(String, Value)> = Vec::new();
        for (p, v) in decl.params.iter().zip(args.iter()) {
            env.push((p.name.clone(), v.clone()));
        }
        for r in &decl.reqs {
            if let Err(mut t) = eval_contract(r, &env, &q, "req") { self.blame_attach(&mut t); return Err(t); }
        }
        let old = make_old_env(&decl.enss, &env, &q)?;
        let result = self.call(&q, args)?;
        env.push(("res".to_string(), result.clone()));
        env.push(("__old__".to_string(), old));
        for e in &decl.enss {
            if let Err(mut t) = eval_contract(e, &env, &q, "ens") { self.blame_attach(&mut t); return Err(t); }
        }
        Ok(result)
    }

    fn execute_root(
        &mut self,
        fn_rc: &Rc<RirFn>,
        args: Vec<Value>,
        captures: Option<Vec<(String, Value)>>,
    ) -> TResult<Value> {
        let frame = self.make_execute_frame(fn_rc, args, captures)?;
        let mut stack = vec![frame];
        self.drive_all(&mut stack)
    }

    fn drive_all(&mut self, stack: &mut Vec<Frame>) -> TResult<Value> {
        loop {
            match step_once(self, stack)? {
                Outcome::Done(DoneVal::Val(v)) => return Ok(v),
                Outcome::Done(DoneVal::Poll(_, _)) => return Ok(Value::None),
                Outcome::Yield(_) => continue,
            }
        }
    }

    /// execute_gen: extern handling, depth check/increment, frame.
    fn make_execute_frame(
        &mut self,
        fn_rc: &Rc<RirFn>,
        args: Vec<Value>,
        captures: Option<Vec<(String, Value)>>,
    ) -> TResult<Frame> {
        let sym = fn_rc.symbol.clone();
        if let Some(ext) = &fn_rc.extern_sym {
            let fname = sym.rsplit("::").next().unwrap_or(&sym).to_string();
            let handler = self.ctx.mock_handler("Unsafe");
            let handler = match handler {
                Some(h) => h,
                None => {
                    return Err(RiftTrap::new(
                        "E904",
                        format!(
                            "extern fn '{}' requires a native build (or Unsafe.mock in tests)",
                            fname
                        ),
                        &sym,
                    ))
                }
            };
            let fnval = {
                let h = handler.borrow();
                h.map_get(ext).or_else(|| h.map_get(&fname))
            };
            let fnval = match fnval {
                Some(v) => v,
                None => {
                    return Err(RiftTrap::fallible(
                        "E905",
                        format!("mock !Unsafe miss: no entry for '{}'", ext),
                        &sym,
                    ))
                }
            };
            return Ok(Frame::CallValue(Box::new(CallValueFrame {
                fv: fnval,
                args,
                sym: sym.clone(),
                propagate: false,
                presult: false,
                sync: true,
                started: false,
                child: None,
            })));
        }
        if self.depth > MAX_DEPTH {
            return Err(RiftTrap::new(
                "E163",
                "call depth exceeded (possible unbounded recursion)".to_string(),
                &sym,
            ));
        }
        self.depth += 1;
        let mut slots: Vec<(Value, Value)> = Vec::new();
        if let Some(caps) = captures {
            for (k, v) in caps {
                dset(&mut slots, Value::Str(k), v);
            }
        }
        for (slot, v) in fn_rc.param_slots.iter().zip(args.iter()) {
            dset(&mut slots, Value::Str(slot.clone()), v.clone());
        }
        Ok(Frame::Exec(Box::new(ExecFrame {
            fn_rc: fn_rc.clone(),
            sym,
            regs: Rc::new(RefCell::new(Vec::new())),
            slots: Rc::new(RefCell::new(slots)),
            bid: fn_rc.entry,
            ip: 0,
            cur: None,
            dec: Some(self.decoded_for(fn_rc)),
            cur_dec: None,
            stop_bids: Vec::new(),
            sizes: self.sizes_for(fn_rc),
            freed: Vec::new(),
            owe: 1,
            pending: None,
            child: None,
        })))
    }

    /// _call (synchronous form, used by derive-method dispatch).
    fn call_sync(&mut self, callee: &str, args: Vec<Value>, sym: &str) -> TResult<Value> {
        if let Some(f) = self.fns.get(callee).cloned() {
            let frame = self.make_checked_frame(&f, callee, args, sym, true);
            let mut stack = vec![frame];
            return self.drive_all(&mut stack);
        }
        if let Some(rest) = callee.strip_prefix("std::") {
            return self.call_builtin(rest, &args, &[], sym);
        }
        if !callee.is_empty() {
            let short = callee.rsplit('.').next().unwrap_or(callee);
            if let Some(q) = self.fn_by_short(short) {
                if let Some(f) = self.fns.get(&q).cloned() {
                    let frame = self.make_checked_frame(&f, &q, args, sym, true);
                    let mut stack = vec![frame];
                    return self.drive_all(&mut stack);
                }
            }
        }
        self.call_builtin(callee, &args, &[], sym)
    }

    fn make_checked_frame(
        &self,
        fn_rc: &Rc<RirFn>,
        qname: &str,
        args: Vec<Value>,
        fill_sym: &str,
        sync: bool,
    ) -> Frame {
        let mut checks = false;
        let mut reqs: Vec<rift_core::ast::Expr> = Vec::new();
        let mut enss: Vec<rift_core::ast::Expr> = Vec::new();
        if self.enforce_contracts && self.prog.is_some() {
            if let Some(decl) = self.decl_of(qname) {
                reqs = decl.reqs.clone();
                enss = decl.enss.clone();
                checks = !decl.is_async && !(decl.reqs.is_empty() && decl.enss.is_empty());
            }
        }
        Frame::Checked(Box::new(CheckedFrame {
            fn_rc: fn_rc.clone(),
            qname: qname.to_string(),
            args,
            fill_sym: fill_sym.to_string(),
            sync,
            stage: 0,
            checks,
            env: Vec::new(),
            old: None,
            decl_reqs: reqs,
            decl_enss: enss,
            child: None,
        }))
    }

    /// _call_value (synchronous form, used by map/filter).
    fn call_value_sync(&mut self, fv: &Value, args: Vec<Value>, sym: &str) -> TResult<Value> {
        let frame = Frame::CallValue(Box::new(CallValueFrame {
            fv: fv.clone(),
            args,
            sym: sym.to_string(),
            propagate: false,
            presult: false,
            sync: true,
            started: false,
            child: None,
        }));
        let mut stack = vec![frame];
        self.drive_all(&mut stack)
    }

    fn choose_task(&mut self, runnable: &[i64], step: i64) -> i64 {
        if self.ctx.trace_mode == 2 && !self.ctx.replay_log.is_empty() {
            let mut i = self.ctx.replay_idx;
            while i < self.ctx.replay_log.len() {
                let entry = self.ctx.replay_log[i].clone();
                if entry.get("eff").and_then(|v| v.as_str()) == Some("@sched") {
                    self.ctx.replay_idx = i + 1;
                    let t = entry.get("task").and_then(|v| v.as_int());
                    return match t {
                        Some(t) if runnable.contains(&(t as i64)) => t as i64,
                        _ => runnable[0],
                    };
                }
                i += 1;
            }
            return runnable[0];
        }
        if let Some(choices) = &self.sched_choices {
            let si = step as usize;
            if si < choices.len() && runnable.contains(&choices[si]) {
                return choices[si];
            }
            return runnable[0];
        }
        if self.ctx.trace_mode == 1 {
            let t = runnable[(step as usize) % runnable.len()];
            self.ctx.trace.push(Json::Object(vec![
                ("eff".to_string(), Json::Str("@sched".to_string())),
                ("op".to_string(), Json::Str("switch".to_string())),
                ("task".to_string(), Json::Int(t as i128)),
                ("result".to_string(), Json::Int(t as i128)),
            ]));
            return t;
        }
        runnable[0]
    }
}

fn sizes_map(fn_rc: &RirFn) -> Vec<Option<i64>> {
    // Dense by temp id (ids come from fresh_val: 0, 1, 2, ...), so a
    // Vec indexed by id replaces the per-frame HashMap. None slots
    // preserve the old "no entry" behaviour at the drop site.
    let mut out: Vec<Option<i64>> = Vec::new();
    for (k, v) in &fn_rc.val_sizes {
        if let Ok(id) = k.parse::<i64>() {
            if id >= 0 {
                let idx = id as usize;
                if idx >= out.len() {
                    out.resize(idx + 1, None);
                }
                out[idx] = Some(*v);
            }
        }
    }
    out
}

// ------------------------------------------------------------------ driver
enum Outcome {
    Done(DoneVal),
    Yield(YieldEv),
}

enum Unwind {
    Converted,
    DoneRoot,
    Escaped(RiftTrap),
}

fn step_once(m: &mut Machine, stack: &mut Vec<Frame>) -> TResult<Outcome> {
    loop {
        let mut frame = match stack.pop() {
            Some(f) => f,
            None => return Ok(Outcome::Done(DoneVal::Val(Value::None))),
        };
        let mut children: Vec<Frame> = Vec::new();
        match frame_step(m, &mut frame, &mut children) {
            Ok(FrameStep::Continue) => {
                stack.push(frame);
                stack.extend(children);
                continue;
            }
            Ok(FrameStep::Yield(ev)) => {
                stack.push(frame);
                stack.extend(children);
                if stack.iter().any(frame_is_sync) {
                    continue;
                }
                return Ok(Outcome::Yield(ev));
            }
            Ok(FrameStep::Done(v)) => {
                apply_pop_hook(m, &mut frame);
                match stack.last_mut() {
                    None => return Ok(Outcome::Done(v)),
                    Some(parent) => {
                        frame_set_child(parent, v);
                        continue;
                    }
                }
            }
            Err(t) => match unwind(m, stack, frame, t) {
                Unwind::Converted => continue,
                Unwind::DoneRoot => return Ok(Outcome::Done(DoneVal::Val(Value::None))),
                Unwind::Escaped(t) => return Err(t),
            },
        }
    }
}

fn unwind(m: &mut Machine, stack: &mut Vec<Frame>, mut frame: Frame, mut trap: RiftTrap) -> Unwind {
    loop {
        // _call_gen-style sym fill at this boundary
        match &frame {
            Frame::Checked(c) => {
                if trap.sym.is_empty() && !c.fill_sym.is_empty() {
                    trap.sym = c.fill_sym.clone();
                }
            }
            Frame::Exec(e) => {
                if trap.sym.is_empty() {
                    if let Some(Pending::Call { caller_sym, .. }) = &e.pending {
                        if !caller_sym.is_empty() {
                            trap.sym = caller_sym.clone();
                        }
                    }
                }
            }
            _ => {}
        }
        let presult = trap.fallible
            && matches!(&frame, Frame::Exec(e) if matches!(&e.pending, Some(Pending::Call{presult:true,..}) | Some(Pending::CallVal{presult:true,..})));
        let convert = trap.fallible
            && matches!(&frame, Frame::Exec(e) if matches!(&e.pending, Some(Pending::Call{propagate:true,..}) | Some(Pending::CallVal{propagate:true,..})));
        apply_pop_hook(m, &mut frame);
        if convert || presult {
            let val = if presult {
                crate::val::result_err_value(&trap.code, &trap.msg)
            } else {
                Value::None
            };
            return match stack.last_mut() {
                Some(parent) => {
                    frame_set_child(parent, DoneVal::Val(val));
                    Unwind::Converted
                }
                None => Unwind::DoneRoot,
            };
        }
        match stack.pop() {
            None => return Unwind::Escaped(trap),
            Some(next) => {
                frame = next;
            }
        }
    }
}

fn frame_step(
    m: &mut Machine,
    frame: &mut Frame,
    children: &mut Vec<Frame>,
) -> TResult<FrameStep> {
    match frame {
        Frame::Exec(e) => exec_step(m, e, children),
        Frame::Checked(c) => checked_step(m, c, children),
        Frame::CallValue(c) => call_value_step(m, c, children),
        Frame::Poll(p) => poll_step(m, p, children),
        Frame::Await(a) => await_step(m, a, children),
        Frame::SchedPar(s) => sched_par_step(m, s, children),
    }
}

// ------------------------------------------------------------- checked call
fn checked_step(m: &mut Machine, c: &mut CheckedFrame, children: &mut Vec<Frame>) -> TResult<FrameStep> {
    if c.stage == 0 {
        if c.checks {
            let mut env: Vec<(String, Value)> = Vec::new();
            for (pn, v) in c.fn_rc.params.iter().zip(c.args.iter()) {
                env.push((pn.clone(), v.clone()));
            }
            for r in c.decl_reqs.clone() {
                eval_contract(&r, &env, &c.qname, "req")?;
            }
            let old = make_old_env(&c.decl_enss.clone(), &env, &c.qname)?;
            c.old = Some(old);
            c.env = env;
        }
        let frame = m.make_execute_frame(&c.fn_rc, c.args.clone(), None)?;
        c.stage = 1;
        children.push(frame);
        return Ok(FrameStep::Continue);
    }
    // stage 1: child completed
    let result = match c.child.take() {
        Some(DoneVal::Val(v)) => v,
        _ => Value::None,
    };
    if c.checks {
        let mut env2 = c.env.clone();
        env2.push(("res".to_string(), result.clone()));
        env2.push(("__old__".to_string(), c.old.clone().unwrap_or(Value::dict_new())));
        for e in c.decl_enss.clone() {
            eval_contract(&e, &env2, &c.qname, "ens")?;
        }
    }
    c.stage = 2;
    Ok(FrameStep::Done(DoneVal::Val(result)))
}

// ------------------------------------------------------------- call value
fn call_value_step(
    m: &mut Machine,
    c: &mut CallValueFrame,
    children: &mut Vec<Frame>,
) -> TResult<FrameStep> {
    if !c.started {
        c.started = true;
        match &c.fv {
            Value::Closure { func, captures } => {
                let lfn = match m.fns.get(func) {
                    Some(f) => f.clone(),
                    None => {
                        return Err(RiftTrap::new(
                            "E162",
                            format!("missing closure fn {}", func),
                            &c.sym.clone(),
                        ))
                    }
                };
                let caps: Vec<(String, Value)> = captures.borrow().clone();
                let frame = m.make_execute_frame(&lfn, c.args.clone(), Some(caps))?;
                children.push(frame);
                return Ok(FrameStep::Continue);
            }
            other => {
                return Err(RiftTrap::new(
                    "E162",
                    format!("value is not callable: {}", str_head(&fmt_value(other), 60)),
                    &c.sym.clone(),
                ))
            }
        }
    }
    let result = match c.child.take() {
        Some(DoneVal::Val(v)) => v,
        _ => Value::None,
    };
    Ok(FrameStep::Done(DoneVal::Val(result)))
}

// ------------------------------------------------------------- poll / await
fn task_state_slot(task: &Value) -> String {
    match dget_str(task, "state_slot") {
        Some(Value::Str(s)) if !s.is_empty() => s,
        _ => "__tstate".to_string(),
    }
}

fn poll_step(m: &mut Machine, p: &mut PollFrame, children: &mut Vec<Frame>) -> TResult<FrameStep> {
    if !p.running {
        let t = &p.task;
        if !is_task_dict(t) {
            return Err(RiftTrap::new("E167", "poll/await of non-task value".to_string(), &p.sym));
        }
        if matches!(dget_str(t, "done"), Some(Value::Bool(true))) {
            let r = dget_str(t, "result").unwrap_or(Value::None);
            return Ok(FrameStep::Done(DoneVal::Poll(true, r)));
        }
        if matches!(dget_str(t, "running"), Some(Value::Bool(true))) {
            return Ok(FrameStep::Done(DoneVal::Poll(false, Value::None)));
        }
        let poller_v = dget_str(t, "poller");
        let poller_name = match &poller_v {
            Some(Value::Str(s)) => s.clone(),
            other => py_str(&other.clone().unwrap_or(Value::None)),
        };
        let pfn = match poller_v.as_ref().and_then(|v| match v {
            Value::Str(s) => m.fns.get(s).cloned(),
            _ => None,
        }) {
            Some(f) => f,
            None => {
                return Err(RiftTrap::new(
                    "E162",
                    format!("missing poll fn {}", poller_name),
                    &p.sym.clone(),
                ))
            }
        };
        let slots_rc = match dget_str(t, "slots") {
            Some(Value::Dict(rc)) => rc,
            _ => {
                return Err(RiftTrap::new(
                    "E162",
                    format!("missing poll fn {}", poller_name),
                    &p.sym.clone(),
                ))
            }
        };
        let sn = task_state_slot(t);
        let state = dget_str(t, "state").unwrap_or(Value::Int(0));
        dset(&mut slots_rc.borrow_mut(), Value::Str(sn), state);
        dset_str(t, "running", Value::Bool(true));
        p.running = true;
        let frame = Frame::Exec(Box::new(ExecFrame {
            fn_rc: pfn.clone(),
            sym: pfn.symbol.clone(),
            regs: Rc::new(RefCell::new(Vec::new())),
            slots: slots_rc,
            bid: pfn.entry,
            ip: 0,
            cur: None,
            dec: Some(m.decoded_for(&pfn)),
            cur_dec: None,
            stop_bids: Vec::new(),
            sizes: m.sizes_for(&pfn),
            freed: Vec::new(),
            owe: 0,
            pending: None,
            child: None,
        }));
        children.push(frame);
        return Ok(FrameStep::Continue);
    }
    // child completed
    let _ = p.child.take();
    let t = p.task.clone();
    dset_str(&t, "running", Value::Bool(false));
    p.running = false;
    let sn = task_state_slot(&t);
    let new_state = match dget_str(&t, "slots") {
        Some(Value::Dict(rc)) => {
            dget(&rc.borrow(), &Value::Str(sn.clone())).unwrap_or_else(|| {
                dget_str(&t, "state").unwrap_or(Value::Int(0))
            })
        }
        _ => dget_str(&t, "state").unwrap_or(Value::Int(0)),
    };
    dset_str(&t, "state", new_state);
    if matches!(dget_str(&t, "done"), Some(Value::Bool(true))) {
        let r = dget_str(&t, "result").unwrap_or(Value::None);
        return Ok(FrameStep::Done(DoneVal::Poll(true, r)));
    }
    Ok(FrameStep::Done(DoneVal::Poll(false, Value::None)))
}

fn deepest_waiter(task: &Value) -> Value {
    let mut w = task.clone();
    let mut seen: HashSet<usize> = HashSet::new();
    loop {
        let waiting = dget_str(&w, "waiting").unwrap_or(Value::None);
        if !is_task_dict(&waiting) {
            break;
        }
        if matches!(dget_str(&waiting, "done"), Some(Value::Bool(true))) {
            break;
        }
        let wid = match &waiting {
            Value::Dict(rc) => Rc::as_ptr(rc) as usize,
            _ => break,
        };
        if seen.contains(&wid) {
            break;
        }
        if let Value::Dict(rc) = &w {
            seen.insert(Rc::as_ptr(rc) as usize);
        }
        w = waiting;
    }
    w
}

fn same_task_dict(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Dict(x), Value::Dict(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

fn await_step(m: &mut Machine, a: &mut AwaitFrame, children: &mut Vec<Frame>) -> TResult<FrameStep> {
    loop {
        match a.stage {
            AwaitStage::PollSelf => {
                if !is_task_dict(&a.task) {
                    return Err(RiftTrap::new(
                        "E167",
                        "await of non-task value".to_string(),
                        &a.sym.clone(),
                    ));
                }
                a.stage = AwaitStage::WaitSelf;
                children.push(Frame::Poll(Box::new(PollFrame {
                    task: a.task.clone(),
                    sym: a.sym.clone(),
                    running: false,
                    child: None,
                })));
                return Ok(FrameStep::Continue);
            }
            AwaitStage::WaitSelf => {
                let (ready, val) = match a.child.take() {
                    Some(DoneVal::Poll(r, v)) => (r, v),
                    _ => (false, Value::None),
                };
                if ready {
                    return Ok(FrameStep::Done(DoneVal::Val(val)));
                }
                a.stage = AwaitStage::AfterSelf;
            }
            AwaitStage::AfterSelf => {
                let w = deepest_waiter(&a.task);
                if !same_task_dict(&w, &a.task) {
                    a.stage = AwaitStage::WaitWaiter;
                    children.push(Frame::Poll(Box::new(PollFrame {
                        task: w,
                        sym: a.sym.clone(),
                        running: false,
                        child: None,
                    })));
                    return Ok(FrameStep::Continue);
                }
                a.stage = AwaitStage::PollSelf;
                if m.sched_active() {
                    return Ok(FrameStep::Yield(YieldEv::Sched("await".to_string())));
                }
            }
            AwaitStage::WaitWaiter => {
                let _ = a.child.take();
                a.stage = AwaitStage::PollSelf;
                if m.sched_active() {
                    return Ok(FrameStep::Yield(YieldEv::Sched("await".to_string())));
                }
            }
        }
    }
}

// ------------------------------------------------------------- sched par
fn sched_par_step(m: &mut Machine, s: &mut SchedParFrame, _children: &mut Vec<Frame>) -> TResult<FrameStep> {
    if s.branches.is_empty() {
        return Ok(FrameStep::Done(DoneVal::Val(Value::None)));
    }
    loop {
        if s.unfinished.iter().all(|u| !*u) {
            return Ok(FrameStep::Done(DoneVal::Val(Value::None)));
        }
        let runnable: Vec<i64> = (0..s.branches.len() as i64)
            .filter(|t| s.unfinished[*t as usize] && !s.blocked.contains_key(t))
            .collect();
        if runnable.is_empty() {
            let mut dead: Vec<i64> = s.blocked.keys().cloned().collect();
            dead.sort();
            return Err(RiftTrap::with_detail(
                "E166",
                "deadlock: all par branches blocked on locks".to_string(),
                &s.sym.clone(),
                vec![(
                    "deadlock".to_string(),
                    Json::Array(dead.iter().map(|d| Json::Int(*d as i128)).collect()),
                )],
            ));
        }
        let tid = m.choose_task(&runnable, s.step);
        m.sched_record.push(SchedRecord {
            task: tid,
            runnable: runnable.clone(),
            event: s.last_ev.get(&tid).cloned(),
        });
        let prev = m.cur_task;
        m.cur_task = Some(tid);
        let outcome = step_once(m, &mut s.branches[tid as usize]);
        m.cur_task = prev;
        match outcome {
            Err(t) => return Err(t),
            Ok(Outcome::Done(_)) => {
                s.unfinished[tid as usize] = false;
                s.blocked.remove(&tid);
                s.step += 1;
                continue;
            }
            Ok(Outcome::Yield(ev)) => {
                match &ev {
                    YieldEv::Wait(id) => {
                        s.blocked.insert(tid, *id);
                    }
                    YieldEv::Sched(d) if d == "unlock" => {
                        s.blocked.clear();
                    }
                    _ => {}
                }
                s.last_ev.insert(tid, ev.payload_json());
                s.step += 1;
                return Ok(FrameStep::Yield(ev));
            }
        }
    }
}

// ------------------------------------------------------------- exec frame
fn iget<'j>(inst: &'j Json, key: &str) -> Option<&'j Json> {
    inst.get(key)
}

fn iint(inst: &Json, key: &str) -> i64 {
    match inst.get(key) {
        Some(Json::Int(i)) => *i as i64,
        Some(Json::Float(f)) => *f as i64,
        _ => 0,
    }
}

fn iint_or(inst: &Json, key: &str, default: i64) -> i64 {
    match inst.get(key) {
        Some(Json::Int(i)) => *i as i64,
        Some(Json::Float(f)) => *f as i64,
        _ => default,
    }
}

fn istr(inst: &Json, key: &str) -> String {
    match inst.get(key) {
        Some(Json::Str(s)) => s.clone(),
        _ => String::new(),
    }
}

fn iopt_str(inst: &Json, key: &str) -> Option<String> {
    match inst.get(key) {
        Some(Json::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn ibool(inst: &Json, key: &str) -> bool {
    matches!(inst.get(key), Some(Json::Bool(true)))
}

fn iarr(inst: &Json, key: &str) -> Vec<Json> {
    match inst.get(key) {
        Some(Json::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

fn i64s(inst: &Json, key: &str) -> Vec<i64> {
    iarr(inst, key)
        .iter()
        .map(|v| match v {
            Json::Int(i) => *i as i64,
            Json::Float(f) => *f as i64,
            _ => 0,
        })
        .collect()
}

fn sched_desc(inst: &Json) -> String {
    let op = istr(inst, "op");
    match op.as_str() {
        "call" => format!("call:{}", istr(inst, "callee")),
        "method" => format!("method:{}", istr(inst, "method")),
        _ => op,
    }
}

impl ExecFrame {
    fn reg(&self, id: i64) -> Value {
        if id < 0 {
            return Value::None;
        }
        self.regs
            .borrow()
            .get(id as usize)
            .and_then(|slot| slot.clone())
            .unwrap_or(Value::None)
    }

    fn opt_reg(&self, inst: &Json, key: &str) -> Value {
        match inst.get(key) {
            Some(Json::Int(i)) => self.reg(*i as i64),
            _ => Value::None,
        }
    }

    fn set_reg(&self, id: i64, v: Value) {
        if id < 0 {
            // RIR temp ids are >= 0 (fresh_val starts at 0); a negative
            // id only ever existed as a HashMap artifact. Drop the
            // write; reg() reads it back as None, as before.
            return;
        }
        let mut regs = self.regs.borrow_mut();
        let idx = id as usize;
        if idx >= regs.len() {
            regs.resize_with(idx + 1, || None);
        }
        regs[idx] = Some(v);
    }

    fn slot_get(&self, name: &str) -> Value {
        // Str-keyed scan without allocating a key Value per access
        // (the old dget path built Value::Str(name.to_string()) on
        // every slot read). Semantics identical: first Str-key match
        // wins, missing reads as None.
        let slots = self.slots.borrow();
        for (k, v) in slots.iter() {
            if let Value::Str(k) = k {
                if k == name {
                    return v.clone();
                }
            }
        }
        Value::None
    }

    fn slot_set(&self, name: &str, v: Value) {
        let mut slots = self.slots.borrow_mut();
        for (k, val) in slots.iter_mut() {
            if let Value::Str(k) = k {
                if k == name {
                    *val = v;
                    return;
                }
            }
        }
        slots.push((Value::Str(name.to_string()), v));
    }

    fn pending_propagates(&self) -> bool {
        matches!(&self.pending, Some(Pending::Call{propagate:true,..}) | Some(Pending::CallVal{propagate:true,..}))
    }

    fn bindings_json(&self) -> Json {
        let slots = self.slots.borrow();
        let mut out: Vec<(String, Json)> = Vec::new();
        for (k, v) in slots.iter() {
            let ks = match k {
                Value::Str(s) => s.clone(),
                other => py_str(other),
            };
            let name = ks.rsplit('#').next().unwrap_or(&ks).to_string();
            // Python: slot.rsplit('#',1)[0] — everything before last '#'
            let name = match ks.rfind('#') {
                Some(idx) => ks[..idx].to_string(),
                None => name,
            };
            let val = Json::Str(str_head(&fmt_value(v), 80));
            if let Some(e) = out.iter_mut().find(|(ek, _)| *ek == name) {
                e.1 = val;
            } else {
                out.push((name, val));
            }
        }
        out.truncate(24);
        Json::Object(out)
    }
}

// ------------------------------------------------------------------ decoded (Phase 2)
// Decode-once typed instructions: each RirFn is decoded a single time
// per Machine into flat DecodedInsts with pre-resolved register ids,
// slot names, operator kinds, const Values and terminators, so the
// dispatch loop never re-scans JSON, re-clones op strings, or
// re-derives operand widths. Ops without a fast lane decode to Slow
// and run the original JSON exec_inst path unchanged (calls,
// callval, method, tasks, sched, refine, mocks, ...). The cache is
// keyed by symbol: within one Machine the fns map is immutable after
// lowering, so symbol identity == content identity for the cache's
// lifetime (a process-global content-hash cache is a Phase 2b
// follow-up). Decoded execution is disabled while sched/trace mode
// is active, where the JSON path's yield semantics rule.

struct DecodedFn {
    blocks: Vec<(i64, Rc<DecodedBlock>)>,
}

impl DecodedFn {
    fn block(&self, bid: i64) -> Option<Rc<DecodedBlock>> {
        self.blocks
            .iter()
            .find(|(b, _)| *b == bid)
            .map(|(_, rc)| rc.clone())
    }
}

struct DecodedBlock {
    insts: Vec<DecodedInst>,
    term: DecodedTerm,
}

#[derive(Clone)]
enum DecodedTerm {
    Ret(Option<i64>),
    Jump(i64),
    Branch { cond: i64, then_bid: i64, else_bid: i64 },
    Bad(Rc<Json>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BinKind {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitXor,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

impl BinKind {
    fn as_str(&self) -> &'static str {
        match self {
            BinKind::Add => "+",
            BinKind::Sub => "-",
            BinKind::Mul => "*",
            BinKind::Div => "/",
            BinKind::Rem => "%",
            BinKind::BitAnd => "&",
            BinKind::BitXor => "^",
            BinKind::Eq => "==",
            BinKind::Ne => "!=",
            BinKind::Lt => "<",
            BinKind::Le => "<=",
            BinKind::Gt => ">",
            BinKind::Ge => ">=",
            BinKind::And => "and",
            BinKind::Or => "or",
        }
    }

    fn from_name(s: &str) -> Option<BinKind> {
        match s {
            "+" => Some(BinKind::Add),
            "-" => Some(BinKind::Sub),
            "*" => Some(BinKind::Mul),
            "/" => Some(BinKind::Div),
            "%" => Some(BinKind::Rem),
            "&" => Some(BinKind::BitAnd),
            "^" => Some(BinKind::BitXor),
            "==" => Some(BinKind::Eq),
            "!=" => Some(BinKind::Ne),
            "<" => Some(BinKind::Lt),
            "<=" => Some(BinKind::Le),
            ">" => Some(BinKind::Gt),
            ">=" => Some(BinKind::Ge),
            "and" => Some(BinKind::And),
            "or" => Some(BinKind::Or),
            _ => None,
        }
    }
}

enum DecodedInst {
    Const(i64, Value),
    Load { dst: i64, slot: Rc<str> },
    Store { slot: Rc<str>, src: Option<i64>, line: Option<Json> },
    BinOp { kind: BinKind, dst: i64, a: i64, b: i64 },
    UnOpNot { dst: i64, a: i64 },
    UnOpNeg { dst: i64, a: i64 },
    Len { dst: i64, obj: Option<i64> },
    Fueltick { cost: i64 },
    Alloc { dst: i64, size: i64 },
    Drop { val: Option<i64> },
    SnapCopy { dst: i64, src: Option<i64> },
    Noop,
    ListLit { dst: i64, elems: Rc<Vec<i64>> },
    DictLit { dst: i64, pairs: Rc<Vec<(i64, i64)>> },
    StructLit { dst: i64, ty: Rc<str>, fields: Rc<Vec<(Rc<str>, i64)>> },
    IndexGet { dst: i64, arr: i64, idx: i64, elided: bool },
    IndexSet { arr: i64, idx: i64, val: Option<i64> },
    FieldGet { dst: i64, obj: i64, field: Rc<str> },
    FieldSet { obj: i64, field: Rc<str>, val: Option<i64> },
    Range { dst: i64, lo: i64, hi: i64, incl: bool },
    ForceUnwrap { dst: i64, src: Option<i64> },
    OptProp { dst: i64, src: Option<i64> },
    ResultUnwrap { dst: i64, src: Option<i64> },
    Assert { cond: i64 },
    Closure { dst: i64, func: Rc<str>, captures: Rc<Vec<(Rc<str>, i64)>> },
    Slow,
}

fn opt_i64(inst: &Json, key: &str) -> Option<i64> {
    match inst.get(key) {
        Some(Json::Int(i)) => Some(*i as i64),
        _ => None,
    }
}

fn rc_str(inst: &Json, key: &str) -> Rc<str> {
    match inst.get(key) {
        Some(Json::Str(s)) => Rc::from(s.as_str()),
        _ => Rc::from(""),
    }
}

fn decode_fn(fn_rc: &RirFn) -> DecodedFn {
    DecodedFn {
        blocks: fn_rc
            .blocks
            .iter()
            .map(|(bid, blk)| {
                (
                    *bid,
                    Rc::new(DecodedBlock {
                        insts: blk
                            .insts
                            .iter()
                            .map(|inst| decode_inst(inst, &fn_rc.symbol))
                            .collect(),
                        term: decode_term(&blk.term),
                    }),
                )
            })
            .collect(),
    }
}

fn decode_term(term: &Json) -> DecodedTerm {
    let kind: &str = match term {
        Json::Null => "ret",
        Json::Object(pairs) if pairs.is_empty() => "ret",
        _ => match term.get("kind") {
            Some(Json::Str(s)) => s.as_str(),
            _ => "",
        },
    };
    match kind {
        "ret" => DecodedTerm::Ret(match term.get("val") {
            Some(Json::Int(i)) => Some(*i as i64),
            _ => None,
        }),
        "jump" => DecodedTerm::Jump(iint(term, "to")),
        "branch" => DecodedTerm::Branch {
            cond: iint(term, "cond"),
            then_bid: iint(term, "then"),
            else_bid: iint(term, "else"),
        },
        _ => DecodedTerm::Bad(Rc::new(term.clone())),
    }
}

fn decode_inst(inst: &Json, sym: &str) -> DecodedInst {
    let op: &str = match inst.get("op") {
        Some(Json::Str(s)) => s,
        _ => "",
    };
    let dst = iint(inst, "dst");
    match op {
        "const" => {
            let raw = inst.get("val").cloned().unwrap_or(Json::Null);
            match const_value(&raw, sym) {
                Ok(v) => DecodedInst::Const(dst, v),
                Err(_) => DecodedInst::Slow,
            }
        }
        "load" => DecodedInst::Load {
            dst,
            slot: rc_str(inst, "slot"),
        },
        "store" => {
            let line = match inst.get("span") {
                Some(Json::Array(a)) if a.len() > 2 => Some(a[2].clone()),
                _ => None,
            };
            DecodedInst::Store {
                slot: rc_str(inst, "slot"),
                src: opt_i64(inst, "src"),
                line,
            }
        }
        "binop" => {
            let name = match inst.get("bin") {
                Some(Json::Str(s)) => s.as_str(),
                _ => "",
            };
            match BinKind::from_name(name) {
                Some(kind) => DecodedInst::BinOp {
                    kind,
                    dst,
                    a: iint(inst, "a"),
                    b: iint(inst, "b"),
                },
                None => DecodedInst::Slow,
            }
        }
        "unop" => {
            if istr(inst, "un") == "!" {
                DecodedInst::UnOpNot {
                    dst,
                    a: iint(inst, "a"),
                }
            } else {
                DecodedInst::UnOpNeg {
                    dst,
                    a: iint(inst, "a"),
                }
            }
        }
        "len" => DecodedInst::Len {
            dst,
            obj: opt_i64(inst, "obj"),
        },
        "fueltick" => DecodedInst::Fueltick {
            cost: iint_or(inst, "cost", 1),
        },
        "alloc" | "reusealloc" => DecodedInst::Alloc {
            dst,
            size: iint_or(inst, "size", 32),
        },
        "drop" => DecodedInst::Drop {
            val: opt_i64(inst, "val"),
        },
        "snapcopy" => DecodedInst::SnapCopy {
            dst,
            src: opt_i64(inst, "src"),
        },
        "dup" | "contractcheck" => DecodedInst::Noop,
        "listlit" => DecodedInst::ListLit {
            dst,
            elems: Rc::new(i64s(inst, "elems")),
        },
        "dictlit" => {
            let mut pairs: Vec<(i64, i64)> = Vec::new();
            for p in iarr(inst, "pairs") {
                if let Json::Array(ab) = &p {
                    if ab.len() == 2 {
                        let kid = match &ab[0] {
                            Json::Int(i) => *i as i64,
                            _ => 0,
                        };
                        let vid = match &ab[1] {
                            Json::Int(i) => *i as i64,
                            _ => 0,
                        };
                        pairs.push((kid, vid));
                    }
                }
            }
            DecodedInst::DictLit {
                dst,
                pairs: Rc::new(pairs),
            }
        }
        "structlit" => {
            let mut fields: Vec<(Rc<str>, i64)> = Vec::new();
            for f in iarr(inst, "fields") {
                if let Json::Array(ab) = &f {
                    if ab.len() == 2 {
                        let fname: Rc<str> = match &ab[0] {
                            Json::Str(s) => Rc::from(s.as_str()),
                            _ => Rc::from(""),
                        };
                        let fid = match &ab[1] {
                            Json::Int(i) => *i as i64,
                            _ => 0,
                        };
                        fields.push((fname, fid));
                    }
                }
            }
            DecodedInst::StructLit {
                dst,
                ty: rc_str(inst, "type"),
                fields: Rc::new(fields),
            }
        }
        "indexget" => DecodedInst::IndexGet {
            dst,
            arr: iint(inst, "arr"),
            idx: iint(inst, "idx"),
            elided: ibool(inst, "elided"),
        },
        "indexset" => DecodedInst::IndexSet {
            arr: iint(inst, "arr"),
            idx: iint(inst, "idx"),
            val: opt_i64(inst, "val"),
        },
        "fieldget" => DecodedInst::FieldGet {
            dst,
            obj: iint(inst, "obj"),
            field: rc_str(inst, "field"),
        },
        "fieldset" => DecodedInst::FieldSet {
            obj: iint(inst, "obj"),
            field: rc_str(inst, "field"),
            val: opt_i64(inst, "val"),
        },
        "range" => DecodedInst::Range {
            dst,
            lo: iint(inst, "lo"),
            hi: iint(inst, "hi"),
            incl: ibool(inst, "incl"),
        },
        "forceunwrap" => DecodedInst::ForceUnwrap {
            dst,
            src: opt_i64(inst, "src"),
        },
        "optprop" => DecodedInst::OptProp {
            dst,
            src: opt_i64(inst, "src"),
        },
        "resultunwrap" => DecodedInst::ResultUnwrap {
            dst,
            src: opt_i64(inst, "src"),
        },
        "assert" => DecodedInst::Assert {
            cond: iint(inst, "cond"),
        },
        "closure" => {
            let mut captures: Vec<(Rc<str>, i64)> = Vec::new();
            if let Some(Json::Object(pairs)) = inst.get("captures") {
                for (slot, vid) in pairs {
                    let id = match vid {
                        Json::Int(i) => *i as i64,
                        _ => 0,
                    };
                    captures.push((Rc::from(slot.as_str()), id));
                }
            }
            DecodedInst::Closure {
                dst,
                func: rc_str(inst, "fn"),
                captures: Rc::new(captures),
            }
        }
        _ => DecodedInst::Slow,
    }
}

fn opt_val(e: &ExecFrame, src: Option<i64>) -> Value {
    match src {
        Some(id) => e.reg(id),
        None => Value::None,
    }
}

/// Int/float fast lanes for binop: exact mirrors of `Machine::binop`'s
/// (Int,Int) pre-checks and the float arms reachable through
/// py_add/py_sub/py_mul/py_truediv for (Float,Float); comparisons go
/// through py_compare_op directly (identical to binop's dispatch);
/// everything else (mixed numerics, strings, sequences) delegates to
/// `Machine::binop` unchanged.
fn binop_fast(m: &Machine, kind: BinKind, a: &Value, b: &Value, sym: &str) -> TResult<Value> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => {
            let (x, y) = (*x, *y);
            match kind {
                BinKind::Add | BinKind::Sub | BinKind::Mul => {
                    let r = match kind {
                        BinKind::Add => x.wrapping_add(y),
                        BinKind::Sub => x.wrapping_sub(y),
                        _ => x.wrapping_mul(y),
                    };
                    if r < I64_MIN || r > I64_MAX {
                        return Err(RiftTrap::with_detail(
                            "E152",
                            "integer overflow".to_string(),
                            sym,
                            vec![("op".to_string(), Json::Str(kind.as_str().to_string()))],
                        ));
                    }
                    return Ok(Value::Int(r));
                }
                BinKind::Div => {
                    if y == 0 {
                        return Err(RiftTrap::new("E152", "division by zero".to_string(), sym));
                    }
                    if x == I64_MIN && y == -1 {
                        return Err(RiftTrap::new("E152", "integer overflow".to_string(), sym));
                    }
                    return Ok(Value::Int(x / y));
                }
                BinKind::Rem => {
                    if y == 0 {
                        return Err(RiftTrap::new("E152", "division by zero".to_string(), sym));
                    }
                    return Ok(Value::Int(x - (x / y) * y));
                }
                BinKind::BitAnd => return Ok(Value::Int(x & y)),
                BinKind::BitXor => return Ok(Value::Int(x ^ y)),
                _ => {}
            }
        }
        (Value::Float(x), Value::Float(y)) => {
            let (x, y) = (*x, *y);
            match kind {
                BinKind::Add => return Ok(Value::Float(x + y)),
                BinKind::Sub => return Ok(Value::Float(x - y)),
                BinKind::Mul => return Ok(Value::Float(x * y)),
                BinKind::Div => {
                    if y == 0.0 {
                        return Err(RiftTrap::new("E152", "division by zero".to_string(), sym));
                    }
                    return Ok(Value::Float(x / y));
                }
                _ => {}
            }
        }
        _ => {}
    }
    match kind {
        BinKind::And => Ok(Value::Bool(truthy(a) && truthy(b))),
        BinKind::Or => Ok(Value::Bool(truthy(a) || truthy(b))),
        BinKind::Eq | BinKind::Ne | BinKind::Lt | BinKind::Le | BinKind::Gt | BinKind::Ge => {
            crate::val::py_compare_op(kind.as_str(), a, b).map_err(|e| {
                RiftTrap::new(
                    "E153",
                    format!("bad operands for '{}': {}", kind.as_str(), e),
                    sym,
                )
            })
        }
        _ => m.binop(kind.as_str(), a, b, sym),
    }
}

/// Execute one decoded inst. None = no fast lane (caller runs the
/// JSON exec_inst path). Mirrors exec_inst branch-for-branch; keep
/// trap codes/messages identical when touching either side.
fn exec_decoded(
    m: &mut Machine,
    e: &mut ExecFrame,
    dinst: &DecodedInst,
) -> Option<TResult<InstFlow>> {
    let next = Some(Ok(InstFlow::Next));
    match dinst {
        DecodedInst::Slow => None,
        DecodedInst::Noop => next,
        DecodedInst::Const(dst, v) => {
            e.set_reg(*dst, v.clone());
            next
        }
        DecodedInst::Load { dst, slot } => {
            let v = e.slot_get(slot);
            e.set_reg(*dst, v);
            next
        }
        DecodedInst::Store { slot, src, line } => {
            let v = opt_val(e, *src);
            if m.ctx.blame {
                let val = crate::val::str_head(&crate::val::py_repr(&v), 80);
                m.blame_rec(Json::Object(vec![
                    ("ev".to_string(), Json::Str("store".to_string())),
                    ("sym".to_string(), Json::Str(e.sym.clone())),
                    ("slot".to_string(), Json::Str(slot.to_string())),
                    ("val".to_string(), Json::Str(val)),
                    ("line".to_string(), line.clone().unwrap_or(Json::Null)),
                ]));
            }
            e.slot_set(slot, v);
            next
        }
        DecodedInst::BinOp { kind, dst, a, b } => {
            let va = e.reg(*a);
            let vb = e.reg(*b);
            match binop_fast(m, *kind, &va, &vb, &e.sym) {
                Ok(v) => {
                    e.set_reg(*dst, v);
                    next
                }
                Err(t) => Some(Err(t)),
            }
        }
        DecodedInst::UnOpNot { dst, a } => {
            let v = e.reg(*a);
            e.set_reg(*dst, Value::Bool(!truthy(&v)));
            next
        }
        DecodedInst::UnOpNeg { dst, a } => {
            let v = e.reg(*a);
            match &v {
                Value::Int(i) => {
                    if *i == I64_MIN {
                        return Some(Err(RiftTrap::new(
                            "E152",
                            "integer overflow".to_string(),
                            &e.sym,
                        )));
                    }
                    e.set_reg(*dst, Value::Int(-i));
                }
                Value::Float(f) => e.set_reg(*dst, Value::Float(-f)),
                Value::Bool(b) => e.set_reg(*dst, Value::Int(if *b { -1 } else { 0 })),
                _ => {
                    return Some(Err(RiftTrap::new(
                        "E153",
                        format!(
                            "bad operand type for unary -: '{}'",
                            crate::val::py_type_name(&v)
                        ),
                        &e.sym,
                    )))
                }
            }
            next
        }
        DecodedInst::Len { dst, obj } => {
            let v = opt_val(e, *obj);
            match py_len(&v) {
                Ok(n) => {
                    e.set_reg(*dst, Value::Int(n));
                    next
                }
                Err(msg) => Some(Err(RiftTrap::new("E153", msg, &e.sym))),
            }
        }
        DecodedInst::Fueltick { cost } => match m.ctx.charge_fuel(*cost as i128, &e.sym) {
            Ok(()) => next,
            Err(t) => Some(Err(t)),
        },
        DecodedInst::Alloc { dst, size } => match m.ctx.charge_mem(*size as i128, &e.sym) {
            Ok(()) => {
                e.set_reg(*dst, Value::None);
                next
            }
            Err(t) => Some(Err(t)),
        },
        DecodedInst::Drop { val } => {
            if let Some(v) = *val {
                if let Some(sz) = usize::try_from(v)
                    .ok()
                    .and_then(|i| e.sizes.get(i).copied())
                    .flatten()
                {
                    if !e.freed.contains(&v) {
                        e.freed.push(v);
                        m.ctx.free_mem(sz as i128);
                    }
                }
            }
            next
        }
        DecodedInst::SnapCopy { dst, src } => {
            let v = opt_val(e, *src);
            e.set_reg(*dst, shallow(&v));
            next
        }
        DecodedInst::ListLit { dst, elems } => {
            let items: Vec<Value> = elems.iter().map(|id| e.reg(*id)).collect();
            e.set_reg(*dst, Value::list_new(items));
            next
        }
        DecodedInst::DictLit { dst, pairs } => {
            let mut ps: Vec<(Value, Value)> = Vec::new();
            for (kid, vid) in pairs.iter() {
                let key = e.reg(*kid);
                dset(&mut ps, crate::val::freeze_key(&key), e.reg(*vid));
            }
            e.set_reg(*dst, Value::dict_from_pairs(ps));
            next
        }
        DecodedInst::StructLit { dst, ty, fields } => {
            let mut pairs: Vec<(Value, Value)> =
                vec![(Value::Str("__type__".to_string()), Value::Str(ty.to_string()))];
            for (fname, fid) in fields.iter() {
                pairs.push((Value::Str(fname.to_string()), e.reg(*fid)));
            }
            e.set_reg(*dst, Value::dict_from_pairs(pairs));
            next
        }
        DecodedInst::IndexGet { dst, arr, idx, elided } => {
            let a = e.reg(*arr);
            let ix = e.reg(*idx);
            match m.index_get(&a, &ix, *elided, &e.sym) {
                Ok(v) => {
                    e.set_reg(*dst, v);
                    next
                }
                Err(t) => Some(Err(t)),
            }
        }
        DecodedInst::IndexSet { arr, idx, val } => {
            let a = e.reg(*arr);
            let ix = e.reg(*idx);
            let v = opt_val(e, *val);
            match index_set(&a, &ix, v) {
                Ok(()) => next,
                Err(msg) => Some(Err(RiftTrap::new(
                    "E150",
                    format!("index set failed: {}", msg),
                    &e.sym,
                ))),
            }
        }
        DecodedInst::FieldGet { dst, obj, field } => {
            let o = e.reg(*obj);
            match dget_str(&o, field) {
                Some(v) => {
                    e.set_reg(*dst, v);
                    next
                }
                None => Some(Err(RiftTrap::new(
                    "E151",
                    format!(
                        "no field '{}' on {}",
                        field,
                        str_head(&fmt_value(&o), 60)
                    ),
                    &e.sym,
                ))),
            }
        }
        DecodedInst::FieldSet { obj, field, val } => {
            let o = e.reg(*obj);
            if matches!(o, Value::Dict(_)) {
                let v = opt_val(e, *val);
                dset_str(&o, field, v);
                next
            } else {
                Some(Err(RiftTrap::new(
                    "E151",
                    format!(
                        "field set on non-struct {}",
                        str_head(&fmt_value(&o), 60)
                    ),
                    &e.sym,
                )))
            }
        }
        DecodedInst::Range { dst, lo, hi, incl } => {
            let lo_v = e.reg(*lo);
            let hi_v = e.reg(*hi);
            let lo = match py_int(&lo_v) {
                Ok(v) => v,
                Err(x) => return Some(Err(RiftTrap::new("E152", x, &e.sym))),
            };
            let hi = match py_int(&hi_v) {
                Ok(v) => v,
                Err(x) => return Some(Err(RiftTrap::new("E152", x, &e.sym))),
            };
            if let Err(t) = m.ctx.charge_mem(64, &e.sym) {
                return Some(Err(t));
            }
            let end = if *incl { hi + 1 } else { hi };
            e.set_reg(*dst, Value::Range(lo, end));
            next
        }
        DecodedInst::ForceUnwrap { dst, src } => {
            let v = opt_val(e, *src);
            if v.is_none() {
                return Some(Err(RiftTrap::new(
                    "E150",
                    "force-unwrap (!) of None".to_string(),
                    &e.sym,
                )));
            }
            e.set_reg(*dst, v);
            next
        }
        DecodedInst::OptProp { dst, src } => {
            let v = opt_val(e, *src);
            if v.is_none() {
                return Some(Ok(InstFlow::FrameDoneNone));
            }
            e.set_reg(*dst, v);
            next
        }
        DecodedInst::ResultUnwrap { dst, src } => {
            let v = opt_val(e, *src);
            match crate::val::as_result(&v) {
                Some((true, payload)) => {
                    e.set_reg(*dst, payload);
                    next
                }
                Some((false, _)) => Some(Ok(InstFlow::FrameDoneVal(v))),
                None => {
                    e.set_reg(*dst, v);
                    next
                }
            }
        }
        DecodedInst::Assert { cond } => {
            let c = e.reg(*cond);
            if !truthy(&c) {
                let b = e.bindings_json();
                return Some(Err(RiftTrap::with_detail(
                    "E170",
                    "assertion failed".to_string(),
                    &e.sym,
                    vec![("bindings".to_string(), b)],
                )));
            }
            next
        }
        DecodedInst::Closure { dst, func, captures } => {
            let mut caps: Vec<(String, Value)> = Vec::new();
            for (slot, id) in captures.iter() {
                caps.push((slot.to_string(), e.reg(*id)));
            }
            e.set_reg(
                *dst,
                Value::Closure {
                    func: func.to_string(),
                    captures: Rc::new(RefCell::new(caps)),
                },
            );
            next
        }
    }
}

enum InstFlow {
    Next,
    YieldAfter(YieldEv),
    ChildPushed,
    FrameDoneNone,
    FrameDoneVal(Value),
}

fn exec_step(m: &mut Machine, e: &mut ExecFrame, children: &mut Vec<Frame>) -> TResult<FrameStep> {
    loop {
        // pending child completion
        if e.child.is_some() {
            let done = e.child.take().unwrap();
            match e.pending.take() {
                Some(Pending::Call { dst, desc, .. }) | Some(Pending::CallVal { dst, desc, .. }) => {
                    let v = match done {
                        DoneVal::Val(v) => v,
                        DoneVal::Poll(_, v) => v,
                    };
                    e.set_reg(dst, v);
                    if m.sched_active() {
                        return Ok(FrameStep::Yield(YieldEv::Sched(desc)));
                    }
                }
                Some(Pending::Await { dst }) => {
                    let v = match done {
                        DoneVal::Val(v) => v,
                        DoneVal::Poll(_, v) => v,
                    };
                    e.set_reg(dst, v);
                    if m.sched_active() {
                        return Ok(FrameStep::Yield(YieldEv::Sched("taskawait".to_string())));
                    }
                }
                Some(Pending::Poll { dst, ready }) => {
                    let (r, v) = match done {
                        DoneVal::Poll(r, v) => (r, v),
                        DoneVal::Val(v) => (false, v),
                    };
                    e.set_reg(dst, v);
                    e.set_reg(ready, Value::Bool(r));
                    if m.sched_active() {
                        return Ok(FrameStep::Yield(YieldEv::Sched("taskpoll".to_string())));
                    }
                }
                Some(Pending::Par { join }) => {
                    e.bid = join;
                    e.ip = 0;
                }
                None => {}
            }
            continue;
        }
        if e.stop_bids.contains(&e.bid) {
            return Ok(FrameStep::Done(DoneVal::Val(Value::None)));
        }
        let need_load = !matches!(&e.cur, Some((bid, _)) if *bid == e.bid);
        if need_load {
            // Blocks are immutable once lowered; the Machine caches
            // one Rc per (function, block) for its whole lifetime, so
            // neither loop backedges nor repeated calls re-clone a
            // block's instruction list.
            match m.block_rc(&e.fn_rc, e.bid) {
                Some(rc) => {
                    e.cur = Some((e.bid, rc));
                    e.cur_dec = match &e.dec {
                        Some(d) => d.block(e.bid).map(|b| (e.bid, b)),
                        None => None,
                    };
                }
                None => {
                    return Err(RiftTrap::new(
                        "E199",
                        format!("missing block {}", e.bid),
                        &e.sym.clone(),
                    ))
                }
            }
        }
        let blk = e.cur.as_ref().unwrap().1.clone();
        if e.ip < blk.insts.len() {
            let ip_idx = e.ip;
            e.ip += 1;
            // Phase 2 decoded fast path: typed insts decoded once per
            // function. Disabled under sched/trace (the JSON path
            // below keeps exact yield semantics there); Slow decodes
            // fall through to the unchanged JSON exec_inst.
            if !m.sched_active() {
                let dec_blk = e
                    .cur_dec
                    .as_ref()
                    .filter(|(b, _)| *b == e.bid)
                    .map(|(_, rc)| rc.clone());
                if let Some(dec_blk) = dec_blk {
                    if let Some(dinst) = dec_blk.insts.get(ip_idx) {
                        match exec_decoded(m, e, dinst) {
                            Some(Ok(InstFlow::Next)) => continue,
                            Some(Ok(InstFlow::YieldAfter(ev))) => {
                                return Ok(FrameStep::Yield(ev))
                            }
                            Some(Ok(InstFlow::ChildPushed)) => {
                                return Ok(FrameStep::Continue)
                            }
                            Some(Ok(InstFlow::FrameDoneNone)) => {
                                return Ok(FrameStep::Done(DoneVal::Val(Value::None)))
                            }
                            Some(Ok(InstFlow::FrameDoneVal(v))) => {
                                return Ok(FrameStep::Done(DoneVal::Val(v)))
                            }
                            Some(Err(t)) => return Err(t),
                            None => {}
                        }
                    }
                }
            }
            // Borrow the inst from the frame-held block Rc (cloned
            // Rc, not the Json) so no per-inst clone is needed.
            let inst_ref = &blk.insts[ip_idx];
            // Borrow the op str out of the Json (istr cloned a String
            // per instruction on the hot path).
            let op: &str = match inst_ref.get("op") {
                Some(Json::Str(s)) => s,
                _ => "",
            };
            match exec_inst(m, e, inst_ref, &op, children)? {
                InstFlow::Next => {
                    if op != "parbegin" && m.sched_active() && SCHED_OPS.contains(&op) {
                        return Ok(FrameStep::Yield(YieldEv::Sched(sched_desc(inst_ref))));
                    }
                    continue;
                }
                InstFlow::YieldAfter(ev) => return Ok(FrameStep::Yield(ev)),
                InstFlow::ChildPushed => return Ok(FrameStep::Continue),
                InstFlow::FrameDoneNone => {
                    return Ok(FrameStep::Done(DoneVal::Val(Value::None)))
                }
                InstFlow::FrameDoneVal(v) => {
                    return Ok(FrameStep::Done(DoneVal::Val(v)))
                }
            }
        }
        // terminator: decoded fast path first (same handling,
        // pre-resolved targets), JSON below when sched/trace is on
        // or no decoded block is loaded.
        let dec_term = if m.sched_active() {
            None
        } else {
            e.cur_dec
                .as_ref()
                .filter(|(b, _)| *b == e.bid)
                .map(|(_, rc)| rc.term.clone())
        };
        match dec_term {
            Some(DecodedTerm::Ret(Some(id))) => {
                return Ok(FrameStep::Done(DoneVal::Val(e.reg(id))));
            }
            Some(DecodedTerm::Ret(None)) => {
                return Ok(FrameStep::Done(DoneVal::Val(Value::None)));
            }
            Some(DecodedTerm::Jump(to)) => {
                e.bid = to;
                e.ip = 0;
                continue;
            }
            Some(DecodedTerm::Branch {
                cond,
                then_bid,
                else_bid,
            }) => {
                let c = e.reg(cond);
                let taken = truthy(&c);
                e.bid = if taken { then_bid } else { else_bid };
                e.ip = 0;
                if m.ctx.blame {
                    let dir = if taken { "then" } else { "else" };
                    m.blame_rec(Json::Object(vec![
                        ("ev".to_string(), Json::Str("branch".to_string())),
                        ("sym".to_string(), Json::Str(e.sym.clone())),
                        ("val".to_string(), Json::Str(dir.to_string())),
                    ]));
                }
                continue;
            }
            Some(DecodedTerm::Bad(term)) => {
                return Err(RiftTrap::new(
                    "E199",
                    format!("bad terminator {}", py_str(&from_json_raw(&term))),
                    &e.sym.clone(),
                ));
            }
            None => {}
        }
        let term = &blk.term;
        let kind = match term {
            Json::Null => "ret".to_string(),
            Json::Object(pairs) if pairs.is_empty() => "ret".to_string(),
            _ => istr(term, "kind"),
        };
        match kind.as_str() {
            "ret" => {
                let v = match term.get("val") {
                    Some(Json::Int(i)) => e.reg(*i as i64),
                    _ => Value::None,
                };
                return Ok(FrameStep::Done(DoneVal::Val(v)));
            }
            "jump" => {
                e.bid = iint(term, "to");
                e.ip = 0;
            }
            "branch" => {
                let cond = e.reg(iint(term, "cond"));
                e.bid = if truthy(&cond) { iint(term, "then") } else { iint(term, "else") };
                e.ip = 0;
                if m.ctx.blame {
                    let dir = if truthy(&cond) { "then" } else { "else" };
                    m.blame_rec(Json::Object(vec![
                        ("ev".to_string(), Json::Str("branch".to_string())),
                        ("sym".to_string(), Json::Str(e.sym.clone())),
                        ("val".to_string(), Json::Str(dir.to_string())),
                    ]));
                }
            }
            _ => {
                return Err(RiftTrap::new(
                    "E199",
                    format!("bad terminator {}", py_str(&from_json_raw(term))),
                    &e.sym.clone(),
                ))
            }
        }
    }
}

fn exec_inst(
    m: &mut Machine,
    e: &mut ExecFrame,
    inst: &Json,
    op: &str,
    children: &mut Vec<Frame>,
) -> TResult<InstFlow> {
    let sym = e.sym.clone();
    let dst = iint(inst, "dst");
    match op {
        "fueltick" => {
            m.ctx.charge_fuel(iint_or(inst, "cost", 1) as i128, &sym)?;
        }
        "const" => {
            let raw = inst.get("val").cloned().unwrap_or(Json::Null);
            let v = const_value(&raw, &sym)?;
            e.set_reg(dst, v);
        }
        "load" => {
            let slot: &str = match inst.get("slot") {
                Some(Json::Str(s)) => s,
                _ => "",
            };
            let v = e.slot_get(slot);
            e.set_reg(dst, v);
        }
        "store" => {
            let slot: &str = match inst.get("slot") {
                Some(Json::Str(s)) => s,
                _ => "",
            };
            let v = e.opt_reg(inst, "src");
            if m.ctx.blame {
                let line = match inst.get("span") {
                    Some(Json::Array(a)) if a.len() > 2 => a[2].clone(),
                    _ => Json::Null,
                };
                let val = crate::val::str_head(&crate::val::py_repr(&v), 80);
                m.blame_rec(Json::Object(vec![
                    ("ev".to_string(), Json::Str("store".to_string())),
                    ("sym".to_string(), Json::Str(sym.clone())),
                    ("slot".to_string(), Json::Str(slot.to_string())),
                    ("val".to_string(), Json::Str(val)),
                    ("line".to_string(), line),
                ]));
            }
            e.slot_set(slot, v);
        }
        "alloc" | "reusealloc" => {
            m.ctx.charge_mem(iint_or(inst, "size", 32) as i128, &sym)?;
            e.set_reg(dst, Value::None);
        }
        "dup" | "contractcheck" => {}
        "snapcopy" => {
            let v = e.opt_reg(inst, "src");
            e.set_reg(dst, shallow(&v));
        }
        "drop" => {
            if let Some(Json::Int(v)) = inst.get("val") {
                let v = *v as i64;
                if let Some(sz) = usize::try_from(v)
                    .ok()
                    .and_then(|i| e.sizes.get(i).copied())
                    .flatten()
                {
                    if !e.freed.contains(&v) {
                        e.freed.push(v);
                        m.ctx.free_mem(sz as i128);
                    }
                }
            }
        }
        "listlit" => {
            let elems = i64s(inst, "elems");
            let items: Vec<Value> = elems.iter().map(|id| e.reg(*id)).collect();
            e.set_reg(dst, Value::list_new(items));
        }
        "dictlit" => {
            let mut pairs: Vec<(Value, Value)> = Vec::new();
            for p in iarr(inst, "pairs") {
                if let Json::Array(ab) = &p {
                    if ab.len() == 2 {
                        let kid = match &ab[0] {
                            Json::Int(i) => *i as i64,
                            _ => 0,
                        };
                        let vid = match &ab[1] {
                            Json::Int(i) => *i as i64,
                            _ => 0,
                        };
                        let key = e.reg(kid);
                        dset(&mut pairs, crate::val::freeze_key(&key), e.reg(vid));
                    }
                }
            }
            e.set_reg(dst, Value::dict_from_pairs(pairs));
        }
        "structlit" => {
            let mut pairs: Vec<(Value, Value)> =
                vec![(Value::Str("__type__".to_string()), Value::Str(istr(inst, "type")))];
            for f in iarr(inst, "fields") {
                if let Json::Array(ab) = &f {
                    if ab.len() == 2 {
                        let fname = match &ab[0] {
                            Json::Str(s) => s.clone(),
                            _ => String::new(),
                        };
                        let fid = match &ab[1] {
                            Json::Int(i) => *i as i64,
                            _ => 0,
                        };
                        pairs.push((Value::Str(fname), e.reg(fid)));
                    }
                }
            }
            e.set_reg(dst, Value::dict_from_pairs(pairs));
        }
        "indexget" => {
            let arr = e.reg(iint(inst, "arr"));
            let idx = e.reg(iint(inst, "idx"));
            let elided = ibool(inst, "elided");
            let v = m.index_get(&arr, &idx, elided, &sym)?;
            e.set_reg(dst, v);
        }
        "indexset" => {
            let arr = e.reg(iint(inst, "arr"));
            let idx = e.reg(iint(inst, "idx"));
            let val = e.opt_reg(inst, "val");
            index_set(&arr, &idx, val).map_err(|msg| {
                RiftTrap::new("E150", format!("index set failed: {}", msg), &sym)
            })?;
        }
        "fieldget" => {
            let obj = e.reg(iint(inst, "obj"));
            let f = istr(inst, "field");
            match dget_str(&obj, &f) {
                Some(v) => e.set_reg(dst, v),
                None => {
                    return Err(RiftTrap::new(
                        "E151",
                        format!("no field '{}' on {}", f, str_head(&fmt_value(&obj), 60)),
                        &sym,
                    ))
                }
            }
        }
        "fieldset" => {
            let obj = e.reg(iint(inst, "obj"));
            let f = istr(inst, "field");
            if matches!(obj, Value::Dict(_)) {
                let v = e.opt_reg(inst, "val");
                dset_str(&obj, &f, v);
            } else {
                return Err(RiftTrap::new(
                    "E151",
                    format!("field set on non-struct {}", str_head(&fmt_value(&obj), 60)),
                    &sym,
                ));
            }
        }
        "len" => {
            let obj = e.opt_reg(inst, "obj");
            match py_len(&obj) {
                Ok(n) => e.set_reg(dst, Value::Int(n)),
                Err(msg) => return Err(RiftTrap::new("E153", msg, &sym)),
            }
        }
        "binop" => {
            let bop: &str = match inst.get("bin") {
                Some(Json::Str(s)) => s,
                _ => "",
            };
            let a = e.reg(iint(inst, "a"));
            let b = e.reg(iint(inst, "b"));
            let v = m.binop(bop, &a, &b, &sym)?;
            e.set_reg(dst, v);
        }
        "unop" => {
            let v = e.reg(iint(inst, "a"));
            if istr(inst, "un") == "!" {
                e.set_reg(dst, Value::Bool(!truthy(&v)));
            } else {
                match &v {
                    Value::Int(i) => {
                        if *i == I64_MIN {
                            return Err(RiftTrap::new("E152", "integer overflow".to_string(), &sym));
                        }
                        e.set_reg(dst, Value::Int(-i));
                    }
                    Value::Float(f) => e.set_reg(dst, Value::Float(-f)),
                    Value::Bool(b) => e.set_reg(dst, Value::Int(if *b { -1 } else { 0 })),
                    _ => {
                        return Err(RiftTrap::new(
                            "E153",
                            format!("bad operand type for unary -: '{}'", crate::val::py_type_name(&v)),
                            &sym,
                        ))
                    }
                }
            }
        }
        "range" => {
            let lo_v = e.reg(iint(inst, "lo"));
            let hi_v = e.reg(iint(inst, "hi"));
            let lo = py_int(&lo_v).map_err(|x| RiftTrap::new("E152", x, &sym))?;
            let hi = py_int(&hi_v).map_err(|x| RiftTrap::new("E152", x, &sym))?;
            m.ctx.charge_mem(64, &sym)?;
            let end = if ibool(inst, "incl") { hi + 1 } else { hi };
            e.set_reg(dst, Value::Range(lo, end));
        }
        "resultunwrap" => {
            let v = e.opt_reg(inst, "src");
            match crate::val::as_result(&v) {
                Some((true, payload)) => {
                    e.set_reg(dst, payload);
                }
                Some((false, _)) => {
                    return Ok(InstFlow::FrameDoneVal(v));
                }
                None => {
                    e.set_reg(dst, v);
                }
            }
        }
        "optprop" => {
            let v = e.opt_reg(inst, "src");
            if v.is_none() {
                return Ok(InstFlow::FrameDoneNone);
            }
            e.set_reg(dst, v);
        }
        "forceunwrap" => {
            let v = e.opt_reg(inst, "src");
            if v.is_none() {
                return Err(RiftTrap::new("E150", "force-unwrap (!) of None".to_string(), &sym));
            }
            e.set_reg(dst, v);
        }
        "assert" => {
            let c = e.reg(iint(inst, "cond"));
            if !truthy(&c) {
                let b = e.bindings_json();
                return Err(RiftTrap::with_detail(
                    "E170",
                    "assertion failed".to_string(),
                    &sym,
                    vec![("bindings".to_string(), b)],
                ));
            }
        }
        "mockbegin" => {
            let src = e.opt_reg(inst, "src");
            let cap = iopt_str(inst, "cap").filter(|s| !s.is_empty()).unwrap_or_else(|| "FS".to_string());
            let mapping = if matches!(src, Value::Dict(_)) { src } else { Value::dict_new() };
            let handler = MockHandler::new(&cap, &mapping);
            m.ctx.push_mock(&cap, handler);
        }
        "mockend" => {
            let cap = iopt_str(inst, "cap").filter(|s| !s.is_empty()).unwrap_or_else(|| "FS".to_string());
            m.ctx.pop_mock(&cap);
        }
        "refine" => {
            let v = e.opt_reg(inst, "src");
            refine_check(inst, &v, &sym)?;
        }
        "closure" => {
            let mut caps: Vec<(String, Value)> = Vec::new();
            if let Some(Json::Object(pairs)) = inst.get("captures") {
                for (slot, vid) in pairs {
                    let id = match vid {
                        Json::Int(i) => *i as i64,
                        _ => 0,
                    };
                    caps.push((slot.clone(), e.reg(id)));
                }
            }
            e.set_reg(
                dst,
                Value::Closure {
                    func: istr(inst, "fn"),
                    captures: Rc::new(RefCell::new(caps)),
                },
            );
        }
        "call" => {
            let callee = istr(inst, "callee");
            if m.ctx.blame {
                let line = match inst.get("span") {
                    Some(Json::Array(a)) if a.len() > 2 => a[2].clone(),
                    _ => Json::Null,
                };
                m.blame_rec(Json::Object(vec![
                    ("ev".to_string(), Json::Str("call".to_string())),
                    ("sym".to_string(), Json::Str(sym.clone())),
                    ("callee".to_string(), Json::Str(callee.clone())),
                    ("line".to_string(), line),
                ]));
            }
            let args_v: Vec<Value> = i64s(inst, "args").iter().map(|id| e.reg(*id)).collect();
            let typeargs: Vec<String> = iarr(inst, "typeargs")
                .iter()
                .filter_map(|v| match v {
                    Json::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            let propagate = ibool(inst, "propagate");
            let presult = ibool(inst, "presult");
            e.pending = Some(Pending::Call {
                dst,
                propagate,
                presult,
                caller_sym: sym.clone(),
                desc: format!("call:{}", callee),
            });
            // resolution mirrors _call_gen
            if let Some(f) = m.fns.get(&callee).cloned() {
                let frame = m.make_checked_frame(&f, &callee, args_v, &sym, false);
                children.push(frame);
                return Ok(InstFlow::ChildPushed);
            }
            if let Some(rest) = callee.strip_prefix("std::") {
                let rest = rest.to_string();
                return finish_builtin_call(m, e, &rest, &args_v, &typeargs, &sym, propagate, presult, dst);
            }
            if !callee.is_empty() {
                let short = callee.rsplit('.').next().unwrap_or(&callee).to_string();
                if let Some(q) = m.fn_by_short(&short) {
                    if let Some(f) = m.fns.get(&q).cloned() {
                        let frame = m.make_checked_frame(&f, &q, args_v, &sym, false);
                        children.push(frame);
                        return Ok(InstFlow::ChildPushed);
                    }
                }
            }
            return finish_builtin_call(m, e, &callee, &args_v, &typeargs, &sym, propagate, presult, dst);
        }
        "callval" => {
            let fv = e.opt_reg(inst, "fn");
            let args_v: Vec<Value> = i64s(inst, "args").iter().map(|id| e.reg(*id)).collect();
            let propagate = ibool(inst, "propagate");
            let presult = ibool(inst, "presult");
            e.pending = Some(Pending::CallVal {
                dst,
                propagate,
                presult,
                desc: "callval".to_string(),
            });
            children.push(Frame::CallValue(Box::new(CallValueFrame {
                fv,
                args: args_v,
                sym: sym.clone(),
                propagate,
                presult,
                sync: false,
                started: false,
                child: None,
            })));
            return Ok(InstFlow::ChildPushed);
        }
        "mutexnew" => {
            let v = e.opt_reg(inst, "val");
            let level = iint_or(inst, "level", 0);
            let d = Value::dict_from_strs(vec![
                ("__type__".to_string(), Value::Str("Mutex".to_string())),
                ("value".to_string(), v),
                ("locked".to_string(), Value::Bool(false)),
                ("level".to_string(), Value::Int(level as i128)),
            ]);
            e.set_reg(dst, d);
        }
        "lock" => {
            let obj = e.reg(iint(inst, "obj"));
            if !is_mutex_dict(&obj) {
                return Err(RiftTrap::new("E166", "lock of non-mutex value".to_string(), &sym));
            }
            if m.sched_active() {
                let locked = matches!(dget_str(&obj, "locked"), Some(Value::Bool(true)));
                let owner = dget_str(&obj, "owner");
                let owner_is_me = match (&owner, m.cur_task) {
                    (Some(Value::Int(i)), Some(t)) => *i as i64 == t,
                    (None, None) => true,
                    (Some(Value::None), None) => true,
                    _ => false,
                };
                if locked && !owner_is_me {
                    e.ip -= 1; // re-execute on resume (Python while-loop)
                    let id = match &obj {
                        Value::Dict(rc) => Rc::as_ptr(rc) as u64,
                        _ => 0,
                    };
                    return Ok(InstFlow::YieldAfter(YieldEv::Wait(id)));
                }
            }
            // (handled above; fallthrough for active-acquire or inactive)
            if matches!(dget_str(&obj, "locked"), Some(Value::Bool(true))) {
                let level = dget_str(&obj, "level").unwrap_or(Value::Int(0));
                return Err(RiftTrap::with_detail(
                    "E166",
                    "mutex already locked (deadlock)".to_string(),
                    &sym,
                    vec![("level".to_string(), to_json(&level))],
                ));
            }
            dset_str(&obj, "locked", Value::Bool(true));
            dset_str(
                &obj,
                "owner",
                m.cur_task.map(|t| Value::Int(t as i128)).unwrap_or(Value::None),
            );
            e.set_reg(dst, Value::None);
        }
        "unlock" => {
            let obj = e.reg(iint(inst, "obj"));
            if !is_mutex_dict(&obj) {
                return Err(RiftTrap::new("E166", "unlock of non-mutex value".to_string(), &sym));
            }
            if !matches!(dget_str(&obj, "locked"), Some(Value::Bool(true))) {
                let level = dget_str(&obj, "level").unwrap_or(Value::Int(0));
                return Err(RiftTrap::with_detail(
                    "E166",
                    "unlock of unlocked mutex".to_string(),
                    &sym,
                    vec![("level".to_string(), to_json(&level))],
                ));
            }
            dset_str(&obj, "locked", Value::Bool(false));
            dset_str(&obj, "owner", Value::None);
            e.set_reg(dst, Value::None);
        }
        "tasknew" => {
            let mut slots: Vec<(Value, Value)> = Vec::new();
            let names = iarr(inst, "slots");
            let arg_ids = i64s(inst, "args");
            for (nm, a) in names.iter().zip(arg_ids.iter()) {
                let name = match nm {
                    Json::Str(s) => s.clone(),
                    _ => String::new(),
                };
                dset(&mut slots, Value::Str(name), e.reg(*a));
            }
            let state_slot = iopt_str(inst, "state_slot")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "__tstate".to_string());
            let t = Value::dict_from_strs(vec![
                ("__type__".to_string(), Value::Str("Task".to_string())),
                ("poller".to_string(), Value::Str(istr(inst, "poller"))),
                ("slots".to_string(), Value::dict_from_pairs(slots.clone())),
                ("state".to_string(), Value::Int(0)),
                ("done".to_string(), Value::Bool(false)),
                ("running".to_string(), Value::Bool(false)),
                ("result".to_string(), Value::None),
                ("waiting".to_string(), Value::None),
                ("state_slot".to_string(), Value::Str(state_slot.clone())),
            ]);
            let slots_rc = match dget_str(&t, "slots") {
                Some(Value::Dict(rc)) => rc,
                _ => unreachable!(),
            };
            let task_slot_key = match inst.get("task_slot") {
                Some(Json::Str(s)) => Value::Str(s.clone()),
                _ => Value::None,
            };
            dset(&mut slots_rc.borrow_mut(), task_slot_key, t.clone());
            dset(
                &mut slots_rc.borrow_mut(),
                Value::Str(state_slot),
                Value::Int(0),
            );
            e.set_reg(dst, t);
        }
        "taskpoll" => {
            let obj = e.reg(iint(inst, "obj"));
            e.pending = Some(Pending::Poll {
                dst,
                ready: iint(inst, "ready"),
            });
            children.push(Frame::Poll(Box::new(PollFrame {
                task: obj,
                sym: sym.clone(),
                running: false,
                child: None,
            })));
            return Ok(InstFlow::ChildPushed);
        }
        "taskawait" => {
            let obj = e.reg(iint(inst, "obj"));
            e.pending = Some(Pending::Await { dst });
            children.push(Frame::Await(Box::new(AwaitFrame {
                task: obj,
                sym: sym.clone(),
                stage: AwaitStage::PollSelf,
                child: None,
            })));
            return Ok(InstFlow::ChildPushed);
        }
        "taskcheck" => {
            let inn = e.reg(iint(inst, "obj"));
            let out = e.reg(iint(inst, "task"));
            if is_task_dict(&inn) && matches!(dget_str(&inn, "done"), Some(Value::Bool(true))) {
                let r = dget_str(&inn, "result").unwrap_or(Value::None);
                e.set_reg(dst, r);
                e.set_reg(iint(inst, "ready"), Value::Bool(true));
            } else {
                if is_task_dict(&out) {
                    dset_str(&out, "waiting", inn.clone());
                }
                e.set_reg(dst, Value::None);
                e.set_reg(iint(inst, "ready"), Value::Bool(false));
            }
        }
        "taskdone" => {
            let t = e.reg(iint(inst, "obj"));
            if is_task_dict(&t) {
                let v = e.opt_reg(inst, "src");
                dset_str(&t, "done", Value::Bool(true));
                dset_str(&t, "result", v);
                dset_str(&t, "waiting", Value::None);
            }
        }
        "taskget" => {
            let t = e.reg(iint(inst, "obj"));
            let name = istr(inst, "name");
            let v = match dget_str(&t, "slots") {
                Some(Value::Dict(rc)) => {
                    dget(&rc.borrow(), &Value::Str(name)).unwrap_or(Value::None)
                }
                _ => Value::None,
            };
            e.set_reg(dst, v);
        }
        "taskset" => {
            let t = e.reg(iint(inst, "obj"));
            let name = istr(inst, "name");
            if let Some(Value::Dict(rc)) = dget_str(&t, "slots") {
                let v = e.opt_reg(inst, "src");
                dset(&mut rc.borrow_mut(), Value::Str(name), v);
            }
        }
        "parbegin" => {
            if m.sched_active() {
                let join = iint(inst, "join");
                let frame = make_sched_par(m, e, inst);
                e.pending = Some(Pending::Par { join });
                children.push(frame);
                return Ok(InstFlow::ChildPushed);
            }
        }
        "parjoin" => {
            let names: Vec<Value> = iarr(inst, "slots")
                .iter()
                .map(|s| match s {
                    Json::Str(x) => e.slot_get(x),
                    _ => Value::None,
                })
                .collect();
            e.set_reg(dst, Value::list_new(names));
        }
        "method" => {
            let obj = e.reg(iint(inst, "obj"));
            let method = istr(inst, "method");
            let args_v: Vec<Value> = i64s(inst, "args").iter().map(|id| e.reg(*id)).collect();
            let v = m.method(&obj, &method, &args_v, &sym)?;
            e.set_reg(dst, v);
        }
        other => {
            return Err(RiftTrap::new(
                "E199",
                format!("unknown RIR op '{}'", other),
                &sym,
            ))
        }
    }
    Ok(InstFlow::Next)
}

impl InstFlow {
    fn with_wait(self, _id: u64) -> InstFlow {
        // Placeholder replaced below via dedicated variant handling:
        self
    }
}

fn finish_builtin_call(
    m: &mut Machine,
    e: &mut ExecFrame,
    name: &str,
    args_v: &[Value],
    typeargs: &[String],
    sym: &str,
    propagate: bool,
    presult: bool,
    dst: i64,
) -> TResult<InstFlow> {
    match m.call_builtin(name, args_v, typeargs, sym) {
        Ok(v) => {
            e.pending = None;
            e.set_reg(dst, v);
            // sched yield is emitted by the generic post-inst check
            // in exec_step via InstFlow::Next (op == "call").
            Ok(InstFlow::Next)
        }
        Err(mut t) => {
            if t.sym.is_empty() {
                t.sym = sym.to_string();
            }
            if presult && t.fallible {
                e.pending = None;
                e.set_reg(dst, crate::val::result_err_value(&t.code, &t.msg));
                return Ok(InstFlow::Next);
            }
            if propagate && t.fallible {
                e.pending = None;
                return Ok(InstFlow::FrameDoneNone);
            }
            Err(t)
        }
    }
}

fn make_sched_par(m: &Machine, e: &ExecFrame, inst: &Json) -> Frame {
    let tasks = iarr(inst, "tasks");
    let join = iint(inst, "join");
    let entries: Vec<i64> = tasks
        .iter()
        .map(|t| match t.get("entry") {
            Some(Json::Int(i)) => *i as i64,
            _ => 0,
        })
        .collect();
    let mut branches: Vec<Vec<Frame>> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let stop = if i + 1 < entries.len() { entries[i + 1] } else { join };
        branches.push(vec![Frame::Exec(Box::new(ExecFrame {
            fn_rc: e.fn_rc.clone(),
            sym: e.sym.clone(),
            regs: e.regs.clone(),
            slots: e.slots.clone(),
            bid: *entry,
            ip: 0,
            cur: None,
            // Sched-par branches run under sched mode, where the
            // decoded fast path is disabled anyway (see exec_step).
            dec: None,
            cur_dec: None,
            stop_bids: vec![stop],
            // m is a shared &Machine here; cold sched path, so
            // recompute sizes directly instead of via the cache.
            sizes: sizes_map(&e.fn_rc),
            freed: Vec::new(),
            owe: 0,
            pending: None,
            child: None,
        }))]);
    }
    let _ = m;
    let n = branches.len();
    Frame::SchedPar(Box::new(SchedParFrame {
        sym: e.sym.clone(),
        branches,
        unfinished: vec![true; n],
        blocked: HashMap::new(),
        last_ev: HashMap::new(),
        step: 0,
    }))
}

fn const_value(raw: &Json, sym: &str) -> TResult<Value> {
    if let Json::Array(items) = raw {
        if items.len() == 2 {
            if let (Json::Str(tag), Json::Str(name)) = (&items[0], &items[1]) {
                if tag == "__enum__" {
                    return Ok(Value::Enum(name.clone()));
                }
            }
        }
    }
    if let Json::Int(i) = raw {
        if *i < I64_MIN || *i > I64_MAX {
            return Err(RiftTrap::with_detail(
                "E152",
                "integer overflow".to_string(),
                sym,
                vec![("value".to_string(), Json::Int(*i))],
            ));
        }
    }
    Ok(from_json_raw(raw))
}

fn index_set(arr: &Value, idx: &Value, val: Value) -> Result<(), String> {
    match arr {
        Value::List(rc) => {
            let i = match idx {
                Value::Int(i) => *i,
                Value::Bool(b) => *b as i128,
                _ => {
                    return Err(format!(
                        "list indices must be integers or slices, not {}",
                        crate::val::py_type_name(idx)
                    ))
                }
            };
            let mut items = rc.borrow_mut();
            let n = items.len() as i128;
            let j = if i < 0 { i + n } else { i };
            if j < 0 || j >= n {
                return Err("list assignment index out of range".to_string());
            }
            items[j as usize] = val;
            Ok(())
        }
        Value::Dict(_) => {
            if let Value::Dict(rc) = arr {
                dset(&mut rc.borrow_mut(), crate::val::freeze_key(idx), val);
            }
            Ok(())
        }
        other => Err(format!(
            "'{}' object does not support item assignment",
            crate::val::py_type_name(other)
        )),
    }
}

fn refine_check(inst: &Json, v: &Value, sym: &str) -> TResult<()> {
    let name = match inst.get("name") {
        Some(Json::Str(s)) => s.clone(),
        _ => "None".to_string(),
    };
    let lo = inst.get("lo").filter(|j| !matches!(j, Json::Null));
    let hi = inst.get("hi").filter(|j| !matches!(j, Json::Null));
    let is_num = matches!(v, Value::Int(_) | Value::Float(_));
    if lo.is_some() && is_num {
        let below = json_num_cmp(v, lo.unwrap()) == Some(std::cmp::Ordering::Less);
        let above = hi.map(|h| json_num_cmp(v, h) == Some(std::cmp::Ordering::Greater)).unwrap_or(false);
        if below || above {
            let lo_j = lo.unwrap().clone();
            let hi_j = hi.cloned().unwrap_or(Json::Null);
            return Err(RiftTrap::with_detail(
                "E112",
                format!(
                    "refined type '{}' violated at runtime: {} outside {}..={}",
                    name,
                    py_str(v),
                    json_num_str(&lo_j),
                    json_num_str(&hi_j)
                ),
                sym,
                vec![
                    ("value".to_string(), to_json(v)),
                    ("lo".to_string(), lo_j),
                    ("hi".to_string(), hi_j),
                ],
            ));
        }
    }
    let min_len = match inst.get("min_len") {
        Some(Json::Int(i)) => *i,
        _ => 0,
    };
    if min_len > 0 {
        let len = match v {
            Value::Str(s) => Some(s.chars().count() as i128),
            Value::List(rc) => Some(rc.borrow().len() as i128),
            Value::Bytes(b) => Some(b.len() as i128),
            _ => None,
        };
        if let Some(l) = len {
            if l < min_len {
                return Err(RiftTrap::with_detail(
                    "E112",
                    format!("refined type '{}' violated: len {} < {}", name, l, min_len),
                    sym,
                    vec![("len".to_string(), Json::Int(l))],
                ));
            }
        }
    }
    Ok(())
}

fn json_num_cmp(v: &Value, j: &Json) -> Option<std::cmp::Ordering> {
    fn as_f(v: &Value) -> Option<f64> {
        match v {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }
    let jf = match j {
        Json::Int(i) => *i as f64,
        Json::Float(f) => *f,
        _ => return None,
    };
    match (v, j) {
        (Value::Int(i), Json::Int(j)) => Some(i.cmp(j)),
        _ => as_f(v)?.partial_cmp(&jf),
    }
}

fn json_num_str(j: &Json) -> String {
    match j {
        Json::Int(i) => format!("{}", i),
        Json::Float(f) => rift_core::json::py_float_repr(*f),
        Json::Null => "None".to_string(),
        _ => "None".to_string(),
    }
}

// ------------------------------------------------------------- helpers
impl<'a> Machine<'a> {
    pub fn binop(&self, op: &str, a: &Value, b: &Value, sym: &str) -> TResult<Value> {
        if let (Value::Int(x), Value::Int(y)) = (a, b) {
            let (x, y) = (*x, *y);
            match op {
                "+" | "-" | "*" => {
                    let r = match op {
                        "+" => x.wrapping_add(y),
                        "-" => x.wrapping_sub(y),
                        _ => x.wrapping_mul(y),
                    };
                    if r < I64_MIN || r > I64_MAX {
                        return Err(RiftTrap::with_detail(
                            "E152",
                            "integer overflow".to_string(),
                            sym,
                            vec![("op".to_string(), Json::Str(op.to_string()))],
                        ));
                    }
                    return Ok(Value::Int(r));
                }
                "/" => {
                    if y == 0 {
                        return Err(RiftTrap::new("E152", "division by zero".to_string(), sym));
                    }
                    if x == I64_MIN && y == -1 {
                        return Err(RiftTrap::new("E152", "integer overflow".to_string(), sym));
                    }
                    return Ok(Value::Int(x / y));
                }
                "%" => {
                    if y == 0 {
                        return Err(RiftTrap::new("E152", "division by zero".to_string(), sym));
                    }
                    return Ok(Value::Int(x - (x / y) * y));
                }
                "&" => return Ok(Value::Int(x & y)),
                "^" => return Ok(Value::Int(x ^ y)),
                _ => {}
            }
        }
        let bad = |e: String| RiftTrap::new("E153", format!("bad operands for '{}': {}", op, e), sym);
        match op {
            "+" => crate::val::py_add(a, b).map_err(bad),
            "-" => crate::val::py_sub(a, b).map_err(bad),
            "*" => crate::val::py_mul(a, b).map_err(bad),
            "/" => {
                let zero = match b {
                    Value::Int(0) => true,
                    Value::Float(f) => *f == 0.0,
                    Value::Bool(false) => true,
                    _ => false,
                };
                if zero {
                    return Err(RiftTrap::new("E152", "division by zero".to_string(), sym));
                }
                crate::val::py_truediv(a, b).map_err(bad)
            }
            "%" => crate::val::py_mod(a, b).map_err(bad),
            "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                crate::val::py_compare_op(op, a, b).map_err(bad)
            }
            "and" => Ok(Value::Bool(truthy(a) && truthy(b))),
            "or" => Ok(Value::Bool(truthy(a) || truthy(b))),
            "&" => crate::val::py_bitand(a, b).map_err(bad),
            "^" => crate::val::py_bitxor(a, b).map_err(bad),
            _ => Err(RiftTrap::new("E199", format!("unknown binop '{}'", op), sym)),
        }
    }

    fn index_get(&self, arr: &Value, idx: &Value, elided: bool, sym: &str) -> TResult<Value> {
        if let Value::Dict(rc) = arr {
            let fidx = crate::val::freeze_key(idx);
            let found = rc
                .borrow()
                .iter()
                .find(|(k, _)| crate::val::py_eq(k, &fidx))
                .map(|(_, v)| v.clone());
            return match found {
                Some(v) => Ok(v),
                None => {
                    if elided {
                        Ok(Value::None)
                    } else {
                        Err(RiftTrap::new(
                            "E150",
                            format!(
                                "key not found: {}",
                                crate::val::py_repr(idx)
                            ),
                            sym,
                        ))
                    }
                }
            };
        }
        let i = match py_int(idx) {
            Ok(i) => i,
            Err(_) => {
                return Err(RiftTrap::new(
                    "E150",
                    format!("index is not an integer: {}", rift_core::json::py_str_repr(&fmt_value(idx))),
                    sym,
                ))
            }
        };
        let is_seq = matches!(arr, Value::List(_) | Value::Str(_) | Value::Bytes(_) | Value::Range(_, _));
        if is_seq {
            let len = py_len(arr).unwrap_or(0);
            let oob = |i: i128| {
                RiftTrap::with_detail(
                    "E150",
                    format!("index out of bounds: {} (len {})", i, len),
                    sym,
                    vec![
                        ("index".to_string(), Json::Int(i)),
                        ("len".to_string(), Json::Int(len)),
                    ],
                )
            };
            if !elided && !(0 <= i && i < len) {
                return Err(oob(i));
            }
            let j = if i < 0 { i + len } else { i };
            if j < 0 || j >= len {
                return Err(oob(i));
            }
            return Ok(crate::val::py_index(arr, &Value::Int(j))
                .map_err(|_| oob(i))?);
        }
        Err(RiftTrap::new(
            "E150",
            format!("cannot index {}", str_head(&fmt_value(arr), 60)),
            sym,
        ))
    }

    pub fn method(
        &mut self,
        obj: &Value,
        method: &str,
        args: &[Value],
        sym: &str,
    ) -> TResult<Value> {
        let e153 = |msg: String| RiftTrap::new("E153", msg, sym);
        match method {
            "len" => match py_len(obj) {
                Ok(n) => Ok(Value::Int(n)),
                Err(_) => Err(e153(format!("len() on {}", str_head(&fmt_value(obj), 40)))),
            },
            "push" | "append" => {
                if let Value::List(rc) = obj {
                    rc.borrow_mut().push(args.first().cloned().unwrap_or(Value::None));
                    Ok(Value::None)
                } else {
                    Err(e153("push on non-list".to_string()))
                }
            }
            "pop" => match obj {
                Value::List(rc) => {
                    let mut items = rc.borrow_mut();
                    Ok(items.pop().unwrap_or(Value::None))
                }
                Value::Str(s) => {
                    if s.is_empty() {
                        Ok(Value::None)
                    } else {
                        Ok(Value::Str(s.chars().last().unwrap().to_string()))
                    }
                }
                _ => Err(e153("pop on non-list".to_string())),
            },
            "slice" => {
                if matches!(obj, Value::List(_) | Value::Str(_)) {
                    let n = py_len(obj).unwrap_or(0);
                    let lo_raw = if !args.is_empty() {
                        py_int(&args[0]).map_err(|e| RiftTrap::new("E153", e, sym))?
                    } else {
                        0
                    };
                    let hi_raw = if args.len() > 1 {
                        py_int(&args[1]).map_err(|e| RiftTrap::new("E153", e, sym))?
                    } else {
                        n
                    };
                    let lo = lo_raw.clamp(0, n) as usize;
                    let hi = hi_raw.clamp(0, n) as usize;
                    if hi <= lo {
                        return Ok(match obj {
                            Value::List(_) => Value::list_new(Vec::new()),
                            _ => Value::Str(String::new()),
                        });
                    }
                    match obj {
                        Value::List(rc) => {
                            let items = rc.borrow();
                            Ok(Value::list_new(items[lo..hi].to_vec()))
                        }
                        Value::Str(s) => {
                            let part: String = s.chars().skip(lo).take(hi - lo).collect();
                            Ok(Value::Str(part))
                        }
                        _ => unreachable!(),
                    }
                } else {
                    Err(e153("slice on non-collection".to_string()))
                }
            }
            "filter" => {
                let pred = args.first().cloned().unwrap_or(Value::None);
                let elems = py_iter(obj).map_err(|e| RiftTrap::new("E153", e, sym))?;
                let mut out = Vec::new();
                for x in elems {
                    if truthy(&self.call_value_sync(&pred, vec![x.clone()], sym)?) {
                        out.push(x);
                    }
                }
                Ok(Value::list_new(out))
            }
            "map" => {
                let f = args.first().cloned().unwrap_or(Value::None);
                let elems = py_iter(obj).map_err(|e| RiftTrap::new("E153", e, sym))?;
                let mut out = Vec::new();
                for x in elems {
                    out.push(self.call_value_sync(&f, vec![x], sym)?);
                }
                Ok(Value::list_new(out))
            }
            "sum" => {
                let elems = py_iter(obj).map_err(|e| RiftTrap::new("E153", e, sym))?;
                let mut total = Value::Int(0);
                for x in &elems {
                    total = self.binop("+", &total, x, sym)?;
                }
                Ok(total)
            }
            "iter" => {
                let elems = py_iter(obj).map_err(|e| RiftTrap::new("E153", e, sym))?;
                Ok(Value::list_new(elems))
            }
            "insert" => {
                if let Value::Dict(rc) = obj {
                    let key = crate::val::freeze_key(&args.first().cloned().unwrap_or(Value::None));
                    let val = if args.len() > 1 {
                        args[1].clone()
                    } else {
                        Value::Bool(true)
                    };
                    let existed = rc.borrow().iter().any(|(k, _)| crate::val::py_eq(k, &key));
                    dset(&mut rc.borrow_mut(), key, val);
                    Ok(Value::Bool(!existed))
                } else {
                    Err(e153("insert on non-dict".to_string()))
                }
            }
            "add" => {
                if let Value::Dict(rc) = obj {
                    if let Some(a0) = args.first() {
                        dset(&mut rc.borrow_mut(), crate::val::freeze_key(a0), Value::Bool(true));
                    }
                    Ok(Value::None)
                } else {
                    Err(e153("add on non-dict".to_string()))
                }
            }
            "remove" => {
                if let Value::Dict(rc) = obj {
                    let key = crate::val::freeze_key(&args.first().cloned().unwrap_or(Value::None));
                    let mut b = rc.borrow_mut();
                    let before = b.len();
                    b.retain(|(k, _)| !crate::val::py_eq(k, &key));
                    Ok(Value::Bool(b.len() != before))
                } else {
                    Err(e153("remove on non-dict".to_string()))
                }
            }
            "is_ok" => {
                match crate::val::as_result(obj) {
                    Some((true, _)) => Ok(Value::Bool(true)),
                    Some((false, _)) => Ok(Value::Bool(false)),
                    None => Err(e153("is_ok on non-Result".to_string())),
                }
            }
            "is_err" => {
                match crate::val::as_result(obj) {
                    Some((true, _)) => Ok(Value::Bool(false)),
                    Some((false, _)) => Ok(Value::Bool(true)),
                    None => Err(e153("is_err on non-Result".to_string())),
                }
            }
            "unwrap_or" => {
                let dflt = args.first().cloned().unwrap_or(Value::None);
                match crate::val::as_result(obj) {
                    Some((true, v)) => Ok(v),
                    Some((false, _)) => Ok(dflt),
                    None => Err(e153("unwrap_or on non-Result".to_string())),
                }
            }
            "contains" => {
                if args.is_empty() {
                    Ok(Value::Bool(false))
                } else if let Value::Dict(rc) = obj {
                    let fk = crate::val::freeze_key(&args[0]);
                    Ok(Value::Bool(
                        rc.borrow().iter().any(|(k, _)| crate::val::py_eq(k, &fk)),
                    ))
                } else {
                    py_contains(obj, &args[0])
                        .map(Value::Bool)
                        .map_err(|e| RiftTrap::new("E153", e, sym))
                }
            }
            "keys" => {
                if let Value::Dict(rc) = obj {
                    Ok(Value::list_new(
                        rc.borrow()
                            .iter()
                            .map(|(k, _)| {
                                if crate::val::is_frozen_key(k) {
                                    crate::val::thaw_key(k)
                                } else {
                                    k.clone()
                                }
                            })
                            .collect(),
                    ))
                } else {
                    Ok(Value::list_new(Vec::new()))
                }
            }
            "values" => {
                if let Value::Dict(rc) = obj {
                    Ok(Value::list_new(
                        rc.borrow().iter().map(|(_, v)| v.clone()).collect(),
                    ))
                } else {
                    Ok(Value::list_new(Vec::new()))
                }
            }
            "get" => {
                if is_mutex_dict(obj) && args.is_empty() {
                    return Ok(dget_str(obj, "value").unwrap_or(Value::None));
                }
                if let Value::Dict(rc) = obj {
                    if args.is_empty() {
                        Ok(Value::None)
                    } else {
                        let fk = crate::val::freeze_key(&args[0]);
                        let dflt = args.get(1).cloned().unwrap_or(Value::None);
                        Ok(dget(&rc.borrow(), &fk).unwrap_or(dflt))
                    }
                } else {
                    Ok(Value::None)
                }
            }
            "set" if is_mutex_dict(obj) => {
                dset_str(obj, "value", args.first().cloned().unwrap_or(Value::None));
                Ok(Value::None)
            }
            "join" => {
                let sep = args.first().cloned().unwrap_or(Value::Str(String::new()));
                let elems = py_iter(obj).map_err(|e| RiftTrap::new("E153", e, sym))?;
                let parts: Vec<String> = elems.iter().map(fmt_value).collect();
                Ok(Value::Str(parts.join(&py_str(&sep))))
            }
            "split" => {
                let s = py_str(obj);
                let sep = args.first().cloned().unwrap_or(Value::None);
                let parts: Vec<String> = if truthy(&sep) {
                    let sep_s = py_str(&sep);
                    if sep_s.is_empty() {
                        // unreachable: empty is falsy; kept for safety
                        s.split_whitespace().map(|x| x.to_string()).collect()
                    } else {
                        s.split(&sep_s).map(|x| x.to_string()).collect()
                    }
                } else {
                    s.split_whitespace().map(|x| x.to_string()).collect()
                };
                Ok(Value::list_new(
                    parts.into_iter().map(Value::Str).collect(),
                ))
            }
            "upper" => Ok(Value::Str(py_str(obj).to_uppercase())),
            "lower" => Ok(Value::Str(py_str(obj).to_lowercase())),
            "strip" | "trim" => Ok(Value::Str(py_str(obj).trim().to_string())),
            "eq" | "equals" | "hash" | "to_json" | "to_cli" | "to_sql_params" => {
                let suffix = if method == "equals" { "eq" } else { method };
                let mut tnames: Vec<String> = Vec::new();
                if let Value::Dict(_) = obj {
                    if let Some(t) = dtype(obj) {
                        tnames.push(t);
                    }
                } else if let Value::Enum(variant) = obj {
                    if let Some(prog) = self.prog {
                        for (n, vs) in &prog.enums {
                            if vs.contains(variant) {
                                tnames.push(n.clone());
                            }
                        }
                    }
                }
                for tname in tnames {
                    let want = format!("::{}__{}", tname, suffix);
                    let mut names: Vec<String> = self.fns.keys().cloned().collect();
                    names.sort();
                    for q in names {
                        if q.ends_with(&want) {
                            let mut call_args = vec![obj.clone()];
                            call_args.extend(args.iter().cloned());
                            return self.call_sync(&q, call_args, sym);
                        }
                    }
                }
                Err(RiftTrap::new(
                    "E162",
                    format!(
                        "unknown method '.{}' on {}",
                        method,
                        str_head(&fmt_value(obj), 40)
                    ),
                    sym,
                ))
            }
            _ => Err(RiftTrap::new(
                "E162",
                format!(
                    "unknown method '.{}' on {}",
                    method,
                    str_head(&fmt_value(obj), 40)
                ),
                sym,
            )),
        }
    }

    // ------------------------------------------------------------ builtins
    pub fn call_builtin(
        &mut self,
        name: &str,
        args: &[Value],
        typeargs: &[String],
        sym: &str,
    ) -> TResult<Value> {
        if name == "Ok" {
            return Ok(crate::val::result_ok_value(
                args.first().cloned().unwrap_or(Value::None),
            ));
        }
        if name == "Err" {
            return Ok(crate::val::result_err_of(
                args.first().cloned().unwrap_or(Value::None),
            ));
        }
        match self.builtin(name, args, typeargs, sym) {
            Ok(v) => Ok(v),
            Err(mut t) => {
                if t.sym.is_empty() {
                    t.sym = sym.to_string();
                }
                Err(t)
            }
        }
    }

    fn builtin(
        &mut self,
        name: &str,
        args: &[Value],
        typeargs: &[String],
        sym: &str,
    ) -> TResult<Value> {
        let a0 = args.first().cloned().unwrap_or(Value::None);
        let a0o = if args.is_empty() { Value::Str(String::new()) } else { a0.clone() };
        match name {
            "print" => {
                if self.ctx.trace_mode == 2 {
                    self.ctx.out.push(fmt_value(&a0o));
                    return self.ctx.dispatch("IO", "print", args, sym);
                }
                self.ctx.dispatch("IO", "print", args, sym)?;
                Ok(Value::None)
            }
            "len" => {
                if args.is_empty() {
                    Ok(Value::Int(0))
                } else {
                    py_len(&a0).map(Value::Int).map_err(|e| RiftTrap::new("E153", e, sym))
                }
            }
            "hash" => hash_value(&a0, sym).map(Value::Int),
            "redact" => Ok(match &a0 {
                Value::Str(_) => Value::Str("***".to_string()),
                Value::Bytes(_) => Value::Bytes(b"***".to_vec()),
                Value::Int(_) | Value::Float(_) => Value::Str("***".to_string()),
                other => other.clone(),
            }),
            "str" => Ok(Value::Str(fmt_value(&a0o))),
            "abort" => {
                self.ctx.dispatch("Unsafe", "abort", args, sym)?;
                Err(RiftTrap::new(
                    "E161",
                    format!("abort: {}", fmt_value(&a0o)),
                    sym,
                ))
            }
            "env" => self.ctx.dispatch("IO", "env", args, sym),
            // v0.5: tag of a payload-enum/Result dict or bare enum
            // (lowerer-emitted for `Int(n)` pattern tests; never
            // traps — None when the value has no tag).
            "__enum_tag" => Ok(enum_tag_of(&a0o)),
            "regex.is_match" | "regex.find" | "regex.find_all" | "regex.replace" => {
                crate::regex_engine::builtin(&mut self.ctx, name, args, sym)
            }
            "json.encode" => Ok(Value::Str(to_json(&a0).dumps(false))),
            "json.decode" => {
                let text = match &a0 {
                    Value::Str(s) => s.clone(),
                    other => fmt_value(other),
                };
                self.json_decode(&text, typeargs, sym)
            }
            _ => {
                if let Some((base, op)) = name.rsplit_once('.') {
                    if let Some((_, eff)) = CAP_EFFECT.iter().find(|(b, _)| *b == base) {
                        let eff = eff.to_string();
                        return self.ctx.dispatch(&eff, op, args, sym);
                    }
                }
                // v0.5 payload-enum variant construction (`Int(5)`):
                // variant of exactly one payload enum -> dict value
                // {__type__: <Enum>, tag: <Variant>, value: <arg>}.
                if !name.contains('.') {
                    if let Some(v) = self.payload_variant_value(name, &a0o) {
                        return Ok(v);
                    }
                }
                Err(RiftTrap::new(
                    "E162",
                    format!("unknown builtin '{}'", name),
                    sym,
                ))
            }
        }
    }

    /// v0.5: construct a payload-enum variant value when `name` is
    /// a variant of exactly one payload enum in the program.
    fn payload_variant_value(&self, name: &str, arg: &Value) -> Option<Value> {
        let prog = self.prog?;
        let mut found: Option<&String> = None;
        for en in &prog.payload_enums {
            if let Some(vs) = prog.enums.get(en) {
                if vs.iter().any(|v| v == name) {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(en);
                }
            }
        }
        let en = found?;
        Some(Value::dict_from_strs(vec![
            ("__type__".to_string(), Value::Str(en.clone())),
            ("tag".to_string(), Value::Str(name.to_string())),
            ("value".to_string(), arg.clone()),
        ]))
    }

    fn json_decode(&mut self, text: &str, typeargs: &[String], sym: &str) -> TResult<Value> {
        let data = py_json_loads(text).map_err(|e| {
            RiftTrap::fallible("E160", format!("json.decode failed: {}", e), sym)
        })?;
        let tname = typeargs.first().map(|s| s.as_str());
        Ok(self.to_rift(&data, tname))
    }

    fn to_rift(&self, v: &Json, tname: Option<&str>) -> Value {
        let tname = match tname {
            None => {
                return match v {
                    Json::Array(items) => {
                        Value::list_new(items.iter().map(|x| self.to_rift(x, None)).collect())
                    }
                    other => from_json_raw(other),
                }
            }
            Some(t) => t,
        };
        if tname.starts_with('[') && tname.ends_with(']') && tname.len() >= 2 {
            let inner = tname[1..tname.len() - 1].trim().to_string();
            return match v {
                Json::Array(items) => {
                    Value::list_new(items.iter().map(|x| self.to_rift(x, Some(&inner))).collect())
                }
                other => self.to_rift(other, Some(&inner)),
            };
        }
        if let Some(prog) = self.prog {
            if let Some(fields) = prog.struct_field_ty(tname) {
                if let Json::Object(pairs) = v {
                    let mut out: Vec<(Value, Value)> = vec![(
                        Value::Str("__type__".to_string()),
                        Value::Str(tname.to_string()),
                    )];
                    for (k, val) in pairs {
                        let ft = fields.iter().find(|(n, _)| n == k).map(|(_, t)| t);
                        let converted = match ft {
                            Some(rift_core::types::Ty::Enum(_, _)) => match val {
                                Json::Str(s) => Value::Enum(s.clone()),
                                other => self.to_rift(other, None),
                            },
                            Some(rift_core::types::Ty::Opt(inner))
                                if matches!(**inner, rift_core::types::Ty::Enum(_, _)) =>
                            {
                                match val {
                                    Json::Str(s) => Value::Enum(s.clone()),
                                    other => self.to_rift(other, None),
                                }
                            }
                            Some(t) => self.to_rift(val, ty_name(t).as_deref()),
                            None => self.to_rift(val, None),
                        };
                        out.push((Value::Str(k.clone()), converted));
                    }
                    return Value::dict_from_pairs(out);
                }
            }
        }
        if let Some(prog) = self.prog {
            if prog.enums.contains_key(tname) {
                if let Json::Str(s) = v {
                    return Value::Enum(s.clone());
                }
            }
        }
        match v {
            Json::Array(items) => {
                Value::list_new(items.iter().map(|x| self.to_rift(x, None)).collect())
            }
            other => from_json_raw(other),
        }
    }
}

/// v0.5: tag string of an enum-ish value (payload dicts carry
/// `tag`; bare variants are `Value::Enum`), else None. Never traps.
fn enum_tag_of(v: &Value) -> Value {
    match v {
        Value::Enum(s) => Value::Str(s.clone()),
        Value::Dict(_) => match dget_str(v, "tag") {
            Some(Value::Str(s)) => Value::Str(s),
            _ => Value::None,
        },
        _ => Value::None,
    }
}

fn ty_name(ty: &rift_core::types::Ty) -> Option<String> {
    use rift_core::types::Ty;
    match ty {
        Ty::Struct(n) => Some(n.clone()),
        Ty::List(e) => Some(match ty_name(e) {
            Some(inner) => format!("[{}]", inner),
            None => "[]".to_string(),
        }),
        Ty::Opt(e) => ty_name(e),
        Ty::Refined(base, _, _, _) => ty_name(base),
        _ => None,
    }
}

