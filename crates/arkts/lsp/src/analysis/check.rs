//! The check pipeline: one `FileId` and one [`CheckProfile`] in, byte-range
//! [`Diagnostic`]s out (design §13, "Checker as a sibling consumer").
//!
//! [`diagnostics`] is the protocol-independent entry a checker, a batch
//! command, or the LSP adapter all share:
//!
//! ```text
//! analysis::check::diagnostics(FileId, CheckProfile)
//!               ├── ide/lsp：URI + UTF-16 + pull result id
//!               └── checker：path + line/column + human/JSON/SARIF
//! ```
//!
//! It answers for **any** `FileId` the snapshot's file table holds, open or
//! closed: the text comes from [`AnalysisSnapshot::text`] (the open document
//! wins, the frozen published input answers behind it) and the parser inputs
//! from [`AnalysisSnapshot::parse_config`], the one derivation open and closed
//! files share. A `FileId` the snapshot has no text or config for — an
//! interned-but-never-published file, or an id that belongs to another
//! snapshot's table — yields an empty result, never a panic and never a
//! fabricated diagnostic.
//!
//! ## Profiles are stage gates, not a filter
//!
//! [`CheckProfile`] selects a *prefix* of the ordered pipeline; a stage the
//! profile does not reach is never run.
//!
//! | Profile | Stages |
//! | --- | --- |
//! | [`CheckProfile::SyntaxOnly`] | lexical + syntax |
//! | [`CheckProfile::Semantic`] | + declaration/binder, import/module resolution, types |
//! | [`CheckProfile::Full`] | + ArkTS restrictions, ArkUI/component, unresolved identifiers, API applicability |
//!
//! The language-mode gates are unchanged and live inside the stage: the type
//! stage skips JavaScript, the restriction and ArkUI stages run for ArkTS
//! documents only (ArkUI additionally requires the ArkUI DSL syntax feature).
//! [`CheckProfile::Full`] is therefore what the LSP path has always computed.
//!
//! Two rules in the `Full` prefix are not a [`Stage`]. The unresolved-identifier
//! report (TS 2304, ) is gated on the profile directly because
//! resolving a name needs the ambient and module surfaces the earlier stages
//! observed, so a narrower profile would report every SDK global as unresolved
//! API applicability needs the same cross-file
//! module graph and SDK surface plus the resolved engineering selection, which
//! the in-file type stage deliberately does not hold; [`diagnostics_with_selection`]
//! carries `hapx check`'s product/target while [`diagnostics`] keeps the LSP's
//! project default. Both run here, in the shared entry, and the LSP adapter
//! consumes the result unchanged — that is what makes an open document and a
//! closed `hapx check` target answer the same report instead of two publications
//! of one rule.
//!
//! ## Inputs and purity
//!
//! Every input is the snapshot: its parse, its parse config, its project and
//! SDK models, and one [`crate::base_db::InputView`] over the frozen inputs
//! (see [`stages::resolution_diagnostics`]). This module performs no filesystem
//! IO of its own and owns no private cache: its one parse goes through
//! [`AnalysisSnapshot::parse_id`], the snapshot's single parse entry point, so
//! the host's cross-request parse cache decides whether the parser runs and the
//! query counters report the hit or the execution (see
//! [`crate::analysis::query`]). Two calls on one snapshot return the same
//! result, and a preloaded snapshot answers with
//! [`AnalysisSnapshot::provider_reads`] at zero.
//!
//! ## Layering note
//!
//! The syntax stage maps [`SyntaxErrorKind`] to [`DiagnosticCode`] through
//! [`crate::features::diagnostic_codes::code_for_kind`]. That table is a pure,
//! protocol-free projection of the syntax layer, but it lives under
//! `features/`, so this
//! module is the crate's one `analysis → features` edge. Moving the table
//! under `analysis/` is registered as the residual
//! `R2-QUERY-CONTRACT-RESIDUAL-CHECK-CODE-TABLE`; duplicating it here was
//! rejected because two copies of a code table can silently disagree.
//!
//! [`SyntaxErrorKind`]: crate::syntax::error::SyntaxErrorKind

use std::cell::Cell;
use std::path::Path;
use std::sync::Arc;

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity, finalize};
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::qualified_members::ImportedQualifiedMembers;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::ty::diagnostics::qualified::{MemberPresence, QualifiedMemberResolver};
use crate::analysis::{BuiltinAugmentationSource, BuiltinAugmentations};
use crate::base_db::FileId;
use crate::resolution::imports::{
    ImportLegality, ImportResolution, ImportVisibility, is_relative, resolve_import_probed_in,
    resolve_import_scoped_probed_in,
};
use crate::syntax::ast::{Decorator, Item, ItemKind, Module};
use crate::syntax::error::SyntaxError;
use crate::syntax::lexer::Token;
use crate::syntax::{LanguageMode, SyntaxFeature};
use crate::text::{TextRange, uri_to_path};

/// The **strategy revision** of the check pipeline: one string naming the
/// stage set and rule strategy a report was produced under.
///
/// It exists because two consumers answer from the same pipeline with
/// different protocols, and both have to be able to say "this report was
/// produced by *this* strategy, not an older one":
///
/// * the LSP adapter ([`crate::features::diagnostics`]) folds it into every
///   pull-diagnostics result-id digest, so a client that kept a result id
///   across a server upgrade is answered with a full report instead of
///   `Unchanged`;
/// * the project checker (`hapx check`, [`crate::check`]) is expected to stamp
///   it into its machine-readable report, so a cached CI report can be told
///   apart from one produced by different rules.
///
/// It is defined here, in the module that owns the pipeline, so there is one
/// value and not one per consumer. Bump it when the **set of stages** or the
/// profile's strategy changes — not when a rule's wording or a code number
/// changes (those move a report through its own inputs).
///
/// **Follow-up observation, deliberately not acted on here.** That sentence
/// covers "the stage set changed" and "the strategy changed", but not "a new
/// rule was added *inside* an existing stage". added the
/// unused-import report to the declaration stage without bumping this value,
/// which matches the repo's precedent — it has never been bumped for a new rule
/// — and the digest argument above still holds: a client that kept a result id
/// across the upgrade is answered with a full report, because the recomputed
/// report differs. What the wording does *not* say is whether a rule addition
/// should count as a strategy change, and a future reader should not have to
/// infer it. Settling that is a change to this constant's contract and belongs
/// in a deliberate follow-up, once, rather than being re-litigated each time a
/// rule lands.
///
/// **.** The unresolved-identifier report (TS 2304) moved from the
/// LSP publication edge into [`diagnostics`]' `Full` prefix, so the pipeline's
/// rule set — and, unlike the precedent, `hapx check`'s published set —
/// changed here. The value therefore names the rule: both consumers' report and
/// result identities move together, and a cached CI document or editor result
/// from before this pipeline carried 2304 is not mistaken for a current one.
/// Function-signature type positions extend the shared 2304 envelope.
/// The strategy marker belongs here so native-check and LSP identities move
/// together; the LSP publication policy itself has not changed.
pub const CHECK_STRATEGY_REVISION: &str = "arkts-check:lexical+syntax+declaration+resolution+types+restrictions+inferred-any-unknown+arkui+unresolved-names+function-signature-types+untyped-object-literals-v2+api-applicability-v2+permissions-v1+sdk-deprecation-v1+unused-parameters-v3+unused-members-v1+unused-locals-v2+sdk-exceptions-v2+init-list-component+entry-struct-no-export+ui-consistency-v1+etslint-decorators-v1+no-non-ui-syntax-v1+static-ets-types-v1";

/// How much of the pipeline a caller asks for (design §13).
///
/// The variants are cumulative and ordered: each one runs every stage of the
/// variant before it plus the next group. See the module docs for the exact
/// stage mapping.
///
/// The `clap::ValueEnum` derive is what lets the `arkts_check` binary use this
/// type as a `--profile` value directly, instead of a hand-written mirror enum
/// that had to grow in lockstep with it (audit §7.1). The value name of
/// `SyntaxOnly` is pinned to the historical CLI spelling `syntax`; the other
/// two match clap's kebab-case default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, clap::ValueEnum)]
pub enum CheckProfile {
    /// Lexical + syntax stages only (the checker MVP of roadmap R5).
    #[value(name = "syntax")]
    SyntaxOnly,
    /// `SyntaxOnly` + declaration/binder, import/module resolution, and type
    /// diagnostics.
    Semantic,
    /// `Semantic` + ArkTS language restrictions and ArkUI/component rules —
    /// the full pipeline the LSP path publishes.
    Full,
}

/// One stage of the pipeline, in the order it runs (design §13).
///
/// The lexical and syntax stages are fused in this pipeline: both are carried
/// by the parser's error list ([`stages::syntax_diagnostics`] maps the 1xxx
/// lexical and 2xxx syntax codes from the same pass), so they cannot be gated
/// apart. [`Stage::Declaration`] likewise covers the binder, the
/// declaration-family type-body member conflicts, and the unused-import rule
/// (TS 6133) — every rule whose decision needs the bound scope rather than the
/// file's text alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    /// Lexical + syntax (design stages 1–2).
    LexicalSyntax,
    /// Declaration/binder (design stage 3).
    Declaration,
    /// Import/module resolution (design stage 4).
    Resolution,
    /// Type diagnostics (design stage 5).
    Types,
    /// ArkTS language restrictions (design stage 6).
    Restrictions,
    /// ArkUI/component rules (design stage 7).
    ArkUi,
}

/// The snapshot's project-wide augmentation fact, adapted to the type stage's
/// [`BuiltinAugmentationSource`](crate::analysis::BuiltinAugmentationSource).
///
/// The adapter is a thin borrow: constructing it builds nothing, and the fact's
/// `OnceLock` inside the snapshot performs the one build **if** the rule asks
/// (a real primitive/`object` member absence). A file that reports none never
/// pays for it.
struct SnapshotAugmentations<'a>(&'a AnalysisSnapshot);

