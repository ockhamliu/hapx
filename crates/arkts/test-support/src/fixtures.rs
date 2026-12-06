//! Fixture-directory helpers (design §7, §8.2).
//!
//! Fixture layout:
//!
//! ```text
//! tests/fixtures/<kind>/<case-name>/
//! ├── case.json          (strict JSON metadata owned by the consuming test)
//! ├── project/           (minimal HarmonyOS project; optional for requests
//! │                       that only need open-document text)
//! ```
//!
//! The current corpus uses explicit assertions in its consuming test targets;
//! it does not commit or generate `expected.json` files.
//!
//! # Locating the corpus
//!
//! `tests/fixtures` belongs to the *test binary's* crate, not to this library,
//! so the corpus root is supplied rather than guessed. Tests call
//! [`fixture_root_in`] with their own `env!("CARGO_MANIFEST_DIR")`.

use std::path::{Path, PathBuf};

/// `tests/fixtures/<kind>` under `manifest_dir`.
pub fn fixture_root_in(manifest_dir: impl AsRef<Path>, kind: &str) -> PathBuf {
    manifest_dir
        .as_ref()
        .join("tests")
        .join("fixtures")
        .join(kind)
}

/// Find all case directories under `root`, sorted by name.
pub fn load_cases_in(root: &Path) -> Vec<PathBuf> {
    let mut cases: Vec<PathBuf> = std::fs::read_dir(root)
        .unwrap_or_else(|_| panic!("fixtures root missing: {}", root.display()))
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.join("case.json").is_file())
        .collect();
    cases.sort();
    cases
}

/// Recursively copy `src` into `dst`, creating `dst`.
pub fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("create dir");
    for entry in std::fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("entry");
        let target = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy file");
        }
    }
}
