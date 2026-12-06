//! precise Go to Definition for JSDoc inline links
//! (`{@link ./@ohos.uri:uri}`).
//!
//! The feature ([`arkts_lsp::features::definition::definitions`]) consumes the
//! shared inline-link model and the
//! consumer pattern: one parse, one resolution, and the *model's own* verdict
//! about which part of a tag the caret is in. This file pins that verdict's
//! projection into definition locations — and above all the rule the issue was
//! opened for: **a link that does not resolve answers nothing, never the
//! same-named declaration of the commenting file.** Every refusal test plants a
//! top-level declaration of the link's name in the file that carries the
//! comment, so a name-based fallback would have somewhere to land.
//!
//! # The fixture
//!
//! The texts are the model's own fixture (`URI_DECL`, `DUP_DECL`, the
//! cyclic pair, and the `PAGE` that declares `namespace uri` locally to catch
//! the fallback), materialized hermetically through `SdkFixture` over the
//! recording `MemLoaderIo`. Overlays (`host.open`) add the shapes the model
//! needs but `PAGE` does not carry — the unresolved-with-same-named-locals file
//! and the CRLF/emoji pair — because an overlay is what a `didOpen` publishes.
//!
//! # What is pinned
//!
//! * success — the `module:symbol`, dotted-member and bare-member shapes land on
//!   the SDK declaration or member, never the same-named local, at every
//!   position of the symbol part; the module part answers its file's start; the
//!   label navigates to its target; a project sibling and a declaration reached
//!   through a re-export barrel land on the origin;
//! * refusal — a missing module, an ambiguous name, a cyclic re-export, a name
//!   the module does not carry, a URL, a refused scheme and the tag's own syntax
//!   answer the empty list despite the planted local; a malformed tag is not the
//!   model's and keeps the pre-existing answer;
//! * coordinates — the projection is UTF-16 exact on both sides (a CRLF comment
//!   with an emoji before the tag, and a target line whose declaration name
//!   follows an emoji);
//! * freshness — an SDK reload moves the answer with the declaration, an edit
//!   that breaks the link answers the new text only, a deleted SDK declaration
//!   answers nothing, and a closed overlay answers nothing;
//! * cost — the whole battery performs **zero** provider reads, measured with
//!   the recording provider rather than argued;
//! * protocol — `initialize` → `didOpen` → `definition` → `didChange` →
//!   `definition` → restored → `didClose` replayed through the real dispatcher,
//!   including closing a document no input publishes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of_any, position_at};
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, await_preload, await_sdk_warmup, definition_request, did_change, did_close,
    initialize_request, initialized, receive_response, receive_result, send_did_open,
    shutdown_session, spawn_server_with_io, uri_of,
};
use arkts_lsp_test_support::sdk_fixture::{Materialized, SdkFixture};
use lsp_server::{Connection, Message};

// ------------------------------------------------------------------ fixture

/// The SDK declaration the links resolve into: the `declare namespace … export
/// default` shape every real `@ohos.*` module publishes.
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

/// A module whose exported const and whose default namespace member both carry
/// the name `dup`: the one genuine ambiguity the resolver refuses to pick in.
const DUP_DECL: &str = "\
export declare const dup: number;
declare namespace dupSpace {
  const dup: number;
}
export default dupSpace;
";

/// The cyclic import-forward pair: a chain that must terminate, not guess.
const CYCLE_A_DECL: &str = "import { thing } from './@ohos.cycle.b';\nexport { thing };\n";
const CYCLE_B_DECL: &str = "import { thing } from './@ohos.cycle.a';\nexport { thing };\n";

const URI_DECL_REL: &str = "openharmony/ets/api/@ohos.uri.d.ts";
const DUP_DECL_REL: &str = "openharmony/ets/api/@ohos.dup.d.ts";
const CYCLE_A_REL: &str = "openharmony/ets/api/@ohos.cycle.a.d.ts";
const CYCLE_B_REL: &str = "openharmony/ets/api/@ohos.cycle.b.d.ts";

/// The page under test. `declare namespace uri` is the **same-named local**
/// symbol a `./@ohos.uri:uri` link must never fall back to, and `localName`
/// is the file's own declaration a bare link resolves to.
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

/// A second page whose only job is to import `@ohos.uri`, so the ordinary
/// load publishes the SDK declaration the links resolve into.
const USE_REL: &str = "entry/src/main/ets/pages/Use.ets";
const USE: &str = "import uri from '@ohos.uri';\nexport const used = uri;\n";

/// A project declaration and the barrel that re-exports it.
const UTILS_REL: &str = "entry/src/main/ets/pages/Utils.ets";
const UTILS: &str = "export const util = 1;\n";
const BARREL_REL: &str = "entry/src/main/ets/pages/Barrel.ets";
const BARREL: &str = "export { util } from './Utils';\n";