impl crate::analysis::BuiltinAugmentationSource for SnapshotAugmentations<'_> {
    fn augmentations(&self) -> &crate::analysis::BuiltinAugmentations {
        self.0.builtin_augmentations_ref()
    }
}

/// A resolver wrapper that records whether the type stage actually left the
/// checked file.
///
/// The type-stage cache may store an answer only when the stage made **no**
/// external read. This wrapper is how the stage tells the cache: constructing
/// the wrapper is free, and the flag moves only on a real `member` question.
struct RecordingResolver<'a> {
    inner: &'a dyn QualifiedMemberResolver,
    used: &'a Cell<bool>,
}

impl QualifiedMemberResolver for RecordingResolver<'_> {
    fn member(&self, container: &str, member: &str) -> MemberPresence {
        self.used.set(true);
        self.inner.member(container, member)
    }
}

/// The augmentation-source twin of [`RecordingResolver`]: a cacheable type
/// stage may not have asked the project-wide augmentation fact.
struct RecordingAugmentations<'a> {
    inner: &'a dyn BuiltinAugmentationSource,
    used: &'a Cell<bool>,
}

impl BuiltinAugmentationSource for RecordingAugmentations<'_> {
    fn augmentations(&self) -> &BuiltinAugmentations {
        self.used.set(true);
        self.inner.augmentations()
    }
}

impl CheckProfile {
    /// The last stage this profile runs; the stages before it are included.
    pub fn last_stage(self) -> Stage {
        match self {
            CheckProfile::SyntaxOnly => Stage::LexicalSyntax,
            CheckProfile::Semantic => Stage::Types,
            CheckProfile::Full => Stage::ArkUi,
        }
    }

    /// Whether this profile reaches `stage`. Stage gates use this instead of
    /// computing the full set and filtering it afterwards: an excluded stage
    /// is never run.
    pub fn includes(self, stage: Stage) -> bool {
        stage <= self.last_stage()
    }

    /// Whether this profile can enable a rule that the SDK's `compileSdkLevel`
    /// gates.
    ///
    /// The API-gated family (ArkUI 7011/7014 `struct-missing-decorator` and
    /// 7013's accept list) lives in [`Stage::ArkUi`], which is the only stage
    /// that reads [`crate::analysis::snapshot::AnalysisSnapshot::sdk`]'s
    /// `compile_sdk_level` — see the `arkui_diagnostics` call in
    /// [`diagnostics`]. Only [`CheckProfile::Full`] reaches it, so only a
    /// `Full` run can be *silenced* by an unreadable API level; the checker
    /// uses this predicate to decide whether that state makes its report
    /// incomplete rather than quietly clean.
    pub fn reaches_api_gated_rules(self) -> bool {
        self.includes(Stage::ArkUi)
    }

    /// A one-byte marker folding this profile into a result-id digest
    ///
    /// A client caches a pull report under its result id. Two sessions that
    /// answer the same document under *different* profiles produce different
    /// report contents, so their ids must differ — otherwise a client holding a
    /// full-pipeline id would be answered `Unchanged` by a syntax-only session
    /// and keep showing diagnostics that session never computed. The marker is
    /// deliberately folded in beside [`crate::features::diagnostics`]'s other
    /// build-property inputs rather than replacing any of them.
    pub const fn marker(self) -> u8 {
        match self {
            CheckProfile::SyntaxOnly => 0,
            CheckProfile::Semantic => 1,
            CheckProfile::Full => 2,
        }
    }
}

/// The diagnostics of one file: `snapshot`'s parse for `file_id`, every stage
/// `profile` reaches, deduplicated and stably sorted ([`finalize`]).
///
/// Open (`document_by_id`) and closed (published input) files take the same
/// path; the open/closed state only selects where the text and the language
/// come from, exactly like [`AnalysisSnapshot::parse_id`]. An empty result
/// means either "no diagnostics" or "this snapshot holds no text/config for
/// that `FileId`" — callers that must tell the two apart resolve the file
/// first ([`AnalysisSnapshot::text`]).
///
/// # Cancellation
///
/// The stage boundaries are checkpoints: a snapshot stamped with a cancelled
/// request token ([`AnalysisSnapshot::with_cancellation`]) stops here and
/// returns the empty list rather than a prefix of the file's diagnostics. That
/// is the contract the two consumers already rely on — the LSP pool answers
/// `RequestCanceled` and discards the answer, and the checker treats the
/// target as never completed, not as clean and not as unreadable. The read is
/// one relaxed atomic load per **stage**, never per diagnostic or per token:
/// the normal path pays a handful of loads for a file whose stages cost
/// milliseconds, and an unstamped snapshot pays one `Option` check.
pub fn diagnostics(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    profile: CheckProfile,
) -> Vec<Diagnostic> {
    diagnostics_with_selection(
        snapshot,
        file_id,
        profile,
        &hapx_project::config::SelectionRequest::default(),
    )
}

