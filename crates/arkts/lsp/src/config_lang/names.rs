//! Project-level **name declarations and references**: the one model behind
//! hover, definition and completion for the vocabulary a HarmonyOS project
//! names inside its `build-profile.json5` documents.
//!
//! # What this owns
//!
//! A project declares a small set of names in one place and refers to them in
//! another: a product is declared by `app.products[].name` and named back by
//! `applyToProducts`, a signing configuration by `app.signingConfigs[].name` and
//! named back by `products[].signingConfig`, a module target by that module's own
//! `targets[].name` and named back by the project's `modules[].targets[].name`
//! and by `buildModeBinder.mappings[].targetName`, a build option by
//! `buildOptionSet[].name` and a build mode by `app.buildModeSet[].name`. This
//! module owns three facts and nothing else:
//!
//! * **Which position is a declaration and which is a reference**
//!   ([`NameField`], [`NAME_FIELD_RULES`]): one row per [`ConfigRole`] and key
//!   path. There is exactly one table, so the three protocol surfaces cannot
//!   disagree about a position, and a field the table does not name is not a
//!   project name at all.
//! * **What a name is declared to be** ([`ProjectNameIndex`], built once per load
//!   by [`build_name_index`] from [`NameInputs`]): every declaration with the
//!   exact range that spells it, the document that holds it and the scope that
//!   owns it. The builder is pure and reads no file — the state owner flattens
//!   the *published* configuration texts into [`NameInputs`], which is what keeps
//!   every query IO-free (`R1-NO-QUERY-IO`).
//! * **What one caret may answer** ([`name_completion`], [`name_hover`],
//!   [`name_definitions`], [`name_diagnostics`]): all four read the same
//!   [`NameScan`] and the same index, so a confirmed reference always gets the
//!   same identity, the same declaration site and the same candidate set.
//!
//! # Declaration and reference are different positions
//!
//! [`NamePosition`] is part of a field's identity, not an inference a consumer
//! makes. A **declaration** states who a name belongs to: it hovers as its own
//! identity, defines *itself*, and is never completed from the reference
//! candidates of the vocabulary it is declaring (a new product is not one of the
//! products already declared). A **reference** points at a declaration: it hovers
//! with what it points to, defines every declaration that answers to it in scope,
//! and completes from exactly those names. Conflating the two is the defect this
//! split exists to remove.
//!
//! # Conservative by construction
//!
//! * A position only joins this model when its **key path** matches a row. A
//!   `name` key that is not in the table — an `oh-package.json5` package name, a
//!   `module.json5` module or ability name, a resource `string[].name`, the
//!   project profile's own `modules[].name` module identity, and any other free
//!   string — is not a project name, is not offered project candidates, and does
//!   not jump anywhere. Nothing here matches on a key called `name`.
//! * An empty value is not an unknown name: it is no name yet, so it completes to
//!   the whole in-scope set and answers no definition or diagnostic.
//! * A reference into a scope this load never proved (the declaring document was
//!   not published, or a budget refused it) is [`NameScopeState::Unproven`]: the
//!   field completes to nothing but is not reported broken, exactly as an
//!   unenumerated directory keeps [`super::paths`] silent.
//! * A name the scope proves and does not declare is unknown: hover says so,
//!   definition answers nothing, and one diagnostic names it.
//! * Two declarations of one name **in one scope** are a real collision, not a
//!   pick-one: every site is a definition target, hover lists them, and each
//!   declaration carries a duplicate diagnostic. Two declarations of one name in
//!   **different** scopes (`entry`'s `targets[].name == default` beside `lib`'s)
//!   are legal and distinct identities: no diagnostic, and every answer —
//!   candidate row, hover line and definition target — carries the scope that
//!   owns it.
//!
//! # Overlay
//!
//! Like [`super::paths`], a declaration in the **document being answered for** is
//! read from that document's live text (the editor overlay), never from the
//! possibly-stale index entry for the same path. [`NameScan`] holds the live
//! positions; every resolution ([`NameScan::resolve`], [`name_hover`],
//! [`name_definitions`], [`name_diagnostics`]) consults the scan first for the
//! queried document and the index for every other document, so an unsaved edit
//! that adds, renames or deletes a declaration changes the answer at once.
//!
//! # Ranges
//!
//! Every range is a UTF-8 byte range over its own document's text; the projection
//! layer converts it. A name's [`content`](ProjectNameRef::content) is the text
//! between the quotes — what a diagnostic underlines and a text edit replaces —
//! and [`literal`](ProjectNameRef::literal) is the whole string including the
//! quotes. JSON5 literals are decoded by the production `json5` parser for
//! identity comparisons, while their ranges retain the original source spelling.
//! Incomplete editor literals use the tolerant CST decoder until a closing quote
//! is typed. Completion escapes the name before replacing its source content.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::text::{TextPosition, TextRange};

use super::model::{
    CompletionCompleteness, CompletionKind, CompletionOutcome, ConfigCompletion, ConfigDiagnostic,
    ConfigDialect, ConfigRole, Degraded, DiagnosticSeverity, HoverOutcome,
};
use super::syntax::{ConfigDocument, CstKind};

// ------------------------------------------------------------------ vocabulary

/// One project-level name vocabulary.
///
/// The five are the vocabularies the issue's field matrix names, and they are
/// disjoint: a product name and a module target name may spell the same text
/// (`default`) and are still different identities, because they are declared in
/// different places and referred to by different fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NameKind {
    /// Declared by `app.products[].name`.
    Product,
    /// Declared by `app.signingConfigs[].name`.
    SigningConfig,
    /// Declared by a module's own `targets[].name`.
    ModuleTarget,
    /// Declared by a module's own `buildOptionSet[].name`.
    BuildOption,
    /// Declared by `app.buildModeSet[].name`.
    BuildMode,
}

impl NameKind {
    /// Every vocabulary, in a stable order.
    pub const ALL: &'static [NameKind] = &[
        NameKind::Product,
        NameKind::SigningConfig,
        NameKind::ModuleTarget,
        NameKind::BuildOption,
        NameKind::BuildMode,
    ];

    /// The stable, lower-case name used in hovers, diagnostics and details.
    pub const fn name(self) -> &'static str {
        match self {
            NameKind::Product => "product",
            NameKind::SigningConfig => "signing configuration",
            NameKind::ModuleTarget => "module target",
            NameKind::BuildOption => "build option",
            NameKind::BuildMode => "build mode",
        }
    }

    /// The vocabulary's declaring field, spelled as the document spells it.
    ///
    /// This is the hover's "declared by" line: it names the contract a name has
    /// to satisfy to belong here, which is a fact about the vocabulary and not
    /// about any one document.
    pub const fn declared_by(self) -> &'static str {
        match self {
            NameKind::Product => "app.products[].name",
            NameKind::SigningConfig => "app.signingConfigs[].name",
            NameKind::ModuleTarget => "targets[].name of the module's build-profile.json5",
            NameKind::BuildOption => "buildOptionSet[].name of the module's build-profile.json5",
            NameKind::BuildMode => "app.buildModeSet[].name",
        }
    }
}

/// Whether a position declares a name of a vocabulary or refers to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NamePosition {
    /// The position states who the name belongs to.
    Declaration,
    /// The position names a declaration made elsewhere.
    Reference,
}

impl NamePosition {
    pub const fn name(self) -> &'static str {
        match self {
            NamePosition::Declaration => "declaration",
            NamePosition::Reference => "reference",
        }
    }
}

