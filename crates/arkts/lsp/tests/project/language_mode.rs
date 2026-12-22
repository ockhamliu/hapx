//! The language an editor declares for a path is sticky by path: a document
//! opened with a `languageId` keeps that language after it closes, and every
//! later republication of the path re-applies it.
//!
//! An open document and the closed file at the same path share one `FileId`,
//! one `SourceRootId` and one `ParseConfig`; the editor text is only a
//! high-priority overlay. The *language* is part of that config, and the defect
//! is that it was derived twice: from the open document's
//! `languageId` while the buffer is open, and from the path extension once it
//! is closed. A `.ts` opened as `arkts` therefore parsed with two different
//! `ParseConfig` values — and answered two different diagnostic sets —
//! depending on nothing but editor state, and a preload/reload (which
//! republishes inputs from disk) dropped the declaration entirely.
//!
//! The rule that fixes it is:
//!
//! * the language a client **declares** is sticky **by path**;
//! * a path **never declared** keeps extension derivation, unchanged;
//! * the declaration is **re-applied** after preload/reload/rediscovery;
//! * only an explicit withdrawal clears a declaration.
//!
//! The alternative — letting the extension derivation win over the declaration
//! — is not implemented: it would silently discard the user's declared language
//! and could never be overridden, which contradicts
//! `text::document::did_open_language_id_takes_precedence_over_the_uri_extension`.
//!
//! Everything here is measured through the public entry points the server and
//! the queries use — `didOpen`'s `Document::from_lsp`, `AnalysisHost::close`,
//! `preload_project`, `AnalysisSnapshot::{language, language_for_path,
//! parse_config, parse_config_for_uri, parse_config_for_path}` and the `FileId`
//! diagnostic entry — never through a private shortcut. `MemLoaderIo` records
//! every provider call, so "the snapshot answered from its inputs" is
//! `provider_reads() == 0` rather than an assumption.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{InputTransaction, Inputs, MemLoaderIo, path_key};
use arkts_lsp::features::diagnostics::result_id_for;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{LanguageMode, ParseConfig, SyntaxKind};
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::protocol::path_uri as uri;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/r1/lang";
const SRC: &str = "/r1/lang/entry/src/main/ets";
const PAGE: &str = "/r1/lang/entry/src/main/ets/page.ets";
const MODEL: &str = "/r1/lang/entry/src/main/ets/model.ts";
const LEGACY: &str = "/r1/lang/entry/src/main/ets/legacy.js";
/// A path the extension derivation cannot describe, so its only possible
/// language source is a document.
const MANIFEST: &str = "/r1/lang/oh-package.json5";

/// The declared-vs-derived difference is made *observable*: `any` is rejected
/// by the ArkTS restrictions (6001 `RestrictionExplicitAny`) and accepted by
/// the TypeScript and JavaScript grammars, so a language change moves the
/// diagnostics as well as the config.
const TEXT: &str = "const unsafeValue: any = 1;\n";
/// The same shape with different bytes, so a re-read or republication is a
/// genuine content change.
const TEXT_V2: &str = "const unsafeValue: any = 2;\n";
/// `RestrictionExplicitAny`, the ArkTS-only diagnostic [`TEXT`] triggers.
const EXPLICIT_ANY: u32 = 6001;
const MANIFEST_TEXT: &str = "{\n  \"name\": \"entry\"\n}\n";

/// The three extensions the derivation knows, with the language each one
/// spells and the language a declaration must be able to override it with.
const EXTENSIONS: [(&str, &str); 3] = [(PAGE, "ets"), (MODEL, "ts"), (LEGACY, "js")];

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(SRC),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: vec![PathBuf::from(ROOT).join("oh_modules")],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "r1-language-mode".to_string(),
    })
}

fn fixture() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, TEXT)
        .add_file(MODEL, TEXT)
        .add_file(LEGACY, TEXT);
    io
}

fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
}

// divergence: the signature differs from arkts_lsp_test_support::protocol::did_open (arity or return type).
/// Open `path` exactly as the server opens a `textDocument/didOpen` carrying
/// `language_id`: the editor's declaration plus the overlay.
fn did_open(host: &mut AnalysisHost, path: &str, language_id: &str) {
    host.open_document(Document::from_lsp(uri(path), language_id, 1, TEXT));
}

/// Open `path` as a document that declares **no** language (an editor that
/// said nothing, or a caller that built the document from the path): the
/// extension derivation must be the whole answer.
fn did_open_undeclared(host: &mut AnalysisHost, path: &str) {
    host.open_document(Document::new(uri(path), 1, TEXT));
}

/// The config a **path** parses with. It answers for a path the VFS has never
/// interned (nothing has opened or loaded it yet), which is exactly the
/// "undeclared path" state.
fn config(snapshot: &AnalysisSnapshot, path: &str) -> ParseConfig {
    snapshot
        .parse_config_for_path(Path::new(path))
        .unwrap_or_else(|| panic!("{path} must have a parse config"))
}

/// The same derivation through the URI entry point.
fn config_for_uri(snapshot: &AnalysisSnapshot, path: &str) -> ParseConfig {
    snapshot
        .parse_config_for_uri(&uri(path))
        .unwrap_or_else(|| panic!("{path} must have a parse config"))
}

/// The config as one readable row for the state matrix.
fn describe(config: &ParseConfig) -> String {
    let api = config
        .api_level
        .map_or_else(|| "none".to_string(), |level| level.to_string());
    format!(
        "{:?}(api={api},features={})",
        config.language_mode,
        config.features.bits()
    )
}

/// The language the **published input** stores for `path` — the *storage-level*
/// observable of the declared-language fold-in in `Inputs::set_file`.
///
/// It is deliberately separate from the query-level answer `language_of` gives:
/// that derivation reads the declaration map *before* the published input, so it
/// answers the declared language even when a republished input stored the
/// extension-derived one. An assertion that only observes the query therefore
/// cannot see a broken re-application; this observable can, and so does
/// [`input_revision`] (a republish that stored the wrong language would also be
/// a content change).
fn stored_language(snapshot: &AnalysisSnapshot, path: &str) -> Option<LanguageKind> {
    snapshot
        .file_input(Path::new(path))
        .and_then(|input| input.language)
}

/// The published input's revision, which moves only when text, root or the
/// stored language change.
fn input_revision(snapshot: &AnalysisSnapshot, path: &str) -> Option<u64> {
    snapshot.input_revision(Path::new(path))
}

fn mode(snapshot: &AnalysisSnapshot, path: &str) -> LanguageMode {
    config(snapshot, path).language_mode
}

/// The config a path parses with, or `None` when nothing has decided it — the
/// state of a path whose extension spells nothing before any document or
/// declaration names a language for it.
fn config_at(snapshot: &AnalysisSnapshot, path: &str) -> Option<ParseConfig> {
    snapshot.parse_config_for_path(Path::new(path))
}

/// The same optional derivation as [`config_at`], as a language mode.
fn mode_at(snapshot: &AnalysisSnapshot, path: &str) -> Option<LanguageMode> {
    config_at(snapshot, path).map(|config| config.language_mode)
}

/// The `LanguageKind` a recognized `languageId` declares, for checking what a
/// document's declaration stores.
fn declared_kind(language_id: &str) -> LanguageKind {
    match language_id {
        "arkts" => LanguageKind::ArkTs,
        "typescript" => LanguageKind::TypeScript,
        "javascript" => LanguageKind::JavaScript,
        other => panic!("fixture language id {other} has no LanguageKind"),
    }
}

// divergence: the signature differs from arkts_lsp_test_support::answers::codes (arity or return type).
/// The production `FileId` diagnostic entry, which answers for an open and a
/// closed file alike: the code numbers a query would report for `path`.
fn codes(snapshot: &AnalysisSnapshot, path: &str) -> Vec<u32> {
    let file_id = snapshot
        .file_id(&uri(path))
        .unwrap_or_else(|| panic!("{path} must be interned"));
    check_diagnostics(snapshot, file_id, CheckProfile::Full)
        .iter()
        .map(|diagnostic| diagnostic.code.number())
        .collect()
}

fn result_id(snapshot: &AnalysisSnapshot, path: &str) -> Option<String> {
    result_id_for(snapshot, &uri(path))
}

// ---------------------------------------------- declared language is sticky

