//! Load the frozen JSON syntax corpora used by independent semantic tests.

use std::{fs, path::Path};

use anyhow::{Context as _, Result};
use serde::Deserialize;

/// Positive ArkTS/ArkUI samples.
pub const POSITIVE_MANIFEST: &str = "positive_syntax_cases.json";
/// Malformed and recovery samples.
pub const RECOVERY_MANIFEST: &str = "syntax_cases.json";

/// One source sample from a frozen manifest.
#[derive(Clone, Debug, Deserialize)]
pub struct LegacyCorpusCase {
    pub id: String,
    pub category: String,
    pub source: String,
}

#[derive(Deserialize)]
struct LegacyCorpus {
    cases: Vec<LegacyCorpusCase>,
}

/// Load one corpus from a syntax-reference directory.
pub fn load(root: &Path, manifest: &str) -> Result<Vec<LegacyCorpusCase>> {
    let path = root.join(manifest);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("failed to read the syntax corpus {}", path.display()))?;
    let corpus: LegacyCorpus = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse the syntax corpus {}", path.display()))?;
    Ok(corpus.cases)
}