/// An overlay page that plants a **same-named top-level declaration for every
/// refusal shape the model can answer**, so each empty answer proves the
/// feature refused rather than simply found nothing to fall back to. The last
/// link is the success case again, in the middle of all those locals.
const SCRATCH_REL: &str = "entry/src/main/ets/pages/Scratch.ets";
const SCRATCH: &str = "\
const thing = 1;
const Nothing = 2;
const dup = 3;
declare namespace uri {
  const late: number;
}
/**
 * {@link ./@ohos.missing:thing} names no module at all,
 * {@link ./@ohos.dup:dup} is ambiguous,
 * {@link ./@ohos.cycle.a:thing} re-exports in a cycle,
 * {@link ./@ohos.uri:Nothing} names no member of the SDK module,
 * {@link javascript:alert(1)} is a refused scheme, and
 * {@link ./@ohos.uri:uri} still names the SDK namespace.
 */
export const scratch = 1;
";

/// An overlay holding only malformed tags: nothing here is a model entry, so
/// nothing here is the doc-link reader's to answer either.
const MALFORMED_REL: &str = "entry/src/main/ets/pages/Malformed.ets";
const MALFORMED: &str = "\
/**
 * {@linkx ./@ohos.missing:thing} is not this model's tag,
 * {@link} has no target, and
 * {@link ./@ohos.missing:thing
 */
export const malformed = 1;
";

/// The CRLF/emoji pair: a source comment whose caret column counts an emoji
/// before the tag, jumping into a target line whose declaration name follows
/// an emoji in the same line — the projection must stay UTF-16 exact on both
/// sides of the jump.
const CRAB_REL: &str = "entry/src/main/ets/pages/Crab.ets";
const CRAB: &str =
    "/**\r\n * \u{1f980} {@link ./Wide:hit} is the link.\r\n */\r\nexport const crab = 1;\r\n";
const WIDE_REL: &str = "entry/src/main/ets/pages/Wide.ets";
const WIDE: &str = "let crab = \"\u{1f980}\"; export const hit = 1;\r\n";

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

    /// A session whose `@ohos.uri.d.ts` holds `uri_decl`, so a reload is
    /// observed as a moved declaration rather than assumed.
    fn start_with(uri_decl: &str) -> Session {
        let fixture = SdkFixture::new()
            .sdk_file(URI_DECL_REL, uri_decl)
            .sdk_file(DUP_DECL_REL, DUP_DECL)
            .sdk_file(CYCLE_A_REL, CYCLE_A_DECL)
            .sdk_file(CYCLE_B_REL, CYCLE_B_DECL)
            .project_file(PAGE_REL, PAGE)
            .project_file(USE_REL, USE)
            .project_file(UTILS_REL, UTILS)
            .project_file(BARREL_REL, BARREL);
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
        host.load_reachable(&[
            materialized.sdk_path(URI_DECL_REL),
            materialized.sdk_path(DUP_DECL_REL),
            materialized.sdk_path(CYCLE_A_REL),
            materialized.sdk_path(CYCLE_B_REL),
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

    fn utils_path(&self) -> PathBuf {
        self.materialized.path(UTILS_REL)
    }

    fn uri_decl_path(&self) -> PathBuf {
        self.materialized.sdk_path(URI_DECL_REL)
    }

    /// Open `text` at the project-relative `rel` as an overlay and answer its
    /// URI — the `didOpen` the feature would really see.
    fn open_overlay(&mut self, rel: &str, text: &str, version: i32) -> String {
        let path = self.materialized.project_root().join(rel);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, version, text));
        uri
    }

    /// `definitions` for `uri` at `position` over the host's current snapshot.
    fn ask(&self, uri: &str, position: lsp_types::Position) -> Vec<lsp_types::Location> {
        definitions(&self.host.snapshot(), uri, position)
    }
}

// ------------------------------------------------------------------ helpers

/// Which part of a `{@link …}` tag the caret sits on, addressed by the same
/// names the model uses — the tag syntax, the module part, the symbol part,
/// the label, and the boundaries between them.
#[derive(Clone, Copy, Debug)]
enum LinkPart {
    /// The opening `{`.
    OpenBrace,
    /// The `@`.
    AtSign,
    /// The first letter of the tag name.
    TagName,
    /// The module part's first unit.
    ModuleStart,
    /// The `:` separator.
    Colon,
    /// The symbol part's first unit.
    SymbolStart,
    /// One unit into the symbol part.
    SymbolMid,
    /// The symbol part's last unit.
    SymbolLast,
    /// The label's first unit.
    LabelStart,
    /// The closing `}` — the symbol part's exclusive end when the target runs
    /// up to it: the model's ranges are half-open, so this is tag, not symbol.
    ClosingBrace,
}

/// The UTF-16 position of one part of one `{@link …}` tag as `text` spells it.
/// `tag` is the whole tag, exactly as the fixture wrote it; `occurrence` picks
/// which copy. The offsets are derived from the tag's own bytes, so a test
/// cannot silently land a "symbol" caret on the separator.
fn caret_in(text: &str, tag: &str, occurrence: usize, part: LinkPart) -> lsp_types::Position {
    let at = offset_of_any(text, tag, occurrence);
    let lead = "{@link ".len();
    let body = &tag[lead..tag.len() - 1];
    let body_at = at + lead;
    let target_end = body.find('|').unwrap_or(body.len());
    let target = &body[..target_end];
    let symbol_off = target.find(':').map_or(0, |colon| colon + 1);
    let byte = match part {
        LinkPart::OpenBrace => at,
        LinkPart::AtSign => at + 1,
        LinkPart::TagName => at + 2,
        LinkPart::ModuleStart => body_at,
        LinkPart::Colon => {
            assert!(target.contains(':'), "{tag} spells no module part");
            body_at + target.find(':').expect("colon")
        }
        LinkPart::SymbolStart => body_at + symbol_off,
        LinkPart::SymbolMid => body_at + symbol_off + 1,
        LinkPart::SymbolLast => body_at + target.len() - 1,
        LinkPart::LabelStart => {
            assert!(target_end < body.len(), "{tag} spells no label");
            body_at + target_end + 1
        }
        LinkPart::ClosingBrace => at + tag.len() - 1,
    };
    position_at(text, byte)
}

/// The location of one declaration's **name token**: `spelling` is a unique
/// snippet ending with the name (e.g. `"namespace uri"`), measured in `text` —
/// the declaring file's own published text — so the expected range is the
/// reader's own coordinate, not something the feature handed back.
fn name_location(path: &Path, text: &str, spelling: &str) -> lsp_types::Location {
    let name = spelling
        .rsplit(' ')
        .next()
        .expect("the spelling has a final word");
    let at = offset_of_any(text, spelling, 0) + spelling.len() - name.len();
    lsp_types::Location {
        uri: uri_of(path),
        range: lsp_types::Range {
            start: position_at(text, at),
            end: position_at(text, at + name.len()),
        },
    }
}

/// The location a module-name caret answers: the first source item through the
/// document end.
fn module_location(path: &Path, text: &str, first: &str) -> lsp_types::Location {
    let start = offset_of_any(text, first, 0);
    lsp_types::Location {
        uri: uri_of(path),
        range: lsp_types::Range {
            start: position_at(text, start),
            end: position_at(text, text.len()),
        },
    }
}

// ------------------------------------------------------------------ success

/// The acceptance case of the issue: `{@link ./@ohos.uri:uri}` in a file that
/// itself declares `namespace uri` jumps to the **SDK declaration**, at the
/// namespace's own name token — never to the local same-named symbol.
#[test]
fn the_sdk_namespace_link_jumps_to_the_sdk_declaration_not_the_local_name() {
    let session = Session::start();
    let page = path_to_uri(&session.page_path());

    let answer = session.ask(
        &page,
        caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::SymbolStart),
    );
    assert_eq!(
        answer,
        vec![name_location(
            &session.uri_decl_path(),
            URI_DECL,
            "namespace uri",
        )],
        "the symbol part lands on the SDK namespace's name token"
    );
    assert_ne!(
        answer[0].uri,
        uri_of(&session.page_path()),
        "and never the page's own `declare namespace uri`",
    );
}

