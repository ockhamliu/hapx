//! Manifest permission names: the bundled HAPX permission catalog, completion
//! and hover for `module.requestPermissions[].name`.
//!
//! The catalog is curated HAPX data bundled in `crates/arkts/lsp/data`.
//! [`PermissionCatalog::parse`] validates the envelope and every entry, so a
//! malformed bundled file becomes an **unavailable** catalog instead of a
//! partial, confidently-wrong list.
//!
//! # Scope
//!
//! Only the string **value** of `module.requestPermissions[].name` in a
//! `module.json5` is a permission-name field. The field is recognised from the
//! lossless CST's key path, never from a string's contents, so `reason`,
//! `usedScene`, ability names, a `name` key, and every other string keep their
//! own schema/resource answers. The Stage `module` wrapper and the flat
//! compatibility body are both accepted, matching the manifest parser.
//!
//! # Unknown names
//!
//! A name the catalog does not carry is not completed and has no hover. No
//! diagnostic is invented either: the catalog's scope is narrower
//! than the set of names the platform may accept, and "not in this catalog" is
//! not "invalid".
//!
//! # Declared candidates
//!
//! A permission already declared elsewhere in the same array is still offered,
//! because the entries carry independent `reason`/`usedScene` facts and hiding
//! a name would make the candidate list depend on unrelated entries. Its item
//! says `already declared` instead.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, OnceLock};

use serde::Deserialize;

use super::model::{
    CompletionCompleteness, CompletionKind, CompletionOutcome, ConfigCompletion, ConfigRole,
    Degraded, HoverOutcome,
};
use super::schema::evaluate::Caret;
use super::syntax::Cst;
use crate::text::TextPosition;

/// The JSON envelope shape this loader understands.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

/// The bundled catalog, compiled into the server so an offline project still
/// completes and describes permission names.
pub const BUNDLED_CATALOG: &str = include_str!("../../data/permissions.json");

/// A defensive bound for one completion answer. The bundled catalog is smaller
/// than this; a future catalog that grows past it reports `isIncomplete`
/// instead of silently truncating.
const MAX_COMPLETION_ITEMS: usize = 1024;

/// One permission's catalog facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionEntry {
    pub name: String,
    /// Optional HAPX-authored prose. The bundled catalog currently leaves
    /// descriptions out and relies on the factual fields below.
    pub description: Option<String>,
    pub level: String,
    pub grant_mode: String,
    pub since: Option<u32>,
    pub certificate_based_authorization: Option<bool>,
    pub supported_devices: Option<String>,
    pub deprecated_from: Option<u32>,
    pub deprecated_since: Option<u32>,
    pub substitute: Option<String>,
    pub notes: Vec<CatalogNote>,
}

/// An additional catalog note (availability, prerequisites, and so on).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogNote {
    pub label: String,
    pub value: String,
}

/// The catalog's own identity: the JSON shape and the bundled data snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogMetadata {
    pub schema_version: u32,
    pub catalog_version: String,
}

/// The validated permission catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionCatalog {
    metadata: Option<CatalogMetadata>,
    entries: BTreeMap<String, PermissionEntry>,
    unavailable: Option<String>,
}

impl PermissionCatalog {
    /// The process-wide bundled catalog.
    ///
    /// Parsing happens once; a broken bundled file yields an unavailable
    /// catalog whose reason is observable, never a panic and never an empty
    /// "complete" answer.
    pub fn bundled() -> Arc<PermissionCatalog> {
        static BUNDLED: OnceLock<Arc<PermissionCatalog>> = OnceLock::new();
        Arc::clone(BUNDLED.get_or_init(|| {
            Arc::new(
                PermissionCatalog::parse(BUNDLED_CATALOG).unwrap_or_else(|error| {
                    PermissionCatalog::unavailable(format!(
                        "bundled permission catalog is invalid: {error}"
                    ))
                }),
            )
        }))
    }

    /// Validate and build a catalog from its JSON representation.
    pub fn parse(text: &str) -> Result<PermissionCatalog, CatalogError> {
        let raw: RawCatalog =
            serde_json::from_str(text).map_err(|error| CatalogError::new(error.to_string()))?;
        if raw.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(CatalogError::new(format!(
                "unsupported catalog schema version {} (expected {CATALOG_SCHEMA_VERSION})",
                raw.schema_version
            )));
        }
        if raw.catalog_version.trim().is_empty() {
            return Err(CatalogError::new("catalogVersion is empty"));
        }
        if raw.permissions.is_empty() {
            return Err(CatalogError::new("permissions is empty"));
        }