/// The core case. A `.ts` opened with `languageId: "arkts"` must be ArkTS
/// **while it is open** and stay ArkTS **the moment it is closed**: without
/// stickiness the same path answers two `ParseConfig` values, and therefore
/// two diagnostic sets, depending on nothing but editor state.
///
/// The declaration is sticky by path, so the closed answer must be the open
/// answer — and it must be the ArkTS one, because that is what the client
/// declared.
#[test]
fn a_declared_language_survives_the_close_and_agrees_with_the_open_state() {
    let mut host = host(fixture());
    did_open(&mut host, MODEL, "arkts");

    let open = host.snapshot();
    let open_config = config(&open, MODEL);
    let open_codes = codes(&open, MODEL);
    assert_eq!(
        open_config.language_mode,
        LanguageMode::ArkTs,
        "the open document's languageId is authoritative while it is open"
    );
    assert!(
        open_codes.contains(&EXPLICIT_ANY),
        "the open `.ts` declared `arkts` runs the ArkTS restrictions: {open_codes:?}"
    );

    host.close(&uri(MODEL));
    let closed = host.snapshot();
    assert!(
        closed
            .document_by_id(closed.file_id(&uri(MODEL)).expect("interned"))
            .is_none(),
        "the document is closed: the closed state is what is measured now"
    );
    let closed_config = config(&closed, MODEL);
    let closed_codes = codes(&closed, MODEL);

    assert_eq!(
        closed_config, open_config,
        "closing a document must not change the language its path is read as: \
         open={open_config:?} closed={closed_config:?}"
    );
    assert_eq!(
        closed_codes, open_codes,
        "and the same bytes must not answer two diagnostic sets"
    );
}

/// The same asymmetry in the other direction: a `.ets` opened as `javascript`
/// must stay JavaScript when closed, so a declaration that *removes* ArkTS is
/// sticky too.
#[test]
fn a_declaration_that_removes_arkts_is_sticky_too() {
    let mut host = host(fixture());
    did_open(&mut host, PAGE, "javascript");
    let open = host.snapshot();
    assert_eq!(mode(&open, PAGE), LanguageMode::JavaScript);
    assert!(!codes(&open, PAGE).contains(&EXPLICIT_ANY));

    host.close(&uri(PAGE));
    let closed = host.snapshot();
    assert_eq!(
        mode(&closed, PAGE),
        LanguageMode::JavaScript,
        "the declared JavaScript survives the close"
    );
    assert!(!codes(&closed, PAGE).contains(&EXPLICIT_ANY));
}

// ------------------------------------------------------ undeclared control

/// A path the client never declared keeps extension derivation, and so does a
/// document that carries no declaration at all.
#[test]
fn an_undeclared_path_keeps_the_extension_derivation() {
    let mut host = host(fixture());
    for (path, extension) in EXTENSIONS {
        let derived = LanguageKind::from_path(Path::new(path)).expect("source text");
        let open = host.snapshot();
        assert_eq!(
            mode(&open, path),
            mode_of(derived),
            "a path nothing has declared keeps the extension derivation ({extension})"
        );

        did_open_undeclared(&mut host, path);
        let after = host.snapshot();
        assert_eq!(
            mode(&after, path),
            mode_of(derived),
            "a document that declared nothing must not pin a language ({extension})"
        );
        host.close(&uri(path));
        assert_eq!(mode(&host.snapshot(), path), mode_of(derived));
    }
}

/// The `LanguageMode` an extension-derived `LanguageKind` parses as.
fn mode_of(language: LanguageKind) -> LanguageMode {
    match language {
        LanguageKind::ArkTs | LanguageKind::DeclarationArkTs => LanguageMode::ArkTs,
        LanguageKind::TypeScript | LanguageKind::DeclarationTypeScript => LanguageMode::TypeScript,
        LanguageKind::JavaScript => LanguageMode::JavaScript,
    }
}

// ------------------------------------------------ path spelling and identity

/// A declaration is keyed by [`path_key`], the absolute spelling of the path.
/// Rust's path ordering is component-based, so a `.` component, a doubled
/// separator and a trailing separator all name the same key — while a `..`
/// component does not. For the spelling that declared, open and closed must
/// agree; a folded spelling shares the declaration with the canonical path; and
/// a distinct spelling must not see it.
#[test]
fn folded_path_spellings_share_the_declaration() {
    let rows: [(&str, &str, bool); 5] = [
        ("canonical", MODEL, true),
        (
            "dot-component",
            "/r1/lang/entry/src/main/ets/./model.ts",
            true,
        ),
        (
            "doubled-separator",
            "/r1/lang/entry/src/main/ets//model.ts",
            true,
        ),
        (
            "trailing-separator",
            "/r1/lang/entry/src/main/ets/model.ts/",
            true,
        ),
        (
            "dotdot-component",
            "/r1/lang/entry/src/./main/ets/../ets/model.ts",
            false,
        ),
    ];
    for (kind, spelling, folds) in rows {
        let mut host = host(fixture());
        host.preload_project();
        let before = config(&host.snapshot(), MODEL);
        assert_eq!(before.language_mode, LanguageMode::TypeScript);

        did_open(&mut host, spelling, "arkts");
        let open = host.snapshot();
        let open_spelling = config_at(&open, spelling);
        let open_canonical = config_at(&open, MODEL);
        let declared_spelling = host.declared_language(Path::new(spelling));
        let declared_canonical = host.declared_language(Path::new(MODEL));

        host.close(&uri(spelling));
        let closed = host.snapshot();
        let closed_spelling = config_at(&closed, spelling);
        let closed_canonical = config_at(&closed, MODEL);

        assert_eq!(
            path_key(Path::new(spelling)) == path_key(Path::new(MODEL)),
            folds,
            "{kind}: the store key rule"
        );
        assert_eq!(
            open_spelling.map(|config| config.language_mode),
            Some(LanguageMode::ArkTs),
            "{kind}: the declared spelling is ArkTS while open"
        );
        assert_eq!(
            closed_spelling, open_spelling,
            "{kind}: open and closed agree for the spelling that declared"
        );
        assert_eq!(declared_spelling, Some(LanguageKind::ArkTs), "{kind}");
        if folds {
            assert_eq!(
                declared_canonical,
                Some(LanguageKind::ArkTs),
                "{kind}: a folded spelling is the canonical path"
            );
            assert_eq!(
                open_canonical.as_ref().map(|config| config.language_mode),
                Some(LanguageMode::ArkTs),
                "{kind}: the canonical path sees the declaration"
            );
            assert_eq!(closed_canonical, open_canonical, "{kind}");
        } else {
            // A distinct key, so the declaration must not leak onto the
            // canonical path's input.
            assert_eq!(declared_canonical, None, "{kind}: no leak");
            assert_eq!(open_canonical, Some(before), "{kind}: canonical unmoved");
            assert_eq!(closed_canonical, Some(before), "{kind}: canonical unmoved");
        }
    }
}

/// A declaration names one *key*. Measured at the input store, where the
/// spelling can be anything: a case-differing spelling, a symlink-style alias,
/// a `..` spelling and a cwd-joined relative spelling are all distinct files as
/// far as the store is concerned, and neither direction leaks (declaring the
/// alias does not move the canonical path, and declaring the canonical path
/// does not move the alias).
#[test]
fn a_declaration_never_leaks_onto_another_spelling() {
    let mut inputs = Inputs::new();
    let text: Arc<str> = Arc::from(TEXT);
    inputs.set_file(Path::new(MODEL), text, None, Some(LanguageKind::TypeScript));
    assert_eq!(
        inputs.language_of(Path::new(MODEL)),
        Some(LanguageKind::TypeScript)
    );

    let others: [(&str, &str); 4] = [
        ("case-differing", "/r1/lang/entry/src/main/ets/MODEL.ts"),
        ("symlink-style", "/r1/lang/alias/model.ts"),
        (
            "dotdot-component",
            "/r1/lang/entry/src/./main/ets/../ets/model.ts",
        ),
        ("relative-cwd-joined", "model.ts"),
    ];

    for (kind, spelling) in others {
        assert!(
            inputs.set_declared_language(Path::new(spelling), Some(LanguageKind::ArkTs)),
            "{kind}: the declaration is a change"
        );
        assert_ne!(
            path_key(Path::new(spelling)),
            path_key(Path::new(MODEL)),
            "{kind}: a distinct key"
        );
        assert_eq!(
            inputs.language_of(Path::new(MODEL)),
            Some(LanguageKind::TypeScript),
            "{kind}: no leak onto the canonical path"
        );
        assert!(inputs.set_declared_language(Path::new(spelling), None));
    }

    // The reverse direction: a declaration on the canonical path leaves every
    // other spelling on its extension derivation.
    assert!(inputs.set_declared_language(Path::new(MODEL), Some(LanguageKind::ArkTs)));
    for (kind, spelling) in others {
        assert_eq!(
            inputs.language_of(Path::new(spelling)),
            Some(LanguageKind::TypeScript),
            "{kind}: the canonical declaration does not leak outwards"
        );
        assert_eq!(
            inputs.declared_language(Path::new(spelling)),
            None,
            "{kind}"
        );
    }
}

