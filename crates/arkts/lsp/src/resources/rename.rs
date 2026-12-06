//! References and rename over app resource identities.
//!
//! This module owns the **rules** of the two surfaces; it is pure like every
//! other `resources` module: no `lsp_types`, no IO. The feature layer
//! (`features::resource`) collects the occurrence facts from one snapshot's
//! file table into an [`OccurrenceTable`] and projects the answers back into
//! protocol values; nothing else re-derives them.
//!
//! # Logical identity
//!
//! The unit both surfaces answer for is the [`ResourceId`] — a kind plus a
//! name — **within one owning [`ResourceScope`]**. Qualifier variants (`base`,
//! `en_US`, `dark`, …) and the visible source-set roots of that scope are
//! *variants of one identity*, never separate identities: a rename rewrites
//! every declaration the index holds for that identity in that scope, and a
//! reference belongs to the identity exactly when the referencing document's
//! own merged [`ResourceVisibility`] **resolves** it to a declaration of that
//! scope. A nearer scope shadowing the same spelling therefore keeps its own
//! references, and a module that cannot see the owning scope never contributes
//! a use — the same priority order every other resource query answers through.
//!
//! Source sets the served product does not activate are not in the index at
//! all (the product plan's no-leak rule), so they are outside the identity
//! exactly as they are outside completion, definition and hover.
//!
//! # References never refuse; rename fails closed
//!
//! [`resource_references`] reports what the frozen table holds and marks
//! itself incomplete — an incomplete index or visibility, an unparsed
//! document, a stale declaration file, or a dynamic `$r` call that could
//! evaluate to the identity all land in `degraded`, because "these are the
//! uses" over a short table must never present itself as the whole truth.
//!
//! [`plan_resource_rename`] instead **refuses** with an explicit
//! [`ResourceRenameRefusal`] whenever the edit set could be short or wrong:
//! a missing/unobserved dependency, a cycle or an exhausted budget (the
//! merged visibility is incomplete), a truncated index, an incomplete project
//! file table, a document whose parse is missing, a declaration file whose
//! frozen text and current text disagree, a dynamic call that could spell the
//! identity, a use whose exact name range the decoded→source map cannot
//! represent, a new name the owning scope already declares (a conflict — the
//! edit would merge two identities), a media/profile identity (their names are
//! file names, and file rename is out of scope), or an identity nothing visible
//! declares (an unresolved spelling is not a rename). A refusal produces **no
//! edits at all**; this module never returns a partial plan.
//!
//! # Budget
//!
//! The answer is bounded by [`ResourceLimits::max_references`]: a longer
//! location list truncates and says so. For rename a truncation is a refusal —
//! an edit set that stopped early is exactly the partial edit the refusal rule
//! forbids.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::text::TextRange;

use super::index::ResourceIndex;
use super::model::{ResourceDecl, ResourceId, ResourceKind, ResourceLimits, ResourceScope};
use super::query::completeness_degraded;
use super::visibility::{ResourceDependencies, ResourceVisibility};

/// Where one occurrence of a resource identity is spelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OccurrenceRole {
    /// The `name` value of an element declaration.
    Declaration,
    /// An ETS `$r('app.kind.name')` call.
    EtsUse,
    /// A configuration `$kind:name` value.
    ConfigUse,
}

impl OccurrenceRole {
    /// A stable token for messages and assertions.
    pub const fn name(self) -> &'static str {
        match self {
            OccurrenceRole::Declaration => "declaration",
            OccurrenceRole::EtsUse => "ets-use",
            OccurrenceRole::ConfigUse => "config-use",
        }
    }
}

/// One static reference occurrence the feature layer collected from one
/// document of the snapshot's file table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceOccurrence {
    /// The document the occurrence was read from.
    pub file: PathBuf,
    /// The module the referencing document lives in (`None` for a document no
    /// module owns — its visibility is `AppScope` only).
    pub module: Option<String>,
    /// The identity the occurrence statically spells.
    pub id: ResourceId,
    /// The exact source byte range of the **name segment** a rename would
    /// rewrite, or `None` when the decoded→source map cannot represent it
    /// (the span cuts an escape). A `None` here refuses a rename that would
    /// have to edit this occurrence; references fall back to the literal.
    pub name_range: Option<TextRange>,
    /// The whole reference literal's range, for reporting.
    pub literal_range: TextRange,
    /// Which spelling the occurrence uses.
    pub role: OccurrenceRole,
}

