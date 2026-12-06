//! The SDK system-resource **table adapter**: where `sys.*` declarations are
//! published from, how their bytes are read, and what the load recorded.
//!
//! # Why this is an adapter and not a search
//!
//! The `sys.*` identity family ([`super::sys_raw`]) answers from a table the
//! **SDK** declares. shipped the identities, the pure index and the four
//! queries but never the seam that reads a table and publishes it, so the host
//! hard-coded `ResourceInputs::sys = None`. This module and
//! [`crate::analysis::sys_table`] close exactly that seam.
//!
//! The table's location is a **recorded fact**, never a search: the plan below
//! names, per SDK tree, the one relative path the verified build ships
//! (`<ets>/build-tools/ets-loader/sysResource.js` for OpenHarmony,
//! `<ets>/sysResource.js` for HMS), together with the SHA-256 of the exact bytes
//! the parser was verified against, the IDE build those bytes came from, and the
//! licensing basis. It is the same registration the configuration-schema
//! adapter uses (`config_lang::schema::registry`): a version-independent
//! relative path, a digest that pins the bytes, one `ADAPTER` revision that is
//! bumped when the plan changes shape, and an explicit refusal of every other
//! byte sequence. A file name that appears nowhere in the plan is never probed,
//! and no directory is enumerated to look for one.
//!
//! # Verified bytes, or an honest absence
//!
//! A table whose SHA-256 is not the recorded one is **not published**: the
//! parser's rules are not known to hold for bytes nobody verified, and guessing
//! that a structurally similar table means the same thing is exactly what this
//! repository refuses elsewhere. The sys surface then degrades to
//! [`ResourceCompleteness::Partial`](super::ResourceCompleteness::Partial) with
//! that reason recorded (a model with no declaration root at all stays
//! [`Missing`](super::ResourceCompleteness::Missing)) — never to "every system
//! resource is absent".
//!
//! The recorded digest is therefore the **version gate**: a different SDK build
//! ships different table bytes, so its table is refused until this plan records
//! (and a reviewer re-verifies) that build. [`SYS_TABLE_VERIFIED_IDE`] and
//! [`SYS_TABLE_VERIFIED_SDK`] name the build the recorded digests describe.
//!
//! # What this module owns, and what it does not
//!
//! It owns the plan, the budgets, the **pure** parser and the source record. It
//! reads nothing: [`crate::analysis::sys_table`] performs the load through the
//! state owner's [`crate::base_db::LoaderIo`] and folds the result into the
//! frozen [`SysResourceInputs`]. The two halves are the discovery/plan/execution
//! split the state owner needs, kept apart along the layer boundary that already
//! exists: the resource module owns the table's *rules*, the analysis loader
//! owns the *read*.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::consistent::ConsistentResources;
use crate::text::{TextPosition, TextRange};

use super::model::ResourceLimits;
use super::sys_raw::{
    SysProvenance, SysResourceDecl, SysResourceId, SysResourceInputs, SysResourceKind,
};

/// The adapter revision recorded in every [`SysTableSource`].
///
/// Bump it when the plan below changes shape (a different relative path, a
/// different set of trees, a different parser grammar); it is part of what the
/// load records, so a changed adapter is visible by inspection.
pub const SYS_TABLE_ADAPTER: &str = "deveco-sys-table/1";

/// The IDE build whose table bytes the plan's digests describe: every relative
/// path and every recorded SHA-256 below was checked against `26.0.0.851`, the
/// same build the configuration-schema adapter was verified against.
pub const SYS_TABLE_VERIFIED_IDE: &str = "26.0.0.851";

/// The platform the verified table bytes belong to. Recorded beside the IDE
/// build so a reader can tell which SDK a digest describes; it is **not** a
/// gate — a table's identity is its bytes, and the SDK model's own
/// `sdk-pkg.json` supplies the API level an answer reports.
pub const SYS_TABLE_VERIFIED_SDK: &str = "HarmonyOS 26.0.0 (API 26)";