/// The set of declarations one position belongs to or resolves against.
///
/// A scope is what makes two same-named names different identities, and it is
/// what limits a completion answer: [`NameScope::Module`] is one module's own
/// targets, [`NameScope::Project`] is the project-wide vocabulary, and
/// [`NameScope::EveryModule`] is the union a project-wide reference reads (a
/// build-mode binding names a target of *some* module of this project).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum NameScope {
    /// The project's own vocabulary, declared in the project build-profile.
    Project,
    /// One module's vocabulary, declared in that module's build-profile.
    ///
    /// The value is the module's name as the project declares it, which is the
    /// identity every consumer of this module already keys on.
    Module(String),
    /// The union over every module of the project.
    EveryModule,
    /// A module scope whose owning module this load cannot name: an enclosing
    /// `modules[].name` the project does not declare, or a build-profile no
    /// module of this project owns. A reference here is never guessed and never
    /// reported broken — it resolves against nothing this load proved.
    Unresolved,
}

impl NameScope {
    /// The scope's key in the declaration table.
    fn key(&self) -> String {
        match self {
            NameScope::Project => "project".to_string(),
            NameScope::Module(module) => format!("module:{module}"),
            NameScope::EveryModule => "*".to_string(),
            NameScope::Unresolved => "?".to_string(),
        }
    }

    /// The scope's owner, spelled for a hover or a candidate detail.
    fn owner(&self) -> String {
        match self {
            NameScope::Project => "the project".to_string(),
            NameScope::Module(module) => format!("module `{module}`"),
            NameScope::EveryModule => "any module of the project".to_string(),
            NameScope::Unresolved => "a module this project does not declare".to_string(),
        }
    }
}

// -------------------------------------------------------------------- fields

/// One name-valued position of a configuration role.
///
/// The kind, position and scope are properties **of the field**, so a table row
/// names only the field and its key path. A second spelling of "what
/// `applyToProducts` refers to" is therefore impossible to add by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NameField {
    /// `app.products[].name`.
    ProductDeclaration,
    /// `app.signingConfigs[].name`.
    SigningConfigDeclaration,
    /// `app.buildModeSet[].name`.
    BuildModeDeclaration,
    /// A module's own `targets[].name`.
    ModuleTargetDeclaration,
    /// A module's own `buildOptionSet[].name`.
    BuildOptionDeclaration,
    /// `app.products[].signingConfig`, naming a `signingConfigs[].name`.
    ProductSigningConfig,
    /// `modules[].targets[].applyToProducts[]`, naming an `app.products[].name`.
    ApplyToProducts,
    /// `modules[].targets[].name` of the **project** document, naming that
    /// module's own `targets[].name`.
    ProjectTargetName,
    /// `buildModeBinder.mappings[].targetName`, naming a module's
    /// `targets[].name`.
    BinderTargetName,
    /// `buildModeBinder.mappings[].buildOptionName`, naming a module's
    /// `buildOptionSet[].name`.
    BinderBuildOptionName,
    /// `buildModeBinder.mappings[].buildModeName`, naming an
    /// `app.buildModeSet[].name`.
    BinderBuildModeName,
    /// A build-profile's own `buildModeName`, naming an `app.buildModeSet[].name`.
    BuildModeName,
}

impl NameField {
    /// Every name-valued field, in the order the support matrix lists them.
    pub const ALL: &'static [NameField] = &[
        NameField::ProductDeclaration,
        NameField::SigningConfigDeclaration,
        NameField::BuildModeDeclaration,
        NameField::ModuleTargetDeclaration,
        NameField::BuildOptionDeclaration,
        NameField::ProductSigningConfig,
        NameField::ApplyToProducts,
        NameField::ProjectTargetName,
        NameField::BinderTargetName,
        NameField::BinderBuildOptionName,
        NameField::BinderBuildModeName,
        NameField::BuildModeName,
    ];

    /// The vocabulary this field's value belongs to.
    pub const fn kind(self) -> NameKind {
        match self {
            NameField::ProductDeclaration | NameField::ApplyToProducts => NameKind::Product,
            NameField::SigningConfigDeclaration | NameField::ProductSigningConfig => {
                NameKind::SigningConfig
            }
            NameField::BuildModeDeclaration
            | NameField::BinderBuildModeName
            | NameField::BuildModeName => NameKind::BuildMode,
            NameField::ModuleTargetDeclaration
            | NameField::ProjectTargetName
            | NameField::BinderTargetName => NameKind::ModuleTarget,
            NameField::BuildOptionDeclaration | NameField::BinderBuildOptionName => {
                NameKind::BuildOption
            }
        }
    }

    /// Whether this field declares or refers.
    pub const fn position(self) -> NamePosition {
        match self {
            NameField::ProductDeclaration
            | NameField::SigningConfigDeclaration
            | NameField::BuildModeDeclaration
            | NameField::ModuleTargetDeclaration
            | NameField::BuildOptionDeclaration => NamePosition::Declaration,
            NameField::ProductSigningConfig
            | NameField::ApplyToProducts
            | NameField::ProjectTargetName
            | NameField::BinderTargetName
            | NameField::BinderBuildOptionName
            | NameField::BinderBuildModeName
            | NameField::BuildModeName => NamePosition::Reference,
        }
    }

    /// The stable, lower-case name used in hovers and diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            NameField::ProductDeclaration => "product name",
            NameField::SigningConfigDeclaration => "signing configuration name",
            NameField::BuildModeDeclaration => "build mode name",
            NameField::ModuleTargetDeclaration => "module target declaration",
            NameField::BuildOptionDeclaration => "build option declaration",
            NameField::ProductSigningConfig => "product signingConfig",
            NameField::ApplyToProducts => "target applyToProducts",
            NameField::ProjectTargetName => "project module target",
            NameField::BinderTargetName => "buildModeBinder targetName",
            NameField::BinderBuildOptionName => "buildModeBinder buildOptionName",
            NameField::BinderBuildModeName => "buildModeBinder buildModeName",
            NameField::BuildModeName => "build mode reference",
        }
    }

    /// The scope a field's value resolves in.
    ///
    /// A [`NameScope::Module`] result here is a **placeholder** the position scan
    /// resolves: a module's own vocabulary is owned by the module that holds the
    /// document, and `modules[].targets[].name` names the module spelled by the
    /// enclosing entry — facts only the document's path and its sibling keys can
    /// give. See [`ref_scope`].
    pub(crate) const fn scope(self) -> NameScope {
        match self {
            NameField::ProductDeclaration
            | NameField::SigningConfigDeclaration
            | NameField::BuildModeDeclaration
            | NameField::ProductSigningConfig
            | NameField::ApplyToProducts
            | NameField::BinderBuildModeName
            | NameField::BuildModeName => NameScope::Project,
            NameField::ModuleTargetDeclaration
            | NameField::BuildOptionDeclaration
            | NameField::ProjectTargetName => NameScope::Module(String::new()),
            NameField::BinderTargetName | NameField::BinderBuildOptionName => {
                NameScope::EveryModule
            }
        }
    }
}

/// One key-path segment of a name-field selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Segment {
    /// An object key that must match exactly.
    Key(&'static str),
    /// Any single segment: an array index, or one key of a dynamic pair.
    Any,
}

/// One rule: for `role`, a value at `segments` is `field`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NameFieldRule {
    role: ConfigRole,
    segments: &'static [Segment],
    field: NameField,
}

