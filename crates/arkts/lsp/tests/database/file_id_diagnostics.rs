//! The protocol-free diagnostics entry (`FileId` + `CheckProfile`) and the
//! URI/UTF-16 adapter that projects it for the language server.
//!
//! The entry is `analysis::check::diagnostics(FileId, CheckProfile)`,
//! re-exported at the analysis root as `analysis::diagnostics(...)`;
//! `features::diagnostics` is the URI/UTF-16 adapter over it. The two names
//! must be the same function, and the adapter must be a pure projection of it.
//!
//! The fixture is hermetic: a [`MemLoaderIo`] holds the "disk" and records
//! every read, so "answered from the snapshot's inputs" and "asked the
//! provider" are measured rather than assumed. Open and closed hosts share one
//! [`ProjectModel`], so the two paths differ only in where the text and the
//! language come from.
//!
//! Coverage:
//! * success — every fixture file, open and closed, agrees at every profile,
//!   and the `FileId` entry reproduces the URI entry over the repository's own
//!   `.ets` fixture corpus;
//! * boundary — a file with zero diagnostics; `SyntaxOnly` excludes the
//!   semantic-only diagnostic that `Semantic` reports while `Full` adds the
//!   ArkUI one; `Full ⊇ Semantic ⊇ SyntaxOnly` over the whole fixture set;
//! * gating — an excluded stage performs no provider read, so the profiles
//!   gate rather than compute and then filter;
//! * failure/recovery — damaged input and 600-level nesting through the
//!   `FileId` entry, deterministic and panic-free;
//! * UTF-16 — a CJK + emoji fixture whose byte and UTF-16 offsets differ,
//!   asserting the LSP projection's character offsets;
//! * purity — two calls on one snapshot are identical, a preloaded snapshot
//!   answers with zero provider reads, and the provider log does not grow;
//! * refusal — a path that is not in the table, a `FileId` interned without
//!   text, and a `FileId` from another snapshot's table all return an empty
//!   result, never a panic or a fabricated diagnostic.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, finalize};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{FileId, MemLoaderIo};
use arkts_lsp::features::diagnostics::{internal_diagnostics, stages, to_lsp_diagnostic};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::syntax::parse_with_config;
use arkts_lsp::text::{Document, LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/r2/project";
const ETS_ROOT: &str = "/r2/project/entry/src/main/ets";
const ABSENT: &str = "/r2/project/entry/src/main/ets/absent.ets";
const CLEAN: &str = "/r2/project/entry/src/main/ets/clean.ets";
const SEMANTIC: &str = "/r2/project/entry/src/main/ets/semantic.ets";
const SYNTAX: &str = "/r2/project/entry/src/main/ets/syntax.ets";
const ARKUI: &str = "/r2/project/entry/src/main/ets/arkui.ets";
const DAMAGED: &str = "/r2/project/entry/src/main/ets/damaged.ets";
const DEEP: &str = "/r2/project/entry/src/main/ets/deep.ets";
const UTF16: &str = "/r2/project/entry/src/main/ets/utf16.ets";

/// No diagnostic at any profile.
const CLEAN_TEXT: &str = "export const helper = 1;\n";
/// A semantic-only diagnostic: TS 2322 (`Type 'string' is not assignable to
/// type 'number'`) with no lexical/syntax error.
const SEMANTIC_TEXT: &str = "const value: number = 'text';\n";
/// A lexical/syntax diagnostic (TS 1002) with no semantic one.
const SYNTAX_TEXT: &str = "const value = 'open\nconst after = 1;\n";
/// An ArkUI-only diagnostic: the full profile's ArkUI stage reports the
/// missing `build` (7001); the syntax and semantic stages report nothing.
const ARKUI_TEXT: &str = "struct Page {}\n";
/// Damaged input: an unterminated string, an unclosed parameter list, and a
/// bare `return`.
const DAMAGED_TEXT: &str = "const value = 'open\nfunction f( {\n  return\n";
/// CJK identifiers plus an emoji. `const 变量: number = 'text';` puts the
/// TS 2322 anchor at byte 23 but UTF-16 character 19 (each CJK ideograph is
/// three bytes and one UTF-16 unit), and the emoji is four bytes but two
/// UTF-16 units, so byte offsets and UTF-16 offsets disagree in both
/// directions.
const UTF16_TEXT: &str = "const 变量: number = 'text';\nlet 🦀 = 2;\n";

/// The fixture file set: every file the open and the closed host hold.
fn fixture_files() -> Vec<(&'static str, String)> {
    vec![
        (CLEAN, CLEAN_TEXT.to_string()),
        (SEMANTIC, SEMANTIC_TEXT.to_string()),
        (SYNTAX, SYNTAX_TEXT.to_string()),
        (ARKUI, ARKUI_TEXT.to_string()),
        (DAMAGED, DAMAGED_TEXT.to_string()),
        (DEEP, deep_text()),
        (UTF16, UTF16_TEXT.to_string()),
    ]
}

/// 600 nested blocks: past the parser's recursion budget (`MAX_PARSE_DEPTH`),
/// so the syntax stage answers with `SyntaxNestingTooDeep` (2008) instead of
/// recursing further.
fn deep_text() -> String {
    let mut source = String::new();
    for _ in 0..600 {
        source.push_str("{\n");
    }
    source.push_str("const deep = 1;\n");
    for _ in 0..600 {
        source.push('}');
    }
    source.push('\n');
    source
}

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS_ROOT),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "file-id-diagnostics".to_string(),
    })
}