/// The **SDK-comment origin** of the issue's first acceptance criterion: the
/// same `uri` link must jump from the SDK declaration's own comment, not only
/// from a project comment. `@ohos.uri.d.ts` documents itself with
/// `{@link ./@ohos.uri:uri}`, naming the sibling declaration **relative to the
/// file the comment lives in** — the `./` retry in the resolver's module-path
/// rule. The model resolves that (pinned in `tests/features/doc_links.rs`); this pins
/// that the definition feature *projects* the same verdict: the symbol part
/// lands on that SDK file's own namespace name token, and the module part names
/// that file's complete source span.
#[test]
fn a_link_in_the_sdk_comment_itself_jumps_within_that_sdk_file() {
    let session = Session::start();
    let sdk = path_to_uri(&session.uri_decl_path());

    assert_eq!(
        session.ask(
            &sdk,
            caret_in(
                URI_DECL,
                "{@link ./@ohos.uri:uri}",
                0,
                LinkPart::SymbolStart
            ),
        ),
        vec![name_location(
            &session.uri_decl_path(),
            URI_DECL,
            "namespace uri",
        )],
        "the SDK comment's symbol part lands on its own file's namespace name token",
    );
    assert_eq!(
        session.ask(
            &sdk,
            caret_in(
                URI_DECL,
                "{@link ./@ohos.uri:uri}",
                0,
                LinkPart::ModuleStart
            ),
        ),
        vec![module_location(
            &session.uri_decl_path(),
            URI_DECL,
            "declare namespace uri",
        )],
        "the module part of the sibling spelling names the SDK file itself",
    );
}

