//! The shared candidate pass: filter, rank and deduplicate catalog exports.
//!
//! Both named-clause completion and unbound-name auto-import read this one
//! function, so the two can never disagree about which names a module offers,
//! which specifier an edit would spell, or how two same-named candidates from
//! different modules are told apart. What differs between the two features is
//! the [`CandidateQuery`] they pass and the LSP projection they apply.

use std::cmp::Ordering;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::catalog::{
    CatalogExport, CatalogModule, DeclarationSite, ImportCatalog, ImportForm, ModuleIdentity,
    ModuleTier,
};
use crate::analysis::item_tree::SymbolSpaces;
use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::symbol::Namespace;
use crate::syntax::ast::ItemKind;
use crate::text::TextRange;

/// The stable per-request rank of a candidate's module (plan §6, extended with
/// the two tiers that depend on the requesting file).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ImportTier {
    /// A module the caret's file already imports through one of its own
    /// import specifiers: the smallest change to the working set.
    Direct,
    /// A module in the caret file's own directory.
    SameDirectory,
    /// Another workspace module.
    Project,
    /// An installed `oh_modules` package entry.
    Package,
    /// An installed package implementation file, after its public entry.
    PackageInternal,
    /// An SDK kit barrel.
    SdkKit,
    /// An SDK `@ohos.*`/`@arkts.*` declaration.
    SdkOhos,
}

impl ImportTier {
    /// The tiers in the order a candidate list ranks them: the enum's own
    /// declaration order, [`Direct`](Self::Direct) first.
    pub const ORDER: [ImportTier; 7] = [
        ImportTier::Direct,
        ImportTier::SameDirectory,
        ImportTier::Project,
        ImportTier::Package,
        ImportTier::PackageInternal,
        ImportTier::SdkKit,
        ImportTier::SdkOhos,
    ];

    /// The tier's fixed position in [`ORDER`](Self::ORDER). Spelled out rather
    /// than cast from the discriminant so reordering the enum cannot silently
    /// reorder the client's `sortText`.
    pub const fn rank(self) -> u8 {
        match self {
            ImportTier::Direct => 0,
            ImportTier::SameDirectory => 1,
            ImportTier::Project => 2,
            ImportTier::Package => 3,
            ImportTier::PackageInternal => 4,
            ImportTier::SdkKit => 5,
            ImportTier::SdkOhos => 6,
        }
    }

    /// The tier of a catalog module as seen from `from`, given the targets
    /// `from` already imports (`direct`).
    ///
    /// A module the caret's own file already imports is [`Direct`] whatever its
    /// physical tier: the smallest edit reuses the working set the file already
    /// carries. `direct: None` is the module's **physical** tier, which the
    /// cross-public-tier collapse compares — publicness is a property of the
    /// module, not of the requesting file's preference.
    ///
    /// [`Direct`]: ImportTier::Direct
    fn of(
        module_tier: ModuleTier,
        from: &LoadedModule,
        target: &Path,
        direct: Option<&HashSet<PathBuf>>,
        package_internal: bool,
    ) -> ImportTier {
        if direct.is_some_and(|direct| direct.contains(target)) {
            return ImportTier::Direct;
        }
        match module_tier {
            ModuleTier::Package => ImportTier::Package,
            ModuleTier::SdkKit => ImportTier::SdkKit,
            ModuleTier::SdkOhos => ImportTier::SdkOhos,
            ModuleTier::Project if package_internal => ImportTier::PackageInternal,
            ModuleTier::Project => match (target.parent(), from.path.parent()) {
                (Some(target_dir), Some(from_dir)) if target_dir == from_dir => {
                    ImportTier::SameDirectory
                }
                _ => ImportTier::Project,
            },
        }
    }
}