/// A symlink and a case-differing spelling can name the same *file* while being
/// a different *path*; the store's documented identity is lexical
/// ([`path_key`] resolves no symlinks), so the declaration follows the
/// spelling. The test first asserts the two spellings really are one physical
/// file, so the finding is honest about what it measures.
#[cfg(unix)]
#[test]
fn symlink_and_case_spellings_are_lexically_distinct() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \
         \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    let source_root = root.join("entry/src/main/ets");
    std::fs::create_dir_all(&source_root).expect("source root");
    let real = source_root.join("model.ts");
    std::fs::write(&real, TEXT).expect("real file");
    let alias = source_root.join("alias.ts");
    std::os::unix::fs::symlink(&real, &alias).expect("symlink");
    // A second, genuinely different file so "no leak" has a real neighbour.
    let page = source_root.join("page.ets");
    std::fs::write(&page, TEXT).expect("page");

    let project = Arc::new(
        ProjectModel::discover_with_error(root).expect("the temp tree is a HarmonyOS project"),
    );
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    host.preload_project();
    let real_s = real.to_string_lossy().to_string();
    let alias_s = alias.to_string_lossy().to_string();
    let page_s = page.to_string_lossy().to_string();

    assert_eq!(
        std::fs::canonicalize(&alias).expect("alias resolves"),
        std::fs::canonicalize(&real).expect("real resolves"),
        "the two spellings are one physical file"
    );
    assert_eq!(
        mode_at(&host.snapshot(), &real_s),
        Some(LanguageMode::TypeScript),
        "the loader's spelling is the extension derivation"
    );

    did_open(&mut host, &alias_s, "arkts");
    let open = host.snapshot();
    let open_alias = mode_at(&open, &alias_s);
    let open_real = mode_at(&open, &real_s);
    host.close(&uri(&alias_s));
    let closed = host.snapshot();
    let closed_alias = mode_at(&closed, &alias_s);
    let closed_real = mode_at(&closed, &real_s);

    assert_eq!(
        host.declared_language(Path::new(&alias_s)),
        Some(LanguageKind::ArkTs)
    );
    assert_eq!(host.declared_language(Path::new(&real_s)), None, "no leak");
    assert_eq!(open_alias, Some(LanguageMode::ArkTs));
    assert_eq!(closed_alias, open_alias, "the alias keeps its declaration");
    assert_eq!(
        open_real,
        Some(LanguageMode::TypeScript),
        "the target spelling never saw the declaration"
    );
    assert_eq!(closed_real, open_real);
    assert_eq!(
        mode_at(&host.snapshot(), &page_s),
        Some(LanguageMode::ArkTs),
        "an unrelated source file is untouched"
    );

    // The case-differing row only exists on a case-insensitive filesystem; the
    // measurement is the same when it does.
    let upper = source_root.join("MODEL.ts");
    if std::fs::metadata(&upper).is_ok() {
        let upper_s = upper.to_string_lossy().to_string();
        did_open(&mut host, &upper_s, "arkts");
        let open_upper = mode_at(&host.snapshot(), &upper_s);
        let open_lower = mode_at(&host.snapshot(), &real_s);
        host.close(&uri(&upper_s));
        let closed_upper = mode_at(&host.snapshot(), &upper_s);
        assert_eq!(
            open_upper,
            Some(LanguageMode::ArkTs),
            "the case-differing spelling carries its own declaration"
        );
        assert_eq!(closed_upper, open_upper);
        assert_eq!(
            open_lower,
            Some(LanguageMode::TypeScript),
            "and it does not reach the loader's lowercase spelling"
        );
    }
}

/// A path whose extension says **nothing** at all (`.jsx`, an extensionless
/// buffer) has exactly one possible source of a language: the document. The
/// document's language is therefore the path's declaration — the pre-existing
/// compatibility fallback becomes sticky instead of being dropped the moment
/// the buffer closes.
#[test]
fn a_path_the_extension_cannot_describe_keeps_the_documents_language() {
    const JSX: &str = "/r1/lang/entry/src/main/ets/page.jsx";
    let io = fixture();
    io.add_file(JSX, "const value: any = 1;\n");
    let mut host = host(io);

    assert_eq!(
        LanguageKind::from_path(Path::new(JSX)),
        None,
        "the extension spells nothing"
    );
    assert_eq!(
        host.snapshot().parse_config_for_path(Path::new(JSX)),
        None,
        "and nothing has decided the path's language yet"
    );
    assert_eq!(host.declared_language(Path::new(JSX)), None);

    host.open_document(Document::new(uri(JSX), 1, "const value: any = 1;\n"));
    let open = host.snapshot();
    let open_config = config(&open, JSX);
    assert_eq!(
        host.declared_language(Path::new(JSX)),
        Some(LanguageKind::ArkTs),
        "the document's language is the only possible declaration"
    );
    assert_eq!(open_config.language_mode, LanguageMode::ArkTs);

    host.close(&uri(JSX));
    assert_eq!(
        config(&host.snapshot(), JSX),
        open_config,
        "and the closed path keeps it"
    );
    host.preload_project();
    assert_eq!(config(&host.snapshot(), JSX), open_config);
    assert_eq!(
        mode(&host.snapshot(), PAGE),
        LanguageMode::ArkTs,
        "while its declared siblings are untouched"
    );
}

// ------------------------------------- a configuration path has no source language

/// A configuration path (`oh-package.json5`) is **not** a source language: the
/// document-kind router owns it, and no `didOpen` can declare an ArkTS parse
/// config for it. This is the fix for the old fallback — an unrecognized `json`
/// languageId used to collapse to ArkTS and put the JSON buffer through the
/// ArkTS pipeline, which is exactly the false-diagnostic defect the
/// document-kind split removes.
///
/// The explicit [`AnalysisHost::declare_language`] API remains the one way a
/// caller can force a language for such a path; withdrawing it leaves every
/// source path where it was.
#[test]
fn a_manifest_cannot_be_declared_a_source_language_by_a_document() {
    let io = fixture();
    io.add_file(MANIFEST, MANIFEST_TEXT);
    let mut host = host(io);
    host.preload_project();
    let before = host.snapshot();
    assert_eq!(
        before.parse_config_for_path(Path::new(MANIFEST)),
        None,
        "nothing has decided the manifest's language"
    );
    assert_eq!(
        before.language_for_path(Path::new(MANIFEST)),
        None,
        "the extension spells configuration for json5"
    );
    let targets_before = host.preload_project().targets;
    assert!(
        !targets_before.contains(&PathBuf::from(MANIFEST)),
        "a closed manifest is not a check target"
    );

    // A `didOpen` with the `json` languageId declares *configuration*, not
    // ArkTS: no parse config, no parse-graph loadability, no declaration.
    host.open_document(Document::from_lsp(uri(MANIFEST), "json", 1, MANIFEST_TEXT));
    let open = host.snapshot();
    assert_eq!(
        host.declared_language(Path::new(MANIFEST)),
        None,
        "a configuration path has no source language to declare"
    );
    assert_eq!(
        open.parse_config_for_path(Path::new(MANIFEST)),
        None,
        "and therefore no ArkTS parse config"
    );
    assert!(
        ModuleGraph::new(&open).load(Path::new(MANIFEST)).is_none(),
        "the manifest is never a parseable ArkTS module"
    );
    let targets_open = host.preload_project().targets;
    assert!(
        targets_open.contains(&PathBuf::from(MANIFEST)),
        "an open document is still a load seed (the pre-existing rule)"
    );

    // Closed: still no declaration, still no parse config.
    host.close(&uri(MANIFEST));
    let closed = host.snapshot();
    let targets_closed = host.preload_project().targets;
    assert_eq!(mode_at(&closed, MANIFEST), None);
    assert!(
        ModuleGraph::new(&closed)
            .load(Path::new(MANIFEST))
            .is_none()
    );

    // Rediscovery is path-based: a manifest event rediscovers the project
    // whatever the document kind, and declares nothing.
    let report =
        host.apply_watched_changes(&[WatchedChange::new(MANIFEST, WatchedChangeKind::Changed)]);
    assert_eq!(host.declared_language(Path::new(MANIFEST)), None);
    assert!(
        !targets_closed.contains(&PathBuf::from(MANIFEST)),
        "the close did not add a non-source path to the targets"
    );
    assert!(report.manifest, "manifest handling is by path name");

    // The explicit API is the residual: a caller can force a language, and
    // withdrawing it closes the widened parse-graph query again.
    assert!(host.declare_language(Path::new(MANIFEST), Some(LanguageKind::ArkTs)));
    assert_eq!(
        host.snapshot()
            .parse_config_for_path(Path::new(MANIFEST))
            .map(|config| config.language_mode),
        Some(LanguageMode::ArkTs)
    );
    assert!(host.declare_language(Path::new(MANIFEST), None));
    let withdrawn = host.snapshot();
    assert_eq!(withdrawn.parse_config_for_path(Path::new(MANIFEST)), None);
    assert!(
        ModuleGraph::new(&withdrawn)
            .load(Path::new(MANIFEST))
            .is_none(),
        "withdrawing the declaration removes the manifest from the parse graph"
    );
    assert_eq!(
        mode_at(&withdrawn, PAGE),
        Some(LanguageMode::ArkTs),
        "and no source path moved"
    );
}