/// A `$r` call whose argument value this layer cannot prove **never** spells
/// a given identity at runtime.
///
/// The reader is deliberately coarse and honest: a template literal carries
/// its escape-free static prefix (everything before the first interpolation),
/// and a non-literal argument carries the empty prefix — fully opaque. A
/// dynamic call is a risk for identity `app.<kind>.<name>` exactly when that
/// canonical spelling starts with the prefix
/// ([`DynamicRisk::could_spell`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicRisk {
    pub file: PathBuf,
    /// The call argument's source range.
    pub range: TextRange,
    /// The longest static, escape-free prefix of the argument's value; empty
    /// for a fully opaque argument.
    pub static_prefix: String,
}

impl DynamicRisk {
    /// Whether the argument could evaluate to `id`'s canonical spelling.
    pub fn could_spell(&self, id: &ResourceId) -> bool {
        id.display().starts_with(&self.static_prefix)
    }
}

/// The occurrence facts of one snapshot's file table, collected by the
/// feature layer and consumed by the pure queries here.
///
/// Every completeness fact the refusal rules read travels in this struct, so
/// the planner decides from frozen data alone and a test can drive any
/// refusal without a filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OccurrenceTable {
    /// Every static `$r` / `$type:name` occurrence the scan could read.
    pub references: Vec<ReferenceOccurrence>,
    /// Every dynamic or opaque `$r` argument the scan saw.
    pub dynamic: Vec<DynamicRisk>,
    /// Published source documents whose parse the snapshot could not answer:
    /// their uses are unknown, so the table is short.
    pub unparsed: Vec<PathBuf>,
    /// Declaration files whose frozen index text and current document text
    /// disagree (an unsaved overlay): the index's declaration set for them may
    /// be stale.
    pub stale: Vec<PathBuf>,
    /// Whether the snapshot's project file table was provably complete.
    pub table_complete: bool,
}

/// The identity a caret names, and who owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameTarget {
    pub id: ResourceId,
    /// The owning scope, when the caret sits on a declaration and the scope
    /// is therefore a fact; `None` when the caret sits on a reference and the
    /// owner is whichever scope the caret module's visibility resolves to.
    pub owner: Option<ResourceScope>,
    /// The module of the document the caret sits in.
    pub caret_module: Option<String>,
}

/// One edit of a rename plan: an exact byte range in one file whose text
/// becomes the new name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRenameEdit {
    pub file: PathBuf,
    pub range: TextRange,
    pub role: OccurrenceRole,
}

/// A complete rename plan: every declaration of the identity in the owning
/// scope and every static use that resolves to it, sorted by `(file, start)`
/// and guaranteed non-overlapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRenamePlan {
    pub id: ResourceId,
    pub owner: ResourceScope,
    pub edits: Vec<ResourceRenameEdit>,
}

impl ResourceRenamePlan {
    /// The declaration edits.
    pub fn declarations(&self) -> impl Iterator<Item = &ResourceRenameEdit> {
        self.edits
            .iter()
            .filter(|edit| edit.role == OccurrenceRole::Declaration)
    }

    /// The use edits (ETS and config references).
    pub fn uses(&self) -> impl Iterator<Item = &ResourceRenameEdit> {
        self.edits
            .iter()
            .filter(|edit| edit.role != OccurrenceRole::Declaration)
    }
}

