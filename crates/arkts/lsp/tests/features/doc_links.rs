//! the JSDoc inline-link model and its resolution.
//!
//! The model has two halves, and both are pinned here against fixtures rather
//! than against prose:
//!
//! * **the pure parser** ([`parse_links`]) is driven with raw file text, so
//!   every reported span is sliced back out of that text and compared with the
//!   bytes the author wrote — which is what makes an adjacent pair, a CRLF
//!   file, a multi-line comment, a CJK/emoji prefix and a malformed tag
//!   checkable rather than asserted by eye;
//! * **the resolution** runs over a hermetic temporary project and SDK
//!   (`SdkFixture`) with a **recording provider** (`MemLoaderIo`), so the
//!   `./@ohos.uri:uri` shape — a declaration module plus a symbol, not a URI —
//!   is resolved against a real `declare namespace uri { … } export default
//!   uri;` declaration, and the zero-IO and reuse claims are measured rather
//!   than claimed.
//!
//! Every acceptance item of the issue has a named test here: the exact
//! `./@ohos.uri:uri` resolution and the same-named local symbol are
//! `the_default_exported_namespace_and_its_members_resolve` and
//! `the_declaration_module_outranks_a_same_named_local_symbol`; the byte ranges
//! are the `parser` group; resolved/URL/unresolved/unsupported is
//! `url_and_scheme_targets_name_no_declaration` plus
//! `unresolved_targets_are_reported_and_never_fabricated`; and reuse,
//! invalidation and zero IO are
//! `a_snapshot_reuses_one_index_for_every_consumer`,
//! `an_edited_comment_is_never_answered_from_the_previous_parse`,
//! `a_reloaded_sdk_declaration_is_never_answered_from_the_previous_identity`,
//! `a_closed_overlay_leaves_no_index_for_a_file_no_input_publishes` and
//! `a_doc_link_query_performs_no_provider_reads`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::doc_links::{
    DocLinkDecl, DocLinkEntry, DocLinkIndex, DocLinkOutcome, DocLinkPart, DocLinkTarget, DocSource,
    DocTypeOutcome, DocTypeTag, InlineTagKind, MAX_DOC_LINKS_PER_FILE,
    MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT, UnresolvedReason, parse_links, render_docs_linked,
};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::sdk_surface::{DocMarkup, extract_doc};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::references::references;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ast::ItemKind;
use arkts_lsp::text::{Document, TextRange, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::{position_of, range_of};
use arkts_lsp_test_support::sdk_fixture::{Materialized, SdkFixture};

// ------------------------------------------------------------------ fixture

/// The SDK declaration the resolution tests link into: the shape every real
/// `@ohos.*` module declaration has — a namespace published through
/// `export default`.
const URI_DECL: &str = "\
/**
 * Uniform Resource Identifier.
 * {@link ./@ohos.uri:uri} is this namespace.
 */
declare namespace uri {
  /**
   * The parsed URI.
   * {@link ./@ohos.uri:URI} is this interface.
   */
  interface URI {
    toString(): string;
  }
  /**
   * Parse a URI.
   * {@link https://example.com/parse|the parse docs}
   */
  function parse(value: string): URI;
}
export default uri;
";

/// A module whose directly exported name and whose default namespace both
/// declare `dup`: the one genuine ambiguity the resolver refuses to choose in.
const DUP_DECL: &str = "\
export declare const dup: number;
declare namespace dupSpace {
  const dup: number;
}
export default dupSpace;
";

/// A cyclic import-forward pair (the `@kit.*` barrel shape): resolving `thing`
/// through either end revisits the other and must stop, not guess.
const CYCLE_A_DECL: &str = "import { thing } from './@ohos.cycle.b';\nexport { thing };\n";
const CYCLE_B_DECL: &str = "import { thing } from './@ohos.cycle.a';\nexport { thing };\n";

const AMBIENT_TYPES_DECL_REL: &str = "openharmony/ets/component/type_refs.d.ts";
const HMS_SAME_NAME_REL: &str = "hms/ets/api/@hms.same-name.d.ts";
const HMS_SAME_NAME: &str = "declare const sameNameUse: ResourceStr;\n";
const AMBIENT_TYPES_DECL: &str = "\
declare interface Color {}
declare interface PageResource {}
declare interface ResourceStr {}
declare interface Known {}
declare interface Nullable<T> {}
declare interface ErrorInfo {}
declare interface BusinessError {}
declare interface ImportedThing {}
/** See {@link ArkUI.Navigation}. */
declare namespace ArkUI {
  interface Navigation {}
}
";

const STANDARD_LIB_REL: &str =
    "openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib/lib.es5.d.ts";
const STANDARD_LIB: &str = "\
interface Array<T> {}
interface Promise<T> {}
declare var Promise: {
  resolve(): Promise<never>;
};
";

const URI_DECL_REL: &str = "openharmony/ets/api/@ohos.uri.d.ts";
const DUP_DECL_REL: &str = "openharmony/ets/api/@ohos.dup.d.ts";
const CYCLE_A_REL: &str = "openharmony/ets/api/@ohos.cycle.a.d.ts";
const CYCLE_B_REL: &str = "openharmony/ets/api/@ohos.cycle.b.d.ts";

/// The page that carries the comments under test. The `declare namespace uri`
/// is the **same-named local symbol** the `module:symbol` spelling must ignore:
/// the link names the SDK module, so nothing about the local name may answer
/// for it.
const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
const PAGE: &str = "\
declare namespace uri {
  const local: number;
}
export const localName = 1;
/**
 * {@link ./@ohos.uri:uri} is the namespace, {@link ./@ohos.uri:URI} is its
 * interface, and {@link ./@ohos.uri:uri.URI|the URI interface} is the same
 * one written qualified.
 *
 * The unresolved shapes: {@link ./@ohos.dup:dup} is ambiguous,
 * {@link ./@ohos.cycle.a:thing} re-exports in a cycle,
 * {@link ./@ohos.missing:thing} names no module at all, and
 * {@link ./@ohos.uri:Nothing} names no member of this one.
 *
 * The project shapes: {@link ./Utils:util} is a declaration of a sibling
 * module and {@link ./Barrel:util} the same declaration through a re-export.
 *
 * The non-symbol shapes: {@link https://example.com/uri|docs} is a URL,
 * {@link javascript:alert(1)} is a scheme the model refuses, and
 * {@link localName} is a name of this very file.
 */
export const page = 1;
";

/// A second file whose only job is to import `@ohos.uri`, so an ordinary
/// project load publishes the SDK declaration the links above resolve into.
const USE_REL: &str = "entry/src/main/ets/pages/Use.ets";
const USE: &str = "import uri from '@ohos.uri';\nexport const used = uri;\n";

/// A project declaration and the barrel that re-exports it, so a link can name
/// a project module's own export and the same declaration through a re-export.
const UTILS_REL: &str = "entry/src/main/ets/pages/Utils.ets";
const UTILS: &str = "export const util = 1;\n";
const BARREL_REL: &str = "entry/src/main/ets/pages/Barrel.ets";
const BARREL: &str = "export { util } from './Utils';\n";

const TYPE_REFS_REL: &str = "entry/src/main/ets/pages/TypeRefs.ets";
const IMPORTED_TYPE_REL: &str = "entry/src/main/ets/pages/ImportedType.ets";
const IMPORTED_TYPE: &str = "export interface ImportedThing {}\n";
const TYPE_REFS: &str = "\
export interface ProjectType {}
export interface ImportedThing {}
export namespace ProjectNs {
  export interface Nested {}
}
/**
 * @param {Nullable<Color | PageResource>} value
 * @returns {Promise<ProjectType>}
 * @type {Array<ResourceStr>}
 * @typedef {ProjectNs.Nested} ProjectNested
 * @template T extends Known
 * @throws {BusinessError}
 * @param {import('./ImportedType').ImportedThing} imported
 * @param {import('./MissingType').ImportedThing} missing
 */
export declare function documented(value: Nullable<Color | PageResource>): Promise<ProjectType>;
/**
 * @template TemplateType
 * @returns {TemplateType}
 */
export declare function identity<TemplateType>(
  value: TemplateType
): TemplateType;
/**
 * See {@link PageResource#apply(value: string)}.
 */
export declare const linkedPage: number;
export const resolvedPromise = Promise.resolve();
";