fn file_id(snapshot: &AnalysisSnapshot, path: &str) -> FileId {
    snapshot
        .file_id(&uri(path))
        .unwrap_or_else(|| panic!("{path} must be interned"))
}

/// One hermetic fixture host: the same file set, either all open or all
/// published as closed inputs.
struct Fixture {
    io: Arc<MemLoaderIo>,
    host: AnalysisHost,
}

impl Fixture {
    /// Every fixture file loaded through the seam: closed published inputs.
    fn closed() -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        let files = fixture_files();
        for (path, text) in &files {
            io.add_file(*path, text.clone());
        }
        let mut host = host_with(project(), io.clone());
        let seeds: Vec<PathBuf> = files.iter().map(|(path, _)| PathBuf::from(path)).collect();
        let report = host.load_reachable(&seeds);
        assert_eq!(report.files, files.len(), "every fixture file is published");
        assert!(report.failures.is_empty(), "no load failure expected");
        Fixture { io, host }
    }

    /// Every fixture file open as an editor document.
    fn open() -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        let mut host = host_with(project(), io.clone());
        for (path, text) in fixture_files() {
            host.open(Document::from_path(uri(path), Path::new(path), 1, text));
        }
        Fixture { io, host }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn id(&self, snapshot: &AnalysisSnapshot, path: &str) -> FileId {
        file_id(snapshot, path)
    }
}

/// The entry under test, reached through both names: the concrete
/// `analysis::check::diagnostics` and the analysis-root re-export
/// `analysis::diagnostics(...)`, which must be the same function.
fn check(snapshot: &AnalysisSnapshot, file_id: FileId, profile: CheckProfile) -> Vec<Diagnostic> {
    let through_module = check_diagnostics(snapshot, file_id, profile);
    let through_root = arkts_lsp::analysis::diagnostics(snapshot, file_id, profile);
    assert_eq!(
        through_module, through_root,
        "the analysis root re-export must be the same entry"
    );
    through_module
}

// divergence: the signature differs from arkts_lsp_test_support::answers::codes (arity or return type).
fn codes(diagnostics: &[Diagnostic]) -> Vec<DiagnosticCode> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