/// The licensing basis recorded for table bytes: they are read in place from
/// the user's own installation and are never bundled or redistributed.
pub const SYS_TABLE_LICENSE: &str = "read from your own installation; not redistributed by hapx";

/// Which of the SDK's two declaration trees a table belongs to.
///
/// The names are the SDK layout's, and the order is the one the SDK model
/// merges packages in: OpenHarmony first, HMS second. A name both trees declare
/// keeps the OpenHarmony declaration as the resolved one and retains the HMS
/// declaration as a variant, exactly as the SDK model treats a same-named
/// package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SysTableTree {
    /// `<ets>/build-tools/ets-loader/sysResource.js`.
    OpenHarmony,
    /// `<ets>/sysResource.js`.
    Hms,
}

impl SysTableTree {
    /// Every tree the plan reads, in precedence order.
    pub const ALL: &'static [SysTableTree] = &[SysTableTree::OpenHarmony, SysTableTree::Hms];

    /// The lower-case spelling a log line and a source record use.
    pub const fn name(self) -> &'static str {
        match self {
            SysTableTree::OpenHarmony => "openharmony",
            SysTableTree::Hms => "hms",
        }
    }

    /// The table's path relative to one declaration root of this tree.
    pub const fn relative(self) -> &'static str {
        match self {
            SysTableTree::OpenHarmony => "build-tools/ets-loader/sysResource.js",
            SysTableTree::Hms => "sysResource.js",
        }
    }

    /// The SDK directory that owns this tree's declaration root.
    ///
    /// `SdkModel` records roots in precedence order but does not label their
    /// tree, so the loader asks this name to pair a plan entry with the roots
    /// that can hold it (`<base>/openharmony/ets`, `<base>/hms/ets`). It is a
    /// lookup on the model's recorded paths, never a directory walk.
    pub const fn root_dir(self) -> &'static str {
        match self {
            SysTableTree::OpenHarmony => "openharmony",
            SysTableTree::Hms => "hms",
        }
    }
}

/// One plan entry: a tree's relative path and the SHA-256 its bytes must have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysTableEntry {
    pub tree: SysTableTree,
    /// The exact path relative to a declaration root of [`tree`](Self::tree).
    pub relative: &'static str,
    /// The lowercase hex SHA-256 of the verified bytes. The table is published
    /// only when the bytes read at `relative` hash to exactly this value.
    pub expected_sha256: String,
}

impl SysTableEntry {
    /// A plan entry for `tree`, requiring the bytes to hash to `sha256`.
    ///
    /// The digest is the version gate: production records the verified build's
    /// bytes in [`SysTablePlan::verified`], while a hermetic test records its
    /// fixture's own digest so the loader's real verification runs against
    /// bytes the test controls.
    pub fn new(tree: SysTableTree, sha256: impl Into<String>) -> SysTableEntry {
        let expected_sha256 = sha256.into();
        assert_eq!(
            expected_sha256.len(),
            64,
            "a recorded table SHA-256 is 64 lowercase hex characters"
        );
        SysTableEntry {
            tree,
            relative: tree.relative(),
            expected_sha256,
        }
    }
}

/// The recorded adapter table (see [`SYS_TABLE_ADAPTER`]).
///
/// Production always uses [`verified`](Self::verified); a hermetic test builds
/// its own plan through [`new`](Self::new) so the loader's digest verification
/// is exercised against the fixture's bytes rather than the user's installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysTablePlan {
    entries: Vec<SysTableEntry>,
}

impl SysTablePlan {
    /// The verified plan: the bytes of `26.0.0.851`'s two tables.
    pub fn verified() -> SysTablePlan {
        SysTablePlan {
            entries: vec![
                SysTableEntry::new(
                    SysTableTree::OpenHarmony,
                    "32bd234b5cf7a1d86ce7deac85d745c6b5b86fdbe688be67239ef63e4cfe672b",
                ),
                SysTableEntry::new(
                    SysTableTree::Hms,
                    "36a32f78a0f67b09d7080eaf552f953e9bccaacce503dfbd24f81d32d6bb9846",
                ),
            ],
        }
    }

