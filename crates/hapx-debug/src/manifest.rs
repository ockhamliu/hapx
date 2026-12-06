// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! A frozen coordinate manifest: the repository-visible replay input.
//!
//! The format is the previous evaluation recorder's `positions.json`, made a
//! first-class CLI contract: a JSON object whose keys are project-relative
//! files and whose values are non-empty arrays of 1-based `{line, column}`
//! coordinates. A manifest replaces thousands of `--point` arguments (macOS
//! `ARG_MAX` is about 1 MiB) with one hashed file.
//!
//! # Contract
//!
//! Every file named by the manifest becomes a selected request target, and
//! every selected file that needs coordinates must appear in the manifest.
//! A missing file, a missing coordinate list, a malformed entry, an absolute
//! key and a repeated file key are usage errors; the planner never silently
//! drops a coordinate or a whole file.
//!
//! The manifest's bytes are hashed and recorded in the run header, and the hash
//! is part of the plan fingerprint, so a report names the exact coordinate plan
//! it replayed.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, de};

use crate::{
    coords::{SourcePoint, SourcePosition},
    identity::sha256_file,
};

/// The manifest format name recorded in the plan.
pub const MANIFEST_SCHEMA: &str = "hapx-debug/coordinate-manifest";
/// The manifest format version.
pub const MANIFEST_VERSION: u32 = 1;

/// One frozen coordinate manifest, loaded and validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinateManifest {
    /// The path as the caller named it.
    pub path: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
    /// Validated coordinates by project-relative file, in file order.
    pub entries: BTreeMap<String, Vec<SourcePosition>>,
}

impl CoordinateManifest {
    /// Every manifest coordinate as a self-contained point.
    pub fn points(&self) -> impl Iterator<Item = SourcePoint> + '_ {
        self.entries.iter().flat_map(|(file, positions)| {
            positions
                .iter()
                .map(|position| SourcePoint::new(file.clone(), *position))
        })
    }

    pub fn file_count(&self) -> u64 {
        self.entries.len() as u64
    }

    pub fn point_count(&self) -> u64 {
        self.entries
            .values()
            .map(|positions| positions.len() as u64)
            .sum()
    }

    /// The plan record that makes the replayed coordinate file auditable.
    pub fn plan_record(&self) -> crate::plan::PlanManifest {
        crate::plan::PlanManifest {
            path: self.path.clone(),
            sha256: self.sha256.clone(),
            size_bytes: self.size_bytes,
            files: self.file_count(),
            points: self.point_count(),
        }
    }
}

/// One entry as written in the manifest.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestPosition {
    line: u32,
    column: u32,
}

/// The raw file -> positions object, deserialized with an explicit
/// duplicate-key check.
///
/// JSON keeps the last value for a repeated key, so a naive map would silently
/// replace a file's coordinates (or a whole duplicated entry) and shrink the
/// denominator without a word. Repeating a key is refused instead.
#[derive(Debug)]
struct ManifestEntries(BTreeMap<String, Vec<ManifestPosition>>);

impl<'de> Deserialize<'de> for ManifestEntries {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct EntriesVisitor;

        impl<'de> de::Visitor<'de> for EntriesVisitor {
            type Value = ManifestEntries;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object of file -> [{line, column}]")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut entries = BTreeMap::new();
                while let Some((file, positions)) =
                    map.next_entry::<String, Vec<ManifestPosition>>()?
                {
                    if entries.contains_key(&file) {
                        return Err(de::Error::custom(format!(
                            "duplicate file key {file:?}; a manifest names each file once"
                        )));
                    }
                    entries.insert(file, positions);
                }
                Ok(ManifestEntries(entries))
            }
        }

        deserializer.deserialize_map(EntriesVisitor)
    }
}

/// Load and validate a manifest from disk.
pub fn load(path: &Path) -> Result<CoordinateManifest> {
    let bytes = fs::read(path)
        .with_context(|| format!("cannot read the coordinate manifest {}", path.display()))?;
    let entries = parse(&bytes, path)?;
    let (sha256, size_bytes) = sha256_file(path)
        .with_context(|| format!("cannot hash the coordinate manifest {}", path.display()))?;
    Ok(CoordinateManifest {
        path: path.to_path_buf(),
        sha256,
        size_bytes,
        entries,
    })
}

