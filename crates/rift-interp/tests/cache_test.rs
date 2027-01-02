//! Per-symbol RIR cache (Bet 1): one entry per top-level fn in
//! sharded `.rift/cache/shard_<hh>.json` files. Cold output equals `lower_program`
//! byte-for-byte; warm runs hit every entry; a body-only edit
//! rebuilds only its own entry; a type edit rebuilds its users
//! but not their callers. Mirrors tests/test_cache.py.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rift_core::json::Json;
use rift_core::loader::load_program;
use rift_interp::lower_cached;

const SRC: &str = "\
type Point:
  x: u64
  y: u64

fn helper(p: Point) -> u64:
  ret p.x + p.y

fn double(v: u64) -> u64:
  ret helper(Point(v, 1)) * 2 + 100

fn main() !IO:
  print(double(41))
";

fn tempdir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("rift-cache-test-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_src(dir: &Path, src: &str) -> PathBuf {
    let f = dir.join("main.rf");
    std::fs::write(&f, src).unwrap();
    f
}

fn load(file: &Path) -> rift_core::loader::LoadedProgram {
    let loaded = load_program(file.to_str().unwrap()).unwrap();
    assert!(loaded.diags.is_empty(), "diags: {:?}", loaded.diags.len());
    loaded
}

/// Lower with the tempdir as cache root (`LoadedProgram.root` is
/// the process cwd, so tests pass their own root explicitly).
fn lower(dir: &Path, file: &Path) -> Vec<(String, rift_rir::RirFn)> {
    let loaded = load(file);
    lower_cached(&loaded.checker, dir.to_str().unwrap())
}

/// Entry keys across all shard files.
fn fn_entries(root: &Path) -> BTreeSet<String> {
    let d = root.join(".rift").join("cache");
    let mut out = BTreeSet::new();
    if let Ok(rd) = std::fs::read_dir(&d) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("shard_") {
                if let Ok(text) = std::fs::read_to_string(e.path()) {
                    if let Ok(Json::Object(pairs)) = Json::parse(&text) {
                        for (k, _) in pairs {
                            out.insert(k);
                        }
                    }
                }
            }
        }
    }
    out
}

fn strip_spans(j: &Json) -> Json {
    match j {
        Json::Object(pairs) => Json::Object(
            pairs
                .iter()
                .filter(|(k, _)| k != "span")
                .map(|(k, v)| (k.clone(), strip_spans(v)))
                .collect(),
        ),
        Json::Array(a) => Json::Array(a.iter().map(strip_spans).collect()),
        other => other.clone(),
    }
}

fn dumps(fns: &[(String, rift_rir::RirFn)], strip: bool) -> String {
    let j = Json::Object(
        fns.iter()
            .map(|(k, v)| {
                let fj = v.to_json();
                (k.clone(), if strip { strip_spans(&fj) } else { fj })
            })
            .collect(),
    );
    j.dumps(true)
}

fn oracle(file: &Path) -> Vec<(String, rift_rir::RirFn)> {
    let loaded = load(file);
    rift_rir::lower_program(&loaded.checker.prog, &loaded.checker)
}

#[test]
fn cold_equals_lower_program_and_warm_hits() {
    let dir = tempdir("cold");
    let file = write_src(&dir, SRC);
    let fns = lower(&dir, &file);
    assert_eq!(dumps(&fns, false), dumps(&oracle(&file), false));
    assert_eq!(fn_entries(&dir).len(), 3);

    let before = fn_entries(&dir);
    let fns2 = lower(&dir, &file);
    assert_eq!(dumps(&fns2, false), dumps(&fns, false));
    assert_eq!(fn_entries(&dir), before);
}

#[test]
fn body_edit_rebuilds_only_own_entry() {
    let dir = tempdir("body");
    let file = write_src(&dir, SRC);
    let _ = lower(&dir, &file);
    let before = fn_entries(&dir);

    let edited = SRC.replace("ret p.x + p.y\n", "ret p.x + p.y + 1\n");
    write_src(&dir, &edited);
    let fns = lower(&dir, &file);
    // Semantic equality modulo spans (hit entries keep the spans
    // of the run that stored them).
    assert_eq!(dumps(&fns, true), dumps(&oracle(&file), true));
    let after = fn_entries(&dir);
    assert_eq!(after.difference(&before).count(), 1, "helper only");
}

#[test]
fn type_edit_rebuilds_users_not_callers() {
    let dir = tempdir("type");
    let file = write_src(&dir, SRC);
    let _ = lower(&dir, &file);
    let before = fn_entries(&dir);

    let edited = SRC.replace("  y: u64\n", "  z: u64\n").replace("p.y", "p.z");
    write_src(&dir, &edited);
    let fns = lower(&dir, &file);
    assert_eq!(dumps(&fns, true), dumps(&oracle(&file), true));
    let after = fn_entries(&dir);
    assert_eq!(after.difference(&before).count(), 2, "helper + double");
}