    /// An explicit plan. A hermetic test records its fixture's digest here, so
    /// the success path runs the same verification production runs.
    pub fn new(entries: Vec<SysTableEntry>) -> SysTablePlan {
        SysTablePlan { entries }
    }

    pub fn entries(&self) -> &[SysTableEntry] {
        &self.entries
    }
}

impl Default for SysTablePlan {
    fn default() -> SysTablePlan {
        SysTablePlan::verified()
    }
}

/// The bounds one table load observes.
///
/// Every bound that trips records a reason and leaves the surface
/// [`Partial`](super::ResourceCompleteness::Partial): a truncated read is never
/// presented as the whole table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysTableLimits {
    /// Declaration roots examined for tables. A model with more roots is cut
    /// here, and the answer says so.
    pub max_roots: usize,
    /// Table files read by one load.
    pub max_tables: usize,
    /// Bytes of one table file. A larger file is refused **before** its content
    /// is read when the provider can answer its size.
    pub max_file_bytes: u64,
    /// Declarations published by one load; the index's own declaration budget
    /// is the same number, so this bound is the one that trips first.
    pub max_declarations: usize,
}

impl Default for SysTableLimits {
    fn default() -> SysTableLimits {
        SysTableLimits {
            // An installed platform has two declaration trees; a few more would
            // still be the same bounded layout, not a search.
            max_roots: 8,
            max_tables: 8,
            // The verified OpenHarmony table is 324,305 bytes (HMS is 11,023);
            // 2 MiB leaves room for a future build without letting a
            // pathological file reach the parser.
            max_file_bytes: 2 * 1024 * 1024,
            max_declarations: ResourceLimits::default().max_declarations,
        }
    }
}

/// Where one published table came from: the traceable source record.
///
/// This is what "the table was loaded" means in a log or a test — the absolute
/// file, the plan's relative spelling, the SDK/API it was read at, the digest
/// that was verified, the IDE build the plan was verified against, the adapter
/// revision and the licensing basis. It is recorded for every table a load
/// publishes; a table that failed verification produces a warning instead and
/// no source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysTableSource {
    pub tree: SysTableTree,
    /// The absolute path the bytes were read from.
    pub file: PathBuf,
    /// The plan's exact relative spelling below the declaration root.
    pub relative: &'static str,
    /// The SDK model's stable identity (root basename plus a surface digest).
    pub sdk: String,
    /// The SDK model's API level, when its `sdk-pkg.json` carried one.
    pub api: Option<u32>,
    /// The verified lowercase hex SHA-256 of the bytes.
    pub sha256: String,
    /// The IDE build whose layout/digest plan accepted these bytes
    /// ([`SYS_TABLE_VERIFIED_IDE`]); `adapter` + this pair name the verified
    /// registration, exactly as the configuration-schema identity does.
    pub verified_ide: &'static str,
    pub adapter: &'static str,
    pub license: &'static str,
    /// The verified text itself.
    ///
    /// Kept beside the declarations so a `sys_definition` answer can project
    /// the declaration's byte range into the protocol's line/character range
    /// at query time without a provider read: the table's file lives in the
    /// SDK, not in the project the snapshot publishes, so `text_for_path` can
    /// never answer for it.
    pub text: Arc<str>,
}

/// The result of one table load.
///
/// `inputs` is what the host publishes into `ResourceInputs::sys`: `Some` with
/// the declarations and the reasons the surface is short, or `None` when there
/// was no SDK declaration root to attempt at all (the honest `Missing` state).
/// An installed SDK whose table is missing, unreadable, unverified or
/// over-budget still publishes `Some` with an empty/short declaration list and
/// the reasons, because that surface is *attempted but unproven* — a `Partial`,
/// not an unknown. `warnings` are the load's one-line diagnosis for the log,
/// whether or not a table was published; they mirror every reason `inputs`
/// carries.
#[derive(Debug, Clone)]
pub struct SysTableLoad {
    pub inputs: Option<SysResourceInputs>,
    pub sources: Vec<SysTableSource>,
    pub warnings: Vec<String>,
    /// The UI-consistency value table read from the same OpenHarmony SDK tree.
    /// An absent table is empty, so the related lint rules stay silent.
    pub consistent_resources: Arc<ConsistentResources>,
}