/// `sub` appears in `sup` in order (both are finalized, so a stage-set subset
/// is an ordered subsequence).
fn is_subsequence(sub: &[Diagnostic], sup: &[Diagnostic]) -> bool {
    let mut remaining = sup.iter();
    sub.iter()
        .all(|diagnostic| remaining.any(|candidate| candidate == diagnostic))
}

// ------------------------------------------------------------- FileId entry

/// A closed published file is diagnosed through the `FileId` + `CheckProfile`
/// entry, exactly like the open document at the same path — no LSP document, no
/// URI.
#[test]
fn a_closed_file_is_diagnosed_through_the_file_id_entry() {
    let closed = Fixture::closed();
    let open = Fixture::open();
    let closed = closed.snapshot();
    let open = open.snapshot();
    let closed_id = file_id(&closed, SEMANTIC);
    let open_id = file_id(&open, SEMANTIC);

    assert!(
        closed.document_by_id(closed_id).is_none(),
        "the closed fixture has no LSP document"
    );
    assert!(
        open.document_by_id(open_id).is_some(),
        "the open fixture is an editor document"
    );
    assert_eq!(
        closed.parse_config(closed_id),
        open.parse_config(open_id),
        "open and closed files share one parse config"
    );

    let closed_diagnostics = check(&closed, closed_id, CheckProfile::Full);
    let open_diagnostics = check(&open, open_id, CheckProfile::Full);
    assert!(
        !closed_diagnostics.is_empty(),
        "the fixture carries a semantic diagnostic"
    );
    assert_eq!(
        closed_diagnostics, open_diagnostics,
        "the FileId entry answers for the closed file exactly like the open one"
    );

    // The LSP adapter keeps its historical contract: it still refuses a URI
    // that is not an open document, and it agrees with the entry for the one
    // that is.
    assert_eq!(
        internal_diagnostics(&closed, &uri(SEMANTIC)),
        Vec::<Diagnostic>::new(),
        "the URI-keyed LSP entry stays open-documents-only"
    );
    assert_eq!(
        internal_diagnostics(&open, &uri(SEMANTIC)),
        open_diagnostics,
        "the URI-keyed LSP entry is the Full profile of the FileId entry"
    );
}

/// The same content at the same path, open or closed, is diagnosed identically
/// at **every** profile — the entry keys on the file table, not on editor
/// state.
#[test]
fn open_and_closed_files_agree_at_every_profile() {
    let closed = Fixture::closed();
    let open = Fixture::open();
    let closed = closed.snapshot();
    let open = open.snapshot();
    let profiles = [
        CheckProfile::SyntaxOnly,
        CheckProfile::Semantic,
        CheckProfile::Full,
    ];
    let mut observed = 0usize;
    for (path, text) in fixture_files() {
        let closed_id = file_id(&closed, path);
        let open_id = file_id(&open, path);
        assert!(closed.document_by_id(closed_id).is_none(), "{path} closed");
        assert!(open.document_by_id(open_id).is_some(), "{path} open");
        assert_eq!(
            closed.text(closed_id).as_deref(),
            Some(text.as_str()),
            "{path}: the closed file's text is the published input"
        );
        for profile in profiles {
            let closed_diagnostics = check(&closed, closed_id, profile);
            let open_diagnostics = check(&open, open_id, profile);
            observed += open_diagnostics.len();
            assert_eq!(
                closed_diagnostics, open_diagnostics,
                "{path} at {profile:?}: open and closed diagnostics differ"
            );
        }
    }
    assert!(
        observed > 0,
        "the fixture set must actually produce diagnostics"
    );
}

// ------------------------------------------------------ corpus projection

/// Every `.ets` file below the repository's `tests/fixtures` corpus.
fn fixture_corpus() -> Vec<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut files = Vec::new();
    collect_ets(&root, &mut files);
    files.sort();
    files
}

fn collect_ets(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_ets(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "ets") {
            out.push(path);
        }
    }
}