/// The single field table every consumer reads.
///
/// Two spelling notes, both earned from the repository's own verified parser
/// (`project::manifest` reads `products` from the top level *and* from under
/// `app`, and the shipped templates and fixtures use the `app` spelling):
///
/// * the project vocabularies are accepted under `app` and bare at the root, so
///   a document written either way answers the same;
/// * `modules[]` is accepted **only** at the root, because that is the one place
///   the verified parser, the templates and `hapx`'s own project discovery all
///   read it. An `app.modules` document is not a shape this repository has
///   evidence for, so it claims nothing here.
const NAME_FIELD_RULES: &[NameFieldRule] = &[
    // ---------------- project build-profile: declarations
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("app"),
            Segment::Key("products"),
            Segment::Any,
            Segment::Key("name"),
        ],
        field: NameField::ProductDeclaration,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[Segment::Key("products"), Segment::Any, Segment::Key("name")],
        field: NameField::ProductDeclaration,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("app"),
            Segment::Key("signingConfigs"),
            Segment::Any,
            Segment::Key("name"),
        ],
        field: NameField::SigningConfigDeclaration,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("signingConfigs"),
            Segment::Any,
            Segment::Key("name"),
        ],
        field: NameField::SigningConfigDeclaration,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("app"),
            Segment::Key("buildModeSet"),
            Segment::Any,
            Segment::Key("name"),
        ],
        field: NameField::BuildModeDeclaration,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("buildModeSet"),
            Segment::Any,
            Segment::Key("name"),
        ],
        field: NameField::BuildModeDeclaration,
    },
    // ---------------- project build-profile: references
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("app"),
            Segment::Key("products"),
            Segment::Any,
            Segment::Key("signingConfig"),
        ],
        field: NameField::ProductSigningConfig,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("products"),
            Segment::Any,
            Segment::Key("signingConfig"),
        ],
        field: NameField::ProductSigningConfig,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("modules"),
            Segment::Any,
            Segment::Key("targets"),
            Segment::Any,
            Segment::Key("applyToProducts"),
            Segment::Any,
        ],
        field: NameField::ApplyToProducts,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("modules"),
            Segment::Any,
            Segment::Key("targets"),
            Segment::Any,
            Segment::Key("name"),
        ],
        field: NameField::ProjectTargetName,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("buildModeBinder"),
            Segment::Key("mappings"),
            Segment::Any,
            Segment::Key("targetName"),
        ],
        field: NameField::BinderTargetName,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("app"),
            Segment::Key("buildModeBinder"),
            Segment::Key("mappings"),
            Segment::Any,
            Segment::Key("targetName"),
        ],
        field: NameField::BinderTargetName,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("buildModeBinder"),
            Segment::Key("mappings"),
            Segment::Any,
            Segment::Key("buildOptionName"),
        ],
        field: NameField::BinderBuildOptionName,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("app"),
            Segment::Key("buildModeBinder"),
            Segment::Key("mappings"),
            Segment::Any,
            Segment::Key("buildOptionName"),
        ],
        field: NameField::BinderBuildOptionName,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("buildModeBinder"),
            Segment::Key("mappings"),
            Segment::Any,
            Segment::Key("buildModeName"),
        ],
        field: NameField::BinderBuildModeName,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            Segment::Key("app"),
            Segment::Key("buildModeBinder"),
            Segment::Key("mappings"),
            Segment::Any,
            Segment::Key("buildModeName"),
        ],
        field: NameField::BinderBuildModeName,
    },
    NameFieldRule {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[Segment::Key("buildModeName")],
        field: NameField::BuildModeName,
    },
    // ---------------- module build-profile
    NameFieldRule {
        role: ConfigRole::ModuleBuildProfile,
        segments: &[Segment::Key("targets"), Segment::Any, Segment::Key("name")],
        field: NameField::ModuleTargetDeclaration,
    },
    NameFieldRule {
        role: ConfigRole::ModuleBuildProfile,
        segments: &[
            Segment::Key("buildOptionSet"),
            Segment::Any,
            Segment::Key("name"),
        ],
        field: NameField::BuildOptionDeclaration,
    },
    NameFieldRule {
        role: ConfigRole::ModuleBuildProfile,
        segments: &[Segment::Key("buildModeName")],
        field: NameField::BuildModeName,
    },
    NameFieldRule {
        role: ConfigRole::ModuleBuildProfile,
        segments: &[
            Segment::Key("targets"),
            Segment::Any,
            Segment::Key("buildModeName"),
        ],
        field: NameField::BuildModeName,
    },
];

/// The field `role` declares at key path `segments`, when the table has one.
fn field_for(role: ConfigRole, segments: &[String]) -> Option<NameField> {
    NAME_FIELD_RULES
        .iter()
        .find(|rule| rule.role == role && matches_segments(rule.segments, segments))
        .map(|rule| rule.field)
}

fn matches_segments(pattern: &[Segment], segments: &[String]) -> bool {
    pattern.len() == segments.len()
        && pattern.iter().zip(segments).all(|(pattern, segment)| {
            matches!(pattern, Segment::Any)
                || matches!(pattern, Segment::Key(key) if key == segment)
        })
}

/// Whether this role's document holds project-level name declarations or
/// references at all.
fn is_build_profile(role: ConfigRole) -> bool {
    matches!(
        role,
        ConfigRole::ProjectBuildProfile | ConfigRole::ModuleBuildProfile
    )
}

// --------------------------------------------------------------- references

/// One name-valued position of the document a query is answering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectNameRef {
    pub(crate) field: NameField,
    /// The byte range between the string's quotes.
    pub(crate) content: TextRange,
    /// The whole string literal, quotes included.
    pub(crate) literal: TextRange,
    /// The decoded JSON5 string value; ranges still refer to its source spelling.
    pub(crate) raw: String,
    /// The scope this position belongs to or resolves against, with a module
    /// position resolved to the module that owns the document.
    pub(crate) scope: NameScope,
    /// The document-local key path of this position, e.g. `app.products[1].name`.
    pub(crate) site: String,
}

impl ProjectNameRef {
    /// The vocabulary this position's value belongs to.
    pub fn kind(&self) -> NameKind {
        self.field.kind()
    }

    /// Whether this position declares or refers.
    pub fn position(&self) -> NamePosition {
        self.field.position()
    }

    /// The field this position is, for a projection that names it.
    pub fn field(&self) -> NameField {
        self.field
    }

    /// The scope this position belongs to or resolves against.
    pub fn scope(&self) -> &NameScope {
        &self.scope
    }

    /// The decoded name value; `content_range` retains its source spelling.
    pub fn value(&self) -> &str {
        &self.raw
    }

    /// The range a diagnostic underlines and a text edit replaces.
    pub fn content_range(&self) -> TextRange {
        self.content
    }
}

/// The name-valued positions of `document`, in source order, with their scopes
/// resolved against `index`.
///
/// Pure: it reads the tolerant tree, the role the layout assigned to
/// `document_path`, and `index`'s module table — which module owns a profile
/// document, and which module a `modules[].name` names, are facts about paths
/// that the state owner published into the index. A value whose key path no rule
/// claims, a key position (a key spells the same path as its value and is the
/// schema's business, not this model's), and a document that is not one of this
/// project's build profiles all answer nothing — honestly, not by guess.
pub fn name_references(
    document: &ConfigDocument,
    role: ConfigRole,
    document_path: &Path,
    index: &ProjectNameIndex,
) -> Vec<ProjectNameRef> {
    scan_positions(document, role, Some(document_path), &index.modules)
}

