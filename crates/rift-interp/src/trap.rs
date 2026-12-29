//! `RiftTrap` — transcription of runtime.py's trap type.
//!
//! `detail` is an insertion-ordered key list (Python dict). The
//! `to_agent` rendering forces any `bindings` entry last, exactly
//! like the Python dict surgery in `RiftTrap.to_agent`.

use rift_core::json::Json;

#[derive(Debug, Clone)]
pub struct RiftTrap {
    pub code: String,
    pub msg: String,
    pub sym: String,
    pub fallible: bool,
    pub detail: Vec<(String, Json)>,
}

impl RiftTrap {
    pub fn new(code: &str, msg: String, sym: &str) -> Self {
        RiftTrap {
            code: code.to_string(),
            msg,
            sym: sym.to_string(),
            fallible: false,
            detail: Vec::new(),
        }
    }

    pub fn fallible(code: &str, msg: String, sym: &str) -> Self {
        let mut t = RiftTrap::new(code, msg, sym);
        t.fallible = true;
        t
    }

    pub fn with_detail(code: &str, msg: String, sym: &str, detail: Vec<(String, Json)>) -> Self {
        RiftTrap {
            code: code.to_string(),
            msg,
            sym: sym.to_string(),
            fallible: false,
            detail,
        }
    }

    pub fn with_detail_fallible(
        code: &str,
        msg: String,
        sym: &str,
        detail: Vec<(String, Json)>,
    ) -> Self {
        let mut t = RiftTrap::with_detail(code, msg, sym, detail);
        t.fallible = true;
        t
    }

    pub fn detail_get(&self, key: &str) -> Option<&Json> {
        self.detail.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Attach the causal blame slice (`blame` detail key). Idempotent:
    /// first attachment wins, so the innermost failing frame's slice is
    /// the one that ships. Zero-print debugging: no `detail` change
    /// unless blame was captured.
    pub fn attach_blame(&mut self, blame: Json) {
        if self.detail.iter().all(|(k, _)| k != "blame") {
            self.detail.push(("blame".to_string(), blame));
        }
    }

    pub fn detail_kind_is_req(&self) -> bool {
        matches!(self.detail_get("kind"), Some(Json::Str(s)) if s == "req")
    }

    /// Python `{k: v for k, v in detail.items() if k != "bindings"}`
    /// then bindings re-appended last. `loc` only when file non-empty.
    pub fn to_agent(&self, file: &str) -> String {
        let mut pairs: Vec<(String, Json)> = vec![
            ("id".to_string(), Json::Str(self.code.clone())),
            ("sym".to_string(), Json::Str(self.sym.clone())),
            ("msg".to_string(), Json::Str(self.msg.clone())),
        ];
        if !file.is_empty() {
            pairs.push(("loc".to_string(), Json::Str(file.to_string())));
        }
        let mut bindings: Option<Json> = None;
        for (k, v) in &self.detail {
            if k == "bindings" {
                bindings = Some(v.clone());
            } else {
                pairs.push((k.clone(), v.clone()));
            }
        }
        if let Some(b) = bindings {
            pairs.push(("bindings".to_string(), b));
        }
        Json::Object(pairs).dumps(false)
    }
}

pub type TResult<T> = Result<T, RiftTrap>;