/// [`diagnostics`] under an explicit engineering selection.
///
/// The API-applicability stage needs the selected
/// product/target/build mode; the LSP serves the project's default selection
/// and `hapx check` passes its own. Every other stage is independent of it.
pub fn diagnostics_with_selection(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    profile: CheckProfile,
    selection: &hapx_project::config::SelectionRequest,
) -> Vec<Diagnostic> {
    let Some(parse_config) = snapshot.parse_config(file_id) else {
        return Vec::new();
    };
    // The pipeline's one parse, through the snapshot's single parse entry point
    // ([`AnalysisSnapshot::parse_id`]): a cache hit over the same key and the
    // same text is served without re-parsing and records one hit, a miss parses
    // and records one execution, and a snapshot that can answer for neither the
    // config nor the text records nothing — exactly the refusals above. The
    // parse a diagnostics request gets is therefore the parse a module load
    // gets, and the counters say which side of the cache answered
    // (`R2-QUERY-CACHE-CHECK-PATH`).
    let Some(parsed) = snapshot.parse_id(file_id) else {
        return Vec::new();
    };
    let text: &str = &parsed.text;
    let module = &parsed.output.module;
    // One diagnostic request shares its semantic facade, token stream, and
    // namespace index across the cross-file and ArkUI rules below. The facade
    // lazily builds one module graph; tokens go through the host's existing
    // byte-accounted semantic cache. Nothing here survives the file request.
    let semantics = snapshot.semantics();
    let tokens = (profile == CheckProfile::Full
        && parse_config.language_mode != LanguageMode::JavaScript)
        .then(|| {
            snapshot
                .semantic_cache()
                .surface_tokens(&parsed, snapshot.cancelled(), || {
                    crate::syntax::lexer::lex(text).tokens.into()
                })
        });
    let token_slice: &[Token] = tokens.as_deref().unwrap_or_default();
    let namespaces =
        (profile == CheckProfile::Full).then(|| NamespaceIndex::build(&parsed.output.green));
    let mut diagnostics = Vec::new();
    // 1. lexical + syntax (§13 stage 1-2).
    if profile.includes(Stage::LexicalSyntax) {
        if snapshot.cancelled() {
            return Vec::new();
        }
        diagnostics.extend(stages::syntax_diagnostics(&parsed.output.errors));
    }
    // 2. declaration/binder (§13 stage 3).
    //
    // The bound scope is kept for the type stage below: the type-only value-use
    // rule has to resolve an occurrence's *own* binding, because a same-named
    // parameter or local shadows the import and the reference turns a use of
    // the shadowing value into no diagnostic at all. The scope layer is the
    // crate's one position-aware resolver (`scope::lookup_symbol`), so the rule
    // reads it instead of re-deriving scope nesting from the body.
    let mut scope = None;
    if profile.includes(Stage::Declaration) {
        if snapshot.cancelled() {
            return Vec::new();
        }
        let semantics = snapshot.semantics();
        let bound = semantics.binding_scope_of_parsed(&parsed);
        diagnostics.extend(bound.errors.iter().cloned());
        // 2b. type-body member conflicts: the reference's TS 2300/2717 for a
        //     duplicated interface / type-literal member name. The pass walks
        //     the lossless CST (member type annotations and optionality exist
        //     only there) and never visits an expression object literal, so
        //     expression positions cannot receive a type-body diagnostic.
        diagnostics.extend(stages::type_member_diagnostics(text, &parsed.output.green));
        // 2c. unused import bindings (TS 6133, ). The rule reads the same
        //     bound scope: an occurrence only counts as a use when the crate's
        //     one position-aware resolver answers *this* binding's identity, so
        //     a same-named parameter or local cannot clear the warning. Pure
        //     over the CST and the scope — no provider read, no cache.
        diagnostics.extend(stages::unused_import_diagnostics(
            &parsed.output.green,
            &bound,
        ));
        if profile == CheckProfile::Full
            && parse_config.language_mode == LanguageMode::ArkTs
            && parsed.output.errors.is_empty()
        {
            diagnostics.extend(crate::analysis::unused_parameters::diagnostics(
                &parsed.output.green,
                module,
                &bound,
            ));
            diagnostics.extend(crate::analysis::unused_members::diagnostics(
                &parsed.output.green,
                module,
                text,
            ));
        }
        scope = Some(Arc::new(bound));
    }
    // 3. import/module resolution (§13 stage 4).
    if profile.includes(Stage::Resolution) {
        if snapshot.cancelled() {
            return Vec::new();
        }
        diagnostics.extend(stages::resolution_diagnostics_for_file(
            snapshot, file_id, module,
        ));
        // 3b. named exports of the module a local relative clause imports or
        //     re-exports. The rule owns its
        //     fail-closed envelope in `analysis::missing_exports`; it consumes
        //     the same lowered clauses and the same resolver as the ladder
        //     above, so a missing module keeps 4002 and only a resolved module
        //     whose surface is **proven** not to carry the name gets 4007.
        diagnostics.extend(crate::analysis::missing_exports::diagnostics(
            snapshot,
            file_id,
            &parsed,
            semantics.graph(),
        ));
    }
    // The shared body map the type stage used, handed to the typed
    // restriction below. `Restrictions` is cumulative after `Types`, so a
    // profile that reaches the restriction stage always filled this slot.
    let mut type_stage_body_map = None;
    // 4. type diagnostics (design §13 stage 5, gap plan P4.4b). Gated to the
    //    annotated language modes: JavaScript has no annotation syntax, so the
    //    stage has nothing to check there. It consumes the same `parsed`
    //    output as every other stage — no second parse — and the shared body
    //    map plus the dependency-proven type-stage result from
    //    [`AnalysisSnapshot::type_stage_diagnostics_and_body`], so a request that loads
    //    the file, checks it and then hovers it lowers the bodies once and only
    //    re-runs a stage that actually read an external input.
    if profile.includes(Stage::Types) && parse_config.language_mode != LanguageMode::JavaScript {
        if snapshot.cancelled() {
            return Vec::new();
        }
        // The qualified type-name rule's one question that leaves this file —
        // whether an **imported** namespace declares a member (TS 2694, issue
        // — is asked of an adapter that reads the module graph and the
        // declaration surface. It is constructed here and builds nothing until
        // the rule asks, so a file whose qualified names all have local heads
        // pays nothing for it. A file the snapshot cannot name a path for (a
        // synthetic module) has no import bindings to resolve either, so the
        // rule keeps its local half and every imported head stays silent.
        let qualified = snapshot
            .path(file_id)
            .map(|path| ImportedQualifiedMembers::new(snapshot, path));
        // The primitive/`object` member-existence report must not accuse a name
        // a project global declaration merges into a built-in interface (issue
        // 's ). The source is the snapshot's **one project-wide**
        // augmentation fact, built once per snapshot and asked only when this
        // file actually has such a candidate — not a per-file walk of the input
        // table and not a build for a file that reports none.
        let augmentations = SnapshotAugmentations(snapshot);
        // The type stage runs over the shared body map and the same cache entry
        // a check and a hover in one snapshot share the bodies, and
        // a later snapshot of unchanged inputs can reuse the type-stage answer.
        // The two recorders decide whether that answer may be cached at all:
        // only a stage that asked neither an imported namespace nor the
        // project-wide augmentation fact is a function of this parse alone.
        let resolver_used = Cell::new(false);
        let augmentations_used = Cell::new(false);
        let recording_resolver = qualified.as_ref().map(|inner| RecordingResolver {
            inner: inner as &dyn QualifiedMemberResolver,
            used: &resolver_used,
        });
        let recording_augmentations = RecordingAugmentations {
            inner: &augmentations,
            used: &augmentations_used,
        };
        // Static ETS replaces the ordinary type relation with the fixed-width
        // primitive relation (`analysis::static_ets_types`). The body map is
        // still the shared one: the pass reads declarations, assignments and
        // field initializers from the same parse the stage always used, and the
        // ordinary ArkTS path below stays untouched.
        let static_ets = parse_config.language_mode == LanguageMode::EtsStatic;
        let (type_diagnostics, body_map) =
            snapshot.type_stage_diagnostics_and_body(&parsed, |body_map, counters| {
                let diagnostics = if static_ets {
                    crate::analysis::static_ets_types::diagnostics(
                        &parsed.output,
                        // Stage 2 above bound the scope; `Types` is cumulative
                        // and always follows `Declaration`, so the binding is
                        // present here.
                        scope
                            .as_deref()
                            .expect("the declaration stage precedes the type stage"),
                    )
                } else {
                    crate::analysis::ty::type_diagnostics_counted(
                        &parsed.output,
                        body_map,
                        counters,
                        text,
                        // Stage 2 above bound the scope; `Types` is cumulative
                        // and always follows `Declaration`, so the binding is
                        // present here.
                        scope
                            .as_deref()
                            .expect("the declaration stage precedes the type stage"),
                        recording_resolver
                            .as_ref()
                            .map(|resolver| resolver as &dyn QualifiedMemberResolver),
                        Some(&recording_augmentations as &dyn BuiltinAugmentationSource),
                    )
                };
                (
                    diagnostics,
                    !resolver_used.get() && !augmentations_used.get(),
                )
            });
        diagnostics.extend(type_diagnostics.iter().cloned());
        if profile == CheckProfile::Full
            && parse_config.language_mode == LanguageMode::ArkTs
            && parsed.output.errors.is_empty()
        {
            diagnostics.extend(crate::analysis::unused_locals::diagnostics(
                &parsed.output,
                scope
                    .as_deref()
                    .expect("the declaration stage precedes the type stage"),
                body_map.tree(),
            ));
        }
        type_stage_body_map = Some(body_map);
    }
    // 5. ArkTS language restrictions (§13 stage 6).
    if profile.includes(Stage::Restrictions) && parse_config.language_mode == LanguageMode::ArkTs {
        if snapshot.cancelled() {
            return Vec::new();
        }
        diagnostics.extend(stages::restriction_diagnostics(module, text));
        if let Some(body_map) = &type_stage_body_map {
            diagnostics.extend(crate::analysis::inferred_dynamic::diagnostics(body_map));
        }
        // The typed half of the restriction block: an object
        // literal with no explicit class/interface context. It reads the very
        // body map the type stage above used, so this is one walk over an
        // existing fact — not a second parse, binding, query or type system. A
        // file whose context the rule cannot prove stays silent.
        if let Some(body_map) = &type_stage_body_map {
            diagnostics.extend(crate::analysis::untyped_object_literals::diagnostics(
                body_map,
            ));
        }
    }
    // 6. ArkUI/component rules (§13 stage 7). Gated on the ArkUI DSL syntax
    //    feature exactly like `ArkUiHir::lower`: a TypeScript/JavaScript file
    //    or an ArkTS source root without the feature never receives ArkUI
    //    rules.
    if profile.includes(Stage::ArkUi)
        && parse_config.language_mode == LanguageMode::ArkTs
        && parse_config.supports(SyntaxFeature::ArkUiDsl)
    {
        if snapshot.cancelled() {
            return Vec::new();
        }
        diagnostics.extend(stages::arkui_diagnostics(
            module,
            text,
            snapshot.sdk.compile_sdk_level(),
        ));
        let hir = snapshot.arkui_hir_of(&parsed, parse_config);
        // The ArkUI linter's `init-list-component` rule (reference `etsLint`
        // id `invalidInitOfList`): a `List` in a build/builder body needs both
        // width and height. It reads the ArkUI HIR the stage above is gated on,
        // so it adds no second parse and no type system.
        diagnostics.extend(crate::analysis::arkui_list_init::diagnostics_from_hir(
            &hir,
            &parsed.output,
            scope.as_deref(),
        ));
        diagnostics.extend(crate::analysis::arkui_ui_consistency::diagnostics_from_hir(
            &hir,
            file_id,
            &parsed.output,
            &snapshot.config().sys_table.consistent_resources,
            &semantics,
            token_slice,
        ));
        diagnostics.extend(
            crate::analysis::arkui_decorator_rules::diagnostics_from_hir(
                &hir,
                file_id,
                &parsed.output,
                &semantics,
                snapshot.sdk.compile_sdk_level(),
            ),
        );
        diagnostics.extend(crate::analysis::arkui_non_ui_syntax::diagnostics_with_hir(
            &hir,
            snapshot,
            file_id,
            &parsed.output,
            &semantics,
            scope
                .as_deref()
                .expect("the declaration stage precedes non-UI syntax"),
        ));
    }
    // 7. unresolved identifiers (TS 2304, ). Full only: name
    //    resolution is only provable against the ambient and module surfaces
    //    the earlier stages observed, so a narrower profile must not carry it
    //    (the profile gate records for the LSP edge). The rule is the same
    //    `analysis::unresolved_names::diagnostics` the publication edge used to
    //    append by itself; calling it here is what makes the LSP report and
    //    `hapx check` consume one pipeline result instead of two publications.
    //    Pure over the snapshot's frozen parse (the cache answers the same key
    //    the stages above read) and applied before `finalize`, so the report is
    //    deduplicated and sorted exactly like every other stage's output.
    if profile == CheckProfile::Full
        && let Some((values_complete, types_complete)) =
            crate::analysis::unresolved_names::envelope(snapshot, file_id)
    {
        if snapshot.cancelled() {
            return Vec::new();
        }
        diagnostics.extend(
            crate::analysis::unresolved_names::diagnostics_with_shared_facts(
                snapshot,
                file_id,
                &parsed,
                scope
                    .as_deref()
                    .expect("the declaration stage precedes unresolved names"),
                &semantics,
                namespaces
                    .as_ref()
                    .expect("the unresolved-name stage builds its namespace index"),
                (values_complete, types_complete),
            ),
        );
    }
    let struct_body_map = (profile == CheckProfile::Full
        && has_struct_declaration(&parsed.output.module.items))
    .then(|| {
        crate::analysis::body::BodyMap::lower_struct_members(
            &parsed.output,
            &snapshot.lowering_of(&parsed),
        )
    });
    // 8. API applicability at real use sites. The walker needs
    //    the cross-file SDK surface and the lowered bodies, so it runs here,
    //    in the shared entry, rather than in the in-file type stage; the LSP
    //    adapter and `hapx check` therefore consume one report. The body map
    //    is the one the type stage already lowered (absent for JavaScript,
    //    where this rule has nothing to check).
    if profile == CheckProfile::Full
        && let Some(body_map) = &type_stage_body_map
    {
        if snapshot.cancelled() {
            return Vec::new();
        }
        diagnostics.extend(
            crate::analysis::applicability::diagnostics::diagnostics_with_selection_and_struct_bodies(
                snapshot,
                file_id,
                &parsed.output,
                (body_map, struct_body_map.as_ref()),
                scope
                    .as_deref()
                    .expect("the declaration stage precedes applicability"),
                selection,
                crate::analysis::applicability::diagnostics::SharedFacts {
                    semantics: semantics.clone(),
                    tokens: token_slice,
                    namespaces: namespaces
                        .as_ref()
                        .expect("the applicability stage builds its namespace index"),
                },
            ),
        );
    }
    if profile == CheckProfile::Full
        && parse_config.language_mode == LanguageMode::ArkTs
        && let Some(body_map) = &type_stage_body_map
    {
        diagnostics.extend(crate::analysis::sdk_exceptions::diagnostics(
            snapshot,
            file_id,
            body_map,
            struct_body_map.as_ref(),
            &semantics,
            token_slice,
        ));
    }
    finalize(diagnostics)
}