/// Why a rename was refused. Every variant is a **complete** refusal: the
/// caller receives no edits at all, so a partial edit is never written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceRenameRefusal {
    /// The new name is not a valid resource name.
    InvalidName(String),
    /// A media/profile identity: the name is a file name, and file rename is
    /// out of scope.
    UnsupportedKind(ResourceKind),
    /// No resource visible from the caret document declares the identity, so
    /// there is nothing to rewrite. A caret on an unresolved spelling is a
    /// refusal, never an invitation to fall through to another rename rule.
    Undeclared,
    /// The project file table is not provably complete (a load truncated or a
    /// read failed), so a use outside it cannot be proven included.
    IncompleteTable,
    /// The resource index itself is partial or missing (a budget cap, a file
    /// that does not parse, a missing root).
    IncompleteIndex(Vec<String>),
    /// The merged visibility of the caret module or of a referencing module is
    /// incomplete: a missing dependency, a cycle or an exhausted budget.
    IncompleteVisibility(Vec<String>),
    /// Published documents whose parse is missing, so their uses are unknown.
    UnparsedDocuments(Vec<PathBuf>),
    /// Declaration files whose frozen index text and current text disagree.
    StaleIndex(Vec<PathBuf>),
    /// A dynamic `$r` call that could evaluate to the identity.
    DynamicReference { file: PathBuf, range: TextRange },
    /// The owning scope already declares the new name; the edit would merge
    /// two identities.
    Conflict { file: PathBuf, range: TextRange },
    /// A use whose exact name range the decoded→source map cannot represent.
    UnmappableEdit { file: PathBuf, range: TextRange },
    /// The use list hit the [`ResourceLimits::max_references`] budget: the
    /// edit set stopped early and is therefore partial.
    BudgetTruncated { found: usize, budget: usize },
    /// Two edits of one file overlap — a plan invariant, refused rather than
    /// written.
    OverlappingEdits(PathBuf),
}

impl ResourceRenameRefusal {
    /// A stable token for logs and assertions.
    pub fn token(&self) -> &'static str {
        match self {
            ResourceRenameRefusal::InvalidName(_) => "invalid-name",
            ResourceRenameRefusal::UnsupportedKind(_) => "unsupported-kind",
            ResourceRenameRefusal::Undeclared => "undeclared",
            ResourceRenameRefusal::IncompleteTable => "incomplete-table",
            ResourceRenameRefusal::IncompleteIndex(_) => "incomplete-index",
            ResourceRenameRefusal::IncompleteVisibility(_) => "incomplete-visibility",
            ResourceRenameRefusal::UnparsedDocuments(_) => "unparsed-documents",
            ResourceRenameRefusal::StaleIndex(_) => "stale-index",
            ResourceRenameRefusal::DynamicReference { .. } => "dynamic-reference",
            ResourceRenameRefusal::Conflict { .. } => "conflict",
            ResourceRenameRefusal::UnmappableEdit { .. } => "unmappable-edit",
            ResourceRenameRefusal::BudgetTruncated { .. } => "budget-truncated",
            ResourceRenameRefusal::OverlappingEdits(_) => "overlapping-edits",
        }
    }

    /// The human-readable refusal message the protocol layer reports.
    pub fn message(&self, id: &ResourceId, new_name: &str) -> String {
        let spelling = id.display();
        match self {
            ResourceRenameRefusal::InvalidName(reason) => {
                format!("cannot rename '{spelling}' to '{new_name}': {reason}")
            }
            ResourceRenameRefusal::UnsupportedKind(kind) => format!(
                "cannot rename '{spelling}': a {} identity is a file name, and renaming resource files is not supported",
                kind.name()
            ),
            ResourceRenameRefusal::Undeclared => format!(
                "cannot rename '{spelling}': no resource visible from this document declares it, so there is nothing to rewrite"
            ),
            ResourceRenameRefusal::IncompleteTable => format!(
                "cannot rename '{spelling}': the project file table is incomplete, so a static use in a file outside it cannot be proven to be included in the edit"
            ),
            ResourceRenameRefusal::IncompleteIndex(reasons) => format!(
                "cannot rename '{spelling}': the resource index is incomplete ({}), so its declaration set may be short",
                reasons.join("; ")
            ),
            ResourceRenameRefusal::IncompleteVisibility(reasons) => format!(
                "cannot rename '{spelling}': resource visibility is incomplete ({}), so a dependency's declarations or uses cannot be proven covered",
                reasons.join("; ")
            ),
            ResourceRenameRefusal::UnparsedDocuments(files) => format!(
                "cannot rename '{spelling}': {} published document(s) could not be parsed (first: {}), so their uses cannot be enumerated",
                files.len(),
                files.first().map(|file| display(file)).unwrap_or_default()
            ),
            ResourceRenameRefusal::StaleIndex(files) => format!(
                "cannot rename '{spelling}': the frozen resource index and the current text of {} declaration file(s) disagree (first: {}), so the declaration set may be stale",
                files.len(),
                files.first().map(|file| display(file)).unwrap_or_default()
            ),
            ResourceRenameRefusal::DynamicReference { file, range } => format!(
                "cannot rename '{spelling}': the dynamic $r call at {}:{}..{} could evaluate to this identity at runtime, and a dynamic reference is never rewritten",
                display(file),
                u32::from(range.start()),
                u32::from(range.end())
            ),
            ResourceRenameRefusal::Conflict { file, range } => format!(
                "cannot rename '{spelling}' to '{new_name}': the same scope already declares '{new_name}' at {}:{}..{}, and the edit would merge two identities",
                display(file),
                u32::from(range.start()),
                u32::from(range.end())
            ),
            ResourceRenameRefusal::UnmappableEdit { file, range } => format!(
                "cannot rename '{spelling}': the use at {}:{}..{} cannot be mapped back to an exact source range, so its edit cannot be placed",
                display(file),
                u32::from(range.start()),
                u32::from(range.end())
            ),
            ResourceRenameRefusal::BudgetTruncated { found, budget } => format!(
                "cannot rename '{spelling}': the occurrence list stopped at the {budget} reference budget with {found} use(s) seen, so the edit set is partial"
            ),
            ResourceRenameRefusal::OverlappingEdits(file) => format!(
                "cannot rename '{spelling}': two edits of {} overlap, so the plan is not applicable",
                display(file)
            ),
        }
    }

    /// The same fact as a references-answer degradation reason: what could
    /// have shortened the list, phrased without the rename verdict.
    fn reason(&self, id: &ResourceId) -> String {
        let spelling = id.display();
        match self {
            ResourceRenameRefusal::IncompleteTable => format!(
                "the project file table is incomplete, so a static use of {spelling} outside it is not enumerated"
            ),
            ResourceRenameRefusal::IncompleteIndex(reasons) => format!(
                "resource index is incomplete ({}), so the declaration set of {spelling} may be short",
                reasons.join("; ")
            ),
            ResourceRenameRefusal::IncompleteVisibility(reasons) => format!(
                "resource visibility is incomplete ({}), so a use resolving through it is unproven",
                reasons.join("; ")
            ),
            ResourceRenameRefusal::UnparsedDocuments(files) => format!(
                "{} published document(s) could not be parsed (first: {}), so their uses of {spelling} are not enumerated",
                files.len(),
                files.first().map(|file| display(file)).unwrap_or_default()
            ),
            ResourceRenameRefusal::StaleIndex(files) => format!(
                "the frozen index and the current text of {} declaration file(s) disagree (first: {}), so the declaration set of {spelling} may be stale",
                files.len(),
                files.first().map(|file| display(file)).unwrap_or_default()
            ),
            ResourceRenameRefusal::DynamicReference { file, range } => format!(
                "the dynamic $r call at {}:{}..{} could evaluate to {spelling} and is not enumerated",
                display(file),
                u32::from(range.start()),
                u32::from(range.end())
            ),
            ResourceRenameRefusal::UnmappableEdit { file, range } => format!(
                "the use of {spelling} at {}:{}..{} has no exact source range and is listed at its literal instead",
                display(file),
                u32::from(range.start()),
                u32::from(range.end())
            ),
            ResourceRenameRefusal::BudgetTruncated { found, budget } => format!(
                "stopped at the {budget} reference budget with {found} use(s) of {spelling} seen"
            ),
            // The verdicts that only a rename asks for never reach a
            // references answer; if one ever did, its rename wording is still
            // an honest reason string.
            other => other.message(id, ""),
        }
    }
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