impl SysTableLoad {
    /// A load that published nothing, for a model with no declaration root (a
    /// missing SDK is the normal case, not an error worth a warning line).
    pub fn unpublished() -> SysTableLoad {
        SysTableLoad {
            inputs: None,
            sources: Vec::new(),
            warnings: Vec::new(),
            consistent_resources: Arc::new(ConsistentResources::empty()),
        }
    }

    /// The source record for the declaration file `file`, when this load
    /// published that table.
    pub fn source_for(&self, file: &Path) -> Option<&SysTableSource> {
        self.sources.iter().find(|source| source.file == file)
    }

    /// A process-local hash of what this load published: the verified source
    /// records (path + digest), the warnings and the shape of the declarations.
    ///
    /// Same verified bytes and same plan parse to the same declarations
    /// deterministically, so two equal fingerprints answer every `sys.*`
    /// question alike. A load compares this reading with the previous one to
    /// decide whether an out-of-band table change must invalidate the host; the
    /// numeric value is never persisted or reported.
    pub(crate) fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for source in &self.sources {
            source.tree.hash(&mut hasher);
            source.file.hash(&mut hasher);
            source.relative.hash(&mut hasher);
            source.sdk.hash(&mut hasher);
            source.api.hash(&mut hasher);
            source.sha256.hash(&mut hasher);
            source.verified_ide.hash(&mut hasher);
            source.adapter.hash(&mut hasher);
            source.license.hash(&mut hasher);
        }
        if let Some(source) = self.consistent_resources.source() {
            source.file.hash(&mut hasher);
            source.relative.hash(&mut hasher);
            source.sha256.hash(&mut hasher);
            source.verified_ide.hash(&mut hasher);
            source.adapter.hash(&mut hasher);
        }
        self.consistent_resources.is_empty().hash(&mut hasher);
        self.warnings.hash(&mut hasher);
        match &self.inputs {
            Some(inputs) => {
                true.hash(&mut hasher);
                inputs.declarations.len().hash(&mut hasher);
                inputs.degraded.hash(&mut hasher);
            }
            None => false.hash(&mut hasher),
        }
        hasher.finish()
    }
}