/// Parse manifest bytes. Pure, so a bad manifest is refused with its path,
/// file and entry named before anything is frozen.
pub fn parse(bytes: &[u8], path: &Path) -> Result<BTreeMap<String, Vec<SourcePosition>>> {
    let ManifestEntries(raw): ManifestEntries =
        serde_json::from_slice(bytes).with_context(|| {
            format!(
                "the coordinate manifest {} is not a JSON object of file -> [{{line, column}}]",
                path.display()
            )
        })?;
    if raw.is_empty() {
        bail!(
            "the coordinate manifest {} names no file; it cannot select a request target",
            path.display()
        );
    }
    let mut entries = BTreeMap::new();
    for (file, positions) in raw {
        if file.trim().is_empty() {
            bail!(
                "the coordinate manifest {} has an empty file key",
                path.display()
            );
        }
        if Path::new(&file).is_absolute() {
            bail!(
                "the coordinate manifest {} names the absolute path {file:?}; keys must be \
                 project-relative, like the original positions.json",
                path.display()
            );
        }
        if positions.is_empty() {
            bail!(
                "the coordinate manifest {} has no coordinates for {file:?}; every named file \
                 needs at least one, otherwise it is silently dropped",
                path.display()
            );
        }
        let mut converted = Vec::with_capacity(positions.len());
        for (index, position) in positions.into_iter().enumerate() {
            if position.line == 0 || position.column == 0 {
                bail!(
                    "the coordinate manifest {} entry {} for {file:?} has {}:{}; coordinates are \
                     1-based, so a zero line or column is invalid",
                    path.display(),
                    index + 1,
                    position.line,
                    position.column
                );
            }
            converted.push(SourcePosition::new(position.line, position.column));
        }
        entries.insert(file, converted);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_positions_json_manifest_parses_in_file_order() {
        let text = br#"{
          "features/sampleFeatureH/src/main/ets/common/pages/SampleTimelinePage.ets": [
            {"line": 16, "column": 1},
            {"line": 17, "column": 28}
          ],
          "entry/src/main/ets/view/DemoComponent.ets": [{"line": 16, "column": 27}]
        }"#;
        let entries = parse(text, Path::new("positions.json")).unwrap();
        let names: Vec<&str> = entries.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "entry/src/main/ets/view/DemoComponent.ets",
                "features/sampleFeatureH/src/main/ets/common/pages/SampleTimelinePage.ets",
            ]
        );
        assert_eq!(
            entries["entry/src/main/ets/view/DemoComponent.ets"],
            [SourcePosition::new(16, 27)]
        );
        assert_eq!(entries.values().map(Vec::len).sum::<usize>(), 3);
    }

    #[test]
    fn malformed_manifests_are_refused_with_the_path_and_entry() {
        let path = Path::new("positions.json");
        for (text, needle) in [
            (b"[]".as_slice(), "not a JSON object"),
            (b"{}".as_slice(), "names no file"),
            (
                br#"{"a.ets": []}"#.as_slice(),
                "no coordinates for \"a.ets\"",
            ),
            (
                br#"{"a.ets": [{"line": 0, "column": 1}]}"#.as_slice(),
                "1-based",
            ),
            (
                br#"{"a.ets": [{"line": 1, "column": 0}]}"#.as_slice(),
                "1-based",
            ),
            (br#"{"a.ets": [{"line": 1}]}"#.as_slice(), "missing field"),
            (
                br#"{"a.ets": [{"line": 1, "column": 1, "offset": 0}]}"#.as_slice(),
                "unknown field",
            ),
            (
                br#"{"": [{"line": 1, "column": 1}]}"#.as_slice(),
                "empty file key",
            ),
            (
                br#"{"a.ets": [{"line": 1, "column": 1}], "a.ets": [{"line": 2, "column": 1}]}"#
                    .as_slice(),
                "duplicate file key",
            ),
        ] {
            let error = parse(text, path).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(needle), "{message:?} lacks {needle:?}");
        }
        let absolute = std::path::absolute("abs/a.ets").unwrap();
        let absolute_text = serde_json::json!({
            absolute.to_string_lossy(): [{"line": 1, "column": 1}]
        })
        .to_string();
        let error = parse(absolute_text.as_bytes(), path).unwrap_err();
        assert!(
            format!("{error:#}").contains("project-relative"),
            "{error:#}"
        );
    }

    #[test]
    fn a_duplicate_file_key_is_refused_with_its_path_and_key() {
        let text = br#"{
          "a.ets": [{"line": 1, "column": 1}],
          "a.ets": [{"line": 2, "column": 1}]
        }"#;
        let error = parse(text, Path::new("/tmp/positions.json")).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("/tmp/positions.json"), "{message}");
        assert!(
            message.contains("duplicate file key \"a.ets\""),
            "{message}"
        );
    }

    #[test]
    fn load_records_the_manifest_hash_and_rejects_a_missing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("positions.json");
        fs::write(&path, br#"{"a.ets": [{"line": 1, "column": 1}]}"#).unwrap();
        let manifest = load(&path).unwrap();
        assert_eq!(manifest.file_count(), 1);
        assert_eq!(manifest.point_count(), 1);
        assert_eq!(
            manifest.sha256,
            crate::identity::sha256_bytes(br#"{"a.ets": [{"line": 1, "column": 1}]}"#)
        );
        assert_eq!(
            manifest.size_bytes,
            br#"{"a.ets": [{"line": 1, "column": 1}]}"#.len() as u64
        );
        let points: Vec<SourcePoint> = manifest.points().collect();
        assert_eq!(
            points,
            [SourcePoint::new("a.ets", SourcePosition::new(1, 1))]
        );

        let error = load(&directory.path().join("missing.json")).unwrap_err();
        assert!(format!("{error:#}").contains("cannot read the coordinate manifest"));
    }
}