const TYPE_NEGATIVES_REL: &str = "entry/src/main/ets/pages/TypeNegatives.ets";
const TYPE_NEGATIVES: &str = "\
/**
 * Prose mentions Promise and https://example.com/Array.
 * @param {https://example.com/Color} url
 * @returns {\"PageResource\"} quoted
 * @type {Array<Unknown} malformed
 * @typedef {ErrorInfo[]=} KnownErrors
 * ```ets
 * @param {ResourceStr} fenced
 * ```
 */
export declare const negatives: number;
";

const TYPE_SHADOW_REL: &str = "entry/src/main/ets/pages/TypeShadow.ets";
const TYPE_SHADOW: &str = "\
interface Color {}
/** @param {Color} value */
export declare function shadowed(value: Color): void;
";

const TYPE_VERSIONED_REL: &str = "entry/src/main/ets/pages/TypeVersioned.ets";
const TYPE_VERSIONED: &str = "\
/** @param {Color} older */
/**
 * @param {Color} current
 * {@link ./TypeRefs:ProjectType}
 */
export declare function versioned(value: Color): void;
";

const ALIAS_TARGET_REL: &str = "entry/src/main/ets/pages/AliasTarget.ets";
const ALIAS_TARGET: &str = "/** {@link Original} */\nexport interface Original {}\n";
const ALIAS_BRIDGE_REL: &str = "entry/src/main/ets/pages/AliasBridge.ets";
const ALIAS_BRIDGE: &str = "export { Original as BridgeAlias } from './AliasTarget';\n";
const ALIAS_USE_REL: &str = "entry/src/main/ets/pages/AliasUse.ets";
const ALIAS_USE: &str = "\
import { Original as DirectAlias } from './AliasTarget';
import { BridgeAlias as CrossAlias } from './AliasBridge';
/** @param {DirectAlias} direct */
export declare function direct(value: DirectAlias): void;
/** @param {CrossAlias} cross */
export declare function crossFile(value: CrossAlias): void;
";
const ALIAS_SAME_SPELLING_REL: &str = "entry/src/main/ets/pages/AliasSameSpelling.ets";
const ALIAS_SAME_SPELLING: &str = "export interface DirectAlias {}\n";

const TYPE_BUDGET_REL: &str = "entry/src/main/ets/pages/TypeBudget.ets";

fn type_budget_text() -> String {
    let union = (0..=MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT)
        .map(|index| format!("Overflow{index}"))
        .collect::<Vec<_>>()
        .join(" | ");
    format!(
        "/**\n * @type {{{union}}}\n */\nexport declare function overflowing(): void;\n\
         /**\n * @param {{BusinessError}} after\n */\nexport declare function after(): void;\n"
    )
}

/// One hermetic session: the materialized fixture, the recording provider every
/// read goes through, and the host that owns the published inputs.
struct Session {
    host: AnalysisHost,
    io: Arc<MemLoaderIo>,
    materialized: Materialized,
}

impl Session {
    fn start() -> Session {
        Session::start_with(URI_DECL)
    }

    fn start_with_budget() -> Session {
        let fixture = Self::fixture(URI_DECL).project_file(TYPE_BUDGET_REL, type_budget_text());
        Self::start_fixture(fixture)
    }

    /// A session whose `@ohos.uri.d.ts` holds `uri_decl`, so a reload can be
    /// observed as a changed declaration identity rather than assumed.
    fn start_with(uri_decl: &str) -> Session {
        Self::start_fixture(Self::fixture(uri_decl))
    }

    fn fixture(uri_decl: &str) -> SdkFixture {
        SdkFixture::new()
            .sdk_file(URI_DECL_REL, uri_decl)
            .sdk_file(DUP_DECL_REL, DUP_DECL)
            .sdk_file(CYCLE_A_REL, CYCLE_A_DECL)
            .sdk_file(CYCLE_B_REL, CYCLE_B_DECL)
            .sdk_file(AMBIENT_TYPES_DECL_REL, AMBIENT_TYPES_DECL)
            .sdk_file(HMS_SAME_NAME_REL, HMS_SAME_NAME)
            .sdk_file(STANDARD_LIB_REL, STANDARD_LIB)
            .project_file(PAGE_REL, PAGE)
            .project_file(USE_REL, USE)
            .project_file(UTILS_REL, UTILS)
            .project_file(BARREL_REL, BARREL)
            .project_file(TYPE_REFS_REL, TYPE_REFS)
            .project_file(IMPORTED_TYPE_REL, IMPORTED_TYPE)
            .project_file(TYPE_NEGATIVES_REL, TYPE_NEGATIVES)
            .project_file(TYPE_SHADOW_REL, TYPE_SHADOW)
            .project_file(TYPE_VERSIONED_REL, TYPE_VERSIONED)
    }

    fn start_fixture(fixture: SdkFixture) -> Session {
        let materialized = fixture.materialize().expect("the fixture materializes");
        let io = materialized.mem_io();
        let project = Arc::new(
            ProjectModel::discover_with_error(&materialized.project_root)
                .expect("the fixture project discovers"),
        );
        let sdk = Arc::new(SdkModel::load(io.as_ref(), materialized.sdk_root.clone()));
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the hermetic fixture preloads without failures: {:?}",
            load.report.failures
        );
        // The query under test sees only *published* inputs, so the SDK
        // declarations the comments link into are published the way a request's
        // preparation gate publishes them — by a load, never by the query.
        host.load_reachable(&[
            materialized.sdk_path(URI_DECL_REL),
            materialized.sdk_path(DUP_DECL_REL),
            materialized.sdk_path(CYCLE_A_REL),
            materialized.sdk_path(CYCLE_B_REL),
            materialized.sdk_path(AMBIENT_TYPES_DECL_REL),
            materialized.sdk_path(HMS_SAME_NAME_REL),
            materialized.sdk_path(STANDARD_LIB_REL),
        ]);
        Session {
            host,
            io,
            materialized,
        }
    }

    fn page_path(&self) -> PathBuf {
        self.materialized.path(PAGE_REL)
    }

    fn uri_decl_path(&self) -> PathBuf {
        self.materialized.sdk_path(URI_DECL_REL)
    }

    fn type_refs_path(&self) -> PathBuf {
        self.materialized.path(TYPE_REFS_REL)
    }

    fn imported_type_path(&self) -> PathBuf {
        self.materialized.path(IMPORTED_TYPE_REL)
    }

    fn type_budget_path(&self) -> PathBuf {
        self.materialized.path(TYPE_BUDGET_REL)
    }

    fn ambient_types_path(&self) -> PathBuf {
        self.materialized.sdk_path(AMBIENT_TYPES_DECL_REL)
    }

    fn standard_lib_path(&self) -> PathBuf {
        self.materialized.sdk_path(STANDARD_LIB_REL)
    }

    /// The page's doc-link index over the host's current snapshot.
    fn page_index(&self) -> Arc<DocLinkIndex> {
        self.host
            .snapshot()
            .doc_links_of(&self.page_path())
            .expect("the page's text is published")
    }

    /// The index of the SDK declaration the links resolve into.
    fn uri_decl_index(&self) -> Arc<DocLinkIndex> {
        self.host
            .snapshot()
            .doc_links_of(&self.uri_decl_path())
            .expect("the SDK declaration's text is published")
    }
}

/// The target of one entry, spelled the way a comment wrote it.
fn spelled(entry: &DocLinkEntry) -> String {
    match &entry.link.target {
        DocLinkTarget::ModuleSymbol { module, symbol } => format!("{module}:{symbol}"),
        DocLinkTarget::Local { name } => name.clone(),
        DocLinkTarget::Url { url } => url.clone(),
        DocLinkTarget::Scheme { scheme } => scheme.clone(),
    }
}

/// The link whose target reads `target`.
fn entry<'a>(index: &'a DocLinkIndex, target: &str) -> &'a DocLinkEntry {
    index
        .entries()
        .iter()
        .find(|entry| spelled(entry) == target)
        .unwrap_or_else(|| {
            panic!(
                "no link named {target:?}; the index holds {:?}",
                index.entries().iter().map(spelled).collect::<Vec<_>>()
            )
        })
}

/// The resolved declaration of `target`.
fn declaration<'a>(index: &'a DocLinkIndex, target: &str) -> &'a DocLinkDecl {
    entry(index, target)
        .outcome
        .declaration()
        .unwrap_or_else(|| panic!("{target} must resolve: {:?}", entry(index, target).outcome))
}

/// The slice of `text` a range covers.
fn slice(text: &str, range: TextRange) -> &str {
    &text[usize::from(range.start())..usize::from(range.end())]
}

/// The byte range of the whole `text`.
fn whole(text: &str) -> TextRange {
    TextRange::new(0u32.into(), (text.len() as u32).into())
}

fn uri_names_path(uri: &str, path: &Path) -> bool {
    uri_to_path(uri).is_some_and(|actual| {
        std::fs::canonicalize(actual).ok() == std::fs::canonicalize(path).ok()
    })
}

// ------------------------------------------------------------------- parser

#[test]
fn the_parser_reports_every_span_of_a_module_symbol_link() {
    let text = "/** {@link ./@ohos.uri:uri|the namespace} */";
    let links = parse_links(text, whole(text));
    assert_eq!(links.len(), 1, "one tag, one link");
    let link = &links[0];
    assert_eq!(link.kind, InlineTagKind::Link);
    assert_eq!(
        slice(text, link.range),
        "{@link ./@ohos.uri:uri|the namespace}"
    );
    assert_eq!(slice(text, link.tag_range), "link");
    assert_eq!(slice(text, link.target_range), "./@ohos.uri:uri");
    assert_eq!(
        slice(text, link.module_range.expect("a module")),
        "./@ohos.uri"
    );
    assert_eq!(slice(text, link.symbol_range.expect("a symbol")), "uri");
    assert_eq!(
        slice(text, link.label_range.expect("a label")),
        "the namespace"
    );
    assert_eq!(link.label.as_deref(), Some("the namespace"));
    assert_eq!(
        link.target,
        DocLinkTarget::ModuleSymbol {
            module: "./@ohos.uri".to_string(),
            symbol: "uri".to_string(),
        }
    );
}

#[test]
fn a_method_like_local_link_anchors_its_declaration_root() {
    let text = "/** {@link PageResource#apply(value: string)} */";
    let links = parse_links(text, whole(text));
    let link = links.first().expect("the method-like link parses");
    assert_eq!(
        link.target,
        DocLinkTarget::Local {
            name: "PageResource#apply(value: string)".to_string(),
        }
    );
    assert_eq!(
        slice(text, link.symbol_range.expect("a declaration root")),
        "PageResource"
    );

    let dotted = "/** {@link Namespace.Member} */";
    let links = parse_links(dotted, whole(dotted));
    assert_eq!(
        slice(
            dotted,
            links[0]
                .symbol_range
                .expect("the whole dotted declaration identity")
        ),
        "Namespace.Member"
    );
}

