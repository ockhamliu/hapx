//! The SDK table used by DevEco's UI-consistency lint rules.
//!
//! `ace-server` reads `previewer/common/resources/entry/resources.txt` and
//! maps each quoted resource value to its system-resource name. The
//! `colorConsistentWarning`, `vpSizeWarning`, and `vpAndPxSizeWarning` rules
//! only report a literal that appears in this table. Names owned by the
//! OpenHarmony and FA design systems are excluded by the reference before the
//! table is published.
//!
//! This module owns the verified relative path and parser. Loading stays in
//! `analysis::sys_table`, where the state owner already performs bounded SDK
//! reads and freezes their provenance.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The UI-consistency table relative to an OpenHarmony declaration root.
pub const CONSISTENT_RESOURCE_RELATIVE: &str = "../previewer/common/resources/entry/resources.txt";

/// The adapter revision recorded with every published table.
pub const CONSISTENT_RESOURCE_ADAPTER: &str = "deveco-consistent-resources/1";

/// The DevEco build whose table grammar was verified.
pub const CONSISTENT_RESOURCE_VERIFIED_IDE: &str = "26.0.0.851";

/// One value-to-resource entry from the SDK table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsistentResourceEntry {
    pub id: String,
    pub name: String,
}

/// Where the published value table came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsistentResourceSource {
    pub file: PathBuf,
    pub relative: &'static str,
    pub sha256: String,
    pub verified_ide: &'static str,
    pub adapter: &'static str,
    pub text: Arc<str>,
}

/// The immutable value table consumed by the ArkUI lint stage.
///
/// The reference keeps every entry for a repeated value and always uses the
/// first entry for the fix. Matching only needs identity, but retaining the
/// ordered list keeps that same deterministic choice and makes a future
/// quick-fix able to reuse this fact.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConsistentResources {
    by_value: BTreeMap<String, Vec<ConsistentResourceEntry>>,
    source: Option<ConsistentResourceSource>,
}

impl ConsistentResources {
    pub fn empty() -> ConsistentResources {
        ConsistentResources::default()
    }

    pub fn source(&self) -> Option<&ConsistentResourceSource> {
        self.source.as_ref()
    }

    pub fn is_empty(&self) -> bool {
        self.by_value.is_empty()
    }

    /// The reference's direct lookup, followed by its normalized size
    /// fallback (`12vp` -> `12.0vp`, `1px` -> `1.0px`).
    pub fn resolve(&self, value: &str) -> Option<&str> {
        self.by_value
            .get(value)
            .and_then(|entries| entries.first())
            .or_else(|| {
                let normalized = normalize_size(value)?;
                self.by_value
                    .get(&normalized)
                    .and_then(|entries| entries.first())
            })
            .map(|entry| entry.name.as_str())
    }

    /// Every resource name for `value`, in table order, duplicates included.
    ///
    /// The reference publishes one quick fix per table entry. Two records with
    /// the same value and name produce two identical actions, and a value with
    /// several resources lists them in the file's order; the fix list is a
    /// projection of the table, not a set.
    pub fn resolve_all(&self, value: &str) -> Vec<&str> {
        let entries = self.by_value.get(value).or_else(|| {
            let normalized = normalize_size(value)?;
            self.by_value.get(&normalized)
        });
        entries
            .map(|entries| entries.iter().map(|entry| entry.name.as_str()).collect())
            .unwrap_or_default()
    }

    pub fn with_source(
        entries: BTreeMap<String, Vec<ConsistentResourceEntry>>,
        source: ConsistentResourceSource,
    ) -> ConsistentResources {
        ConsistentResources {
            by_value: entries,
            source: Some(source),
        }
    }
}

/// Parse the verified table grammar.
///
/// The reference ignores lines that do not match its one-line record shape and
/// skips names beginning with `ohos_id` or `ohos_fa`. We do the same. A line
/// with a malformed value is ignored rather than turning the rest of a
/// user-owned SDK table into invented facts.
pub fn parse_consistent_resources(
    text: &str,
    file: &Path,
    sha256: impl Into<String>,
) -> ConsistentResources {
    let mut by_value: BTreeMap<String, Vec<ConsistentResourceEntry>> = BTreeMap::new();
    for line in text.lines() {
        let Some(entry) = parse_line(line) else {
            continue;
        };
        if entry.name.starts_with("ohos_id") || entry.name.starts_with("ohos_fa") {
            continue;
        }
        by_value
            .entry(entry.value)
            .or_default()
            .push(ConsistentResourceEntry {
                id: entry.id,
                name: entry.name,
            });
    }
    ConsistentResources::with_source(
        by_value,
        ConsistentResourceSource {
            file: file.to_path_buf(),
            relative: CONSISTENT_RESOURCE_RELATIVE,
            sha256: sha256.into(),
            verified_ide: CONSISTENT_RESOURCE_VERIFIED_IDE,
            adapter: CONSISTENT_RESOURCE_ADAPTER,
            text: Arc::from(text),
        },
    )
}

struct ParsedLine {
    id: String,
    value: String,
    name: String,
}

fn parse_line(line: &str) -> Option<ParsedLine> {
    let rest = line.strip_prefix("id:")?;
    let (id, rest) = rest.split_once(',')?;
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let rest = rest.trim_start();
    let (value, rest) = quoted(rest)?;
    let rest = rest.trim_start();
    let (name, _) = quoted(rest)?;
    if name.is_empty() {
        return None;
    }
    Some(ParsedLine {
        id: id.to_string(),
        value: value.to_string(),
        name: name.to_string(),
    })
}

fn quoted(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('\'')?;
    let end = text.find('\'')?;
    Some((&text[..end], &text[end + 1..]))
}

fn normalize_size(value: &str) -> Option<String> {
    let unit = value
        .strip_suffix("px")
        .or_else(|| value.strip_suffix("vp"))?;
    if unit.is_empty()
        || !unit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return None;
    }
    let number: f64 = unit.parse().ok()?;
    Some(format!("{number:.1}{}", value.get(value.len() - 2..)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "keyconfig:4:7\n\
        glasses\n\
        id:1, '#F1F3F5' 'background_color'\n\
        id:2, '#F1F3F5' 'surface_color'\n\
        id:3, '12.0vp' 'card_radius'\n\
        id:4, 'ohos_id_excluded' 'ohos_id_primary'\n";

    fn table() -> ConsistentResources {
        parse_consistent_resources(TABLE, Path::new("/sdk/resources.txt"), "digest")
    }

    #[test]
    fn duplicate_values_keep_reference_order() {
        let resources = table();
        assert_eq!(resources.resolve("#F1F3F5"), Some("background_color"));
        assert_eq!(resources.by_value["#F1F3F5"].len(), 2);
    }

    #[test]
    fn size_lookup_uses_the_reference_normalization() {
        assert_eq!(table().resolve("12vp"), Some("card_radius"));
        assert_eq!(table().resolve("12.0vp"), Some("card_radius"));
    }

    #[test]
    fn system_owned_names_are_excluded() {
        assert_eq!(table().resolve("ohos_id_excluded"), None);
    }

    #[test]
    fn malformed_records_are_ignored() {
        assert_eq!(table().resolve("ordinary"), None);
    }
}
