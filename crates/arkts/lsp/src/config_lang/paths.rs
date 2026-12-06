//! Path-valued configuration fields: the **one** model behind completion,
//! hover, definition and missing-target diagnostics for the relative paths a
//! HarmonyOS project's configuration files carry.
//!
//! # What this owns
//!
//! * **Which value is a path** ([`PathField`], [`PATH_FAMILY`]): a key-path
//!   selector per [`ConfigRole`] and the field declaration it names. There is
//!   exactly one declaration table (owned by
//!   [`config_lang::schema::overlay`](super::schema::overlay)), so the four
//!   protocol surfaces cannot disagree about a field.
//! * **What a path is relative to** ([`PathBase`]): the directory of the
//!   configuration file itself, or the module's `src/main` (the module
//!   manifest's base). One rule per field, derived from the role and the
//!   document's own path — never from the file's text.
//! * **What the target universe is** ([`PathIndex`], built once from
//!   [`PathInputs`]): the frozen, IO-free view of the project's files and
//!   directories. Its builder is pure; the state owner flattens the published
//!   inputs into [`PathInputs`] at load time, which is what makes every query
//!   read no file (`R1-NO-QUERY-IO`). An editor overlay contributes no target —
//!   it is authoritative for the text a query analyses, while a target exists
//!   because a load published it — so opening or closing a buffer cannot move
//!   what a path resolves to.
//!
//! # Conservative by construction
//!
//! A target is reported **missing** only when the frozen inputs *prove* it:
//! either a load probed the path and found nothing, or the target's own parent
//! directory is part of the inputs and its listing has no such entry. A value
//! that is empty, a `${...}`/`%...%`/`$VAR` placeholder, an absolute path, a
//! non-`file:` URI, a value that escapes the project root, or a target whose
//! parent was never enumerated is [`PathResolution::Unprovable`] — the field
//! answers no completion, resolves nothing and reports no diagnostic instead of
//! guessing. An unenumerated parent is the common case for a project input a
//! load never read, and it degrades to silence rather than to a false positive.
//!
//! # The support matrix
//!
//! | field | role | key path | base | visible targets | diagnostic |
//! | --- | --- | --- | --- | --- | --- |
//! | `srcEntry` | `ModuleManifest` | `module.srcEntry` | `<module>/src/main` | source files, directories | missing / wrong kind |
//! | `srcEntry` | `ModuleManifest` | `module.abilities[*].srcEntry` | `<module>/src/main` | source files, directories | missing / wrong kind |
//! | `srcEntry` | `ModuleManifest` | `module.extensionAbilities[*].srcEntry` | `<module>/src/main` | source files, directories | missing / wrong kind |
//! | `srcPath` | `ProjectBuildProfile` | `modules[*].srcPath` | `<project>` | directories | missing / wrong kind |
//! | `main` | `ModulePackage` | `main` | `<module>` | source files, directories | missing / wrong kind |
//! | `types` | `ModulePackage` | `types` | `<module>` | source files, directories | missing / wrong kind |
//! | local dependency | `ModulePackage`/`ProjectPackage` | `dependencies[name]`, `devDependencies[name]` with a `file:` scheme | the package's directory | directories | missing / wrong kind |
//!
//! The field inventory was checked against a real DevEco 26.0.0.851
//! installation: a Stage `module.json5` is a **wrapped** document
//! (`{ "module": { ... } }`), and `srcEntry` appears below that one wrapper — at
//! `module.srcEntry`, `module.abilities[*].srcEntry` and
//! `module.extensionAbilities[*].srcEntry` — which is why every
//! `ModuleManifest` rule starts with an explicit `module` segment. An unwrapped
//! document is not a Stage module manifest and claims nothing. `srcPath` appears
//! in both hvigor build-profile schemas; `main`/`types` appear only in the
//! **module-level** `oh-package.json5` schema (`oh-package-json5-schema.json`),
//! not in `oh-package-json5-schema-project.json`, which is why those two rules
//! are restricted to [`ConfigRole::ModulePackage`]. `dynamicDependencies` is
//! deliberately **not** a first-batch field: it was not among the verified
//! evidence, so it stays out rather than being guessed at.
//!
//! # Ranges
//!
//! Every range here is a UTF-8 byte range over the document text; the
//! projection layer converts it. A reference's [`content`](ConfigPathRef::content)
//! is the exact range between the string's quotes — what a diagnostic underlines
//! and a text edit replaces — and [`literal`](ConfigPathRef::literal) is the
//! whole string including its quotes.
//!
//! A value that carries a backslash is treated as a placeholder: in JSON5 a
//! backslash introduces an escape, so the raw spelling is not the value's text
//! and editing it by byte offset would not be the edit the user sees. Refusing
//! to model it is the honest answer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::text::{TextPosition, TextRange};

use super::model::{
    CompletionCompleteness, CompletionKind, CompletionOutcome, ConfigCompletion, ConfigDiagnostic,
    ConfigRole, DiagnosticSeverity, HoverOutcome,
};
use super::roles::ConfigLayout;
use super::schema::overlay::{
    ConfigFacts, FactValue, FieldRef, PATH_FAMILY, PATH_RULES, PathBase, PathFieldDeclaration,
    PathRuleApplies, PathRuleDescriptor, PathRuleKind, PathTargetKind, RuleOrigin, RuleOutcome,
};
use super::syntax::{ConfigDocument, CstKind};

// ------------------------------------------------------------------ fields

/// One path-valued configuration field.
///
/// The base, target kind and scheme gate are properties **of the field**, so a
/// rule table row only names the field and its key path. A second spelling of
/// "what a `srcEntry` is relative to" is therefore impossible to add by
/// accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum PathField {
    /// `module.json5`'s `srcEntry`.
    ModuleSrcEntry,
    /// `module.json5`'s `abilities[].srcEntry`.
    AbilitySrcEntry,
    /// `module.json5`'s `extensionAbilities[].srcEntry`.
    ExtensionAbilitySrcEntry,
    /// `build-profile.json5`'s `modules[].srcPath`.
    ModuleSrcPath,
    /// `oh-package.json5`'s `main` (module-level only).
    PackageMain,
    /// `oh-package.json5`'s `types` (module-level only).
    PackageTypes,
    /// A local dependency: a `dependencies[name]` / `devDependencies[name]`
    /// value carrying the `file:` scheme.
    FileDependency,
    /// A startup task's `srcEntry` inside a startup profile document.
    StartupSrcEntry,
    /// A module target's customized resource directory.
    TargetResourceDir,
    /// `module.json5`'s `module.appStartup` profile reference.
    AppStartupProfile,
}

impl PathField {
    /// Every field, in the order the support matrix lists them.
    ///
    /// Test-only: the enumeration exists so the invariant test can check that
    /// every field has exactly one declaration and one selector (a field removed
    /// from the enum is a compile error here, and a selector naming an id
    /// outside this list fails the test).
    #[cfg(test)]
    pub(crate) const ALL: &'static [PathField] = &[
        PathField::ModuleSrcEntry,
        PathField::AbilitySrcEntry,
        PathField::ExtensionAbilitySrcEntry,
        PathField::ModuleSrcPath,
        PathField::PackageMain,
        PathField::PackageTypes,
        PathField::FileDependency,
        PathField::StartupSrcEntry,
        PathField::TargetResourceDir,
        PathField::AppStartupProfile,
    ];

    /// The stable id the declaration tables state for this field.
    ///
    /// The enum is the identity the rest of `config_lang` uses; the id is how
    /// the declaration in [`PATH_FAMILY`] is found. Neither carries a second
    /// copy of the field's base, target or scheme.
    pub(crate) const fn id(self) -> &'static str {
        match self {
            PathField::ModuleSrcEntry => "module-src-entry",
            PathField::AbilitySrcEntry => "ability-src-entry",
            PathField::ExtensionAbilitySrcEntry => "extension-ability-src-entry",
            PathField::ModuleSrcPath => "module-src-path",
            PathField::PackageMain => "package-main",
            PathField::PackageTypes => "package-types",
            PathField::FileDependency => "file-dependency",
            PathField::StartupSrcEntry => "startup-src-entry",
            PathField::TargetResourceDir => "target-resource-dir",
            PathField::AppStartupProfile => "app-startup-profile",
        }
    }

    /// The field an id names, when it names one.
    pub(crate) fn from_id(id: &str) -> Option<PathField> {
        match id {
            "module-src-entry" => Some(PathField::ModuleSrcEntry),
            "ability-src-entry" => Some(PathField::AbilitySrcEntry),
            "extension-ability-src-entry" => Some(PathField::ExtensionAbilitySrcEntry),
            "module-src-path" => Some(PathField::ModuleSrcPath),
            "package-main" => Some(PathField::PackageMain),
            "package-types" => Some(PathField::PackageTypes),
            "file-dependency" => Some(PathField::FileDependency),
            "startup-src-entry" => Some(PathField::StartupSrcEntry),
            "target-resource-dir" => Some(PathField::TargetResourceDir),
            "app-startup-profile" => Some(PathField::AppStartupProfile),
            _ => None,
        }
    }

    /// The one declaration every ability reads.
    ///
    /// The declaration, not a method body, is the source of the base, target
    /// kind, scheme gate and the two producer identities — so completion,
    /// hover, definition and diagnostics cannot answer from different rules.
    pub(crate) fn declaration(self) -> &'static PathFieldDeclaration {
        PATH_FAMILY
            .field(self.id())
            .expect("every PathField has exactly one declaration in PATH_FAMILY")
    }

    /// The stable name used in hovers, diagnostics and the support matrix.
    pub(crate) fn name(self) -> &'static str {
        self.declaration().name
    }

    /// The directory the value is relative to.
    pub(crate) fn base(self) -> PathBase {
        self.declaration().base
    }

    /// What the value must name.
    pub(crate) fn target(self) -> PathTargetKind {
        self.declaration().target
    }

    /// The URI scheme the value must carry before the path text, when the field
    /// is scheme-gated. `None` means the whole value is the path.
    pub(crate) fn scheme(self) -> Option<&'static str> {
        self.declaration().scheme
    }
}

/// The field `role` declares at key path `segments`, when the family has one.
///
/// The selector table lives in `config_lang::schema::overlay` with the field
/// declarations; this function only maps the declared id back to the enum the
/// rest of the module compares.
pub(crate) fn field_for(role: ConfigRole, segments: &[String]) -> Option<PathField> {
    PATH_FAMILY
        .field_for(role, segments)
        .and_then(|declaration| PathField::from_id(declaration.id))
}

// ------------------------------------------------------------- references

/// One path-valued field occurrence in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPathRef {
    pub(crate) field: PathField,
    /// The key path of the value in its document.
    pub(crate) segments: Vec<String>,
    /// The byte range between the string's quotes.
    pub(crate) content: TextRange,
    /// The whole string literal, quotes included.
    pub(crate) literal: TextRange,
    /// The raw spelling between the quotes, exactly as the document holds it.
    pub(crate) raw: String,
    /// Where the path text starts inside [`raw`](Self::raw): after the field's
    /// scheme, or at zero when the field is not scheme-gated.
    pub(crate) path_offset: u32,
    /// The directory the value resolves against.
    pub(crate) base: PathBuf,
}

/// Every path-valued field of `document`, in source order.
///
/// Pure: it reads the tolerant tree, the role the layout assigned to
/// `document_path` and that layout's module roots. A value whose key path no
/// rule claims, a value inside an object that is not a member's value (a key),
/// and a value whose base directory cannot be derived are all skipped.
pub fn path_references(
    document: &ConfigDocument,
    role: ConfigRole,
    document_path: &Path,
    layout: &ConfigLayout,
) -> Vec<ConfigPathRef> {
    let text = document.text();
    let cst = document.cst();
    let mut references = Vec::new();
    for token in cst.strings() {
        let Some(node) = cst.node_at(token.full.start()) else {
            continue;
        };
        if cst.node(node).kind != CstKind::String {
            continue;
        }
        // A string is a *value* only when its parent member's value node is the
        // string itself. A key spells the same key path as its value, so
        // without this the key would be modelled as a path occurrence too.
        let Some(parent) = cst.node(node).parent else {
            continue;
        };
        match cst.node(parent).kind {
            // A string in an array is always a value; an array of path strings
            // (`targets[].resource.directories[]`) is a declared path field.
            CstKind::Array => {}
            CstKind::Member => {
                if cst.member_value(parent).map(|value| cst.node_range(value)) != Some(token.full) {
                    continue;
                }
            }
            _ => continue,
        }
        let Some(segments) = cst.path_of(node) else {
            continue;
        };
        let Some(field) = field_for(role, &segments) else {
            continue;
        };
        let Some(base) = base_dir(field, document_path, layout) else {
            continue;
        };
        let raw = text[token.content].to_string();
        let Some(path_offset) = path_offset(field, &raw) else {
            continue;
        };
        references.push(ConfigPathRef {
            field,
            segments,
            content: token.content,
            literal: token.full,
            raw,
            path_offset,
            base,
        });
    }
    references
}

/// Where the path text starts in `raw`, or `None` when the raw spelling is not
/// the one this model edits.
///
/// The value is decoded lazily (see [`decode_path`]): a `\\` escape stands for
/// one separator on both platforms, and any other escape makes the spelling
/// undecidable rather than silently dropped.
fn path_offset(field: PathField, raw: &str) -> Option<u32> {
    match field.scheme() {
        Some(scheme) => raw.starts_with(scheme).then_some(scheme.len() as u32),
        None => Some(0),
    }
}