/// One candidate name as it would be inserted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportCandidate {
    /// The name the import clause pulls.
    pub exported_name: String,
    /// The name inserted at the caret (the exported name unless an alias is
    /// chosen, which the edit planner decides when the local name collides).
    pub local_name: String,
    /// The declaration's kind at its declaring site.
    pub kind: ItemKind,
    /// The spaces the declaration occupies.
    pub spaces: SymbolSpaces,
    /// The clause form the edit uses.
    pub form: ImportForm,
    /// The declaration's short signature, when it has one.
    pub signature: Option<String>,
    /// The module this candidate comes from.
    pub module: ModuleIdentity,
    /// The module's target file.
    pub target: PathBuf,
    /// The verified specifier an import would spell.
    pub specifier: String,
    /// The per-request tier, for stable ordering.
    pub tier: ImportTier,
    /// The declaration the name finally resolves to.
    pub declaration: super::catalog::DeclarationSite,
}

impl ImportCandidate {
    /// The deduplication identity (plan §6): two candidates that agree on all
    /// four fields are the same offer; two that differ in any of them are
    /// different offers and both must survive, however equal their labels are.
    pub fn identity(&self) -> (ModuleIdentity, String, ImportForm, String) {
        (
            self.module.clone(),
            self.exported_name.clone(),
            self.form,
            self.local_name.clone(),
        )
    }

    /// The `detail` string a projected item shows: the declaration's signature
    /// when it has one, the source module otherwise.
    pub fn detail(&self) -> String {
        match &self.signature {
            Some(signature) => signature.clone(),
            None => format!("from '{}'", self.specifier),
        }
    }
}

/// The clause forms a query admits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormFilter {
    /// Every form (auto-import: a name is a name).
    Any,
    /// Only named forms (`{ … }` members: a default is not a brace member).
    Named,
    /// Only the forms a type-only clause admits.
    TypeOnly,
}

/// The declared visibility a direct-candidate query is filtered by (issue
///
/// The candidate channel is the one the reference does not expose
/// (`standardIndex` auto-import is Unverified), so 's acceptance decides:
/// a package is offerable exactly when the importing configuration **declares**
/// it. The installed set is deliberately not the filter — it includes every
/// project-root install for every module.
#[derive(Debug, Clone, Copy)]
pub struct CandidateVisibility<'a> {
    /// The declared package names of the importing module (or, inside an
    /// installed package, that package's own declared context).
    pub names: &'a BTreeSet<String>,
}

impl CandidateVisibility<'_> {
    /// Whether `module`'s exports may be offered. One rule: an SDK candidate
    /// is always importable; a workspace source file keeps its visibility;
    /// package entries and external implementation files require the declared
    /// name. Installation selection is proved by the shared specifier resolver
    /// against current frozen inputs, not by a possibly older dependency plan.
    fn allows(
        &self,
        module: &CatalogModule,
        package_owner: Option<&hapx_project::package::PackageEntityId>,
    ) -> bool {
        match &module.identity {
            ModuleIdentity::Package(name) => self.names.contains(name.as_str()),
            ModuleIdentity::File(_) => {
                package_owner.is_none_or(|owner| self.names.contains(owner.name.as_str()))
            }
            ModuleIdentity::Sdk(_) => true,
        }
    }
}

/// One candidate query.
pub struct CandidateQuery<'a> {
    /// The prefix under the caret. An empty prefix matches every name.
    pub prefix: &'a str,
    /// The symbol space the caret is in; `None` admits both (a named clause's
    /// members may be used as a value or as a type, and the clause itself
    /// decides which).
    pub namespace: Option<Namespace>,
    /// Names not offered: the caret's bound names, or the names the clause
    /// already imports (however aliased).
    pub exclude: &'a HashSet<String>,
    /// Restrict the search to these module targets (named-clause completion
    /// names exactly one: the resolved specifier's target).
    pub targets: Option<&'a [PathBuf]>,
    /// The clause forms admitted.
    pub forms: FormFilter,
    /// Upper bound on returned candidates. Reaching it is a
    /// [`CoverageGap::ResultCapReached`](super::catalog::CoverageGap::ResultCapReached).
    pub cap: usize,
    /// The declared visibility to filter direct candidates by;
    /// `None` keeps the historical installed-set answer for a file with no
    /// declared context.
    pub visibility: Option<CandidateVisibility<'a>>,
}

/// The answer plus whether it is the whole one, and every hole that made it
/// incomplete.
#[derive(Debug)]
pub struct CandidateOutcome<T> {
    pub items: Vec<T>,
    pub complete: bool,
    pub gaps: Vec<super::catalog::CoverageGap>,
}