#[test]
fn the_parser_reads_all_three_tags_and_both_label_separators() {
    let text = concat!(
        "/** a {@linkcode first|A} b {@linkplain https://example.com/p a label} ",
        "c {@link plainName} */",
    );
    let links = parse_links(text, whole(text));
    assert_eq!(links.len(), 3, "three tags: {links:?}");

    assert_eq!(links[0].kind, InlineTagKind::LinkCode);
    assert_eq!(slice(text, links[0].target_range), "first");
    assert_eq!(links[0].label.as_deref(), Some("A"));

    assert_eq!(links[1].kind, InlineTagKind::LinkPlain);
    assert_eq!(slice(text, links[1].target_range), "https://example.com/p");
    assert_eq!(links[1].label.as_deref(), Some("a label"));
    assert_eq!(
        links[1].target,
        DocLinkTarget::Url {
            url: "https://example.com/p".to_string(),
        }
    );
    assert!(
        links[1].symbol_range.is_none(),
        "a URL names no symbol to navigate to"
    );

    assert_eq!(links[2].kind, InlineTagKind::Link);
    assert_eq!(
        links[2].target,
        DocLinkTarget::Local {
            name: "plainName".to_string(),
        }
    );
    assert_eq!(
        slice(text, links[2].symbol_range.expect("a symbol")),
        "plainName"
    );
    assert!(links[2].label.is_none());
}

#[test]
fn adjacent_and_malformed_tags_are_read_one_by_one() {
    let text = "/**{@link a}{@link b}{@link}{@link }{@linkx c}*/";
    let links = parse_links(text, whole(text));
    let names: Vec<String> = links
        .iter()
        .map(|link| match &link.target {
            DocLinkTarget::Local { name } => name.clone(),
            other => panic!("unexpected target {other:?}"),
        })
        .collect();
    assert_eq!(
        names,
        vec!["a".to_string(), "b".to_string()],
        "two adjacent tags; an empty target and an unknown tag name are not links"
    );
    assert_eq!(slice(text, links[0].range), "{@link a}");
    assert_eq!(slice(text, links[1].range), "{@link b}");
}

#[test]
fn a_malformed_tag_is_absent_rather_than_guessed_at() {
    for (text, why) in [
        ("/** {@link ./@ohos.uri:uri */", "no closing brace"),
        (
            "/** {@link ./a:b and {x} */",
            "an interior `{` is not one tag",
        ),
        ("/** {@link */", "no target"),
        ("/** {@link} */", "no target and no space"),
        ("/** {@link|label} */", "no target before the separator"),
        ("/**{@linkcode./a:b}*/", "no whitespace after the tag name"),
    ] {
        assert_eq!(
            parse_links(text, whole(text)).len(),
            0,
            "{why}: {text:?} must produce no link"
        );
    }
}

#[test]
fn a_crlf_multiline_comment_and_a_cjk_emoji_prefix_keep_byte_ranges() {
    let text = "/**\r\n * 中文 ✨ emoji prefix\r\n * {@link ./@ohos.uri:uri|命名空间}\r\n */\r\n";
    let links = parse_links(text, whole(text));
    assert_eq!(links.len(), 1, "{links:?}");
    let link = &links[0];
    assert_eq!(
        slice(text, link.target_range),
        "./@ohos.uri:uri",
        "the target's span survives CRLF, the comment gutter and the non-ASCII prefix"
    );
    assert_eq!(slice(text, link.label_range.expect("a label")), "命名空间");
    assert_eq!(
        usize::from(link.target_range.start()),
        text.find("./@ohos.uri:uri")
            .expect("the target is in the text"),
        "the span is the byte offset the file really holds, not a character count"
    );
}

#[test]
fn a_label_written_across_two_comment_lines_folds_its_gutter() {
    let text = "/**\r\n * {@link ./@ohos.uri:uri|the URI\r\n * namespace}\r\n */";
    let links = parse_links(text, whole(text));
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(
        links[0].label.as_deref(),
        Some("the URI namespace"),
        "the display text is what a reader should see"
    );
    let raw = slice(text, links[0].label_range.expect("a label"));
    assert!(
        raw.starts_with("the URI") && raw.ends_with("namespace"),
        "while the span stays the author's own bytes: {raw:?}"
    );
}

#[test]
fn an_emphasis_marker_in_a_label_is_not_mistaken_for_a_gutter() {
    let text = "/** {@link ./@ohos.uri:uri|*emphasis*} */";
    let links = parse_links(text, whole(text));
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0].label.as_deref(), Some("*emphasis*"));
}

#[test]
fn a_scheme_is_distinguished_from_a_documentation_module_separator() {
    for (target, expected) in [
        (
            "./@ohos.uri:uri",
            DocLinkTarget::ModuleSymbol {
                module: "./@ohos.uri".to_string(),
                symbol: "uri".to_string(),
            },
        ),
        (
            "@ohos.uri:URI",
            DocLinkTarget::ModuleSymbol {
                module: "@ohos.uri".to_string(),
                symbol: "URI".to_string(),
            },
        ),
        (
            "uri:Foo",
            DocLinkTarget::ModuleSymbol {
                module: "uri".to_string(),
                symbol: "Foo".to_string(),
            },
        ),
        (
            "https://example.com/a:b",
            DocLinkTarget::Url {
                url: "https://example.com/a:b".to_string(),
            },
        ),
        (
            "HTTP://example.com/a",
            DocLinkTarget::Url {
                url: "HTTP://example.com/a".to_string(),
            },
        ),
        (
            "javascript:alert(1)",
            DocLinkTarget::Scheme {
                scheme: "javascript".to_string(),
            },
        ),
        (
            "mailto:someone@example.com",
            DocLinkTarget::Scheme {
                scheme: "mailto".to_string(),
            },
        ),
        (
            "ftp://example.com/a",
            DocLinkTarget::Scheme {
                scheme: "ftp".to_string(),
            },
        ),
    ] {
        let text = format!("/** {{@link {target}}} */");
        let links = parse_links(&text, whole(&text));
        assert_eq!(links.len(), 1, "{target} is one tag");
        assert_eq!(links[0].target, expected, "{target}");
    }
}

#[test]
fn a_long_comment_with_many_links_is_read_in_source_order() {
    let mut text = String::from("/**\n");
    for index in 0..64 {
        text.push_str(&format!(" * line {index} {{@link ./@ohos.uri:uri}}\n"));
    }
    text.push_str(" */");
    let links = parse_links(&text, whole(&text));
    assert_eq!(links.len(), 64);
    let mut previous = 0usize;
    for link in &links {
        let start = usize::from(link.range.start());
        assert!(start > previous, "spans are in source order");
        previous = start;
        assert_eq!(slice(&text, link.target_range), "./@ohos.uri:uri");
    }
}

// --------------------------------------------------------------- resolution

#[test]
fn the_default_exported_namespace_and_its_members_resolve() {
    let session = Session::start();
    let index = session.page_index();
    let uri_path = session.uri_decl_path();

    let namespace = declaration(&index, "./@ohos.uri:uri");
    assert_eq!(
        namespace.name.as_deref(),
        Some("uri"),
        "the symbol names the default-exported namespace itself"
    );
    assert_eq!(namespace.module.path, uri_path);
    assert_eq!(namespace.kind, ItemKind::Namespace);
    assert_eq!(
        slice(namespace.module.document.text(), namespace.name_range),
        "uri",
        "and the identity is the declaration's own name token"
    );

    let interface = declaration(&index, "./@ohos.uri:URI");
    assert_eq!(
        interface.name.as_deref(),
        Some("URI"),
        "a public member of the namespace"
    );
    assert_eq!(interface.module.path, uri_path);
    assert_eq!(
        slice(interface.module.document.text(), interface.name_range),
        "URI"
    );

    let qualified = declaration(&index, "./@ohos.uri:uri.URI");
    assert_eq!(
        (qualified.module.path.clone(), qualified.name_range),
        (interface.module.path.clone(), interface.name_range),
        "the qualified spelling and the unqualified member name one declaration"
    );
}

#[test]
fn the_declaration_module_outranks_a_same_named_local_symbol() {
    let session = Session::start();
    let index = session.page_index();
    let namespace = declaration(&index, "./@ohos.uri:uri");
    assert_eq!(
        namespace.module.path,
        session.uri_decl_path(),
        "the link names the SDK module, so the page's own `namespace uri` must not answer for it"
    );
    assert_ne!(namespace.module.path, session.page_path());
}

#[test]
fn an_sdk_comment_resolves_the_relative_declaration_beside_it() {
    let session = Session::start();
    let index = session.uri_decl_index();
    assert!(
        index.entries().len() >= 3,
        "the SDK declaration documents itself: {:?}",
        index.entries().iter().map(spelled).collect::<Vec<_>>()
    );
    let namespace = declaration(&index, "./@ohos.uri:uri");
    assert_eq!(
        namespace.module.path,
        session.uri_decl_path(),
        "a relative module resolves against the file the comment lives in"
    );
    assert_eq!(
        entry(&index, "./@ohos.uri:URI")
            .outcome
            .declaration()
            .and_then(|decl| decl.name.clone()),
        Some("URI".to_string())
    );
    assert!(
        !entry(&index, "https://example.com/parse")
            .outcome
            .names_a_declaration(),
        "a URL in an SDK comment stays a URL"
    );
}

#[test]
fn a_local_name_resolves_where_the_comment_lives() {
    let session = Session::start();
    let index = session.page_index();
    let local = declaration(&index, "localName");
    assert_eq!(local.module.path, session.page_path());
    assert_eq!(local.name.as_deref(), Some("localName"));
}

#[test]
fn url_and_scheme_targets_name_no_declaration() {
    let session = Session::start();
    let index = session.page_index();

    let url = entry(&index, "https://example.com/uri");
    assert!(
        matches!(&url.outcome, DocLinkOutcome::Url(url) if url == "https://example.com/uri"),
        "{:?}",
        url.outcome
    );
    assert!(!url.outcome.names_a_declaration());

    let scheme = entry(&index, "javascript");
    assert!(!scheme.outcome.names_a_declaration());
    assert!(
        matches!(&scheme.outcome, DocLinkOutcome::Unsupported(scheme) if scheme == "javascript"),
        "{:?}",
        scheme.outcome
    );
}

