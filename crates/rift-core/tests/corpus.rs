//! Golden-corpus parity (docs/rust-port.md §7.1/§7.2): token streams,
//! canonical fmt output, and BLAKE2b-16 source hashes must match
//! `tests/golden/corpus.json` (the Python oracle export) exactly.
//! AST-projection and diagnostic parity live in `golden_ast.rs`
//! (they need prepare_program/checker).

use rift_core::fmt::format_source;
use rift_core::hash::content_hash;
use rift_core::json::Json;
use rift_core::lexer::{lex, TokenValue};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn snippets() -> BTreeMap<String, String> {
    // Verbatim from tests/export_golden.py SNIPPETS.
    let mut m = BTreeMap::new();
    m.insert(
        "snippets/utf8.rf".to_string(),
        "# café ☃☃ comment\nfn greet() -> str:\n  ret \"salut ☃☃\"\n".to_string(),
    );
    m.insert(
        "snippets/broken.rf".to_string(),
        "fn f(x: i64) -> i64:\n  print(x)\n  ret x\n".to_string(),
    );
    m.insert(
        "snippets/ffi.rf".to_string(),
        "@sym(\"my_cos\")\nextern fn cos(x: f64) -> f64 !Unsafe\n\nfn main() !IO,Unsafe:\n  print(cos(0.0))\n".to_string(),
    );
    m.insert(
        "snippets/contracts.rf".to_string(),
        "fn half(x: i64) -> i64:\n  req x > 0\n  ens res * 2 == x\n  ret x / 2\n".to_string(),
    );
    m.insert(
        "snippets/total_shebang.rf".to_string(),
        "#!/usr/bin/env rift run\n@total(dec n)\nfn countdown(n: u64) -> u64:\n  if n == 0:\n    ret 0\n  ret countdown(n - 1)\n\nfn main() !IO:\n  print(countdown(3))\n".to_string(),
    );
    m
}

fn token_value_string(v: &Option<TokenValue>) -> String {
    // tests/export_golden.py: `t.value if isinstance(str) else repr(t.value)`
    match v {
        None => "None".to_string(),
        Some(TokenValue::Int(i)) => i.to_string(),
        Some(TokenValue::Str(s)) => s.clone(),
    }
}

#[test]
fn corpus_tokens_fmt_and_hashes() {
    let root = root();
    let corpus_text = std::fs::read_to_string(root.join("tests/golden/corpus.json")).unwrap();
    let corpus = Json::parse(&corpus_text).expect("corpus.json parses");
    let files = corpus.get("files").expect("files").as_array().cloned().unwrap_or_default();
    let file_objs: Vec<(String, Json)> = match corpus.get("files") {
        Some(Json::Object(pairs)) => pairs.clone(),
        _ => panic!("corpus files not an object"),
    };
    assert!(!file_objs.is_empty());
    let _ = files;
    let snips = snippets();

    for (name, entry) in &file_objs {
        let source: String = if let Some(s) = snips.get(name) {
            s.clone()
        } else {
            std::fs::read_to_string(root.join(name))
                .unwrap_or_else(|e| panic!("read {}: {}", name, e))
        };
        // source_hash
        let want_hash = entry.get("source_hash").and_then(|v| v.as_str()).unwrap();
        assert_eq!(content_hash(&source), want_hash, "{} source_hash", name);

        // tokens / lex_error
        if let Some(lex_err) = entry.get("lex_error") {
            let err = lex(&source).expect_err("expected lex error");
            assert_eq!(err.code, lex_err.get("id").unwrap().as_str().unwrap(), "{} lex id", name);
            assert_eq!(err.msg, lex_err.get("msg").unwrap().as_str().unwrap(), "{} lex msg", name);
        } else if let Some(want_toks) = entry.get("tokens").and_then(|v| v.as_array()) {
            let toks = lex(&source).unwrap_or_else(|e| panic!("{} lex error {:?} {}", name, e.code, e.msg));
            assert_eq!(toks.len(), want_toks.len(), "{} token count", name);
            for (i, (got, want)) in toks.iter().zip(want_toks.iter()).enumerate() {
                let w = want.as_array().unwrap();
                assert_eq!(got.kind.name(), w[0].as_str().unwrap(), "{} token {} kind", name, i);
                assert_eq!(
                    token_value_string(&got.value),
                    w[1].as_str().unwrap(),
                    "{} token {} value",
                    name,
                    i
                );
                assert_eq!(got.span.start as i128, w[2].as_int().unwrap(), "{} token {} start", name, i);
                assert_eq!(got.span.end as i128, w[3].as_int().unwrap(), "{} token {} end", name, i);
                assert_eq!(got.span.line as i128, w[4].as_int().unwrap(), "{} token {} line", name, i);
                assert_eq!(got.span.col as i128, w[5].as_int().unwrap(), "{} token {} col", name, i);
            }
        }

        // fmt / fmt_error
        match entry.get("fmt") {
            Some(Json::Str(want)) => {
                let got = format_source(&source, "main")
                    .unwrap_or_else(|e| panic!("{} fmt error: {}", name, e.type_prefixed()));
                assert_eq!(&got, want, "{} fmt", name);
                // idempotence: fmt(fmt(x)) == fmt(x)
                let again = format_source(&got, "main").unwrap();
                assert_eq!(again, got, "{} fmt idempotent", name);
            }
            Some(Json::Null) | None => {
                if let Some(fe) = entry.get("fmt_error").and_then(|v| v.as_str()) {
                    let err = format_source(&source, "main").expect_err("expected fmt error");
                    assert_eq!(err.type_prefixed(), fe, "{} fmt_error", name);
                }
            }
            other => panic!("{} unexpected fmt entry {:?}", name, other),
        }
    }
}