/// Select the candidates `query` asks for, in the stable rank order.
///
/// The result is the **top `query.cap` of the whole candidate set** after
/// ranking, identity deduplication and the cross-public-tier collapse — never a
/// prefix of the catalog's own traversal order, which would let a late exact
/// match or an already-imported module be squeezed out by earlier fuzzy
/// candidates.
///
/// The walk is still bounded: it visits the tiers in ascending order and keeps
/// at most `remaining` survivors per tier in a heap, so the retained result is
/// `O(cap)` and the collapse keys of the retained survivors are `O(cap)` too.
/// Nothing collects every candidate. Exactly `cap` survivors is the whole
/// answer; only a real `(cap + 1)`-th survivor makes it incomplete.
pub fn select_candidates(
    catalog: &ImportCatalog,
    graph: &ModuleGraph<'_>,
    from: &LoadedModule,
    query: &CandidateQuery<'_>,
) -> CandidateOutcome<ImportCandidate> {
    if graph.cancelled() {
        return cancelled_candidates();
    }
    let mut complete = catalog.is_complete();
    let mut gaps: Vec<super::catalog::CoverageGap> = catalog.coverage().gaps.clone();
    let Some(direct) = directly_imported(graph, from) else {
        return cancelled_candidates();
    };
    let from_owner = graph.package_owner(&from.path);
    let mut seen: HashSet<(ModuleIdentity, String, ImportForm, String)> = HashSet::new();
    // The collapse class of the representative already offered for each
    // declaration key: the **physical** tier a lower-tier module presented it
    // at. A candidate whose key is claimed at a *different* class is the same
    // declaration reached through a module of another publicness, so it is
    // dropped; one claimed at the *same* class is a distinct offer (and, for a
    // different requesting-file preference such as [`ImportTier::Direct`],
    // still a distinct module the user can import from). Only retained
    // survivors' keys are held, so the map is `O(cap)`.
    let mut claimed: HashMap<CollapseKey, ClaimedCandidate> = HashMap::new();
    let mut selected: Vec<ImportCandidate> = Vec::new();
    // A stable tiebreak that reproduces the catalog's own deterministic order
    // (tier, identity, target; exports in export-table order) for two
    // candidates equal on every rank key.
    let mut sequence = 0usize;
    // Whether a real `(cap + 1)`-th survivor was dropped — the one fact that
    // makes the answer incomplete.
    let mut overflow = false;

    // Tiers ascending: every candidate of a lower tier ranks before every
    // candidate of a higher one, so a tier's survivors are final once the
    // strictly lower tiers are. That is what lets the cap apply to the
    // **collapsed** order while retaining only `O(cap)` candidates.
    'tiers: for tier in ImportTier::ORDER {
        let remaining = query.cap.saturating_sub(selected.len());
        // The best `remaining` survivors of this tier, worst at the top.
        let mut best: BinaryHeap<RankedCandidate> = BinaryHeap::new();
        for module in catalog.modules() {
            if graph.cancelled() {
                return cancelled_candidates();
            }
            if let Some(targets) = query.targets
                && !targets.contains(&module.target)
            {
                continue;
            }
            // Only project files can move to the internal-package tier. Skip
            // impossible tiers before consulting package ownership.
            let preliminary =
                ImportTier::of(module.tier, from, &module.target, Some(&direct), false);
            if preliminary != tier
                && !(module.tier == ModuleTier::Project
                    && tier == ImportTier::PackageInternal
                    && preliminary != ImportTier::Direct)
            {
                continue;
            }
            let owner = (module.tier == ModuleTier::Project)
                .then(|| graph.package_owner(&module.target))
                .flatten();
            let package_internal = owner.is_some() && owner != from_owner;
            if ImportTier::of(
                module.tier,
                from,
                &module.target,
                Some(&direct),
                package_internal,
            ) != tier
            {
                continue;
            }
            if let Some(visibility) = &query.visibility
                && !visibility.allows(module, owner.filter(|_| package_internal))
            {
                continue;
            }
            // The module's own publicness, which the collapse compares: the
            // requesting file's Direct preference is a rank, not a publicness.
            let publicness =
                ImportTier::of(module.tier, from, &module.target, None, package_internal);
            let mut specifier = None;
            for export in &module.exports {
                if graph.cancelled() {
                    return cancelled_candidates();
                }
                if !admits(export, query) {
                    continue;
                }
                if query.exclude.contains(&export.local_name)
                    || query.exclude.contains(&export.exported_name)
                {
                    continue;
                }
                let Some(quality) = match_tier(&export.local_name, query.prefix) else {
                    continue;
                };
                // Once a genuine overflow is known, a candidate whose best
                // possible spelling ranks below the retained heap cannot
                // affect either the answer or its completeness. Avoid a
                // resolver round trip for those discarded workspace modules.
                if overflow
                    && best.len() == remaining
                    && let Some(worst) = best.peek()
                    && (quality > worst.quality
                        || quality == worst.quality
                            && !package_internal
                            && module
                                .candidate_specifiers(from)
                                .iter()
                                .all(|spelling| spelling > &worst.candidate.specifier))
                {
                    continue;
                }
                let Some(specifier) = specifier
                    .get_or_insert_with(|| catalog.specifier_for(graph, from, module))
                    .clone()
                else {
                    continue;
                };
                let candidate = ImportCandidate {
                    exported_name: export.exported_name.clone(),
                    local_name: export.local_name.clone(),
                    kind: export.kind,
                    spaces: export.spaces,
                    form: export.form,
                    signature: export.signature.clone(),
                    module: module.identity.clone(),
                    target: module.target.clone(),
                    specifier,
                    tier,
                    declaration: export.declaration.clone(),
                };
                if !seen.insert(candidate.identity()) {
                    continue;
                }
                let sdk_tier = match module.tier {
                    ModuleTier::SdkKit | ModuleTier::SdkOhos => {
                        Some(match module.entry_specifier.as_deref() {
                            Some(specifier) if specifier.starts_with("@kit.") => ModuleTier::SdkKit,
                            Some(specifier)
                                if specifier.starts_with("@ohos.")
                                    || specifier.starts_with("@arkts.") =>
                            {
                                ModuleTier::SdkOhos
                            }
                            _ => module.tier,
                        })
                    }
                    ModuleTier::Project | ModuleTier::Package => None,
                };
                if claimed.get(&collapse_key(&candidate)).is_some_and(|claim| {
                    claim.publicness != publicness
                        || claim.sdk_tier.is_some()
                            && sdk_tier.is_some()
                            && claim.sdk_tier != sdk_tier
                }) {
                    // A module of another publicness already offers this
                    // declaration. Public package entries precede external
                    // implementation files; an already imported module keeps
                    // the Direct preference. This duplicate adds no offer.
                    continue;
                }
                sequence += 1;
                best.push(RankedCandidate {
                    quality,
                    sequence,
                    publicness,
                    sdk_tier,
                    candidate,
                });
                if best.len() > remaining {
                    // One survivor too many: drop the worst of the retained set
                    // and remember that a real final candidate was lost.
                    best.pop();
                    overflow = true;
                }
            }
        }
        // `into_sorted_vec` is ascending by the rank key: this tier's best
        // survivors, in the order the whole list ranks them.
        for ranked in best.into_sorted_vec() {
            claimed
                .entry(collapse_key(&ranked.candidate))
                .or_insert(ClaimedCandidate {
                    publicness: ranked.publicness,
                    sdk_tier: ranked.sdk_tier,
                });
            selected.push(ranked.candidate);
        }
        if overflow {
            // The cap is full and the first dropped survivor is real; every
            // candidate of a later tier ranks after it.
            break 'tiers;
        }
    }

    if overflow {
        complete = false;
        gaps.push(super::catalog::CoverageGap::ResultCapReached);
    }
    gaps.sort_by_key(|gap| format!("{gap:?}"));
    gaps.dedup();
    CandidateOutcome {
        items: selected,
        complete,
        gaps,
    }
}