// -------------------------------------------------------- lifecycle states

/// The declaration is re-applied to everything a preload, a
/// second preload, a reload and a `set_project` rebinding publish.
/// `MemLoaderIo` re-reads the file from disk in each, so the published input is
/// a *new* observation of the path — and it must still **store** the declared
/// language.
///
/// The load-bearing assertions here are the *storage-level* ones
/// ([`stored_language`], and the input revision not moving): the query-level
/// answer alone would stay green even if the re-application were deleted,
/// because the derivation reads the declaration map before the published
/// input. A republish that stored the extension-derived language instead would
/// both answer the wrong language to every reader that goes through the input
/// (`Inputs::language_of`'s second tier, the loader's planning view) and count
/// as a content change, so both are asserted.
#[test]
fn the_declaration_is_reapplied_to_every_republished_input() {
    let io = fixture();
    let mut host = host(io.clone());
    did_open(&mut host, MODEL, "arkts");
    host.close(&uri(MODEL));

    let declared = config(&host.snapshot(), MODEL);
    assert_eq!(declared.language_mode, LanguageMode::ArkTs);
    assert_eq!(
        stored_language(&host.snapshot(), MODEL),
        Some(LanguageKind::ArkTs),
        "the declaration is folded into the published input, not only answered by the query"
    );
    let revision = input_revision(&host.snapshot(), MODEL);

    // A preload re-enumerates the source root and re-reads the file.
    let load = host.preload_project();
    assert!(load.targets.contains(&PathBuf::from(MODEL)));
    assert!(
        io.text_reads().contains(&PathBuf::from(MODEL)),
        "the preload re-read the file, so the input is a new observation"
    );
    assert_eq!(
        stored_language(&host.snapshot(), MODEL),
        Some(LanguageKind::ArkTs),
        "the preload's own publication stores the declaration"
    );
    assert_eq!(
        input_revision(&host.snapshot(), MODEL),
        revision,
        "and republishing the same bytes under the same declared language is not a change"
    );
    assert_eq!(
        config(&host.snapshot(), MODEL),
        declared,
        "the preload's own publication carries the declaration"
    );

    // A second preload republishes the same content: still the declaration.
    host.preload_project();
    assert_eq!(
        stored_language(&host.snapshot(), MODEL),
        Some(LanguageKind::ArkTs)
    );
    assert_eq!(input_revision(&host.snapshot(), MODEL), revision);
    assert_eq!(config(&host.snapshot(), MODEL), declared);

    // And a reload (project replacement + preload) does not lose it either.
    host.reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert_eq!(
        stored_language(&host.snapshot(), MODEL),
        Some(LanguageKind::ArkTs),
        "a reload re-applies the declaration to what it publishes"
    );
    assert_eq!(
        input_revision(&host.snapshot(), MODEL),
        revision,
        "and still stores it as an unchanged input"
    );
    assert_eq!(config(&host.snapshot(), MODEL), declared);

    // `set_project` alone: the new plan no longer owns the path, so its input
    // is genuinely rebound and republished — under the declaration again.
    let mut moved = (*project()).clone();
    moved.modules[0].source_root = PathBuf::from(ROOT).join("other/src/main/ets");
    moved.config_digest = "moved".to_string();
    host.set_project(Arc::new(moved))
        .expect("the project generation publishes");
    assert_eq!(
        host.snapshot().source_root_for_path(Path::new(MODEL)),
        None,
        "the new plan owns the path differently, so the rebinding really ran"
    );
    assert_eq!(
        stored_language(&host.snapshot(), MODEL),
        Some(LanguageKind::ArkTs),
        "the rebinding stores the declaration too"
    );

    // The declaration is not a property of the document: the file has been
    // closed since the first snapshot and no document was reopened.
    assert!(host.document(&uri(MODEL)).is_none());
}

/// The watcher half: a client-reported file event re-reads the
/// path through the loader and republishes it, and a manifest event
/// rediscovers the whole project in the same batch — both publications must
/// **store** the declaration (see
/// [`the_declaration_is_reapplied_to_every_republished_input`] for why the
/// storage level, not the query, is the load-bearing observable). The manifest
/// is a real file because discovery reads it with `std::fs`; the sources are
/// served by the recording provider.
#[test]
fn a_watcher_batch_reapplies_the_declaration() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \
         \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("source root");
    let model = root.join("entry/src/main/ets/model.ts");
    let page = root.join("entry/src/main/ets/page.ets");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&model, TEXT).add_file(&page, TEXT);
    let mut host = AnalysisHost::with_loader_io(
        Arc::new(ProjectModel::discover_with_error(root).expect("discover")),
        Arc::new(SdkModel::empty()),
        io.clone(),
    );
    host.preload_project();
    assert!(host.project_inputs_complete());

    let model_path = model.to_string_lossy().to_string();
    host.open_document(Document::from_lsp(uri(&model_path), "arkts", 1, TEXT));
    host.close(&uri(&model_path));
    let declared = config(&host.snapshot(), &model_path);
    assert_eq!(declared.language_mode, LanguageMode::ArkTs);
    assert_eq!(
        stored_language(&host.snapshot(), &model_path),
        Some(LanguageKind::ArkTs)
    );
    let revision = input_revision(&host.snapshot(), &model_path);

    // A change of the path: the batch re-reads it from the provider.
    let report =
        host.apply_watched_changes(&[WatchedChange::new(&model_path, WatchedChangeKind::Changed)]);
    assert!(
        report.load.files >= 1,
        "the batch read the path: {report:?}"
    );
    assert!(io.text_reads().contains(&model));
    assert_eq!(
        stored_language(&host.snapshot(), &model_path),
        Some(LanguageKind::ArkTs),
        "the watcher's own publication stores the declaration"
    );
    assert_eq!(
        input_revision(&host.snapshot(), &model_path),
        revision,
        "and the re-read of unchanged bytes under the same declaration is not a change"
    );
    assert_eq!(
        config(&host.snapshot(), &model_path),
        declared,
        "the watcher's own publication carries the declaration"
    );

    // A manifest event rediscovers and re-enumerates the project.
    let manifest = root.join("build-profile.json5");
    let report = host.apply_watched_changes(&[WatchedChange::new(
        manifest.to_string_lossy().to_string(),
        WatchedChangeKind::Changed,
    )]);
    assert!(report.manifest, "the batch rediscovered: {report:?}");
    assert_eq!(report.manifest_error, None, "{report:?}");
    assert_eq!(
        stored_language(&host.snapshot(), &model_path),
        Some(LanguageKind::ArkTs),
        "the rediscovered enumeration re-applies the declaration too"
    );
    assert_eq!(
        input_revision(&host.snapshot(), &model_path),
        revision,
        "and the re-enumerated input is the same one"
    );
    assert_eq!(
        config(&host.snapshot(), &model_path),
        declared,
        "the rediscovered enumeration carries the declaration"
    );
}

/// A second `didOpen` of the same path *replaces* its declaration; `didClose`
/// does not clear it; and an undeclared re-open after the close leaves the
/// sticky declaration standing, because a document that declares nothing is not
/// an observation about the language.
#[test]
fn a_second_open_replaces_the_declaration_and_close_does_not_clear_it() {
    let mut host = host(fixture());
    did_open(&mut host, MODEL, "arkts");
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::ArkTs)
    );

    // A different, recognized languageId replaces it.
    did_open(&mut host, MODEL, "javascript");
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::JavaScript),
        "the second didOpen's declaration replaces the first"
    );
    assert_eq!(
        mode_at(&host.snapshot(), MODEL),
        Some(LanguageMode::JavaScript)
    );

    // Close, then re-open a document that declares nothing.
    host.close(&uri(MODEL));
    assert_eq!(
        mode_at(&host.snapshot(), MODEL),
        Some(LanguageMode::JavaScript),
        "didClose does not clear the declaration"
    );
    did_open_undeclared(&mut host, MODEL);
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::JavaScript),
        "an undeclared re-open is not an observation about the language"
    );
    assert_eq!(
        mode_at(&host.snapshot(), MODEL),
        Some(LanguageMode::JavaScript),
        "so the sticky declaration still wins"
    );
    let open_snapshot = host.snapshot();
    let doc = open_snapshot.document(&uri(MODEL)).expect("open");
    assert_eq!(
        doc.declared_language(),
        None,
        "the document itself declared nothing"
    );
    assert_eq!(
        doc.language(),
        LanguageKind::TypeScript,
        "while the document's own fallback would be the extension"
    );

    // And a recognized declaration replaces it again after the close.
    host.close(&uri(MODEL));
    did_open(&mut host, MODEL, "typescript");
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::TypeScript)
    );
    assert_eq!(
        mode_at(&host.snapshot(), MODEL),
        Some(LanguageMode::TypeScript)
    );
}

