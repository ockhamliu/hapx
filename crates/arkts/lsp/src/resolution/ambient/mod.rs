//! The SDK's **ambient/global declaration surface**: which names the SDK's
//! ambient areas declare, and the file and name span that declares each
//! (`docs/arkts-lsp-design.md`, discovery half).
//!
//! # Declaration-driven, not filename-driven
//!
//! A page uses `Text`, `Column`, `Resource` or `ActionSheet` with no import, so
//! the loader has to find the declaration file for a *name*. The SDK's file
//! names do **not** determine that: measured against the real HarmonyOS 26.0.0
//! SDK (2026-09-26, `sdk_read_budget.rs::real_sdk_read_budget_measurements`),
//! the ambient areas hold 124 declaration files that declare 1878 distinct
//! top-level names, and only 59 of those names are reachable by lowercasing the
//! name and appending `.d.ts` — `ActionSheet` lives in
//! `component/action_sheet.d.ts`, `Alignment` and `FontWeight` in
//! `component/enums.d.ts`, `AppStorage` in
//! `component/common_ts_ets_api.d.ts`. A convention lookup therefore cannot
//! answer for 97% of the surface.
//!
//! [`AmbientNameIndex::scan`] reads the files [`SdkModel::ambient_files`]
//! already recorded — the ambient areas, one level deep, never `api/`'s module
//! declarations and never a recursive walk of the declaration tree — and
//! indexes the names they declare or re-export:
//!
//! * every declaration keyword form (`const`/`let`/`var`/`function`/`class`/
//!   `interface`/`namespace`/`module`/`type`/`enum`, with or without `declare`
//!   or `export` in front, so an exported `interface Resource` is a global
//!   exactly as the SDK's `api/global/` shape intends);
//! * the members of a top-level `declare global { ... }` block, which are
//!   globals too;
//! * **nested members**, as qualified names: a `declare namespace ohos {
//!   interface Want { ... } }` publishes `ohos` and `ohos.Want`, and a
//!   class/interface body publishes `Type.member` for its direct members plus
//!   — up to [`MAX_AMBIENT_HERITAGE_DEPTH`] edges — the members of the
//!   same-file `extends` bases;
//! * **re-exports**, followed with the module-level export table the analysis
//!   layer already lowers ([`crate::analysis::item_tree::ItemTree`], the same
//!   `ExportSource` table [`crate::analysis::module_graph::ModuleGraph`]'s
//!   re-export resolution walks): `export { X } from`, `export { X as Y }
//!   from`, `export type { X } from`, `export * from`, an import-forwarded
//!   `export { X }`, and a local alias `export { X as Y }`. A specifier is
//!   resolved with the shared relative ladder
//!   ([`crate::resolution::imports::RELATIVE_SUFFIXES`],
//!   [`crate::resolution::imports::INDEX_NAMES`]) against the recorded ambient
//!   candidate set, so a re-export can only ever land on a file the model
//!   already recorded as ambient. A `type`-modified row indexes its name exactly
//!   like an ordinary one: this index answers *which file declares a name*, not
//!   *which clause may be offered*, and the recorded declaration carries the
//!   spaces a consumer needs (`scan_ambient_text`'s own docs state the decision
//!   and pins it);
//! * **declaration merging**: two declarations of one name — in one file or in
//!   two — collapse to one *group* whose first site (first declaring file in
//!   sorted path order, first declaration in source order) is the canonical
//!   answer, and whose remaining sites are reachable through
//!   [`AmbientNameIndex::declarations_of`];
//! * `.d.ts` and `.d.ets` alike, because ownership is
//!   [`SdkModel::ambient_files`]'s decision and not re-spelled here.
//!
//! Two things the scan deliberately does **not** do: it does not recurse below
//! the three ambient areas, and it does not resolve a `namespace`-relative
//! heritage base declared in another file (the member set it publishes is the
//! direct members plus same-file `extends` bases).
//!
//! # Explicit completeness
//!
//! The scan is bounded and reports exactly what it observed
//! ([`AmbientDiscovery`]): how many ambient files were candidates, how many
//! were read, which were unreadable, which areas could not be listed at all,
//! whether the file budget cut the scan short, and whether a re-export walk, the
//! declaration budget or the same-file heritage expansion tripped a bound. A
//! name that is not in the index is therefore **positively absent** only when
//! [`AmbientDiscovery::is_complete`] holds; otherwise it is merely unknown, and
//! the consumers of the plan ([`crate::resolution::bootstrap`], the loader's
//! report) carry that distinction rather than turning it into a silent "not
//! found".
//!
//! The local-name scan is lexical on purpose, like the project-side candidate
//! scan: it runs the crate's lexer, so strings, comments, template text and
//! regex bodies contribute no name. The **re-export table** is not re-derived:
//! it is [`ItemTree::lower`]'s, the shared lowering the module graph reads.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::text::TextRange;

mod heritage;
pub mod model;
mod reexport;
mod scan;

