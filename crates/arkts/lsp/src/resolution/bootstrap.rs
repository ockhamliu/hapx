//! The bounded SDK ambient/prelude bootstrap (`docs/arkts-lsp-design.md`
//! Ambient 与标准库, **loader side**).
//!
//! ArkTS standard-library names like `Text`, `Column` or `Resource` are ambient
//! globals: a page uses them with no import, so nothing in the project's import
//! closure names their declaration files. The loader closes that gap by
//! publishing a **name-driven, bounded** batch of SDK declarations into the
//! frozen input table, from which the query-side ambient scope
//! (`docs/arkts-lsp-design.md`) resolves them without any provider read.
//!
//! # The plan is a lookup, not a convention
//!
//! [`SdkBootstrapPlan::from_names`] performs **no IO** and re-spells **no**
//! layout: it asks [`SdkModel::ambient_index`] — the model's declaration-driven
//! name index, built once while the model was built (`resolution::ambient`) —
//! which file declares each requested name. A name therefore resolves wherever
//! its declaration actually lives:
//!
//! * a file whose name has nothing to do with the symbol
//!   (`ActionSheet` in `component/action_sheet.d.ts`, `Alignment` in
//!   `component/enums.d.ts`, `AppStorage` in
//!   `component/common_ts_ets_api.d.ts`);
//! * a `.d.ets` declaration exactly like a `.d.ts` one;
//! * a member of a top-level `declare global { ... }` block;
//! * a merged declaration: every file contributing a site to the group.
//!
//! The plan cannot read an area of its own (the ambient areas were listed once,
//! when the model was built), cannot invent a path the model did not index, and
//! two calls with the same inputs return byte-identical plans.
//!
//! # The bounds, and what they cost
//!
//! * [`MAX_AMBIENT_NAMES`] caps how many distinct capitalized identifiers one
//!   project file's lexical scan contributes. The scan is *lexical* — the
//!   crate's existing lexer, so strings and comments are already excluded and a
//!   member position (a token after `.` or `?.`) is skipped. A text past the cap
//!   contributes its first names and reports
//!   [`AmbientCandidates::is_truncated`], which the loader turns into an
//!   explicitly incomplete load rather than a quietly short one.
//! * [`MAX_BOOTSTRAP_FILES`] caps one plan. A single project file that names
//!   more ambient declarations than this publishes the first ones and reports
//!   [`SdkBootstrapPlan::is_complete`] `false`, so the cut is visible.
//!
//! Both bounds are **measured**, not assumed: a multi-target sample project
//! against HarmonyOS 26.0.0 has a page with 69 distinct capitalized
//! identifiers and another that needs 36 declaration files once heritage and
//! alias closures are included.
//! The values are documented at their constants and pinned by
//! `tests/resolution/ambient_real_sdk_shape.rs`; a text past them still
//! reports its cut.
//!
//! # Explicit completeness
//!
//! A name the plan could not match is **positively not ambient** only when the
//! model's ambient surface was observed completely
//! ([`AmbientDiscovery::is_complete`]). Otherwise it is merely unknown, and
//! [`SdkBootstrapPlan::is_complete`] is `false` — the honest "the ambient
//! answer could be missing a declaration", never a silent `not found`. The
//! unmatched names themselves are kept as a bounded, deterministic trace
//! ([`MAX_AMBIENT_UNMATCHED`]) for diagnosis.

use std::path::PathBuf;

use crate::syntax::{ParseConfig, TokenKind, lex};

use super::sdk::SdkModel;