/// An unrecognized `languageId` (`plaintext`) after a declared `arkts`: the new
/// document declares nothing and the old sticky declaration stands. This is the
/// client-visible staleness the design accepts: nothing but an explicit
/// withdrawal removes a declaration, so an unrecognized id neither clears nor
/// overrides one.
#[test]
fn an_unrecognized_language_id_leaves_the_old_declaration_standing() {
    let mut host = host(fixture());
    did_open(&mut host, MODEL, "arkts");
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::ArkTs)
    );

    host.open_document(Document::from_lsp(uri(MODEL), "plaintext", 2, TEXT));
    let snapshot = host.snapshot();
    let doc = snapshot.document(&uri(MODEL)).expect("open");
    assert_eq!(
        doc.declared_language(),
        None,
        "`plaintext` is not a declaration"
    );
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::ArkTs),
        "the sticky one stands"
    );
    assert_eq!(mode_at(&snapshot, MODEL), Some(LanguageMode::ArkTs));
    assert_eq!(
        snapshot.language_for_path(Path::new(MODEL)),
        Some(LanguageKind::ArkTs)
    );
    // The only divergence is inside the document object, which the snapshot no
    // longer consults for the language.
    assert_eq!(doc.language(), LanguageKind::TypeScript);
    host.close(&uri(MODEL));
    assert_eq!(mode_at(&host.snapshot(), MODEL), Some(LanguageMode::ArkTs));
}

/// An absent input does not clear the declaration, and re-creating the path
/// through a watcher event republishes it under the declared language.
#[test]
fn a_deleted_then_recreated_path_keeps_the_declaration() {
    let io = fixture();
    let mut host = host(io.clone());
    did_open(&mut host, MODEL, "arkts");
    host.close(&uri(MODEL));

    io.remove(MODEL);
    host.apply_watched_changes(&[WatchedChange::new(MODEL, WatchedChangeKind::Deleted)]);
    let absent = host.snapshot();
    assert!(
        host.inputs().file(Path::new(MODEL)).is_none(),
        "the deletion withdrew the published input"
    );
    assert!(
        host.inputs().is_absent_file(Path::new(MODEL)),
        "and recorded it absent"
    );
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::ArkTs),
        "an absence does not clear a declaration"
    );
    assert_eq!(
        mode_at(&absent, MODEL),
        Some(LanguageMode::ArkTs),
        "the path still answers the declaration"
    );

    io.add_file(MODEL, TEXT_V2);
    host.apply_watched_changes(&[WatchedChange::new(MODEL, WatchedChangeKind::Created)]);
    let recreated = host.snapshot();
    let input = host.inputs().file(Path::new(MODEL)).expect("republished");
    assert_eq!(input.language, Some(LanguageKind::ArkTs));
    assert_eq!(input.text.as_ref(), TEXT_V2, "the new bytes are published");
    assert_eq!(mode_at(&recreated, MODEL), Some(LanguageMode::ArkTs));
}

/// One lifecycle step's check: the config and the diagnostics must be the ones
/// the open document answered.
fn assert_step(host: &AnalysisHost, path: &str, step: &str, expected: &(ParseConfig, Vec<u32>)) {
    let snapshot = host.snapshot();
    assert_eq!(
        config(&snapshot, path),
        expected.0,
        "{path}: the config moved at step `{step}`"
    );
    assert_eq!(
        codes(&snapshot, path),
        expected.1,
        "{path}: the diagnostics moved at step `{step}`"
    );
}

/// The strictest form of requirement 3: the file is on disk, declared and
/// closed, and every later observation of it — a close, a preload, a second
/// preload and a project reload — answers the language the editor declared and
/// the diagnostics the open document answered.
#[test]
fn open_and_closed_agree_after_every_lifecycle_step() {
    for (path, declaration) in [(MODEL, "arkts"), (PAGE, "javascript"), (LEGACY, "arkts")] {
        let io = fixture();
        let mut host = host(io);
        did_open(&mut host, path, declaration);

        let open = host.snapshot();
        let expected = (config(&open, path), codes(&open, path));

        host.close(&uri(path));
        assert_step(&host, path, "closed", &expected);

        host.preload_project();
        assert_step(&host, path, "preloaded", &expected);

        host.preload_project();
        assert_step(&host, path, "preloaded twice", &expected);

        host.reload_project(project(), Arc::new(SdkModel::empty()))
            .expect("the reload publishes");
        assert_step(&host, path, "reloaded", &expected);
    }
}

// ------------------------------------------------------------ state matrix

/// The measured state matrix: `.ets`/`.ts`/`.js` × declared
/// `arkts`/`typescript`/`javascript`/undeclared × {open, closed, after a
/// preload, after a second preload}. Every row is printed (run with
/// `--nocapture`) and asserted: the four states must agree on the config and on
/// the diagnostics, they must agree on the language the client declared, and
/// the ArkTS-only restriction must follow that language.
#[test]
fn the_language_state_matrix_is_invariant_across_editor_state() {
    const DECLARATIONS: [Option<&str>; 4] =
        [Some("arkts"), Some("typescript"), Some("javascript"), None];
    println!(
        "{:<10} {:<12} {:<26} {:<26} {:<26} {:<26} {:<6} codes agree",
        "extension", "declared", "open", "closed", "preload", "preload2", "agree"
    );
    for (path, extension) in EXTENSIONS {
        let derived = mode_of(LanguageKind::from_path(Path::new(path)).expect("source"));
        for declaration in DECLARATIONS {
            let mut host = host(fixture());
            match declaration {
                Some(language_id) => did_open(&mut host, path, language_id),
                None => did_open_undeclared(&mut host, path),
            }
            let open_snapshot = host.snapshot();
            let open = config(&open_snapshot, path);
            let open_codes = codes(&open_snapshot, path);
            let declared = host.declared_language(Path::new(path));
            host.close(&uri(path));
            let closed = config(&host.snapshot(), path);
            let closed_codes = codes(&host.snapshot(), path);
            host.preload_project();
            let preloaded = config(&host.snapshot(), path);
            host.preload_project();
            let preloaded_twice = config(&host.snapshot(), path);

            let agree = open == closed && closed == preloaded && preloaded == preloaded_twice;
            println!(
                "{extension:<10} {:<12} {:<26} {:<26} {:<26} {:<26} {agree:<6} {}",
                declaration.unwrap_or("undeclared"),
                describe(&open),
                describe(&closed),
                describe(&preloaded),
                describe(&preloaded_twice),
                closed_codes == open_codes,
            );

            assert!(
                agree,
                "{extension} declared {declaration:?}: open={open:?} closed={closed:?} \
                 preload={preloaded:?} preload2={preloaded_twice:?}"
            );
            assert_eq!(
                declared,
                declaration.map(declared_kind),
                "{extension} declared {declaration:?}: the declaration the store recorded"
            );
            assert_eq!(
                closed_codes, open_codes,
                "{extension} declared {declaration:?}: the diagnostic set must not depend on \
                 editor state"
            );
            let expected = match declaration {
                Some("arkts") => LanguageMode::ArkTs,
                Some("typescript") => LanguageMode::TypeScript,
                Some("javascript") => LanguageMode::JavaScript,
                Some(other) => panic!("unknown declaration {other}"),
                None => derived,
            };
            assert_eq!(
                open.language_mode, expected,
                "{extension} declared {declaration:?} must parse as {expected:?}"
            );
            assert_eq!(
                open_codes.contains(&EXPLICIT_ANY),
                expected == LanguageMode::ArkTs,
                "the ArkTS-only restriction follows the mode ({extension} declared \
                 {declaration:?}): {open_codes:?}"
            );
        }
    }
}

// --------------------------------------------- one derivation, all entries

/// Every language/config entry point consults one derivation.
/// The same path must answer the same thing through `parse_config`,
/// `parse_config_for_uri` and `parse_config_for_path` — open, and closed.
#[test]
fn every_entry_point_agrees_open_and_closed() {
    let mut host = host(fixture());
    did_open(&mut host, MODEL, "arkts");
    for open in [true, false] {
        if !open {
            host.close(&uri(MODEL));
        }
        let snapshot = host.snapshot();
        let file_id = snapshot.file_id(&uri(MODEL)).expect("interned");
        let by_path = snapshot.language_for_path(Path::new(MODEL));
        assert_eq!(
            by_path,
            Some(LanguageKind::ArkTs),
            "the declaration answers `language_for_path` (open: {open})"
        );
        assert_eq!(snapshot.language(file_id), by_path, "open: {open}");
        let by_file_id = snapshot.parse_config(file_id).expect("parse config");
        assert_eq!(by_file_id, config_for_uri(&snapshot, MODEL), "open: {open}");
        assert_eq!(config(&snapshot, MODEL), by_file_id, "open: {open}");
        assert_eq!(mode(&snapshot, MODEL), LanguageMode::ArkTs, "open: {open}");
    }
}