// A cancelled query publishes no partial ranking. The immutable catalog and
// other consumers remain usable; the request pool owns the cancellation reply.
fn cancelled_candidates() -> CandidateOutcome<ImportCandidate> {
    CandidateOutcome {
        items: Vec::new(),
        complete: false,
        gaps: vec![super::catalog::CoverageGap::QueryCancelled],
    }
}

/// The cross-public-tier collapse key: the fields that make two candidates the
/// same declaration offer, independent of the module that reaches it. Two
/// candidates equal on this key at **different publicness** are one offer; two
/// at the **same publicness** are distinct offers and both survive, however
/// equal their labels are.
type CollapseKey = (String, ImportForm, String, DeclarationSite);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClaimedCandidate {
    publicness: ImportTier,
    sdk_tier: Option<ModuleTier>,
}

/// The [`CollapseKey`] of one candidate.
fn collapse_key(candidate: &ImportCandidate) -> CollapseKey {
    (
        candidate.exported_name.clone(),
        candidate.form,
        candidate.local_name.clone(),
        candidate.declaration.clone(),
    )
}

/// One tier's survivor as the bounded selection ranks it: the match quality,
/// then the specifier, then the local name, then the order the catalog presents
/// it in.
///
/// The heap is a max-heap, so its top is the **worst** retained survivor and
/// `pop` drops exactly the one the cap pushes out. `into_sorted_vec` yields the
/// survivors best-first, the order the whole list ranks them.
struct RankedCandidate {
    quality: u8,
    sequence: usize,
    /// The module's physical publicness, the identity the cross-public-tier
    /// collapse compares (never the requesting file's Direct preference).
    publicness: ImportTier,
    sdk_tier: Option<ModuleTier>,
    candidate: ImportCandidate,
}