/// Every position of the symbol part — its first unit, a middle one and its
/// last — answers the same declaration, while every position of the tag's own
/// syntax (`{`, `@`, the tag name, the `:` separator, the closing `}`, whose
/// offset is also the symbol part's exclusive end) answers nothing. The
/// anchor is never asked for a position the model owns.
#[test]
fn the_symbol_part_answers_at_every_position_and_the_tag_syntax_never_does() {
    let session = Session::start();
    let page = path_to_uri(&session.page_path());
    let tag = "{@link ./@ohos.uri:uri}";
    let target = vec![name_location(
        &session.uri_decl_path(),
        URI_DECL,
        "namespace uri",
    )];

    for part in [
        LinkPart::SymbolStart,
        LinkPart::SymbolMid,
        LinkPart::SymbolLast,
    ] {
        assert_eq!(
            session.ask(&page, caret_in(PAGE, tag, 0, part)),
            target,
            "the symbol part answers at {part:?}"
        );
    }
    for part in [
        LinkPart::OpenBrace,
        LinkPart::AtSign,
        LinkPart::TagName,
        LinkPart::Colon,
        LinkPart::ClosingBrace,
    ] {
        assert!(
            session.ask(&page, caret_in(PAGE, tag, 0, part)).is_empty(),
            "the tag's own syntax at {part:?} is the model's, and carries no target",
        );
    }
}

/// The **module part** names the module: it answers the complete source span of
/// the file that carries the resolved declaration, the module-target convention
/// a module specifier already uses. For the barrel spelling, both the direct
/// `{@link ./Utils:util}` and the forwarded `{@link ./Barrel:util}` name that
/// one file, so the two parts of a link never disagree about a file.
#[test]
fn the_module_part_answers_the_file_holding_the_resolved_declaration() {
    let session = Session::start();
    let page = path_to_uri(&session.page_path());
    let utils = session.utils_path();

    for tag in ["{@link ./Utils:util}", "{@link ./Barrel:util}"] {
        assert_eq!(
            session.ask(&page, caret_in(PAGE, tag, 0, LinkPart::ModuleStart)),
            vec![module_location(&utils, UTILS, "export")],
            "the module part of {tag} names the file its symbol lives in",
        );
    }
    assert_eq!(
        session.ask(
            &page,
            caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::ModuleStart),
        ),
        vec![module_location(
            &session.uri_decl_path(),
            URI_DECL,
            "declare namespace uri",
        )],
        "the SDK module part names the SDK declaration file",
    );
}

/// A qualified member (`uri.URI`) and the bare member (`URI`) are one symbol
/// part each and land on the member's own name token; the label of the
/// qualified link navigates to the same declaration, because the label is
/// that link's display text.
#[test]
fn member_links_and_their_label_land_on_the_member() {
    let session = Session::start();
    let page = path_to_uri(&session.page_path());
    let member = vec![name_location(
        &session.uri_decl_path(),
        URI_DECL,
        "interface URI",
    )];

    assert_eq!(
        session.ask(
            &page,
            caret_in(
                PAGE,
                "{@link ./@ohos.uri:uri.URI|the URI interface}",
                0,
                LinkPart::SymbolStart
            ),
        ),
        member,
        "the qualified member lands on the interface",
    );
    assert_eq!(
        session.ask(
            &page,
            caret_in(
                PAGE,
                "{@link ./@ohos.uri:uri.URI|the URI interface}",
                0,
                LinkPart::SymbolMid
            ),
        ),
        member,
        "anywhere in the dotted symbol is the same one part",
    );
    assert_eq!(
        session.ask(
            &page,
            caret_in(
                PAGE,
                "{@link ./@ohos.uri:uri.URI|the URI interface}",
                0,
                LinkPart::LabelStart
            ),
        ),
        member,
        "the label navigates to its target",
    );
    assert_eq!(
        session.ask(
            &page,
            caret_in(PAGE, "{@link ./@ohos.uri:URI}", 0, LinkPart::SymbolStart),
        ),
        member,
        "the member written bare resolves the same",
    );
}

/// A project sibling's own export and the same declaration through a re-export
/// barrel both land on the **origin** declaration's name token — the shared
/// resolver's re-export route, never the barrel file and never a re-declared
/// name.
#[test]
fn a_sibling_export_and_a_re_export_jump_to_the_origin_declaration() {
    let session = Session::start();
    let page = path_to_uri(&session.page_path());
    let origin = vec![name_location(&session.utils_path(), UTILS, "const util")];

    for tag in ["{@link ./Utils:util}", "{@link ./Barrel:util}"] {
        assert_eq!(
            session.ask(&page, caret_in(PAGE, tag, 0, LinkPart::SymbolStart)),
            origin,
            "{tag} names the declaration itself",
        );
    }
}