        let mut entries = BTreeMap::new();
        for raw in raw.permissions {
            let entry = raw.into_entry()?;
            if entries.insert(entry.name.clone(), entry.clone()).is_some() {
                return Err(CatalogError::new(format!(
                    "duplicate permission name {}",
                    entry.name
                )));
            }
        }
        Ok(PermissionCatalog {
            metadata: Some(CatalogMetadata {
                schema_version: raw.schema_version,
                catalog_version: raw.catalog_version,
            }),
            entries,
            unavailable: None,
        })
    }

    /// An explicitly unavailable catalog. Completion answers
    /// `CompletionCompleteness::Unavailable` and hover answers nothing; the
    /// reason travels in [`Degraded::Catalog`].
    pub fn unavailable(reason: impl Into<String>) -> PermissionCatalog {
        PermissionCatalog {
            metadata: None,
            entries: BTreeMap::new(),
            unavailable: Some(reason.into()),
        }
    }

    pub fn is_available(&self) -> bool {
        self.unavailable.is_none()
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    pub fn metadata(&self) -> Option<&CatalogMetadata> {
        self.metadata.as_ref()
    }

    pub fn entries(&self) -> impl Iterator<Item = &PermissionEntry> {
        self.entries.values()
    }

    pub fn get(&self, name: &str) -> Option<&PermissionEntry> {
        self.entries.get(name)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The markdown hover for one entry, including its catalog fields and the
    /// catalog version.
    pub fn render_markdown(&self, entry: &PermissionEntry) -> String {
        let mut markdown = String::new();
        markdown.push_str("**");
        markdown.push_str(&entry.name);
        markdown.push_str("**\n\n");
        if let Some(description) = &entry.description
            && !description.trim().is_empty()
        {
            markdown.push_str(description);
            markdown.push_str("\n\n");
        }
        markdown.push_str("- Permission level: `");
        markdown.push_str(&entry.level);
        markdown.push_str("`\n- Authorization mode: `");
        markdown.push_str(&entry.grant_mode);
        markdown.push_str("`\n");
        if let Some(since) = entry.since {
            markdown.push_str(&format!("- Valid since: `{since}`\n"));
        }
        if let Some(certificate) = entry.certificate_based_authorization {
            markdown.push_str(&format!(
                "- Certificate-based authorization: `{certificate}`\n"
            ));
        }
        if let Some(devices) = &entry.supported_devices {
            markdown.push_str("- Supported devices: ");
            markdown.push_str(devices);
            markdown.push('\n');
        }
        if let Some(from) = entry.deprecated_from {
            markdown.push_str(&format!("- Deprecated from: `{from}`\n"));
        }
        if let Some(since) = entry.deprecated_since {
            markdown.push_str(&format!("- Deprecated since: `{since}`\n"));
        }
        if let Some(substitute) = &entry.substitute {
            markdown.push_str("- Substitute: ");
            markdown.push_str(substitute);
            markdown.push('\n');
        }
        for note in &entry.notes {
            markdown.push_str("\n**");
            markdown.push_str(&note.label);
            markdown.push_str("**\n\n");
            markdown.push_str(&note.value);
            markdown.push('\n');
        }
        if let Some(metadata) = &self.metadata {
            markdown.push_str("\n---\n\nCatalog: `");
            markdown.push_str(&metadata.catalog_version);
            markdown.push_str("`\n");
        } else {
            markdown.push('\n');
        }
        markdown
    }
}

/// A malformed or unsupported catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogError {
    message: String,
}

impl CatalogError {
    fn new(message: impl Into<String>) -> CatalogError {
        CatalogError {
            message: message.into(),
        }
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CatalogError {}

/// The permission-name field the caret is in, with the array path needed to
/// detect already-declared names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PermissionNameField {
    array_path: Vec<String>,
    index: usize,
}

impl PermissionNameField {
    fn at(role: ConfigRole, path: &[String]) -> Option<PermissionNameField> {
        if role != ConfigRole::ModuleManifest {
            return None;
        }
        let (array_path, index) = match path {
            [module, collection, index, name]
                if module == "module" && collection == "requestPermissions" && name == "name" =>
            {
                (vec![module.clone(), collection.clone()], index)
            }
            [collection, index, name] if collection == "requestPermissions" && name == "name" => {
                (vec![collection.clone()], index)
            }
            _ => return None,
        };
        Some(PermissionNameField {
            array_path,
            index: index.parse().ok()?,
        })
    }

    /// Every `name` string declared by the other entries of this array.
    fn declared_names(&self, cst: &Cst) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let Some(array) = cst.value_at_path(&self.array_path) else {
            return names;
        };
        for (index, item) in cst.array_items(array).into_iter().enumerate() {
            if index == self.index {
                continue;
            }
            let Some(member) = cst.member(item, "name") else {
                continue;
            };
            let Some(value) = cst.member_value(member) else {
                continue;
            };
            let Some(decoded) = cst.decoded(value) else {
                continue;
            };
            names.insert(decoded.value.clone());
        }
        names
    }
}