#[test]
fn unresolved_targets_are_reported_and_never_fabricated() {
    let session = Session::start();
    let index = session.page_index();

    for (target, expected, why) in [
        (
            "./@ohos.missing:thing",
            UnresolvedReason::NoModule,
            "the module does not exist (a missing SDK module included)",
        ),
        (
            "./@ohos.uri:Nothing",
            UnresolvedReason::NoSymbol,
            "the module exists, the member does not",
        ),
        (
            "./@ohos.dup:dup",
            UnresolvedReason::Ambiguous,
            "two distinct declarations carry the name",
        ),
        (
            "./@ohos.cycle.a:thing",
            UnresolvedReason::NoSymbol,
            "a cyclic re-export chain terminates instead of guessing",
        ),
    ] {
        let found = &entry(&index, target).outcome;
        assert!(
            found.declaration().is_none(),
            "{why}: {target} must name no declaration"
        );
        assert!(
            matches!(found, DocLinkOutcome::Unresolved(reason) if *reason == expected),
            "{why}: {target} answered {found:?}, expected {expected:?}"
        );
    }
}

#[test]
fn the_index_reports_which_part_of_a_tag_a_cursor_is_in() {
    let session = Session::start();
    let index = session.page_index();
    let link = entry(&index, "./@ohos.uri:uri.URI");

    for (at, expected, why) in [
        (
            link.link.range.start(),
            DocLinkPart::Tag,
            "the opening brace",
        ),
        (
            link.link.tag_range.start(),
            DocLinkPart::Tag,
            "the tag name",
        ),
        (
            link.link.module_range.expect("a module").start(),
            DocLinkPart::Module,
            "the module specifier",
        ),
        (
            link.link.symbol_range.expect("a symbol").start(),
            DocLinkPart::Symbol,
            "the symbol",
        ),
        (
            link.link.label_range.expect("a label").start(),
            DocLinkPart::Label,
            "the display text",
        ),
    ] {
        let (found, part) = index
            .part_at(at)
            .unwrap_or_else(|| panic!("{why} is inside the tag"));
        assert_eq!(spelled(found), "./@ohos.uri:uri.URI");
        assert_eq!(part, expected, "{why}");
    }
    assert!(
        index
            .part_at(link.link.range.end())
            .is_none_or(|(found, _)| spelled(found) != "./@ohos.uri:uri.URI"),
        "the range is half-open: its end is outside the tag"
    );
}

#[test]
fn a_project_export_and_a_re_export_resolve() {
    let session = Session::start();
    let index = session.page_index();
    let utils = session.materialized.path(UTILS_REL);
    let direct = declaration(&index, "./Utils:util");
    assert_eq!(direct.module.path, utils);
    assert_eq!(direct.name.as_deref(), Some("util"));
    let forwarded = declaration(&index, "./Barrel:util");
    assert_eq!(
        (forwarded.module.path.clone(), forwarded.name_range),
        (direct.module.path.clone(), direct.name_range),
        "a re-export forwards to the declaration itself, not to the barrel"
    );
    assert_ne!(forwarded.module.path, session.materialized.path(BARREL_REL));
}

#[test]
fn jsdoc_type_identifiers_resolve_project_sdk_and_standard_library_origins() {
    let session = Session::start();
    let index = session
        .host
        .snapshot()
        .doc_links_of(&session.type_refs_path())
        .expect("the project source is published");
    assert!(index.complete());
    assert_eq!(index.type_references(), 9);

    for (path, expected_path) in [
        ("Color", session.ambient_types_path()),
        ("PageResource", session.ambient_types_path()),
        ("Nullable", session.ambient_types_path()),
        ("ResourceStr", session.ambient_types_path()),
        ("Known", session.ambient_types_path()),
        ("BusinessError", session.ambient_types_path()),
        ("Promise", session.standard_lib_path()),
        ("ProjectType", session.type_refs_path()),
        ("ProjectNs", session.type_refs_path()),
        ("ProjectNs.Nested", session.type_refs_path()),
        ("TemplateType", session.type_refs_path()),
    ] {
        let entry = index
            .type_entries()
            .iter()
            .find(|entry| entry.identifier.path == path)
            .unwrap_or_else(|| panic!("missing type identifier {path}"));
        let DocTypeOutcome::Resolved(declarations) = &entry.outcome else {
            panic!("{path} did not resolve: {:?}", entry.outcome);
        };
        assert!(
            declarations
                .iter()
                .any(|declaration| declaration.module.path == expected_path),
            "{path} resolved through the wrong origin: {declarations:?}"
        );
    }
    let throws = index
        .type_entries()
        .iter()
        .find(|entry| entry.tag == DocTypeTag::Throws)
        .expect("the throws expression remains parsed and resolved");
    assert_eq!(slice(TYPE_REFS, throws.identifier.range), "BusinessError");
}

#[test]
fn references_project_javascript_doc_type_targets_by_shared_identity() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let type_refs_uri = path_to_uri(&session.type_refs_path());
    let project_path = session.type_refs_path();
    for (declaration_text, declaration_path, spelling, expected_range) in [
        (
            AMBIENT_TYPES_DECL,
            session.ambient_types_path(),
            "Color",
            range_of(TYPE_REFS, "Color", 0),
        ),
        (
            STANDARD_LIB,
            session.standard_lib_path(),
            "Promise",
            range_of(TYPE_REFS, "Promise", 0),
        ),
        (
            TYPE_REFS,
            session.type_refs_path(),
            "ProjectType",
            range_of(TYPE_REFS, "ProjectType", 1),
        ),
    ] {
        let location = references(
            &snapshot,
            &path_to_uri(&declaration_path),
            position_of(declaration_text, spelling, 0),
            false,
        )
        .into_iter()
        .find(|location| uri_names_path(location.uri.as_str(), &project_path))
        .unwrap_or_else(|| panic!("{spelling} did not include the project JSDoc use"));
        assert_eq!(
            location.range, expected_range,
            "{spelling} must project the author's exact UTF-16 range"
        );
    }

    let type_parameter_results = references(
        &snapshot,
        &type_refs_uri,
        position_of(TYPE_REFS, "TemplateType", 2),
        false,
    );
    let type_parameter = type_parameter_results
        .iter()
        .find(|location| location.range == range_of(TYPE_REFS, "TemplateType", 1))
        .unwrap_or_else(|| {
            let index = snapshot
                .doc_links_of(&session.type_refs_path())
                .expect("the type-reference document remains published");
            let entry = index
                .type_entries()
                .iter()
                .find(|entry| entry.identifier.path == "TemplateType")
                .expect("TemplateType is indexed");
            panic!(
                "missing @returns type parameter: results={type_parameter_results:?}, outcome={:?}",
                entry.outcome
            )
        });
    assert!(uri_names_path(
        type_parameter.uri.as_str(),
        &session.type_refs_path()
    ));
}

#[test]
fn references_follow_jsdoc_type_aliases_to_the_declaration_identity() {
    let fixture = Session::fixture(URI_DECL)
        .project_file(ALIAS_TARGET_REL, ALIAS_TARGET)
        .project_file(ALIAS_BRIDGE_REL, ALIAS_BRIDGE)
        .project_file(ALIAS_USE_REL, ALIAS_USE)
        .project_file(ALIAS_SAME_SPELLING_REL, ALIAS_SAME_SPELLING);
    let session = Session::start_fixture(fixture);
    let snapshot = session.host.snapshot();
    let target_path = session.materialized.path(ALIAS_TARGET_REL);
    let use_path = session.materialized.path(ALIAS_USE_REL);
    let same_spelling_path = session.materialized.path(ALIAS_SAME_SPELLING_REL);

    let index = snapshot
        .doc_links_of(&use_path)
        .expect("the alias uses publish a documentation index");
    for (spelling, target_path) in [
        ("DirectAlias", target_path.as_path()),
        ("CrossAlias", target_path.as_path()),
    ] {
        let entry = index
            .type_entries()
            .iter()
            .find(|entry| entry.identifier.path == spelling)
            .unwrap_or_else(|| panic!("missing JSDoc type identifier {spelling}"));
        let DocTypeOutcome::Resolved(declarations) = &entry.outcome else {
            panic!(
                "{spelling} must resolve through its import: {:?}",
                entry.outcome
            );
        };
        assert!(
            declarations
                .iter()
                .any(|declaration| declaration.module.path == target_path),
            "{spelling} must resolve to the Original declaration"
        );
    }

    let results = references(
        &snapshot,
        &path_to_uri(&target_path),
        position_of(ALIAS_TARGET, "Original", 1),
        false,
    );
    for (spelling, occurrence) in [("DirectAlias", 1), ("CrossAlias", 1)] {
        let expected = range_of(ALIAS_USE, spelling, occurrence);
        assert!(
            results.iter().any(|location| {
                uri_names_path(location.uri.as_str(), &use_path) && location.range == expected
            }),
            "missing the {spelling} JSDoc use: {results:?}"
        );
    }

    let same_spelling = references(
        &snapshot,
        &path_to_uri(&same_spelling_path),
        position_of(ALIAS_SAME_SPELLING, "DirectAlias", 0),
        false,
    );
    let alias_doc = range_of(ALIAS_USE, "DirectAlias", 1);
    assert!(
        !same_spelling.iter().any(|location| {
            uri_names_path(location.uri.as_str(), &use_path) && location.range == alias_doc
        }),
        "a same-spelling local declaration must not capture the imported alias's JSDoc use"
    );
}

