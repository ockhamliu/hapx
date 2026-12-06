//! Pure path classification and element-file reading.
//!
//! A resource file's meaning is decided entirely by its path under a resource
//! root:
//!
//! ```text
//! <root>/<qualifier>/element/<file>.json   -> element declarations
//! <root>/<qualifier>/media/<file>.<ext>    -> one media declaration
//! <root>/<qualifier>/profile/<file>.<ext>  -> one profile declaration
//! ```
//!
//! `<qualifier>` is `base` (the default, [`None`]) or a qualifier directory such
//! as `en_US` or `dark`. A `rawfile/` directory deliberately classifies as
//! nothing: P0 models no rawfile identity.
//!
//! Element files are read through the tolerant CST
//! ([`ConfigDocument`](crate::config_lang::ConfigDocument)), never by walking a
//! `serde_json::Value`: the `name`/`value` positions must be exact source byte
//! ranges, and a deserialized value has no positions. The `json5` crate remains
//! the acceptance authority — a file it rejects contributes no declarations and
//! is reported as an incompleteness reason instead.

use std::path::{Path, PathBuf};

use crate::config_lang::syntax::{Cst, CstKind};
use crate::config_lang::{ConfigDialect, ConfigDocument};
use crate::text::TextRange;
use text_size::TextSize;

use super::model::{
    ResourceDecl, ResourceId, ResourceKind, ResourceLimits, ResourceScope, ResourceValueKind,
    parse_config_reference,
};

/// Which canonical subdirectory a resource file belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceGroup {
    Element,
    Media,
    Profile,
}

impl ResourceGroup {
    pub const fn name(self) -> &'static str {
        match self {
            ResourceGroup::Element => "element",
            ResourceGroup::Media => "media",
            ResourceGroup::Profile => "profile",
        }
    }

    fn from_dir(name: &str) -> Option<ResourceGroup> {
        match name {
            "element" => Some(ResourceGroup::Element),
            "media" => Some(ResourceGroup::Media),
            "profile" => Some(ResourceGroup::Profile),
            _ => None,
        }
    }
}

/// One path classified against a resource root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedFile {
    pub group: ResourceGroup,
    /// The qualifier directory, or `None` for `base`.
    pub variant: Option<String>,
    /// The file's stem: the media/profile resource name. Element files carry
    /// their names inside the JSON, so theirs is informational only.
    pub stem: String,
}

/// Classify `relative` (a path *relative to a resource root*).
///
/// `None` when the path is not one of the three modeled groups.
pub fn classify(relative: &Path) -> Option<ClassifiedFile> {
    let components: Vec<&str> = relative
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()?;
    // The group directory is the first component that names one; everything
    // before it is the qualifier.
    let position = components
        .iter()
        .position(|component| ResourceGroup::from_dir(component).is_some())?;
    let group = ResourceGroup::from_dir(components[position])?;
    let qualifier = components[..position].join("/");
    let variant = match qualifier.as_str() {
        "" | "base" => None,
        other => Some(other.to_string()),
    };
    let stem = relative.file_stem()?.to_str()?.to_string();
    if group == ResourceGroup::Element {
        let extension = relative
            .extension()
            .and_then(|extension| extension.to_str())?;
        if !matches!(extension, "json" | "json5") {
            return None;
        }
    }
    Some(ClassifiedFile {
        group,
        variant,
        stem,
    })
}

/// What reading one element file produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementOutcome {
    pub declarations: Vec<ResourceDecl>,
    /// The file parsed, but a declaration budget stopped the read early.
    pub truncated: bool,
    /// Why the file contributed no declarations at all.
    pub error: Option<String>,
}

impl ElementOutcome {
    fn failed(reason: impl Into<String>) -> ElementOutcome {
        ElementOutcome {
            declarations: Vec::new(),
            truncated: false,
            error: Some(reason.into()),
        }
    }
}

