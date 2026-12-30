//! `rift build --zipapp/--lib` — Rust transcription of
//! `build_zipapp_bytes` (src/rift/cli.py): a Python zipapp holding
//! the `rift/` package sources (embedded at compile time via
//! `include_str!`, mirroring `sorted(os.listdir(pkg_dir))` filtered
//! to `.py`), a `_bundle.py` with `SOURCES = [[display, module,
//! source], ...]` for the user program, and a 2-line `__main__.py`.
//! Entries are STORED rather than DEFLATED (zipimport accepts both;
//! the archive bytes differ from CPython's, the runnable artifact is
//! identical).

use rift_core::json::py_str_repr;

/// The Python package sources, in `sorted(os.listdir(...))` order.
/// Keep in sync with `src/rift/*.py`.
const SOURCES: &[(&str, &str)] = &[
    ("__init__.py", include_str!("../../../src/rift/__init__.py")),
    ("__main__.py", include_str!("../../../src/rift/__main__.py")),
    ("ast_nodes.py", include_str!("../../../src/rift/ast_nodes.py")),
    (
        "ast_projection.py",
        include_str!("../../../src/rift/ast_projection.py"),
    ),
    ("bindgen.py", include_str!("../../../src/rift/bindgen.py")),
    ("cgen.py", include_str!("../../../src/rift/cgen.py")),
    ("cli.py", include_str!("../../../src/rift/cli.py")),
    ("contracts.py", include_str!("../../../src/rift/contracts.py")),
    ("derive.py", include_str!("../../../src/rift/derive.py")),
    ("devmcp.py", include_str!("../../../src/rift/devmcp.py")),
    ("dialect.py", include_str!("../../../src/rift/dialect.py")),
    ("equiv.py", include_str!("../../../src/rift/equiv.py")),
    ("fmt.py", include_str!("../../../src/rift/fmt.py")),
    ("fuzz.py", include_str!("../../../src/rift/fuzz.py")),
    ("interp.py", include_str!("../../../src/rift/interp.py")),
    ("lexer.py", include_str!("../../../src/rift/lexer.py")),
    ("mcp.py", include_str!("../../../src/rift/mcp.py")),
    ("migrate.py", include_str!("../../../src/rift/migrate.py")),
    ("mutate.py", include_str!("../../../src/rift/mutate.py")),
    ("parser.py", include_str!("../../../src/rift/parser.py")),
    ("prove.py", include_str!("../../../src/rift/prove.py")),
    ("rir.py", include_str!("../../../src/rift/rir.py")),
    ("runtime.py", include_str!("../../../src/rift/runtime.py")),
    ("spec_text.py", include_str!("../../../src/rift/spec_text.py")),
    ("store.py", include_str!("../../../src/rift/store.py")),
    ("types.py", include_str!("../../../src/rift/types.py")),
];

const MAIN_PY: &str = "from rift.cli import main\nraise SystemExit(main())\n";

struct ZipEntry {
    name: String,
    data: Vec<u8>,
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256 {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 };
        }
        table[i] = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn write_zip(entries: &[ZipEntry]) -> Vec<u8> {
    // DOS date 1980-01-01: zip readers ignore timestamps; CPython's
    // zipfile stamps local time, which we cannot reproduce exactly.
    let (time, date): (u16, u16) = (0, 0x21);
    let mut out: Vec<u8> = Vec::new();
    struct Central {
        name: Vec<u8>,
        crc: u32,
        size: u32,
        offset: u32,
    }
    let mut centrals: Vec<Central> = Vec::new();
    for e in entries {
        let offset = out.len() as u32;
        let crc = crc32(&e.data);
        let size = e.data.len() as u32;
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: store
        out.extend_from_slice(&time.to_le_bytes());
        out.extend_from_slice(&date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(e.name.as_bytes());
        out.extend_from_slice(&e.data);
        centrals.push(Central {
            name: e.name.as_bytes().to_vec(),
            crc,
            size,
            offset,
        });
    }
    let cd_start = out.len() as u32;
    for c in &centrals {
        out.extend_from_slice(b"PK\x01\x02");
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method
        out.extend_from_slice(&time.to_le_bytes());
        out.extend_from_slice(&date.to_le_bytes());
        out.extend_from_slice(&c.crc.to_le_bytes());
        out.extend_from_slice(&c.size.to_le_bytes());
        out.extend_from_slice(&c.size.to_le_bytes());
        out.extend_from_slice(&(c.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(&0u16.to_le_bytes()); // comment
        out.extend_from_slice(&0u16.to_le_bytes()); // disk
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        out.extend_from_slice(&0u32.to_le_bytes()); // external attr
        out.extend_from_slice(&c.offset.to_le_bytes());
        out.extend_from_slice(&c.name);
    }
    let cd_size = out.len() as u32 - cd_start;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(centrals.len() as u16).to_le_bytes());
    out.extend_from_slice(&(centrals.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// `cli.build_zipapp_bytes(sources)` where sources are
/// `[display, module, source]` triples (user program files).
pub fn build_zipapp_bytes(files: &[(String, String, String)]) -> Vec<u8> {
    let mut entries: Vec<ZipEntry> = Vec::new();
    for (name, src) in SOURCES {
        entries.push(ZipEntry {
            name: format!("rift/{}", name),
            data: src.as_bytes().to_vec(),
        });
    }
    // _bundle.py: "SOURCES = " + repr(sources) + "\n"
    let items: Vec<String> = files
        .iter()
        .map(|(d, m, s)| {
            format!(
                "[{}, {}, {}]",
                py_str_repr(d),
                py_str_repr(m),
                py_str_repr(s)
            )
        })
        .collect();
    let bundle = format!("SOURCES = [{}]\n", items.join(", "));
    entries.push(ZipEntry {
        name: "_bundle.py".to_string(),
        data: bundle.into_bytes(),
    });
    entries.push(ZipEntry {
        name: "__main__.py".to_string(),
        data: MAIN_PY.as_bytes().to_vec(),
    });
    let mut out = Vec::new();
    out.extend_from_slice(b"#!/usr/bin/env python3\n");
    out.extend_from_slice(&write_zip(&entries));
    out
}