/// Two same-named declarations get their own projections: the memo key carries
/// the target identity, so querying one never serves the other's alias set.
/// Both declarations are called `Shared`; `SameB` exports it under `PublicB`,
/// so `AliasB`'s admission depends on resolving that alias back to the exact
/// declaration. Both aliases live in one JSDoc file, which is the shape a
/// `(path, parse, name)` key conflates.
#[test]
fn named_doc_projections_are_keyed_by_declaration_identity() {
    const SAME_A_REL: &str = "entry/src/main/ets/pages/SameA.ets";
    const SAME_A: &str = "export interface Shared {}\n";
    const SAME_B_REL: &str = "entry/src/main/ets/pages/SameB.ets";
    const SAME_B: &str = "interface Shared {}\nexport { Shared as PublicB };\n";
    const SAME_USE_REL: &str = "entry/src/main/ets/pages/SameUse.ets";
    const SAME_USE: &str = "\
import { Shared as AliasA } from './SameA';
import { PublicB as AliasB } from './SameB';
/** @param {AliasA} a */
export declare function a(value: AliasA): void;
/** @param {AliasB} b */
export declare function b(value: AliasB): void;
";
    let fixture = Session::fixture(URI_DECL)
        .project_file(SAME_A_REL, SAME_A)
        .project_file(SAME_B_REL, SAME_B)
        .project_file(SAME_USE_REL, SAME_USE);
    let session = Session::start_fixture(fixture);
    let snapshot = session.host.snapshot();
    let same_a = session.materialized.path(SAME_A_REL);
    let same_b = session.materialized.path(SAME_B_REL);
    let use_path = session.materialized.path(SAME_USE_REL);

    let a_results = references(
        &snapshot,
        &path_to_uri(&same_a),
        position_of(SAME_A, "Shared", 0),
        false,
    );
    let b_results = references(
        &snapshot,
        &path_to_uri(&same_b),
        position_of(SAME_B, "Shared", 0),
        false,
    );

    for (spelling, own, other) in [
        ("AliasA", &a_results, &b_results),
        ("AliasB", &b_results, &a_results),
    ] {
        let doc = range_of(SAME_USE, spelling, 1);
        assert!(
            own.iter().any(|location| {
                uri_names_path(location.uri.as_str(), &use_path) && location.range == doc
            }),
            "{spelling}'s own JSDoc use must be found: {own:?}"
        );
        assert!(
            !other.iter().any(|location| {
                uri_names_path(location.uri.as_str(), &use_path) && location.range == doc
            }),
            "{spelling} must not leak into the other declaration's projection: {other:?}"
        );
    }
}

/// A references query resolves only the documentation tags that can name its
/// declaration: the file's other type expressions stay parsed but unresolved,
/// and the answer is still the projected target.
#[test]
fn a_references_query_resolves_only_the_tags_that_can_name_it() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let path = session.type_refs_path();
    let index = snapshot
        .doc_links_of(&path)
        .expect("the type-reference document remains published");
    assert!(
        index.type_entries().len() > 5,
        "the file carries unrelated type expressions: {}",
        index.type_entries().len()
    );

    let before = snapshot.member_candidate_stats();
    let locations = references(
        &snapshot,
        &path_to_uri(&path),
        position_of(TYPE_REFS, "ProjectType", 0),
        false,
    );
    let after = snapshot.member_candidate_stats();
    assert_eq!(
        after.jsdoc_type_query_identifiers - before.jsdoc_type_query_identifiers,
        1,
        "only the ProjectType spelling is resolved for the ProjectType query"
    );
    assert!(
        locations
            .iter()
            .any(|location| location.range == range_of(TYPE_REFS, "ProjectType", 1)),
        "the @returns use is still projected: {locations:?}"
    );

    // A qualified spelling admits its segment-final name, so a namespace
    // member's JSDoc use is found without resolving the other tags.
    let before = snapshot.member_candidate_stats();
    let nested = references(
        &snapshot,
        &path_to_uri(&path),
        position_of(TYPE_REFS, "Nested", 0),
        false,
    );
    let after = snapshot.member_candidate_stats();
    assert_eq!(
        after.jsdoc_type_query_identifiers - before.jsdoc_type_query_identifiers,
        1,
        "the qualified ProjectNs.Nested spelling is the one admitted identifier"
    );
    assert!(
        nested
            .iter()
            .any(|location| location.range == range_of(TYPE_REFS, "Nested", 1)),
        "the @typedef qualified use is projected: {nested:?}"
    );
}

#[test]
fn throws_type_expressions_are_excluded_from_default_references() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let project_path = session.type_refs_path();
    let locations = references(
        &snapshot,
        &path_to_uri(&session.ambient_types_path()),
        position_of(AMBIENT_TYPES_DECL, "BusinessError", 0),
        false,
    );
    assert!(
        locations.iter().all(|location| {
            !uri_names_path(location.uri.as_str(), &project_path)
                || location.range != range_of(TYPE_REFS, "BusinessError", 0)
        }),
        "@throws remains a documentation fact but is not projected as a default reference"
    );
}

#[test]
fn jsdoc_import_types_resolve_only_the_named_module_and_missing_modules_fail_closed() {
    let session = Session::start();
    let index = session
        .host
        .snapshot()
        .doc_links_of(&session.type_refs_path())
        .expect("the project source is published");
    let imported = index
        .type_entries()
        .iter()
        .filter(|entry| entry.identifier.path == "ImportedThing")
        .collect::<Vec<_>>();
    assert_eq!(imported.len(), 2);

    let present = imported
        .iter()
        .find(|entry| {
            entry
                .identifier
                .import
                .as_ref()
                .is_some_and(|import| import.specifier == "./ImportedType")
        })
        .expect("the present import keeps its module specifier");
    let DocTypeOutcome::Resolved(declarations) = &present.outcome else {
        panic!("ImportedThing did not resolve: {:?}", present.outcome);
    };
    assert_eq!(declarations.len(), 1);
    assert_eq!(
        declarations[0].module.path,
        session.imported_type_path(),
        "the import resolves in its named module, not through the local or ambient same-name declaration"
    );

    let missing = imported
        .iter()
        .find(|entry| {
            entry
                .identifier
                .import
                .as_ref()
                .is_some_and(|import| import.specifier == "./MissingType")
        })
        .expect("the missing import keeps its module specifier");
    assert!(matches!(
        missing.outcome,
        DocTypeOutcome::Unresolved(UnresolvedReason::NoModule)
    ));
}

#[test]
fn an_incomplete_type_parser_keeps_conservative_documentation_candidates() {
    let session = Session::start_with_budget();
    let snapshot = session.host.snapshot();
    let budget_path = session.type_budget_path();
    let index = snapshot
        .doc_links_of(&budget_path)
        .expect("the over-budget project source is published");
    assert!(!index.complete());
    assert!(
        index
            .type_entries()
            .iter()
            .any(|entry| entry.identifier.path == "BusinessError"),
        "the exact scan can still consume safely parsed targets after the cut"
    );

    let locations = references(
        &snapshot,
        &path_to_uri(&session.ambient_types_path()),
        position_of(AMBIENT_TYPES_DECL, "BusinessError", 0),
        false,
    );
    assert!(
        locations.iter().any(|location| {
            uri_names_path(location.uri.as_str(), &budget_path)
                && location.range == range_of(&type_budget_text(), "BusinessError", 0)
        }),
        "an incomplete candidate generation must not return a false negative"
    );
    assert!(
        snapshot
            .member_candidate_stats()
            .jsdoc_type_selected_candidates
            > 0,
        "the incomplete file remains in the conservative candidate surface"
    );
}

/// A qualified local JSDoc target (`{@link ArkUI.Navigation}`) names the
/// member in its final segment; the reference anchors that segment, as the
/// vendor answer does, not the whole dotted spelling.
#[test]
fn references_anchor_the_final_segment_of_a_qualified_doc_link() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let ambient_path = session.ambient_types_path();
    let locations = references(
        &snapshot,
        &path_to_uri(&ambient_path),
        position_of(AMBIENT_TYPES_DECL, "Navigation", 1),
        false,
    );
    let link = range_of(AMBIENT_TYPES_DECL, "Navigation", 0);
    assert!(
        locations.iter().any(
            |location| uri_names_path(location.uri.as_str(), &ambient_path)
                && location.range == link
        ),
        "the link anchors the Navigation segment: {locations:?}"
    );
    assert!(
        locations.iter().all(|location| {
            !uri_names_path(location.uri.as_str(), &ambient_path)
                || location.range != range_of(AMBIENT_TYPES_DECL, "ArkUI.Navigation", 0)
        }),
        "the whole dotted spelling is not a reference range: {locations:?}"
    );
}

#[test]
fn references_count_a_method_like_doc_link_as_its_declaration_root() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let project_path = session.type_refs_path();
    let locations = references(
        &snapshot,
        &path_to_uri(&session.ambient_types_path()),
        position_of(AMBIENT_TYPES_DECL, "PageResource", 0),
        false,
    );
    assert!(
        locations.iter().any(|location| {
            uri_names_path(location.uri.as_str(), &project_path)
                && location.range == range_of(TYPE_REFS, "PageResource", 1)
        }),
        "the reference anchors the class segment, not the member signature: {locations:?}"
    );
}

#[test]
fn references_do_not_project_module_symbol_doc_links() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let versioned_path = session.materialized.path(TYPE_VERSIONED_REL);
    let type_refs_path = session.type_refs_path();
    let locations = references(
        &snapshot,
        &path_to_uri(&type_refs_path),
        position_of(TYPE_REFS, "ProjectType", 0),
        false,
    );
    assert!(
        locations
            .iter()
            .all(|location| !uri_names_path(location.uri.as_str(), &versioned_path)),
        "module:symbol JSDoc links stay available to navigation but are not official reference targets"
    );
}