/// Read the declarations of one element JSON/JSON5 file.
///
/// `scope` identifies the owning project part (see [`ResourceDecl::scope`]).
pub fn element_declarations(
    text: &str,
    file: &Path,
    variant: Option<&str>,
    scope: &ResourceScope,
    limits: &ResourceLimits,
) -> ElementOutcome {
    let dialect = ConfigDialect::from_path(file).unwrap_or(ConfigDialect::Json);
    let document = ConfigDocument::parse(text, dialect);
    if document.semantic().is_none() {
        return ElementOutcome::failed("does not parse as JSON5");
    }
    let cst = document.cst();
    let Some(root) = cst.root_value() else {
        return ElementOutcome::failed("has no top-level value");
    };
    if cst.node(root).kind != CstKind::Object {
        return ElementOutcome::failed("top-level value is not an object");
    }

    let mut declarations = Vec::new();
    let mut truncated = false;
    let mut decoded_bytes = 0usize;
    'members: for member in cst.object_members(root) {
        let Some(key_node) = cst.member_key(member) else {
            continue;
        };
        let Some(key) = cst.key_text(key_node) else {
            continue;
        };
        let Some(kind) = ResourceKind::from_element_key(&key) else {
            continue;
        };
        let Some(entries) = cst.member_value(member) else {
            continue;
        };
        if cst.node(entries).kind != CstKind::Array {
            continue;
        }
        for item in cst.array_items(entries) {
            if cst.node(item).kind != CstKind::Object {
                continue;
            }
            let Some(name_member) = cst.member(item, "name") else {
                continue;
            };
            let Some(name_node) = cst.member_value(name_member) else {
                continue;
            };
            let Some(decoded) = cst.decoded(name_node) else {
                // A non-string `name` is not a declaration; the element schema
                // reports the shape problem, not this reader.
                continue;
            };
            let name = decoded.value.clone();
            let name_range = decoded
                .source_span(0..name.len())
                .unwrap_or_else(|| cst.node_range(name_node));
            let value = cst.member(item, "value").and_then(|m| cst.member_value(m));
            let (value_kind, value_range, value_bytes) = match value {
                Some(value) => {
                    let (kind, range) = classify_value(cst, value);
                    let bytes = usize::from(cst.node_range(value).len());
                    (kind, range, bytes)
                }
                None => (ResourceValueKind::String, None, 0),
            };
            decoded_bytes += name.len() + value_bytes;
            declarations.push(ResourceDecl {
                id: ResourceId::new(kind, name),
                value_kind,
                file: file.to_path_buf(),
                variant: variant.map(str::to_string),
                name_range,
                value_range,
                file_range: cst.node_range(item),
                scope: scope.clone(),
            });
            if decoded_bytes > limits.max_string_bytes
                || declarations.len() >= limits.max_declarations
            {
                truncated = true;
                break 'members;
            }
        }
    }
    ElementOutcome {
        declarations,
        truncated,
        error: None,
    }
}

/// The declared value's shape and its source range.
fn classify_value(
    cst: &Cst,
    node: crate::config_lang::syntax::NodeId,
) -> (ResourceValueKind, Option<TextRange>) {
    let range = cst.node_range(node);
    match cst.node(node).kind {
        CstKind::String => match cst.decoded(node) {
            Some(decoded) => {
                let source = decoded.source_span(0..decoded.value.len()).unwrap_or(range);
                let kind = if parse_config_reference(&decoded.value).is_some() {
                    ResourceValueKind::Reference
                } else {
                    ResourceValueKind::String
                };
                (kind, Some(source))
            }
            None => (ResourceValueKind::String, Some(range)),
        },
        CstKind::Number => {
            let text = &cst.text()[range];
            let float =
                text.contains(['.', 'e', 'E']) || matches!(text, "Infinity" | "-Infinity" | "NaN");
            let kind = if float {
                ResourceValueKind::Float
            } else {
                ResourceValueKind::Integer
            };
            (kind, Some(range))
        }
        CstKind::Literal => {
            let text = &cst.text()[range];
            let kind = if matches!(text, "true" | "false") {
                ResourceValueKind::Boolean
            } else {
                ResourceValueKind::String
            };
            (kind, Some(range))
        }
        CstKind::Array => (ResourceValueKind::Array, Some(range)),
        CstKind::Object => (ResourceValueKind::Object, Some(range)),
        CstKind::Root | CstKind::Member | CstKind::Error => (ResourceValueKind::String, None),
    }
}

/// A media or profile declaration from a file name.
///
/// Media/profile files have no JSON body, so their `name_range` and `file_range`
/// are empty at offset 0 and their `value_range` is `None`; the file itself is
/// the declaration.
pub fn file_declaration(
    file: &Path,
    kind: ResourceKind,
    name: &str,
    variant: Option<&str>,
    scope: &ResourceScope,
) -> ResourceDecl {
    let empty = TextRange::empty(TextSize::new(0));
    ResourceDecl {
        id: ResourceId::new(kind, name),
        value_kind: ResourceValueKind::String,
        file: file.to_path_buf(),
        variant: variant.map(str::to_string),
        name_range: empty,
        value_range: None,
        file_range: empty,
        scope: scope.clone(),
    }
}