/// A bare `{@link localName}` is resolved where the comment lives — the
/// model's local rule — and lands on this file's own declaration. This is a
/// resolution, not a fallback: the answer comes from the same entry the
/// refusal tests below route through.
#[test]
fn a_local_name_link_jumps_to_the_declaration_it_names() {
    let session = Session::start();
    let page = path_to_uri(&session.page_path());

    assert_eq!(
        session.ask(
            &page,
            caret_in(PAGE, "{@link localName}", 0, LinkPart::SymbolStart),
        ),
        vec![name_location(&session.page_path(), PAGE, "const localName")],
    );
}

// ----------------------------------------------------------------- refusal

/// The issue's core rule, end to end: every refusal shape the model can
/// answer — no module, ambiguous, cyclic chain, no such member, refused
/// scheme — answers the empty list, and each does so in a file that carries a
/// **same-named top-level declaration**. A name-based fallback would answer
/// those; the feature reads the entry's outcome instead. The last link,
/// resolved, still jumps to the SDK through the same file.
#[test]
fn an_unresolved_or_refused_target_never_falls_back_to_the_same_named_local() {
    let mut session = Session::start();
    let scratch = session.open_overlay(SCRATCH_REL, SCRATCH, 1);

    for tag in [
        "{@link ./@ohos.missing:thing}",
        "{@link ./@ohos.dup:dup}",
        "{@link ./@ohos.cycle.a:thing}",
        "{@link ./@ohos.uri:Nothing}",
        "{@link javascript:alert(1)}",
    ] {
        for part in [LinkPart::SymbolStart, LinkPart::ModuleStart] {
            assert!(
                session
                    .ask(&scratch, caret_in(SCRATCH, tag, 0, part))
                    .is_empty(),
                "{tag} answers nothing at the {part:?} even though a same-named \
                 declaration of it is right here in this file",
            );
        }
    }

    // The success shape in the same file: the local `declare namespace uri`
    // is present and still loses to the SDK module the link names.
    assert_eq!(
        session.ask(
            &scratch,
            caret_in(SCRATCH, "{@link ./@ohos.uri:uri}", 0, LinkPart::SymbolStart),
        ),
        vec![name_location(
            &session.uri_decl_path(),
            URI_DECL,
            "namespace uri",
        )],
    );
}

/// A URL is a link, not a declaration target: no position of it — the scheme
/// and host text, the label — answers a location, even though its text
/// contains `uri` and the page declares `namespace uri`. A malformed tag is
/// absent from the model altogether, so it is not the doc-link reader's to
/// answer either, and it keeps the pre-existing empty answer.
#[test]
fn a_url_a_scheme_and_a_malformed_tag_answer_nothing() {
    let mut session = Session::start();
    let page = path_to_uri(&session.page_path());

    for part in [
        LinkPart::ModuleStart,
        LinkPart::SymbolStart,
        LinkPart::LabelStart,
    ] {
        assert!(
            session
                .ask(
                    &page,
                    caret_in(PAGE, "{@link https://example.com/uri|docs}", 0, part),
                )
                .is_empty(),
            "the URL tag answers nothing at {part:?}",
        );
    }

    let malformed = session.open_overlay(MALFORMED_REL, MALFORMED, 1);
    for (tag, byte_offset) in [
        ("{@linkx ./@ohos.missing:thing}", "{@linkx ".len()),
        ("{@link}", "{@link".len()),
    ] {
        let at = offset_of_any(MALFORMED, tag, 0) + byte_offset;
        assert!(
            session
                .ask(&malformed, position_at(MALFORMED, at))
                .is_empty(),
            "{tag} is not a tag the model knows",
        );
    }
    // The unterminated `{@link …` without any closing brace: not a tag.
    let at = offset_of_any(MALFORMED, "{@link ./@ohos.missing:thing", 0) + "{@link ".len();
    assert!(
        session
            .ask(&malformed, position_at(MALFORMED, at))
            .is_empty(),
        "an unterminated tag manufactures no target",
    );
}

// ------------------------------------------------------------- coordinates

/// The jump is UTF-16 exact on both sides: the caret line of a CRLF comment
/// carries an emoji before the tag, and the target line carries an emoji
/// before the declaration's name — the answer's columns count UTF-16 units,
/// and the `\r\n` pair is one break, not two.
#[test]
fn a_crlf_and_emoji_source_and_target_keep_utf16_precise_anchors() {
    let mut session = Session::start();
    let crab = session.open_overlay(CRAB_REL, CRAB, 1);
    session.open_overlay(WIDE_REL, WIDE, 1);
    let wide = session.materialized.project_root().join(WIDE_REL);

    let answer = session.ask(
        &crab,
        caret_in(CRAB, "{@link ./Wide:hit}", 0, LinkPart::SymbolStart),
    );
    assert_eq!(
        answer,
        vec![name_location(&wide, WIDE, "const hit")],
        "the name token after the emoji is projected by UTF-16 units",
    );
    let caret = caret_in(CRAB, "{@link ./Wide:hit}", 0, LinkPart::SymbolStart);
    assert_eq!(caret.line, 1, "the tag is on the comment's second line");
    assert!(
        caret.character > "{@link ./Wide:".len() as u32,
        "the caret column itself counted the emoji's two UTF-16 units: {caret:?}",
    );
}