impl ConfigPathRef {
    /// The decoded path text after the field's scheme.
    ///
    /// `None` means the raw spelling carries an escape this model does not
    /// stand for; callers answer `Unknown` instead of dropping the value.
    fn path_text(&self) -> Option<String> {
        decode_path(self.raw.get(self.path_offset as usize..)?)
    }
}

/// Decode a JSON5 string body into the path spelling it stands for.
///
/// A backslash is a separator on Windows and an escape in JSON5, so only the
/// two spellings that unambiguously name a path are accepted: `\\` is one
/// separator, `\/` is one separator. Every other escape (`\u`, `\n`, …) makes
/// the value undecidable. Both `/` and `\` are then treated as separators by
/// the lexical walk.
fn decode_path(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match chars.next() {
            Some('\\') | Some('/') => out.push('/'),
            _ => return None,
        }
    }
    Some(out)
}

/// The directory a field's value is relative to, when the document's own path
/// can name it.
fn base_dir(field: PathField, document_path: &Path, layout: &ConfigLayout) -> Option<PathBuf> {
    match field.base() {
        PathBase::ConfigDir => document_path.parent().map(Path::to_path_buf),
        PathBase::ModuleSourceDir => {
            // A visible source-set manifest's `srcEntry` is relative to that
            // source set (`<module>/src/<target>`), not to `src/main`. The
            // startup profile lives under resources but its task entries are
            // still resolved against the module's main source (the vendor calls
            // `checkStartupPath` with the module's node dir).
            if let Some(root) = layout.source_set_root_of_manifest(document_path) {
                Some(root.to_path_buf())
            } else {
                layout
                    .module_root_of(document_path)
                    .map(|root| root.join("src/main"))
            }
        }
        // The generic path abilities do not model a `$profile:` reference: the
        // resource layer answers its completions and the path rule resolves the
        // profile file. Returning `None` keeps the reference out of the generic
        // walk instead of resolving a profile name as a relative path.
        PathBase::ModuleResourcesDir => None,
    }
}

// ---------------------------------------------------------------- targets

/// One project module, by name and root directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathModule {
    pub name: String,
    pub root: PathBuf,
}

/// The complete, IO-free input one [`build_path_index`] reads.
///
/// The state owner flattens the published inputs into these sets; the builder
/// derives everything else (directory ancestors, child listings) itself. Every
/// path is expected in the normalized form the analysis snapshot uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathInputs {
    /// The project root every resolvable target must stay inside.
    pub project_root: PathBuf,
    /// The project's modules.
    pub modules: Vec<PathModule>,
    /// Every file the snapshot proves exists: published file inputs, the file
    /// entries of published listings, and the editor's open documents.
    pub files: BTreeSet<PathBuf>,
    /// Every directory the snapshot proves exists: published directory inputs
    /// and the directory entries of published listings.
    pub dirs: BTreeSet<PathBuf>,
    /// Every directory whose **own, untruncated** listing the snapshot holds.
    /// Only these prove that a name is absent.
    pub enumerated: BTreeSet<PathBuf>,
    /// Paths a load probed and found nothing at.
    pub absent: BTreeSet<PathBuf>,
}

/// The directories that hold the children of one directory, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PathChildren {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

/// The frozen target universe queries resolve against.
///
/// Built once per load from [`PathInputs`] and immutable afterwards: a query
/// performs no IO, and a changed input set produces a new index with a new
/// [`revision`](Self::revision) instead of mutating this one.
#[derive(Debug, Clone)]
pub struct PathIndex {
    revision: u64,
    project_root: PathBuf,
    modules: Vec<PathModule>,
    files: BTreeSet<PathBuf>,
    dirs: BTreeSet<PathBuf>,
    enumerated: BTreeSet<PathBuf>,
    absent: BTreeSet<PathBuf>,
    children: BTreeMap<PathBuf, PathChildren>,
}

static REVISION: AtomicU64 = AtomicU64::new(0);

/// Build the index for `inputs`. Pure: no path is opened and no directory is
/// read; the only work is set derivation over the frozen input paths.
pub fn build_path_index(inputs: &PathInputs) -> PathIndex {
    let root = inputs.project_root.clone();
    let mut files = inputs.files.clone();
    let mut dirs = inputs.dirs.clone();
    // A directory that holds a known file or directory exists, whether or not
    // its own listing was read: `srcPath` names a module root whose only
    // evidence in the inputs is the source tree below it.
    for path in inputs.files.iter().chain(inputs.dirs.iter()) {
        let mut current = path.parent();
        while let Some(dir) = current {
            if !dir.starts_with(&root) {
                break;
            }
            dirs.insert(dir.to_path_buf());
            if dir == root {
                break;
            }
            current = dir.parent();
        }
    }
    // A listing's own key is a directory too.
    dirs.extend(inputs.enumerated.iter().cloned());
    files.retain(|path| path.starts_with(&root));

    let mut children: BTreeMap<PathBuf, PathChildren> = BTreeMap::new();
    for path in &files {
        if let Some(parent) = path.parent() {
            children
                .entry(parent.to_path_buf())
                .or_default()
                .files
                .push(path.clone());
        }
    }
    for path in &dirs {
        if let Some(parent) = path.parent() {
            children
                .entry(parent.to_path_buf())
                .or_default()
                .dirs
                .push(path.clone());
        }
    }
    for entry in children.values_mut() {
        entry
            .files
            .sort_by(|left, right| left.file_name().cmp(&right.file_name()));
        entry
            .dirs
            .sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    }
    PathIndex {
        revision: REVISION.fetch_add(1, Ordering::Relaxed) + 1,
        project_root: root,
        modules: inputs.modules.clone(),
        files,
        dirs,
        enumerated: inputs.enumerated.clone(),
        absent: inputs.absent.clone(),
        children,
    }
}

/// Why the snapshot can neither prove nor refute a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unprovable {
    /// The value is empty.
    Empty,
    /// The value is a `${...}` / `%...%` / `$VAR` placeholder, or carries a
    /// JSON5 escape the raw spelling does not stand for.
    Placeholder,
    /// The value is absolute, a non-`file:` URI, or otherwise not a path
    /// relative to the project.
    External,
    /// The value walks above the project root.
    OutsideProject,
    /// The target's parent directory is not part of the frozen inputs, so a
    /// name that is not there cannot be called absent.
    Unenumerated,
}

impl Unprovable {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Unprovable::Empty => "empty value",
            Unprovable::Placeholder => "placeholder or escaped value",
            Unprovable::External => "not a project-relative path",
            Unprovable::OutsideProject => "escapes the project root",
            Unprovable::Unenumerated => "parent directory not enumerated",
        }
    }
}

/// What the frozen inputs say about a reference's target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathResolution {
    /// The target exists with the kind the field requires.
    Found { path: PathBuf },
    /// The target (or one of the directories on the way to it) exists with the
    /// other kind, so the field's path cannot exist.
    WrongKind {
        path: PathBuf,
        found: PathTargetKind,
    },
    /// The inputs prove nothing is at `path`.
    Missing { path: PathBuf },
    /// The inputs prove neither presence nor absence.
    Unprovable { path: PathBuf, reason: Unprovable },
}

impl PathResolution {
    /// The path this resolution is about.
    pub(crate) fn path(&self) -> &Path {
        match self {
            PathResolution::Found { path }
            | PathResolution::WrongKind { path, .. }
            | PathResolution::Missing { path }
            | PathResolution::Unprovable { path, .. } => path,
        }
    }
}

impl PathIndex {
    /// The opaque revision this index was built at. It moves on every build, so
    /// a caller folds it into a result id rather than comparing it.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the snapshot proves `path` is a file.
    pub(crate) fn proves_file(&self, path: &Path) -> bool {
        self.files.contains(path)
    }

    /// The project root every resolvable target must stay inside.
    pub(crate) fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The module that owns `dir`, when `dir` is a module root.
    pub(crate) fn module_of(&self, dir: &Path) -> Option<&str> {
        self.modules
            .iter()
            .find(|module| module.root == dir)
            .map(|module| module.name.as_str())
    }

    /// Whether the snapshot holds `dir`'s own listing, so a name missing from
    /// it is proven absent.
    pub(crate) fn is_enumerated(&self, dir: &Path) -> bool {
        self.enumerated.contains(dir)
    }

    /// The children of `dir` the snapshot knows, by kind.
    pub(crate) fn children_of(&self, dir: &Path) -> (&[PathBuf], &[PathBuf]) {
        match self.children.get(dir) {
            Some(entry) => (&entry.files, &entry.dirs),
            None => (&[], &[]),
        }
    }

    /// Resolve `reference`'s value against the frozen inputs.
    pub(crate) fn resolve(&self, reference: &ConfigPathRef) -> PathResolution {
        let Some(text) = reference.path_text() else {
            return PathResolution::Unprovable {
                path: reference.base.clone(),
                reason: Unprovable::Placeholder,
            };
        };
        match classify(&text) {
            ValueShape::Empty => PathResolution::Unprovable {
                path: reference.base.clone(),
                reason: Unprovable::Empty,
            },
            ValueShape::Placeholder => PathResolution::Unprovable {
                path: reference.base.clone(),
                reason: Unprovable::Placeholder,
            },
            ValueShape::External => PathResolution::Unprovable {
                path: reference.base.clone(),
                reason: Unprovable::External,
            },
            ValueShape::Path(text) => self.walk(&reference.base, text, reference.field.target()),
        }
    }

    /// The candidate completions directly inside `dir`, split by kind.
    pub(crate) fn candidates(&self, dir: &Path) -> PathCandidates<'_> {
        let (files, dirs) = self.children_of(dir);
        PathCandidates {
            files,
            dirs,
            enumerated: self.is_enumerated(dir),
        }
    }

    /// Walk `text` from `base`, proving each component against the frozen sets.
    ///
    /// Every step is a lookup: an intermediate component must be a known
    /// directory, and the final one must exist with the required kind, be
    /// proven absent, or be honestly unprovable. Nothing is normalized against
    /// the filesystem — `..` pops the path walked so far, so a value that
    /// escapes the project root is refused without consulting any real parent.
    fn walk(&self, base: &Path, text: &str, target: PathTargetKind) -> PathResolution {
        let mut current = PathBuf::from(base);
        let components = path_components(text);
        let Some((last, rest)) = components.split_last() else {
            return PathResolution::Unprovable {
                path: current,
                reason: Unprovable::Empty,
            };
        };
        for name in rest {
            match name {
                PathComponent::Parent => {
                    if current == self.project_root || !current.pop() {
                        return PathResolution::Unprovable {
                            path: current,
                            reason: Unprovable::OutsideProject,
                        };
                    }
                    if !current.starts_with(&self.project_root) {
                        return PathResolution::Unprovable {
                            path: current,
                            reason: Unprovable::OutsideProject,
                        };
                    }
                }
                PathComponent::Name(name) => {
                    let child = current.join(name);
                    if self.dirs.contains(&child) {
                        current = child;
                        continue;
                    }
                    if self.files.contains(&child) {
                        return PathResolution::WrongKind {
                            path: child,
                            found: PathTargetKind::File,
                        };
                    }
                    return self.absent_or_unprovable(child, current);
                }
            }
        }
        let child = match last {
            PathComponent::Parent => {
                let Some(parent) = current.parent() else {
                    return PathResolution::Unprovable {
                        path: current,
                        reason: Unprovable::OutsideProject,
                    };
                };
                if !parent.starts_with(&self.project_root) {
                    return PathResolution::Unprovable {
                        path: parent.to_path_buf(),
                        reason: Unprovable::OutsideProject,
                    };
                }
                parent.to_path_buf()
            }
            PathComponent::Name(name) => current.join(name),
        };
        match target {
            PathTargetKind::File => {
                if self.files.contains(&child) {
                    return PathResolution::Found { path: child };
                }
                if self.dirs.contains(&child) {
                    return PathResolution::WrongKind {
                        path: child,
                        found: PathTargetKind::Directory,
                    };
                }
            }
            PathTargetKind::Directory => {
                if self.dirs.contains(&child) {
                    return PathResolution::Found { path: child };
                }
                if self.files.contains(&child) {
                    return PathResolution::WrongKind {
                        path: child,
                        found: PathTargetKind::File,
                    };
                }
            }
        }
        self.absent_or_unprovable(child, current)
    }

    /// The answer for a child the positive sets do not hold: proven absent when
    /// the parent's own listing is frozen, unprovable otherwise.
    fn absent_or_unprovable(&self, child: PathBuf, parent: PathBuf) -> PathResolution {
        if self.absent.contains(&child) || self.is_enumerated(&parent) {
            return PathResolution::Missing { path: child };
        }
        PathResolution::Unprovable {
            path: child,
            reason: Unprovable::Unenumerated,
        }
    }
}

/// The candidates one directory holds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PathCandidates<'a> {
    pub files: &'a [PathBuf],
    pub dirs: &'a [PathBuf],
    /// Whether the directory's own listing is in the frozen inputs. When it is
    /// not, the answer is a partial view and says so.
    pub enumerated: bool,
}

/// One path component of a value, after `.` removal.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PathComponent {
    Name(String),
    Parent,
}