/// Upper bound on the distinct ambient candidates one text contributes to a
/// plan (its `ambient_candidate_names`).
///
/// The bound is measured, not derived from a convention. The sample project
/// against HarmonyOS 26.0.0 has three pages with 67, 68 and
/// 69 distinct capitalized identifiers; the previous cap of 64 cut the last
/// few names of each and marked the project's SDK ambient axis incomplete.
/// 128 is the smallest power-of-two bound above that measured maximum with
/// headroom for a page one size larger, and it still bounds the *scan* — the
/// loader lexes the file anyway for imports, but must not build an unbounded
/// candidate list from a pathological text. A file past it contributes its
/// first [`MAX_AMBIENT_NAMES`] distinct identifiers in source order,
/// deterministically, and reports the cut through
/// [`AmbientCandidates::is_truncated`].
pub const MAX_AMBIENT_NAMES: usize = 128;

/// Upper bound on the files one [`SdkBootstrapPlan`] may name.
///
/// The bound is measured. A single page
/// (`sampleFeatureJ/.../home/components/Home.ets`) needs 36 ambient
/// declaration files once the heritage and alias
/// closures are included; the previous cap of 32 cut that plan and made the
/// whole project's SDK ambient axis incomplete. Merged language-library
/// declarations add several standard-library files after those roots are
/// selected. 128 leaves room for those closures while still bounding a
/// pathological plan. A plan that reaches the cap is reporting that one
/// project file genuinely named more ambient declarations than the batch
/// publishes; the cut is visible through
/// [`SdkBootstrapPlan::is_complete`], never silent.
pub const MAX_BOOTSTRAP_FILES: usize = 128;

/// Upper bound on the files one plan may add through the **alias closure**.
///
/// Deliberately **independent** of [`MAX_BOOTSTRAP_FILES`], not a share of it:
/// a runaway alias graph must not be able to eat the budget the page's own
/// ambient names and their heritage bases need, which would trade one failure
/// (an unexpanded alias) for another (a component whose attribute base was
/// never published). The two bounds bound two different edges of the same
/// graph.
///
/// The real shape is small: an attribute class aliases a handful of types, and
/// those live in one or two declaration files (`units.d.ts` and the file that
/// declares the enum or interface its right-hand side names). 16 leaves room
/// for a few hops of alias chains over the measured SDK while still bounding a
/// pathological one. A plan that reaches it is **explicitly incomplete**
/// ([`SdkBootstrapPlan::is_complete`] is `false`), never silently short.
pub const MAX_BOOTSTRAP_ALIAS_FILES: usize = 16;

/// Upper bound on the unmatched-name trace one plan keeps.
///
/// The trace exists for diagnosis, not for the completeness claim: a plan whose
/// names are all unmatched over a complete surface is still complete
/// (`Sample`, `NotARealComponent` and every other local capitalized identifier
/// is not an ambient declaration). Beyond this bound the trace is a
/// deterministic prefix.
pub const MAX_AMBIENT_UNMATCHED: usize = 32;

/// The ambient wrapper declaration a primitive type keyword denotes.
///
/// The lexer keeps `string`, `number`, `boolean` and `object` as identifiers,
/// while the surface models a primitive's members through `String`, `Number`,
/// `Boolean` and `Object`. Publishing the wrapper group keeps members from
/// extension interfaces such as `lib.es2017.string`'s `String` declaration
/// available to a method chain written on the primitive.
fn primitive_ambient_name(word: &str) -> Option<&'static str> {
    match word {
        "string" => Some("String"),
        "number" => Some("Number"),
        "boolean" => Some("Boolean"),
        "object" => Some("Object"),
        _ => None,
    }
}

/// The distinct capitalized identifier tokens of one text, and whether the
/// scan's cap cut the list short.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmbientCandidates {
    names: Vec<String>,
    truncated: bool,
}

impl AmbientCandidates {
    /// The candidate names, in source order, deduplicated.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Whether [`MAX_AMBIENT_NAMES`] cut the list: the text named more distinct
    /// capitalized identifiers than one plan may consider.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }
}

/// The bounded set of SDK declaration files a load may publish for the ambient
/// names a project file spells.
///
/// Built by [`from_names`](Self::from_names); empty for [`SdkModel::empty`] or
/// an SDK with no ambient files, which is how "no SDK" degrades to exactly the
/// pre-S5 load (nothing is added to the frontier).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SdkBootstrapPlan {
    files: Vec<PathBuf>,
    unmatched: Vec<String>,
    incomplete: bool,
}