/// Completion for a permission-name **value**, when the caret is in one.
///
/// `None` means the caret is not in a permission-name value and the caller's
/// other stages keep their own answer. `Some` claims the position even when the
/// answer is empty, unavailable or truncated, so a schema's generic string
/// completion cannot fill the gap with a value the catalog does not support.
pub fn completion(
    cst: &Cst,
    role: ConfigRole,
    offset: TextPosition,
    catalog: &PermissionCatalog,
) -> Option<CompletionOutcome> {
    let caret = Caret::at(cst, offset);
    if caret.key || caret.quote().is_none() {
        return None;
    }
    let field = PermissionNameField::at(role, &caret.path)?;
    if let Some(reason) = catalog.unavailable_reason() {
        return Some(CompletionOutcome::unavailable(Degraded::Catalog {
            reason: reason.to_owned(),
        }));
    }
    let declared = field.declared_names(cst);
    let prefix = caret.prefix();
    let mut items = Vec::new();
    let mut truncated = false;
    for entry in catalog.entries() {
        if !entry.name.starts_with(prefix) {
            continue;
        }
        if items.len() >= MAX_COMPLETION_ITEMS {
            truncated = true;
            break;
        }
        let already_declared = declared.contains(&entry.name);
        items.push(ConfigCompletion {
            label: entry.name.clone(),
            kind: CompletionKind::EnumMember,
            detail: detail(entry, already_declared),
            documentation: Some(documentation(catalog, entry, already_declared)),
            insert_text: entry.name.clone(),
            insert_text_is_snippet: false,
            replace: caret.replace(),
            sort_text: format!("2{}", entry.name),
        });
    }
    let mut outcome = CompletionOutcome {
        items,
        completeness: if truncated {
            CompletionCompleteness::Truncated
        } else {
            CompletionCompleteness::Complete
        },
        degraded: Vec::new(),
    };
    if truncated {
        outcome.degraded.push(Degraded::Budget {
            what: "permission completion",
            limit: MAX_COMPLETION_ITEMS,
        });
    }
    Some(outcome)
}

/// Hover for a known permission-name **value**, when the caret is in one.
///
/// An unknown name returns `None`: the schema's string description remains the
/// honest answer, and the catalog never invents documentation.
pub fn hover(
    cst: &Cst,
    role: ConfigRole,
    offset: TextPosition,
    catalog: &PermissionCatalog,
) -> Option<HoverOutcome> {
    let caret = Caret::at(cst, offset);
    if caret.key || caret.quote().is_none() {
        return None;
    }
    PermissionNameField::at(role, &caret.path)?;
    let node = cst.node_at(offset)?;
    let decoded = cst.decoded(node)?;
    let entry = catalog.get(&decoded.value)?;
    Some(HoverOutcome {
        markdown: catalog.render_markdown(entry),
        range: caret.hover_range(),
    })
}

fn detail(entry: &PermissionEntry, already_declared: bool) -> Option<String> {
    let mut parts = vec![entry.level.clone(), entry.grant_mode.clone()];
    if let Some(since) = entry.since {
        parts.push(format!("since {since}"));
    }
    if already_declared {
        parts.push("already declared".to_owned());
    }
    Some(parts.join(" · "))
}