/// For every fixture file, the `FileId` entry (Full) reproduces the URI entry
/// exactly — same codes, severities, byte ranges, messages and order — and the
/// corpus is large enough for the comparison to mean something.
///
/// The synthetic source-root path gives every fixture a parse config while
/// keeping one host per file, so the comparison is a projection check and not
/// a cross-file resolution effect. The thresholds fail loudly if the corpus
/// ever shrinks below a meaningful size or stops producing diagnostics.
#[test]
fn the_file_id_entry_projects_the_uri_entry_over_the_fixture_corpus() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut compared = 0usize;
    let mut diagnostics_seen = 0usize;
    let mut mismatches = Vec::new();

    for path in fixture_corpus() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        // A synthetic source-root path so every fixture gets a parse config.
        let synthetic = PathBuf::from(format!("{ETS_ROOT}/fx_{}", relative.replace('/', "_")));
        let file_uri = path_to_uri(&synthetic);
        let mut host = host_with(project(), Arc::new(MemLoaderIo::new()));
        host.open(Document::from_path(file_uri.clone(), &synthetic, 1, &text));
        let snapshot = host.snapshot();
        let Some(id) = snapshot.file_id(&file_uri) else {
            continue;
        };
        let through_uri = internal_diagnostics(&snapshot, &file_uri);
        let through_file_id = check(&snapshot, id, CheckProfile::Full);
        compared += 1;
        diagnostics_seen += through_uri.len();
        if through_uri != through_file_id {
            mismatches.push(relative);
        }
    }

    assert!(
        compared >= 80,
        "the corpus must stay meaningful: only {compared} files were comparable"
    );
    assert!(
        diagnostics_seen >= 60,
        "and it must actually produce diagnostics: {diagnostics_seen} seen"
    );
    assert!(
        mismatches.is_empty(),
        "the FileId entry diverged from the URI entry on {} files: {mismatches:?}",
        mismatches.len()
    );
}

// ---------------------------------------------------------- boundaries

/// A file with no diagnostics answers an empty vector at every profile — the
/// entry does not invent an "ok" marker.
#[test]
fn a_clean_file_is_empty_at_every_profile() {
    let fixture = Fixture::closed();
    let snapshot = fixture.snapshot();
    let id = fixture.id(&snapshot, CLEAN);
    assert_eq!(check(&snapshot, id, CheckProfile::SyntaxOnly), Vec::new());
    assert_eq!(check(&snapshot, id, CheckProfile::Semantic), Vec::new());
    assert_eq!(check(&snapshot, id, CheckProfile::Full), Vec::new());
}