/// Parse one verified table into declarations with their exact name ranges.
///
/// The grammar is the verified build's shape and nothing else:
///
/// ```text
/// module.exports.sys = {
///     color: {
///         ohos_id_color_foreground: 125829120,
///         ...
///     },
///     ...
/// }
/// ```
///
/// A kind outside [`SysResourceKind`] (`plural` in the verified build) is
/// parsed structurally and **not** published: fixed the identity family to
/// six kinds, and a kind it does not own is out of scope rather than a
/// truncation. Any other shape — a quoted value, a nested object, a missing
/// brace, a header this adapter was not verified against — is an error, not a
/// best-effort guess: the caller drops the table and records why.
///
/// `name_range` is the half-open **byte** range of the name token inside `file`,
/// which is what `sys_definition` projects to a selection.
pub fn parse_sys_table(
    text: &str,
    file: &Path,
    provenance: &SysProvenance,
) -> Result<Vec<SysResourceDecl>, String> {
    const HEADER: &str = "module.exports.sys = {";

    let mut declarations = Vec::new();
    // `None` outside a kind block; `Some(kind)` inside one, where `kind` is the
    // owned kind or `None` for a structural block this identity family does not
    // publish.
    let mut inside: Option<Option<SysResourceKind>> = None;
    let mut saw_header = false;
    let mut saw_end = false;
    let mut offset = 0usize;

    for (index, raw) in text.split_inclusive('\n').enumerate() {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let start = offset;
        offset += raw.len();
        let content = line.trim_end();
        if content.trim().is_empty() {
            continue;
        }
        if !saw_header {
            if content.trim() == HEADER {
                saw_header = true;
                continue;
            }
            return Err(format!(
                "line {}: the table does not start with `{HEADER}`",
                index + 1
            ));
        }
        if saw_end {
            return Err(format!(
                "line {}: content after the table's closing brace",
                index + 1
            ));
        }
        match inside {
            Some(kind) => {
                if let Some((name, value)) = parse_entry(content) {
                    if let Some(kind) = kind {
                        let name_start = start + (content.len() - content.trim_start().len());
                        declarations.push(SysResourceDecl {
                            id: SysResourceId::new(kind, name),
                            file: Some(file.to_path_buf()),
                            name_range: TextRange::new(
                                TextPosition::new(name_start as u32),
                                TextPosition::new((name_start + name.len()) as u32),
                            ),
                            value: Some(value.to_string()),
                            provenance: provenance.clone(),
                        });
                    }
                    continue;
                }
                if matches!(content, "    }" | "    },") {
                    inside = None;
                    continue;
                }
                return Err(format!(
                    "line {}: expected `name: id,` or the kind block's closing brace",
                    index + 1
                ));
            }
            None => {
                if let Some(key) = parse_block_open(content) {
                    inside = Some(SysResourceKind::from_key(key));
                    continue;
                }
                if matches!(content, "}" | "};") {
                    saw_end = true;
                    continue;
                }
                return Err(format!(
                    "line {}: expected a `<kind>: {{` block or the table's closing brace",
                    index + 1
                ));
            }
        }
    }

    if !saw_header {
        return Err("the table is empty".to_string());
    }
    if inside.is_some() {
        return Err("a kind block is not closed".to_string());
    }
    if !saw_end {
        return Err("the table is not closed".to_string());
    }
    Ok(declarations)
}

/// `<kind>: {` at exactly one indentation level, or `None`.
fn parse_block_open(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("    ")?;
    if rest.starts_with(' ') {
        return None;
    }
    let key = rest.strip_suffix(": {")?;
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(key)
}