/// The canonical resource root of a module: `<module.root>/src/main/resources`.
///
/// The **spelling** lives in [`crate::project::layout`], which owns the whole
/// module layout; this is the resource half's name for it. The loader walks the
/// roots it returns and the state owner labels them with the scope they belong
/// to, so the path a query resolves a dependency against and the path the load
/// published can never drift apart.
pub fn module_resource_root(module_root: &Path) -> PathBuf {
    crate::project::layout::module_resource_root(module_root)
}

/// The canonical resource root of the application scope:
/// `<project.root>/AppScope/resources`.
pub fn app_scope_resource_root(project_root: &Path) -> PathBuf {
    crate::project::layout::app_scope_resource_root(project_root)
}

/// Whether `path` sits under `dir`.
pub fn is_under(dir: &Path, path: &Path) -> bool {
    path.strip_prefix(dir).is_ok()
}

/// Every ancestor directory of `file` down from `root`, inclusive of `file`'s
/// own directory. Used to check that a root was actually listed.
pub fn relative_dirs(root: &Path, file: &Path) -> Option<PathBuf> {
    let relative = file.strip_prefix(root).ok()?;
    Some(relative.parent().unwrap_or(Path::new("")).to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_classify_into_group_and_qualifier() {
        assert_eq!(
            classify(Path::new("base/element/string.json")),
            Some(ClassifiedFile {
                group: ResourceGroup::Element,
                variant: None,
                stem: "string".to_string(),
            })
        );
        assert_eq!(
            classify(Path::new("en_US/element/string.json")).map(|c| c.variant),
            Some(Some("en_US".to_string()))
        );
        assert_eq!(
            classify(Path::new("base/media/icon.png")).map(|c| (c.group, c.stem)),
            Some((ResourceGroup::Media, "icon".to_string()))
        );
        assert_eq!(
            classify(Path::new("base/profile/main_pages.json")).map(|c| c.group),
            Some(ResourceGroup::Profile)
        );
    }

    #[test]
    fn unmodeled_paths_classify_as_nothing() {
        assert_eq!(classify(Path::new("base/rawfile/data.txt")), None);
        assert_eq!(classify(Path::new("base/element/notes.txt")), None);
        assert_eq!(classify(Path::new("element")), None);
    }

    #[test]
    fn an_element_file_reads_exact_name_and_value_ranges() {
        let text = "{ \"string\": [ { \"name\": \"app_name\", \"value\": \"My App\" } ] }";
        let outcome = element_declarations(
            text,
            Path::new("base/element/string.json"),
            None,
            &ResourceScope::Module("entry".to_string()),
            &ResourceLimits::default(),
        );
        assert_eq!(outcome.error, None);
        assert!(!outcome.truncated);
        assert_eq!(outcome.declarations.len(), 1);
        let decl = &outcome.declarations[0];
        assert_eq!(decl.id.display(), "app.string.app_name");
        assert_eq!(decl.value_kind, ResourceValueKind::String);
        assert_eq!(&text[decl.name_range], "app_name");
        assert_eq!(&text[decl.value_range.expect("value")], "My App");
        assert_eq!(
            &text[decl.file_range],
            "{ \"name\": \"app_name\", \"value\": \"My App\" }"
        );
        assert_eq!(decl.module(), Some("entry"));
    }

    #[test]
    fn a_reference_value_is_recognized_as_a_reference() {
        let text = "{ \"color\": [ { \"name\": \"accent\", \"value\": \"$string:app_name\" } ] }";
        let outcome = element_declarations(
            text,
            Path::new("base/element/color.json"),
            None,
            &ResourceScope::Module("entry".to_string()),
            &ResourceLimits::default(),
        );
        assert_eq!(
            outcome.declarations[0].value_kind,
            ResourceValueKind::Reference
        );
    }

    #[test]
    fn a_malformed_file_reports_an_error_instead_of_panicking() {
        let outcome = element_declarations(
            "{ \"string\": [",
            Path::new("base/element/string.json"),
            None,
            &ResourceScope::AppScope,
            &ResourceLimits::default(),
        );
        assert!(outcome.declarations.is_empty());
        assert!(outcome.error.is_some());
    }

    #[test]
    fn a_tiny_string_budget_truncates_observably() {
        let text = "{ \"string\": [ { \"name\": \"a\", \"value\": \"b\" } ] }";
        let limits = ResourceLimits {
            max_string_bytes: 0,
            ..ResourceLimits::default()
        };
        let outcome = element_declarations(
            text,
            Path::new("base/element/string.json"),
            None,
            &ResourceScope::AppScope,
            &limits,
        );
        assert!(outcome.truncated);
        assert!(outcome.error.is_none());
    }
}