/// The scan both the query path ([`name_references`]) and the build path
/// ([`build_name_index`]) share, over the module table `modules`.
///
/// Kept private and expressed over the raw table rather than the finished index
/// because the builder does not have an index yet — it is building one — while
/// the query does. Both then resolve scopes the same way, which is the point: a
/// declaration the index sees and the same declaration a live query sees come
/// out of one function. `document_path` is `None` only for a document whose
/// path is genuinely unknown; a module document's owner is read from it.
fn scan_positions(
    document: &ConfigDocument,
    role: ConfigRole,
    document_path: Option<&Path>,
    modules: &[NameModule],
) -> Vec<ProjectNameRef> {
    if !is_build_profile(role) {
        return Vec::new();
    }
    let text = document.text();
    let cst = document.cst();
    // `modules[i].name` (a Reference's owning module) is a *sibling* of the
    // target list, so it is not on the reference's own key path. Collect every
    // string value by its key path once; a module's identity is then a lookup.
    let mut values_by_path: BTreeMap<Vec<String>, String> = BTreeMap::new();
    let mut found: Vec<(Vec<String>, TextRange, TextRange, String)> = Vec::new();
    for token in cst.strings() {
        let Some(node) = cst.node_at(token.full.start()) else {
            continue;
        };
        if cst.node(node).kind != CstKind::String {
            continue;
        }
        // A string is a *value* either when its parent member's value node is
        // the string itself, or when it is an element of an array (the
        // `applyToProducts` list is one). A key would otherwise claim the same
        // path as the value it names, and only a value holds a name.
        let Some(parent) = cst.node(node).parent else {
            continue;
        };
        match cst.node(parent).kind {
            CstKind::Member => {
                if cst.member_value(parent).map(|value| cst.node_range(value)) != Some(token.full) {
                    continue;
                }
            }
            CstKind::Array => {}
            _ => continue,
        }
        let Some(segments) = cst.path_of(node) else {
            continue;
        };
        let raw = json5::from_str::<String>(&text[token.full])
            .ok()
            .or_else(|| (!token.decoded.terminated).then(|| token.decoded.value.clone()));
        let Some(raw) = raw else {
            continue;
        };
        values_by_path.insert(segments.clone(), raw.clone());
        found.push((segments, token.content, token.full, raw));
    }
    let owner = owner_of(document_path, modules);
    let mut references = Vec::new();
    for (segments, content, literal, raw) in found {
        let Some(field) = field_for(role, &segments) else {
            continue;
        };
        let scope = ref_scope(field, &segments, owner, modules, &values_by_path);
        references.push(ProjectNameRef {
            field,
            content,
            literal,
            raw,
            scope,
            site: format_site(&segments),
        });
    }
    references
}

/// The scope `field`'s value resolves in, with the document's owning module and
/// the enclosing `modules[].name` folded in.
fn ref_scope(
    field: NameField,
    segments: &[String],
    owner: Option<&str>,
    modules: &[NameModule],
    values_by_path: &BTreeMap<Vec<String>, String>,
) -> NameScope {
    match field {
        // A module's own vocabulary: owned by the module whose document this is.
        // A build profile no module of this project owns declares nothing anyone
        // can find, so it is a scope nothing resolves.
        NameField::ModuleTargetDeclaration | NameField::BuildOptionDeclaration => match owner {
            Some(module) => NameScope::Module(module.to_string()),
            None => NameScope::Unresolved,
        },
        // The enclosing module entry's own `name`, i.e. `modules[k].name`, which
        // is the segment two above the target's key. A module the project itself
        // does not name is an unresolved scope, never a silent guess.
        NameField::ProjectTargetName => {
            let module_name = segments.get(1).and_then(|entry| {
                let owner_path = vec!["modules".to_string(), entry.clone(), "name".to_string()];
                values_by_path.get(&owner_path)
            });
            match module_name.map(String::as_str) {
                Some(name) if modules.iter().any(|module| module.name == name) => {
                    NameScope::Module(name.to_string())
                }
                _ => NameScope::Unresolved,
            }
        }
        _ => field.scope(),
    }
}

/// Which module owns a build-profile document, by its path.
fn owner_of<'a>(path: Option<&Path>, modules: &'a [NameModule]) -> Option<&'a str> {
    let path = path?;
    modules
        .iter()
        .find(|module| path == module.root.join("build-profile.json5"))
        .map(|module| module.name.as_str())
}

/// The document-local key path, spelled the way the documents spell it.
fn format_site(segments: &[String]) -> String {
    let mut site = String::new();
    for segment in segments {
        if segment
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            site.push('[');
            site.push_str(segment);
            site.push(']');
        } else {
            if !site.is_empty() {
                site.push('.');
            }
            site.push_str(segment);
        }
    }
    site
}

// -------------------------------------------------------------- declarations

/// One declared name, with the exact position that declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameDeclaration {
    pub(crate) kind: NameKind,
    pub(crate) value: String,
    /// The document that holds the declaration.
    pub(crate) file: PathBuf,
    /// The declaration's scope.
    pub(crate) scope: NameScope,
    /// The byte range between the quotes, in `file`'s text.
    pub(crate) range: TextRange,
    /// The declaring document's local key path, e.g. `app.products[0].name`.
    pub(crate) site: String,
}

impl NameDeclaration {
    /// The declared name.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// The vocabulary it belongs to.
    pub fn kind(&self) -> NameKind {
        self.kind
    }

    /// The document that declares it.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The scope that owns it.
    pub fn scope(&self) -> &NameScope {
        &self.scope
    }

    /// The exact range that spells it, in [`file`](Self::file)'s text.
    pub fn range(&self) -> TextRange {
        self.range
    }

    /// The declaring document's key path, spelled for a hover.
    pub fn site(&self) -> &str {
        &self.site
    }
}

/// One module of the project, by name and root directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameModule {
    pub name: String,
    pub root: PathBuf,
}

/// One published configuration document: its path and the text a load published
/// for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameDocument {
    pub path: PathBuf,
    pub text: String,
}

/// The complete, IO-free input one [`build_name_index`] reads.
///
/// The state owner flattens the published configuration texts into this value;
/// the builder derives everything else. Every path is expected in the normalized
/// form the analysis snapshot uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameInputs {
    /// The project build-profile, when a load published one.
    pub project_profile: Option<NameDocument>,
    /// The project's modules, in the order the project declares them.
    pub modules: Vec<NameModule>,
    /// Every published module build-profile.
    pub module_profiles: Vec<NameDocument>,
    /// The budgets the build runs under.
    pub limits: NameLimits,
}

/// The budgets one name index runs under.
///
/// Fields rather than constants so a hermetic test can drive the truncation path
/// with a one-declaration budget and assert the observable incompleteness instead
/// of hoping a large fixture trips it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameLimits {
    /// Declarations read across one build run.
    pub max_declarations: usize,
    /// Candidates one completion answer may carry.
    pub max_candidates: usize,
    /// Definition targets one reference may answer with.
    pub max_definitions: usize,
}

impl Default for NameLimits {
    fn default() -> NameLimits {
        NameLimits {
            max_declarations: 4096,
            max_candidates: 256,
            max_definitions: 32,
        }
    }
}

/// Whether one scope's declarations are the whole truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameScopeState {
    /// The declaring document was published and parsed, so a name absent here is
    /// absent for real.
    Proven,
    /// No build-profile for this scope reached the load: nothing here proves or
    /// refutes a name, so a reference answers no candidates and no diagnostic.
    Unproven,
    /// A budget stopped the build before this scope was read to its end.
    Truncated,
}