/// Split `text` into components, dropping `.` and empty segments.
fn path_components(text: &str) -> Vec<PathComponent> {
    text.replace('\\', "/")
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .map(|segment| {
            if segment == ".." {
                PathComponent::Parent
            } else {
                PathComponent::Name(segment.to_string())
            }
        })
        .collect()
}

/// What a raw value spells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueShape<'a> {
    /// A project-relative path, after the field's scheme.
    Path(&'a str),
    Empty,
    Placeholder,
    External,
}

/// Classify a raw value against its field's scheme.
///
/// The order matters: an empty value and a placeholder are answered before the
/// scheme is stripped, so `file:` alone is empty rather than a path named
/// nothing.
fn classify(text: &str) -> ValueShape<'_> {
    if text.contains('$') || text.contains('%') {
        return ValueShape::Placeholder;
    }
    if text.is_empty() {
        return ValueShape::Empty;
    }
    // Both separators are path separators; classification is lexical, so a
    // leading `\` (a UNC or Windows-absolute spelling) is external just like a
    // leading `/`.
    let normalized = text.replace('\\', "/");
    if normalized.starts_with("//")
        || has_scheme(&normalized)
        || normalized.starts_with('/')
        || normalized.starts_with('~')
    {
        return ValueShape::External;
    }
    ValueShape::Path(text)
}

/// Whether `text` starts with a URI scheme (`https:`, `file:`, `C:`).
fn has_scheme(text: &str) -> bool {
    let mut characters = text.char_indices();
    match characters.next() {
        Some((_, first)) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    for (index, character) in characters {
        if character == ':' {
            return index > 0;
        }
        if !(character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')) {
            return false;
        }
    }
    false
}

// ------------------------------------------------------------------ queries

/// The reference whose literal contains `offset`, innermost first.
///
/// The literal (quotes included) is the containment test for completion and
/// hover, so a caret just inside either quote still belongs to the value.
fn reference_at(references: &[ConfigPathRef], offset: TextPosition) -> Option<&ConfigPathRef> {
    references
        .iter()
        .filter(|reference| {
            reference.literal.start() <= offset && offset <= reference.literal.end()
        })
        .min_by_key(|reference| reference.literal.len())
}

/// Completion inside the path value the caret is in.
///
/// `None` means the caret is not in a path value of this document, so the
/// caller keeps its own answer (the schema stage). `Some` is the path stage's
/// whole answer for that caret: candidates are the known children of the
/// directory the typed prefix names, filtered by the segment being typed and by
/// the field's target kind.
///
/// The replacement range is the path prefix the caret sits at the end of, and
/// the inserted text is the path spelling from the value's start, so the client
/// filters and replaces exactly what the user typed. A directory candidate
/// appends `/` so the next segment can be typed straight away.
pub fn path_completion(
    index: &PathIndex,
    references: &[ConfigPathRef],
    offset: TextPosition,
) -> Option<CompletionOutcome> {
    let reference = reference_at(references, offset)?;
    let path_start = reference.content.start() + TextPosition::new(reference.path_offset);
    if offset < path_start {
        return None;
    }
    let end = offset.min(reference.content.end());
    let typed = &reference.raw
        [reference.path_offset as usize..usize::from(end - reference.content.start())];
    let (prefix_dir, name) = match typed.rfind('/') {
        Some(index) => (&typed[..index + 1], &typed[index + 1..]),
        None => ("", typed),
    };
    // The edit replaces exactly the prefix the caret ends: everything between
    // the path's start and the caret, so text after the caret survives.
    let replace = TextRange::new(path_start, end);
    let directory = match index.walk_dir(&reference.base, prefix_dir) {
        Ok(directory) => directory,
        Err(resolution) => {
            return Some(CompletionOutcome {
                items: Vec::new(),
                completeness: partial_completeness(&resolution),
                degraded: Vec::new(),
            });
        }
    };
    let candidates = index.candidates(&directory);
    let mut items = Vec::new();
    // A directory is always a candidate: it is both a target for a
    // directory-valued field and the next step of a file-valued one.
    for child in candidates.dirs {
        let Some(label) = child.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !label.starts_with(name) {
            continue;
        }
        items.push(completion_item(
            index,
            child,
            PathTargetKind::Directory,
            format!("{prefix_dir}{label}/"),
            replace,
        ));
    }
    if reference.field.target() == PathTargetKind::File {
        for child in candidates.files {
            let Some(label) = child.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !label.starts_with(name) || !is_source_file(label) {
                continue;
            }
            items.push(completion_item(
                index,
                child,
                PathTargetKind::File,
                format!("{prefix_dir}{label}"),
                replace,
            ));
        }
    }
    items.sort_by(|left, right| left.sort_text.cmp(&right.sort_text));
    Some(CompletionOutcome {
        items,
        completeness: if candidates.enumerated {
            CompletionCompleteness::Complete
        } else {
            CompletionCompleteness::Truncated
        },
        degraded: Vec::new(),
    })
}

/// One completion candidate for `child`.
fn completion_item(
    index: &PathIndex,
    child: &Path,
    kind: PathTargetKind,
    insert_text: String,
    replace: TextRange,
) -> ConfigCompletion {
    let detail = match kind {
        PathTargetKind::Directory => match index.module_of(child) {
            Some(module) => format!("module {module}"),
            None => "directory".to_string(),
        },
        PathTargetKind::File => "source file".to_string(),
    };
    let name = child
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    ConfigCompletion {
        // The label is what the edit inserts, so a client-side filter compares
        // the typed prefix against the text it is about to produce.
        label: insert_text.clone(),
        kind: CompletionKind::Value,
        detail: Some(detail),
        documentation: None,
        insert_text,
        insert_text_is_snippet: false,
        replace,
        sort_text: format!(
            "{}{}",
            if kind == PathTargetKind::Directory {
                '0'
            } else {
                '1'
            },
            name
        ),
    }
}

/// Whether `name` is a file a path field may name.
///
/// One rule for every file-valued field: HarmonyOS entry points are ArkTS,
/// TypeScript or JavaScript sources and their declarations. A `.json5`/`.json`
/// payload is not an entry point, and offering one would be a guess.
fn is_source_file(name: &str) -> bool {
    name.ends_with(".ets") || name.ends_with(".ts") || name.ends_with(".js")
}

/// How complete a completion answer is when the prefix directory could not be
/// walked.
fn partial_completeness(resolution: &PathResolution) -> CompletionCompleteness {
    match resolution {
        // A proven directory is complete; every other refusal means the
        // candidate set could not be enumerated, which is a partial answer.
        PathResolution::Found { .. } => CompletionCompleteness::Complete,
        _ => CompletionCompleteness::Truncated,
    }
}

/// Hover for the path value under the caret.
pub fn path_hover(
    index: &PathIndex,
    references: &[ConfigPathRef],
    offset: TextPosition,
) -> Option<HoverOutcome> {
    let reference = reference_at(references, offset)?;
    let resolution = index.resolve(reference);
    let mut markdown = format!("### {}\n\n", reference.field.name());
    markdown.push_str(&format!("- value: `{}`\n", reference.raw));
    markdown.push_str(&format!("- base: `{}`\n", reference.base.display()));
    markdown.push_str(&format!("- target: `{}`\n", resolution.path().display()));
    match &resolution {
        PathResolution::Found { path } => {
            let kind = match index.module_of(path) {
                Some(module) => format!("module `{module}`"),
                None if reference.field.target() == PathTargetKind::Directory => {
                    "directory".to_string()
                }
                None => "file".to_string(),
            };
            markdown.push_str(&format!("- exists: {kind}\n"));
        }
        PathResolution::WrongKind { found, .. } => {
            markdown.push_str(&format!(
                "- not a {}: the path is a {}\n",
                reference.field.target().name(),
                found.name()
            ));
        }
        PathResolution::Missing { path } => {
            markdown.push_str(&format!("- missing: nothing is at `{}`\n", path.display()));
        }
        PathResolution::Unprovable { reason, .. } => {
            markdown.push_str(&format!("- not checked: {}\n", reason.name()));
        }
    }
    Some(HoverOutcome {
        markdown,
        range: reference.content,
    })
}

/// The definition targets of the path value under the caret.
///
/// A proven file target is itself. A proven directory target is its
/// `oh-package.json5` when the frozen inputs hold that file — the package's
/// identity document — and the directory itself otherwise; a directory URI is
/// still the honest answer for a folder an editor can reveal. Nothing is
/// returned for a target the inputs do not prove.
pub fn path_definitions(
    index: &PathIndex,
    references: &[ConfigPathRef],
    offset: TextPosition,
) -> Vec<PathBuf> {
    let Some(reference) = reference_at(references, offset) else {
        return Vec::new();
    };
    path_definition_target(index, reference)
        .into_iter()
        .collect()
}

/// The one target a proven path reference names, or `None` when the frozen
/// inputs prove neither presence nor kind.
///
/// A proven file target is itself. A proven directory target is its
/// `oh-package.json5` when the frozen inputs hold that file — the package's
/// identity document — and the directory itself otherwise; a directory URI is
/// still the honest answer for a folder an editor can reveal. Shared by
/// definition and document links so the two cannot name different targets for
/// the same value.
pub(crate) fn path_definition_target(
    index: &PathIndex,
    reference: &ConfigPathRef,
) -> Option<PathBuf> {
    let PathResolution::Found { path } = index.resolve(reference) else {
        return None;
    };
    if reference.field.target() == PathTargetKind::Directory {
        let manifest = path.join("oh-package.json5");
        if index.proves_file(&manifest) {
            return Some(manifest);
        }
    }
    Some(path)
}

/// Missing-target and wrong-kind diagnostics for `references`.
///
/// Only proven answers are reported: [`PathResolution::Missing`] and
/// [`PathResolution::WrongKind`]. A field the model cannot prove is silent, so
/// an unread project input never becomes a false positive.
pub fn path_diagnostics(index: &PathIndex, references: &[ConfigPathRef]) -> Vec<ConfigDiagnostic> {
    let mut diagnostics = Vec::new();
    for reference in references {
        // A vendor path-boundary rule owns the diagnostics for these fields
        // (`PATH_RULES`): the generic missing-target check would report the
        // same value twice with a different meaning.
        if matches!(
            reference.field,
            PathField::StartupSrcEntry | PathField::TargetResourceDir
        ) {
            continue;
        }
        match index.resolve(reference) {
            PathResolution::Missing { path } => diagnostics.push(ConfigDiagnostic::new(
                reference.content,
                DiagnosticSeverity::Error,
                "path-missing",
                format!(
                    "{}: no {} at `{}`",
                    reference.field.name(),
                    reference.field.target().name(),
                    path.display()
                ),
                "path",
            )),
            PathResolution::WrongKind { path, found } => {
                diagnostics.push(ConfigDiagnostic::new(
                    reference.content,
                    DiagnosticSeverity::Error,
                    "path-kind",
                    format!(
                        "{}: `{}` is a {}; this field requires a {}",
                        reference.field.name(),
                        path.display(),
                        found.name(),
                        reference.field.target().name()
                    ),
                    "path",
                ));
            }
            PathResolution::Found { .. } | PathResolution::Unprovable { .. } => {}
        }
    }
    diagnostics
}

/// One evaluated path-boundary rule, anchored on the reference it read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRuleFinding {
    pub rule_id: &'static str,
    pub field: FieldRef,
    pub path: Vec<String>,
    pub outcome: RuleOutcome,
    pub range: TextRange,
    pub origin: RuleOrigin,
}

/// Evaluate every path-boundary rule that claims this document.
///
/// Pure: it reads the tolerant CST, the frozen [`PathIndex`], the frozen
/// [`ConfigFacts`] and the layout's module facts. A rule whose document does
/// not qualify (a startup rule on a document no manifest declares as the
/// startup profile) produces no finding rather than a `NotApplicable` for every
/// unrelated profile payload.
pub fn path_rule_findings(
    role: ConfigRole,
    document: &ConfigDocument,
    document_path: &Path,
    layout: &ConfigLayout,
    index: &PathIndex,
    facts: &ConfigFacts,
    references: &[ConfigPathRef],
) -> Vec<PathRuleFinding> {
    let mut findings = Vec::new();
    let Some(module_root) = layout.module_root_of(document_path) else {
        return findings;
    };
    let cst = document.cst();
    for rule in PATH_RULES.iter().filter(|rule| rule.role == role) {
        if rule.applies == PathRuleApplies::StartupProfile
            && !layout.is_app_startup_profile(document_path)
        {
            continue;
        }
        let Ok(()) = rule.validate() else {
            continue;
        };
        match rule.field_id {
            Some(field_id) => {
                let Some(field) = PathField::from_id(field_id) else {
                    continue;
                };
                for reference in references.iter().filter(|entry| entry.field == field) {
                    let outcome =
                        evaluate_path_rule(rule, reference, module_root, layout, index, facts);
                    findings.push(PathRuleFinding {
                        rule_id: rule.id,
                        field: rule.field,
                        path: reference.segments.clone(),
                        outcome,
                        range: reference.content,
                        origin: rule.origin,
                    });
                }
            }
            None => {
                // The one rule-owned selector: `module.appStartup`. Its value is
                // a `$profile:` reference the generic path walk does not model,
                // so the rule reads the CST itself.
                let path: Vec<String> = rule
                    .field
                    .path
                    .iter()
                    .map(|segment| (*segment).to_string())
                    .collect();
                let Some(node) = cst.value_at_path(&path) else {
                    continue;
                };
                let range = cst.node_range(node);
                let Some(raw) = raw_string_at(document, range) else {
                    continue;
                };
                let outcome = match decode_path(&raw) {
                    Some(text) => profile_outcome(&text, module_root, layout, index),
                    None => RuleOutcome::Unknown {
                        reason: "the profile reference carries an escape this model cannot decode"
                            .to_string(),
                    },
                };
                findings.push(PathRuleFinding {
                    rule_id: rule.id,
                    field: rule.field,
                    path,
                    outcome,
                    range,
                    origin: rule.origin,
                });
            }
        }
    }
    findings
}