impl SdkBootstrapPlan {
    /// The plan for `names`, looked up in the SDK's ambient declaration index.
    ///
    /// Pure and deterministic: names are visited in order, and a name publishes
    /// every file in its merged declaration group — each file **declares** one
    /// site. For a name the surface only re-exports (`export { X } from "…"`,
    /// `export * from "…"`), that is the declaration's own file and not the
    /// barrel. Each group is emitted in sorted path order, duplicates are
    /// skipped, and the result stops at [`MAX_BOOTSTRAP_FILES`]. The unmatched
    /// names are recorded as a bounded trace. [`is_complete`](Self::is_complete)
    /// is `false` when either the file cap cut the plan or the SDK's ambient
    /// surface was not completely observed, so a caller can tell "not ambient"
    /// from "unknown".
    ///
    /// # The heritage closure
    ///
    /// A published declaration may `extend` a base declared in **another**
    /// ambient file: `component/text.d.ts` declares
    /// `class TextAttribute extends CommonMethod<TextAttribute>` and
    /// `CommonMethod` lives in `component/common.d.ts`. Publishing only the
    /// page's candidate names would leave that base unresolved, and the
    /// component's inherited members (`id`, `width`, `height`, `alignRules`,
    /// `onClick`) unreachable. The plan therefore follows the **heritage
    /// references** of every file it publishes to a fixpoint
    /// ([`AmbientNameIndex::heritage_of`]) within the same
    /// [`MAX_BOOTSTRAP_FILES`] bound. The closure is a name lookup in the same
    /// declaration index, not a directory walk: a base whose name no ambient
    /// file declares contributes nothing, and the plan stays IO-free.
    ///
    /// # The alias closure
    ///
    /// A **`type` alias** is the second declaration-dependency edge of the same
    /// kind: `declare type ResourceColor = Color | number | string | Resource`
    /// in `component/units.d.ts` is written by `component/text.d.ts`'
    /// `fontColor(value: ResourceColor)`, so a plan that publishes `text.d.ts`
    /// and not `units.d.ts` reads the alias as a name no declaration introduces
    /// and every relation about it answers `unknown`. The plan
    /// therefore follows [`AmbientNameIndex::alias_of`] exactly like
    /// [`heritage_of`](AmbientNameIndex::heritage_of) — same fixpoint, same
    /// name lookup, same IO-free property — under its own
    /// [`MAX_BOOTSTRAP_ALIAS_FILES`] budget, so an alias graph cannot consume
    /// the budget the page's own names and their bases need.
    ///
    /// Both closures share one property that keeps the "an SDK declaration is
    /// the answer, never the question" rule intact: an edge is only read **from
    /// a file the plan already publishes**. The page's own names decide the
    /// seeds; heritage and alias references decide what those files need. A
    /// declaration nothing published names or needs is not published, which is
    /// what keeps this a bounded batch instead of a walk of the SDK's own
    /// reference graph.
    pub fn from_names(sdk: &SdkModel, names: &[String]) -> SdkBootstrapPlan {
        let index = sdk.ambient_index();
        let mut files: Vec<PathBuf> = Vec::new();
        let mut unmatched: Vec<String> = Vec::new();
        let mut truncated = false;
        for name in names {
            if truncated {
                break;
            }
            if !push_name(index, name, &mut files, &mut truncated)
                && unmatched.len() < MAX_AMBIENT_UNMATCHED
                && !unmatched.iter().any(|held| held == name)
            {
                unmatched.push(name.clone());
            }
        }
        // The heritage closure: every `extends` base named by a published file
        // is looked up in the same index and its declaring file published too.
        //
        // The alias closure rides the same loop, on the same principle and under
        // its own budget: a `type` alias is transparent, so a published file
        // whose alias right-hand side names a type declared in another ambient
        // file needs that file published too (`component/text.d.ts` aliases
        // `ResourceColor`, declared in `component/units.d.ts`). Both edges are
        // **dependencies of a file this plan already publishes** — neither can
        // seed a plan for a file nothing published: the page names a
        // declaration, never an alias's right-hand side.
        let mut alias_files = 0usize;
        let mut cursor = 0;
        while cursor < files.len() && !truncated {
            let path = files[cursor].clone();
            for base in index.heritage_of(&path) {
                push_name(index, base, &mut files, &mut truncated);
            }
            for name in index.alias_of(&path) {
                if alias_files >= MAX_BOOTSTRAP_ALIAS_FILES {
                    truncated = true;
                    break;
                }
                let before = files.len();
                push_name(index, name, &mut files, &mut truncated);
                if files.len() > before {
                    alias_files += 1;
                }
                if truncated {
                    break;
                }
            }
            cursor += 1;
        }
        SdkBootstrapPlan {
            files,
            unmatched,
            incomplete: truncated || !index.is_complete(),
        }
    }