/// Whether `name` is a valid HarmonyOS resource name: a non-empty ASCII
/// spelling of letters, digits and underscores that does not start with a
/// digit. The rule is this module's — one owner, stated once.
pub fn validate_resource_name(name: &str) -> Result<(), String> {
    let mut characters = name.chars();
    let valid = match characters.next() {
        None => false,
        Some(first) => {
            (first.is_ascii_alphabetic() || first == '_')
                && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
        }
    };
    match valid {
        true => Ok(()),
        false => Err(format!(
            "'{name}' is not a valid resource name (letters, digits and underscores, not starting with a digit)"
        )),
    }
}

/// One location of a references answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceReferenceLocation {
    pub file: PathBuf,
    pub range: TextRange,
    pub role: OccurrenceRole,
    /// The qualifier directory of a declaration (`None` is `base`); uses carry
    /// `None`.
    pub variant: Option<String>,
    /// The module whose visibility included this occurrence.
    pub module: Option<String>,
}

/// A bounded references answer: the declarations of the identity in the
/// owning scope plus every static use that resolves to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceReferencesOutcome {
    pub id: ResourceId,
    pub owner: Option<ResourceScope>,
    /// Declarations first (`base` before qualifiers, then file and position),
    /// then uses by `(file, start)`.
    pub locations: Vec<ResourceReferenceLocation>,
    /// `false` when any completeness fact or budget could have shortened the
    /// list; the reasons are in `degraded`.
    pub is_complete: bool,
    pub degraded: Vec<String>,
}