/// The frozen declaration universe queries resolve against.
///
/// Built once per load from [`NameInputs`] and immutable afterwards: a query
/// performs no IO, and a changed input set produces a new index with a new
/// [`revision`](Self::revision) rather than mutating this one.
#[derive(Debug, Clone)]
pub struct ProjectNameIndex {
    revision: u64,
    /// The project's modules: which module owns a build-profile document and
    /// which module a `modules[].name` names. The query scan reads scopes from
    /// this table, so a document and an index answer with one rule
    /// ([`scan_positions`]).
    modules: Vec<NameModule>,
    /// `(vocabulary, scope) -> declarations`, in source order per bucket.
    declarations: BTreeMap<(NameKind, String), Vec<NameDeclaration>>,
    /// The buckets whose declaring document was read whole.
    proven: BTreeSet<(NameKind, String)>,
    /// The buckets a budget cut short.
    truncated: BTreeSet<(NameKind, String)>,
    /// The budgets this index was built under, carried so a query answers with
    /// the same limits rather than a fresh default.
    limits: NameLimits,
    /// Why this index is not the whole truth; empty when it is.
    degraded: Vec<String>,
}

impl ProjectNameIndex {
    /// Whether the bucket for `kind`/`scope` holds at least one declaration.
    ///
    /// A role being read (the bucket is `proven`) does not imply it spelled a
    /// declaration; signing configuration in particular is absent from many
    /// debug-only projects.
    fn has_declarations(&self, kind: NameKind, scope: &NameScope) -> bool {
        self.declarations
            .get(&(kind, scope.key()))
            .is_some_and(|declarations| !declarations.is_empty())
    }
}

static REVISION: AtomicU64 = AtomicU64::new(0);

/// The declaration index `inputs` implies.
///
/// Pure: it parses the texts it was handed and reads no file, so the state owner
/// can publish it inside a load and every query can resolve against it for free.
/// A build-profile that does not parse semantically declares nothing — its
/// declarations would be a guess over half-read syntax — and that refusal is
/// recorded in [`ProjectNameIndex::degraded`] rather than left silent.
pub fn build_name_index(inputs: &NameInputs) -> ProjectNameIndex {
    let mut declarations: BTreeMap<(NameKind, String), Vec<NameDeclaration>> = BTreeMap::new();
    let mut proven: BTreeSet<(NameKind, String)> = BTreeSet::new();
    let mut truncated: BTreeSet<(NameKind, String)> = BTreeSet::new();
    let mut degraded: Vec<String> = Vec::new();
    let mut spent = 0usize;
    let budget = inputs.limits.max_declarations;

    // The buckets each role declares into, whether or not a document reached
    // them. Recording them lets `scope_state` tell "this scope has none" (proven,
    // empty) from "this scope was never read" (unproven).
    let project_buckets: Vec<(NameKind, String)> = vec![
        (NameKind::Product, NameScope::Project.key()),
        (NameKind::SigningConfig, NameScope::Project.key()),
        (NameKind::BuildMode, NameScope::Project.key()),
    ];
    let module_buckets = |name: &str| -> Vec<(NameKind, String)> {
        vec![
            (
                NameKind::ModuleTarget,
                NameScope::Module(name.to_string()).key(),
            ),
            (
                NameKind::BuildOption,
                NameScope::Module(name.to_string()).key(),
            ),
        ]
    };

    // Read one profile into `declarations` and, when it parsed, fold its buckets
    // into `proven`. A parse failure leaves them unproven and recorded in
    // `degraded`. `stopped` and `degraded` travel as parameters rather than
    // captures so the caller can keep naming them between reads.
    let mut read = |profile: &NameDocument,
                    role: ConfigRole,
                    buckets: Vec<(NameKind, String)>,
                    stopped: &mut bool,
                    degraded: &mut Vec<String>| {
        let document = ConfigDocument::parse(
            &profile.text,
            ConfigDialect::from_path(&profile.path).unwrap_or(ConfigDialect::Json5),
        );
        if document.semantic().is_none() {
            degraded.push(format!(
                "{} does not parse: {}",
                profile.path.display(),
                document.semantic_error().unwrap_or("no semantic parse")
            ));
            return;
        }
        let positions = scan_positions(&document, role, Some(&profile.path), &inputs.modules);
        for position in positions {
            if position.position() != NamePosition::Declaration {
                continue;
            }
            if spent >= budget {
                *stopped = true;
                break;
            }
            spent += 1;
            let key = position.scope.key();
            declarations
                .entry((position.kind(), key))
                .or_default()
                .push(NameDeclaration {
                    kind: position.kind(),
                    value: position.raw.clone(),
                    file: profile.path.clone(),
                    scope: position.scope.clone(),
                    range: position.content,
                    site: position.site.clone(),
                });
        }
        for bucket in buckets {
            if *stopped {
                truncated.insert(bucket);
            } else {
                proven.insert(bucket);
            }
        }
    };

    let mut stopped = false;
    if let Some(profile) = &inputs.project_profile {
        read(
            profile,
            ConfigRole::ProjectBuildProfile,
            project_buckets.clone(),
            &mut stopped,
            &mut degraded,
        );
    } else {
        degraded.push(
            "no project build-profile.json5 was published, so no project-level name is proven"
                .to_string(),
        );
    }
    for profile in &inputs.module_profiles {
        let owner = owner_of(Some(&profile.path), &inputs.modules);
        match owner {
            // A module build-profile the project declares no module for: its
            // declarations would land in a scope no reference can name.
            Some(module) => {
                let buckets = module_buckets(module);
                read(
                    profile,
                    ConfigRole::ModuleBuildProfile,
                    buckets,
                    &mut stopped,
                    &mut degraded,
                );
            }
            None => degraded.push(format!(
                "{} is not a build-profile of any module of this project, so its names are not indexed",
                profile.path.display()
            )),
        }
    }
    if stopped {
        degraded.push("the declaration budget was reached; later scopes are truncated".to_string());
    }
    ProjectNameIndex {
        revision: REVISION.fetch_add(1, Ordering::Relaxed) + 1,
        modules: inputs.modules.clone(),
        declarations,
        proven,
        truncated,
        limits: inputs.limits.clone(),
        degraded,
    }
}

impl ProjectNameIndex {
    /// The opaque revision of this index.
    ///
    /// Folded into a configuration `resultId` so a declaration appearing,
    /// changing or disappearing on disk invalidates a cached report even when the
    /// queried document's text did not move.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Why this index is not the whole truth.
    pub fn degraded(&self) -> &[String] {
        &self.degraded
    }

    /// The budgets this index was built under.
    pub fn limits(&self) -> &NameLimits {
        &self.limits
    }

    /// Whether the project declares a module called `name`.
    pub fn knows_module(&self, name: &str) -> bool {
        self.modules.iter().any(|module| module.name == name)
    }

    /// The declarations of `kind` in `scope`, in source order.
    pub fn declarations(&self, kind: NameKind, scope: &NameScope) -> Vec<&NameDeclaration> {
        match scope {
            NameScope::EveryModule => {
                let mut found: Vec<&NameDeclaration> = self
                    .declarations
                    .iter()
                    .filter(|((bucket_kind, _), _)| *bucket_kind == kind)
                    .flat_map(|(_, bucket)| bucket.iter())
                    .filter(|declaration| matches!(declaration.scope, NameScope::Module(_)))
                    .collect();
                found.sort_by(|left, right| {
                    (&left.file, left.range.start(), &left.value).cmp(&(
                        &right.file,
                        right.range.start(),
                        &right.value,
                    ))
                });
                found
            }
            other => self
                .declarations
                .get(&(kind, other.key()))
                .map(|bucket| bucket.iter().collect())
                .unwrap_or_default(),
        }
    }