/// `name: <decimal id>` (with an optional trailing comma) at exactly two
/// indentation levels, or `None`.
fn parse_entry(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("        ")?;
    if rest.starts_with(' ') {
        return None;
    }
    let rest = rest.strip_suffix(',').unwrap_or(rest);
    let (name, value) = rest.split_once(": ")?;
    if name.is_empty() || name.contains(char::is_whitespace) || name.contains(':') {
        return None;
    }
    if value.is_empty() || !value.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((name, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provenance() -> SysProvenance {
        SysProvenance {
            sdk: "fixture:1".to_string(),
            api: Some(26),
        }
    }

    const TABLE: &str = r"module.exports.sys = {
    color: {
        present: 1,
        other_color: 2
    },
    plural: {
        not_owned: 3
    },
    string: {
        name: 4
    }
}
";

    #[test]
    fn a_verified_shape_parses_with_exact_name_ranges() {
        let path = Path::new("/sdk/openharmony/ets/build-tools/ets-loader/sysResource.js");
        let declarations = parse_sys_table(TABLE, path, &provenance()).expect("parses");
        assert_eq!(
            declarations.len(),
            3,
            "the unowned `plural` kind is not published"
        );
        assert_eq!(
            declarations[0].id,
            SysResourceId::new(SysResourceKind::Color, "present")
        );
        assert_eq!(declarations[0].value.as_deref(), Some("1"));
        assert_eq!(declarations[0].file.as_deref(), Some(path));
        let text = TABLE.as_bytes();
        let range = declarations[0].name_range;
        assert_eq!(
            &text[usize::from(range.start())..usize::from(range.end())],
            b"present",
            "the range selects the name token, not the line"
        );
        assert_eq!(declarations[2].id.name, "name");
    }

    #[test]
    fn a_malformed_table_is_an_error_never_a_partial_parse() {
        let path = Path::new("/sdk/t.js");
        for (label, text) in [
            ("no header", "color: {\n        a: 1\n    }\n}\n"),
            (
                "unclosed",
                "module.exports.sys = {\n    color: {\n        a: 1\n",
            ),
            (
                "quoted value",
                "module.exports.sys = {\n    color: {\n        a: \"x\"\n    }\n}\n",
            ),
            ("trailing junk", "module.exports.sys = {\n}\nmore\n"),
            (
                "unindented entry",
                "module.exports.sys = {\n    color: {\n    a: 1\n    }\n}\n",
            ),
        ] {
            assert!(
                parse_sys_table(text, path, &provenance()).is_err(),
                "{label} must not parse"
            );
        }
    }

    #[test]
    fn an_empty_table_is_valid_and_publishes_nothing() {
        let path = Path::new("/sdk/t.js");
        let declarations =
            parse_sys_table("module.exports.sys = {\n}\n", path, &provenance()).expect("parses");
        assert!(declarations.is_empty());
    }

    #[test]
    fn non_ascii_and_emoji_names_keep_exact_byte_ranges() {
        let path = Path::new("/sdk/t.js");
        let table = "module.exports.sys = {\n    color: {\n        café_名前: 1,\n        🚀_icon: 2\n    }\n}\n";
        let declarations = parse_sys_table(table, path, &provenance()).expect("parses");
        assert_eq!(declarations.len(), 2);
        let bytes = table.as_bytes();
        for (declaration, name) in declarations.iter().zip(["café_名前", "🚀_icon"]) {
            assert_eq!(declaration.id.name, name);
            assert_eq!(
                &bytes[usize::from(declaration.name_range.start())
                    ..usize::from(declaration.name_range.end())],
                name.as_bytes(),
                "the range selects the exact UTF-8 name token"
            );
        }
    }

    #[test]
    fn windows_line_endings_are_accepted_and_ranges_stay_exact() {
        let path = Path::new("/sdk/t.js");
        let table =
            "module.exports.sys = {\r\n    color: {\r\n        crlf_name: 1\r\n    }\r\n}\r\n";
        let declarations = parse_sys_table(table, path, &provenance()).expect("parses");
        assert_eq!(declarations.len(), 1);
        let range = declarations[0].name_range;
        assert_eq!(
            &table.as_bytes()[usize::from(range.start())..usize::from(range.end())],
            b"crlf_name"
        );
    }

    #[test]
    fn duplicate_names_are_kept_as_separate_declarations() {
        let path = Path::new("/sdk/t.js");
        let table =
            "module.exports.sys = {\n    color: {\n        same: 1,\n        same: 2\n    }\n}\n";
        let declarations = parse_sys_table(table, path, &provenance()).expect("parses");
        assert_eq!(declarations.len(), 2);
        assert_ne!(declarations[0].name_range, declarations[1].name_range);
        assert_eq!(declarations[0].id, declarations[1].id);
        assert_eq!(declarations[0].value.as_deref(), Some("1"));
        assert_eq!(declarations[1].value.as_deref(), Some("2"));
    }

    #[test]
    fn a_kind_block_outside_the_owned_family_is_structural() {
        // `plural` is the verified build's unowned block; a case variant is the
        // same failure-closed shape. Neither is published, and neither makes
        // the rest of the table an error.
        let path = Path::new("/sdk/t.js");
        let table = "module.exports.sys = {\n    color: {\n        kept: 1\n    },\n    plural: {\n        dropped: 2\n    },\n    Color: {\n        also_dropped: 3\n    }\n}\n";
        let declarations = parse_sys_table(table, path, &provenance()).expect("parses");
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0].id.name, "kept");
    }

    #[test]
    fn the_verified_plan_records_both_trees() {
        let plan = SysTablePlan::verified();
        assert_eq!(plan.entries().len(), 2);
        assert_eq!(plan.entries()[0].tree, SysTableTree::OpenHarmony);
        assert_eq!(
            plan.entries()[0].relative,
            "build-tools/ets-loader/sysResource.js"
        );
        assert_eq!(plan.entries()[1].tree, SysTableTree::Hms);
        assert_eq!(plan.entries()[1].relative, "sysResource.js");
    }
}