/// The per-module visibility memo one answer resolves through: one merged
/// view per distinct module, built from the one published index and
/// dependency map, so the caret side and the use side read the same merge.
struct VisibilityMemo<'a> {
    index: &'a ResourceIndex,
    dependencies: &'a ResourceDependencies,
    limits: &'a ResourceLimits,
    by_module: BTreeMap<Option<String>, ResourceVisibility<'a>>,
}

impl<'a> VisibilityMemo<'a> {
    fn new(
        index: &'a ResourceIndex,
        dependencies: &'a ResourceDependencies,
        limits: &'a ResourceLimits,
    ) -> VisibilityMemo<'a> {
        VisibilityMemo {
            index,
            dependencies,
            limits,
            by_module: BTreeMap::new(),
        }
    }

    fn of(&mut self, module: Option<&str>) -> &ResourceVisibility<'a> {
        let key = module.map(str::to_string);
        if !self.by_module.contains_key(&key) {
            let visibility =
                ResourceVisibility::new(self.index, self.dependencies, key.as_deref(), self.limits);
            self.by_module.insert(key.clone(), visibility);
        }
        self.by_module
            .get(&key)
            .expect("the visibility was just inserted")
    }
}

/// Resolve the owning scope of `target`: the declaration's own scope when the
/// caret sat on one, else the scope the caret module's merged visibility
/// resolves the identity to. `None` when nothing visible declares it.
fn resolve_owner(memo: &mut VisibilityMemo<'_>, target: &RenameTarget) -> Option<ResourceScope> {
    match &target.owner {
        Some(scope) => Some(scope.clone()),
        None => memo
            .of(target.caret_module.as_deref())
            .resolve(&target.id)
            .map(|declaration| declaration.scope.clone()),
    }
}

/// Whether one occurrence belongs to the identity: the referencing document's
/// **own** merged visibility resolves the identity to a declaration of the
/// owning scope. A nearer scope's same-name declaration therefore keeps its
/// own uses, and an unreachable module contributes none.
fn resolves_to_owner(
    memo: &mut VisibilityMemo<'_>,
    occurrence: &ReferenceOccurrence,
    owner: &ResourceScope,
) -> bool {
    memo.of(occurrence.module.as_deref())
        .resolve(&occurrence.id)
        .is_some_and(|declaration| &declaration.scope == owner)
}

/// The declarations of `id` the owning scope holds, in the stable variant
/// order (`base` first, then qualifier, file and position).
fn owned_declarations<'a>(
    index: &'a ResourceIndex,
    id: &ResourceId,
    owner: &ResourceScope,
) -> Vec<&'a ResourceDecl> {
    let mut declarations: Vec<_> = index
        .variants(id)
        .into_iter()
        .filter(|declaration| &declaration.scope == owner)
        .collect();
    declarations.sort_by(|left, right| left.sort_key().cmp(&right.sort_key()));
    declarations
}

/// One answer's collected occurrences plus every fact that could have
/// shortened them.
struct Collected {
    locations: Vec<ResourceReferenceLocation>,
    refusals: Vec<ResourceRenameRefusal>,
    /// `(found, budget)` when the identity's use count exceeds
    /// [`ResourceLimits::max_references`]. Kept apart from `refusals` so the
    /// references answer states the truncation **once**: its own reason and the
    /// display truncation describe the same fact.
    budget: Option<(usize, usize)>,
}

/// The first reason the collected set is unprovable, budget included after the
/// structural refusals — the order every entry point reports.
fn first_refusal(collected: &Collected) -> Option<ResourceRenameRefusal> {
    collected.refusals.first().cloned().or_else(|| {
        collected
            .budget
            .map(|(found, budget)| ResourceRenameRefusal::BudgetTruncated { found, budget })
    })
}

