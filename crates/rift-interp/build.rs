//! v0.5 `std/db` link probe.
//!
//! The interpreter must never dlopen libsqlite3 (v0.3/v0.4
//! +crt-static segfault lesson). When the build host can link a
//! system sqlite3 (`-lsqlite3`, or `-l:libsqlite3.so.0` on glibc
//! hosts whose dev symlink is absent) we link it directly and set
//! cfg `rift_has_sqlite`. Otherwise (musl/static/Windows/macOS/
//! cross/no compiler) cfg `rift_no_sqlite` gives a clean stub:
//! real `db.open` traps E903, `DB.mock` still works.

use std::process::Command;

fn probe(link_arg: &str) -> bool {
    let dir = std::env::temp_dir().join(format!("rift-sqlite-probe-{}", std::process::id()));
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let src = dir.join("probe.c");
    let bin = dir.join("probe");
    let ok = std::fs::write(
        &src,
        "const char *sqlite3_libversion(void);\nint main(void){ return sqlite3_libversion() ? 0 : 1; }\n",
    )
    .is_ok()
        && {
            let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
            Command::new(&cc)
                .arg(src.to_string_lossy().as_ref())
                .arg("-o")
                .arg(bin.to_string_lossy().as_ref())
                .arg(link_arg)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
    let _ = std::fs::remove_dir_all(&dir);
    ok
}

fn locate_soname() -> Option<String> {
    // `cc -print-file-name` resolves the soname through the same
    // search path the -l: probe just proved linkable.
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    if let Ok(out) = Command::new(&cc)
        .args(["-print-file-name=libsqlite3.so.0"])
        .output()
    {
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !p.is_empty() && p != "libsqlite3.so.0" && std::path::Path::new(&p).exists() {
            return Some(p);
        }
    }
    for cand in [
        "/usr/lib/x86_64-linux-gnu/libsqlite3.so.0",
        "/lib/x86_64-linux-gnu/libsqlite3.so.0",
        "/usr/lib/aarch64-linux-gnu/libsqlite3.so.0",
        "/lib/aarch64-linux-gnu/libsqlite3.so.0",
        "/usr/lib64/libsqlite3.so.0",
        "/lib64/libsqlite3.so.0",
        "/usr/lib/libsqlite3.so.0",
        "/lib/libsqlite3.so.0",
        "/usr/local/lib/libsqlite3.so.0",
    ] {
        if std::path::Path::new(cand).exists() {
            return Some(cand.to_string());
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(rift_has_sqlite)");
    println!("cargo::rustc-check-cfg=cfg(rift_no_sqlite)");
    let target = std::env::var("TARGET").unwrap_or_default();
    let host = std::env::var("HOST").unwrap_or_default();
    let attempted = !target.contains("musl")
        && !target.contains("windows")
        && !target.contains("apple")
        && (target.is_empty() || host.is_empty() || target == host);
    if attempted && probe("-lsqlite3") {
        println!("cargo:rustc-link-lib=sqlite3");
        println!("cargo:rustc-cfg=rift_has_sqlite");
        return;
    }
    if attempted && probe("-l:libsqlite3.so.0") {
        // `rustc-link-arg` does not propagate to dependent binary
        // crates, so present the versioned soname through a tiny
        // linker script named libsqlite3.so and link -lsqlite3
        // (link-lib + link-search DO propagate transitively).
        if let Some(path) = locate_soname() {
            let out_dir = std::env::var("OUT_DIR").unwrap_or_else(|_| ".".to_string());
            let dir = std::path::Path::new(&out_dir).join("sqlite-link");
            if std::fs::create_dir_all(&dir).is_ok()
                && std::fs::write(dir.join("libsqlite3.so"), format!("INPUT({})\n", path)).is_ok()
            {
                println!(
                    "cargo:rustc-link-search=native={}",
                    dir.to_string_lossy()
                );
                println!("cargo:rustc-link-lib=sqlite3");
                println!("cargo:rustc-cfg=rift_has_sqlite");
                return;
            }
        }
    }
    println!("cargo:rustc-cfg=rift_no_sqlite");
}