fn has_struct_declaration(items: &[Item]) -> bool {
    items
        .iter()
        .any(|item| item.kind == ItemKind::Struct || has_struct_declaration(&item.members))
}

/// Stage helpers, documented for tests.
pub mod stages {
    use super::*;

    /// Lexical + syntax diagnostics from parsed output (converted from
    /// [`crate::syntax::error::SyntaxError`]).
    pub fn syntax_diagnostics(source_errors: &[SyntaxError]) -> Vec<Diagnostic> {
        source_errors
            .iter()
            .map(|error| {
                Diagnostic::new(
                    crate::features::diagnostic_codes::code_for_kind(error.kind),
                    Severity::Error,
                    error.range,
                    error.message.clone(),
                )
            })
            .collect()
    }

    /// Duplicate-member diagnostics for type bodies (§13 stage 3 family,
    /// reported by the reference from its checker): a duplicated property
    /// signature in an interface body or a type literal gets TS 2300 on every
    /// member name plus TS 2717 on a later property whose type differs.
    ///
    /// The rules and their DevEco probe evidence live in
    /// [`crate::analysis::type_members`]; this entry point only feeds the
    /// parsed text and CST. Expression object literals are a different
    /// diagnostic family (1117/1118/1119) and are not visited, so this stage
    /// cannot report at an expression position.
    pub fn type_member_diagnostics(
        source: &str,
        green: &crate::syntax::GreenNode,
    ) -> Vec<Diagnostic> {
        crate::analysis::type_members::duplicate_member_diagnostics(source, green)
    }

    /// Unused import bindings (§13 stage 3 family, ): one **warning** per
    /// import binding the file never reads, anchored on the local binding token
    /// (the reference's TS 6133).
    ///
    /// The rule lives in [`crate::analysis::unused_imports`] with the whole
    /// decision; this entry point only feeds it the file's CST and the scope
    /// the declaration stage just bound. Gating it here is what puts it in the
    /// `semantic` and `full` profiles and out of `syntax`: a stage the profile
    /// does not reach is never run.
    pub fn unused_import_diagnostics(
        green: &crate::syntax::GreenNode,
        bound: &crate::analysis::scope::Scope,
    ) -> Vec<Diagnostic> {
        crate::analysis::unused_imports::unused_import_diagnostics(green, bound)
    }

    /// Import/module resolution diagnostics (§13 stage 4). Each top-level
    /// item carrying a module specifier is resolved; failures map per the
    /// specifier shape:
    ///
    /// * `NotFound` + relative specifier → `ResolutionFileNotFound` (4002);
    /// * `NotFound` + bare specifier → `ResolutionModuleNotFound` (4001);
    /// * `ImportResolutionError` → `ResolutionModuleNotFound` (4001) with the
    ///   resolver's message (e.g. an import escaping the project root);
    /// * `Found`/`Package`/`Builtin` → silent.
    ///
    /// The package index is rebuilt per call from the project's
    /// `oh_modules` roots (cheap for M1; caching is a later optimization).
    /// Files outside the project (or URIs that are not `file://`) do not
    /// resolve and produce no diagnostics.
    ///
    /// # Input discipline (R1-NO-QUERY-IO)
    ///
    /// Everything this stage reads is the snapshot: the project model, the SDK
    /// model, and one [`InputView`] over the snapshot's frozen inputs —
    /// `snapshot.input_view()`, the very view `analysis::ModuleGraph` reads.
    /// The package index is a pure projection of that view
    /// ([`PackageIndex::scan_from`]) and every specifier resolves through the
    /// pure entry [`crate::resolution::imports::resolve_import_in`]; the
    /// production-filesystem conveniences this stage used to call (a
    /// `PackageIndex` scan and the six-argument `resolve_import`) are gone from
    /// the query path, so `features/**` no longer reaches the concrete
    /// filesystem provider at all.
    ///
    /// A view **miss** is not answered with a fabricated "not found": the view
    /// is layered (frozen inputs first, the snapshot's provider behind them on
    /// a miss), so a miss is one real provider read, memoized for the
    /// snapshot's lifetime and counted by
    /// [`AnalysisSnapshot::provider_reads`] — the counter is how a test proves
    /// the difference between "answered from inputs" and "asked the disk".
    /// That is the transitional half of the R1 policy (§8 item 5): it keeps
    /// the diagnostics of an un-preloaded document exactly as they were, while
    /// the closure `R1-SERVER-PRELOAD` publishes is what makes the same query
    /// read nothing at all (`tests/database/no_query_io.rs`). Returning "cannot
    /// decide" (no diagnostic) instead was rejected: it would silently drop
    /// 4001/4002 for every document whose inputs no load has published yet,
    /// which is a coverage regression on the editor path until preload lands.
    ///
    /// [`InputView`]: crate::base_db::InputView
    pub fn resolution_diagnostics(
        snapshot: &AnalysisSnapshot,
        uri: &str,
        module: &Module,
    ) -> Vec<Diagnostic> {
        let Some(from_file) = uri_to_path(uri) else {
            return Vec::new();
        };
        resolution_diagnostics_at_path(snapshot, &from_file, module)
    }

    /// [`resolution_diagnostics`] for a file the snapshot's table holds, keyed
    /// by [`FileId`]: the path comes from the interned URI
    /// ([`AnalysisSnapshot::path`]) instead of the caller's spelling, so a
    /// closed published file resolves exactly like the open document at the
    /// same path. This is the form the pipeline entry
    /// ([`diagnostics`](super::diagnostics)) uses.
    pub fn resolution_diagnostics_for_file(
        snapshot: &AnalysisSnapshot,
        file_id: FileId,
        module: &Module,
    ) -> Vec<Diagnostic> {
        let Some(from_file) = snapshot.path(file_id) else {
            return Vec::new();
        };
        resolution_diagnostics_at_path(snapshot, &from_file, module)
    }

    /// Whether the load was **incomplete** (a budget cut it, it failed, or no
    /// load was attempted), so an empty frozen set cannot be read as "nothing
    /// is installed".
    ///
    /// Only then may this stage derive a set through its layered view, and the
    /// read is a real, counted miss. A complete load answers from the frozen
    /// set with zero reads, which is what keeps a preloaded snapshot IO-free.
    fn dependency_facts_unproven(snapshot: &AnalysisSnapshot) -> bool {
        // Only an **incomplete** load (a budget cut it, it failed, or none was
        // attempted) may leave the frozen set empty while packages exist: an
        // empty set from a complete load is the truth, and answering from it
        // reads nothing.
        !snapshot.input_completeness().is_complete()
    }

    /// The first resolvable entry failure among a `Found` target list, as a
    /// message fragment.
    fn entry_failure_detail(
        view: &dyn crate::base_db::InputView,
        targets: &[crate::resolution::target::ModuleTarget],
    ) -> Option<String> {
        use hapx_project::package::EntryError;
        targets
            .iter()
            .filter_map(|target| match target {
                crate::resolution::target::ModuleTarget::Directory(dir) => Some(
                    crate::resolution::imports::package_entry_result_in(view, dir),
                ),
                crate::resolution::target::ModuleTarget::File(_) => None,
            })
            .find_map(|result| result.err())
            .map(|error| match error {
                EntryError::Corrupt { detail } => {
                    format!("its oh-package.json5 is not readable ({detail})")
                }
                EntryError::EscapesPackage { field, value } => {
                    format!("its `{field}` entry `{value}` escapes the package directory")
                }
                EntryError::NotInstalled => "it is not installed".to_string(),
                EntryError::Missing => "it has no resolvable entry".to_string(),
            })
    }

    fn undeclared_message(module: Option<&str>, name: &str) -> String {
        match module {
            Some(module) => {
                format!("module '{name}' is not declared in {module}/oh-package.json5")
            }
            None => format!(
                "package '{name}' is not declared in the importing package's oh-package.json5"
            ),
        }
    }

    fn declared_not_installed_message(module: Option<&str>, name: &str) -> String {
        match module {
            Some(module) => format!(
                "module '{name}' is declared in {module}/oh-package.json5 but is not installed"
            ),
            None => format!("declared package '{name}' is not installed"),
        }
    }