/// Collect the identity's occurrences — its declarations in the owning scope
/// and every static use that resolves to it — and the completeness refusals
/// the frozen facts imply. Shared by the references answer and the rename
/// plan, so the two can never disagree about which occurrence belongs to the
/// identity or about what makes the set unprovable.
fn collect(
    memo: &mut VisibilityMemo<'_>,
    target: &RenameTarget,
    table: &OccurrenceTable,
    owner: &ResourceScope,
) -> Collected {
    let mut locations: Vec<ResourceReferenceLocation> = Vec::new();
    let mut refusals = Vec::new();

    if !table.table_complete {
        refusals.push(ResourceRenameRefusal::IncompleteTable);
    }
    if !memo.index.completeness().is_complete() {
        refusals.push(ResourceRenameRefusal::IncompleteIndex(
            memo.index.completeness().reasons().to_vec(),
        ));
    }
    if !table.unparsed.is_empty() {
        refusals.push(ResourceRenameRefusal::UnparsedDocuments(
            table.unparsed.clone(),
        ));
    }
    if !table.stale.is_empty() {
        refusals.push(ResourceRenameRefusal::StaleIndex(table.stale.clone()));
    }

    for declaration in owned_declarations(memo.index, &target.id, owner) {
        if declaration.name_range.is_empty() {
            // A declaration with no name text cannot be rewritten. Media and
            // profile declarations are refused by the kind rule before this
            // point, so an empty range here is a plan invariant — refused, not
            // silently dropped.
            refusals.push(ResourceRenameRefusal::UnmappableEdit {
                file: declaration.file.clone(),
                range: declaration.name_range,
            });
            continue;
        }
        locations.push(ResourceReferenceLocation {
            file: declaration.file.clone(),
            range: declaration.name_range,
            role: OccurrenceRole::Declaration,
            variant: declaration.variant.clone(),
            module: declaration.module().map(str::to_string),
        });
    }

    let mut uses = 0usize;
    let mut use_modules: BTreeMap<Option<String>, ()> = BTreeMap::new();
    use_modules.insert(target.caret_module.clone(), ());
    for occurrence in &table.references {
        if occurrence.id != target.id {
            continue;
        }
        use_modules.insert(occurrence.module.clone(), ());
        if !resolves_to_owner(memo, occurrence, owner) {
            continue;
        }
        uses += 1;
        match occurrence.name_range {
            Some(range) => locations.push(ResourceReferenceLocation {
                file: occurrence.file.clone(),
                range,
                role: occurrence.role,
                variant: None,
                module: occurrence.module.clone(),
            }),
            None => {
                // The literal names the identity, so a references answer lists
                // it widened; a rename cannot place an exact edit and refuses.
                locations.push(ResourceReferenceLocation {
                    file: occurrence.file.clone(),
                    range: occurrence.literal_range,
                    role: occurrence.role,
                    variant: None,
                    module: occurrence.module.clone(),
                });
                refusals.push(ResourceRenameRefusal::UnmappableEdit {
                    file: occurrence.file.clone(),
                    range: occurrence.literal_range,
                });
            }
        }
    }

    // Every module whose visibility the answer read must be complete, or the
    // resolution that included (or excluded) a use is unproven.
    for module in use_modules.keys() {
        let visibility = memo.of(module.as_deref());
        if !visibility.is_complete() {
            refusals.push(ResourceRenameRefusal::IncompleteVisibility(
                completeness_degraded(visibility.completeness()),
            ));
        }
    }

    // A dynamic call that could spell the identity: a use no static scan can
    // enumerate, and an edit no static scan can prove complete.
    for risk in &table.dynamic {
        if risk.could_spell(&target.id) {
            refusals.push(ResourceRenameRefusal::DynamicReference {
                file: risk.file.clone(),
                range: risk.range,
            });
        }
    }

    // The use budget bounds the answer; over it the list is partial, and the
    // answer says so once through `budget`.
    let budget = (uses > memo.limits.max_references).then_some((uses, memo.limits.max_references));

    Collected {
        locations,
        refusals,
        budget,
    }
}

/// Stable answer order: declarations keep the variant order `collect`
/// produced ([`ResourceDecl::sort_key`]'s `base`-first order), then the uses
/// are sorted by file and position. Re-sorting the declarations by file would
/// move a qualifier directory that sorts before `base` ahead of it.
fn sort_locations(locations: &mut [ResourceReferenceLocation]) {
    let first_use = locations
        .iter()
        .position(|location| location.role != OccurrenceRole::Declaration)
        .unwrap_or(locations.len());
    locations[first_use..].sort_by(|left, right| {
        left.file
            .cmp(&right.file)
            .then(left.range.start().cmp(&right.range.start()))
    });
}