    /// Whether one scope's declarations are the whole truth for that scope.
    pub fn scope_state(&self, kind: NameKind, scope: &NameScope) -> NameScopeState {
        match scope {
            NameScope::EveryModule => {
                if self.modules.iter().any(|module| {
                    self.truncated
                        .contains(&(kind, NameScope::Module(module.name.clone()).key()))
                }) {
                    return NameScopeState::Truncated;
                }
                // The union is proven only when every module's own bucket was
                // read: a module whose profile never reached the load makes the
                // union incomplete, and guessing over it would be guessing over a
                // project the load never read.
                if self.modules.iter().any(|module| {
                    !self
                        .proven
                        .contains(&(kind, NameScope::Module(module.name.clone()).key()))
                }) {
                    return NameScopeState::Unproven;
                }
                NameScopeState::Proven
            }
            NameScope::Unresolved => NameScopeState::Unproven,
            other => {
                let bucket = (kind, other.key());
                if self.truncated.contains(&bucket) {
                    NameScopeState::Truncated
                } else if self.proven.contains(&bucket) {
                    NameScopeState::Proven
                } else {
                    NameScopeState::Unproven
                }
            }
        }
    }
}

// ----------------------------------------------------------------- live scan

/// One document's name positions and the scopes its own live text proves.
///
/// Built per query by [`NameScan::scan`] from the document the caret is in (the
/// editor overlay when the client holds it open), so the four surfaces read one
/// scan. The scan is what makes the **overlay** authoritative: a declaration in
/// this document is answered from here, never from the index's entry for the same
/// path, which a still-unsaved edit has already invalidated.
#[derive(Debug, Clone)]
pub struct NameScan {
    path: PathBuf,
    references: Vec<ProjectNameRef>,
    /// The `(kind, scope-key)` buckets this document *declares* (its role's
    /// declaring vocabulary), so a name declared here is proven even when the
    /// frozen index predates it, and a name removed here stops being resolved
    /// from the frozen index.
    declared_buckets: BTreeSet<(NameKind, String)>,
    /// The document parsed semantically: without a semantic parse a value's
    /// position is a guess, so nothing this document declares is proven and no
    /// reference is reported unknown.
    complete: bool,
}

impl NameScan {
    /// The scan of `document`'s live text at `path`, with scopes resolved
    /// against `index`'s module table.
    pub fn scan(
        document: &ConfigDocument,
        role: ConfigRole,
        path: &Path,
        index: &ProjectNameIndex,
    ) -> NameScan {
        let references = scan_positions(document, role, Some(path), &index.modules);
        let owner = owner_of(Some(path), &index.modules);
        let (project, module): (bool, bool) = match role {
            ConfigRole::ProjectBuildProfile => (true, false),
            ConfigRole::ModuleBuildProfile => (false, owner.is_some()),
            _ => (false, false),
        };
        let mut declared_buckets = BTreeSet::new();
        for kind in NameKind::ALL {
            if project
                && matches!(
                    kind,
                    NameKind::Product | NameKind::SigningConfig | NameKind::BuildMode
                )
            {
                declared_buckets.insert((*kind, NameScope::Project.key()));
            }
            if module && matches!(kind, NameKind::ModuleTarget | NameKind::BuildOption) {
                let key = NameScope::Module(owner.unwrap_or_default().to_string()).key();
                declared_buckets.insert((*kind, key));
            }
        }
        NameScan {
            path: path.to_path_buf(),
            references,
            declared_buckets,
            complete: document.semantic().is_some(),
        }
    }

    /// The document this scan answers for.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every name-valued position, in source order.
    pub fn references(&self) -> &[ProjectNameRef] {
        &self.references
    }

    /// The name position whose literal contains `offset`, innermost first.
    pub fn at(&self, offset: TextPosition) -> Option<&ProjectNameRef> {
        self.references
            .iter()
            .filter(|reference| {
                reference.literal.start() <= offset && offset <= reference.literal.end()
            })
            .min_by_key(|reference| reference.literal.len())
    }

    /// Every declaration of `kind` in `scope`, overlay first.
    ///
    /// Declarations in the queried document come from this scan (the live text);
    /// every other document comes from the frozen index. A declaration in the
    /// index *for this document's path* is dropped: the live scan is the whole
    /// truth about the file the caret is in, so a name the user deleted while
    /// unsaved resolves to nothing and one they added resolves at once.
    pub fn declarations(
        &self,
        index: &ProjectNameIndex,
        kind: NameKind,
        scope: &NameScope,
    ) -> Vec<NameDeclaration> {
        let mut found: Vec<NameDeclaration> = index
            .declarations(kind, scope)
            .into_iter()
            .filter(|declaration| declaration.file != self.path)
            .cloned()
            .collect();
        if self.complete {
            for reference in &self.references {
                if reference.position() != NamePosition::Declaration || reference.kind() != kind {
                    continue;
                }
                let in_scope = match (scope, &reference.scope) {
                    (NameScope::EveryModule, NameScope::Module(_)) => true,
                    (want, here) => want == here,
                };
                if in_scope {
                    found.push(NameDeclaration {
                        kind,
                        value: reference.raw.clone(),
                        file: self.path.clone(),
                        scope: reference.scope.clone(),
                        range: reference.content,
                        site: reference.site.clone(),
                    });
                }
            }
        }
        found.sort_by(|left, right| {
            (&left.file, left.range.start()).cmp(&(&right.file, right.range.start()))
        });
        found
    }

    /// Whether `kind`/`scope` is proven, truncated, or was never read — overlay
    /// first: a scope this document declares is proven by the live scan whenever
    /// the document parsed, even when the frozen index has no entry for it.
    pub fn scope_state(
        &self,
        index: &ProjectNameIndex,
        kind: NameKind,
        scope: &NameScope,
    ) -> NameScopeState {
        let key = scope.key();
        if self.declared_buckets.contains(&(kind, key)) && self.complete {
            return NameScopeState::Proven;
        }
        index.scope_state(kind, scope)
    }

    /// The declarations of `kind`/`scope` whose name is exactly `value`.
    pub fn resolve(
        &self,
        index: &ProjectNameIndex,
        kind: NameKind,
        scope: &NameScope,
        value: &str,
    ) -> Vec<NameDeclaration> {
        self.declarations(index, kind, scope)
            .into_iter()
            .filter(|declaration| declaration.value == value)
            .collect()
    }
}

// ------------------------------------------------------------------ queries