    /// The files to publish, in plan order.
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// The requested names no ambient declaration answered, in request order,
    /// deduplicated and cut at [`MAX_AMBIENT_UNMATCHED`].
    ///
    /// A name here is *not ambient* only when [`is_complete`](Self::is_complete)
    /// holds; otherwise it may be absent only because the SDK's ambient surface
    /// was not fully observed.
    pub fn unmatched(&self) -> &[String] {
        &self.unmatched
    }

    /// Whether this plan publishes everything it should: no bound cut it short
    /// and the SDK's ambient surface was completely observed.
    ///
    /// `true` for an empty plan over a complete (or absent) surface — nothing
    /// was asked, or every name asked for was positively not ambient.
    pub fn is_complete(&self) -> bool {
        !self.incomplete
    }

    /// Whether the plan publishes nothing (no SDK, no ambient files, or no
    /// name matched a declaration).
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }
}

/// Publish every declaring file of `name`: no-op when the index does not know
/// the name or the files are already published, `truncated` when the plan is
/// full.
/// Returns whether the name resolved in the index at all — a heritage base that
/// resolves to an already-published file is a success, not an unmatched name.
fn push_name(
    index: &crate::resolution::ambient::AmbientNameIndex,
    name: &str,
    files: &mut Vec<PathBuf>,
    truncated: &mut bool,
) -> bool {
    let sites = index.declarations_of(name);
    if sites.is_empty() {
        return false;
    }
    for (path, _) in sites {
        if files.iter().any(|held| held == path) {
            continue;
        }
        if files.len() >= MAX_BOOTSTRAP_FILES {
            *truncated = true;
            return true;
        }
        files.push(path.to_path_buf());
    }
    true
}