#[test]
fn a_type_anchor_does_not_merge_a_same_named_ambient_value() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let type_refs_uri = path_to_uri(&session.type_refs_path());
    let project_path = session.type_refs_path();
    let locations = references(
        &snapshot,
        &path_to_uri(&session.standard_lib_path()),
        position_of(STANDARD_LIB, "Promise", 0),
        false,
    );
    assert!(locations.iter().any(|location| {
        uri_names_path(location.uri.as_str(), &project_path)
            && location.range == range_of(TYPE_REFS, "Promise", 0)
    }));
    assert!(locations.iter().all(|location| {
        !uri_names_path(location.uri.as_str(), &project_path)
            || location.range != range_of(TYPE_REFS, "Promise", 2)
    }));

    let value_locations = references(
        &snapshot,
        &type_refs_uri,
        position_of(TYPE_REFS, "Promise", 2),
        false,
    );
    assert!(value_locations.iter().all(|location| {
        !uri_names_path(location.uri.as_str(), &project_path)
            || ![
                range_of(TYPE_REFS, "Promise", 0),
                range_of(TYPE_REFS, "Promise", 1),
            ]
            .contains(&location.range)
    }));
}

#[test]
fn malformed_prose_urls_fences_and_shadowing_do_not_add_type_targets() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let negative_path = session.materialized.path(TYPE_NEGATIVES_REL);
    for (text, path, spelling) in [
        (
            AMBIENT_TYPES_DECL,
            session.ambient_types_path(),
            "ResourceStr",
        ),
        (
            AMBIENT_TYPES_DECL,
            session.ambient_types_path(),
            "PageResource",
        ),
    ] {
        assert!(
            references(
                &snapshot,
                &path_to_uri(&path),
                position_of(text, spelling, 0),
                false,
            )
            .iter()
            .all(|location| !uri_names_path(location.uri.as_str(), &negative_path)),
            "{spelling} text in prose, URLs, strings, fences, or malformed expressions is not a reference"
        );
    }

    let shadow_path = session.materialized.path(TYPE_SHADOW_REL);
    let ambient_color = references(
        &snapshot,
        &path_to_uri(&session.ambient_types_path()),
        position_of(AMBIENT_TYPES_DECL, "Color", 0),
        false,
    );
    assert!(
        ambient_color
            .iter()
            .all(|location| !uri_names_path(location.uri.as_str(), &shadow_path)),
        "a same-file local declaration shadows the ambient Color identity"
    );
    let local_color = references(
        &snapshot,
        &path_to_uri(&session.materialized.path(TYPE_SHADOW_REL)),
        position_of(TYPE_SHADOW, "Color", 0),
        false,
    );
    assert!(
        local_color.iter().any(|location| {
            uri_names_path(location.uri.as_str(), &shadow_path)
                && location.range == range_of(TYPE_SHADOW, "Color", 1)
        }),
        "the local Color's JSDoc use remains a proven reference"
    );
}

#[test]
fn only_the_comment_contiguous_with_a_declaration_contributes_references() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let versioned_path = session.materialized.path(TYPE_VERSIONED_REL);
    let locations = references(
        &snapshot,
        &path_to_uri(&session.ambient_types_path()),
        position_of(AMBIENT_TYPES_DECL, "Color", 0),
        false,
    );
    let ranges: Vec<_> = locations
        .iter()
        .filter(|location| uri_names_path(location.uri.as_str(), &versioned_path))
        .map(|location| location.range)
        .collect();
    assert!(
        ranges.contains(&range_of(TYPE_VERSIONED, "Color", 1)),
        "the latest contiguous JSDoc block is the declaration's effective documentation: {ranges:?}"
    );
    assert!(
        !ranges.contains(&range_of(TYPE_VERSIONED, "Color", 0)),
        "an adjacent earlier JSDoc block is not the declaration's effective documentation: {ranges:?}"
    );
}

#[test]
fn a_sibling_sdk_tree_does_not_contribute_same_named_openharmony_uses() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let hms_path = session.materialized.sdk_path(HMS_SAME_NAME_REL);
    let locations = references(
        &snapshot,
        &path_to_uri(&session.ambient_types_path()),
        position_of(AMBIENT_TYPES_DECL, "ResourceStr", 0),
        false,
    );
    assert!(
        locations
            .iter()
            .all(|location| !uri_names_path(location.uri.as_str(), &hms_path)),
        "HMS declarations and uses resolve in their own declaration tree"
    );
}

#[test]
fn repeated_type_references_reuse_parse_and_resolution_generations() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let declaration_uri = path_to_uri(&session.type_refs_path());
    let position = position_of(TYPE_REFS, "ProjectType", 0);
    let provider_reads = snapshot.provider_reads();
    let first = references(&snapshot, &declaration_uri, position, false);
    let after_first = snapshot.member_candidate_stats();
    assert!(after_first.jsdoc_type_query_files > 0);
    assert!(after_first.jsdoc_type_query_references > 0);
    assert!(after_first.jsdoc_type_resolved_targets > 0);
    assert!(after_first.jsdoc_type_candidate_cache_hits > 0);
    assert!(after_first.jsdoc_type_resident_bytes > 0);

    let before_second = snapshot.member_candidate_stats();
    let second = references(&snapshot, &declaration_uri, position, true);
    let declaration = range_of(TYPE_REFS, "ProjectType", 0);
    assert_eq!(
        second.first().map(|location| location.range),
        Some(declaration)
    );
    assert_eq!(&second[1..], first.as_slice());
    assert_eq!(snapshot.provider_reads(), provider_reads);
    // The repeat answers from the named projection memo: no new documentation
    // build of any kind.
    let after_second = snapshot.member_candidate_stats();
    assert_eq!(
        after_second.jsdoc_type_query_files,
        before_second.jsdoc_type_query_files
    );
    assert_eq!(
        after_second.jsdoc_type_query_references,
        before_second.jsdoc_type_query_references
    );
    assert_eq!(
        after_second.jsdoc_type_query_identifiers,
        before_second.jsdoc_type_query_identifiers
    );
    assert_eq!(
        after_second.jsdoc_type_resolved_targets,
        before_second.jsdoc_type_resolved_targets
    );
    assert_eq!(
        after_second.jsdoc_type_selected_candidates,
        before_second.jsdoc_type_selected_candidates
    );
    // The full index is a separate consumer: its first build is recorded once
    // and its second lookup reuses the same generation.
    let first_index = snapshot
        .doc_links_of(&session.type_refs_path())
        .expect("the type-reference document remains published");
    let second_index = snapshot
        .doc_links_of(&session.type_refs_path())
        .expect("the second lookup hits the same generation");
    assert!(Arc::ptr_eq(&first_index, &second_index));
    let after_index = snapshot.member_candidate_stats();
    assert_eq!(
        after_index.jsdoc_type_query_files,
        after_second.jsdoc_type_query_files.saturating_add(1)
    );
    assert!(after_index.jsdoc_type_parse_cache_hits > after_second.jsdoc_type_parse_cache_hits);
}

// ------------------------------------------------------------- reuse and IO

#[test]
fn a_doc_link_query_performs_no_provider_reads() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let before = snapshot.provider_reads();
    let page = snapshot
        .doc_links_of(&session.page_path())
        .expect("published");
    assert!(!page.entries().is_empty());
    let declaration = snapshot
        .doc_links_of(&session.uri_decl_path())
        .expect("published");
    assert!(!declaration.entries().is_empty());
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "a doc-link query reads the snapshot's frozen inputs only"
    );
}

#[test]
fn a_snapshot_reuses_one_index_for_every_consumer() {
    let session = Session::start();
    let snapshot = session.host.snapshot();
    let first = snapshot
        .doc_links_of(&session.page_path())
        .expect("published");
    let second = snapshot
        .doc_links_of(&session.page_path())
        .expect("published");
    assert!(
        Arc::ptr_eq(&first, &second),
        "one file, one snapshot, one index — semantic tokens, definition and hover share it"
    );
}

#[test]
fn an_edited_comment_is_never_answered_from_the_previous_parse() {
    let mut session = Session::start();
    let page = session.page_path();
    let before = session.page_index();
    let old_start = entry(&before, "./@ohos.uri:uri").link.range.start();

    // The client's own didChange shape: the same overlay re-opened with a text
    // whose every span below the insertion moved.
    const INSERTED: &str = "// a new leading line shifts every span below\n";
    let edited = format!("{INSERTED}{PAGE}");
    session
        .host
        .open(Document::from_path(path_to_uri(&page), &page, 2, edited));

    let after = session.page_index();
    let new_start = entry(&after, "./@ohos.uri:uri").link.range.start();
    assert_eq!(
        u32::from(new_start) - u32::from(old_start),
        INSERTED.len() as u32,
        "the new snapshot answers the new text"
    );
    assert!(
        !Arc::ptr_eq(&before, &after),
        "and never hands back the previous index"
    );
    assert_eq!(
        entry(&before, "./@ohos.uri:uri").link.range.start(),
        old_start,
        "while the snapshot that saw the old text keeps its own answer"
    );
}

#[test]
fn an_edited_type_expression_invalidates_only_its_parse_generation() {
    let mut session = Session::start();
    let path = session.type_refs_path();
    let before = session
        .host
        .snapshot()
        .doc_links_of(&path)
        .expect("the project source is published");
    let before_range = before
        .type_entries()
        .iter()
        .find(|entry| entry.identifier.path == "Promise")
        .expect("Promise is a type reference")
        .identifier
        .range;

    const INSERTED: &str = "// shifted JSDoc positions\n";
    let edited = format!("{INSERTED}{TYPE_REFS}");
    session
        .host
        .open(Document::from_path(path_to_uri(&path), &path, 2, edited));
    let snapshot = session.host.snapshot();
    let after = snapshot
        .doc_links_of(&path)
        .expect("the edited text is published");
    let after_range = after
        .type_entries()
        .iter()
        .find(|entry| entry.identifier.path == "Promise")
        .expect("the edited type expression still resolves")
        .identifier
        .range;
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(
        u32::from(after_range.start()) - u32::from(before_range.start()),
        INSERTED.len() as u32
    );
    assert_eq!(snapshot.member_candidate_stats().jsdoc_type_query_files, 1);
}