/// The profiles are stage gates: `SyntaxOnly` stops before the semantic
/// stages (the semantic-only diagnostic is absent, not filtered), `Semantic`
/// reaches them, and `Full` adds the ArkUI stage.
#[test]
fn profiles_gate_stages_from_syntax_to_full() {
    let fixture = Fixture::closed();
    let snapshot = fixture.snapshot();

    let syntax_only = check(
        &snapshot,
        file_id(&snapshot, SEMANTIC),
        CheckProfile::SyntaxOnly,
    );
    let semantic = check(
        &snapshot,
        file_id(&snapshot, SEMANTIC),
        CheckProfile::Semantic,
    );
    let full = check(&snapshot, file_id(&snapshot, SEMANTIC), CheckProfile::Full);
    assert_eq!(
        syntax_only,
        Vec::new(),
        "TS 2322 is not a lexical/syntax diagnostic"
    );
    assert!(
        codes(&semantic).contains(&DiagnosticCode::TypeNotAssignable),
        "the semantic profile reaches the type stage: {:?}",
        codes(&semantic)
    );
    assert_eq!(full, semantic, "no ArkTS/ArkUI stage fires for this file");

    // The ArkUI-only fixture is the other direction: silent up to and
    // including `Semantic`, reported by `Full`.
    let arkui_id = file_id(&snapshot, ARKUI);
    let arkui_syntax = check(&snapshot, arkui_id, CheckProfile::SyntaxOnly);
    let arkui_semantic = check(&snapshot, arkui_id, CheckProfile::Semantic);
    let arkui_full = check(&snapshot, arkui_id, CheckProfile::Full);
    assert_eq!(arkui_syntax, Vec::new());
    assert!(
        !codes(&arkui_semantic).contains(&DiagnosticCode::ArkUiStructMissingBuild),
        "7001 is an ArkUI-stage diagnostic: {:?}",
        codes(&arkui_semantic)
    );
    assert!(
        codes(&arkui_full).contains(&DiagnosticCode::ArkUiStructMissingBuild),
        "the full profile reaches the ArkUI stage: {:?}",
        codes(&arkui_full)
    );

    // The syntax fixture is reported by `SyntaxOnly`, and the lexical/syntax
    // stage output is exactly `stages::syntax_diagnostics`, never a superset.
    let syntax_id = file_id(&snapshot, SYNTAX);
    let syntax_only = check(&snapshot, syntax_id, CheckProfile::SyntaxOnly);
    assert!(
        codes(&syntax_only).contains(&DiagnosticCode::LexUnterminatedString),
        "TS 1002 is a lexical diagnostic: {:?}",
        codes(&syntax_only)
    );
    let parse_config = snapshot.parse_config(syntax_id).expect("parse config");
    let parsed = parse_with_config(&snapshot.text(syntax_id).expect("text"), parse_config);
    assert_eq!(
        syntax_only,
        finalize(stages::syntax_diagnostics(&parsed.errors)),
        "SyntaxOnly is exactly the lexical/syntax stage"
    );
}

/// `Full ⊇ Semantic ⊇ SyntaxOnly` over the whole fixture set, in pipeline
/// order, with each profile's extra stages visible.
#[test]
fn profiles_are_cumulative_over_the_fixture_set() {
    let fixture = Fixture::closed();
    let snapshot = fixture.snapshot();
    let mut full_only = 0usize;
    let mut semantic_only = 0usize;
    for (path, _) in fixture_files() {
        let id = file_id(&snapshot, path);
        let syntax_only = check(&snapshot, id, CheckProfile::SyntaxOnly);
        let semantic = check(&snapshot, id, CheckProfile::Semantic);
        let full = check(&snapshot, id, CheckProfile::Full);
        assert!(
            is_subsequence(&syntax_only, &semantic),
            "{path}: SyntaxOnly is not a subset of Semantic"
        );
        assert!(
            is_subsequence(&semantic, &full),
            "{path}: Semantic is not a subset of Full"
        );
        semantic_only += semantic.len() - syntax_only.len();
        full_only += full.len() - semantic.len();
    }
    assert!(
        semantic_only > 0,
        "the Semantic profile must add at least one diagnostic over the set"
    );
    assert!(
        full_only > 0,
        "the Full profile must add at least one diagnostic over the set"
    );
}

/// The profiles are gates, not filters: an excluded stage never runs, so the
/// resolution stage's provider reads happen for `Semantic` and not for
/// `SyntaxOnly`. A compute-then-filter implementation would read either way.
#[test]
fn profiles_gate_stages_instead_of_filtering_their_output() {
    const PAGE: &str = "import { nope } from './nope';\nexport const u = nope;\n";
    const GATED: &str = "/r2/project/entry/src/main/ets/gated.ets";

    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    host.open(Document::from_path(uri(GATED), Path::new(GATED), 1, PAGE));
    let snapshot = host.snapshot();
    let id = file_id(&snapshot, GATED);

    let misses_before = snapshot.provider_reads();
    let reads_before = io.read_count();
    let syntax_only = check(&snapshot, id, CheckProfile::SyntaxOnly);
    assert_eq!(
        snapshot.provider_reads(),
        misses_before,
        "SyntaxOnly never runs the resolution stage, so it never misses the provider"
    );
    assert_eq!(
        io.read_count(),
        reads_before,
        "and it never touches the loader at all"
    );

    let semantic = check(&snapshot, id, CheckProfile::Semantic);
    assert!(
        !semantic.is_empty(),
        "the resolution stage must report the missing import: {:?}",
        codes(&semantic)
    );
    assert!(
        snapshot.provider_reads() > misses_before,
        "Semantic runs the resolution stage and misses the provider"
    );
    assert!(
        io.read_count() > reads_before,
        "and reaches the loader for its candidate ladder"
    );

    let full = check(&snapshot, id, CheckProfile::Full);
    assert!(
        is_subsequence(&syntax_only, &semantic),
        "SyntaxOnly is not a subset of Semantic"
    );
    assert!(
        is_subsequence(&semantic, &full),
        "Semantic is not a subset of Full"
    );
}