#[test]
fn corpus_ast_and_diagnostics() {
    use rift_core::parser::parse_source;
    use rift_core::projection::program_json;
    use rift_core::types::prepare_program;

    let root = root();
    let corpus_text = std::fs::read_to_string(root.join("tests/golden/corpus.json")).unwrap();
    let corpus = Json::parse(&corpus_text).expect("corpus.json parses");
    let file_objs: Vec<(String, Json)> = match corpus.get("files") {
        Some(Json::Object(pairs)) => pairs.clone(),
        _ => panic!("corpus files not an object"),
    };
    let snips = snippets();

    for (name, entry) in &file_objs {
        let source: String = if let Some(s) = snips.get(name) {
            s.clone()
        } else {
            std::fs::read_to_string(root.join(name))
                .unwrap_or_else(|e| panic!("read {}: {}", name, e))
        };
        let base = name.rsplit('/').next().unwrap_or(name);
        let module = base.rsplit_once('.').map(|(m, _)| m).unwrap_or(base);
        let want_diags = entry
            .get("diagnostics")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        match parse_source(&source, module, name) {
            Ok(f) => {
                let mut files = vec![(module.to_string(), f)];
                let mut chk = prepare_program(&mut files);
                // AST projection is taken after prepare (derived fns included).
                let got_ast = program_json(&chk.prog.modules);
                let want_ast = entry.get("ast").cloned().unwrap_or(Json::Null);
                assert!(
                    rift_core::json::json_equal(&got_ast, &want_ast),
                    "{} ast projection mismatch\n got: {}\nwant: {}",
                    name,
                    got_ast.dumps(false),
                    want_ast.dumps(false)
                );
                let diags = chk.check_program();
                assert_eq!(diags.len(), want_diags.len(), "{} diagnostic count\n got: {:?}\nwant: {}", name, diags.iter().map(|d| d.to_agent(name)).collect::<Vec<_>>(), want_diags.iter().map(|d| d.dumps(true)).collect::<Vec<_>>().join("\n"));
                for (i, (d, want)) in diags.iter().zip(want_diags.iter()).enumerate() {
                    let got = Json::parse(&d.to_agent(name)).unwrap();
                    assert!(
                        rift_core::json::json_equal(&got, want),
                        "{} diagnostic {} mismatch\n got: {}\nwant: {}",
                        name,
                        i,
                        got.dumps(false),
                        want.dumps(false)
                    );
                }
            }
            Err(_) => {
                assert!(want_diags.is_empty(), "{} parse failed but corpus has diagnostics", name);
            }
        }
    }
}