#[test]
fn a_reloaded_sdk_declaration_is_never_answered_from_the_previous_identity() {
    let mut session = Session::start();
    let before = session.page_index();
    let old_identity = declaration(&before, "./@ohos.uri:uri").name_range;

    // Reload the SDK with a declaration whose namespace name token moved, the
    // way an updated SDK sample does.
    const SHIFT: &str = "// a new leading line\n";
    let shifted = format!("{SHIFT}{URI_DECL}");
    assert!(
        session.io.set_text(session.uri_decl_path(), shifted),
        "the SDK declaration is a registered input"
    );
    let project = Arc::new(
        ProjectModel::discover_with_error(&session.materialized.project_root)
            .expect("the fixture project rediscovers"),
    );
    let sdk = Arc::new(SdkModel::load(
        session.io.as_ref(),
        session.materialized.sdk_root.clone(),
    ));
    session
        .host
        .reload_project(project, sdk)
        .expect("the reload publishes");
    session.host.load_reachable(&[session.uri_decl_path()]);

    let after = session.page_index();
    let new_identity = declaration(&after, "./@ohos.uri:uri").name_range;
    assert_ne!(
        old_identity, new_identity,
        "the resolved name token moved with the declaration, so the reload is visible"
    );
    assert_eq!(
        u32::from(new_identity.start()) - u32::from(old_identity.start()),
        SHIFT.len() as u32
    );
}

#[test]
fn a_closed_overlay_leaves_no_index_for_a_file_no_input_publishes() {
    let mut session = Session::start();
    let extra = session
        .materialized
        .project_root()
        .join("entry/src/main/ets/pages/Scratch.ets");
    let text = "export const scratch = 1;\n/** {@link ./@ohos.uri:uri} */\n";
    let uri = path_to_uri(&extra);
    session
        .host
        .open(Document::from_path(uri.clone(), &extra, 1, text));
    let opened = session.host.snapshot();
    assert_eq!(
        opened
            .doc_links_of(&extra)
            .expect("the overlay is published")
            .entries()
            .len(),
        1
    );

    assert!(session.host.close(&uri), "the overlay closes");
    let closed = session.host.snapshot();
    assert!(
        closed.doc_links_of(&extra).is_none(),
        "no published input holds the file, so the closed snapshot answers nothing for it"
    );
}

#[test]
fn a_deleted_sdk_declaration_is_never_answered_from_the_previous_target() {
    let mut session = Session::start();
    let path = session.uri_decl_path();
    assert_eq!(
        declaration(&session.page_index(), "./@ohos.uri:uri")
            .module
            .path,
        path
    );

    assert!(session.io.remove(path), "the SDK declaration is deleted");
    let project = Arc::new(
        ProjectModel::discover_with_error(&session.materialized.project_root)
            .expect("the fixture project rediscovers"),
    );
    let sdk = Arc::new(SdkModel::load(
        session.io.as_ref(),
        session.materialized.sdk_root.clone(),
    ));
    session
        .host
        .reload_project(project, sdk)
        .expect("the reload publishes");

    let after = session.page_index();
    assert!(
        matches!(
            entry(&after, "./@ohos.uri:uri").outcome,
            DocLinkOutcome::Unresolved(UnresolvedReason::NoModule)
        ),
        "a deleted module is unresolved, and the previous target is never served again: {:?}",
        entry(&after, "./@ohos.uri:uri").outcome
    );
}

#[test]
fn a_file_with_more_links_than_the_bound_is_cut_visibly() {
    let mut session = Session::start();
    let extra = session
        .materialized
        .project_root()
        .join("entry/src/main/ets/pages/Many.ets");
    let mut text = String::new();
    for index in 0..MAX_DOC_LINKS_PER_FILE + 3 {
        text.push_str(&format!("/** {{@link localName}} line {index} */\n"));
    }
    text.push_str("export const many = 1;\n");
    session
        .host
        .open(Document::from_path(path_to_uri(&extra), &extra, 1, text));
    let index = session
        .host
        .snapshot()
        .doc_links_of(&extra)
        .expect("the overlay is published");
    assert_eq!(
        index.entries().len(),
        MAX_DOC_LINKS_PER_FILE,
        "the bound is a deterministic prefix, not an unbounded scan"
    );
    assert!(
        !index.complete(),
        "and hitting it is reported rather than hidden"
    );
}

/// **.** A component page's `CommonMethod#member` owner is an
/// ambient global declared in `common.d.ts`, not a local of the page's module;
/// the ambient group is the owner set the SDK exposes.
#[test]
fn an_ambient_component_member_resolves_across_sdk_files() {
    const COMMON_REL: &str = "openharmony/ets/component/common.d.ts";
    const IMAGE_REL: &str = "openharmony/ets/component/image.d.ts";
    const COMMON: &str = "\
declare class CommonMethod {
  flexShrink(value: number): CommonMethod;
}
";
    const IMAGE: &str = "\
/** See {@link CommonMethod#flexShrink(value: number)}. */
declare const Image: ImageInterface;
interface ImageInterface {}
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(COMMON_REL, COMMON)
        .sdk_file(IMAGE_REL, IMAGE);
    let mut session = Session::start_fixture(fixture);
    let common = session.materialized.sdk_path(COMMON_REL);
    let image = session.materialized.sdk_path(IMAGE_REL);
    session
        .host
        .load_reachable(&[common.clone(), image.clone()]);
    let index = session
        .host
        .snapshot()
        .doc_links_of(&image)
        .expect("the image page is published");
    let member = declaration(&index, "CommonMethod#flexShrink(value: number)");
    assert_eq!(member.name.as_deref(), Some("flexShrink"));
    assert_eq!(member.module.path, common);
    assert!(matches!(
        entry(&index, "CommonMethod#flexShrink(value: number)").outcome,
        DocLinkOutcome::Resolved(_)
    ));
}

/// **.** The component documentation links sibling pages by their
/// file stem (`{@link ./span}`, `{@link common}`), not by a symbol in the
/// comment's own scope. Both spellings name the sibling's component
/// declaration, so the reader gets a declaration link instead of plain text.
#[test]
fn a_sibling_page_stem_resolves_its_component_declaration() {
    const SPAN_REL: &str = "openharmony/ets/component/span.d.ts";
    const COMMON_REL: &str = "openharmony/ets/component/common.d.ts";
    const SOURCE_REL: &str = "openharmony/ets/component/linked.d.ts";
    const SOURCE: &str = "\
/** {@link ./span} and {@link common} are sibling pages. */
export declare const linked: number;
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(
            SPAN_REL,
            "declare const Span: SpanInterface;\ninterface SpanInterface {}\n",
        )
        .sdk_file(
            COMMON_REL,
            "declare const Common: CommonInterface;\ninterface CommonInterface {}\n",
        )
        .sdk_file(SOURCE_REL, SOURCE);
    let mut session = Session::start_fixture(fixture);
    let span = session.materialized.sdk_path(SPAN_REL);
    let common = session.materialized.sdk_path(COMMON_REL);
    let source = session.materialized.sdk_path(SOURCE_REL);
    session
        .host
        .load_reachable(&[span.clone(), common.clone(), source.clone()]);
    let index = session
        .host
        .snapshot()
        .doc_links_of(&source)
        .expect("the source is published");
    let relative = declaration(&index, "./span");
    assert_eq!(relative.name.as_deref(), Some("Span"));
    assert_eq!(relative.module.path, span);
    let bare = declaration(&index, "common");
    assert_eq!(bare.name.as_deref(), Some("Common"));
    assert_eq!(bare.module.path, common);
}

/// **.** A documentation page that names a sibling component page
/// only in a comment (`{@link ./image_span}`) is itself the dependency: the
/// load publishes the page so the projection can link it, without the project
/// naming `ImageSpan` anywhere in code.
#[test]
fn a_documented_sibling_page_is_published_by_the_load() {
    const SPAN_REL: &str = "openharmony/ets/component/span.d.ts";
    const IMAGE_REL: &str = "openharmony/ets/component/image_span.d.ts";
    const SOURCE_REL: &str = "openharmony/ets/component/linked.d.ts";
    const SOURCE: &str = "\
/** {@link ./span} and {@link ./image_span} are sibling pages, {@link ./missing} is not. */
export declare const linked: number;
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(
            SPAN_REL,
            "declare const Span: SpanInterface;\ninterface SpanInterface {}\n",
        )
        .sdk_file(
            IMAGE_REL,
            "interface ImageSpanInterface {}\ndeclare const ImageSpan: ImageSpanInterface;\n",
        )
        .sdk_file(SOURCE_REL, SOURCE);
    let mut session = Session::start_fixture(fixture);
    let span = session.materialized.sdk_path(SPAN_REL);
    let image = session.materialized.sdk_path(IMAGE_REL);
    let source = session.materialized.sdk_path(SOURCE_REL);
    // Only the documentation page is seeded; the two sibling pages are the
    // loader's own documentation dependency.
    session.host.load_reachable(std::slice::from_ref(&source));
    let index = session
        .host
        .snapshot()
        .doc_links_of(&source)
        .expect("published");
    assert_eq!(declaration(&index, "./span").module.path, span);
    assert_eq!(
        declaration(&index, "./image_span").name.as_deref(),
        Some("ImageSpan")
    );
    assert_eq!(declaration(&index, "./image_span").module.path, image);
    assert!(matches!(
        entry(&index, "./missing").outcome,
        DocLinkOutcome::Unresolved(_)
    ));
}

