//! Protocol-agnostic values of the HarmonyOS resource model.
//!
//! Nothing under `resources` depends on `lsp_types`, reads a file or starts a
//! process. Every range here is a **UTF-8 byte range** over the source text the
//! declaration or occurrence was read from; converting one to an LSP UTF-16
//! range is `features::lsp_projection`'s job, through a document's
//! [`LineIndex`](crate::text::LineIndex).
//!
//! # Identity
//!
//! A resource is identified by [`ResourceId`] — a [`ResourceKind`] plus a name
//! — no matter where it is spelled:
//!
//! * an ETS `$r('app.string.app_name')` call,
//! * a config value such as `"$string:app_name"`,
//! * an element JSON entry `{ "name": "app_name", "value": "…" }`,
//! * a `media/icon.png` file name.
//!
//! The same identity can be declared once per *scope* (module vs `AppScope`),
//! once per *resource root* of a scope (a module's `src/main` and each source
//! set the served product activates) and once per *qualifier* directory
//! (`base`, `en_US`, `dark`, …). Those are variants, not conflicts: the merge
//! order decides between them. Only a second declaration of the same identity
//! that the **same root, same scope and same qualifier** contribute is a
//! duplicate.

use std::path::PathBuf;

use crate::text::TextRange;
use text_size::TextSize;

/// The type segment of a resource identity: `app.<kind>.<name>`.
///
/// The ten element kinds come from the element Schema's top-level keys and the
/// element directory's name; `Media` and `Profile` come from the `media/` and
/// `profile/` directories, whose file *names* are the resource names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceKind {
    String,
    Color,
    Float,
    Integer,
    Boolean,
    IntArray,
    StrArray,
    Plural,
    Pattern,
    Theme,
    Media,
    Profile,
}

impl ResourceKind {
    /// Every kind, in the stable order the index and every answer use.
    pub const ALL: &'static [ResourceKind] = &[
        ResourceKind::String,
        ResourceKind::Color,
        ResourceKind::Float,
        ResourceKind::Integer,
        ResourceKind::Boolean,
        ResourceKind::IntArray,
        ResourceKind::StrArray,
        ResourceKind::Plural,
        ResourceKind::Pattern,
        ResourceKind::Theme,
        ResourceKind::Media,
        ResourceKind::Profile,
    ];

    /// A stable, lower-case spelling, identical to the element key / directory
    /// name and to the `$type:name` type segment.
    pub const fn name(self) -> &'static str {
        match self {
            ResourceKind::String => "string",
            ResourceKind::Color => "color",
            ResourceKind::Float => "float",
            ResourceKind::Integer => "integer",
            ResourceKind::Boolean => "boolean",
            ResourceKind::IntArray => "intarray",
            ResourceKind::StrArray => "strarray",
            ResourceKind::Plural => "plural",
            ResourceKind::Pattern => "pattern",
            ResourceKind::Theme => "theme",
            ResourceKind::Media => "media",
            ResourceKind::Profile => "profile",
        }
    }

    /// The kind an element key or a `$type:` / `app.type` segment names.
    ///
    /// `None` for an unknown spelling: a `$r('app.frobnicate.x')` call must
    /// fail closed rather than borrow a nearby kind. Every comparison is
    /// case-sensitive, because the HarmonyOS resource compiler's keys are
    /// lower-case and a case-folded match would accept `app.String.x`.
    pub fn from_element_key(key: &str) -> Option<ResourceKind> {
        ResourceKind::ALL
            .iter()
            .copied()
            .find(|kind| kind.name() == key)
    }
}

/// The identity of a resource, independent of where it is declared or used.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceId {
    pub kind: ResourceKind,
    pub name: String,
}

impl ResourceId {
    pub fn new(kind: ResourceKind, name: impl Into<String>) -> ResourceId {
        ResourceId {
            kind,
            name: name.into(),
        }
    }

    /// The canonical spelling `app.<kind>.<name>`.
    pub fn display(&self) -> String {
        format!("app.{}.{}", self.kind.name(), self.name)
    }
}

