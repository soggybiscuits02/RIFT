//! Tier-0 diagnostics (docs/rust-port.md §3.5) — transcription of the
//! Python `Diagnostic` dataclass in `types.py`.
//!
//! NDJSON serialization matches `Diagnostic.to_agent(file)`: keys
//! `id, loc, sym, msg, have, need` always present, `fix` only when a
//! fix insertion exists. `fix.offset` is a UTF-8 *byte* offset.
//! Diagnostic order is checker traversal order — never sorted.

use crate::json::Json;
use crate::span::Span;

#[derive(Debug, Clone, PartialEq)]
pub struct Diagnostic {
    pub id: String,
    pub sym: String,
    pub span: Span,
    pub msg: String,
    pub have: String,
    pub need: String,
    pub fix_ins: Option<String>,
    pub fix_at: Option<i64>,
    pub candidates: Vec<String>,
}

impl Diagnostic {
    pub fn new(
        id: &str,
        sym: &str,
        span: Span,
        msg: String,
        have: &str,
        need: &str,
    ) -> Self {
        Diagnostic {
            id: id.to_string(),
            sym: sym.to_string(),
            span,
            msg,
            have: have.to_string(),
            need: need.to_string(),
            fix_ins: None,
            fix_at: None,
            candidates: Vec::new(),
        }
    }

    pub fn with_fix(
        id: &str,
        sym: &str,
        span: Span,
        msg: String,
        have: &str,
        need: &str,
        fix_ins: &str,
        fix_at: i64,
    ) -> Self {
        Diagnostic {
            id: id.to_string(),
            sym: sym.to_string(),
            span,
            msg,
            have: have.to_string(),
            need: need.to_string(),
            fix_ins: Some(fix_ins.to_string()),
            fix_at: Some(fix_at),
            candidates: Vec::new(),
        }
    }

    /// JSON value form of `to_agent` (same shape, structured).
    pub fn to_agent_json(&self, file: &str) -> Json {
        let mut pairs: Vec<(String, Json)> = vec![
            ("id".into(), Json::Str(self.id.clone())),
            (
                "loc".into(),
                Json::Str(format!("{}:{}:{}", file, self.span.line, self.span.col)),
            ),
            ("sym".into(), Json::Str(self.sym.clone())),
            ("msg".into(), Json::Str(self.msg.clone())),
            ("have".into(), Json::Str(self.have.clone())),
            ("need".into(), Json::Str(self.need.clone())),
        ];
        if let Some(ins) = &self.fix_ins {
            pairs.push((
                "fix".into(),
                Json::Object(vec![
                    ("line".into(), Json::Int(self.span.line as i128)),
                    ("col".into(), Json::Int(self.span.col as i128)),
                    (
                        "offset".into(),
                        Json::Int(self.fix_at.unwrap_or(self.span.start as i64) as i128),
                    ),
                    ("ins".into(), Json::Str(ins.clone())),
                ]),
            ));
        }
        if !self.candidates.is_empty() {
            pairs.push((
                "candidates".into(),
                Json::Array(
                    self.candidates
                        .iter()
                        .map(|c| Json::Str(c.clone()))
                        .collect(),
                ),
            ));
        }
        Json::Object(pairs)
    }

    /// Python `to_agent`: compact JSON, `ensure_ascii=False`.
    pub fn to_agent(&self, file: &str) -> String {
        self.to_agent_json(file).dumps(false)
    }

    pub fn human(&self, file: &str) -> String {
        let mut s = format!(
            "{}:{}:{}: {} {}",
            file, self.span.line, self.span.col, self.id, self.msg
        );
        if !self.have.is_empty() || !self.need.is_empty() {
            s.push_str(&format!("  have={} need={}", self.have, self.need));
        }
        s
    }
}