impl Ord for RankedCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.quality
            .cmp(&other.quality)
            .then_with(|| self.candidate.specifier.cmp(&other.candidate.specifier))
            .then_with(|| self.candidate.local_name.cmp(&other.candidate.local_name))
            .then_with(|| self.sequence.cmp(&other.sequence))
    }
}

impl PartialOrd for RankedCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for RankedCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for RankedCandidate {}

/// The targets the caret's file already imports, by resolved target path.
///
/// A module here ranks at [`ImportTier::Direct`] whatever its physical tier:
/// the user's own working set is the smallest change an edit can make. The
/// resolution is the same read-free ladder every specifier goes through, so
/// this is neither a path-string guess nor a provider read. `None` means the
/// request was cancelled, not that the direct-import set was empty.
fn directly_imported(graph: &ModuleGraph<'_>, from: &LoadedModule) -> Option<HashSet<PathBuf>> {
    let mut targets = HashSet::new();
    for import in &from.tree.imports {
        if graph.cancelled() {
            return None;
        }
        let Some(target) =
            graph.resolve_specifier(from, &import.specifier, TextRange::empty(0u32.into()))
        else {
            continue;
        };
        targets.insert(crate::base_db::path_key(&target));
    }
    if graph.cancelled() {
        None
    } else {
        Some(targets)
    }
}

/// Whether `export` is admissible under the query's form and namespace filters.
fn admits(export: &CatalogExport, query: &CandidateQuery<'_>) -> bool {
    match query.forms {
        FormFilter::Any => {}
        FormFilter::Named => {
            if !matches!(export.form, ImportForm::Named | ImportForm::TypeOnlyNamed) {
                return false;
            }
        }
        FormFilter::TypeOnly => {
            if !export.form.is_type_only() {
                return false;
            }
        }
    }
    // The symbol space the caret occupies filters the candidates: a type
    // position admits only declarations with a type meaning (`let x: C` cannot
    // name a `const`), and a value position only declarations with a value
    // meaning. Which space a declaration occupies is read off the declaration
    // ([`SymbolSpaces`]), never guessed from its spelling.
    match query.namespace {
        None => {}
        Some(Namespace::Type) if !export.spaces.contains(SymbolSpaces::TYPE) => return false,
        Some(Namespace::Value) if !export.spaces.contains(SymbolSpaces::VALUE) => return false,
        Some(_) => {}
    }
    if export.form.is_type_only() && !export.spaces.contains(SymbolSpaces::TYPE) {
        return false;
    }
    true
}

