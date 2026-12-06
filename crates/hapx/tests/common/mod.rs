// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Helpers shared by the process-level integration tests.
//!
//! The performance report is a stored-entry ZIP; these helpers read one back
//! with a small independent parser instead of pulling a ZIP crate into the
//! workspace, so a test can assert what a recipient would actually read.

use std::{collections::BTreeMap, fs, path::Path};

/// Read a stored-entry ZIP: entry name → UTF-8 text.
pub(crate) fn entries(path: &Path) -> BTreeMap<String, String> {
    let archive = fs::read(path).expect("the archive exists");
    let end = archive.len() - 22;
    assert_eq!(
        u32::from_le_bytes([
            archive[end],
            archive[end + 1],
            archive[end + 2],
            archive[end + 3]
        ]),
        0x0605_4b50,
        "the archive ends with an end-of-central-directory record"
    );
    let count = usize::from(u16::from_le_bytes([archive[end + 10], archive[end + 11]]));
    let mut header = u32::from_le_bytes([
        archive[end + 16],
        archive[end + 17],
        archive[end + 18],
        archive[end + 19],
    ]) as usize;
    let mut found = BTreeMap::new();
    for _ in 0..count {
        let field = |at: usize| {
            u32::from_le_bytes([
                archive[header + at],
                archive[header + at + 1],
                archive[header + at + 2],
                archive[header + at + 3],
            ])
        };
        assert_eq!(field(0), 0x0201_4b50, "a central-directory header");
        let size = field(20) as usize;
        let name_length = usize::from(u16::from_le_bytes([
            archive[header + 28],
            archive[header + 29],
        ]));
        let offset = field(42) as usize;
        let name =
            String::from_utf8_lossy(&archive[header + 46..header + 46 + name_length]).into_owned();
        let local_name_length = usize::from(u16::from_le_bytes([
            archive[offset + 26],
            archive[offset + 27],
        ]));
        let data_start = offset + 30 + local_name_length;
        found.insert(
            name,
            String::from_utf8_lossy(&archive[data_start..data_start + size]).into_owned(),
        );
        header += 46 + name_length;
    }
    found
}

/// The report's `manifest.json` as JSON.
pub(crate) fn manifest(path: &Path) -> serde_json::Value {
    let entries = entries(path);
    serde_json::from_str(
        entries
            .get("manifest.json")
            .expect("manifest.json is present"),
    )
    .expect("manifest.json is JSON")
}