/// The raw (still escaped) spelling of the string at `range`, if it is a
/// string value.
fn raw_string_at(document: &ConfigDocument, range: TextRange) -> Option<String> {
    for token in document.cst().strings() {
        if token.full == range {
            return Some(document.text()[token.content].to_string());
        }
    }
    let text = document
        .text()
        .get(usize::from(range.start())..usize::from(range.end()))?;
    Some(
        text.trim_matches(|character| character == '"' || character == '\'')
            .to_string(),
    )
}

fn evaluate_path_rule(
    rule: &PathRuleDescriptor,
    reference: &ConfigPathRef,
    module_root: &Path,
    layout: &ConfigLayout,
    index: &PathIndex,
    facts: &ConfigFacts,
) -> RuleOutcome {
    let Some(text) = reference.path_text() else {
        return RuleOutcome::Unknown {
            reason: format!(
                "`{}` carries an escape this model cannot decode",
                reference.raw
            ),
        };
    };
    // The vendor stops the task on the first absolute `srcEntry`
    // (`printErrorExit`), so the other three checks never run for that value.
    // Reporting all four would produce diagnostics the vendor cannot emit.
    if rule.applies == PathRuleApplies::StartupProfile
        && !matches!(rule.kind, PathRuleKind::NotAbsolute)
        && is_absolute_spelling(&text)
    {
        return RuleOutcome::NotApplicable {
            detail: "the vendor aborts on the absolute srcEntry".to_string(),
        };
    }
    if text.contains('$') || text.contains('%') {
        return RuleOutcome::Unknown {
            reason: "the value is an unexpanded placeholder".to_string(),
        };
    }
    match rule.kind {
        PathRuleKind::NotAbsolute => {
            if is_absolute_spelling(&text) {
                RuleOutcome::Violated {
                    detail: format!("`{text}` is an absolute path"),
                }
            } else {
                RuleOutcome::Satisfied
            }
        }
        PathRuleKind::SuffixIn(extensions) => {
            let target = lexical_join(&module_root.join("src/main"), &text);
            match target.extension().and_then(|extension| extension.to_str()) {
                Some(extension) if extensions.contains(&extension) => RuleOutcome::Satisfied,
                Some(extension) => RuleOutcome::Violated {
                    detail: format!(
                        "the extension `.{extension}` is not one of {}",
                        extensions
                            .iter()
                            .map(|allowed| format!(".{allowed}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                },
                None => RuleOutcome::Violated {
                    detail: "the path has no extension".to_string(),
                },
            }
        }
        PathRuleKind::InsideModule => {
            let target = lexical_join(&module_root.join("src/main"), &text);
            // The vendor compares the resolved path with `String#startsWith`,
            // not with a component walk: a sibling whose name only shares the
            // module root's prefix is accepted by that rule, and hapx reports
            // the vendor's answer rather than inventing a stricter one.
            let inside = target
                .to_string_lossy()
                .starts_with(&*module_root.to_string_lossy());
            if inside {
                RuleOutcome::Satisfied
            } else {
                RuleOutcome::Violated {
                    detail: format!(
                        "the resolved path `{}` is not below `{}`",
                        target.display(),
                        module_root.display()
                    ),
                }
            }
        }
        PathRuleKind::Exists => {
            let target = lexical_join(&module_root.join("src/main"), &text);
            // The vendor's `fs.existsSync` accepts a directory at the path too.
            exists_outcome(index, &target, None)
        }
        PathRuleKind::ProfileExists => profile_outcome(&text, module_root, layout, index),
        PathRuleKind::LocalDependencyInsideModule => {
            local_dependency_outcome(&text, reference, module_root, layout, facts)
        }
        PathRuleKind::TargetResourceDirectory => target_resource_outcome(&text, module_root, index),
    }
}

/// Whether a value is an absolute filesystem path by spelling.
///
/// `/…`, a Windows drive spelling (`C:…`) and a UNC `\\server` spelling are
/// absolute; `~` is not (the vendor's `path.isAbsolute` does not expand it).
fn is_absolute_spelling(text: &str) -> bool {
    text.starts_with('/')
        || text.starts_with('\\')
        || (text.len() >= 3
            && text.as_bytes()[0].is_ascii_alphabetic()
            && text.as_bytes()[1] == b':'
            && matches!(text.as_bytes()[2], b'/' | b'\\'))
}

/// Join `text` onto `base` with lexical `.`/`..` handling only (no filesystem
/// access). Both `/` and `\` are separators.
fn lexical_join(base: &Path, text: &str) -> PathBuf {
    let absolute = is_absolute_spelling(text);
    let mut out = if absolute {
        PathBuf::from("/")
    } else {
        base.to_path_buf()
    };
    for component in text.split(['/', '\\']) {
        match component {
            "" | "." => {}
            ".." => {
                if !absolute {
                    out.pop();
                }
            }
            name => out.push(name),
        }
    }
    out
}

/// What the frozen inputs prove about `target`.
///
/// `kind` is `None` when any existing entry satisfies the vendor's
/// `existsSync`; a specific kind is used where the field's contract is one kind.
fn exists_outcome(index: &PathIndex, target: &Path, kind: Option<PathTargetKind>) -> RuleOutcome {
    let found = match kind {
        Some(PathTargetKind::File) => index.files.contains(target),
        Some(PathTargetKind::Directory) => index.dirs.contains(target),
        None => index.files.contains(target) || index.dirs.contains(target),
    };
    if found {
        return RuleOutcome::Satisfied;
    }
    if index.absent.contains(target)
        || target
            .parent()
            .is_some_and(|parent| index.is_enumerated(parent))
    {
        return RuleOutcome::Violated {
            detail: format!(
                "no {} at `{}`",
                kind.map_or("entry", PathTargetKind::name),
                target.display()
            ),
        };
    }
    RuleOutcome::Unknown {
        reason: format!(
            "the frozen inputs do not prove whether `{}` exists",
            target.display()
        ),
    }
}

fn profile_outcome(
    text: &str,
    module_root: &Path,
    layout: &ConfigLayout,
    index: &PathIndex,
) -> RuleOutcome {
    let Some(name) = text.strip_prefix("$profile:") else {
        return RuleOutcome::NotApplicable {
            detail: "the value is not a `$profile:` resource reference".to_string(),
        };
    };
    // The vendor's `parsingProfileName` returns `undefined` for an empty or
    // malformed name, and `checkResReferenceConfig` then returns without a
    // diagnostic: the spelling is the Schema's business, not this rule's.
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.'))
    {
        return RuleOutcome::NotApplicable {
            detail: format!("`{text}` does not name a profile document"),
        };
    }
    let Some(dirs) = layout.resource_dirs_of(module_root) else {
        return RuleOutcome::Unknown {
            reason:
                "the module build profile that declares its resource directories is not published"
                    .to_string(),
        };
    };
    let candidates: Vec<PathBuf> = dirs
        .iter()
        .map(|dir| dir.join("base/profile").join(format!("{name}.json")))
        .collect();
    if candidates.iter().any(|path| index.files.contains(path)) {
        return RuleOutcome::Satisfied;
    }
    if !candidates.is_empty()
        && candidates.iter().all(|path| {
            path.parent()
                .is_some_and(|parent| index.is_enumerated(parent))
        })
    {
        return RuleOutcome::Violated {
            detail: format!(
                "no profile file `{name}.json` under {}",
                dirs.iter()
                    .map(|dir| dir.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
    }
    RuleOutcome::Unknown {
        reason: format!("the frozen inputs do not prove whether profile `{name}` exists"),
    }
}

fn target_resource_outcome(text: &str, module_root: &Path, index: &PathIndex) -> RuleOutcome {
    // The vendor's `e && … || printErrorExit(…)`: an empty declaration is an
    // error, not a skip.
    if text.is_empty() {
        return RuleOutcome::Violated {
            detail: "the declared resource directory is empty".to_string(),
        };
    }
    // The vendor's `^./?[\s\S]*[^ ]$`: at least two characters and no trailing
    // space. The leading `.` is any character, so only the length and the tail
    // are real constraints.
    if text.chars().count() < 2 || text.ends_with(' ') {
        return RuleOutcome::Violated {
            detail: format!("`{text}` is not a valid resource directory spelling"),
        };
    }
    let target = lexical_join(module_root, text);
    if index.files.contains(&target) || index.dirs.contains(&target) {
        return RuleOutcome::Satisfied;
    }
    if !target.starts_with(index.project_root()) {
        return RuleOutcome::Unknown {
            reason: format!(
                "`{}` is outside the project, so the frozen inputs cannot prove it exists",
                target.display()
            ),
        };
    }
    if index.absent.contains(&target)
        || target
            .parent()
            .is_some_and(|parent| index.is_enumerated(parent))
    {
        return RuleOutcome::Violated {
            detail: format!("no resource directory at `{}`", target.display()),
        };
    }
    RuleOutcome::Unknown {
        reason: format!(
            "the frozen inputs do not prove whether `{}` exists",
            target.display()
        ),
    }
}

const LOCAL_DEPENDENCY_CHECK: &[&str] = &["buildOption", "strictMode", "harLocalDependencyCheck"];
const MODULE_BUILD_PROFILE_CONTEXT: &str = "module-build-profile";

/// Whether the **queried** module's own build profile was published.
///
/// `module-build-profile` also carries a project-wide synthesized `apiType`
/// (`overlay_facts::fill_api_type`), so `has_context` alone cannot tell "this
/// module's profile omits the flag" from "this module's profile was not read".
/// The state owner publishes this sentinel only when it merged the queried
/// module's text.
pub(crate) const CURRENT_MODULE_PROFILE_CONTEXT: &str = "current-module-build-profile";
pub(crate) const MODULE_PROFILE_PUBLISHED: &[&str] = &["published"];

/// The vendor's two distinct module kinds for a local dependency edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyKind {
    Har,
    Hsp,
    Other,
}

/// Map `module.type` to the vendor's dependency classification.
///
/// A HSP module declares `type: "shared"`; `har` is the HAR kind. Any other
/// module type (an `entry`/`feature` source module) is not a HAR/HSP package.
fn dependency_kind(module_type: Option<&str>) -> DependencyKind {
    match module_type {
        Some("har") => DependencyKind::Har,
        Some("shared" | "hsp") => DependencyKind::Hsp,
        _ => DependencyKind::Other,
    }
}

fn local_dependency_outcome(
    text: &str,
    reference: &ConfigPathRef,
    module_root: &Path,
    layout: &ConfigLayout,
    facts: &ConfigFacts,
) -> RuleOutcome {
    // An unpublished *current* module build profile cannot say whether the
    // check was enabled; a published one that omits the field means the
    // vendor's `if (!strictMode?.harLocalDependencyCheck) return` disables it.
    if !matches!(
        facts.field(CURRENT_MODULE_PROFILE_CONTEXT, MODULE_PROFILE_PUBLISHED),
        Some(FactValue::Text(value)) if value == "true"
    ) {
        return RuleOutcome::Unknown {
            reason: "the queried module's build profile is not published".to_string(),
        };
    }
    if !facts.has_context(MODULE_BUILD_PROFILE_CONTEXT) {
        return RuleOutcome::Unknown {
            reason: "the module build profile is not published".to_string(),
        };
    }
    match facts.field(MODULE_BUILD_PROFILE_CONTEXT, LOCAL_DEPENDENCY_CHECK) {
        Some(FactValue::Text(value)) if value == "true" => {}
        Some(FactValue::Text(_)) | Some(FactValue::Absent) | None => {
            return RuleOutcome::NotApplicable {
                detail: "`strictMode.harLocalDependencyCheck` is not enabled".to_string(),
            };
        }
        Some(FactValue::Empty) | Some(FactValue::Unknown(_)) => {
            return RuleOutcome::Unknown {
                reason: "`strictMode.harLocalDependencyCheck` is not decidable".to_string(),
            };
        }
    }
    // The vendor skips devDependencies.
    if reference
        .segments
        .first()
        .is_some_and(|segment| segment == "devDependencies")
    {
        return RuleOutcome::NotApplicable {
            detail: "the vendor check skips `devDependencies`".to_string(),
        };
    }
    let target = lexical_join(module_root, text);
    // A local source dependency is a HAR unless the target is a project module
    // whose declared type says otherwise.
    let dependency = layout
        .module_root_of(&target)
        .filter(|root| *root != module_root)
        .map_or(DependencyKind::Har, |root| {
            dependency_kind(layout.module_type(root))
        });
    let owner = dependency_kind(layout.module_type(module_root));
    match (owner, dependency) {
        (DependencyKind::Hsp, DependencyKind::Har) => {
            return RuleOutcome::NotApplicable {
                detail: "an HSP module's HAR edge is outside the vendor check".to_string(),
            };
        }
        (_, DependencyKind::Har | DependencyKind::Hsp) => {}
        (_, DependencyKind::Other) => {
            return RuleOutcome::Unknown {
                reason: "the dependency's module type is not a HAR or HSP".to_string(),
            };
        }
    }
    if is_absolute_spelling(text) {
        return RuleOutcome::Violated {
            detail: format!("`{text}` is an absolute dependency path"),
        };
    }
    // The vendor uses `FileUtil.isSubDir`, a component walk: a sibling whose
    // name merely shares the root's prefix is outside. Escape is a violation
    // even when it leaves the project: `path.relative` needs no filesystem.
    let inside = target != module_root && target.starts_with(module_root);
    if inside {
        RuleOutcome::Satisfied
    } else {
        RuleOutcome::Violated {
            detail: format!("`{text}` resolves outside `{}`", module_root.display()),
        }
    }
}

/// The prefix-directory walk completion needs.
impl PathIndex {
    /// Walk a **typed prefix directory** for completion.
    ///
    /// The same component walk as [`resolve`](Self::resolve), but the last
    /// component may be a directory the prefix is still building, and the
    /// answer is the directory itself rather than a target check.
    fn walk_dir(&self, base: &Path, prefix: &str) -> Result<PathBuf, PathResolution> {
        let mut current = base.to_path_buf();
        for component in path_components(prefix) {
            match component {
                PathComponent::Parent => {
                    if current == self.project_root || !current.pop() {
                        return Err(PathResolution::Unprovable {
                            path: current,
                            reason: Unprovable::OutsideProject,
                        });
                    }
                    if !current.starts_with(&self.project_root) {
                        return Err(PathResolution::Unprovable {
                            path: current,
                            reason: Unprovable::OutsideProject,
                        });
                    }
                }
                PathComponent::Name(name) => {
                    let child = current.join(name);
                    if self.dirs.contains(&child) {
                        current = child;
                        continue;
                    }
                    if self.files.contains(&child) {
                        return Err(PathResolution::WrongKind {
                            path: child,
                            found: PathTargetKind::File,
                        });
                    }
                    return Err(self.absent_or_unprovable(child, current));
                }
            }
        }
        Ok(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_lang::ConfigDialect;
    use crate::config_lang::schema::overlay::{
        PathCandidateSource, PathDiagnosticSource, PathSegment,
    };

    const PROJECT: &str = "/c/p";
    const MODULE: &str = "/c/p/entry";
    const MODULE_MANIFEST: &str = "/c/p/entry/src/main/module.json5";
    const MODULE_PACKAGE: &str = "/c/p/entry/oh-package.json5";
    const PROJECT_PACKAGE: &str = "/c/p/oh-package.json5";
    const PROJECT_PROFILE: &str = "/c/p/build-profile.json5";

    fn layout() -> ConfigLayout {
        ConfigLayout::new(PROJECT, vec![PathBuf::from(MODULE)])
    }

    /// An index over a fixture tree. Every path in `enumerated` also counts as
    /// an existing directory (a listing the snapshot holds is proof the
    /// directory exists).
    fn fixture_index(
        files: &[&str],
        dirs: &[&str],
        enumerated: &[&str],
        absent: &[&str],
    ) -> PathIndex {
        let mut dirs: BTreeSet<PathBuf> = dirs.iter().map(PathBuf::from).collect();
        dirs.extend(enumerated.iter().map(PathBuf::from));
        build_path_index(&PathInputs {
            project_root: PathBuf::from(PROJECT),
            modules: vec![PathModule {
                name: "entry".to_string(),
                root: PathBuf::from(MODULE),
            }],
            files: files.iter().map(PathBuf::from).collect(),
            dirs,
            enumerated: enumerated.iter().map(PathBuf::from).collect(),
            absent: absent.iter().map(PathBuf::from).collect(),
        })
    }

    /// The fixture index: `entry` with an ArkTS tree, a second source module
    /// directory `common`, and a `libs/a` directory nobody enumerated.
    fn tree() -> PathIndex {
        fixture_index(
            &[
                "/c/p/entry/src/main/ets/pages/Index.ets",
                "/c/p/entry/src/main/ets/entryability/EntryAbility.ets",
                "/c/p/entry/Index.ets",
                "/c/p/common/oh-package.json5",
            ],
            &["/c/p/entry", "/c/p/common", "/c/p/entry/libs/a"],
            &["/c/p", "/c/p/entry", "/c/p/entry/src/main/ets"],
            &[],
        )
    }

    fn document(text: &str) -> ConfigDocument {
        ConfigDocument::parse(text, ConfigDialect::Json5)
    }

    /// The caret at the end of the first occurrence of `needle`.
    fn after(text: &str, needle: &str) -> TextPosition {
        let start = text.find(needle).expect("the needle is in the fixture");
        TextPosition::new((start + needle.len()) as u32)
    }

    /// The reason of an unprovable resolution, for the value table.
    fn unprovable_reason(resolution: &PathResolution) -> Option<Unprovable> {
        match resolution {
            PathResolution::Unprovable { reason, .. } => Some(*reason),
            _ => None,
        }
    }

    fn references_of(
        text: &str,
        role: ConfigRole,
        path: &str,
        layout: &ConfigLayout,
    ) -> Vec<ConfigPathRef> {
        path_references(&document(text), role, Path::new(path), layout)
    }

    #[test]
    fn only_the_value_of_a_matched_field_is_a_reference() {
        let text = "{\n  \"module\": {\n    \"type\": \"entry\",\n    \"srcEntry\": \"./ets/pages/Index.ets\"\n  }\n}\n";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].field, PathField::ModuleSrcEntry);
        assert_eq!(&text[references[0].content], "./ets/pages/Index.ets");
        assert_eq!(&text[references[0].literal], "\"./ets/pages/Index.ets\"");
        // The module manifest's `type` value is not a path, and the key
        // spelling `srcEntry` is not a value at all.
        assert!(
            !references
                .iter()
                .any(|reference| reference.raw == "srcEntry")
        );
    }

    /// A Stage `module.json5` nests its fields under `module`, and the key path
    /// the CST reports includes that wrapper. An unwrapped document — one that
    /// merely looks like a module manifest — must claim nothing, or the two
    /// shapes would be indistinguishable.
    #[test]
    fn the_module_manifest_rules_require_the_stage_module_wrapper() {
        let wrapped = "{\n  \"module\": {\n    \"srcEntry\": \"./ets/a.ets\",\n    \"abilities\": [ { \"srcEntry\": \"./ets/b.ets\" } ],\n    \"extensionAbilities\": [ { \"srcEntry\": \"./ets/c.ets\" } ]\n  }\n}\n";
        let fields: Vec<PathField> = references_of(
            wrapped,
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &layout(),
        )
        .into_iter()
        .map(|reference| reference.field)
        .collect();
        assert_eq!(
            fields,
            vec![
                PathField::ModuleSrcEntry,
                PathField::AbilitySrcEntry,
                PathField::ExtensionAbilitySrcEntry,
            ],
            "the real Stage shape yields one reference per srcEntry"
        );

        let unwrapped = "{\n  \"name\": \"entry\",\n  \"srcEntry\": \"./ets/a.ets\",\n  \"abilities\": [ { \"srcEntry\": \"./ets/b.ets\" } ],\n  \"extensionAbilities\": [ { \"srcEntry\": \"./ets/c.ets\" } ]\n}\n";
        assert!(
            references_of(
                unwrapped,
                ConfigRole::ModuleManifest,
                MODULE_MANIFEST,
                &layout()
            )
            .is_empty(),
            "a document without the `module` wrapper is not a Stage module manifest"
        );
    }

    #[test]
    fn the_rule_table_matches_the_verified_field_inventory() {
        let module_manifest = "{\n  \"module\": {\n    \"srcEntry\": \"./a.ets\",\n    \"abilities\": [ { \"srcEntry\": \"./b.ets\" } ],\n    \"extensionAbilities\": [ { \"srcEntry\": \"./c.ets\" } ]\n  }\n}\n";
        let fields: Vec<PathField> = references_of(
            module_manifest,
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &layout(),
        )
        .into_iter()
        .map(|reference| reference.field)
        .collect();
        assert_eq!(
            fields,
            vec![
                PathField::ModuleSrcEntry,
                PathField::AbilitySrcEntry,
                PathField::ExtensionAbilitySrcEntry,
            ]
        );

        let profile =
            "{\n  \"modules\": [ { \"name\": \"entry\", \"srcPath\": \"./entry\" } ]\n}\n";
        let references = references_of(
            profile,
            ConfigRole::ProjectBuildProfile,
            PROJECT_PROFILE,
            &layout(),
        );
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].field, PathField::ModuleSrcPath);
        assert_eq!(references[0].base, Path::new(PROJECT));

        let package = "{\n  \"main\": \"Index.ets\",\n  \"types\": \"./Index.d.ts\",\n  \"dependencies\": { \"lib\": \"file:../lib\" },\n  \"devDependencies\": { \"t\": \"file:./t\" }\n}\n";
        let fields: Vec<PathField> = references_of(
            package,
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &layout(),
        )
        .into_iter()
        .map(|reference| reference.field)
        .collect();
        assert_eq!(
            fields,
            vec![
                PathField::PackageMain,
                PathField::PackageTypes,
                PathField::FileDependency,
                PathField::FileDependency,
            ]
        );
        assert_eq!(
            references_of(
                package,
                ConfigRole::ModulePackage,
                MODULE_PACKAGE,
                &layout()
            )[0]
            .base,
            Path::new(MODULE)
        );

        // The project-level `oh-package.json5` schema declares neither `main`
        // nor `types`: naming them there must produce no reference at all.
        let project_fields: Vec<PathField> = references_of(
            package,
            ConfigRole::ProjectPackage,
            PROJECT_PACKAGE,
            &layout(),
        )
        .into_iter()
        .map(|reference| reference.field)
        .collect();
        assert_eq!(
            project_fields,
            vec![PathField::FileDependency, PathField::FileDependency]
        );
    }

    /// The one declaration table, pinned field by field: this is the "before and
    /// after" contract of the migration, and a second table stating another base,
    /// target or scheme reddens this test rather than the protocol suite.
    #[test]
    fn each_field_declaration_pins_the_migrated_support_matrix() {
        let expected = [
            (
                PathField::ModuleSrcEntry,
                "module srcEntry",
                PathBase::ModuleSourceDir,
                PathTargetKind::File,
                None,
            ),
            (
                PathField::AbilitySrcEntry,
                "ability srcEntry",
                PathBase::ModuleSourceDir,
                PathTargetKind::File,
                None,
            ),
            (
                PathField::ExtensionAbilitySrcEntry,
                "extensionAbility srcEntry",
                PathBase::ModuleSourceDir,
                PathTargetKind::File,
                None,
            ),
            (
                PathField::ModuleSrcPath,
                "module srcPath",
                PathBase::ConfigDir,
                PathTargetKind::Directory,
                None,
            ),
            (
                PathField::PackageMain,
                "package main",
                PathBase::ConfigDir,
                PathTargetKind::File,
                None,
            ),
            (
                PathField::PackageTypes,
                "package types",
                PathBase::ConfigDir,
                PathTargetKind::File,
                None,
            ),
            (
                PathField::FileDependency,
                "local file dependency",
                PathBase::ConfigDir,
                PathTargetKind::Directory,
                Some("file:"),
            ),
        ];
        for (field, name, base, target, scheme) in expected {
            assert_eq!(field.name(), name, "{field:?}");
            assert_eq!(field.base(), base, "{field:?}");
            assert_eq!(field.target(), target, "{field:?}");
            assert_eq!(field.scheme(), scheme, "{field:?}");
        }
    }

    #[test]
    fn every_field_has_exactly_one_declaration_and_one_selector() {
        assert_eq!(PATH_FAMILY.fields.len(), PathField::ALL.len());
        for field in PathField::ALL {
            assert_eq!(
                PathField::from_id(field.id()),
                Some(*field),
                "{} is not round-trip addressable",
                field.id()
            );
            let declarations: Vec<_> = PATH_FAMILY
                .fields
                .iter()
                .filter(|declaration| declaration.id == field.id())
                .collect();
            assert_eq!(declarations.len(), 1, "{field:?}");
            let declaration = field.declaration();
            // One candidate source and one diagnostic source, declared rather
            // than implied by whichever consumer is asking.
            assert_eq!(
                declaration.candidates,
                PathCandidateSource::FrozenTargets,
                "{field:?}"
            );
            assert_eq!(
                declaration.diagnostic,
                PathDiagnosticSource::FrozenInputs,
                "{field:?}"
            );
        }

        let mut seen: Vec<(ConfigRole, &'static [PathSegment])> = Vec::new();
        for selector in PATH_FAMILY.selectors {
            let field = PathField::from_id(selector.field)
                .unwrap_or_else(|| panic!("selector names unknown field `{}`", selector.field));
            assert!(PathField::ALL.contains(&field), "{:?}", field);
            assert!(
                !seen.contains(&(selector.role, selector.segments)),
                "duplicate selector for {:?}",
                selector.role
            );
            seen.push((selector.role, selector.segments));
            // A selector never starts with a wildcard: a path field is always
            // spelled by a named key.
            assert!(matches!(selector.segments[0], PathSegment::Key(_)));
        }
        for field in PathField::ALL {
            assert!(
                PATH_FAMILY
                    .selectors
                    .iter()
                    .any(|selector| selector.field == field.id()),
                "{field:?} has no selector"
            );
        }
    }

    #[test]
    fn presence_is_proven_from_the_frozen_sets_and_from_a_files_ancestors() {
        let index = tree();
        let manifest = references_of(
            "{\"module\": {\"srcEntry\": \"./ets/entryability/EntryAbility.ets\"}}",
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &layout(),
        );
        assert_eq!(
            index.resolve(&manifest[0]),
            PathResolution::Found {
                path: PathBuf::from("/c/p/entry/src/main/ets/entryability/EntryAbility.ets")
            }
        );

        // `srcPath` names a module root whose only evidence is the source tree
        // below it, so the index derives the directory from its children.
        let profile = references_of(
            "{\"modules\": [{\"srcPath\": \"./common\"}]}",
            ConfigRole::ProjectBuildProfile,
            PROJECT_PROFILE,
            &layout(),
        );
        assert_eq!(
            index.resolve(&profile[0]),
            PathResolution::Found {
                path: PathBuf::from("/c/p/common")
            }
        );
        assert_eq!(index.module_of(Path::new("/c/p/common")), None);
        assert_eq!(index.module_of(Path::new(MODULE)), Some("entry"));
    }

    #[test]
    fn absence_is_proven_only_by_an_enumerated_parent_or_a_negative_probe() {
        let index = tree();
        let references = references_of(
            "{\"module\": {\"srcEntry\": \"./ets/gone.ets\"}}",
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &layout(),
        );
        assert_eq!(
            index.resolve(&references[0]),
            PathResolution::Missing {
                path: PathBuf::from("/c/p/entry/src/main/ets/gone.ets")
            }
        );

        // `libs` was never enumerated, so nothing under it can be called absent.
        let package = references_of(
            "{\"dependencies\": {\"lib\": \"file:./libs/b\"}}",
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &layout(),
        );
        assert_eq!(
            index.resolve(&package[0]),
            PathResolution::Unprovable {
                path: PathBuf::from("/c/p/entry/libs/b"),
                reason: Unprovable::Unenumerated,
            }
        );

        // A negative probe is knowledge: the loader looked and found nothing.
        let probed = fixture_index(
            &[],
            &["/c/p/entry"],
            &["/c/p/entry"],
            &["/c/p/entry/Index.ets"],
        );
        let main = references_of(
            "{\"main\": \"Index.ets\"}",
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &layout(),
        );
        assert_eq!(
            probed.resolve(&main[0]),
            PathResolution::Missing {
                path: PathBuf::from("/c/p/entry/Index.ets")
            }
        );
    }

    #[test]
    fn the_wrong_kind_is_reported_on_the_offending_component() {
        let index = tree();
        let file_field = references_of(
            "{\"module\": {\"srcEntry\": \"./ets\"}}",
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &layout(),
        );
        assert_eq!(
            index.resolve(&file_field[0]),
            PathResolution::WrongKind {
                path: PathBuf::from("/c/p/entry/src/main/ets"),
                found: PathTargetKind::Directory,
            }
        );

        let directory_field = references_of(
            "{\"modules\": [{\"srcPath\": \"./entry/Index.ets\"}]}",
            ConfigRole::ProjectBuildProfile,
            PROJECT_PROFILE,
            &layout(),
        );
        assert_eq!(
            index.resolve(&directory_field[0]),
            PathResolution::WrongKind {
                path: PathBuf::from("/c/p/entry/Index.ets"),
                found: PathTargetKind::File,
            }
        );

        // An intermediate file blocks the walk instead of being reported as a
        // missing target.
        let through_file = references_of(
            "{\"main\": \"./Index.ets/deep.ets\"}",
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &layout(),
        );
        assert_eq!(
            index.resolve(&through_file[0]),
            PathResolution::WrongKind {
                path: PathBuf::from("/c/p/entry/Index.ets"),
                found: PathTargetKind::File,
            }
        );
    }

    #[test]
    fn placeholders_external_and_escaping_values_are_unprovable() {
        let index = tree();
        for (value, reason) in [
            ("", Unprovable::Empty),
            ("${srcEntry}/x.ets", Unprovable::Placeholder),
            ("$ENTRY", Unprovable::Placeholder),
            ("%ENTRY%", Unprovable::Placeholder),
            ("../outside.ets", Unprovable::Unenumerated),
            ("../../../../outside.ets", Unprovable::OutsideProject),
            ("/abs/x.ets", Unprovable::External),
            ("file:///abs/x.ets", Unprovable::External),
            ("http://x/y.ets", Unprovable::External),
            ("~/x.ets", Unprovable::External),
            ("./a\\u002eb.ets", Unprovable::Placeholder),
        ] {
            let text = format!("{{\"module\": {{\"srcEntry\": \"{value}\"}}}}");
            let mut references = references_of(
                &text,
                ConfigRole::ModuleManifest,
                MODULE_MANIFEST,
                &layout(),
            );
            if value == "file:///abs/x.ets" {
                // `file:` is the local-dependency scheme, not the manifest's.
                continue;
            }
            if references.is_empty() {
                // An escaped value is refused at reference construction: the
                // raw bytes are not the path's bytes.
                assert_eq!(reason, Unprovable::Placeholder, "{value}");
                continue;
            }
            assert_eq!(
                unprovable_reason(&index.resolve(&references.remove(0))),
                Some(reason),
                "{value}"
            );
        }

        // A dependency value without the `file:` scheme is a version
        // constraint, not a path: it is not even a reference, so nothing can
        // offer or report anything for it.
        let plain = references_of(
            "{\"dependencies\": {\"lib\": \"1.0.0\"}}",
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &layout(),
        );
        assert!(plain.is_empty(), "a version constraint is not a path value");
        let uri = references_of(
            "{\"dependencies\": {\"lib\": \"file:///c/p/entry\"}}",
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &layout(),
        );
        assert_eq!(
            index.resolve(&uri[0]),
            PathResolution::Unprovable {
                path: PathBuf::from(MODULE),
                reason: Unprovable::External,
            }
        );
        let local = references_of(
            "{\"dependencies\": {\"lib\": \"file:./libs/a\"}}",
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &layout(),
        );
        assert_eq!(
            index.resolve(&local[0]),
            PathResolution::Found {
                path: PathBuf::from("/c/p/entry/libs/a")
            }
        );
    }

    #[test]
    fn completion_offers_the_children_of_the_typed_directory() {
        let index = tree();
        let text = "{\"module\": {\"srcEntry\": \"./ets/\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        let outcome =
            path_completion(&index, &references, after(text, "./ets/")).expect("a path caret");
        assert_eq!(outcome.completeness, CompletionCompleteness::Complete);
        let labels: Vec<&str> = outcome
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(labels, vec!["./ets/entryability/", "./ets/pages/"]);
        for item in &outcome.items {
            assert_eq!(&text[item.replace], "./ets/");
            assert!(item.insert_text.ends_with('/'));
        }

        // A typed segment filters, and the file candidates are offered for a
        // file-valued field.
        let text = "{\"module\": {\"srcEntry\": \"./ets/p\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        let outcome =
            path_completion(&index, &references, after(text, "./ets/p")).expect("a path caret");
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].insert_text, "./ets/pages/");

        // The empty segment after a trailing slash lists the directory's
        // files, so an entry point can be picked in one step.
        let text = "{\"module\": {\"srcEntry\": \"./ets/pages/\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        let outcome = path_completion(&index, &references, after(text, "./ets/pages/"))
            .expect("a path caret");
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].insert_text, "./ets/pages/Index.ets");
        let text = "{\"module\": {\"srcEntry\": \"./ets/pages/I\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        let outcome = path_completion(&index, &references, after(text, "./ets/pages/I"))
            .expect("a path caret");
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].insert_text, "./ets/pages/Index.ets");

        // A directory-valued field never offers a file, and an unenumerated
        // directory answers incomplete rather than "nothing exists".
        let text = "{\"modules\": [{\"srcPath\": \"./\"}]}";
        let references = references_of(
            text,
            ConfigRole::ProjectBuildProfile,
            PROJECT_PROFILE,
            &layout(),
        );
        let outcome =
            path_completion(&index, &references, after(text, "./")).expect("a path caret");
        assert_eq!(outcome.completeness, CompletionCompleteness::Complete);
        let labels: Vec<&str> = outcome
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(labels, vec!["./common/", "./entry/"]);
        assert!(
            outcome
                .items
                .iter()
                .all(|item| item.detail.as_deref() != Some("source file"))
        );

        // An unenumerated directory answers its known children, and says the
        // answer is partial rather than claiming the directory is empty.
        let text = "{\"dependencies\": {\"lib\": \"file:./libs/\"}}";
        let references = references_of(text, ConfigRole::ModulePackage, MODULE_PACKAGE, &layout());
        let outcome = path_completion(&index, &references, after(text, "file:./libs/"))
            .expect("a path caret");
        assert_eq!(outcome.completeness, CompletionCompleteness::Truncated);
        let labels: Vec<&str> = outcome
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(labels, vec!["./libs/a/"]);
        // The `file:` scheme is preserved: only the path text is replaced.
        assert_eq!(&text[outcome.items[0].replace], "./libs/");
    }

    #[test]
    fn completion_is_absent_outside_a_path_value_and_inside_the_scheme() {
        let index = tree();
        let text = "{\"module\": {\"type\": \"entry\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        assert!(path_completion(&index, &references, after(text, "entry")).is_none());

        // The caret inside `file:` is not the caret of a path.
        let text = "{\"dependencies\": {\"lib\": \"file:./libs/a\"}}";
        let references = references_of(text, ConfigRole::ModulePackage, MODULE_PACKAGE, &layout());
        assert!(
            path_completion(&index, &references, after(text, "file")).is_none(),
            "a caret inside the scheme is not a path caret"
        );
    }

    #[test]
    fn hover_names_the_field_the_target_and_the_state() {
        let index = tree();
        let text = "{\"module\": {\"srcEntry\": \"./ets/pages/Index.ets\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        let hover = path_hover(&index, &references, after(text, "./ets/pages/Index.ets"))
            .expect("a path hover");
        assert!(
            hover.markdown.contains("module srcEntry"),
            "{}",
            hover.markdown
        );
        assert!(hover.markdown.contains("exists"), "{}", hover.markdown);
        assert_eq!(hover.range, references[0].content);

        let missing = "{\"module\": {\"srcEntry\": \"./ets/gone.ets\"}}";
        let references = references_of(
            missing,
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &layout(),
        );
        let hover = path_hover(&index, &references, after(missing, "./ets/gone.ets"))
            .expect("a path hover");
        assert!(hover.markdown.contains("missing"), "{}", hover.markdown);

        let unprovable = "{\"module\": {\"srcEntry\": \"${x}\"}}";
        let references = references_of(
            unprovable,
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &layout(),
        );
        let hover =
            path_hover(&index, &references, after(unprovable, "${x}")).expect("a path hover");
        assert!(hover.markdown.contains("not checked"), "{}", hover.markdown);
        assert!(hover.markdown.contains("placeholder"), "{}", hover.markdown);
    }

    #[test]
    fn definitions_follow_the_proven_target_and_a_directorys_manifest() {
        let index = tree();
        let text = "{\"module\": {\"srcEntry\": \"./ets/pages/Index.ets\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        assert_eq!(
            path_definitions(&index, &references, after(text, "./ets/pages/Index.ets")),
            vec![PathBuf::from("/c/p/entry/src/main/ets/pages/Index.ets")]
        );

        // A directory target prefers the package manifest the inputs prove.
        let text = "{\"modules\": [{\"srcPath\": \"./common\"}]}";
        let references = references_of(
            text,
            ConfigRole::ProjectBuildProfile,
            PROJECT_PROFILE,
            &layout(),
        );
        assert_eq!(
            path_definitions(&index, &references, after(text, "./common")),
            vec![PathBuf::from("/c/p/common/oh-package.json5")]
        );

        let text = "{\"modules\": [{\"srcPath\": \"./entry\"}]}";
        let references = references_of(
            text,
            ConfigRole::ProjectBuildProfile,
            PROJECT_PROFILE,
            &layout(),
        );
        assert_eq!(
            path_definitions(&index, &references, after(text, "./entry")),
            vec![PathBuf::from("/c/p/entry")]
        );

        // Nothing is answered for a target the inputs do not prove.
        let text = "{\"module\": {\"srcEntry\": \"./ets/gone.ets\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        assert!(path_definitions(&index, &references, after(text, "./ets/gone.ets")).is_empty());
    }

    #[test]
    fn diagnostics_report_proven_problems_only() {
        let index = tree();
        let text = "{\"module\": {\"srcEntry\": \"./ets/gone.ets\", \"type\": \"entry\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        let diagnostics = path_diagnostics(&index, &references);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "path-missing");
        assert_eq!(diagnostics[0].source, "path");
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
        assert_eq!(&text[diagnostics[0].range], "./ets/gone.ets");

        let text = "{\"module\": {\"srcEntry\": \"./ets\"}}";
        let references =
            references_of(text, ConfigRole::ModuleManifest, MODULE_MANIFEST, &layout());
        let diagnostics = path_diagnostics(&index, &references);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "path-kind");
        assert!(
            diagnostics[0].message.contains("directory"),
            "{}",
            diagnostics[0].message
        );

        // A placeholder, an external value and an unenumerated parent are all
        // silent.
        for value in ["${x}", "http://x", "./libs/b"] {
            let text = format!("{{\"dependencies\": {{\"lib\": \"file:{value}\"}}}}");
            let references =
                references_of(&text, ConfigRole::ModulePackage, MODULE_PACKAGE, &layout());
            assert!(
                path_diagnostics(&index, &references).is_empty(),
                "{value} must stay silent"
            );
        }
    }

    #[test]
    fn a_role_without_path_fields_claims_nothing() {
        let text = "{\"module\": {\"srcEntry\": \"./ets/pages/Index.ets\"}}";
        assert!(
            references_of(
                text,
                ConfigRole::ElementResource,
                MODULE_MANIFEST,
                &layout()
            )
            .is_empty()
        );
        assert!(references_of(text, ConfigRole::Unknown, MODULE_MANIFEST, &layout()).is_empty());
    }

    #[test]
    fn every_build_gets_a_fresh_revision() {
        let first = tree();
        let second = tree();
        assert!(second.revision() > first.revision());
    }

    // ------------------------------------------------ path-boundary rules

    const STARTUP_PROFILE: &str = "/c/p/entry/src/main/resources/base/profile/startup.json";
    const TARGET_PROFILE: &str = "/c/p/entry/build-profile.json5";

    fn module_layout() -> ConfigLayout {
        ConfigLayout::new(
            PROJECT,
            vec![PathBuf::from(MODULE), PathBuf::from("/c/p/common")],
        )
        .with_module_facts(
            [PathBuf::from(STARTUP_PROFILE)],
            [
                (PathBuf::from(MODULE), "entry".to_string()),
                (PathBuf::from("/c/p/common"), "har".to_string()),
            ],
            [(
                PathBuf::from(MODULE),
                vec![PathBuf::from("/c/p/entry/src/main/resources")],
            )],
        )
    }

    fn rule_facts() -> ConfigFacts {
        published_rule_facts(FactValue::Text("true".to_string()))
    }

    fn published_rule_facts(value: FactValue) -> ConfigFacts {
        let mut facts = ConfigFacts::new();
        facts.insert(
            CURRENT_MODULE_PROFILE_CONTEXT,
            MODULE_PROFILE_PUBLISHED,
            FactValue::Text("true".to_string()),
        );
        facts.insert("module-build-profile", LOCAL_DEPENDENCY_CHECK, value);
        facts
    }

    fn rule_index() -> PathIndex {
        fixture_index(
            &[
                "/c/p/entry/src/main/ets/task.ets",
                STARTUP_PROFILE,
                "/c/p/entry/src/main/resources/base/profile/other.json",
            ],
            &[
                "/c/p/entry",
                "/c/p/entry/src/main/resources",
                "/c/p/entry/src/main/resources/base",
                "/c/p/entry/src/main/resources/base/profile",
                "/c/p/entry/src/main/ets",
                "/c/p/common",
            ],
            &[
                "/c/p",
                "/c/p/entry",
                "/c/p/entry/src/main/resources",
                "/c/p/entry/src/main/resources/base/profile",
                "/c/p/entry/src/main/ets",
            ],
            &[],
        )
    }

    fn findings_for(text: &str, role: ConfigRole, document_path: &str) -> Vec<PathRuleFinding> {
        findings_with(
            &module_layout(),
            &rule_index(),
            text,
            role,
            document_path,
            &rule_facts(),
        )
    }

    fn findings_with(
        layout: &ConfigLayout,
        index: &PathIndex,
        text: &str,
        role: ConfigRole,
        document_path: &str,
        facts: &ConfigFacts,
    ) -> Vec<PathRuleFinding> {
        let parsed = document(text);
        let references = path_references(&parsed, role, Path::new(document_path), layout);
        path_rule_findings(
            role,
            &parsed,
            Path::new(document_path),
            layout,
            index,
            facts,
            &references,
        )
    }

    /// Whether any finding of `rule` is a violation (a rule reports one finding
    /// per occurrence, so a document with several entries has several).
    fn rule_violated(findings: &[PathRuleFinding], rule: &str) -> bool {
        findings
            .iter()
            .filter(|finding| finding.rule_id == rule)
            .any(|finding| finding.outcome.is_violation())
    }

    fn rule_outcome(findings: &[PathRuleFinding], rule: &str) -> RuleOutcome {
        findings
            .iter()
            .find(|finding| finding.rule_id == rule)
            .unwrap_or_else(|| panic!("no finding for `{rule}`"))
            .outcome
            .clone()
    }

    const STARTUP_RULES: &[&str] = &[
        "startup-src-entry-absolute/1",
        "startup-src-entry-suffix/1",
        "startup-src-entry-inside-module/1",
        "startup-src-entry-exists/1",
    ];

    #[test]
    fn a_local_dependency_must_stay_inside_its_module() {
        let inside = r#"{"dependencies": {"lib": "file:./libs/a"}}"#;
        let escaping = r#"{"dependencies": {"lib": "file:../common"}}"#;
        let absolute = r#"{"dependencies": {"lib": "file:/c/p/common"}}"#;
        let dev = r#"{"devDependencies": {"lib": "file:./libs/a"}}"#;

        let findings = findings_for(inside, ConfigRole::ModulePackage, MODULE_PACKAGE);
        // `libs/a` is inside the module root but its directory was never
        // enumerated: satisfying containment is not the same as proving a
        // target, and this rule only checks containment.
        assert_eq!(
            rule_outcome(&findings, "local-dependency-inside-module/1"),
            RuleOutcome::Satisfied
        );
        let findings = findings_for(escaping, ConfigRole::ModulePackage, MODULE_PACKAGE);
        assert!(matches!(
            rule_outcome(&findings, "local-dependency-inside-module/1"),
            RuleOutcome::Violated { .. }
        ));
        let findings = findings_for(absolute, ConfigRole::ModulePackage, MODULE_PACKAGE);
        assert!(matches!(
            rule_outcome(&findings, "local-dependency-inside-module/1"),
            RuleOutcome::Violated { .. }
        ));
        // The vendor check skips devDependencies.
        let findings = findings_for(dev, ConfigRole::ModulePackage, MODULE_PACKAGE);
        assert_eq!(
            rule_outcome(&findings, "local-dependency-inside-module/1"),
            RuleOutcome::NotApplicable {
                detail: "the vendor check skips `devDependencies`".to_string()
            }
        );

        // A local dependency that escapes the project root is still a lexical
        // violation: the vendor's `isSubDir` needs no filesystem.
        let outside = r#"{"dependencies": {"lib": "file:../../outside/lib"}}"#;
        let findings = findings_for(outside, ConfigRole::ModulePackage, MODULE_PACKAGE);
        assert!(rule_violated(&findings, "local-dependency-inside-module/1"));

        // An unpublished module build profile is Unknown; a published profile
        // that omits the flag disables the check (vendor `if (!…) return`).
        let parsed = document(escaping);
        let references = path_references(
            &parsed,
            ConfigRole::ModulePackage,
            Path::new(MODULE_PACKAGE),
            &module_layout(),
        );
        let unpublished = path_rule_findings(
            ConfigRole::ModulePackage,
            &parsed,
            Path::new(MODULE_PACKAGE),
            &module_layout(),
            &rule_index(),
            &ConfigFacts::new(),
            &references,
        );
        assert!(matches!(
            rule_outcome(&unpublished, "local-dependency-inside-module/1"),
            RuleOutcome::Unknown { .. }
        ));
        let published = published_rule_facts(FactValue::Text("false".to_string()));
        let disabled = path_rule_findings(
            ConfigRole::ModulePackage,
            &parsed,
            Path::new(MODULE_PACKAGE),
            &module_layout(),
            &rule_index(),
            &published,
            &references,
        );
        assert!(matches!(
            rule_outcome(&disabled, "local-dependency-inside-module/1"),
            RuleOutcome::NotApplicable { .. }
        ));
    }

    #[test]
    fn another_modules_synthesized_api_type_is_not_a_published_build_profile() {
        // `module-build-profile` also carries the project-wide `apiType` that
        // `fill_api_type` publishes. Without the current-module sentinel the
        // module's own profile is not evidence, so the conservative answer is
        // Unknown, not "the flag is absent" (NotApplicable).
        let mut facts = ConfigFacts::new();
        facts.insert(
            "module-build-profile",
            &["apiType"],
            FactValue::Text("stageMode".to_string()),
        );
        let parsed = document(r#"{"dependencies": {"lib": "file:../common"}}"#);
        let references = path_references(
            &parsed,
            ConfigRole::ModulePackage,
            Path::new(MODULE_PACKAGE),
            &module_layout(),
        );
        let findings = path_rule_findings(
            ConfigRole::ModulePackage,
            &parsed,
            Path::new(MODULE_PACKAGE),
            &module_layout(),
            &rule_index(),
            &facts,
            &references,
        );
        assert!(matches!(
            rule_outcome(&findings, "local-dependency-inside-module/1"),
            RuleOutcome::Unknown { .. }
        ));
    }

    #[test]
    fn shared_is_an_hsp_module_and_skips_a_har_edge() {
        // `module.type: "shared"` is the HSP spelling; an HSP owner's HAR edge
        // is outside the vendor check, while an HSP dependency is checked.
        let layout = ConfigLayout::new(
            PROJECT,
            vec![
                PathBuf::from(MODULE),
                PathBuf::from("/c/p/common"),
                PathBuf::from("/c/p/hsp"),
            ],
        )
        .with_module_facts(
            [PathBuf::from(STARTUP_PROFILE)],
            [
                (PathBuf::from(MODULE), "shared".to_string()),
                (PathBuf::from("/c/p/common"), "har".to_string()),
                (PathBuf::from("/c/p/hsp"), "shared".to_string()),
            ],
            [(
                PathBuf::from(MODULE),
                vec![PathBuf::from("/c/p/entry/src/main/resources")],
            )],
        );
        let escaping = r#"{"dependencies": {"lib": "file:../common"}}"#;
        let findings = findings_with(
            &layout,
            &rule_index(),
            escaping,
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &rule_facts(),
        );
        assert!(matches!(
            rule_outcome(&findings, "local-dependency-inside-module/1"),
            RuleOutcome::NotApplicable { .. }
        ));

        // An HSP dependency edge is inside the check: it is satisfied when it
        // stays inside the module and violated when it escapes.
        let hsp_layout = layout.clone().with_module_facts(
            [PathBuf::from(STARTUP_PROFILE)],
            [
                (PathBuf::from(MODULE), "entry".to_string()),
                (PathBuf::from("/c/p/common"), "har".to_string()),
                (PathBuf::from("/c/p/hsp"), "shared".to_string()),
            ],
            [(
                PathBuf::from(MODULE),
                vec![PathBuf::from("/c/p/entry/src/main/resources")],
            )],
        );
        let findings = findings_with(
            &hsp_layout,
            &rule_index(),
            r#"{"dependencies": {"lib": "file:../hsp"}}"#,
            ConfigRole::ModulePackage,
            MODULE_PACKAGE,
            &rule_facts(),
        );
        assert!(matches!(
            rule_outcome(&findings, "local-dependency-inside-module/1"),
            RuleOutcome::Violated { .. }
        ));
    }

    #[test]
    fn a_target_resource_directory_must_be_spelled_and_exist() {
        let ok = r#"{"targets": [{"name": "default", "resource": {"directories": ["./src/main/resources"]}}]}"#;
        let existing = findings_for(ok, ConfigRole::ModuleBuildProfile, TARGET_PROFILE);
        assert!(!rule_violated(
            &existing,
            "target-customize-resource-path/1"
        ));

        let trailing = r#"{"targets": [{"resource": {"directories": ["./src/main/resources "]}}]}"#;
        let findings = findings_for(trailing, ConfigRole::ModuleBuildProfile, TARGET_PROFILE);
        assert!(rule_violated(&findings, "target-customize-resource-path/1"));

        // A Windows spelling of the same directory is decoded and normalized.
        let windows =
            r#"{"targets": [{"resource": {"directories": [".\\src\\main\\resources"]}}]}"#;
        let findings = findings_for(windows, ConfigRole::ModuleBuildProfile, TARGET_PROFILE);
        assert_eq!(
            rule_outcome(&findings, "target-customize-resource-path/1"),
            RuleOutcome::Satisfied
        );

        let missing =
            r#"{"targets": [{"resource": {"directories": ["./src/main/resources/gone"]}}]}"#;
        let findings = findings_for(missing, ConfigRole::ModuleBuildProfile, TARGET_PROFILE);
        assert!(rule_violated(&findings, "target-customize-resource-path/1"));

        // Every directory entry is checked, not only the first.
        let second_bad =
            r#"{"targets": [{"resource": {"directories": ["./src/main/resources", "./gone "]}}]}"#;
        let findings = findings_for(second_bad, ConfigRole::ModuleBuildProfile, TARGET_PROFILE);
        let violations = findings
            .iter()
            .filter(|finding| {
                finding.rule_id == "target-customize-resource-path/1"
                    && finding.outcome.is_violation()
            })
            .count();
        assert_eq!(violations, 1, "the second entry must be consumed");
    }

    #[test]
    fn a_startup_entry_must_not_be_absolute() {
        let absolute = r#"{"configEntry": "./ets/task.ets", "startupTasks": [{"name": "a", "srcEntry": "/c/p/entry/src/main/ets/task.ets"}]}"#;
        let findings = findings_for(absolute, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(rule_violated(&findings, "startup-src-entry-absolute/1"));
        let relative = r#"{"configEntry": "./ets/task.ets", "startupTasks": [{"name": "a", "srcEntry": "./ets/task.ets"}]}"#;
        let findings = findings_for(relative, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(!rule_violated(&findings, "startup-src-entry-absolute/1"));
    }

    #[test]
    fn a_startup_entry_must_end_in_an_accepted_extension() {
        let good = r#"{"configEntry": "./ets/task.ets"}"#;
        let findings = findings_for(good, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert_eq!(
            rule_outcome(&findings, "startup-src-entry-suffix/1"),
            RuleOutcome::Satisfied
        );
        for (text, expected) in [
            (r#"{"configEntry": "./ets/task.json"}"#, true),
            (r#"{"configEntry": "./ets/task"}"#, true),
            (r#"{"configEntry": "./ets/task.ETS"}"#, true),
        ] {
            let findings = findings_for(text, ConfigRole::ProfilePayload, STARTUP_PROFILE);
            assert_eq!(
                matches!(
                    rule_outcome(&findings, "startup-src-entry-suffix/1"),
                    RuleOutcome::Violated { .. }
                ),
                expected,
                "{text}"
            );
        }
    }

    /// The fixture root is a POSIX spelling (`/c/p`), and `Path::pop` at a
    /// rooted path without a drive differs on Windows. Real projects always
    /// carry a drive, so the containment rule stays pinned on Unix.
    #[cfg(unix)]
    #[test]
    fn a_startup_entry_must_stay_inside_the_module() {
        let escaping = r#"{"configEntry": "../../../other/src/main/ets/task.ets"}"#;
        let findings = findings_for(escaping, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(rule_violated(
            &findings,
            "startup-src-entry-inside-module/1"
        ));

        // The vendor compares the resolved path with `String#startsWith`, so a
        // sibling whose name shares the module root's prefix is accepted. hapx
        // reports the vendor's answer rather than inventing a stricter one.
        let prefix_sibling = r#"{"configEntry": "../../../entry2/src/main/ets/task.ets"}"#;
        let findings = findings_for(prefix_sibling, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(!rule_violated(
            &findings,
            "startup-src-entry-inside-module/1"
        ));
    }

    #[test]
    fn a_startup_entry_must_name_a_frozen_file() {
        let present = r#"{"configEntry": "./ets/task.ets"}"#;
        let findings = findings_for(present, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert_eq!(
            rule_outcome(&findings, "startup-src-entry-exists/1"),
            RuleOutcome::Satisfied
        );
        let missing = r#"{"configEntry": "./ets/gone.ets"}"#;
        let findings = findings_for(missing, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(matches!(
            rule_outcome(&findings, "startup-src-entry-exists/1"),
            RuleOutcome::Violated { .. }
        ));
        // A parent the load never enumerated cannot prove absence.
        let unproven = r#"{"configEntry": "./libs/gone.ets"}"#;
        let findings = findings_for(unproven, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(matches!(
            rule_outcome(&findings, "startup-src-entry-exists/1"),
            RuleOutcome::Unknown { .. }
        ));
        for rule in STARTUP_RULES {
            assert!(
                findings.iter().any(|finding| finding.rule_id == *rule),
                "{rule}"
            );
        }
    }

    #[test]
    fn a_startup_profile_must_be_declared_to_claim_the_rules() {
        // A profile payload the manifest does not declare is not a startup
        // profile: the rules stay unclaimed instead of reporting every profile.
        let text = r#"{"configEntry": "./ets/task.ets"}"#;
        let findings = findings_for(
            text,
            ConfigRole::ProfilePayload,
            "/c/p/entry/src/main/resources/base/profile/other.json",
        );
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn a_declared_startup_profile_must_exist() {
        let present = r#"{"module": {"name": "entry", "appStartup": "$profile:startup"}}"#;
        let findings = findings_for(present, ConfigRole::ModuleManifest, MODULE_MANIFEST);
        assert_eq!(
            rule_outcome(&findings, "startup-profile-file-exists/1"),
            RuleOutcome::Satisfied
        );
        let missing = r#"{"module": {"name": "entry", "appStartup": "$profile:gone"}}"#;
        let findings = findings_for(missing, ConfigRole::ModuleManifest, MODULE_MANIFEST);
        assert!(matches!(
            rule_outcome(&findings, "startup-profile-file-exists/1"),
            RuleOutcome::Violated { .. }
        ));
        // A plain string is not a profile reference; the resource layer owns
        // that spelling and this rule does not claim it.
        let plain = r#"{"module": {"name": "entry", "appStartup": "startup"}}"#;
        let findings = findings_for(plain, ConfigRole::ModuleManifest, MODULE_MANIFEST);
        assert_eq!(
            rule_outcome(&findings, "startup-profile-file-exists/1"),
            RuleOutcome::NotApplicable {
                detail: "the value is not a `$profile:` resource reference".to_string()
            }
        );
    }

    #[test]
    fn a_customized_resource_directory_is_the_startup_profile_base() {
        // The vendor's `getTargetResourceBaseProfilePath` iterates the target's
        // `resource.directories` before the default, so a profile under a
        // customized directory satisfies the rule even when the default has no
        // such file.
        let custom = "/c/p/entry/custom_res";
        let profile = format!("{custom}/base/profile/startup.json");
        let layout = ConfigLayout::new(PROJECT, vec![PathBuf::from(MODULE)]).with_module_facts(
            [PathBuf::from(&profile)],
            [(PathBuf::from(MODULE), "entry".to_string())],
            [(PathBuf::from(MODULE), vec![PathBuf::from(custom)])],
        );
        let index = fixture_index(
            &[&profile],
            &[
                custom,
                "/c/p/entry/custom_res/base",
                "/c/p/entry/custom_res/base/profile",
            ],
            &[
                custom,
                "/c/p/entry/custom_res/base",
                "/c/p/entry/custom_res/base/profile",
            ],
            &[],
        );
        let findings = findings_with(
            &layout,
            &index,
            r#"{"module": {"name": "entry", "appStartup": "$profile:startup"}}"#,
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &rule_facts(),
        );
        assert_eq!(
            rule_outcome(&findings, "startup-profile-file-exists/1"),
            RuleOutcome::Satisfied
        );

        // With no build profile published, the directories are not known and
        // the rule says Unknown rather than inventing `src/main/resources`.
        let unknown_layout = ConfigLayout::new(PROJECT, vec![PathBuf::from(MODULE)])
            .with_module_facts([], [(PathBuf::from(MODULE), "entry".to_string())], []);
        let findings = findings_with(
            &unknown_layout,
            &index,
            r#"{"module": {"name": "entry", "appStartup": "$profile:startup"}}"#,
            ConfigRole::ModuleManifest,
            MODULE_MANIFEST,
            &rule_facts(),
        );
        assert!(matches!(
            rule_outcome(&findings, "startup-profile-file-exists/1"),
            RuleOutcome::Unknown { .. }
        ));
    }

    #[test]
    fn an_absolute_target_resource_directory_is_followed_lexically() {
        let inside =
            r#"{"targets": [{"resource": {"directories": ["/c/p/entry/src/main/resources"]}}]}"#;
        let findings = findings_for(inside, ConfigRole::ModuleBuildProfile, TARGET_PROFILE);
        assert!(!rule_violated(
            &findings,
            "target-customize-resource-path/1"
        ));
        let outside = r#"{"targets": [{"resource": {"directories": ["/c/other/res"]}}]}"#;
        let findings = findings_for(outside, ConfigRole::ModuleBuildProfile, TARGET_PROFILE);
        assert!(matches!(
            rule_outcome(&findings, "target-customize-resource-path/1"),
            RuleOutcome::Unknown { .. }
        ));
        // The vendor's `e && … || printErrorExit`: an empty declaration is an
        // error, not a skip.
        let empty = r#"{"targets": [{"resource": {"directories": [""]}}]}"#;
        let findings = findings_for(empty, ConfigRole::ModuleBuildProfile, TARGET_PROFILE);
        assert!(rule_violated(&findings, "target-customize-resource-path/1"));
    }

    #[test]
    fn a_startup_entry_may_name_a_directory_for_the_existence_check() {
        // `fs.existsSync` accepts a directory; the suffix rule is what rejects
        // a directory spelling.
        let text = r#"{"configEntry": "./ets"}"#;
        let findings = findings_for(text, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert_eq!(
            rule_outcome(&findings, "startup-src-entry-exists/1"),
            RuleOutcome::Satisfied
        );
        assert!(rule_violated(&findings, "startup-src-entry-suffix/1"));
    }

    #[test]
    fn backslash_separators_are_decoded_and_checked() {
        // The document spells `ets\task.ets` as `ets\\task.ets`; the value is
        // decoded to one separator instead of being silently dropped.
        let text = r#"{"configEntry": "ets\\task.ets"}"#;
        let findings = findings_for(text, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(!findings.is_empty(), "the reference must be modelled");
        assert_eq!(
            rule_outcome(&findings, "startup-src-entry-exists/1"),
            RuleOutcome::Satisfied
        );
        // A Windows-absolute spelling is absolute.
        let absolute = r#"{"configEntry": "C:\\work\\task.ets"}"#;
        let findings = findings_for(absolute, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(rule_violated(&findings, "startup-src-entry-absolute/1"));
        // Windows traversal is decoded and checked like POSIX traversal.
        let traversal = r#"{"configEntry": "..\\..\\..\\outside\\task.ets"}"#;
        let findings = findings_for(traversal, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(rule_violated(
            &findings,
            "startup-src-entry-inside-module/1"
        ));
        // Other JSON5 escapes cannot be decided.
        let undecidable = r#"{"configEntry": "ets\u0074ask.ets"}"#;
        let findings = findings_for(undecidable, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        assert!(matches!(
            rule_outcome(&findings, "startup-src-entry-exists/1"),
            RuleOutcome::Unknown { .. }
        ));
    }

    #[test]
    fn an_absolute_startup_entry_stops_the_other_checks() {
        let text = r#"{"configEntry": "/abs/task.ets"}"#;
        let findings = findings_for(text, ConfigRole::ProfilePayload, STARTUP_PROFILE);
        let violations: Vec<&str> = findings
            .iter()
            .filter(|finding| finding.outcome.is_violation())
            .map(|finding| finding.rule_id)
            .collect();
        assert_eq!(
            violations,
            ["startup-src-entry-absolute/1"],
            "the vendor aborts on the absolute spelling"
        );
        for rule in [
            "startup-src-entry-suffix/1",
            "startup-src-entry-inside-module/1",
            "startup-src-entry-exists/1",
        ] {
            assert!(matches!(
                rule_outcome(&findings, rule),
                RuleOutcome::NotApplicable { .. }
            ));
        }
    }

    #[test]
    fn a_source_set_manifest_resolves_src_entry_against_its_own_root() {
        let source_set = "/c/p/entry/src/ohosTest";
        let layout = ConfigLayout::new(PROJECT, vec![PathBuf::from(MODULE)])
            .with_source_set_roots(vec![PathBuf::from(source_set)]);
        let text = r#"{"module": {"abilities": [{"srcEntry": "./ets/Test.ets"}]}}"#;
        let parsed = document(text);
        let main = path_references(
            &parsed,
            ConfigRole::ModuleManifest,
            Path::new(MODULE_MANIFEST),
            &layout,
        );
        assert_eq!(main[0].base, PathBuf::from("/c/p/entry/src/main"));
        let source_set_manifest = format!("{source_set}/module.json5");
        let set = path_references(
            &parsed,
            ConfigRole::ModuleManifest,
            Path::new(&source_set_manifest),
            &layout,
        );
        assert_eq!(set[0].base, PathBuf::from(source_set));
    }

    #[test]
    fn symlinks_are_not_followed_at_query_time() {
        // The frozen index is lexical: `.`/`..` are folded over the component
        // list, and no `realpath` is consulted. A component that happens to be
        // a symlink on disk is answered from the same enumeration as any other
        // directory, so an answer cannot depend on the filesystem.
        let index = fixture_index(
            &["/c/p/entry/src/main/link/task.ets"],
            &[
                "/c/p/entry",
                "/c/p/entry/src/main",
                "/c/p/entry/src/main/link",
            ],
            &["/c/p/entry/src/main/link"],
            &[],
        );
        let references = references_of(
            r#"{"configEntry": "link/../link/task.ets"}"#,
            ConfigRole::ProfilePayload,
            STARTUP_PROFILE,
            &module_layout(),
        );
        assert_eq!(
            index.resolve(&references[0]),
            PathResolution::Found {
                path: PathBuf::from("/c/p/entry/src/main/link/task.ets")
            }
        );
    }

    #[test]
    fn an_empty_profile_name_is_the_schemas_business() {
        let text = r#"{"module": {"name": "entry", "appStartup": "$profile:"}}"#;
        let findings = findings_for(text, ConfigRole::ModuleManifest, MODULE_MANIFEST);
        assert!(matches!(
            rule_outcome(&findings, "startup-profile-file-exists/1"),
            RuleOutcome::NotApplicable { .. }
        ));
    }

    #[test]
    fn every_shipped_path_rule_validates() {
        for rule in PATH_RULES {
            rule.validate()
                .unwrap_or_else(|error| panic!("{}: {error}", rule.id));
        }
    }
}