// ------------------------------------------------- declaration change scope

/// Changing a declaration for one path moves that path's `ParseConfig`, its
/// input revision and its diagnostic fingerprint, and **nothing else**. The
/// test measures both ways the change can arrive: a *pure* declaration
/// (`AnalysisHost::declare_language`, which opens and edits nothing, so the
/// path's `file_revision` stands) and the client's own re-declaration through a
/// second `didOpen` (whose re-open is what moves the file revision). In both,
/// the neighbours stay byte-for-byte identical and no provider read answers a
/// question.
#[test]
fn a_declaration_change_moves_exactly_one_path() {
    let mut host = host(fixture());
    host.preload_project();
    // Open every path without declaring anything: the extension derivation is
    // the baseline the declaration must move exactly one entry of.
    for path in [PAGE, MODEL, LEGACY] {
        did_open_undeclared(&mut host, path);
    }

    let paths = [PAGE, MODEL, LEGACY];
    let before = host.snapshot();
    let before_revisions: Vec<Option<u64>> = paths
        .iter()
        .map(|path| before.input_revision(Path::new(path)))
        .collect();
    let before_configs: Vec<Option<ParseConfig>> =
        paths.iter().map(|path| config_at(&before, path)).collect();
    let before_result_ids: Vec<Option<String>> =
        paths.iter().map(|path| result_id(&before, path)).collect();
    let before_file_revisions: Vec<Option<u64>> = paths
        .iter()
        .map(|path| {
            before
                .file_id(&uri(path))
                .and_then(|id| before.file_revision(id))
        })
        .collect();

    // The pure declaration change: no document is opened and nothing is edited.
    assert!(
        host.declare_language(Path::new(MODEL), Some(LanguageKind::ArkTs)),
        "the declaration is a change"
    );
    let after = host.snapshot();
    let after_revisions: Vec<Option<u64>> = paths
        .iter()
        .map(|path| after.input_revision(Path::new(path)))
        .collect();
    let after_configs: Vec<Option<ParseConfig>> =
        paths.iter().map(|path| config_at(&after, path)).collect();
    let after_result_ids: Vec<Option<String>> =
        paths.iter().map(|path| result_id(&after, path)).collect();
    let after_file_revisions: Vec<Option<u64>> = paths
        .iter()
        .map(|path| {
            after
                .file_id(&uri(path))
                .and_then(|id| after.file_revision(id))
        })
        .collect();

    // The declared path moves on config, input revision and fingerprint.
    assert_eq!(
        after_configs[1].as_ref().map(|config| config.language_mode),
        Some(LanguageMode::ArkTs)
    );
    assert!(
        after_revisions[1] > before_revisions[1],
        "the declared path's input revision moves"
    );
    assert_ne!(
        before_result_ids[1], after_result_ids[1],
        "and so does its diagnostics fingerprint"
    );
    assert_eq!(
        before_file_revisions[1], after_file_revisions[1],
        "a declaration opens nothing and edits nothing, so the file revision stands; the input \
         revision moves because the declaration is part of the input's identity"
    );

    // Every other path is the same answer — including its file revision and
    // diagnostics fingerprint.
    for index in [0, 2] {
        assert_eq!(after_configs[index], before_configs[index], "{paths:?}");
        assert_eq!(after_revisions[index], before_revisions[index], "{paths:?}");
        assert_eq!(
            after_file_revisions[index], before_file_revisions[index],
            "{paths:?}"
        );
        assert_eq!(
            after_result_ids[index], before_result_ids[index],
            "{paths:?}"
        );
    }
    assert_eq!(before.provider_reads(), 0);
    assert_eq!(after.provider_reads(), 0, "no provider read to answer");

    // The client's re-declaration (a second didOpen with another languageId)
    // moves the same path, and the *re-open* is what moves the file revision.
    let declared = after;
    let declared_config = config(&declared, MODEL);
    let declared_input_revision = declared.input_revision(Path::new(MODEL));
    let declared_result_id = result_id(&declared, MODEL);
    let model_file_id = declared.file_id(&uri(MODEL)).expect("interned");
    let declared_file_revision = declared.file_revision(model_file_id);
    let legacy_config = config(&declared, LEGACY);
    let legacy_input_revision = declared.input_revision(Path::new(LEGACY));
    let legacy_result_id = result_id(&declared, LEGACY);
    let legacy_file_id = declared.file_id(&uri(LEGACY)).expect("interned");
    let legacy_file_revision = declared.file_revision(legacy_file_id);

    host.open_document(Document::from_lsp(uri(MODEL), "typescript", 2, TEXT));
    let reopened = host.snapshot();
    assert_eq!(
        mode(&reopened, MODEL),
        LanguageMode::TypeScript,
        "the client's re-declaration moved its own path"
    );
    assert_ne!(declared_config.language_mode, LanguageMode::TypeScript);
    assert!(
        reopened
            .input_revision(Path::new(MODEL))
            .expect("input revision")
            > declared_input_revision.expect("input revision")
    );
    assert_eq!(
        stored_language(&reopened, MODEL),
        Some(LanguageKind::TypeScript),
        "and it is stored, not only answered by the query"
    );
    assert!(
        reopened.file_revision(model_file_id).expect("revision")
            > declared_file_revision.expect("revision"),
        "the re-open moves the file revision, not the declaration"
    );
    assert_ne!(
        result_id(&reopened, MODEL),
        declared_result_id,
        "the declared path's own fingerprint moved with its config"
    );
    assert_eq!(
        config(&reopened, LEGACY),
        legacy_config,
        "and left the other declared path alone"
    );
    assert_eq!(
        result_id(&reopened, LEGACY),
        legacy_result_id,
        "the unrelated path's diagnostic fingerprint did not move"
    );
    assert_eq!(
        reopened.input_revision(Path::new(LEGACY)),
        legacy_input_revision
    );
    assert_eq!(reopened.file_revision(legacy_file_id), legacy_file_revision);
}

/// The **honest characterisation of the two revisions** a declaration change can
/// touch. A *pure* declaration (`AnalysisHost::declare_language`, no `didOpen`,
/// no edit) moves the path's `ParseConfig`, its diagnostic fingerprint and its
/// **input** revision — the published input is re-derived under the declaration
/// and its language is part of its identity — while `file_revision`, which
/// counts document open/change, deliberately stays where it was: nothing was
/// opened and nothing was edited.
///
/// This is the *pure* arrival, with no document opened and nothing edited. A
/// re-declaration through a second `didOpen` moves the file revision too, but
/// that is the *re-open*, not the declaration; the two arrivals are measured
/// side by side in [`a_declaration_change_moves_exactly_one_path`].
#[test]
fn a_pure_declaration_change_moves_the_input_not_the_file_revision() {
    let mut host = host(fixture());
    host.preload_project();
    // Open the path *without* a declaration: the extension derivation answers.
    did_open_undeclared(&mut host, MODEL);

    let before = host.snapshot();
    let file_id = before.file_id(&uri(MODEL)).expect("interned");
    let file_revision = before.file_revision(file_id).expect("file revision");
    let input_revision = before
        .input_revision(Path::new(MODEL))
        .expect("input revision");
    let fingerprint = result_id(&before, MODEL).expect("open document fingerprint");
    assert_eq!(mode(&before, MODEL), LanguageMode::TypeScript);
    assert_eq!(
        stored_language(&before, MODEL),
        Some(LanguageKind::TypeScript)
    );
    assert_eq!(host.declared_language(Path::new(MODEL)), None);

    assert!(
        host.declare_language(Path::new(MODEL), Some(LanguageKind::ArkTs)),
        "the declaration is a change"
    );
    let after = host.snapshot();

    println!(
        "pure declaration change on {MODEL}:\n  \
         config {} -> {}\n  input revision {input_revision:?} -> {:?}\n  \
         file revision {file_revision} -> {:?}\n  fingerprint {fingerprint} -> {:?}",
        describe(&config(&before, MODEL)),
        describe(&config(&after, MODEL)),
        after.input_revision(Path::new(MODEL)),
        after.file_revision(file_id),
        result_id(&after, MODEL),
    );

    assert_eq!(
        mode(&after, MODEL),
        LanguageMode::ArkTs,
        "the declaration moved the path's ParseConfig"
    );
    assert_eq!(
        stored_language(&after, MODEL),
        Some(LanguageKind::ArkTs),
        "and re-derived the published input in storage"
    );
    assert!(
        after
            .input_revision(Path::new(MODEL))
            .expect("input revision")
            > input_revision,
        "a declaration is part of the input's identity, so its revision moves"
    );
    assert_ne!(
        result_id(&after, MODEL).as_ref(),
        Some(&fingerprint),
        "the diagnostic fingerprint follows the config"
    );
    assert_eq!(
        after.file_revision(file_id),
        Some(file_revision),
        "a pure declaration change opens nothing and edits nothing: the file revision stands"
    );
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::ArkTs)
    );
}