/// The stage boundaries: a syntax error is reported by `SyntaxOnly`, while an
/// ArkTS restriction is `Full`-only — `Semantic` stops before the restriction
/// stage.
#[test]
fn stage_boundaries_hold_for_syntax_and_restriction_diagnostics() {
    const SYNTAX_SOURCE: &str = "const a: = 1;\n";
    const RESTRICTION_SOURCE: &str = "const unsafe: any = 1;\n";
    const SYNTAX_BOUNDARY: &str = "/r2/project/entry/src/main/ets/boundary_syntax.ets";
    const RESTRICTION_BOUNDARY: &str = "/r2/project/entry/src/main/ets/boundary_restriction.ets";

    let mut host = host_with(project(), Arc::new(MemLoaderIo::new()));
    host.open(Document::from_path(
        uri(SYNTAX_BOUNDARY),
        Path::new(SYNTAX_BOUNDARY),
        1,
        SYNTAX_SOURCE,
    ));
    host.open(Document::from_path(
        uri(RESTRICTION_BOUNDARY),
        Path::new(RESTRICTION_BOUNDARY),
        1,
        RESTRICTION_SOURCE,
    ));
    let snapshot = host.snapshot();

    let syntax_only = check(
        &snapshot,
        file_id(&snapshot, SYNTAX_BOUNDARY),
        CheckProfile::SyntaxOnly,
    );
    assert!(
        codes(&syntax_only).contains(&DiagnosticCode::SyntaxTypeExpected),
        "a syntax error is in SyntaxOnly: {:?}",
        codes(&syntax_only)
    );
    assert!(
        !codes(&syntax_only).contains(&DiagnosticCode::RestrictionExplicitAny),
        "and an ArkTS restriction is not"
    );

    let restriction_id = file_id(&snapshot, RESTRICTION_BOUNDARY);
    let semantic = check(&snapshot, restriction_id, CheckProfile::Semantic);
    assert!(
        !codes(&semantic).contains(&DiagnosticCode::RestrictionExplicitAny),
        "Semantic stops before the restriction stage: {:?}",
        codes(&semantic)
    );
    let full = check(&snapshot, restriction_id, CheckProfile::Full);
    assert!(
        codes(&full).contains(&DiagnosticCode::RestrictionExplicitAny),
        "Full reaches it: {:?}",
        codes(&full)
    );
}

// ------------------------------------------------- failure and recovery