/// Completion inside the name value the caret is in.
///
/// `None` means the caret is not on a name-valued position of this document, so
/// the caller keeps its own answer. `Some` is this model's whole answer for that
/// caret.
///
/// Only a **reference** completes. A declaration is the act of naming something
/// new, so offering it the names already declared in its own scope would be
/// offering the user what the file already says — the issue's
/// "声明不套用引用候选". A reference's candidates are exactly the declarations of
/// its vocabulary in its scope, filtered by the value typed so far and replaced
/// over exactly that value.
pub fn name_completion(
    scan: &NameScan,
    index: &ProjectNameIndex,
    offset: TextPosition,
) -> Option<CompletionOutcome> {
    let reference = scan.at(offset)?;
    if reference.position() == NamePosition::Declaration {
        // An honest empty answer, and `Complete`: there is nothing this model
        // offers here, not a candidate set it could not read.
        return Some(CompletionOutcome::empty());
    }
    let scope = reference.scope.clone();
    let state = scan.scope_state(index, reference.kind(), &scope);
    let mut declarations: Vec<NameDeclaration> = scan
        .declarations(index, reference.kind(), &scope)
        .into_iter()
        .filter(|declaration| !declaration.value.is_empty())
        .filter(|declaration| declaration.value.starts_with(&reference.raw))
        .collect();
    // Stable order: by name, then by the owning module, then by position, so two
    // runs on one project produce byte-identical candidates and a same-named
    // declaration of two modules reads as two distinct rows.
    declarations.sort_by(|left, right| {
        (&left.value, &left.scope, &left.file, left.range.start()).cmp(&(
            &right.value,
            &right.scope,
            &right.file,
            right.range.start(),
        ))
    });
    let mut items: Vec<ConfigCompletion> = Vec::new();
    // Whether the candidate budget cut this answer short. A union scope
    // (`EveryModule`: a `buildModeBinder` mapping names a target of *some*
    // module) can hold far more declarations than one answer carries, so the
    // budget is consumed here too and the answer says so — a candidate set the
    // budget shortened, reported as `Complete`, would claim the user is seeing
    // every name in scope.
    let mut budget_cut = false;
    // One candidate per distinct **(name, scope)** pair: two modules each
    // declaring a `default` target are two different identities, so collapsing
    // them by name alone would offer one row for a name belonging to two modules
    // A duplicate inside **one** scope is still folded
    // into that scope's row, whose detail says how many times it is declared.
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for declaration in declarations {
        if !seen.insert((declaration.value.clone(), declaration.scope.key())) {
            continue;
        }
        if items.len() >= index.limits().max_candidates {
            budget_cut = true;
            break;
        }
        let quoted =
            serde_json::to_string(&declaration.value).expect("serializing a string cannot fail");
        // JSON escapes are also JSON5 escapes. Escape apostrophes as well so
        // replacing content is safe inside either kind of source quote.
        let insert_text = quoted[1..quoted.len() - 1].replace('\'', "\\u0027");
        items.push(ConfigCompletion {
            label: declaration.value.clone(),
            kind: CompletionKind::Value,
            detail: Some(candidate_detail(&declaration, scan, index)),
            documentation: Some(format!(
                "{} of {}: declared by `{}` in `{}`.",
                declaration.kind.name(),
                declaration.scope.owner(),
                declaration.site(),
                declaration.file.display()
            )),
            insert_text,
            insert_text_is_snippet: false,
            // A name is one atomic token: the edit replaces the whole value, so a
            // tail after the caret is not left glued to the inserted name.
            replace: reference.content,
            // The sort key keeps the scope in front of the name for a union
            // answer, so a client that orders by `sortText` never shows one
            // module's `default` as the only row for both.
            sort_text: format!("{}\u{0}{})", declaration.scope.key(), declaration.value),
        });
    }
    let mut completeness = match state {
        NameScopeState::Proven => CompletionCompleteness::Complete,
        NameScopeState::Truncated => CompletionCompleteness::Truncated,
        NameScopeState::Unproven => CompletionCompleteness::Unavailable,
    };
    let mut degraded = Vec::new();
    if budget_cut {
        completeness = CompletionCompleteness::Truncated;
        degraded.push(Degraded::Budget {
            what: "name candidates",
            limit: index.limits().max_candidates,
        });
    }
    Some(CompletionOutcome {
        items,
        completeness,
        degraded,
    })
}

/// One candidate's detail: which scope owns it, and how many times it is declared
/// in that scope, so a `default` target of two modules reads as two distinct rows
/// and a doubled declaration says so.
fn candidate_detail(
    declaration: &NameDeclaration,
    scan: &NameScan,
    index: &ProjectNameIndex,
) -> String {
    let same_name = scan
        .declarations(index, declaration.kind, &declaration.scope)
        .iter()
        .filter(|other| other.value == declaration.value)
        .count();
    let mut detail = format!(
        "{} of {}",
        declaration.kind.name(),
        declaration.scope.owner()
    );
    if same_name > 1 {
        detail.push_str(&format!(" (declared {same_name} times)"));
    }
    detail
}

/// Hover for the name position under the caret.
///
/// A reference hovers as what it points at: the identity, every declaration that
/// answers to it in scope, and the field's contract. A declaration hovers as
/// itself: it belongs to the position the caret is on, and the hover says so
/// instead of pointing at a same-named object elsewhere.
pub fn name_hover(
    scan: &NameScan,
    index: &ProjectNameIndex,
    offset: TextPosition,
) -> Option<HoverOutcome> {
    let reference = scan.at(offset)?;
    let mut markdown = format!("### {}\n\n", reference.field.name());
    markdown.push_str(&format!("- name: `{}`\n", display_name(reference)));
    markdown.push_str(&format!("- vocabulary: {}\n", reference.kind().name()));
    markdown.push_str(&format!(
        "- position: {} of {}\n",
        reference.position().name(),
        reference.scope.owner()
    ));
    match reference.position() {
        NamePosition::Declaration => {
            markdown.push_str("- declared here\n");
            if reference.raw.is_empty() {
                markdown.push_str("- the declaration is still empty: no name yet\n");
            } else if let Some(twin) = scan.references().iter().find(|other| {
                other.position() == NamePosition::Declaration
                    && other.kind() == reference.kind()
                    && other.scope == reference.scope
                    && other.raw == reference.raw
                    && other.content != reference.content
            }) {
                // The same name declared twice in one document: the caret is on
                // one of them, and the hover names the other instead of pretending
                // there is only one.
                markdown.push_str(&format!(
                    "- also declared at `{}` in this document\n",
                    twin.site
                ));
            }
            markdown.push_str(&format!(
                "- declared by: `{}`\n",
                reference.kind().declared_by()
            ));
        }
        NamePosition::Reference => {
            markdown.push_str(&format!(
                "- declared by: `{}`\n",
                reference.kind().declared_by()
            ));
            if reference.raw.is_empty() {
                markdown.push_str("- the reference is still empty: no name chosen yet\n");
            } else {
                let scope = reference.scope.clone();
                match scan.scope_state(index, reference.kind(), &scope) {
                    NameScopeState::Unproven => markdown.push_str(&format!(
                        "- not checked: no {} declarations reached this load for {}\n",
                        reference.kind().name(),
                        scope.owner()
                    )),
                    state @ (NameScopeState::Proven | NameScopeState::Truncated) => {
                        let found = scan.resolve(index, reference.kind(), &scope, &reference.raw);
                        if found.is_empty() && state == NameScopeState::Truncated {
                            markdown.push_str(
                                "- not checked: declarations were read only partly (budget)\n",
                            );
                        } else if found.is_empty() {
                            markdown.push_str(&format!(
                                "- unknown: {} declares no {}\n",
                                scope.owner(),
                                reference.kind().name()
                            ));
                            for suggestion in suggestions(scan, index, reference) {
                                markdown.push_str(&format!("  - declared instead: {suggestion}\n"));
                            }
                        } else {
                            // Every declaration is listed **with the scope that
                            // owns it**: a union answer over two modules each
                            // declaring `default` reads as two rows, never one
                            // name detached from the module that declared it.
                            for declaration in found {
                                markdown.push_str(&format!(
                                    "- declaration: {} `{}` of {} in `{}`\n",
                                    declaration.kind.name(),
                                    declaration.site(),
                                    declaration.scope.owner(),
                                    declaration.file.display()
                                ));
                            }
                            if state == NameScopeState::Truncated {
                                markdown.push_str("- the scope was read only partly (budget)\n");
                            }
                        }
                    }
                }
            }
        }
    }
    Some(HoverOutcome {
        markdown,
        range: reference.content,
    })
}