/// The match tier of `name` for `prefix`: 0 case-insensitive prefix, 1
/// contiguous substring, 2 scattered subsequence; `None` when `name` does not
/// match at all. An empty prefix matches everything at tier 0.
pub(crate) fn match_tier(name: &str, prefix: &str) -> Option<u8> {
    if prefix.is_empty() {
        return Some(0);
    }
    // The overwhelmingly common completion prefix is ASCII. Comparing bytes
    // avoids allocating two folded strings for every catalog export.
    if name.is_ascii() && prefix.is_ascii() {
        let name = name.as_bytes();
        let prefix = prefix.as_bytes();
        if name
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return Some(0);
        }
        if name
            .windows(prefix.len())
            .any(|part| part.eq_ignore_ascii_case(prefix))
        {
            return Some(1);
        }
        let mut remaining = name.iter();
        return prefix
            .iter()
            .all(|wanted| remaining.any(|c| c.eq_ignore_ascii_case(wanted)))
            .then_some(2);
    }
    let name = name.to_lowercase();
    let prefix = prefix.to_lowercase();
    if name.starts_with(&prefix) {
        return Some(0);
    }
    if name.contains(&prefix) {
        return Some(1);
    }
    is_subsequence(&prefix, &name).then_some(2)
}

/// Whether every character of `needle` appears in `haystack` in order.
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|wanted| chars.any(|c| c == wanted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_selection_stops_without_poisoning_a_shared_catalog() {
        use std::sync::Arc;

        use crate::analysis::host::AnalysisHost;
        use crate::cancel::CancelToken;
        use crate::project::model::{ModuleModel, ProjectModel};
        use crate::resolution::sdk::SdkModel;
        use crate::text::Document;

        #[cfg(unix)]
        let (root_text, uri_prefix) = ("/candidate-cancel", "file:///candidate-cancel/");
        #[cfg(windows)]
        let (root_text, uri_prefix) = (r"C:\candidate-cancel", "file:///C:/candidate-cancel/");
        let root = PathBuf::from(root_text);
        let mut project = ProjectModel::detached(&root);
        project.modules.push(ModuleModel {
            name: "entry".into(),
            root: root.clone(),
            source_root: root,
            language: crate::text::LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        });
        let mut host = AnalysisHost::new(Arc::new(project), Arc::new(SdkModel::empty()));
        let uri = format!("{uri_prefix}main.ets");
        let imports = (0..128)
            .map(|index| {
                format!(
                    "import {{ Candidate{}_0 as alias{index} }} from './module{}';\n",
                    index % 8,
                    index % 8
                )
            })
            .collect::<String>();
        host.open(Document::new(&uri, 1, format!("{imports}const here = 1;")));
        let mut expected = BTreeSet::new();
        for module in 0..8 {
            let mut text = String::new();
            for export in 0..32 {
                let name = format!("Candidate{module}_{export}");
                text.push_str(&format!("export const {name} = {export};\n"));
                expected.insert(name);
            }
            host.open(Document::new(
                format!("{uri_prefix}module{module}.ets"),
                1,
                text,
            ));
        }
        let snapshot = host.snapshot();
        let catalog = snapshot.import_catalog();
        let graph = ModuleGraph::new(&snapshot);
        let main = graph.load_uri(&uri).unwrap();
        assert_eq!(main.tree.imports.len(), 128);
        let excluded = HashSet::new();
        let query = CandidateQuery {
            prefix: "Candidate",
            namespace: Some(Namespace::Value),
            exclude: &excluded,
            targets: None,
            forms: FormFilter::Any,
            cap: 512,
            visibility: None,
        };
        let names = |outcome: CandidateOutcome<ImportCandidate>| {
            outcome
                .items
                .into_iter()
                .map(|item| item.local_name)
                .collect::<Vec<_>>()
        };
        let baseline = names(select_candidates(&catalog, &graph, &main, &query));
        assert_eq!(baseline.len(), expected.len());
        assert_eq!(baseline.iter().cloned().collect::<BTreeSet<_>>(), expected);
        let reads = snapshot.provider_reads();
        let warm_imports = |graph: &ModuleGraph<'_>| {
            for import in &main.tree.imports {
                assert!(
                    graph
                        .resolve_specifier(&main, &import.specifier, TextRange::empty(0u32.into()))
                        .is_some()
                );
            }
        };
        let import_token = CancelToken::after(4);
        let import_snapshot = snapshot.clone().with_cancellation(import_token.clone());
        let import_graph = ModuleGraph::new(&import_snapshot);
        warm_imports(&import_graph);
        assert_eq!(import_token.reads(), 0);
        assert!(
            directly_imported(&import_graph, &main).is_none(),
            "direct imports must stop before scanning the whole warm set"
        );
        assert_eq!(import_token.reads(), 4);
        for checkpoint in [1, 4, 16, 64, 150, 210] {
            let token = CancelToken::after(checkpoint);
            let cancelled = snapshot.clone().with_cancellation(token.clone());
            let cancelled_graph = ModuleGraph::new(&cancelled);
            warm_imports(&cancelled_graph);
            assert_eq!(
                token.reads(),
                0,
                "resolution is warm before the selection checkpoints"
            );
            let outcome = select_candidates(&catalog, &cancelled_graph, &main, &query);
            assert!(
                outcome.items.is_empty(),
                "a cancelled ranking is not a usable page"
            );
            assert!(!outcome.complete);
            assert_eq!(
                outcome.gaps,
                vec![super::super::catalog::CoverageGap::QueryCancelled]
            );
            assert!(
                token.reads() <= checkpoint + 4,
                "the selection must stop at the next safe boundary"
            );
            let next_graph = ModuleGraph::new(&snapshot);
            assert_eq!(
                names(select_candidates(&catalog, &next_graph, &main, &query)),
                baseline,
                "another consumer of the same catalog is not cancelled"
            );
        }
        assert_eq!(snapshot.provider_reads(), reads);
        assert_eq!(snapshot.import_catalog_builds(), 1);
    }

    #[test]
    fn ascii_fast_path_preserves_the_unicode_folding_oracle() {
        for name in [
            "",
            "NavPathStack",
            "image",
            "IMAGE",
            "c_a_p",
            "Éclair",
            "你好World",
        ] {
            for prefix in [
                "",
                "N",
                "nav",
                "PATH",
                "PS",
                "cap",
                "I",
                "é",
                "你",
                "missing-long-prefix",
            ] {
                let folded_name = name.to_lowercase();
                let folded_prefix = prefix.to_lowercase();
                let expected = if folded_name.starts_with(&folded_prefix) {
                    Some(0)
                } else if folded_name.contains(&folded_prefix) {
                    Some(1)
                } else {
                    is_subsequence(&folded_prefix, &folded_name).then_some(2)
                };
                assert_eq!(match_tier(name, prefix), expected, "{name:?} / {prefix:?}");
            }
        }
    }

    #[test]
    fn match_tiers_order_prefix_before_substring_before_subsequence() {
        assert_eq!(match_tier("helper", "hel"), Some(0));
        assert_eq!(match_tier("myhelper", "hel"), Some(1));
        assert_eq!(match_tier("h_x_l", "hl"), Some(2));
        assert!(match_tier("helper", "zzz").is_none());
        assert_eq!(match_tier("anything", ""), Some(0));
    }

    #[test]
    fn value_and_type_spaces_filter_rather_than_guess() {
        let interface = CatalogExport {
            exported_name: "Card".to_string(),
            local_name: "Card".to_string(),
            kind: ItemKind::Interface,
            spaces: SymbolSpaces::TYPE,
            form: ImportForm::Named,
            signature: None,
            declaration: super::super::catalog::DeclarationSite {
                path: PathBuf::from("/p/card.ets"),
                name_range: crate::text::TextRange::empty(0u32.into()),
            },
        };
        let constant = CatalogExport {
            spaces: SymbolSpaces::VALUE,
            ..interface.clone()
        };
        let exclude = HashSet::new();
        let query = |namespace| CandidateQuery {
            prefix: "",
            namespace: Some(namespace),
            exclude: &exclude,
            targets: None,
            forms: FormFilter::Any,
            cap: 16,
            visibility: None,
        };
        assert!(admits(&interface, &query(Namespace::Type)));
        assert!(!admits(&interface, &query(Namespace::Value)));
        assert!(admits(&constant, &query(Namespace::Value)));
        assert!(!admits(&constant, &query(Namespace::Type)));
    }
}