/// **.** An unqualified link inside a member's documentation names
/// that member's declaration, including one inherited from a base class
/// (`GridAttribute extends CommonMethod`). The enclosing declaration is the
/// identity; a same-named declaration elsewhere is not evidence.
#[test]
fn an_unqualified_link_resolves_in_the_enclosing_declaration() {
    const COMMON_REL: &str = "openharmony/ets/component/common.d.ts";
    const GRID_REL: &str = "openharmony/ets/component/grid.d.ts";
    const OTHER_REL: &str = "openharmony/ets/component/other.d.ts";
    const COMMON: &str = "\
declare class CommonMethod<T> {
  flexShrink(value: number): T;
}
";
    const GRID: &str = "\
declare class GridAttribute extends CommonMethod<GridAttribute> {
  /** {@link flexShrink} is inherited; {@link missing} is not a member. */
  columnsTemplate(value: string): GridAttribute;
}
";
    const OTHER: &str = "\
declare class Other {
  flexShrink(value: number): Other;
}
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(COMMON_REL, COMMON)
        .sdk_file(GRID_REL, GRID)
        .sdk_file(OTHER_REL, OTHER);
    let mut session = Session::start_fixture(fixture);
    let common = session.materialized.sdk_path(COMMON_REL);
    let grid = session.materialized.sdk_path(GRID_REL);
    session.host.load_reachable(&[common.clone(), grid.clone()]);
    let index = session
        .host
        .snapshot()
        .doc_links_of(&grid)
        .expect("published");
    let member = declaration(&index, "flexShrink");
    assert_eq!(member.name.as_deref(), Some("flexShrink"));
    assert_eq!(member.module.path, common);
    assert!(matches!(
        entry(&index, "missing").outcome,
        DocLinkOutcome::Unresolved(_)
    ));
}

/// **.** A module spelling with no symbol (`{@link
/// @ohos.arkui.ArcList}`) and one whose symbol is the page's own name
/// (`{@link @ohos.multimedia.image: image.ImageInfo}` with the author's space)
/// name a whole declaration surface, not a member of the comment's file.
#[test]
fn a_module_page_resolves_its_surface() {
    const ARC_REL: &str = "openharmony/ets/api/@ohos.arkui.ArcList.d.ts";
    const IMAGE_REL: &str = "openharmony/ets/api/@ohos.multimedia.image.d.ts";
    const SOURCE_REL: &str = "openharmony/ets/component/linked.d.ts";
    const ARC: &str = "\
export declare class ArcListAttribute {}
export declare const ArcList: ArcListAttribute;
";
    const IMAGE: &str = "\
declare namespace image {
  interface ImageInfo {}
}
export default image;
";
    const SOURCE: &str = "\
/** {@link @ohos.arkui.ArcList} and {@link @ohos.multimedia.image: image.ImageInfo}. */
export declare const linked: number;
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(ARC_REL, ARC)
        .sdk_file(IMAGE_REL, IMAGE)
        .sdk_file(SOURCE_REL, SOURCE);
    let mut session = Session::start_fixture(fixture);
    let arc = session.materialized.sdk_path(ARC_REL);
    let image = session.materialized.sdk_path(IMAGE_REL);
    let source = session.materialized.sdk_path(SOURCE_REL);
    session.host.load_reachable(std::slice::from_ref(&source));
    let index = session
        .host
        .snapshot()
        .doc_links_of(&source)
        .expect("published");
    let arc_decl = declaration(&index, "@ohos.arkui.ArcList");
    assert!(arc_decl.module_surface);
    assert_eq!(arc_decl.module.path, arc);
    let image_decl = declaration(&index, "@ohos.multimedia.image:");
    assert!(image_decl.module_surface);
    assert_eq!(image_decl.module.path, image);
}

/// **.** A slash target names a declaration path beside the
/// documenting API module (`bundleManager/BundleInfo`), not a local symbol.
#[test]
fn a_documented_path_resolves_beside_the_module() {
    const SOURCE_REL: &str = "openharmony/ets/api/@ohos.bundle.bundleManager.d.ts";
    const INFO_REL: &str = "openharmony/ets/api/bundleManager/BundleInfo.d.ts";
    const SOURCE: &str = "\
/** {@link bundleManager/BundleInfo} and {@link bundleManager/Missing}. */
export declare const bundleManager: number;
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(SOURCE_REL, SOURCE)
        .sdk_file(
            INFO_REL,
            "export declare class BundleInfo { name: string; }\n",
        );
    let mut session = Session::start_fixture(fixture);
    let source = session.materialized.sdk_path(SOURCE_REL);
    let info = session.materialized.sdk_path(INFO_REL);
    session.host.load_reachable(std::slice::from_ref(&source));
    let index = session
        .host
        .snapshot()
        .doc_links_of(&source)
        .expect("published");
    let bundle = declaration(&index, "bundleManager/BundleInfo");
    assert_eq!(bundle.name.as_deref(), Some("BundleInfo"));
    assert_eq!(bundle.module.path, info);
    assert!(matches!(
        entry(&index, "bundleManager/Missing").outcome,
        DocLinkOutcome::Unresolved(_)
    ));
}

/// **.** An `api/` module documents the application context classes
/// beside it by bare name (`api/application/UIAbilityContext.d.ts`).
#[test]
fn an_application_context_resolves_beside_the_api_module() {
    const SOURCE_REL: &str = "openharmony/ets/api/@ohos.arkui.UIContext.d.ts";
    const CONTEXT_REL: &str = "openharmony/ets/api/application/UIAbilityContext.d.ts";
    const SOURCE: &str = "\
/** Returns {@link UIAbilityContext}. */
export declare class UIContext {}
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(SOURCE_REL, SOURCE)
        .sdk_file(
            CONTEXT_REL,
            "declare class UIAbilityContext extends Context {}\n",
        );
    let mut session = Session::start_fixture(fixture);
    let source = session.materialized.sdk_path(SOURCE_REL);
    let context = session.materialized.sdk_path(CONTEXT_REL);
    session.host.load_reachable(std::slice::from_ref(&source));
    let index = session
        .host
        .snapshot()
        .doc_links_of(&source)
        .expect("published");
    let found = declaration(&index, "UIAbilityContext");
    assert_eq!(found.name.as_deref(), Some("UIAbilityContext"));
    assert_eq!(found.module.path, context);
}

/// **.** A page need not publish a declaration named after its
/// stem (`gesture` declares no `Gesture`); the page's module surface is the
/// destination, not an unresolved link.
#[test]
fn a_page_without_a_stem_declaration_resolves_the_page() {
    const SOURCE_REL: &str = "openharmony/ets/component/swiper.d.ts";
    const GESTURE_REL: &str = "openharmony/ets/component/gesture.d.ts";
    const SOURCE: &str = "\
/** A {@link gesture} handles the swipe. */
export declare const swiper: number;
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(SOURCE_REL, SOURCE)
        .sdk_file(GESTURE_REL, "declare class GestureHandler {}\n");
    let mut session = Session::start_fixture(fixture);
    let source = session.materialized.sdk_path(SOURCE_REL);
    let gesture = session.materialized.sdk_path(GESTURE_REL);
    session.host.load_reachable(std::slice::from_ref(&source));
    let index = session
        .host
        .snapshot()
        .doc_links_of(&source)
        .expect("published");
    let page = declaration(&index, "gesture");
    assert!(page.module_surface);
    assert_eq!(page.module.path, gesture);
}

/// A link written in a tag (`@returns … {@link X}`) is part of the same
/// documentation block and must be indexed like a body link.
#[test]
fn a_link_inside_a_tag_is_indexed() {
    const SOURCE_REL: &str = "openharmony/ets/api/@ohos.arkui.UIContext.d.ts";
    const CONTEXT_REL: &str = "openharmony/ets/api/application/UIAbilityContext.d.ts";
    const SOURCE: &str = "\
export declare class UIContext {
  /**
   * Obtains the host context.
   * @returns Context of the ability, or {@link UIAbilityContext}.
   */
  getHostContext(): UIAbilityContext;
}
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(SOURCE_REL, SOURCE)
        .sdk_file(CONTEXT_REL, "declare class UIAbilityContext {}\n");
    let mut session = Session::start_fixture(fixture);
    let source = session.materialized.sdk_path(SOURCE_REL);
    session.host.load_reachable(std::slice::from_ref(&source));
    let index = session
        .host
        .snapshot()
        .doc_links_of(&source)
        .expect("published");
    assert!(
        index
            .entries()
            .iter()
            .any(|entry| matches!(&entry.link.target, DocLinkTarget::Local { name } if name == "UIAbilityContext")),
        "the tag link is indexed: {:?}",
        index.entries().iter().map(spelled).collect::<Vec<_>>()
    );
    assert_eq!(
        declaration(&index, "UIAbilityContext").name.as_deref(),
        Some("UIAbilityContext")
    );
}

/// A tag link is rendered in the documentation, not only indexed: the
/// projection's rewrite range covers the tag text.
#[test]
fn a_link_inside_a_tag_is_rendered() {
    const SOURCE_REL: &str = "openharmony/ets/api/@ohos.arkui.UIContext.d.ts";
    const CONTEXT_REL: &str = "openharmony/ets/api/application/UIAbilityContext.d.ts";
    const SOURCE: &str = "\
export declare class UIContext {
  /**
   * Obtains the host context.
   * @returns Context of the ability, or {@link UIAbilityContext}.
   */
  getHostContext(): UIAbilityContext;
}
";
    let fixture = SdkFixture::new()
        .sdk_file(URI_DECL_REL, URI_DECL)
        .sdk_file(SOURCE_REL, SOURCE)
        .sdk_file(CONTEXT_REL, "declare class UIAbilityContext {}\n");
    let mut session = Session::start_fixture(fixture);
    let source = session.materialized.sdk_path(SOURCE_REL);
    session.host.load_reachable(std::slice::from_ref(&source));
    let declaration = TextRange::empty((SOURCE.find("getHostContext").unwrap() as u32).into());
    let doc = extract_doc(SOURCE, declaration).expect("the method is documented");
    let snapshot = session.host.snapshot();
    let rendered = render_docs_linked(
        &snapshot,
        &[DocSource {
            doc,
            text: SOURCE,
            path: Some(&source),
            declaration,
        }],
        DocMarkup::Markdown,
    )
    .expect("the documentation renders");
    assert!(
        rendered.contains("[UIAbilityContext](file://"),
        "the tag link is rendered: {rendered:?}"
    );
}