/// The references answer for `target`: the declarations of the identity in
/// the owning scope (when `include_declaration`) plus every static use that
/// resolves to it, with an explicit completeness verdict.
///
/// References never refuse: a short table reports what it holds and says why
/// in `degraded`. An identity nothing visible declares answers an empty
/// location list with `owner: None`.
pub fn resource_references(
    index: &ResourceIndex,
    dependencies: &ResourceDependencies,
    limits: &ResourceLimits,
    target: &RenameTarget,
    table: &OccurrenceTable,
    include_declaration: bool,
) -> ResourceReferencesOutcome {
    let mut memo = VisibilityMemo::new(index, dependencies, limits);
    let Some(owner) = resolve_owner(&mut memo, target) else {
        // Nothing visible declares the identity: no declaration and, by the
        // resolution rule, no use belongs to it. The completeness facts still
        // apply — "nothing declares it" is only the whole truth over a
        // complete set.
        let collected = collect_without_owner(&memo, target, table);
        return ResourceReferencesOutcome {
            id: target.id.clone(),
            owner: None,
            locations: Vec::new(),
            is_complete: collected.refusals.is_empty(),
            degraded: collected
                .refusals
                .iter()
                .map(|refusal| refusal.reason(&target.id))
                .collect(),
        };
    };
    let collected = collect(&mut memo, target, table, &owner);
    let budget = collected.budget;
    let mut degraded: Vec<String> = collected
        .refusals
        .iter()
        .map(|refusal| refusal.reason(&target.id))
        .collect();
    if let Some((found, budget)) = budget {
        degraded.push(ResourceRenameRefusal::BudgetTruncated { found, budget }.reason(&target.id));
    }
    let mut is_complete = collected.refusals.is_empty() && budget.is_none();
    let mut locations = collected.locations;
    sort_locations(&mut locations);
    if !include_declaration {
        locations.retain(|location| location.role != OccurrenceRole::Declaration);
    }
    if locations.len() > limits.max_references {
        locations.truncate(limits.max_references);
        // The use-count reason above already states this budget when it fired;
        // the displayed list can also be truncated by declarations alone, and
        // only that case needs a reason of its own.
        if budget.is_none() {
            degraded.push(format!(
                "stopped at the {} reference budget",
                limits.max_references
            ));
        }
        is_complete = false;
    }
    ResourceReferencesOutcome {
        id: target.id.clone(),
        owner: Some(owner),
        locations,
        is_complete,
        degraded,
    }
}

/// The completeness facts of an answer whose identity nothing visible
/// declares: the table-level facts plus the caret module's own visibility and
/// the dynamic calls that could still spell the identity.
fn collect_without_owner(
    memo: &VisibilityMemo<'_>,
    target: &RenameTarget,
    table: &OccurrenceTable,
) -> Collected {
    let mut refusals = Vec::new();
    if !table.table_complete {
        refusals.push(ResourceRenameRefusal::IncompleteTable);
    }
    if !memo.index.completeness().is_complete() {
        refusals.push(ResourceRenameRefusal::IncompleteIndex(
            memo.index.completeness().reasons().to_vec(),
        ));
    }
    if !table.unparsed.is_empty() {
        refusals.push(ResourceRenameRefusal::UnparsedDocuments(
            table.unparsed.clone(),
        ));
    }
    if !table.stale.is_empty() {
        refusals.push(ResourceRenameRefusal::StaleIndex(table.stale.clone()));
    }
    let mut memo = VisibilityMemo {
        index: memo.index,
        dependencies: memo.dependencies,
        limits: memo.limits,
        by_module: BTreeMap::new(),
    };
    let caret = memo.of(target.caret_module.as_deref());
    if !caret.is_complete() {
        refusals.push(ResourceRenameRefusal::IncompleteVisibility(
            completeness_degraded(caret.completeness()),
        ));
    }
    for risk in &table.dynamic {
        if risk.could_spell(&target.id) {
            refusals.push(ResourceRenameRefusal::DynamicReference {
                file: risk.file.clone(),
                range: risk.range,
            });
        }
    }
    Collected {
        locations: Vec::new(),
        refusals,
        budget: None,
    }
}