fn documentation(
    catalog: &PermissionCatalog,
    entry: &PermissionEntry,
    already_declared: bool,
) -> String {
    let mut markdown = catalog.render_markdown(entry);
    if already_declared {
        markdown.push_str("\nThis permission is already declared in this module manifest.\n");
    }
    markdown
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCatalog {
    schema_version: u32,
    catalog_version: String,
    permissions: Vec<RawPermission>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPermission {
    name: String,
    #[serde(default)]
    description: Option<String>,
    level: String,
    grant_mode: String,
    #[serde(default)]
    since: Option<u32>,
    #[serde(default)]
    certificate_based_authorization: Option<bool>,
    #[serde(default)]
    supported_devices: Option<String>,
    #[serde(default)]
    deprecated_from: Option<u32>,
    #[serde(default)]
    deprecated_since: Option<u32>,
    #[serde(default)]
    substitute: Option<String>,
    #[serde(default)]
    notes: Vec<RawNote>,
}

impl RawPermission {
    fn into_entry(self) -> Result<PermissionEntry, CatalogError> {
        if !self.name.starts_with("ohos.permission.") || self.name.chars().any(char::is_whitespace)
        {
            return Err(CatalogError::new(format!(
                "invalid permission name {:?}",
                self.name
            )));
        }
        if let Some(description) = &self.description
            && description.trim().is_empty()
        {
            return Err(CatalogError::new(format!(
                "{} has an empty description",
                self.name
            )));
        }
        if self.level.trim().is_empty() || self.grant_mode.trim().is_empty() {
            return Err(CatalogError::new(format!(
                "{} has no level or grant mode",
                self.name
            )));
        }
        let notes = self
            .notes
            .into_iter()
            .map(|note| {
                if note.label.trim().is_empty() || note.value.trim().is_empty() {
                    return Err(CatalogError::new(format!(
                        "{} has an empty note",
                        self.name
                    )));
                }
                Ok(CatalogNote {
                    label: note.label,
                    value: note.value,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(PermissionEntry {
            name: self.name,
            description: self.description,
            level: self.level,
            grant_mode: self.grant_mode,
            since: self.since,
            certificate_based_authorization: self.certificate_based_authorization,
            supported_devices: self.supported_devices,
            deprecated_from: self.deprecated_from,
            deprecated_since: self.deprecated_since,
            substitute: self.substitute,
            notes,
        })
    }
}

#[derive(Debug, Deserialize)]
struct RawNote {
    label: String,
    value: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_catalog_is_versioned_and_well_formed() {
        const EXPECTED_PERMISSIONS: usize = 782;
        let catalog = PermissionCatalog::bundled();
        assert!(
            catalog.is_available(),
            "bundled catalog: {:?}",
            catalog.unavailable_reason()
        );
        let metadata = catalog.metadata().expect("bundled metadata");
        assert_eq!(metadata.schema_version, CATALOG_SCHEMA_VERSION);
        assert_eq!(metadata.catalog_version, "hapx-permissions/1");
        assert_eq!(
            catalog.len(),
            EXPECTED_PERMISSIONS,
            "the bundled catalog's exact size is part of its identity"
        );
        assert_eq!(
            catalog.entries().count(),
            EXPECTED_PERMISSIONS,
            "every entry must be uniquely retrievable"
        );
        for entry in catalog.entries() {
            assert!(entry.name.starts_with("ohos.permission."));
            assert!(
                entry.description.is_none(),
                "{} must not carry copied prose",
                entry.name
            );
            assert!(!entry.level.trim().is_empty(), "{}", entry.name);
            assert!(!entry.grant_mode.trim().is_empty(), "{}", entry.name);
            assert!(
                entry.since.is_some(),
                "{} must keep its since version",
                entry.name
            );
            for note in &entry.notes {
                assert!(!note.label.trim().is_empty(), "{}", entry.name);
                assert!(!note.value.trim().is_empty(), "{}", entry.name);
            }
        }
    }

    #[test]
    fn known_permissions_keep_their_catalog_facts() {
        let catalog = PermissionCatalog::bundled();
        let internet = catalog
            .get("ohos.permission.INTERNET")
            .expect("INTERNET is in the catalog");
        assert_eq!(internet.level, "normal");
        assert_eq!(internet.grant_mode, "system_grant");
        assert_eq!(internet.since, Some(9));
        assert!(internet.description.is_none());

        let camera = catalog
            .get("ohos.permission.CAMERA")
            .expect("CAMERA is in the catalog");
        assert_eq!(camera.grant_mode, "user_grant");

        let restricted = catalog
            .get("ohos.permission.READ_WHOLE_CALENDAR")
            .expect("the calendar permission is in the catalog");
        assert_eq!(restricted.level, "system_basic");
        assert!(restricted.notes.is_empty());
    }

    #[test]
    fn an_unknown_name_is_a_negative_lookup_not_a_guess() {
        let catalog = PermissionCatalog::bundled();
        assert!(catalog.get("ohos.permission.DOES_NOT_EXIST").is_none());
    }

    #[test]
    fn malformed_catalogs_are_errors_not_partial_catalogs() {
        assert!(PermissionCatalog::parse("{").is_err());
        assert!(PermissionCatalog::parse("{\"schemaVersion\": 2}").is_err());
        let unavailable = PermissionCatalog::unavailable("the catalog was not loaded");
        assert!(!unavailable.is_available());
        assert_eq!(
            unavailable.unavailable_reason(),
            Some("the catalog was not loaded")
        );
        assert!(unavailable.metadata().is_none());
    }

    #[test]
    fn markdown_names_the_catalog_fields_and_version() {
        let catalog = PermissionCatalog::bundled();
        let entry = catalog.get("ohos.permission.CAMERA").expect("CAMERA");
        let markdown = catalog.render_markdown(entry);
        assert!(markdown.contains("**ohos.permission.CAMERA**"));
        assert!(markdown.contains("Permission level: `normal`"));
        assert!(markdown.contains("Authorization mode: `user_grant`"));
        assert!(markdown.contains("Valid since: `9`"));
        assert!(markdown.contains("Catalog: `hapx-permissions/1`"));
        assert!(!markdown.contains("http"));
    }
}