// -------------------------------------------------------------- freshness

/// A **didChange** that breaks the link is answered by the new text alone: the
/// same caret now names a module that does not exist, and the page's local
/// `namespace uri` does not stand in — while the other link on the same
/// untouched line keeps its SDK answer. The snapshot taken before the edit
/// keeps its own answer for the text it saw.
#[test]
fn an_edited_link_is_answered_from_the_new_text_only() {
    let mut session = Session::start();
    let page_path = session.page_path();
    let page = path_to_uri(&page_path);
    session.open_overlay(PAGE_REL, PAGE, 1);
    let before = session.host.snapshot();

    let uri_caret = caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::SymbolStart);
    let target = vec![name_location(
        &session.uri_decl_path(),
        URI_DECL,
        "namespace uri",
    )];
    assert_eq!(
        definitions(&before, &page, uri_caret),
        target,
        "the unedited overlay navigates",
    );

    // The client's own edit: the same overlay re-opened with the link's
    // module broken. The caret offset is unchanged (the line did not move).
    let edited = PAGE.replace("{@link ./@ohos.uri:uri}", "{@link ./@ohos.missing:uri}");
    session.open_overlay(PAGE_REL, &edited, 2);

    assert!(
        session.ask(&page, uri_caret).is_empty(),
        "the broken link answers nothing, not the local namespace uri",
    );
    assert_eq!(
        session.ask(
            &page,
            // The caret is measured in the **edited** text: the replacement
            // before this tag shifted its columns on the same line, and the
            // answer must follow the new text's own coordinates.
            caret_in(&edited, "{@link ./@ohos.uri:URI}", 0, LinkPart::SymbolStart),
        ),
        vec![name_location(
            &session.uri_decl_path(),
            URI_DECL,
            "interface URI"
        )],
        "the untouched link on the same line still resolves",
    );
    assert_eq!(
        definitions(&before, &page, uri_caret),
        target,
        "and the snapshot that saw the old text keeps its own answer",
    );
}

/// A **reloaded SDK**: the declaration moved, so the answer moves with it.
/// The previous target — the old name token's range — is never served again.
#[test]
fn a_reloaded_sdk_declaration_moves_the_target_with_it() {
    let mut session = Session::start();
    let page = path_to_uri(&session.page_path());
    let caret = caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::SymbolStart);
    let old_target = name_location(&session.uri_decl_path(), URI_DECL, "namespace uri");
    assert_eq!(session.ask(&page, caret), vec![old_target.clone()]);

    const SHIFT: &str = "// a new leading line\n";
    let shifted = format!("{SHIFT}{URI_DECL}");
    assert!(
        session
            .io
            .set_text(session.uri_decl_path(), shifted.clone()),
        "the SDK declaration is a registered input",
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

    let new_target = name_location(&session.uri_decl_path(), &shifted, "namespace uri");
    assert_ne!(
        new_target.range, old_target.range,
        "the reload moved the declaration by a whole line",
    );
    assert_eq!(
        session.ask(&page, caret),
        vec![new_target],
        "the jump lands on the reloaded declaration, not the previous identity",
    );
}

/// A **deleted SDK declaration** answers nothing. The strongest form of the
/// no-fallback rule: the page still declares `namespace uri` itself, and the
/// link's target is simply gone.
#[test]
fn a_deleted_sdk_declaration_answers_nothing_not_the_local_name() {
    let mut session = Session::start();
    let page = path_to_uri(&session.page_path());
    let caret = caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::SymbolStart);
    assert!(
        !session.ask(&page, caret).is_empty(),
        "the link resolves first"
    );

    assert!(
        session.io.remove(session.uri_decl_path()),
        "the SDK declaration is deleted",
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

    assert!(
        session.ask(&page, caret).is_empty(),
        "a deleted module's link answers nothing — the page's own `namespace \
         uri` never stands in",
    );
}

/// A **closed overlay** of a file no input publishes leaves nothing to answer
/// from: the navigation ends, it does not serve the last open answer.
#[test]
fn a_closed_overlay_answers_nothing() {
    let mut session = Session::start();
    let scratch = session.open_overlay(SCRATCH_REL, SCRATCH, 1);
    let caret = caret_in(SCRATCH, "{@link ./@ohos.uri:uri}", 0, LinkPart::SymbolStart);
    assert_eq!(
        session.ask(&scratch, caret),
        vec![name_location(
            &session.uri_decl_path(),
            URI_DECL,
            "namespace uri",
        )],
        "the overlay resolves while it is open",
    );

    assert!(session.host.close(&scratch), "the overlay closes");
    assert!(
        session.ask(&scratch, caret).is_empty(),
        "no published input holds the file, so nothing is answered from the \
         closed overlay's spans",
    );
}