/// The declared names closest to an unknown reference's spelling, so an `unknown`
/// hover names what the scope does have. Prefix first, then a shared first letter,
/// bounded to three. Each suggestion carries the scope that owns it, so a union
/// answer never shows one module's name as if it belonged to another.
fn suggestions(
    scan: &NameScan,
    index: &ProjectNameIndex,
    reference: &ProjectNameRef,
) -> Vec<String> {
    let mut found: Vec<(String, String)> = scan
        .declarations(index, reference.kind(), &reference.scope)
        .into_iter()
        .map(|declaration| (declaration.value, declaration.scope.key()))
        .filter(|(value, _)| !value.is_empty())
        .filter(|(value, _)| {
            value.starts_with(&reference.raw)
                || value
                    .chars()
                    .next()
                    .zip(reference.raw.chars().next())
                    .is_some_and(|(left, right)| left.eq_ignore_ascii_case(&right))
        })
        .collect();
    found.sort();
    found.dedup();
    found
        .into_iter()
        .take(3)
        .map(|(value, scope)| format!("`{value}` of {}", scope_name(&scope)))
        .collect()
}

/// A scope key, spelled back for a hover line. Only the two shapes a suggestion
/// can carry are named: the project's own vocabulary and one module's.
fn scope_name(key: &str) -> String {
    match key {
        "project" => "the project".to_string(),
        _ => match key.strip_prefix("module:") {
            Some(module) => format!("module `{module}`"),
            None => "the scope".to_string(),
        },
    }
}

fn display_name(reference: &ProjectNameRef) -> String {
    if reference.raw.is_empty() {
        "(empty)".to_string()
    } else {
        reference.raw.clone()
    }
}

/// One definition target: a document and the range that spells the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameDefinition {
    pub(crate) file: PathBuf,
    pub(crate) range: TextRange,
}

impl NameDefinition {
    /// The document that holds the target.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The exact range that spells the name, in [`file`](Self::file)'s text.
    pub fn range(&self) -> TextRange {
        self.range
    }
}

/// The definition targets of the name position under the caret.
///
/// A **reference** jumps to every declaration that answers to it in scope; an
/// unknown name, an empty value and an unread scope answer nothing rather than a
/// guessed location. A **declaration** jumps to itself — never to a same-named
/// object elsewhere, which is the whole point of a declaration having a position
/// of its own — and a declaration in an unread document still has its own range to
/// offer.
pub fn name_definitions(
    scan: &NameScan,
    index: &ProjectNameIndex,
    offset: TextPosition,
) -> Vec<NameDefinition> {
    let Some(reference) = scan.at(offset) else {
        return Vec::new();
    };
    if reference.position() == NamePosition::Declaration {
        return vec![NameDefinition {
            file: scan.path().to_path_buf(),
            range: reference.content,
        }];
    }
    if reference.raw.is_empty() {
        return Vec::new();
    }
    let scope = reference.scope.clone();
    let found = scan.resolve(index, reference.kind(), &scope, &reference.raw);
    let limit = index.limits().max_definitions;
    found
        .into_iter()
        .take(limit)
        .map(|declaration| NameDefinition {
            file: declaration.file,
            range: declaration.range,
        })
        .collect()
}

/// Unknown-name and duplicate-declaration diagnostics for one document.
///
/// Only proven answers are reported: an unknown name is one the scope proves and
/// does not declare, and an unread scope says nothing. The scanned document's own
/// declarations come from the overlay, so a collision the user just introduced is
/// reported now, not after a save.
pub fn name_diagnostics(scan: &NameScan, index: &ProjectNameIndex) -> Vec<ConfigDiagnostic> {
    let mut diagnostics = Vec::new();
    if !scan.complete {
        return diagnostics;
    }
    for reference in scan.references() {
        if reference.position() != NamePosition::Reference || reference.raw.is_empty() {
            continue;
        }
        match scan.scope_state(index, reference.kind(), &reference.scope) {
            NameScopeState::Proven => {
                // A project may carry a placeholder `product.signingConfig`
                // (`default`) without declaring any `signingConfigs`; debug
                // builds do not require signing and the real build succeeds.
                // Only a populated signing vocabulary makes a dangling
                // reference a proven unknown; otherwise stay silent.
                if reference.kind() == NameKind::SigningConfig
                    && !index.has_declarations(reference.kind(), &reference.scope)
                {
                    continue;
                }
                if scan
                    .resolve(index, reference.kind(), &reference.scope, &reference.raw)
                    .is_empty()
                {
                    let message = format!(
                        "{}: {} declares no {kind} `{}`",
                        reference.field.name(),
                        reference.scope.owner(),
                        reference.raw,
                        kind = reference.kind().name()
                    );
                    diagnostics.push(ConfigDiagnostic::new(
                        reference.content,
                        DiagnosticSeverity::Error,
                        "project-name-unknown",
                        message,
                        "project-name",
                    ));
                }
            }
            NameScopeState::Unproven | NameScopeState::Truncated => {}
        }
    }
    diagnostics.extend(duplicate_diagnostics(scan, index));
    diagnostics.sort_by(|left, right| {
        left.range
            .start()
            .cmp(&right.range.start())
            .then_with(|| left.range.end().cmp(&right.range.end()))
            .then_with(|| left.code.cmp(right.code))
    });
    diagnostics
}

/// Duplicate-declaration diagnostics for the scopes the queried document lives
/// in, restricted to that document.
///
/// A diagnostic sweep reports the collisions of *this* document: another
/// document's collisions are that document's own report, and a per-caret model
/// that re-read the whole project would make one file's problem the other file's
/// diagnostic.
fn duplicate_diagnostics(scan: &NameScan, index: &ProjectNameIndex) -> Vec<ConfigDiagnostic> {
    let mut scopes: BTreeSet<(NameKind, NameScope)> = BTreeSet::new();
    for reference in scan.references() {
        if reference.position() == NamePosition::Declaration {
            scopes.insert((reference.kind(), reference.scope.clone()));
        }
    }
    let mut diagnostics = Vec::new();
    for (kind, scope) in scopes {
        let in_this_document = scan.declarations(index, kind, &scope);
        let mine: Vec<&NameDeclaration> = in_this_document
            .iter()
            .filter(|declaration| declaration.file == scan.path())
            .collect();
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for declaration in &mine {
            *counts.entry(declaration.value.as_str()).or_default() += 1;
        }
        for declaration in &mine {
            let count = counts
                .get(declaration.value.as_str())
                .copied()
                .unwrap_or_default();
            if count > 1 {
                diagnostics.push(ConfigDiagnostic::new(
                    declaration.range,
                    DiagnosticSeverity::Warning,
                    "project-name-duplicate",
                    format!(
                        "{} `{}` is declared {count} times in {}",
                        kind.name(),
                        declaration.value,
                        scope.owner()
                    ),
                    "project-name",
                ));
            }
        }
    }
    diagnostics
}