/// Changing the declaration of a path that has **no** open document (a
/// `didOpen` after the buffer was closed, or an editor-specific re-declare)
/// still moves that path — and only that path.
#[test]
fn a_declaration_can_move_a_path_nobody_has_open() {
    let mut host = host(fixture());
    host.preload_project();
    let page_before = config(&host.snapshot(), PAGE);
    assert_eq!(page_before.language_mode, LanguageMode::ArkTs);

    did_open(&mut host, MODEL, "arkts");
    let after = host.snapshot();
    assert_eq!(
        config(&after, PAGE),
        page_before,
        "declaring one path must not touch the others"
    );
    assert_eq!(mode(&after, MODEL), LanguageMode::ArkTs);

    host.close(&uri(MODEL));
    let closed = host.snapshot();
    assert_eq!(
        mode(&closed, MODEL),
        LanguageMode::ArkTs,
        "the declaration outlives the document that carried it"
    );
    assert_eq!(config(&closed, PAGE), page_before);
}

// ------------------------------------------------------ architecture proofs

/// The negative half of the completeness guarantee: a declaration is not
/// evidence about the filesystem, so it can never dress up a preload that was
/// cut short or lost a path as complete — while what such a preload *did*
/// publish still carries the declaration.
#[test]
fn a_declaration_never_dresses_up_an_incomplete_preload() {
    // Truncated: one text read is all the budget allows for three targets.
    let mut truncated =
        AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), fixture())
            .with_load_budget(LoadBudget {
                max_files: 1,
                max_dirs: 1024,
                max_rounds: 4,
                ..LoadBudget::default()
            });
    did_open(&mut truncated, MODEL, "arkts");
    let load = truncated.preload_project();
    assert!(load.report.truncated, "the budget cut the preload short");
    assert!(
        !truncated.project_inputs_complete(),
        "a truncated preload is never complete: {:?}",
        truncated.input_completeness()
    );
    assert_eq!(
        mode(&truncated.snapshot(), MODEL),
        LanguageMode::ArkTs,
        "and it is not 'clean' either: what it published still carries the declaration"
    );
    // Declaring a language after the fact is not filesystem evidence either.
    truncated.declare_language(Path::new(PAGE), Some(LanguageKind::ArkTs));
    assert!(
        !truncated.project_inputs_complete(),
        "a declaration is not filesystem evidence: {:?}",
        truncated.input_completeness()
    );

    // Failed: one target cannot be read at all.
    let io = fixture();
    io.fail(PAGE, "permission denied");
    let mut failed = host(io);
    did_open(&mut failed, MODEL, "arkts");
    let load = failed.preload_project();
    assert!(!load.report.failures.is_empty(), "the unreadable target");
    assert!(
        !failed.project_inputs_complete(),
        "a failed preload is never complete: {:?}",
        failed.input_completeness()
    );
    assert_eq!(mode(&failed.snapshot(), MODEL), LanguageMode::ArkTs);
    failed.declare_language(Path::new(PAGE), Some(LanguageKind::ArkTs));
    assert!(
        !failed.project_inputs_complete(),
        "and a declaration does not withdraw the failure conclusion: {:?}",
        failed.input_completeness()
    );
}

/// Read accounting: the same snapshot answers repeat queries
/// identically, and a preloaded snapshot never reaches the provider — not
/// even for the declaration, which is pure input-layer state.
#[test]
fn a_preloaded_snapshot_answers_repeat_queries_with_zero_provider_reads() {
    let io = fixture();
    let mut host = host(io.clone());
    did_open(&mut host, MODEL, "arkts");
    host.close(&uri(MODEL));
    host.preload_project();
    io.clear_log();

    let snapshot = host.snapshot();
    let file_id = snapshot.file_id(&uri(MODEL)).expect("interned");
    // All five language/config entry points, plus the diagnostics and the
    // result id, answer from the one derivation.
    let entry_points = |snapshot: &AnalysisSnapshot| {
        (
            snapshot.language(file_id),
            snapshot.language_for_path(Path::new(MODEL)),
            snapshot.parse_config(file_id),
            snapshot.parse_config_for_uri(&uri(MODEL)),
            snapshot.parse_config_for_path(Path::new(MODEL)),
            codes(snapshot, MODEL),
            result_id(snapshot, MODEL),
        )
    };
    let first = entry_points(&snapshot);
    assert_eq!(
        first.2, first.3,
        "`parse_config` and `parse_config_for_uri` agree"
    );
    assert_eq!(first.3, first.4, "and `parse_config_for_path` agrees");
    assert_eq!(
        first.0, first.1,
        "and `language` agrees with `language_for_path`"
    );
    for _ in 0..3 {
        assert_eq!(
            &entry_points(&snapshot),
            &first,
            "one snapshot answers repeat queries identically"
        );
    }
    assert_eq!(
        snapshot.language_for_path(Path::new(MODEL)),
        Some(LanguageKind::ArkTs),
        "the declaration is answered from the inputs, not from a document"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the declaration is input state: answering it reads nothing"
    );
    assert_eq!(io.read_count(), 0, "and the provider log did not grow");
}

// ---------------------------------------------------------------- negative

/// The negative probes: a path nothing declared, and a path the client
/// declared *and then re-declared to its derived language*, both answer the
/// extension derivation; a declaration for one path never leaks to another.
#[test]
fn negative_probes_keep_the_extension_derivation() {
    let mut host = host(fixture());
    did_open(&mut host, MODEL, "arkts");
    host.close(&uri(MODEL));
    host.preload_project();

    // Undeclared: still the extension.
    assert_eq!(mode(&host.snapshot(), PAGE), LanguageMode::ArkTs);
    assert_eq!(
        host.snapshot().language_for_path(Path::new(PAGE)),
        Some(LanguageKind::ArkTs),
        "an undeclared path answers the extension derivation"
    );
    // A `.js` sibling is JavaScript even though a `.ts` sibling is ArkTS.
    assert_eq!(mode(&host.snapshot(), LEGACY), LanguageMode::JavaScript);
    // The declared path itself is the only one that moved.
    assert_eq!(mode(&host.snapshot(), MODEL), LanguageMode::ArkTs);

    // Redeclaring a path to its own derived language is not a change.
    let before = host.snapshot();
    did_open(&mut host, MODEL, "typescript");
    let after = host.snapshot();
    assert_eq!(mode(&after, MODEL), LanguageMode::TypeScript);
    assert_ne!(
        config(&before, MODEL),
        config(&after, MODEL),
        "re-declaring to the derived language still moves the declared path"
    );
}

// -------------------------------------------------------- save and withdrawal

/// A `save()` is not the mechanism that makes a declaration stick: the
/// declaration is recorded by `didOpen` before any save, and withdrawing it
/// *after* a save published the declared language restores the extension
/// derivation — which is only possible because the input's language is not what
/// keeps the declaration alive.
#[test]
fn save_does_not_make_a_declaration_stick() {
    let mut host = host(fixture());
    did_open(&mut host, MODEL, "arkts");
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::ArkTs),
        "the declaration is recorded by didOpen, before any save"
    );
    assert!(host.save(&uri(MODEL)), "the document saves");
    assert_eq!(
        host.inputs()
            .file(Path::new(MODEL))
            .expect("saved")
            .language,
        Some(LanguageKind::ArkTs)
    );
    host.close(&uri(MODEL));

    assert!(
        host.declare_language(Path::new(MODEL), None),
        "the explicit withdrawal"
    );
    let withdrawn = host.snapshot();
    assert_eq!(
        mode_at(&withdrawn, MODEL),
        Some(LanguageMode::TypeScript),
        "withdrawing restores the extension derivation even though a save published the \
         declared language"
    );
    assert_eq!(
        host.inputs()
            .file(Path::new(MODEL))
            .expect("published")
            .language,
        Some(LanguageKind::TypeScript),
        "and the published input is re-derived"
    );
}

// --------------------------------------------- the input transaction vocabulary