// --------------------------------------------------------------------- cost

/// Every doc-link definition in this battery — first build of the index,
/// every part position, every refusal — reads the snapshot's frozen inputs
/// only: the recording provider's read count and the snapshot's own provider
/// counter both do not move.
#[test]
fn every_doc_link_definition_reads_no_provider_io() {
    let mut session = Session::start();
    let scratch = session.open_overlay(SCRATCH_REL, SCRATCH, 1);
    let page = path_to_uri(&session.page_path());
    let snapshot = session.host.snapshot();
    let io_before = session.io.read_count();
    let provider_before = snapshot.provider_reads();

    let battery = [
        (
            page.as_str(),
            caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::SymbolStart),
        ),
        (
            page.as_str(),
            caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::ModuleStart),
        ),
        (
            page.as_str(),
            caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::ClosingBrace),
        ),
        (
            page.as_str(),
            caret_in(
                PAGE,
                "{@link ./@ohos.uri:uri.URI|the URI interface}",
                0,
                LinkPart::LabelStart,
            ),
        ),
        (
            page.as_str(),
            caret_in(PAGE, "{@link ./Barrel:util}", 0, LinkPart::SymbolStart),
        ),
        (
            page.as_str(),
            caret_in(
                PAGE,
                "{@link ./@ohos.missing:thing}",
                0,
                LinkPart::SymbolStart,
            ),
        ),
        (
            page.as_str(),
            caret_in(PAGE, "{@link localName}", 0, LinkPart::SymbolStart),
        ),
        (
            scratch.as_str(),
            caret_in(SCRATCH, "{@link ./@ohos.dup:dup}", 0, LinkPart::SymbolStart),
        ),
    ];
    for (uri, position) in battery {
        definitions(&snapshot, uri, position);
        definitions(&snapshot, uri, position);
    }

    assert_eq!(
        snapshot.provider_reads(),
        provider_before,
        "a doc-link definition performs no provider IO (R1-NO-QUERY-IO)"
    );
    assert_eq!(
        session.io.read_count(),
        io_before,
        "and the recording provider saw nothing either: {:?}",
        session.io.text_reads(),
    );
}

// ----------------------------------------------------------------- protocol

/// One in-memory server session over the same fixture, driven through the
/// real dispatcher (the `protocol_sdk_navigation` channel).
struct Harness {
    connection: Connection,
    handle: JoinHandle<anyhow::Result<()>>,
    io: Arc<MemLoaderIo>,
    fixture: Materialized,
}

impl Harness {
    fn start() -> Harness {
        let fixture = SdkFixture::new()
            .sdk_file(URI_DECL_REL, URI_DECL)
            .sdk_file(DUP_DECL_REL, DUP_DECL)
            .sdk_file(CYCLE_A_REL, CYCLE_A_DECL)
            .sdk_file(CYCLE_B_REL, CYCLE_B_DECL)
            .project_file(PAGE_REL, PAGE)
            .project_file(USE_REL, USE)
            .project_file(UTILS_REL, UTILS)
            .project_file(BARREL_REL, BARREL);
        let fixture = fixture.materialize().expect("the fixture materializes");
        let io = fixture.mem_io();
        let config = ServerConfig::new(
            fixture.project_root.clone(),
            fixture.sdk_root.clone(),
            fixture.cache_root.clone(),
        );
        let (connection, handle) = spawn_server_with_io(config, io.clone());
        Harness {
            connection,
            handle,
            io,
            fixture,
        }
    }

    /// `initialize` → `initialized` → the finished preload.
    fn handshake(&self) {
        self.connection
            .sender
            .send(initialize_request(&self.fixture.project_root))
            .expect("send initialize");
        let response = receive_response(&self.connection, INITIALIZE_ID);
        assert!(
            response.response_result.is_ok(),
            "initialize answers capabilities: {:?}",
            response.response_result
        );
        self.connection
            .sender
            .send(initialized())
            .expect("send initialized");
        let passed = await_preload(&self.connection);
        await_sdk_warmup(&self.connection, &passed);
    }

    fn open(&mut self, path: &Path, text: &str) -> String {
        send_did_open(&self.connection, path, text);
        path_to_uri(path)
    }

    /// Replace the whole page text at `version` — the client's didChange.
    fn replace_page(&self, version: i32, text: &str) {
        let uri = path_to_uri(&self.fixture.page_path());
        let change = lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        };
        self.connection
            .sender
            .send(did_change(&uri, version, vec![change]))
            .expect("send didChange");
    }

    /// One `textDocument/definition` and its decoded answer.
    fn definition(&self, id: i32, uri: &str, position: lsp_types::Position) -> serde_json::Value {
        self.connection
            .sender
            .send(definition_request(id, uri, position))
            .expect("send definition");
        receive_result(&self.connection, id)
    }

    fn shutdown(self) {
        shutdown_session(&self.connection);
        self.handle
            .join()
            .expect("the server thread does not panic")
            .expect("the server exits cleanly");
    }
}