/// The distinct identifier tokens of `text` that the SDK's declaration index
/// can name, in source order, capped at [`MAX_AMBIENT_NAMES`].
///
/// Capitalized identifiers remain candidates without an index lookup, which
/// keeps the established ArkUI bootstrap. A lowercase identifier is a candidate
/// only when the SDK index declares that exact name, allowing compiler globals
/// such as `console` to follow the same declaration-driven path as `Text`. The
/// primitive type keywords resolve to their wrapper declarations, so a method
/// chain on such a value can publish its standard-library extension.
///
/// # The scan is lexical, deliberately
///
/// This is the discovery half of the loader's documented "a load never parses
/// project semantics" property: it runs the crate's lexer and reads identifier
/// tokens, never a parse tree, a binding or a scope. Two consequences fall out
/// of using the lexer rather than a text search:
///
/// * identifiers inside strings, template text, regexes, comments and private
///   (`#name`) tokens are not [`TokenKind::Ident`], so they are never
///   candidates — no comment stripping is needed;
/// * a token whose previous token is `.` or `?.` is a **member** position
///   (`foo.Text`), not the ambient global `Text`, so it is skipped.
///
/// A capitalized token used as a local name (`const Text = 1`) is still a
/// candidate: this scan cannot know that without binding, and treating it as a
/// candidate can only publish an SDK declaration that already exists (the plan
/// is closed by the SDK's ambient files), never fabricate one. The extra
/// publication is bounded by [`MAX_BOOTSTRAP_FILES`].
///
/// Lowercase candidates are limited to names the SDK index declares and
/// primitive type keywords whose wrapper declarations carry their instance
/// members. The restriction avoids turning every local variable and function
/// call into a bootstrap candidate.
///
/// `_config` is accepted for call-site symmetry with the loader's
/// `import_specifiers`, whose parse config the call site already holds. The
/// lexer's token classification is grammar-agnostic, so the extraction does not
/// vary by language mode; naming the input keeps the call explicit and leaves a
/// language-specific gate possible without changing this signature.
pub fn ambient_candidate_names(text: &str, _config: ParseConfig) -> AmbientCandidates {
    ambient_candidate_names_matching(text, |word| {
        word.chars()
            .next()
            .is_some_and(char::is_uppercase)
            .then(|| word.to_string())
    })
}

/// [`ambient_candidate_names`] with the SDK declaration index deciding which
/// lowercase identifiers are global candidates.
pub fn ambient_candidate_names_for_sdk(
    sdk: &SdkModel,
    text: &str,
    _config: ParseConfig,
) -> AmbientCandidates {
    let index = sdk.ambient_index();
    ambient_candidate_names_matching(text, |word| {
        if word.chars().next().is_some_and(char::is_uppercase) || index.get(word).is_some() {
            Some(word.to_string())
        } else {
            primitive_ambient_name(word)
                .filter(|wrapper| index.get(wrapper).is_some())
                .map(str::to_string)
        }
    })
}