/// Damaged input and 600-level nesting go through the `FileId` entry without
/// panicking, and return the same diagnostics on every call.
#[test]
fn damaged_and_deeply_nested_input_recover_deterministically() {
    let fixture = Fixture::closed();
    let snapshot = fixture.snapshot();
    for path in [DAMAGED, DEEP] {
        let id = file_id(&snapshot, path);
        let first = check(&snapshot, id, CheckProfile::Full);
        let second = check(&snapshot, id, CheckProfile::Full);
        assert!(!first.is_empty(), "{path} must report something");
        assert_eq!(first, second, "{path}: repeated calls must be identical");
    }

    // The deep fixture is a syntax-stage report, available at the cheapest
    // profile (the parser's recursion budget is what bounds it).
    let deep_id = file_id(&snapshot, DEEP);
    let deep_syntax = check(&snapshot, deep_id, CheckProfile::SyntaxOnly);
    assert!(
        codes(&deep_syntax).contains(&DiagnosticCode::SyntaxNestingTooDeep),
        "600 nested blocks must report 2008: {:?}",
        codes(&deep_syntax)
    );

    // Damaged input stays bounded: the unterminated string is reported, and
    // every diagnostic anchor stays inside the source.
    let damaged_id = file_id(&snapshot, DAMAGED);
    let damaged = check(&snapshot, damaged_id, CheckProfile::Full);
    assert!(
        codes(&damaged).contains(&DiagnosticCode::LexUnterminatedString),
        "{:?}",
        codes(&damaged)
    );
    let length = snapshot.text(damaged_id).expect("text").len() as u32;
    for diagnostic in &damaged {
        assert!(
            diagnostic.range.end() <= length.into(),
            "anchor outside the source: {diagnostic:?}"
        );
    }
}

// --------------------------------------------------------------- UTF-16

/// The `FileId` entry speaks byte ranges; the LSP projection converts them to
/// UTF-16 positions. On a CJK + emoji fixture the two differ, so this asserts
/// the conversion rather than the identity.
#[test]
fn the_lsp_projection_maps_byte_ranges_to_utf16_offsets() {
    let fixture = Fixture::open();
    let snapshot = fixture.snapshot();
    let id = fixture.id(&snapshot, UTF16);
    let document = snapshot.document_by_id(id).expect("open document");
    let diagnostics = check(&snapshot, id, CheckProfile::Full);

    let semantic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::TypeNotAssignable)
        .expect("TS 2322 on the annotated string");
    // `const 变量: number = 'text';`: the TS 2322 anchor is the declared name
    // `变量`, bytes 6..12 — six bytes, but two UTF-16 code units, so the
    // projected range is 6..8 and the conversion is not an identity.
    assert_eq!(semantic.range, TextRange::new(6u32.into(), 12u32.into()));
    let projected = to_lsp_diagnostic(document, semantic);
    assert_eq!(
        projected.range,
        lsp_types::Range {
            start: lsp_types::Position {
                line: 0,
                character: 6,
            },
            end: lsp_types::Position {
                line: 0,
                character: 8,
            },
        },
        "the byte range 6..12 is UTF-16 6..8"
    );

    let lexical = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::LexInvalidCharacter)
        .expect("the emoji is not an identifier");
    // Line 1 starts at byte 31; `let ` is four bytes, and the crab occupies
    // four bytes but two UTF-16 code units (`U+1F980`).
    assert_eq!(lexical.range, TextRange::new(35u32.into(), 39u32.into()));
    let projected = to_lsp_diagnostic(document, lexical);
    assert_eq!(
        projected.range,
        lsp_types::Range {
            start: lsp_types::Position {
                line: 1,
                character: 4,
            },
            end: lsp_types::Position {
                line: 1,
                character: 6,
            },
        },
        "the four-byte emoji is two UTF-16 code units"
    );

    // The adapter is that projection, nothing else: the published LSP
    // diagnostics are the entry's Full profile, range-converted.
    let (result_id, published) =
        arkts_lsp::features::diagnostics::document_diagnostics(&snapshot, &uri(UTF16), None);
    let expected: Vec<lsp_types::Diagnostic> = diagnostics
        .iter()
        .map(|diagnostic| to_lsp_diagnostic(document, diagnostic))
        .collect();
    assert!(
        result_id.is_some(),
        "a changed document carries a result id"
    );
    assert_eq!(published, expected, "the adapter is a pure projection");
}

// ---------------------------------------------------- determinism and IO