    /// The shared body of both resolution entries: every top-level item
    /// carrying a module specifier is resolved relative to `from_file`.
    fn resolution_diagnostics_at_path(
        snapshot: &AnalysisSnapshot,
        from_file: &Path,
        module: &Module,
    ) -> Vec<Diagnostic> {
        // A complete load answers from a **frozen** view: this stage must not
        // reach the provider for a project it has already read. Only the
        // incomplete case below needs the provider-backed view, and that read is
        // its documented, counted miss.
        let documents = snapshot.open_documents();
        let frozen_view = crate::base_db::LayeredView::frozen(&documents, snapshot.inputs());
        let provider_view;
        let view: &dyn crate::base_db::InputView = if dependency_facts_unproven(snapshot) {
            provider_view = snapshot.input_view();
            &provider_view
        } else {
            &frozen_view
        };
        // The importer's own configuration, never a project-wide union (issue
        // /): one module's copy of a name does not answer another
        // module's import, and a file inside an installed package resolves in
        // that package's own context.
        //
        // An **empty** frozen set means the load published no installed package
        // — a project with none, or a load the budget truncated before it
        // reached the root. Only the second still has one on disk, and this
        // stage is allowed that counted miss (the pre- behaviour) rather
        // than inventing a 4001. A genuinely published absence is in the frozen
        // set's inputs, so deriving adds no read for it: the layered view
        // answers the absence from the inputs.
        let frozen = snapshot.resolution_packages();
        let plan = snapshot.dependency_plan();
        let plan_usable = !plan.is_empty();
        let context = plan_usable.then(|| {
            plan.import_context(&snapshot.project, snapshot.resolution_packages(), from_file)
        });
        // A derived set is built **on demand**, the first time a bare specifier
        // fails against the frozen one. A complete load never needs it; an
        // editor that opened one file before any load pays exactly the miss its
        // import already is, and a file whose imports are all relative pays
        // nothing (the dependency facts are not consulted at all).
        let mut derived: Option<crate::resolution::packages::PackageSet> = None;
        fn index_for<'a>(
            packages: &'a crate::resolution::packages::PackageSet,
            project: &crate::project::model::ProjectModel,
            file: &Path,
        ) -> &'a crate::resolution::packages::PackageIndex {
            match project
                .module_for_file(file)
                .map(|module| module.name.as_str())
            {
                Some(module) => packages.index_of(module),
                None => packages
                    .index_for_file(file)
                    .unwrap_or_else(|| packages.index_of("")),
            }
        }
        // When the declared facts are known: the module's manifest was
        // published (or the file is inside a package whose context the plan
        // observed). An unpublished manifest is an incomplete load, not "this
        // module declares nothing" — the fallback mirrored for
        // declaredness, so a truncated load never emits a false 4004.
        let declared_known = context.is_some_and(|context| match context.visibility {
            ImportVisibility::Declared {
                module: Some(module),
                ..
            } => plan.declared_surface(module).manifest_published,
            ImportVisibility::Declared { module: None, .. } => true,
            ImportVisibility::Unrestricted => false,
        });
        // A module whose product/target selection is ambiguous has no served
        // configuration: the plan states the ambiguity instead of guessing a
        // union, and every bare import reports it.
        let ambiguous = context.and_then(|context| match context.visibility {
            ImportVisibility::Declared {
                module: Some(module),
                ..
            } => (plan.active_config(module).is_none() && plan.configs_of(module).next().is_some())
                .then_some(module),
            _ => None,
        });
        let mut out = Vec::new();
        for item in &module.items {
            let Some(specifier) = item.module_path() else {
                continue;
            };
            if !is_relative(specifier)
                && let Some(module) = ambiguous
            {
                let reason = plan
                    .selection_error()
                    .map(|error| error.message())
                    .unwrap_or_else(|| {
                        format!("module '{module}' has no single effective configuration")
                    });
                out.push(Diagnostic::new(
                    DiagnosticCode::ResolutionAmbiguousModule,
                    Severity::Error,
                    item.range,
                    format!("cannot resolve module '{specifier}': {reason}"),
                ));
                continue;
            }
            let mut probe = match context {
                Some(context) => resolve_import_scoped_probed_in(
                    view,
                    &snapshot.project,
                    &snapshot.sdk,
                    context,
                    specifier,
                    from_file,
                    item.range,
                ),
                None => resolve_import_probed_in(
                    view,
                    &snapshot.project,
                    &snapshot.sdk,
                    index_for(frozen, &snapshot.project, from_file),
                    specifier,
                    from_file,
                    item.range,
                ),
            };
            if matches!(probe.resolution, Ok(ImportResolution::NotFound(_)))
                && !is_relative(specifier)
                && frozen.is_empty()
                && dependency_facts_unproven(snapshot)
            {
                let provider = snapshot.input_view();
                let packages = derived.get_or_insert_with(|| {
                    crate::resolution::packages::PackageSet::for_resolution(
                        &snapshot.project,
                        &provider,
                    )
                });
                // The derived answer is only about **resolution** (the frozen
                // set was empty because the load was not a whole-project one).
                // Declaredness is a plan fact, so the original legality survives
                // the retry: dropping it would turn a declared-but-uninstalled
                // import (4005) into a bare 4001.
                let legality = probe.legality.clone();
                probe = resolve_import_probed_in(
                    &provider,
                    &snapshot.project,
                    &snapshot.sdk,
                    index_for(packages, &snapshot.project, from_file),
                    specifier,
                    from_file,
                    item.range,
                );
                probe.legality = legality;
            }
            match probe.resolution {
                Ok(ImportResolution::NotFound(_)) => {
                    // Relative specifiers refer to files; bare specifiers to
                    // modules (packages/SDK).
                    if is_relative(specifier) {
                        out.push(Diagnostic::new(
                            DiagnosticCode::ResolutionFileNotFound,
                            Severity::Error,
                            item.range,
                            format!("cannot resolve import '{specifier}'"),
                        ));
                    } else if declared_known {
                        // A truncated load may simply not have observed the
                        // install yet: a declared name is then *unknown*, not
                        // proven missing (the incomplete-load fallback).
                        if !snapshot.input_completeness().truncated
                            && let ImportLegality::DeclaredNotInstalled { module, name } =
                                &probe.legality
                        {
                            let message = match module.as_deref() {
                                Some(module)
                                    if plan.surface_for(module).is_some_and(|surface| {
                                        surface.from_root.contains(name)
                                    }) =>
                                {
                                    format!(
                                        "package '{name}' is declared in the project-root \
                                         oh-package.json5 but is not installed"
                                    )
                                }
                                _ => declared_not_installed_message(module.as_deref(), name),
                            };
                            out.push(Diagnostic::new(
                                DiagnosticCode::ResolutionDependencyNotInstalled,
                                Severity::Error,
                                item.range,
                                message,
                            ));
                            continue;
                        }
                        // Installed only for **another** module: not a typo, and
                        // not this module's dependency. Report the explicit
                        // dependency fact instead of a bare 4001.
                        let other_module_install =
                            context.and_then(|context| match context.visibility {
                                ImportVisibility::Declared {
                                    module: Some(module),
                                    ..
                                } => {
                                    let root = crate::resolution::packages::split_package_subpath(
                                        specifier,
                                    )
                                    .map(|(name, _)| name)
                                    .unwrap_or(specifier);
                                    let declared = plan
                                        .surface_for(module)
                                        .is_some_and(|surface| surface.contains(root));
                                    (!declared && plan.installed_in_other_module(module, root))
                                        .then_some((module, root))
                                }
                                _ => None,
                            });
                        if let Some((module, name)) = other_module_install {
                            // The code stays the resolution family's 4001
                            // (the name is not on this module's chain); the
                            // **message** carries the dependency semantic, so a
                            // consumer sees why it is not a typo.
                            out.push(Diagnostic::new(
                                DiagnosticCode::ResolutionModuleNotFound,
                                Severity::Error,
                                item.range,
                                format!(
                                    "module '{name}' is not declared in \
                                     {module}/oh-package.json5 (it is installed for another module)"
                                ),
                            ));
                            continue;
                        }
                        out.push(Diagnostic::new(
                            DiagnosticCode::ResolutionModuleNotFound,
                            Severity::Error,
                            item.range,
                            format!("cannot resolve module '{specifier}'"),
                        ));
                    } else {
                        out.push(Diagnostic::new(
                            DiagnosticCode::ResolutionModuleNotFound,
                            Severity::Error,
                            item.range,
                            format!("cannot resolve module '{specifier}'"),
                        ));
                    }
                }
                Ok(ImportResolution::Found(targets)) => {
                    // An installed package this module does not declare is a
                    // legal *navigation* answer (the reference resolves by
                    // installation) but not a legal import. This
                    // is the documented divergence: hapx keeps the target and
                    // adds an explicit dependency diagnostic.
                    if declared_known
                        && let ImportLegality::Undeclared { module, name } = &probe.legality
                    {
                        out.push(Diagnostic::new(
                            DiagnosticCode::ResolutionUndeclaredDependency,
                            Severity::Error,
                            item.range,
                            undeclared_message(module.as_deref(), name),
                        ));
                        continue;
                    }
                    // A package whose directory was found but whose entry cannot
                    // be established is a fact, not silence: name the reason
                    // (`types`/`main` escape, corrupt manifest, not installed)
                    // instead of accepting the import while navigation fails
                    if !targets.is_empty()
                        && targets
                            .iter()
                            .all(|target| target.resolve_entry(view).is_none())
                        && let Some(detail) = entry_failure_detail(view, &targets)
                    {
                        out.push(Diagnostic::new(
                            DiagnosticCode::ResolutionPackageEntryUnusable,
                            Severity::Error,
                            item.range,
                            format!("cannot resolve module '{specifier}': {detail}"),
                        ));
                    }
                }
                Ok(ImportResolution::Builtin) => {}
                Err(err) => {
                    out.push(Diagnostic::new(
                        DiagnosticCode::ResolutionModuleNotFound,
                        Severity::Error,
                        item.range,
                        err.message.clone(),
                    ));
                }
            }
        }
        out
    }

    /// ArkTS language restrictions (§13 stage 6, M1 subset).
    ///
    /// The typed half of this stage — `arkts-no-untyped-obj-literals`
    ///  — lives in
    /// [`crate::analysis::untyped_object_literals`] and is called beside this
    /// text scan in [`diagnostics`]; it reads the shared body map instead of
    /// the item spans.
    ///
    /// `any` and `unknown` are banned as explicit type annotations. This is a
    /// conservative, deterministic text scan over the parsed item spans (the
    /// M1 AST does not model type annotations yet):
    ///
    /// * a token `any`/`unknown` is reported when the last significant
    ///   character before it is one of `:`, `<`, `|`, `&` (annotation, generic
    ///   argument, union/intersection member);
    /// * string literals, template literals, and comments inside the span are
    ///   skipped, so `": any"` or `// : unknown` never fire;
    /// * the token must be a whole word and be followed by a type-ish
    ///   boundary (`, ; ) ] > } = : | & { [` or whitespace/end); a call
    ///   (`any(`), member access (`any.`), or identifier continuation
    ///   (`anything`) is not reported.
    ///
    /// Not covered (kept out to avoid false positives, documented): `any`
    /// after `extends`/`implements`, generic *type-parameter lists*
    /// (`<T extends any>` uses identifiers), and alias/ternary `? a : any`
    /// shapes, which need a real type parser.
    pub fn restriction_diagnostics(module: &Module, text: &str) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        let mut items = Vec::new();
        collect_items(&module.items, &mut items);
        for item in items {
            scan_item(item, text, &mut out);
        }
        out
    }

    /// ArkUI/component rules (§13 stage 7, M1 subset).
    ///
    /// Applied to every `struct`/`class`/function/member in the module,
    /// tracking whether an item sits at module/namespace scope ("global") or
    /// inside a declaration body.
    ///
    /// * any `struct` without a `build` method → `ArkUiStructMissingBuild`
    ///   (7001), error, anchored on the struct name (the reference's
    ///   `requireBuildFunction`, which is about the struct and not about its
    ///   decorators);
    /// * `@ReusableV2` without `@ComponentV2` →
    ///   `ArkUiReusableV2WithoutComponentV2` (7015), error, on the struct name;
    /// * a bare `@CustomDialog` struct without a `CustomDialogController`
    ///   property → `ArkUiCustomDialogMissingController` (7016), error, on the
    ///   struct name;
    /// * a `struct` carrying none of `@Component`, `@ComponentV2`,
    ///   `@CustomDialog` → `ArkUiMainStructMissingDecorators` (7003),
    ///   **warning**, on the struct name (the reference's
    ///   `mainStructMissingDecorators` is `severity: 2` unlike the error-level
    ///   rules);
    /// * a struct-level decorator outside the SDK API level's accept list →
    ///   `ArkUiStructNoCustomDecorator` (7013), **warning**, one report per
    ///   decorator, anchored on the whole decorator;
    /// * a `struct` carrying none of the six accepted struct decorators below
    ///   SDK API 12 → `ArkUiStructMissingDecoratorPreApi12` (7014), error (the
    ///   reference's `structMissingDecorator`, the pre-API-12 branch of 7011);
    /// * `@Entry`/`@Component` on a `class`, function, method, or field →
    ///   `ArkUiDecoratorOnNonStruct` (7005), anchored on each decorator;
    /// * more than one `@Entry` in the file → `ArkUiDuplicateEntry` (7006), on
    ///   **every** `@Entry` decorator;
    /// * a `struct` with more than one `build()` → `ArkUiDuplicateBuild`
    ///   (7007), on every `build()` member (message wording is Rust-authored;
    ///   the reference shares 7001's text — known leftover);
    /// * a `@Styles` function/method with formal parameters →
    ///   `ArkUiStylesWithParameters` (7008), on the declared name;
    /// * `@Extend` in a member position → `ArkUiExtendOutsideGlobalScope`
    ///   (7009), on the decorator;
    /// * a written `@Extend(...)` list whose top-level argument count is not
    ///   one → `ArkUiExtendArgumentCount` (7010), on the decorator.
    ///   `@AnimatableExtend` shares both rules with `@Extend`;
    /// * a `struct`'s `build()` with formal parameters →
    ///   `ArkUiBuildWithParameters` (7012), **one diagnostic per parameter**,
    ///   anchored on the exact parameter span;
    /// * a `struct` carrying none of the accepted struct decorators while
    ///   `compile_sdk_level` is at least 12 → `ArkUiStructMissingDecorator`
    ///   (7011), on the struct name (its pre-API-12 branch is 7014).
    ///
    /// `compile_sdk_level` is the reference linter's `compileSdkLevel` rule
    /// option: the SDK root's API level
    /// ([`crate::resolution::SdkModel::compile_sdk_level`]), never the
    /// project's `build-profile.json5` versions. Rules that do not need it
    /// ignore the argument; every API-gated rule (7011, 7013, 7014) stays
    /// silent while the level is unknown, because a reference session without
    /// readable SDK metadata reports nothing at all. The 7013 accept list grows
    /// with the level: `Entry, Preview, Component, CustomDialog, Reusable`
    /// below 12, `+ ComponentV2` from 12, `+ ReusableV2` from 16 and
    /// `+ InsightIntentPage` from 20. 7011 and 7014 are mutually exclusive by
    /// level (12+ / 11–).
    ///
    /// # Evidence
    ///
    /// The reference reports these rules with `source: "etsLint"` and the
    /// anchors above (probed against DevEco 26.0.0.821's standard LSP over the
    /// `minimal-valid` fixture). The probe matrices and per-case ids live in
    /// the batch's measurements, not here; the accepted/silent shapes are
    /// locked by `crates/arkts/lsp/tests/features/arkui.rs`:
    /// unknown or mismatched struct decorators, duplicate `@Entry`/`build`,
    /// `@Extend`/`@Styles` misuse, and one report per `build` parameter.
    /// `finalize` publishes co-occurring rules in its documented order (start
    /// offset, then code).
    ///
    /// Probe-confirmed deviations, deliberately not implemented:
    ///
    /// * a computed **identifier** key `[build]() {}` counts as a `build`
    ///   method in the reference; the M1 member AST records computed keys
    ///   without a name, so this stage reports the missing-build error there
    ///   (`"build"() {}` matches in both);
    /// * an **anonymous** `export default struct { … }` is anchored by the
    ///   reference on the whole struct node with an empty name; the Rust model
    ///   has no declaration-head span, so those shapes stay silent rather than
    ///   anchoring wrongly (named default exports are covered);
    /// * the field type for 7016 is read from the member's own source span by
    ///   [`field_type_text`]/[`is_custom_dialog_controller_type`], mirroring
    ///   the reference's syntactic check, because the M1 AST does not model
    ///   field type annotations; `@CustomDialog({...})`/`@CustomDialog()` are
    ///   never checked (the reference reads `decorator.name.name`);
    /// * `@Extend(Unknown)` (a non-component single argument) needs the SDK
    ///   component table, which the M1 model does not load.
    pub fn arkui_diagnostics(
        module: &Module,
        text: &str,
        compile_sdk_level: Option<u32>,
    ) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        let mut entries = Vec::new();
        collect_struct_entry_decorators(&module.items, &mut entries);
        if entries.len() > 1 {
            for decorator in entries {
                out.push(Diagnostic::new(
                    DiagnosticCode::ArkUiDuplicateEntry,
                    Severity::Error,
                    decorator.range,
                    "a page cannot contain more than one '@Entry' decorator",
                ));
            }
        }
        for item in &module.items {
            check_arkui_item(item, text, true, compile_sdk_level, &mut out);
        }
        out
    }

    /// The struct decorators the reference's `struct-missing-decorator` rule
    /// accepts (probe `whitelist-*`, `smd-*`, `b-11-*`): any one of them
    /// suppresses rule 7011 *and* its pre-API-12 form 7014, written with or
    /// without an argument list. Unknown decorators (`@Foo`, `@Observed`,
    /// `@AnimatableExtend(...)`) do not.
    const STRUCT_MISSING_DECORATOR_WHITELIST: &[&str] = &[
        "Entry",
        "Component",
        "Preview",
        "CustomDialog",
        "Reusable",
        "ComponentV2",
    ];

    /// The struct decorators that suppress `mainStructMissingDecorators`
    /// (7003; probe `a01`-`a30`, `b-*`): the three component decorators. The
    /// same fact decides component instance inheritance, so the list is owned
    /// by [`crate::analysis::arkui::COMPONENT_STRUCT_DECORATORS`] rather than
    /// duplicated here.
    const MAIN_STRUCT_DECORATORS: &[&str] = crate::analysis::arkui::COMPONENT_STRUCT_DECORATORS;

    /// First SDK API level at which the reference reports rule 7011 under the
    /// `structMissingDecoratorAPI12` id instead of the legacy 7014 id (probe:
    /// API 11 → `structMissingDecorator`, API 12 → `structMissingDecoratorAPI12`).
    const STRUCT_DECORATOR_API_LEVEL: u32 = 12;

    /// API levels at which `struct-no-custom-decorator` grows its accept list
    /// by `@ComponentV2`, `@ReusableV2`, and `@InsightIntentPage` (probe
    /// `b-11-*`…`b-20-*`, `d-13`/`d-15`/`d-19`).
    const CUSTOM_DECORATOR_COMPONENT_V2_LEVEL: u32 = 12;
    const CUSTOM_DECORATOR_REUSABLE_V2_LEVEL: u32 = 16;
    const CUSTOM_DECORATOR_INSIGHT_INTENT_PAGE_LEVEL: u32 = 20;

    /// The struct decorators `struct-no-custom-decorator` accepts at `level`,
    /// in the reference's own list order (bundle `N9e`/`M9e`/`R9e`/`Bsr`).
    fn accepted_struct_decorators(level: u32) -> &'static [&'static str] {
        const UP_TO_API12: &[&str] = &["Entry", "Preview", "Component", "CustomDialog", "Reusable"];
        const UP_TO_API16: &[&str] = &[
            "Entry",
            "Preview",
            "Component",
            "CustomDialog",
            "Reusable",
            "ComponentV2",
        ];
        const UP_TO_API20: &[&str] = &[
            "Entry",
            "Preview",
            "Component",
            "CustomDialog",
            "Reusable",
            "ComponentV2",
            "ReusableV2",
        ];
        const FROM_API20: &[&str] = &[
            "Entry",
            "Preview",
            "Component",
            "CustomDialog",
            "Reusable",
            "ComponentV2",
            "ReusableV2",
            "InsightIntentPage",
        ];
        if level < CUSTOM_DECORATOR_COMPONENT_V2_LEVEL {
            UP_TO_API12
        } else if level < CUSTOM_DECORATOR_REUSABLE_V2_LEVEL {
            UP_TO_API16
        } else if level < CUSTOM_DECORATOR_INSIGHT_INTENT_PAGE_LEVEL {
            UP_TO_API20
        } else {
            FROM_API20
        }
    }

    /// Reference message of `noParamsForBuildFunction` (probe `nb-02`).
    const BUILD_PARAMETERS_MESSAGE: &str = "The 'build' method can not have arguments.";

    // -- helpers ------------------------------------------------------------

    /// Flatten an item tree (spans nest, so scanning every item can overlap;
    /// the pipeline's `finalize` deduplicates identical reports).
    fn collect_items<'a>(items: &'a [Item], out: &mut Vec<&'a Item>) {
        for item in items {
            out.push(item);
            collect_items(&item.members, out);
        }
    }

    fn scan_item(item: &Item, text: &str, out: &mut Vec<Diagnostic>) {
        let base = u32::from(item.range.start()) as usize;
        let end = (u32::from(item.range.end()) as usize).min(text.len());
        if base >= end || base >= text.len() {
            return;
        }
        scan_type_tokens(&text[base..end], base, out);
    }

    /// Byte-level scan of one item span; see [`stages::restriction_diagnostics`]
    /// for the covered positions.
    fn scan_type_tokens(slice: &str, base: usize, out: &mut Vec<Diagnostic>) {
        let bytes = slice.as_bytes();
        let mut i = 0usize;
        // Last significant (non-whitespace) byte outside strings/comments.
        let mut last: Option<u8> = None;
        while i < bytes.len() {
            match bytes[i] {
                b'"' | b'\'' => {
                    let quote = bytes[i];
                    i = skip_string(bytes, i, quote);
                    last = Some(quote);
                }
                b'`' => {
                    i = skip_template(bytes, i);
                    last = Some(b'`');
                }
                b'/' if bytes.get(i + 1) == Some(&b'/') => {
                    i = skip_line_comment(bytes, i);
                    last = Some(b'/');
                }
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    i = skip_block_comment(bytes, i);
                    last = Some(b'/');
                }
                byte if is_ident_start(byte) => {
                    let start = i;
                    while i < bytes.len() && is_ident_continue(bytes[i]) {
                        i += 1;
                    }
                    let word = &slice[start..i];
                    if (word == "any" || word == "unknown")
                        && is_type_position(last)
                        && is_type_follow(bytes, i)
                    {
                        out.push(Diagnostic::new(
                            if word == "any" {
                                DiagnosticCode::RestrictionExplicitAny
                            } else {
                                DiagnosticCode::RestrictionUnknownType
                            },
                            Severity::Error,
                            TextRange::new(
                                ((base + start).min(u32::MAX as usize) as u32).into(),
                                ((base + i).min(u32::MAX as usize) as u32).into(),
                            ),
                            if word == "any" {
                                "explicit use of 'any' type is not allowed in ArkTS"
                            } else {
                                "explicit use of 'unknown' type is not allowed in ArkTS"
                            },
                        ));
                    }
                    last = bytes.get(i - 1).copied();
                }
                byte if byte.is_ascii_whitespace() => i += 1,
                byte => {
                    last = Some(byte);
                    i += 1;
                }
            }
        }
    }

    fn is_ident_start(byte: u8) -> bool {
        byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
    }

    fn is_ident_continue(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
    }

    /// Whether `last` (the preceding significant byte) puts us in a type
    /// position: annotation `:`, generic argument `<`, union/intersection
    /// member `|`/`&`. `=>` is excluded because it ends in `>`, which is not
    /// in the set.
    fn is_type_position(last: Option<u8>) -> bool {
        matches!(last, Some(b':' | b'<' | b'|' | b'&'))
    }

    /// The token must be followed by a type-ish boundary; anything else (a
    /// call, member access, identifier continuation, ...) is not reported.
    fn is_type_follow(bytes: &[u8], i: usize) -> bool {
        match bytes.get(i) {
            None => true,
            Some(&byte) => {
                byte.is_ascii_whitespace()
                    || matches!(
                        byte,
                        b',' | b';'
                            | b')'
                            | b']'
                            | b'>'
                            | b'}'
                            | b'='
                            | b':'
                            | b'|'
                            | b'&'
                            | b'{'
                            | b'['
                    )
            }
        }
    }

    /// Skip a `"`/`'` string starting at the opening quote; returns the index
    /// just past the closing quote (or the end when unterminated).
    fn skip_string(bytes: &[u8], mut i: usize, quote: u8) -> usize {
        i += 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i = (i + 2).min(bytes.len()),
                byte if byte == quote => return i + 1,
                _ => i += 1,
            }
        }
        bytes.len()
    }

    /// Skip a backtick template starting at the opening backtick. Templates
    /// are lexed as opaque spans; escapes are honored so an escaped backtick
    /// does not terminate early.
    fn skip_template(bytes: &[u8], mut i: usize) -> usize {
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i = (i + 2).min(bytes.len()),
                b'`' => return i + 1,
                _ => i += 1,
            }
        }
        bytes.len()
    }

    fn skip_line_comment(bytes: &[u8], i: usize) -> usize {
        bytes[i..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map(|offset| i + offset + 1)
            .unwrap_or(bytes.len())
    }

    fn skip_block_comment(bytes: &[u8], i: usize) -> usize {
        let mut j = i + 2;
        while j < bytes.len() {
            if bytes[j] == b'*' && bytes.get(j + 1) == Some(&b'/') {
                return j + 2;
            }
            j += 1;
        }
        bytes.len()
    }

    /// Collect the `@Entry` decorators of every `struct` in an item tree, in
    /// source order. The reference's `duplicateEntry` rule counts only
    /// struct-level decorators: a misplaced `@Entry` on a class/function/
    /// field/member is the `decoratorsSupportedOnStructOnly` rule's business
    /// and must not turn a valid `@Entry @Component struct` into a duplicate
    /// page entry (probe: `entry_field_plus_struct_entry` and
    /// `entry_class_plus_struct_entry` report only the non-struct anchor).
    fn collect_struct_entry_decorators<'a>(items: &'a [Item], out: &mut Vec<&'a Decorator>) {
        for item in items {
            if item.kind == ItemKind::Struct {
                out.extend(item.decorators.iter().filter(|d| d.name == "Entry"));
            }
            collect_struct_entry_decorators(&item.members, out);
        }
    }

    /// The DevEco ArkUI rules for one item. `global` is true at module and
    /// namespace scope; every other descendant is a member/body item.
    /// `compile_sdk_level` is the SDK-derived API level gate (7011).
    fn check_arkui_item(
        item: &Item,
        text: &str,
        global: bool,
        compile_sdk_level: Option<u32>,
        out: &mut Vec<Diagnostic>,
    ) {
        if item.kind == ItemKind::Struct
            && item.is_export
            && compile_sdk_level.is_some_and(|level| level >= 10)
        {
            for decorator in item
                .decorators
                .iter()
                .filter(|decorator| decorator.name == "Entry")
            {
                out.push(Diagnostic::new(
                    DiagnosticCode::ArkUiEntryStructExported,
                    Severity::Warning,
                    decorator.range,
                    "It's not a recommended way to export struct with '@Entry' decorator, which may cause ACE Engine error in component preview mode.",
                ));
            }
        }
        if item.kind == ItemKind::Struct
            && let Some(name) = item.name.as_deref()
        {
            let name_range = item.name_range.unwrap_or(item.range);
            let builds: Vec<&Item> = item
                .members
                .iter()
                .filter(|member| {
                    member.kind == ItemKind::Function && member.name.as_deref() == Some("build")
                })
                .collect();
            // 7001: `require-build-function` (error). The reference fires it
            // for every struct without a `build` *method*, whatever
            // decorators the struct carries and whatever the API level
            // (probe `e01`-`e25`); only `duplicateBuild` replaces it when
            // there is more than one.
            if builds.is_empty() {
                out.push(Diagnostic::new(
                    DiagnosticCode::ArkUiStructMissingBuild,
                    Severity::Error,
                    name_range,
                    format!(
                        "The struct '{name}' must have at least and at most one 'build' method."
                    ),
                ));
            }
            // 7003: `main-struct-missing-decorators` (warning). The
            // reference fires it for every struct without one of the three
            // component decorators, whatever else the struct carries and
            // independently of the API level (probe `a01`-`a30`, `b-*`);
            // severity 2 unlike every other rule here.
            if !item
                .decorators
                .iter()
                .any(|decorator| MAIN_STRUCT_DECORATORS.contains(&decorator.name.as_str()))
            {
                out.push(Diagnostic::new(
                    DiagnosticCode::ArkUiMainStructMissingDecorators,
                    Severity::Warning,
                    name_range,
                    format!(
                        "Decorator '@Component', '@ComponentV2', or '@CustomDialog' is missing for struct '{name}'."
                    ),
                ));
            }
            if builds.len() > 1 {
                for build in &builds {
                    out.push(Diagnostic::new(
                        DiagnosticCode::ArkUiDuplicateBuild,
                        Severity::Error,
                        build.range,
                        format!("struct '{name}' must have at most one build() method"),
                    ));
                }
            }
            // 7012: one report per formal parameter of every `build` method,
            // anchored on the parameter span the parser recorded (probe
            // `nb-02`..`nb-22`). The rule is about the struct member, so it
            // fires regardless of the struct's decorators.
            for build in &builds {
                if let Some(signature) = build.signature.as_ref() {
                    for parameter in &signature.parameters {
                        out.push(Diagnostic::new(
                            DiagnosticCode::ArkUiBuildWithParameters,
                            Severity::Error,
                            parameter.range,
                            BUILD_PARAMETERS_MESSAGE,
                        ));
                    }
                }
            }
            // 7011/7014: the reference's `struct-missing-decorator` rule,
            // whose id and message switch at API 12 (probe `api-bare`,
            // `b-11-bare`, `whitelist-*`). The two branches are mutually
            // exclusive; an unknown API level stays silent because a
            // reference session without readable SDK metadata reports
            // nothing at all.
            if let Some(level) = compile_sdk_level
                && !item.decorators.iter().any(|decorator| {
                    STRUCT_MISSING_DECORATOR_WHITELIST.contains(&decorator.name.as_str())
                })
            {
                let (code, message) = if level >= STRUCT_DECORATOR_API_LEVEL {
                    (
                        DiagnosticCode::ArkUiStructMissingDecorator,
                        format!(
                            "Decorator '@Component', '@ComponentV2', or '@CustomDialog' is missing for struct '{name}'."
                        ),
                    )
                } else {
                    (
                        DiagnosticCode::ArkUiStructMissingDecoratorPreApi12,
                        format!(
                            "Decorator '@Component' or '@CustomDialog' is missing for struct '{name}'."
                        ),
                    )
                };
                out.push(Diagnostic::new(code, Severity::Error, name_range, message));
            }
            // 7013: `struct-no-custom-decorator` (warning), one report per
            // struct-level decorator outside the SDK API level's accept list,
            // anchored on the decorator itself (probe `a05`-`a09`, `a30`,
            // `b-*`).
            if let Some(level) = compile_sdk_level {
                let accepted = accepted_struct_decorators(level);
                for decorator in &item.decorators {
                    if !accepted.contains(&decorator.name.as_str()) {
                        out.push(Diagnostic::new(
                            DiagnosticCode::ArkUiStructNoCustomDecorator,
                            Severity::Warning,
                            decorator.range,
                            format!("The struct '{name}' use invalid decorator."),
                        ));
                    }
                }
            }
            // 7015: `@ReusableV2` without `@ComponentV2` (probe `f01`-`f13`),
            // anchored on the struct name. The reference never consults the
            // SDK API level here.
            if item.has_decorator("ReusableV2") && !item.has_decorator("ComponentV2") {
                out.push(Diagnostic::new(
                    DiagnosticCode::ArkUiReusableV2WithoutComponentV2,
                    Severity::Error,
                    name_range,
                    "@ReusableV2 is only applicable to custom components decorated by @ComponentV2.",
                ));
            }
            // 7016: a bare `@CustomDialog` struct needs a property whose
            // declared type is `CustomDialogController` (probe `g01`-`g20`).
            // The reference reads `decorator.name.name`, which only exists for
            // the bare decorator form, so the CallExpression spellings
            // `@CustomDialog(...)`/`@CustomDialog()` are never checked.
            if item.decorators.iter().any(|decorator| {
                decorator.name == "CustomDialog" && !decorator_is_called(text, decorator)
            }) && !item.members.iter().any(|member| {
                member.kind == ItemKind::Field
                    && member.name.is_some()
                    && field_type_text(text, member).is_some_and(is_custom_dialog_controller_type)
            }) {
                out.push(Diagnostic::new(
                    DiagnosticCode::ArkUiCustomDialogMissingController,
                    Severity::Error,
                    name_range,
                    "The '@CustomDialog' decorated custom component must contain a property of the CustomDialogController type.",
                ));
            }
        }

        // The struct-only decorators on any other declaration, member, or
        // field: the reference only checks class-like, function-like, and
        // property nodes (variables, interfaces, enums, namespaces and type
        // aliases stay silent).
        if matches!(
            item.kind,
            ItemKind::Class | ItemKind::Function | ItemKind::Field
        ) {
            for decorator in &item.decorators {
                if decorator.name == "Entry" || decorator.name == "Component" {
                    out.push(Diagnostic::new(
                        DiagnosticCode::ArkUiDecoratorOnNonStruct,
                        Severity::Error,
                        decorator.range,
                        format!(
                            "the '@{}' decorator can only be used with 'struct'",
                            decorator.name
                        ),
                    ));
                }
            }
        }

        if item.kind == ItemKind::Function {
            if item.has_decorator("Styles")
                && item
                    .signature
                    .as_ref()
                    .is_some_and(|signature| !signature.parameters.is_empty())
            {
                out.push(Diagnostic::new(
                    DiagnosticCode::ArkUiStylesWithParameters,
                    Severity::Error,
                    item.name_range.unwrap_or(item.range),
                    "'@Styles' decorated functions and methods cannot have arguments",
                ));
            }
            for decorator in &item.decorators {
                // The reference applies both rules to `@AnimatableExtend`
                // exactly like `@Extend` (probe: `animatable_two_args` →
                // `multipleComponentsDecorated`, `animatable_method` →
                // `invalidExtendDecorator`, `animatable_empty` →
                // `multipleComponentsDecorated`).
                if !matches!(decorator.name.as_str(), "Extend" | "AnimatableExtend") {
                    continue;
                }
                if !global {
                    out.push(Diagnostic::new(
                        DiagnosticCode::ArkUiExtendOutsideGlobalScope,
                        Severity::Error,
                        decorator.range,
                        format!(
                            "use the '@{}' decorator only in the global scope",
                            decorator.name
                        ),
                    ));
                } else if decorator_argument_count(text, decorator.range)
                    .is_some_and(|count| count != 1)
                {
                    out.push(Diagnostic::new(
                        DiagnosticCode::ArkUiExtendArgumentCount,
                        Severity::Error,
                        decorator.range,
                        format!(
                            "'@{}' must have exactly one component argument",
                            decorator.name
                        ),
                    ));
                }
            }
        }

        // Namespace contents are a scope, not a body: their declarations stay
        // at global scope for the `@Extend` rule.
        let child_global = item.kind == ItemKind::Namespace;
        for child in &item.members {
            check_arkui_item(child, text, child_global, compile_sdk_level, out);
        }
    }

    /// Whether the decorator was written in call form (`@Foo(...)`), which is
    /// how the reference distinguishes `@CustomDialog` from
    /// `@CustomDialog({...})` (the latter has no `decorator.name.name`).
    fn decorator_is_called(text: &str, decorator: &Decorator) -> bool {
        text.get(usize::from(decorator.range.start())..usize::from(decorator.range.end()))
            .is_some_and(|slice| slice.contains('('))
    }

    /// The declared type of a field member written as `name: Type`, extracted
    /// from the member's own source span: the first `:` outside
    /// brackets/strings/comments up to the first top-level `=`, `;`, or the
    /// end of the span. The M1 AST does not model field type annotations, so
    /// this is the bounded token view of the member the CSP already parsed.
    fn field_type_text<'a>(text: &'a str, member: &Item) -> Option<&'a str> {
        let slice = text.get(usize::from(member.range.start())..usize::from(member.range.end()))?;
        let bytes = slice.as_bytes();
        let mut index = 0usize;
        let mut depth = 0i32;
        let mut colon = None;
        while index < bytes.len() {
            match bytes[index] {
                b'"' | b'\'' | b'`' => {
                    let quote = bytes[index];
                    index += 1;
                    while index < bytes.len() {
                        match bytes[index] {
                            b'\\' => index = (index + 2).min(bytes.len()),
                            byte if byte == quote => {
                                index += 1;
                                break;
                            }
                            _ => index += 1,
                        }
                    }
                }
                b'/' if bytes.get(index + 1) == Some(&b'/') => {
                    index = skip_line_comment(bytes, index);
                }
                b'/' if bytes.get(index + 1) == Some(&b'*') => {
                    index = skip_block_comment(bytes, index);
                }
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    index += 1;
                }
                b')' | b']' | b'}' => {
                    depth -= 1;
                    index += 1;
                }
                b':' if depth == 0 => {
                    colon = Some(index + 1);
                    index += 1;
                }
                b'=' | b';' if depth == 0 => break,
                _ => index += 1,
            }
        }
        let start = colon?;
        let end = index.max(start);
        slice.get(start..end).map(str::trim)
    }

    /// The reference's controller-type check: the annotation must be a plain
    /// `TSTypeReference` whose type name is the identifier
    /// `CustomDialogController`. Generic arguments are part of that node and
    /// therefore accepted; arrays, unions, qualified names (`lib.X`) and
    /// aliases are not (probe `g05`/`g08`/`g16`/`g19`/`g20`).
    fn is_custom_dialog_controller_type(type_text: &str) -> bool {
        let type_text = type_text.trim();
        let Some(rest) = type_text.strip_prefix("CustomDialogController") else {
            return false;
        };
        let rest = rest.trim_start();
        rest.is_empty() || (rest.starts_with('<') && rest.ends_with('>'))
    }

    /// The top-level argument count of a written decorator argument list, or
    /// `None` when the decorator was written without parentheses (`@Extend`
    /// is silent in the reference; `@Extend()` is reported). String/template
    /// contents and nested brackets are skipped, so a comma inside an
    /// argument never splits it.
    fn decorator_argument_count(text: &str, range: TextRange) -> Option<usize> {
        let slice = text.get(usize::from(range.start())..usize::from(range.end()))?;
        let open = slice.find('(')?;
        let close = slice.rfind(')')?;
        if close <= open {
            return Some(0);
        }
        let bytes = &slice.as_bytes()[open + 1..close];
        let mut index = 0usize;
        let mut depth = 0i32;
        let mut count = 0usize;
        let mut has_content = false;
        while index < bytes.len() {
            match bytes[index] {
                quote @ (b'"' | b'\'' | b'`') => {
                    has_content = true;
                    index += 1;
                    while index < bytes.len() {
                        match bytes[index] {
                            b'\\' => index = (index + 2).min(bytes.len()),
                            byte if byte == quote => {
                                index += 1;
                                break;
                            }
                            _ => index += 1,
                        }
                    }
                }
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    has_content = true;
                    index += 1;
                }
                b')' | b']' | b'}' => {
                    depth -= 1;
                    index += 1;
                }
                b',' if depth == 0 => {
                    if has_content {
                        count += 1;
                    }
                    has_content = false;
                    index += 1;
                }
                byte if byte.is_ascii_whitespace() => index += 1,
                _ => {
                    has_content = true;
                    index += 1;
                }
            }
        }
        if has_content {
            count += 1;
        }
        Some(count)
    }
}