fn ambient_candidate_names_matching(
    text: &str,
    mut candidate: impl FnMut(&str) -> Option<String>,
) -> AmbientCandidates {
    let lexed = lex(text);
    let mut names: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut previous = TokenKind::Eof;
    for token in &lexed.tokens {
        let is_member = matches!(previous, TokenKind::Dot | TokenKind::QuestionDot);
        previous = token.kind;
        if token.kind != TokenKind::Ident || is_member {
            continue;
        }
        let word = &text[usize::from(token.range.start())..usize::from(token.range.end())];
        let Some(candidate) = candidate(word) else {
            continue;
        };
        if !names.iter().any(|name| name == &candidate) {
            if names.len() >= MAX_AMBIENT_NAMES {
                truncated = true;
                break;
            }
            names.push(candidate);
        }
    }
    AmbientCandidates { names, truncated }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::MemLoaderIo;

    /// The SDK's three ambient areas, with the names the tests boot. The file
    /// contents are what the plan resolves against: nothing here relies on a
    /// file's name matching the symbol it declares.
    fn fixture_io() -> MemLoaderIo {
        let io = MemLoaderIo::new();
        io.add_file(
            "/sdk/openharmony/ets/component/text.d.ts",
            "declare const Text: TextInterface;\n",
        )
        .add_file(
            "/sdk/openharmony/ets/component/column.d.ts",
            "declare const Column: ColumnInterface;\n",
        )
        .add_file(
            "/sdk/openharmony/ets/api/global/resource.d.ts",
            "export interface Resource { id: number; }\n",
        )
        .add_file(
            "/sdk/openharmony/ets/global.d.ts",
            "declare global { interface GlobalWindow { }\n }\ndeclare interface GlobalThing { }\ndeclare class console { }\ndeclare function setTimeout(handler: Function): number;\n",
        )
        .add_file(
            "/sdk/openharmony/ets/api/@ohos.ability.d.ts",
            "export declare const ability: number;\n",
        )
        .add_file(
            "/sdk/openharmony/ets/component/action_sheet.d.ts",
            "declare const ActionSheet: ActionSheetInterface;\n",
        )
        .add_file(
            "/sdk/openharmony/ets/component/poly.d.ets",
            "declare const PolyComponent: PolyInterface;\n",
        );
        io
    }

    fn sdk() -> SdkModel {
        SdkModel::load(&fixture_io(), PathBuf::from("/sdk"))
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn ambient_files_are_the_three_areas_sorted_and_deduped() {
        let sdk = sdk();
        assert_eq!(
            sdk.ambient_files(),
            &[
                PathBuf::from("/sdk/openharmony/ets/api/global/resource.d.ts"),
                PathBuf::from("/sdk/openharmony/ets/component/action_sheet.d.ts"),
                PathBuf::from("/sdk/openharmony/ets/component/column.d.ts"),
                PathBuf::from("/sdk/openharmony/ets/component/poly.d.ets"),
                PathBuf::from("/sdk/openharmony/ets/component/text.d.ts"),
                PathBuf::from("/sdk/openharmony/ets/global.d.ts"),
            ],
            "component, api/global and the top level; never api/ itself"
        );
        assert!(
            !sdk.ambient_files().contains(&PathBuf::from(
                "/sdk/openharmony/ets/api/@ohos.ability.d.ts"
            )),
            "an @ohos.* module declaration is not ambient"
        );
    }

    #[test]
    fn a_plan_maps_names_to_the_files_that_declare_them() {
        let sdk = sdk();
        let plan =
            SdkBootstrapPlan::from_names(&sdk, &names(&["Text", "Column", "Resource", "Missing"]));
        assert_eq!(
            plan.files(),
            &[
                PathBuf::from("/sdk/openharmony/ets/component/text.d.ts"),
                PathBuf::from("/sdk/openharmony/ets/component/column.d.ts"),
                PathBuf::from("/sdk/openharmony/ets/api/global/resource.d.ts"),
            ],
            "one file per matched name, in requested order, no invented input"
        );
        assert_eq!(plan.len(), 3);
        assert!(!plan.is_empty());
        assert_eq!(
            plan.unmatched(),
            &["Missing".to_string()],
            "the unanswerable name is recorded, not silently dropped"
        );
        assert!(
            plan.is_complete(),
            "the fixture's ambient surface was fully observed, so `Missing` is \
             positively not ambient"
        );
    }

    #[test]
    fn a_merged_ambient_group_bootstraps_every_declaration_site() {
        let io = fixture_io();
        io.add_file(
            "/sdk/openharmony/ets/component/merged-a.d.ts",
            "interface Promise<T> {}\n",
        )
        .add_file(
            "/sdk/openharmony/ets/component/merged-b.d.ts",
            "interface Promise<T> { then(): Promise<T>; }\n",
        );
        let sdk = SdkModel::load(&io, PathBuf::from("/sdk"));
        let plan = SdkBootstrapPlan::from_names(&sdk, &names(&["Promise"]));
        assert_eq!(
            plan.files(),
            &[
                PathBuf::from("/sdk/openharmony/ets/component/merged-a.d.ts"),
                PathBuf::from("/sdk/openharmony/ets/component/merged-b.d.ts"),
            ],
            "declaration merging must not hide a sibling site"
        );
        assert!(plan.is_complete());
    }

    #[test]
    fn a_file_name_unrelated_to_the_symbol_is_still_found() {
        let sdk = sdk();
        let plan = SdkBootstrapPlan::from_names(&sdk, &names(&["ActionSheet"]));
        assert_eq!(
            plan.files(),
            &[PathBuf::from(
                "/sdk/openharmony/ets/component/action_sheet.d.ts"
            )],
            "the declaration, not a lowercased file name, decides"
        );
        assert!(plan.is_complete());
    }

    #[test]
    fn merged_declarations_publish_every_contributing_file() {
        let io = MemLoaderIo::new();
        io.add_file(
            "/sdk/openharmony/ets/component/shared.d.ts",
            "declare interface Shared { first: string; }\n",
        )
        .add_file(
            "/sdk/openharmony/ets/api/global/shared_extension.d.ts",
            "interface Shared { second: string; }\n",
        );
        let sdk = SdkModel::load(&io, PathBuf::from("/sdk"));
        let plan = SdkBootstrapPlan::from_names(&sdk, &names(&["Shared"]));
        assert_eq!(
            plan.files(),
            &[
                PathBuf::from("/sdk/openharmony/ets/api/global/shared_extension.d.ts"),
                PathBuf::from("/sdk/openharmony/ets/component/shared.d.ts"),
            ],
            "a merged ambient interface publishes every site in path order"
        );
        assert!(plan.is_complete());
    }

    #[test]
    fn d_ets_declarations_and_declare_global_members_are_bootstrapped() {
        let sdk = sdk();
        let plan = SdkBootstrapPlan::from_names(&sdk, &names(&["PolyComponent", "GlobalWindow"]));
        assert_eq!(
            plan.files(),
            &[
                PathBuf::from("/sdk/openharmony/ets/component/poly.d.ets"),
                PathBuf::from("/sdk/openharmony/ets/global.d.ts"),
            ],
            "a `.d.ets` declaration and a `declare global {{}}` member both resolve"
        );
        assert!(plan.is_complete());
        assert!(
            SdkBootstrapPlan::from_names(&sdk, &names(&["GlobalThing"]))
                .files()
                .contains(&PathBuf::from("/sdk/openharmony/ets/global.d.ts")),
            "an ordinary top-level declaration resolves through the same index"
        );
    }

    #[test]
    fn the_plan_is_pure_and_deterministic() {
        let sdk = sdk();
        let asked = names(&["Text", "Column"]);
        assert_eq!(
            SdkBootstrapPlan::from_names(&sdk, &asked),
            SdkBootstrapPlan::from_names(&sdk, &asked),
            "same inputs, identical plan"
        );
        // Repeated names do not duplicate a file.
        assert_eq!(
            SdkBootstrapPlan::from_names(&sdk, &names(&["Text", "Text", "Column"])).len(),
            2,
            "a name repeated in the text contributes one file"
        );
        // An empty model plans nothing: the no-SDK degradation.
        let empty = SdkBootstrapPlan::from_names(&SdkModel::empty(), &asked);
        assert!(empty.is_empty());
        assert!(
            empty.is_complete(),
            "no SDK means no ambient surface, which is a complete (empty) answer"
        );
    }

    #[test]
    fn the_file_cap_cuts_the_plan_and_reports_the_cut() {
        let io = MemLoaderIo::new();
        let mut asked = Vec::new();
        for index in 0..(MAX_BOOTSTRAP_FILES + 5) {
            io.add_file(
                format!("/sdk/openharmony/ets/component/c{index}.d.ts"),
                format!("declare const C{index}: number;\n"),
            );
            asked.push(format!("C{index}"));
        }
        let sdk = SdkModel::load(&io, PathBuf::from("/sdk"));
        let plan = SdkBootstrapPlan::from_names(&sdk, &asked);
        assert_eq!(plan.len(), MAX_BOOTSTRAP_FILES, "the cap holds");
        assert!(
            !plan.is_complete(),
            "a cap that cut the plan must not claim completeness"
        );
        assert_eq!(
            plan.files()[0],
            PathBuf::from("/sdk/openharmony/ets/component/c0.d.ts"),
            "the published prefix is deterministic"
        );
    }

    #[test]
    fn an_unobserved_surface_makes_every_unmatched_name_unknown() {
        let io = fixture_io();
        io.fail(
            "/sdk/openharmony/ets/component/action_sheet.d.ts",
            "unreadable",
        );
        let sdk = SdkModel::load(&io, PathBuf::from("/sdk"));
        let plan = SdkBootstrapPlan::from_names(&sdk, &names(&["Text", "ActionSheet"]));
        assert_eq!(
            plan.files(),
            &[PathBuf::from("/sdk/openharmony/ets/component/text.d.ts")],
            "the readable declaration still resolves"
        );
        assert_eq!(plan.unmatched(), &["ActionSheet".to_string()]);
        assert!(
            !plan.is_complete(),
            "the declaration exists but its file could not be read: unknown, not absent"
        );
    }

    #[test]
    fn the_name_cap_is_enforced_at_the_documented_boundary() {
        let mut text = String::new();
        for index in 0..(MAX_AMBIENT_NAMES + 10) {
            text.push_str(&format!("const Name{index} = 1;\n"));
        }
        let candidates = ambient_candidate_names(&text, ParseConfig::arkts());
        assert_eq!(
            candidates.len(),
            MAX_AMBIENT_NAMES,
            "the scan stops at its cap"
        );
        assert!(
            candidates.is_truncated(),
            "a scan that stopped at its cap must say so"
        );
        assert_eq!(
            candidates.names()[0],
            "Name0",
            "source order, from the first token"
        );
        assert_eq!(
            candidates.names()[MAX_AMBIENT_NAMES - 1],
            format!("Name{}", MAX_AMBIENT_NAMES - 1)
        );

        // Below the cap the same scan is explicitly complete.
        let short = ambient_candidate_names("const Only = 1;\n", ParseConfig::arkts());
        assert_eq!(short.names(), &["Only".to_string()]);
        assert!(!short.is_truncated());
    }

    #[test]
    fn the_scan_keeps_declaration_backed_lowercase_names_and_skips_other_lowercase_tokens() {
        let sdk = sdk();
        let text = "const column = 1;\n\
                    const Text = foo.Column;\n\
                    console.log(column);\n\
                    setTimeout(() => {}, 0);\n\
                    const label = 'Column Text';\n\
                    // Resource\n\
                    /* Text */\n";
        let candidates = ambient_candidate_names_for_sdk(&sdk, text, ParseConfig::arkts());
        assert_eq!(
            candidates.names(),
            &[
                "Text".to_string(),
                "console".to_string(),
                "setTimeout".to_string()
            ],
            "ambient-position identifiers whose names the SDK declares"
        );
        assert!(!candidates.is_truncated());
    }

    #[test]
    fn primitive_type_keywords_bootstrap_their_wrapper_declarations() {
        let text = "const label: string = 'x';\n\
                    const count: number = 1;\n\
                    const enabled: boolean = true;\n\
                    const value: object = {};\n\
                    const explicit: String = label;\n";
        let io = fixture_io();
        io.add_file(
            "/sdk/openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib/lib.es5.d.ts",
            "interface String { padStart(maxLength: number): string; }\n\
             interface Number { toFixed(digits?: number): string; }\n\
             interface Boolean { valueOf(): boolean; }\n\
             interface Object { toString(): string; }\n",
        );
        let sdk = SdkModel::load(&io, PathBuf::from("/sdk"));
        let candidates = ambient_candidate_names_for_sdk(&sdk, text, ParseConfig::arkts());
        assert_eq!(
            candidates.names(),
            &[
                "String".to_string(),
                "Number".to_string(),
                "Boolean".to_string(),
                "Object".to_string(),
            ],
            "primitive members resolve through their wrapper declaration groups"
        );
        assert!(!candidates.is_truncated());
    }

    #[test]
    fn declaration_backed_lowercase_globals_are_bootstrapped_without_admitting_other_lowercase_names()
     {
        let sdk = sdk();
        let text = "console.info('ready');\nconst local = 1;\n";
        let candidates = ambient_candidate_names_for_sdk(&sdk, text, ParseConfig::arkts());
        assert_eq!(candidates.names(), &["console".to_string()]);
        assert_eq!(
            SdkBootstrapPlan::from_names(&sdk, candidates.names()).files(),
            &[PathBuf::from("/sdk/openharmony/ets/global.d.ts")]
        );
    }
}