/// Parse a configuration reference value such as `$string:app_name`.
///
/// The spelling is exactly `$<kind>:<name>` over the known kinds: `None` for
/// anything else (`$rawfile:x`, `$sys.string.x`, a plain string, an empty
/// name). The kind is never case-folded.
pub fn parse_config_reference(value: &str) -> Option<ResourceId> {
    let rest = value.strip_prefix('$')?;
    let (kind, name) = rest.split_once(':')?;
    if name.is_empty() {
        return None;
    }
    let kind = ResourceKind::from_element_key(kind)?;
    Some(ResourceId::new(kind, name))
}

/// The declared shape of an element entry's `value`, used by hover and by the
/// config reference reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceValueKind {
    String,
    Integer,
    Float,
    Boolean,
    Array,
    Object,
    /// A value that is itself a `$type:name` resource reference.
    Reference,
}

impl ResourceValueKind {
    pub const fn name(self) -> &'static str {
        match self {
            ResourceValueKind::String => "string",
            ResourceValueKind::Integer => "integer",
            ResourceValueKind::Float => "float",
            ResourceValueKind::Boolean => "boolean",
            ResourceValueKind::Array => "array",
            ResourceValueKind::Object => "object",
            ResourceValueKind::Reference => "reference",
        }
    }
}

/// One file a declaration lives in, with the qualifier directory that selects
/// it at runtime (`None` is `base`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceVariant {
    pub qualifier: Option<String>,
    pub file: PathBuf,
}

impl ResourceVariant {
    /// A stable sort key that puts `base` before every qualifier and orders the
    /// qualifiers lexicographically.
    pub fn sort_key(&self) -> (bool, &str, &PathBuf) {
        (
            self.qualifier.is_some(),
            self.qualifier.as_deref().unwrap_or(""),
            &self.file,
        )
    }
}

/// One declaration of a resource identity in one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceDecl {
    pub id: ResourceId,
    pub value_kind: ResourceValueKind,
    pub file: PathBuf,
    /// The qualifier directory, or `None` for `base`.
    pub variant: Option<String>,
    /// Exact source byte range of the declared `name` value (media/profile
    /// declarations have no text, so theirs is empty at offset 0).
    pub name_range: TextRange,
    /// Exact source byte range of the declared `value`, when the declaration
    /// spelling has one.
    pub value_range: Option<TextRange>,
    /// The whole declaration object's source range (empty for media/profile).
    pub file_range: TextRange,
    /// The project part that owns this declaration. Two declarations conflict
    /// only when this is equal: a module, `AppScope` and a declared dependency
    /// may each declare the same identity.
    pub scope: ResourceScope,
}

impl ResourceDecl {
    /// Whether this declaration is in the unqualified `base` directory.
    pub fn is_base(&self) -> bool {
        self.variant.is_none()
    }

    /// The owning module's name, or `None` when the owner is `AppScope` or an
    /// installed package.
    pub fn module(&self) -> Option<&str> {
        self.scope.module_name()
    }

    /// The `(qualifier, file)` pair this declaration lives in.
    pub fn variant_ref(&self) -> ResourceVariant {
        ResourceVariant {
            qualifier: self.variant.clone(),
            file: self.file.clone(),
        }
    }

    /// Stable definition ordering: `base` first, then qualifier name, then file
    /// path, then source position.
    pub fn sort_key(&self) -> (bool, &str, &PathBuf, TextSize) {
        (
            self.variant.is_some(),
            self.variant.as_deref().unwrap_or(""),
            &self.file,
            self.name_range.start(),
        )
    }
}

/// Which kind of dependency a declared resource dependency is.
///
/// The two kinds are different facts with different owners: an HSP edge names
/// another module of **this** project and is declared by a manifest
/// ([`crate::project::ModuleDependency`]), while an ohpm edge names an
/// installed package and is declared by `oh-package.json5`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceDependencyKind {
    /// An HSP dependency: another module of this project.
    Module,
    /// A HAR/ohpm package dependency, installed under `oh_modules`.
    Package,
}

impl ResourceDependencyKind {
    /// The stable, lower-case spelling a reason string uses.
    pub const fn name(self) -> &'static str {
        match self {
            ResourceDependencyKind::Module => "hsp",
            ResourceDependencyKind::Package => "har",
        }
    }

    /// The priority rank between two dependencies of one module: an HSP module
    /// outranks an installed package.
    ///
    /// HarmonyOS specifies that a module shadows its dependencies and that the
    /// application scope is shadowed by all of them, but it does **not** order
    /// two dependencies of the same module against each other. This rank is
    /// therefore this implementation's tie-break, stated rather than implied:
    /// a project-local HSP is nearer the project than an installed package, so
    /// it shadows it.
    pub(crate) const fn rank(self) -> u8 {
        match self {
            ResourceDependencyKind::Module => 0,
            ResourceDependencyKind::Package => 1,
        }
    }
}