/// The single location a definition answer carries; panics on `null` or a
/// multi-location answer (every query here names one declaration).
fn one_location(value: &serde_json::Value) -> lsp_types::Location {
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("a definition result: {error}: {value}"));
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => location,
        lsp_types::GotoDefinitionResponse::Array(mut locations) => {
            assert_eq!(locations.len(), 1, "exactly one location: {locations:?}");
            locations.pop().expect("one location")
        }
        other => panic!("expected locations, got {other:?}"),
    }
}

/// The full protocol replay the issue asks for: `initialize` → `didOpen` the
/// page → `definition` on the link's symbol part lands on the SDK declaration
/// **with zero provider reads past the preload** → a `didChange` that breaks
/// the link answers `null` (no local fallback over the wire) → changing it
/// back restores the navigation → `shutdown` exits cleanly.
#[test]
fn the_protocol_replay_navigates_a_doc_link_and_survives_did_change() {
    let mut harness = Harness::start();
    harness.handshake();
    let page = harness.open(&harness.fixture.page_path(), PAGE);

    let uri_caret = caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::SymbolStart);
    let module_caret = caret_in(PAGE, "{@link ./@ohos.uri:uri}", 0, LinkPart::ModuleStart);
    let missing_caret = caret_in(
        PAGE,
        "{@link ./@ohos.missing:thing}",
        0,
        LinkPart::SymbolStart,
    );
    let sdk_target = name_location(
        &harness.fixture.sdk_path(URI_DECL_REL),
        URI_DECL,
        "namespace uri",
    );

    let reads = harness.io.read_count();
    assert_eq!(
        one_location(&harness.definition(2, &page, uri_caret)),
        sdk_target,
        "the inline link jumps through the real protocol",
    );
    assert_eq!(
        harness.definition(3, &page, missing_caret),
        serde_json::Value::Null,
        "an unresolved link answers null over the wire, never the page's own \
         `namespace uri`",
    );
    assert_eq!(
        one_location(&harness.definition(4, &page, module_caret)),
        module_location(
            &harness.fixture.sdk_path(URI_DECL_REL),
            URI_DECL,
            "declare namespace uri",
        ),
        "the module part names the SDK file",
    );
    assert_eq!(
        harness.io.read_count(),
        reads,
        "the doc-link definitions read nothing past the preload",
    );

    // didChange: break the link; the same caret then names no module.
    let edited = PAGE.replace("{@link ./@ohos.uri:uri}", "{@link ./@ohos.missing:uri}");
    harness.replace_page(2, &edited);
    assert_eq!(
        harness.definition(5, &page, uri_caret),
        serde_json::Value::Null,
        "the edited text is answered alone — the previous target is gone",
    );

    // And back: the navigation is restored with the restored text.
    harness.replace_page(3, PAGE);
    assert_eq!(
        one_location(&harness.definition(6, &page, uri_caret)),
        sdk_target,
        "the restored link navigates again",
    );

    harness.shutdown();
}

/// `didClose` of a document **no input publishes** ends the answers: while
/// the overlay is open its link navigates; after the close the same caret is
/// answered `null`, not the last target the open document produced.
#[test]
fn the_protocol_close_of_an_unpublished_document_ends_the_answers() {
    let mut harness = Harness::start();
    harness.handshake();
    let orphan_path = harness
        .fixture
        .project_root
        .join("entry/src/main/ets/pages/Orphan.ets");
    const ORPHAN: &str = "/**\n * {@link ./Utils:util}\n */\nexport const orphan = 1;\n";
    let orphan = harness.open(&orphan_path, ORPHAN);
    let caret = caret_in(ORPHAN, "{@link ./Utils:util}", 0, LinkPart::SymbolStart);

    assert_eq!(
        one_location(&harness.definition(2, &orphan, caret)),
        name_location(&harness.fixture.path(UTILS_REL), UTILS, "const util"),
        "the overlay navigates while it is open",
    );

    harness
        .connection
        .sender
        .send(did_close(&orphan))
        .expect("send didClose");
    assert_eq!(
        harness.definition(3, &orphan, caret),
        serde_json::Value::Null,
        "after the close nothing is answered from the closed overlay's spans",
    );

    harness.shutdown();
}

/// The harness never leaks the connection: each session above joins its
/// server thread; this pins the message builders actually used so a harness
/// drift is a compile error here rather than a hang.
#[test]
fn the_protocol_message_builders_are_the_ones_the_harness_speaks() {
    let message = definition_request(9, "file:///workspace/a.ets", lsp_types::Position::default());
    let Message::Request(request) = message else {
        panic!("definition_request builds a request");
    };
    assert_eq!(request.method, "textDocument/definition");
}