/// The name-independent half of the rename decision, which is exactly what
/// `prepareRename` may advertise: whether a rename of `target` would be
/// answerable at all. `Ok(Some(owner))` means a rename can be planned;
/// `Err` is the refusal [`plan_resource_rename`] would report — including
/// [`ResourceRenameRefusal::Undeclared`] — so the two entry points cannot
/// disagree about whether a rename is answerable.
pub fn prepare_resource_rename(
    index: &ResourceIndex,
    dependencies: &ResourceDependencies,
    limits: &ResourceLimits,
    target: &RenameTarget,
    table: &OccurrenceTable,
) -> Result<Option<ResourceScope>, ResourceRenameRefusal> {
    if matches!(target.id.kind, ResourceKind::Media | ResourceKind::Profile) {
        return Err(ResourceRenameRefusal::UnsupportedKind(target.id.kind));
    }
    let mut memo = VisibilityMemo::new(index, dependencies, limits);
    let Some(owner) = resolve_owner(&mut memo, target) else {
        return Err(ResourceRenameRefusal::Undeclared);
    };
    let collected = collect(&mut memo, target, table, &owner);
    match first_refusal(&collected) {
        Some(refusal) => Err(refusal),
        None => Ok(Some(owner)),
    }
}

/// Plan the rename of `target` to `new_name`, or refuse with the first
/// reason the edit set is unprovable. A plan is **complete or absent**: every
/// declaration of the identity in the owning scope and every static use that
/// resolves to it, sorted by `(file, start)` and non-overlapping.
///
/// Renaming to the same name is a no-op plan with no edits — there is nothing
/// to rewrite and no conflict with itself — but it still passes the whole
/// completeness gate, so a client is never told "safe" over a short table.
pub fn plan_resource_rename(
    index: &ResourceIndex,
    dependencies: &ResourceDependencies,
    limits: &ResourceLimits,
    target: &RenameTarget,
    new_name: &str,
    table: &OccurrenceTable,
) -> Result<Option<ResourceRenamePlan>, ResourceRenameRefusal> {
    if matches!(target.id.kind, ResourceKind::Media | ResourceKind::Profile) {
        return Err(ResourceRenameRefusal::UnsupportedKind(target.id.kind));
    }
    if let Err(reason) = validate_resource_name(new_name) {
        return Err(ResourceRenameRefusal::InvalidName(reason));
    }
    let mut memo = VisibilityMemo::new(index, dependencies, limits);
    let Some(owner) = resolve_owner(&mut memo, target) else {
        return Err(ResourceRenameRefusal::Undeclared);
    };
    if new_name == target.id.name {
        let collected = collect(&mut memo, target, table, &owner);
        return match first_refusal(&collected) {
            Some(refusal) => Err(refusal),
            None => Ok(Some(ResourceRenamePlan {
                id: target.id.clone(),
                owner,
                edits: Vec::new(),
            })),
        };
    }
    // Conflict: the owning scope already declares the new name, so the edit
    // would merge two identities into one declaration set.
    let conflicting = ResourceId::new(target.id.kind, new_name);
    if let Some(existing) = owned_declarations(memo.index, &conflicting, &owner).first() {
        return Err(ResourceRenameRefusal::Conflict {
            file: existing.file.clone(),
            range: existing.name_range,
        });
    }
    let collected = collect(&mut memo, target, table, &owner);
    if let Some(refusal) = first_refusal(&collected) {
        return Err(refusal);
    }
    let mut edits: Vec<ResourceRenameEdit> = collected
        .locations
        .into_iter()
        .map(|location| ResourceRenameEdit {
            file: location.file,
            range: location.range,
            role: location.role,
        })
        .collect();
    edits.sort_by(|left, right| {
        left.file
            .cmp(&right.file)
            .then(left.range.start().cmp(&right.range.start()))
    });
    edits.dedup_by(|left, right| left.file == right.file && left.range == right.range);
    for pair in edits.windows(2) {
        if pair[0].file == pair[1].file && pair[0].range.end() > pair[1].range.start() {
            return Err(ResourceRenameRefusal::OverlappingEdits(
                pair[0].file.clone(),
            ));
        }
    }
    Ok(Some(ResourceRenamePlan {
        id: target.id.clone(),
        owner,
        edits,
    }))
}