/// Which project part a resource root belongs to.
///
/// The scope is the **identity of the visibility**: a declaration's scope says
/// who owns it, and [`ResourceVisibility`](super::ResourceVisibility) ranks
/// scopes to decide which declaration wins when the same identity is declared
/// more than once. `ResourceDecl::module` alone could not answer that — an HSP
/// dependency and the current module are both "a module", and an installed
/// package is not a module at all.
///
/// The three scopes are mutually exclusive and together exhaustive: a
/// declaration is either in the owning module, in the application's own
/// `AppScope`, or in a declared dependency that owns no resource root of this
/// project.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceScope {
    /// `<module>/src/main/resources` — the module named here. A module the
    /// current module declares an HSP dependency on keeps this scope; being a
    /// dependency is a *distance*, not a different kind of owner.
    ///
    /// The name is always a **real module of this project**: an HSP declaration
    /// the project could not place becomes [`ResourceScope::Dependency`]
    /// instead of a guess at which module the manifest meant.
    Module(String),
    /// `<project>/AppScope/resources` — the application's own resources, and the
    /// lowest-priority scope every merged answer sees.
    AppScope,
    /// A declared dependency that owns no indexed root of this project: an
    /// installed HAR/ohpm package's resource root, or an HSP edge the project
    /// could not place. No root the index keeps ever carries this scope, so it
    /// is how an answer says "declared but not observed" instead of borrowing
    /// the resources of a module that shares the declared spelling.
    Dependency {
        kind: ResourceDependencyKind,
        name: String,
    },
}

impl ResourceScope {
    /// The stable kind token of a scope; `Module` carries its name, so this
    /// says what kind of owner the scope is, not which one.
    pub fn name(&self) -> &'static str {
        match self {
            ResourceScope::Module(_) => "module",
            ResourceScope::AppScope => "app-scope",
            ResourceScope::Dependency { .. } => "dependency",
        }
    }

    /// The owning module's name, for the scopes that have one.
    pub fn module_name(&self) -> Option<&str> {
        match self {
            ResourceScope::Module(name) => Some(name),
            ResourceScope::AppScope | ResourceScope::Dependency { .. } => None,
        }
    }

    /// A stable one-line spelling for a message: `app-scope`, `module library`
    /// or `har @ohos/library`.
    pub fn display(&self) -> String {
        match self {
            ResourceScope::Module(name) => format!("module {name}"),
            ResourceScope::AppScope => "app-scope".to_string(),
            ResourceScope::Dependency { kind, name } => format!("{} {name}", kind.name()),
        }
    }
}

/// One canonical resource root the index was built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRoot {
    pub dir: PathBuf,
    pub scope: ResourceScope,
}

/// How much of the truth an index holds.
///
/// The schema registry's rule applies to resources too: a truncated or
/// unreadable input is **reported**, never silently treated as "the resource
/// does not exist". A consumer that is about to turn "not found" into a
/// diagnostic must first check [`ResourceCompleteness::is_complete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceCompleteness {
    /// Every configured root was read within budget.
    Complete,
    /// Something was skipped: a file that does not parse, a budget cap, a
    /// missing directory. [`Self::reasons`] names each one.
    Partial { reasons: Vec<String> },
    /// No root contributed any input at all.
    Missing,
}

impl ResourceCompleteness {
    pub fn is_complete(&self) -> bool {
        matches!(self, ResourceCompleteness::Complete)
    }

    /// The reasons this index is not complete; empty for `Complete`.
    pub fn reasons(&self) -> &[String] {
        match self {
            ResourceCompleteness::Partial { reasons } => reasons,
            ResourceCompleteness::Complete | ResourceCompleteness::Missing => &[],
        }
    }

    /// A stable token for logs and diagnostic result ids.
    pub fn token(&self) -> &'static str {
        match self {
            ResourceCompleteness::Complete => "complete",
            ResourceCompleteness::Partial { .. } => "partial",
            ResourceCompleteness::Missing => "missing",
        }
    }
}

