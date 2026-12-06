//! The resource layer's protocol-free invariant, scanned over its own source.
//!
//! `tests/architecture/layer_guard.rs` also pins `src/resources/**`, but this is the tighter
//! check the resource channel owns: no file under `src/resources/**` names an
//! `lsp_types` type, and none performs filesystem, process or network IO. The
//! scan blanks comments first, so the module documentation that *says* "no
//! `lsp_types`" cannot make the check pass or fail on prose alone.

use std::path::{Path, PathBuf};

fn resources_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/resources")
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// Replace comments with spaces so a scan sees code only.
fn code_without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut block = false;
    while index < bytes.len() {
        if block {
            if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                out.push_str("  ");
                index += 2;
                block = false;
            } else {
                out.push(if bytes[index] == b'\n' { '\n' } else { ' ' });
                index += 1;
            }
        } else if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'/') {
            while index < bytes.len() && bytes[index] != b'\n' {
                out.push(' ');
                index += 1;
            }
        } else if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
            out.push_str("  ");
            index += 2;
            block = true;
        } else {
            out.push(bytes[index] as char);
            index += 1;
        }
    }
    out
}

#[test]
fn resources_names_no_protocol_type() {
    let mut violations = Vec::new();
    for file in rust_files(&resources_dir()) {
        let text = std::fs::read_to_string(&file).expect("resource source");
        for (number, line) in code_without_comments(&text).lines().enumerate() {
            if line.contains("lsp_types") {
                violations.push(format!("{}:{}", file.display(), number + 1));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "src/resources/** must stay protocol-free, found lsp_types at {violations:?}"
    );
}

#[test]
fn resources_performs_no_io() {
    let mut violations = Vec::new();
    for file in rust_files(&resources_dir()) {
        let text = std::fs::read_to_string(&file).expect("resource source");
        for (number, line) in code_without_comments(&text).lines().enumerate() {
            for forbidden in ["std::fs", "std::process", "std::net", "File::open"] {
                if line.contains(forbidden) {
                    violations.push(format!("{}:{}: {forbidden}", file.display(), number + 1));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "the resource layer must perform no IO, found {violations:?}"
    );
}