/// A preloaded snapshot answers every profile for every file with zero
/// provider reads, repeated calls are identical, and the provider log does not
/// grow.
#[test]
fn a_preloaded_snapshot_answers_without_io_and_deterministically() {
    let profiles = [
        CheckProfile::SyntaxOnly,
        CheckProfile::Semantic,
        CheckProfile::Full,
    ];

    let closed = Fixture::closed();
    let reads_after_load = closed.io.read_count();
    let snapshot = closed.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a load publishes everything the query needs"
    );
    for (path, _) in fixture_files() {
        let id = file_id(&snapshot, path);
        for profile in profiles {
            let first = check(&snapshot, id, profile);
            let second = check(&snapshot, id, profile);
            assert_eq!(first, second, "{path} at {profile:?} is not deterministic");
        }
    }
    assert_eq!(snapshot.provider_reads(), 0, "no query read the provider");
    assert_eq!(
        closed.io.read_count(),
        reads_after_load,
        "the provider log must not grow"
    );

    // The open path is the same: documents answer their own text.
    let open = Fixture::open();
    let reads_after_open = open.io.read_count();
    let snapshot = open.snapshot();
    for (path, _) in fixture_files() {
        let id = file_id(&snapshot, path);
        let first = check(&snapshot, id, CheckProfile::Full);
        assert_eq!(first, check(&snapshot, id, CheckProfile::Full), "{path}");
    }
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(open.io.read_count(), reads_after_open);
}

// --------------------------------------------------------- refusal

/// A `FileId` the snapshot's table does not hold yields an empty result — no
/// panic, no fabricated diagnostic, and no provider read.
#[test]
fn an_unknown_file_id_is_refused_without_io() {
    let fixture = Fixture::closed();
    let snapshot = fixture.snapshot();
    let reads_before = snapshot.provider_reads();

    // (a) A path that is not in the table has no FileId at all.
    assert!(snapshot.file_id(&uri(ABSENT)).is_none());
    assert!(snapshot.file_id_for_path(Path::new(ABSENT)).is_none());

    // (b) A FileId interned in this snapshot's table but holding no text: no
    //     document and no published input.
    let mut host = host_with(project(), Arc::new(MemLoaderIo::new()));
    let root = host
        .snapshot()
        .source_root_for_path(Path::new(ETS_ROOT))
        .expect("planned source root");
    let interned = host.set_file_source_root(&uri(ABSENT), root);
    let snapshot = host.snapshot();
    assert_eq!(snapshot.file_id(&uri(ABSENT)), Some(interned));
    assert!(snapshot.document_by_id(interned).is_none());
    assert!(snapshot.text(interned).is_none());
    assert!(snapshot.parse_config(interned).is_some(), "the path parses");
    for profile in [
        CheckProfile::SyntaxOnly,
        CheckProfile::Semantic,
        CheckProfile::Full,
    ] {
        assert_eq!(
            check(&snapshot, interned, profile),
            Vec::new(),
            "an interned file with no text has no diagnostics"
        );
    }

    // (c) A FileId from another snapshot's table: the id space is per
    //     snapshot, and this one interned far more files than the fixture did.
    let mut other = host_with(project(), Arc::new(MemLoaderIo::new()));
    let other_root = other
        .snapshot()
        .source_root_for_path(Path::new(ETS_ROOT))
        .expect("planned source root");
    let mut foreign = None;
    for index in 0..512 {
        foreign =
            Some(other.set_file_source_root(&uri(&format!("/r2/other/f{index}.ets")), other_root));
    }
    let foreign = foreign.expect("the last interned id");
    let foreign_snapshot = other.snapshot();
    assert_eq!(
        foreign_snapshot.file_id(&uri("/r2/other/f511.ets")),
        Some(foreign)
    );
    assert!(
        snapshot.uri(foreign).is_none(),
        "the fixture snapshot's table does not hold that id"
    );
    assert_eq!(
        check(&snapshot, foreign, CheckProfile::Full),
        Vec::new(),
        "an unknown FileId is refused, not aliased onto another file"
    );

    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "a refusal reads nothing"
    );
}