/// The budgets every [`build_index`](super::build_index) and resource query
/// runs under.
///
/// The defaults are P0 values chosen so that a medium HarmonyOS project (a few
/// thousand files, tens of thousands of declarations) builds comfortably while
/// a pathological input is bounded. They are fields, not constants, so a test
/// can drive the truncation path with a one-item budget and assert the
/// observable incompleteness instead of hoping a large fixture trips it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLimits {
    /// Resource files examined per index build.
    pub max_files: usize,
    /// Declarations held by one index.
    pub max_declarations: usize,
    /// Decoded name + value bytes read from one element file.
    pub max_string_bytes: usize,
    /// How deep a `$type:name` chain is followed (P1 uses it; P0 records it so
    /// the field does not appear later as a silent behaviour change).
    pub max_reference_depth: usize,
    /// Diagnostics returned by one call.
    pub max_diagnostics: usize,
    /// Completion candidates returned by one call.
    pub max_completions: usize,
    /// Bytes of the hover's **textual** markdown (metadata and documentation
    /// summary). A media preview's embedded image data is bounded separately
    /// by [`super::preview::MAX_PREVIEW_BYTES`] and is appended after this
    /// summary, so the bound never truncates an image payload.
    pub max_hover_bytes: usize,
    /// Dependency scopes one visibility walk may collect before it stops and
    /// reports itself incomplete.
    ///
    /// The walk is a bounded graph traversal, so this is the bound that makes it
    /// one: a module whose dependency graph is a deep chain or a wide fan-out
    /// stops here instead of walking the whole project graph. Hitting it is
    /// reported ([`VisibilityCompleteness`](super::VisibilityCompleteness)),
    /// never presented as the complete set.
    pub max_dependency_scopes: usize,
    /// How many dependency edges deep a visibility walk follows. `1` is the
    /// declared-only shape; `0` is "no dependency contributes", which is the
    /// pre-dependency answer.
    pub max_dependency_depth: usize,
    /// Locations one `references` answer enumerates, and uses one rename plan
    /// may rewrite.
    ///
    /// A longer list truncates and says so ([`super::rename`]); for rename the
    /// truncation is a refusal, because an edit set that stopped early is
    /// exactly the partial edit the fail-closed rule forbids.
    pub max_references: usize,
}

impl Default for ResourceLimits {
    fn default() -> ResourceLimits {
        ResourceLimits {
            max_files: 4_096,
            max_declarations: 65_536,
            max_string_bytes: 64 * 1024,
            max_reference_depth: 16,
            max_diagnostics: 256,
            max_completions: 256,
            max_hover_bytes: 4 * 1024,
            // A HarmonyOS project nests a handful of HSP layers; eight is well
            // past any real chain and still bounds a pathological graph.
            max_dependency_scopes: 64,
            max_dependency_depth: 8,
            // A widely-used string can be referenced thousands of times; the
            // cap bounds one answer's work and is observable either as a
            // degraded references list or a refused rename.
            max_references: 4_096,
        }
    }
}

/// One resource completion candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RCompletionItem {
    /// What is inserted: a namespace (`app`), a kind (`string`), or a resource
    /// name. Never includes the `app.`/`string.` prefix already in the literal.
    pub label: String,
    /// The kind the candidate belongs to, when the candidate *is* a kind or a
    /// name. `None` for the `app` namespace.
    pub kind: Option<ResourceKind>,
    /// A short human-readable note (declaration count, variant count).
    pub detail: Option<String>,
    /// Exactly the text to insert into the literal's current segment, escaped
    /// for the literal's quote.
    pub insert_text: String,
}

/// A bounded `$r` completion answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RCompletionOutcome {
    pub items: Vec<RCompletionItem>,
    /// The byte range in the document every item replaces. It covers only the
    /// segment being typed, never the quotes or the earlier segments.
    pub replace: TextRange,
    /// `true` when a budget capped the candidates or the index is not complete.
    /// The reasons are in `degraded`, so incompleteness is never silent.
    pub is_incomplete: bool,
    pub degraded: Vec<String>,
}

impl RCompletionOutcome {
    /// An answer that claims nothing at `offset`.
    pub fn empty(offset: TextSize) -> RCompletionOutcome {
        RCompletionOutcome {
            items: Vec::new(),
            replace: TextRange::empty(offset),
            is_incomplete: false,
            degraded: Vec::new(),
        }
    }
}