pub use model::{
    AmbientDeclaration, AmbientDiscovery, MAX_AMBIENT_DECLARATIONS, MAX_AMBIENT_HERITAGE_DEPTH,
    MAX_AMBIENT_HERITAGE_REFERENCES, MAX_AMBIENT_REEXPORT_FRAMES, MAX_AMBIENT_REEXPORT_PASSES,
    MAX_AMBIENT_SCAN_FILES, MAX_AMBIENT_TYPE_REFERENCES,
};
pub use scan::{declared_ambient_names, has_global_augmentation};

/// Which file declares each ambient/global name, plus how completely the
/// surface was observed.
///
/// Deterministic by construction: files are visited in the order the caller
/// recorded them ([`SdkModel::ambient_files`] already sorts), a name's first
/// declaring file wins (`get` answers the group's first site), and the map is
/// keyed by name so iteration is sorted too. Pure data: the scan reads a view
/// once at model-build time, and every later reader — the bootstrap plan, the
/// query-side ambient index — is IO-free.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmbientNameIndex {
    /// Declared name -> every declaration site of its merged group, in
    /// deterministic order. The first site is the canonical answer.
    declarations: BTreeMap<String, Vec<(PathBuf, TextRange)>>,
    /// Per declaring file, the `extends` base names it writes, in source order
    /// and deduplicated. The bootstrap plan's heritage closure reads it to
    /// publish a declaration whose base is declared in another ambient file,
    /// and the plan stays IO-free while doing so.
    heritage: BTreeMap<PathBuf, Vec<String>>,
    /// Per declaring file, the type names it writes that this index records as
    /// **`type` aliases**, in source order and deduplicated. The bootstrap
    /// plan's alias closure reads it to publish the file an alias is declared
    /// in, exactly as [`heritage`](Self::heritage) serves the `extends`
    /// closure.
    aliases: BTreeMap<PathBuf, Vec<String>>,
    discovery: AmbientDiscovery,
}

impl AmbientNameIndex {
    /// The empty index with an explicitly empty (and therefore complete)
    /// observation: a model with no SDK has no ambient names, and "this name is
    /// not ambient" is a complete answer there.
    pub fn empty() -> AmbientNameIndex {
        AmbientNameIndex::default()
    }

    /// The canonical declaration of `name`: the first declaring file in the
    /// scan order and the first declaration in source order, with the span of
    /// its name token.
    pub fn get(&self, name: &str) -> Option<(&Path, TextRange)> {
        self.declarations
            .get(name)
            .and_then(|sites| sites.first())
            .map(|(path, range)| (path.as_path(), *range))
    }

    /// Every declaration site of the merged group `name`, in deterministic
    /// order (the first site is [`get`](Self::get)'s answer). Empty when the
    /// surface declares no such name.
    ///
    /// This is the declaration-merging half of the index: an
    /// interface+interface, namespace+namespace, class+interface or
    /// namespace+function pair keeps **both** declarations here instead of one
    /// silently winning, so a consumer that needs the whole group (rather than
    /// the canonical site) can read it.
    pub fn declarations_of(&self, name: &str) -> &[(PathBuf, TextRange)] {
        self.declarations
            .get(name)
            .map_or(&[], |sites| sites.as_slice())
    }

    /// Every declared name, sorted.
    pub fn names(&self) -> Vec<String> {
        self.iter_names().map(str::to_owned).collect()
    }

    /// Declared names in lexical order, borrowed from this immutable index.
    pub fn iter_names(&self) -> impl Iterator<Item = &str> {
        self.declarations.keys().map(String::as_str)
    }

    /// The `extends` base names `path` writes, in source order and
    /// deduplicated. Empty for a file that declares no container with a base —
    /// including a file this index did not scan.
    pub fn heritage_of(&self, path: &Path) -> &[String] {
        self.heritage
            .get(path)
            .map_or(&[], |names| names.as_slice())
    }

    /// The `type` aliases `path` writes — the type-name candidates its
    /// declarations name, filtered to the names this index records as `type`
    /// declarations — in source order and deduplicated. Empty for a file that
    /// names no alias, including a file this index did not scan.
    ///
    /// This is the **alias** half of the same declaration-dependency question
    /// [`heritage_of`](Self::heritage_of) answers for `extends`: a `type` alias
    /// is transparent, so the file that aliases a type needs the file that
    /// declares it exactly as a derived class needs its base's file.
    pub fn alias_of(&self, path: &Path) -> &[String] {
        self.aliases.get(path).map_or(&[], |names| names.as_slice())
    }

    /// How completely the surface was observed.
    pub fn discovery(&self) -> &AmbientDiscovery {
        &self.discovery
    }

    /// [`AmbientDiscovery::is_complete`] for this index.
    pub fn is_complete(&self) -> bool {
        self.discovery.is_complete()
    }

    pub fn len(&self) -> usize {
        self.declarations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }
}