/// The declaration is part of the atomic input transaction
/// vocabulary, not a side channel. It is a step like every other one — the
/// delta reports it, the store revision moves, and a path with no published
/// input can carry one (a declaration is not a fact about the text).
#[test]
fn a_declaration_is_an_input_transaction_step() {
    let mut host = host(fixture());
    assert_eq!(host.declared_language(Path::new(MODEL)), None);
    assert!(!host.inputs().is_published_file(Path::new(MODEL)));

    let mut transaction = InputTransaction::new();
    transaction.declare_language(MODEL, Some(LanguageKind::ArkTs));
    let delta = host.apply(transaction);

    assert!(
        delta.changed_declaration(Path::new(MODEL)),
        "the step is reported: {delta:?}"
    );
    assert!(!delta.is_empty(), "a declaration is a change: {delta:?}");
    assert!(
        delta.changed_files.is_empty(),
        "and it publishes no file text: {delta:?}"
    );
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::ArkTs)
    );
    assert_eq!(mode(&host.snapshot(), MODEL), LanguageMode::ArkTs);

    // Applying the same declaration again changes nothing.
    let revision = host.revision();
    let mut again = InputTransaction::new();
    again.declare_language(MODEL, Some(LanguageKind::ArkTs));
    assert!(
        host.apply(again).is_empty(),
        "the same declaration is not a change"
    );
    assert_eq!(host.revision(), revision);

    // Withdrawing it is a change too, and restores the extension derivation.
    let mut withdrawn = InputTransaction::new();
    withdrawn.declare_language(MODEL, None);
    assert!(host.apply(withdrawn).changed_declaration(Path::new(MODEL)));
    assert_eq!(host.declared_language(Path::new(MODEL)), None);
    assert_eq!(mode(&host.snapshot(), MODEL), LanguageMode::TypeScript);
}

/// The declaration outlives every publication the input layer performs, in one
/// transaction as well as across transactions: a `SetFile` in the *same* batch
/// as the declaration is published under the declared language, and a later
/// absence does not clear the declaration either.
#[test]
fn a_declaration_is_reapplied_within_and_across_transactions() {
    let mut host = host(fixture());
    let mut batch = InputTransaction::new();
    batch.declare_language(MODEL, Some(LanguageKind::ArkTs));
    batch.set_file(MODEL, Arc::from(TEXT), None, Some(LanguageKind::TypeScript));
    host.apply(batch);
    assert_eq!(
        mode(&host.snapshot(), MODEL),
        LanguageMode::ArkTs,
        "the declaration and the file it was published with are one state"
    );

    // A later absence withdraws the text but not the declaration: the path is
    // still declared, and a file that reappears is read as declared.
    let mut absent = InputTransaction::new();
    absent.set_absent_file(MODEL);
    host.apply(absent);
    assert_eq!(
        host.declared_language(Path::new(MODEL)),
        Some(LanguageKind::ArkTs)
    );
    assert_eq!(
        mode(&host.snapshot(), MODEL),
        LanguageMode::ArkTs,
        "a path with no text still declares its language"
    );

    let mut reappear = InputTransaction::new();
    reappear.set_file(MODEL, Arc::from(TEXT), None, Some(LanguageKind::TypeScript));
    host.apply(reappear);
    assert_eq!(mode(&host.snapshot(), MODEL), LanguageMode::ArkTs);
}

// ------------------------------------------- static ETS project opt-in

/// Write one throw-away HarmonyOS project whose product either declares
/// `arkTSVersion: "1.2"` or declares nothing, and return the directory guard.
fn static_ets_project(ark_ts_version: Option<&str>, page_text: &str) -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let product = match ark_ts_version {
        Some(version) => {
            format!("{{ name: 'default', modules: ['entry'], arkTSVersion: '{version}' }}")
        }
        None => "{ name: 'default', modules: ['entry'] }".to_string(),
    };
    std::fs::write(
        root.join("build-profile.json5"),
        format!(
            "{{\n  \"modules\": [\n    {{ \"name\": \"entry\", \"srcPath\": \"./entry\", \
             \"targets\": [{{ \"name\": \"default\" }}] }}\n  ],\n  \"products\": [{product}]\n}}\n"
        ),
    )
    .expect("build profile");
    let source = root.join("entry/src/main/ets");
    std::fs::create_dir_all(&source).expect("source root");
    std::fs::write(source.join("page.ets"), page_text).expect("page source");
    std::fs::write(source.join("model.ts"), "export const value: number = 1;\n")
        .expect("model source");
    std::fs::write(
        source.join("types.d.ets"),
        "export declare class Model {}\n",
    )
    .expect("declaration source");
    temp
}

fn host_for_project(root: &Path, override_mode: Option<LanguageMode>) -> AnalysisHost {
    let mut project =
        ProjectModel::discover_with_error(root).expect("the temp tree is a HarmonyOS project");
    if override_mode.is_some() {
        project = project.with_language_mode_override(override_mode);
    }
    AnalysisHost::new(Arc::new(project), Arc::new(SdkModel::empty()))
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn a_project_declaring_ark_ts_1_2_parses_only_its_ets_sources_as_static_ets() {
    // The two grammars read the same trailing block differently: ArkTS 1.1
    // reads it as an implicit ArkUI component, while static ETS outside an
    // explicit component context reads a trailing-block expression. That makes
    // the config move observable in the parse the snapshot actually serves.
    const STRUCT_PAGE: &str = "struct Page { build() { Column() {} } }\n";
    let temp = static_ets_project(Some("1.2"), STRUCT_PAGE);
    let root = temp.path();
    let mut host = host_for_project(root, None);
    host.preload_project();
    let snapshot = host.snapshot();
    let page = path_text(&root.join("entry/src/main/ets/page.ets"));
    let model = path_text(&root.join("entry/src/main/ets/model.ts"));
    let decl = path_text(&root.join("entry/src/main/ets/types.d.ets"));

    let config = snapshot
        .parse_config_for_path(Path::new(&page))
        .expect("the page has a parse config");
    assert_eq!(config.language_mode, LanguageMode::EtsStatic);
    assert_eq!(config.features, arkts_lsp::syntax::SyntaxFeatureSet::NONE);
    assert_eq!(
        snapshot
            .parse_config_for_path(Path::new(&decl))
            .expect("the declaration has a parse config")
            .language_mode,
        LanguageMode::EtsStatic,
        "`.d.ets` shares the `.ets` root's explicit selection"
    );
    assert_eq!(
        snapshot
            .parse_config_for_path(Path::new(&model))
            .expect("the model has a parse config")
            .language_mode,
        LanguageMode::TypeScript,
        "a `.ts` source in the same root keeps its own grammar"
    );

    let parsed = snapshot
        .parse_file(Path::new(&page))
        .expect("the page parses");
    assert!(
        parsed.output.errors.is_empty()
            && parsed
                .output
                .green
                .contains_node(SyntaxKind::EtsTrailingBlockExpression)
            && !parsed
                .output
                .green
                .contains_node(SyntaxKind::EtsComponentExpression),
        "the static parse is the one served: the trailing block is not an implicit ArkUI component"
    );

    // Open and closed files share the one derivation: declaring the editor
    // language cannot move the root's explicit static mode back to ArkTS 1.1.
    did_open(&mut host, &page, "arkts");
    let open = host.snapshot();
    assert_eq!(mode(&open, &page), LanguageMode::EtsStatic);
    host.close(&uri(&page));
    assert_eq!(mode(&host.snapshot(), &page), LanguageMode::EtsStatic);

    // The same project bytes without the declaration stay on ordinary ArkTS.
    let ordinary = static_ets_project(None, STRUCT_PAGE);
    let mut host = host_for_project(ordinary.path(), None);
    host.preload_project();
    let snapshot = host.snapshot();
    let page = path_text(&ordinary.path().join("entry/src/main/ets/page.ets"));
    let config = snapshot
        .parse_config_for_path(Path::new(&page))
        .expect("the page has a parse config");
    assert_eq!(config.language_mode, LanguageMode::ArkTs);
    assert_eq!(
        config.features,
        arkts_lsp::syntax::SyntaxFeatureSet::ARKTS_DEFAULT
    );
    let parsed = snapshot
        .parse_file(Path::new(&page))
        .expect("the page parses");
    assert!(
        parsed.output.errors.is_empty()
            && parsed
                .output
                .green
                .contains_node(SyntaxKind::EtsComponentExpression),
        "the default `.ets` path keeps the ArkTS 1.1 grammar unchanged"
    );

    // An explicit session choice overrides the project declaration both ways.
    let static_temp = static_ets_project(Some("1.2"), STRUCT_PAGE);
    let static_page = path_text(&static_temp.path().join("entry/src/main/ets/page.ets"));
    let forced = host_for_project(static_temp.path(), Some(LanguageMode::ArkTs));
    assert_eq!(
        mode(&forced.snapshot(), &static_page),
        LanguageMode::ArkTs,
        "an explicit arkts selection wins over a static project declaration"
    );
    let ordinary_temp = static_ets_project(None, STRUCT_PAGE);
    let ordinary_page = path_text(&ordinary_temp.path().join("entry/src/main/ets/page.ets"));
    let forced = host_for_project(ordinary_temp.path(), Some(LanguageMode::EtsStatic));
    assert_eq!(
        mode(&forced.snapshot(), &ordinary_page),
        LanguageMode::EtsStatic,
        "an explicit ets-static selection wins over an ordinary project"
    );
}