/// One definition target: a declaration's file and exact `name` range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RDefinitionTarget {
    pub file: PathBuf,
    pub range: TextRange,
    pub id: ResourceId,
    pub variant: Option<String>,
    pub module: Option<String>,
}

/// Every declaration a `$r` reference resolves to, `base` first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RDefinitionOutcome {
    pub targets: Vec<RDefinitionTarget>,
}

/// A bounded hover answer for a `$r` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RHoverOutcome {
    pub markdown: String,
    /// The source range the hover describes: the reference's string literal.
    pub range: TextRange,
    pub degraded: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_has_a_distinct_stable_name() {
        let mut names: Vec<&str> = ResourceKind::ALL.iter().map(|kind| kind.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ResourceKind::ALL.len());
        for kind in ResourceKind::ALL {
            assert_eq!(ResourceKind::from_element_key(kind.name()), Some(*kind));
        }
    }

    #[test]
    fn an_unknown_or_case_folded_key_is_refused() {
        assert_eq!(ResourceKind::from_element_key("frobnicate"), None);
        assert_eq!(ResourceKind::from_element_key("String"), None);
        assert_eq!(
            ResourceKind::from_element_key("string"),
            Some(ResourceKind::String)
        );
    }

    #[test]
    fn display_is_the_canonical_three_segment_spelling() {
        let id = ResourceId::new(ResourceKind::String, "app_name");
        assert_eq!(id.display(), "app.string.app_name");
    }

    #[test]
    fn completeness_tokens_and_reasons_are_stable() {
        assert_eq!(ResourceCompleteness::Complete.token(), "complete");
        assert_eq!(ResourceCompleteness::Missing.token(), "missing");
        let partial = ResourceCompleteness::Partial {
            reasons: vec!["x".to_string()],
        };
        assert_eq!(partial.token(), "partial");
        assert_eq!(partial.reasons(), ["x".to_string()]);
        assert!(!partial.is_complete());
        assert!(ResourceCompleteness::Complete.reasons().is_empty());
    }

    #[test]
    fn the_default_limits_are_the_p0_values() {
        let limits = ResourceLimits::default();
        assert_eq!(limits.max_files, 4_096);
        assert_eq!(limits.max_declarations, 65_536);
        assert_eq!(limits.max_completions, 256);
        assert!(limits.max_hover_bytes > 0);
        // The dependency walk's own bounds: a value, not a promise, so a test
        // can reach the cap with a hermetic graph.
        assert_eq!(limits.max_dependency_scopes, 64);
        assert_eq!(limits.max_dependency_depth, 8);
        // The references/rename budget is a value, so a test can reach the
        // truncation (references) and refusal (rename) paths with a small one.
        assert_eq!(limits.max_references, 4_096);
    }

    #[test]
    fn scopes_name_themselves_and_a_scope_reads_its_module() {
        assert_eq!(ResourceScope::Module("entry".into()).name(), "module");
        assert_eq!(ResourceScope::AppScope.name(), "app-scope");
        assert_eq!(
            ResourceScope::Dependency {
                kind: ResourceDependencyKind::Package,
                name: "@ohos/library".into(),
            }
            .name(),
            "dependency"
        );
        assert_eq!(
            ResourceScope::Module("entry".into()).module_name(),
            Some("entry")
        );
        assert_eq!(ResourceScope::AppScope.module_name(), None);
        assert_eq!(
            ResourceScope::Dependency {
                kind: ResourceDependencyKind::Package,
                name: "@ohos/library".into(),
            }
            .display(),
            "har @ohos/library"
        );
        assert_eq!(
            ResourceScope::Module("library".into()).display(),
            "module library"
        );
    }

    #[test]
    fn the_dependency_kind_order_puts_an_hsp_before_a_package() {
        let mut kinds = [
            ResourceDependencyKind::Package,
            ResourceDependencyKind::Module,
        ];
        kinds.sort();
        assert_eq!(
            kinds,
            [
                ResourceDependencyKind::Module,
                ResourceDependencyKind::Package
            ]
        );
        assert_eq!(ResourceDependencyKind::Module.name(), "hsp");
        assert_eq!(ResourceDependencyKind::Package.name(), "har");
    }
}
