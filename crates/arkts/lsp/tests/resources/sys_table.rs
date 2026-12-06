//! The SDK system-resource **table loader** end to end.
//!
//! The predecessor of this suite (`sys_raw`) proves the identity family, the
//! pure index and the four queries over *frozen inputs*. This suite proves the
//! seam that publishes those inputs: a real `SdkModel` declaration tree, a real
//! `LoaderIo`, the verified plan, and the host's one load-time publication.
//!
//! # What is pinned here
//!
//! * The success path reads the two verified trees, records the traceable
//!   source (file, relative path, SDK identity, API level, SHA-256, adapter and
//!   licence) and publishes declarations with exact name ranges — then hover,
//!   completion, definition and diagnostics all answer from that one frozen
//!   publication at **zero provider reads**.
//! * Every refusal (no SDK, missing file, unreadable file, digest mismatch,
//!   malformed table) and every budget (bytes, declarations, roots, tables) is
//!   a `Partial` with the reason attached to the published inputs, observable
//!   in completion's `isIncomplete`/`degraded` and hover's `degraded`, and
//!   never a missing-resource claim.
//! * A reload/SDK replacement withdraws the old table with the config that
//!   carried it: no stale candidate, definition or diagnostic survives.
//!
//! Everything is in memory through [`MemLoaderIo`], so the success and failure
//! paths leave no temporary project or process behind. The one real-installation
//! test is opt-in through `HAPX_DEVECO_ROOT` (unset is a skip, set-but-invalid
//! fails): it reads the user's DevEco installation read-only, proves the
//! recorded plan's digests, and drives the four protocol surfaces over a
//! temporary project that the tempdir removes on both paths.

#[path = "../support/configuration.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::DependencyVerdict;
use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::sys_table::load_sys_table;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::sha256_hex;
use arkts_lsp::features::resource;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::resources::sys_table::{
    SYS_TABLE_ADAPTER, SYS_TABLE_VERIFIED_IDE, SysTableEntry, SysTableLimits, SysTableLoad,
    SysTablePlan, SysTableTree,
};
use arkts_lsp::resources::{
    RCompletionOutcome, ResourceLimits, SysResourceKind, r_calls_in, r_completion, sys_hover,
};
use arkts_lsp::syntax::parse;
use arkts_lsp::text::{Document, TextPosition, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::{position_after, range_of_any};
use sha2::{Digest, Sha256};

const URI: &str = "file:///c/routing/entry/src/main/ets/pages/Index.ets";
const SDK_ROOT: &str = "/c/sdk/default";
const SDK_PACKAGE: &str = "/c/sdk/default/sdk-pkg.json";
const OH_TABLE: &str = "/c/sdk/default/openharmony/ets/build-tools/ets-loader/sysResource.js";
const HMS_TABLE: &str = "/c/sdk/default/hms/ets/sysResource.js";

/// The SDK metadata the model reads for `compileSdkLevel`: API 26, the level
/// the verified plan describes.
const SDK_PACKAGE_TEXT: &str = r#"{ "data": { "version": "26.0.0.105", "apiVersion": "26", "platformVersion": "26.0.0", "displayName": "Hermetic 26" } }"#;

/// A table in the verified build's shape: all six owned kinds, one unowned
/// `plural` block (ignored, not an error), an exact duplicate identity and a
/// non-ASCII name.
const OH_TABLE_TEXT: &str = r#"module.exports.sys = {
    color: {
        present_color: 125829120,
        shared_name: 125829121,
        shared_name: 125829122
    },
    float: {
        present_float: 125829200
    },
    font: {
        present_font: 125829300
    },
    string: {
        present_string: 125829400,
        café_名前: 125829401
    },
    symbol: {
        present_symbol: 125829500
    },
    media: {
        present_media: 125829600
    },
    plural: {
        ignored_plural: 125829700
    }
}
"#;

/// The HMS sibling tree: a second verified table, merged behind OpenHarmony.
const HMS_TABLE_TEXT: &str = r#"module.exports.sys = {
    string: {
        hms_app_name: 130023424
    },
    color: {
        hms_brand: 130023500
    }
}
"#;

fn digest(text: &str) -> String {
    let bytes: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let hex = sha256_hex(&bytes);
    assert_eq!(hex.len(), 64, "sha256_hex returns 64 hex chars: {hex:?}");
    hex
}

/// The plan a hermetic test drives the loader with: a recorded relative path
/// and the digest of the fixture's exact bytes. Production's
/// `SysTablePlan::verified()` is the same shape, and the loader runs the same
/// verification for both.
fn plan(oh: &str, hms: &str) -> SysTablePlan {
    SysTablePlan::new(vec![
        SysTableEntry::new(SysTableTree::OpenHarmony, digest(oh)),
        SysTableEntry::new(SysTableTree::Hms, digest(hms)),
    ])
}

fn plan_with(entries: &[(SysTableTree, &str)]) -> SysTablePlan {
    SysTablePlan::new(
        entries
            .iter()
            .map(|(tree, text)| SysTableEntry::new(*tree, digest(text)))
            .collect(),
    )
}

/// A hermetic project + SDK provider. The project half is the shared routing
/// fixture; the SDK half is written here so the table bytes are the test's.
fn io_with_sdk(oh: Option<&str>, hms: Option<&str>) -> Arc<MemLoaderIo> {
    let io = support::io();
    io.add_file(SDK_PACKAGE, SDK_PACKAGE_TEXT);
    // The declaration roots exist even when their table does not: "an installed
    // SDK that ships no table" is a different state from "no SDK at all".
    io.add_dir("/c/sdk/default/openharmony/ets")
        .add_dir("/c/sdk/default/hms/ets");
    if let Some(text) = oh {
        io.add_file(OH_TABLE, text);
    }
    if let Some(text) = hms {
        io.add_file(HMS_TABLE, text);
    }
    io
}

fn sdk(io: &MemLoaderIo) -> SdkModel {
    SdkModel::load(io, PathBuf::from(SDK_ROOT))
}

/// The whole production path: a real SDK model over a recording provider, the
/// host's one load, and the publication every query reads.
fn host(io: Arc<MemLoaderIo>, plan: SysTablePlan) -> AnalysisHost {
    let model = sdk(io.as_ref());
    let mut host = AnalysisHost::with_loader_io(support::project(), Arc::new(model), io)
        .with_sys_table_plan(plan);
    host.preload_project();
    host
}

fn open(host: &mut AnalysisHost, text: &str) {
    host.open_document(Document::from_lsp(URI, "ets", 1, text));
}

/// The line/character of a byte offset, in the protocol's UTF-16 units.
fn at(text: &str, byte: usize) -> lsp_types::Position {
    let before = &text[..byte];
    let line_start = before.rfind('\n').map(|index| index + 1).unwrap_or(0);
    let line = before.matches('\n').count() as u32;
    let character: usize = text[line_start..byte]
        .chars()
        .map(char::len_utf16)
        .sum::<usize>();
    lsp_types::Position {
        line,
        character: character as u32,
    }
}

fn caret_after(text: &str, needle: &str) -> lsp_types::Position {
    at(text, text.find(needle).expect("needle") + needle.len())
}

fn hover_value(host: &AnalysisHost, text: &str, needle: &str) -> Option<String> {
    let snapshot = host.snapshot();
    resource::resource_hover(&snapshot, URI, caret_after(text, needle)).map(|hover| {
        let lsp_types::HoverContents::Markup(markup) = hover.contents else {
            panic!("resource hover is markdown");
        };
        markup.value
    })
}

fn completion(host: &AnalysisHost, text: &str, needle: &str) -> lsp_types::CompletionList {
    let snapshot = host.snapshot();
    resource::resource_completion(&snapshot, URI, caret_after(text, needle)).expect("answers")
}

/// The owning query's outcome, which carries the `degraded` reasons the
/// protocol `CompletionList` does not (the LSP shape has only `isIncomplete`).
fn completion_outcome(host: &AnalysisHost, text: &str, needle: &str) -> RCompletionOutcome {
    let snapshot = host.snapshot();
    let calls = r_calls_in(&parse(text).green, TextPosition::new(0));
    let visibility = snapshot.resource_visibility(Some("entry"));
    let offset = TextPosition::new((text.find(needle).expect("needle") + needle.len()) as u32);
    r_completion(&visibility, &calls, offset, &ResourceLimits::default())
}

fn definitions(host: &AnalysisHost, text: &str, needle: &str) -> Vec<lsp_types::Location> {
    let snapshot = host.snapshot();
    resource::resource_definitions(&snapshot, URI, caret_after(text, needle))
}

fn diagnostics(host: &AnalysisHost) -> Vec<lsp_types::Diagnostic> {
    let snapshot = host.snapshot();
    resource::resource_diagnostics(&snapshot, URI).0
}

fn labels(list: &lsp_types::CompletionList) -> Vec<&str> {
    list.items.iter().map(|item| item.label.as_str()).collect()
}

fn outcome_labels(outcome: &RCompletionOutcome) -> Vec<&str> {
    outcome
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect()
}

/// The success path over both verified trees: every owned kind completes, hover
/// names the SDK/API and the declared value, definition lands on the exact name
/// token, the complete table may report an absent name, and no answer reads a
/// file.
#[test]
fn the_verified_sdk_table_publishes_and_answers_every_query() {
    let io = io_with_sdk(Some(OH_TABLE_TEXT), Some(HMS_TABLE_TEXT));
    let recording = Arc::clone(&io);
    let mut host = host(io, plan(OH_TABLE_TEXT, HMS_TABLE_TEXT));

    // The traceable source record: both tables, in tree precedence order.
    let sources = host.sys_table_sources();
    assert_eq!(sources.len(), 2, "{sources:?}");
    assert_eq!(sources[0].tree, SysTableTree::OpenHarmony);
    assert_eq!(sources[0].file, PathBuf::from(OH_TABLE));
    assert_eq!(sources[0].relative, "build-tools/ets-loader/sysResource.js");
    assert_eq!(sources[0].sdk, host.snapshot().sdk.identity());
    assert_eq!(sources[0].api, Some(26));
    assert_eq!(sources[0].sha256, digest(OH_TABLE_TEXT));
    assert_eq!(sources[0].adapter, SYS_TABLE_ADAPTER);
    assert_eq!(sources[0].verified_ide, SYS_TABLE_VERIFIED_IDE);
    assert!(sources[0].license.contains("not redistributed"));
    assert_eq!(sources[1].tree, SysTableTree::Hms);
    assert_eq!(sources[1].file, PathBuf::from(HMS_TABLE));
    assert_eq!(sources[1].relative, "sysResource.js");
    // The snapshot carries the same record the host reports.
    assert_eq!(
        host.snapshot().config().sys_table.sources.as_slice(),
        sources
    );

    let text = "const a = $r('sys.color.present_color');\n\
                const b = $r('sys.string.hms_app_name');\n\
                const c = $r('sys.color.absent_color');\n\
                const d = $r('sys.color.shared_name');\n\
                const e = $r('sys.float.present_float');\n\
                const f = $r('sys.font.present_font');\n\
                const g = $r('sys.string.present_string');\n\
                const h = $r('sys.symbol.present_symbol');\n\
                const i = $r('sys.media.present_media');\n";
    open(&mut host, text);
    recording.clear_log();

    // Hover: identity, declared value and the SDK/API provenance.
    let color = hover_value(&host, text, "present_color").expect("hover");
    assert!(color.contains("sys.color.present_color"), "{color}");
    assert!(color.contains("value: `125829120`"), "{color}");
    assert!(color.contains("provided by"), "{color}");
    assert!(color.contains("(API 26)"), "{color}");
    let hms = hover_value(&host, text, "hms_app_name").expect("hover");
    assert!(hms.contains("provided by"), "{hms}");
    assert!(hms.contains("(API 26)"), "{hms}");

    // Definition: the SDK table file and the exact name token.
    let color_locations = definitions(&host, text, "present_color");
    assert_eq!(color_locations.len(), 1, "{color_locations:?}");
    assert_eq!(
        color_locations[0]
            .uri
            .as_str()
            .rsplit('/')
            .next()
            .expect("file"),
        "sysResource.js"
    );
    assert!(
        color_locations[0].uri.as_str().contains("/openharmony/"),
        "{}",
        color_locations[0].uri.as_str()
    );
    assert_eq!(
        color_locations[0].range,
        range_of_any(OH_TABLE_TEXT, "present_color", 0),
        "the range selects the declaration's name, not the file start"
    );
    let hms_locations = definitions(&host, text, "hms_app_name");
    assert_eq!(hms_locations.len(), 1);
    assert!(
        hms_locations[0].uri.as_str().contains("/hms/"),
        "{}",
        hms_locations[0].uri.as_str()
    );
    assert_eq!(
        hms_locations[0].range,
        range_of_any(HMS_TABLE_TEXT, "hms_app_name", 0)
    );

    // The same full spelling answers consistently: completion offers exactly
    // the name hover described and definition located.
    let exact = completion(&host, text, "sys.color.present_color");
    assert_eq!(labels(&exact), ["present_color"]);

    // A duplicated identity keeps both declaration variants.
    assert_eq!(definitions(&host, text, "shared_name").len(), 2);

    // Completion: every owned kind, and the names under each.
    let kinds = completion_outcome(&host, "const a = $r('sys.", "sys.");
    let kind_labels = outcome_labels(&kinds);
    for kind in SysResourceKind::ALL {
        assert!(
            kind_labels.contains(&kind.name()),
            "kind {} missing from {kind_labels:?}",
            kind.name()
        );
    }
    assert!(
        !kind_labels.contains(&"plural"),
        "unowned kinds are not offered"
    );

    let expected_names: &[(&str, &str)] = &[
        ("sys.color.present_", "present_color"),
        ("sys.float.present_", "present_float"),
        ("sys.font.present_", "present_font"),
        ("sys.string.present_", "present_string"),
        ("sys.symbol.present_", "present_symbol"),
        ("sys.media.present_", "present_media"),
    ];
    for (prefix, name) in expected_names {
        let list = completion(&host, text, prefix);
        assert!(
            labels(&list).contains(name),
            "{name} missing from {:?}",
            labels(&list)
        );
        assert!(!list.is_incomplete, "{name}: a complete table is complete");
    }

    // Diagnostics: a complete table may claim one absent name, never the
    // unowned block and never the two that exist.
    let found = diagnostics(&host);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0].code,
        Some(lsp_types::NumberOrString::String(
            "resource-missing".to_string()
        ))
    );
    assert!(found[0].message.contains("sys.color.absent_color"));

    let snapshot = host.snapshot();
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(recording.read_count(), 0, "every query is provider-free");
}

/// Non-ASCII names keep exact byte ranges through both the parser and the LSP
/// projection; UTF-16 caret and range arithmetic must agree.
#[test]
fn non_ascii_names_project_exact_ranges() {
    let io = io_with_sdk(Some(OH_TABLE_TEXT), None);
    let mut host = host(io, plan_with(&[(SysTableTree::OpenHarmony, OH_TABLE_TEXT)]));
    let text = "const x = $r('sys.string.café_名前');\n";
    open(&mut host, text);

    let hover = hover_value(&host, text, "café_名前").expect("hover");
    assert!(hover.contains("sys.string.café_名前"), "{hover}");
    let locations = definitions(&host, text, "café_名前");
    assert_eq!(locations.len(), 1, "{locations:?}");
    assert_eq!(
        locations[0].range,
        range_of_any(OH_TABLE_TEXT, "café_名前", 0),
        "the UTF-16 end accounts for the two code units of 前"
    );
    let list = completion(&host, text, "sys.string.café_");
    assert!(labels(&list).contains(&"café_名前"), "{:?}", labels(&list));
    assert!(diagnostics(&host).is_empty());
}

/// A name whose spelling contains an astral character (a UTF-16 surrogate
/// pair) keeps its exact range through the loader, the index and the protocol
/// projection: the LSP range end must account for *two* UTF-16 code units for
/// the one character.
#[test]
fn emoji_names_project_utf16_surrogate_ranges() {
    const TABLE: &str = "module.exports.sys = {\n    symbol: {\n        🚀_icon: 9001\n    }\n}\n";
    let io = io_with_sdk(Some(TABLE), None);
    let mut host = host(io, plan_with(&[(SysTableTree::OpenHarmony, TABLE)]));
    let text = "const x = $r('sys.symbol.🚀_icon');\n";
    open(&mut host, text);

    let hover = hover_value(&host, text, "🚀_icon").expect("hover");
    assert!(hover.contains("sys.symbol.🚀_icon"), "{hover}");
    assert!(hover.contains("value: `9001`"), "{hover}");
    let locations = definitions(&host, text, "🚀_icon");
    assert_eq!(locations.len(), 1, "{locations:?}");
    assert_eq!(
        locations[0].range,
        range_of_any(TABLE, "🚀_icon", 0),
        "🚀 is one character but two UTF-16 code units"
    );
    let list = completion(&host, text, "sys.symbol.🚀_");
    assert!(labels(&list).contains(&"🚀_icon"), "{:?}", labels(&list));
    assert!(diagnostics(&host).is_empty());
}

/// The loader probes only the plan's exact relative paths: a structurally
/// valid table at a name-shaped path the plan does not name is never read, so
/// "the file exists somewhere in the installation" is not evidence.
#[test]
fn the_loader_never_searches_the_installation_tree_by_file_name() {
    let unplanned = "/c/sdk/default/openharmony/ets/sysResource.js";
    let io = io_with_sdk(None, None);
    io.add_file(unplanned, OH_TABLE_TEXT);
    let load = load_table(
        &io,
        &plan_with(&[(SysTableTree::OpenHarmony, OH_TABLE_TEXT)]),
        &SysTableLimits::default(),
    );
    assert!(load.sources.is_empty());
    assert!(
        io.text_reads()
            .iter()
            .all(|path| path != &PathBuf::from(unplanned)),
        "the unplanned file was read: {:?}",
        io.text_reads()
    );
    let inputs = load.inputs.expect("the attempted surface is published");
    assert!(
        inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("ships no table")),
        "{:?}",
        inputs.degraded
    );
}

/// The legacy single-tree layout: an SDK root passed in directly has no
/// `openharmony/`-named parent above its `ets` root, so the OpenHarmony entry
/// falls back to every scanned root (the old single-root contract) and still
/// finds its table. A plan entry whose tree the layout does not have at all is
/// skipped, and if every entry is skipped the load is the honest `Missing`.
#[test]
fn a_legacy_single_tree_layout_is_probed_at_its_only_root() {
    const ROOT: &str = "/c/tools";
    const TABLE: &str = "/c/tools/ets/build-tools/ets-loader/sysResource.js";

    let io = support::io();
    io.add_file("/c/tools/sdk-pkg.json", SDK_PACKAGE_TEXT);
    io.add_dir("/c/tools/ets");
    io.add_file(TABLE, OH_TABLE_TEXT);
    let model = SdkModel::load(io.as_ref(), PathBuf::from(ROOT));

    let load = load_sys_table(
        &model,
        io.as_ref(),
        &plan_with(&[(SysTableTree::OpenHarmony, OH_TABLE_TEXT)]),
        &SysTableLimits::default(),
    );
    assert_eq!(load.sources.len(), 1, "{:?}", load.warnings);
    assert_eq!(load.sources[0].file, PathBuf::from(TABLE));
    assert!(
        load.inputs
            .expect("the verified table is published")
            .degraded
            .is_empty()
    );

    // The HMS entry names a tree this layout does not have: not applicable, so
    // nothing was attempted and nothing is refused.
    let load = load_sys_table(
        &model,
        io.as_ref(),
        &plan_with(&[(SysTableTree::Hms, OH_TABLE_TEXT)]),
        &SysTableLimits::default(),
    );
    assert!(load.inputs.is_none());
    assert!(load.warnings.is_empty(), "{:?}", load.warnings);
}

/// A resource-surface refresh republishes the frozen table instead of reading
/// the SDK again: one load per publication.
#[test]
fn a_resource_refresh_republishes_without_rereading_the_sdk() {
    let io = io_with_sdk(Some(OH_TABLE_TEXT), Some(HMS_TABLE_TEXT));
    let recording = Arc::clone(&io);
    let mut host = host(io, plan(OH_TABLE_TEXT, HMS_TABLE_TEXT));
    let table_reads: Vec<PathBuf> = recording
        .text_reads()
        .into_iter()
        .filter(|path| path.ends_with("sysResource.js"))
        .collect();
    assert_eq!(
        table_reads.len(),
        2,
        "one load reads each verified tree exactly once: {table_reads:?}"
    );
    let source_hash = host.sys_table_sources()[0].sha256.clone();
    recording.clear_log();

    // A watcher batch over a resource document rebuilds the resource surface
    // (index + dependency edges) from published inputs. The SDK table is a
    // load-time fact, so the rebuild must not read it again.
    let report = host.apply_watched_changes(&[WatchedChange::new(
        support::ELEMENT,
        WatchedChangeKind::Changed,
    )]);
    assert!(report.paths >= 1);
    assert!(
        recording
            .text_reads()
            .iter()
            .all(|path| !path.ends_with("sysResource.js")),
        "the watcher refresh reread the SDK table: {:?}",
        recording.text_reads()
    );
    assert_eq!(host.sys_table_sources()[0].sha256, source_hash);

    let page = "const a = $r('sys.color.present_color');\n";
    open(&mut host, page);
    assert!(hover_value(&host, page, "present_color").is_some());
    assert_eq!(definitions(&host, page, "present_color").len(), 1);
}

/// The degradation matrix at the loader: an SDK with *some* trouble is a
/// `Partial` whose reasons travel with the inputs; only "no SDK at all" is the
/// `Missing` state that owns no reasons.
#[test]
fn loader_refusals_and_budgets_are_partial_with_reasons() {
    // No SDK: the honest Missing state, with no warning line at all.
    let empty_io = MemLoaderIo::new();
    let missing_sdk = load_sys_table(
        &SdkModel::empty(),
        &empty_io,
        &SysTablePlan::verified(),
        &SysTableLimits::default(),
    );
    assert!(missing_sdk.inputs.is_none());
    assert!(missing_sdk.sources.is_empty());
    assert!(missing_sdk.warnings.is_empty());

    // The SDK exists but ships no table: attempted, refused, Partial.
    let no_tables = io_with_sdk(None, None);
    let load = load_table(
        &no_tables,
        &plan(OH_TABLE_TEXT, HMS_TABLE_TEXT),
        &SysTableLimits::default(),
    );
    let inputs = load.inputs.expect("an attempted surface is published");
    assert!(inputs.declarations.is_empty());
    assert!(
        inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("ships no table")),
        "{:?}",
        inputs.degraded
    );

    // A digest mismatch refuses the bytes and says what was expected.
    let mismatched_plan = SysTablePlan::new(vec![SysTableEntry::new(
        SysTableTree::OpenHarmony,
        digest("not the table"),
    )]);
    let load = load_table(
        &io_with_sdk(Some(OH_TABLE_TEXT), None),
        &mismatched_plan,
        &SysTableLimits::default(),
    );
    assert!(load.sources.is_empty());
    let inputs = load.inputs.expect("refused bytes still publish reasons");
    assert!(
        inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("SHA-256")),
        "{:?}",
        inputs.degraded
    );

    // A structurally malformed table whose digest does match is refused by the
    // parser, never partially published.
    let malformed = "module.exports.sys = {\n    color: {\n        bad: \"string\"\n    }\n}\n";
    let load = load_table(
        &io_with_sdk(Some(malformed), None),
        &plan_with(&[(SysTableTree::OpenHarmony, malformed)]),
        &SysTableLimits::default(),
    );
    assert!(load.sources.is_empty());
    assert!(
        load.inputs
            .expect("published")
            .degraded
            .iter()
            .any(|reason| reason.contains("was not published")),
    );

    // An unreadable file is a refusal with the provider's reason.
    let unreadable = io_with_sdk(Some(OH_TABLE_TEXT), None);
    unreadable.fail(OH_TABLE, "permission denied");
    let load = load_table(
        &unreadable,
        &plan_with(&[(SysTableTree::OpenHarmony, OH_TABLE_TEXT)]),
        &SysTableLimits::default(),
    );
    assert!(load.sources.is_empty());
    assert!(
        load.inputs
            .expect("published")
            .degraded
            .iter()
            .any(|reason| reason.contains("permission denied")),
    );

    // An empty verified table publishes nothing and says so (a complete empty
    // table would otherwise claim every sys name absent).
    let empty = "module.exports.sys = {\n}\n";
    let load = load_table(
        &io_with_sdk(Some(empty), None),
        &plan_with(&[(SysTableTree::OpenHarmony, empty)]),
        &SysTableLimits::default(),
    );
    assert_eq!(load.sources.len(), 1);
    let inputs = load.inputs.expect("published");
    assert!(inputs.declarations.is_empty());
    assert!(
        inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("no verified system-resource declaration"))
    );

    // Byte budget: refused before the parser sees the bytes.
    let io = io_with_sdk(Some(OH_TABLE_TEXT), None);
    let load = load_table(
        &io,
        &plan_with(&[(SysTableTree::OpenHarmony, OH_TABLE_TEXT)]),
        &SysTableLimits {
            max_file_bytes: 64,
            ..SysTableLimits::default()
        },
    );
    assert!(load.sources.is_empty());
    assert!(
        load.inputs
            .expect("published")
            .degraded
            .iter()
            .any(|reason| reason.contains("over the 64-byte table budget")),
    );

    // Declaration budget: the surface is short, and the reason says which
    // budget stopped it.
    let io = io_with_sdk(Some(OH_TABLE_TEXT), None);
    let load = load_table(
        &io,
        &plan_with(&[(SysTableTree::OpenHarmony, OH_TABLE_TEXT)]),
        &SysTableLimits {
            max_declarations: 2,
            ..SysTableLimits::default()
        },
    );
    let inputs = load.inputs.expect("published");
    assert_eq!(inputs.declarations.len(), 2);
    assert!(
        inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("declaration budget")),
        "{:?}",
        inputs.degraded
    );

    // Root budget: the HMS tree is outside the scan and the shortfall is named.
    let io = io_with_sdk(Some(OH_TABLE_TEXT), Some(HMS_TABLE_TEXT));
    let load = load_table(
        &io,
        &plan(OH_TABLE_TEXT, HMS_TABLE_TEXT),
        &SysTableLimits {
            max_roots: 1,
            ..SysTableLimits::default()
        },
    );
    let inputs = load.inputs.expect("published");
    assert!(
        inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("declaration-root budget")),
        "{:?}",
        inputs.degraded
    );
    // The HMS entry is not asked at all: its tree is outside the scanned roots,
    // and "the tree was never scanned" is the root-budget reason, not a claim
    // that the SDK ships no such table.
    assert!(
        !inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("ships no table")),
        "{:?}",
        inputs.degraded
    );

    // Table budget: the second table is never read.
    let io = io_with_sdk(Some(OH_TABLE_TEXT), Some(HMS_TABLE_TEXT));
    let load = load_table(
        &io,
        &plan(OH_TABLE_TEXT, HMS_TABLE_TEXT),
        &SysTableLimits {
            max_tables: 1,
            ..SysTableLimits::default()
        },
    );
    assert_eq!(load.sources.len(), 1);
    let inputs = load.inputs.expect("published");
    assert!(
        inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("table budget")),
        "{:?}",
        inputs.degraded
    );
}

/// An SDK that ships only the OpenHarmony tree is not a short table: the plan's
/// HMS entry has no declaration root, so it is not applicable rather than
/// refused, and the complete OpenHarmony table keeps the right to diagnose an
/// absent name. A model with no table tree at all stays `Missing` instead.
#[test]
fn an_openharmony_only_sdk_publishes_a_complete_surface() {
    let io = support::io();
    io.add_file(SDK_PACKAGE, SDK_PACKAGE_TEXT);
    io.add_dir("/c/sdk/default/openharmony/ets");
    io.add_file(OH_TABLE, OH_TABLE_TEXT);
    let load = load_table(
        &io,
        &plan(OH_TABLE_TEXT, HMS_TABLE_TEXT),
        &SysTableLimits::default(),
    );
    assert_eq!(load.sources.len(), 1, "{:?}", load.warnings);
    assert_eq!(load.sources[0].tree, SysTableTree::OpenHarmony);
    let inputs = load.inputs.expect("published");
    assert!(inputs.degraded.is_empty(), "{:?}", inputs.degraded);

    let mut host = host(Arc::clone(&io), plan(OH_TABLE_TEXT, HMS_TABLE_TEXT));
    let text = "const a = $r('sys.color.absent_color');\n";
    open(&mut host, text);
    let found = diagnostics(&host);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].message.contains("sys.color.absent_color"));

    // No declaration tree at all: nothing was attempted, so no reasons and no
    // published surface (the honest `Missing` a machine without an SDK has).
    let bare = support::io();
    bare.add_file(SDK_PACKAGE, SDK_PACKAGE_TEXT);
    let load = load_table(
        &bare,
        &plan(OH_TABLE_TEXT, HMS_TABLE_TEXT),
        &SysTableLimits::default(),
    );
    assert!(load.inputs.is_none());
    assert!(load.warnings.is_empty(), "{:?}", load.warnings);
}

/// A refused table is observable at the protocol: hover keeps describing the
/// spelling but carries the refusal, completion is incomplete *with the same
/// reason*, definition is empty, and no absent name is diagnosed.
#[test]
fn a_refused_table_degrades_every_surface_without_claiming_absence() {
    let io = io_with_sdk(Some(OH_TABLE_TEXT), None);
    let mismatched = SysTablePlan::new(vec![SysTableEntry::new(
        SysTableTree::OpenHarmony,
        digest("different bytes"),
    )]);
    let mut host = host(io, mismatched);
    assert!(host.sys_table_sources().is_empty());
    assert!(
        host.config_warnings()
            .iter()
            .any(|warning| warning.contains("SHA-256")),
        "the load's refusal is recorded for the log: {:?}",
        host.config_warnings()
    );
    let text =
        "const a = $r('sys.color.present_color');\nconst b = $r('sys.color.absent_color');\n";
    open(&mut host, text);

    let hover = hover_value(&host, text, "present_color").expect("hover still answers");
    assert!(hover.contains("sys.color.present_color"), "{hover}");
    assert!(hover.contains("not found"), "{hover}");
    let snapshot = host.snapshot();
    let sys = snapshot.config().resources.sys();
    let sys_hover_reasons = sys.completeness().reasons();
    assert!(
        sys_hover_reasons
            .iter()
            .any(|reason| reason.contains("SHA-256")),
        "{sys_hover_reasons:?}"
    );
    // The owning query exposes the same reasons on its own hover outcome.
    let calls = r_calls_in(&parse(text).green, TextPosition::new(0));
    let visibility = snapshot.resource_visibility(Some("entry"));
    let offset = TextPosition::new((text.find("present_color").expect("needle") + 13) as u32);
    let hover = sys_hover(&visibility, &calls, offset).expect("the query answers");
    assert!(
        hover
            .degraded
            .iter()
            .any(|reason| reason.contains("SHA-256")),
        "hover's degraded carries the refusal: {:?}",
        hover.degraded
    );

    let list = completion(&host, text, "const a = $r('sys.color.");
    assert!(list.items.is_empty(), "{:?}", labels(&list));
    assert!(list.is_incomplete);
    let outcome = completion_outcome(&host, text, "const a = $r('sys.color.");
    assert!(outcome.items.is_empty());
    assert!(outcome.is_incomplete);
    assert!(
        outcome
            .degraded
            .iter()
            .any(|reason| reason.contains("SHA-256")),
        "the completion carries the refusal reason: {:?}",
        outcome.degraded
    );
    assert!(definitions(&host, text, "present_color").is_empty());
    assert!(
        diagnostics(&host).is_empty(),
        "a partial table must never claim a name is absent"
    );
}

/// No SDK is the `Missing` state: all four queries keep the degradation.
#[test]
fn no_sdk_keeps_the_missing_degradation() {
    let io = support::io();
    let mut host =
        AnalysisHost::with_loader_io(support::project(), Arc::new(SdkModel::empty()), io);
    host.preload_project();
    let text = "const a = $r('sys.color.anything');\n";
    open(&mut host, text);

    let hover = hover_value(&host, text, "anything").expect("hover describes the spelling");
    assert!(hover.contains("sys.color.anything"), "{hover}");
    assert!(hover.contains("not found"), "{hover}");
    let list = completion(&host, text, "const a = $r('sys.color.");
    assert!(list.items.is_empty());
    assert!(list.is_incomplete);
    let outcome = completion_outcome(&host, text, "const a = $r('sys.color.");
    assert!(
        outcome
            .degraded
            .iter()
            .any(|reason| reason.contains("system-resource surface: missing")),
        "{:?}",
        outcome.degraded
    );
    assert!(definitions(&host, text, "anything").is_empty());
    assert!(diagnostics(&host).is_empty());
}

/// An unchanged reload is a no-op, but an out-of-band table change with equal
/// project and SDK models is not: the configuration surface is snapshot-visible,
/// so the host moves the revision with it. That revision move is what the
/// protocol's diagnostic-refresh funnel keys on; without it the client would
/// keep a stale report even though the answer is already refused (
/// review).
#[test]
fn an_out_of_band_table_change_moves_the_revision() {
    const TABLE_A: &str =
        "module.exports.sys = {\n    color: {\n        verified_name: 1\n    }\n}\n";
    const TABLE_B: &str = "module.exports.sys = {\n    color: {\n        other_name: 2\n    }\n}\n";

    let io = io_with_sdk(Some(TABLE_A), None);
    let mut host = host(
        io.clone(),
        plan_with(&[(SysTableTree::OpenHarmony, TABLE_A)]),
    );
    open(&mut host, "const a = $r('sys.color.verified_name');\n");
    let snapshot = host.snapshot();
    let page = snapshot
        .file_id_for_path(Path::new(support::PAGE))
        .expect("the fixture page is published");
    assert!(
        snapshot.parse_id(page).is_some(),
        "the answer records its read"
    );
    assert_eq!(snapshot.dependencies_are_fresh(), DependencyVerdict::Fresh);
    let revision = host.revision();
    assert_eq!(host.sys_table_sources().len(), 1);

    // The same inputs, re-read: nothing moved, so nothing invalidates.
    host.reload_project(support::project(), Arc::new(sdk(io.as_ref())))
        .expect("the reload publishes");
    assert_eq!(
        host.revision(),
        revision,
        "an unchanged reload moves no revision"
    );

    // The table bytes move out of band. Project and SDK models are still
    // equal; only the loader-side read differs, and that difference has to
    // move the revision the refresh funnel observes.
    io.set_text(OH_TABLE, TABLE_B);
    host.reload_project(support::project(), Arc::new(sdk(io.as_ref())))
        .expect("the reload publishes");
    assert_ne!(
        host.revision(),
        revision,
        "the configuration change moves the revision"
    );
    assert!(
        host.sys_table_sources().is_empty(),
        "the unverified table is withdrawn"
    );
    assert_eq!(
        snapshot.dependencies_are_fresh(),
        DependencyVerdict::Stale {
            reason: "a configuration, project or SDK input moved"
        },
        "the finished answer is refused and would be refreshed by the revision move"
    );
}

/// A reload/SDK replacement withdraws the table together with the config that
/// carried it, and re-publishes it when the bytes are verified again: no stale
/// candidate, definition or diagnostic survives a refused replacement.
#[test]
fn reload_and_set_sdk_withdraw_the_old_table() {
    const TABLE_A: &str =
        "module.exports.sys = {\n    color: {\n        verified_name: 1\n    }\n}\n";
    const TABLE_B: &str = "module.exports.sys = {\n    color: {\n        other_name: 2\n    }\n}\n";

    let io = io_with_sdk(Some(TABLE_A), None);
    let mut host = host(
        io.clone(),
        plan_with(&[(SysTableTree::OpenHarmony, TABLE_A)]),
    );
    let page = "const a = $r('sys.color.verified_name');\n";
    open(&mut host, page);
    assert_eq!(host.sys_table_sources().len(), 1);
    assert!(hover_value(&host, page, "verified_name").is_some());
    assert_eq!(definitions(&host, page, "verified_name").len(), 1);

    // Bytes that are not the recorded digest are refused: the old declaration
    // must not survive, and the refusal travels with the new config.
    io.set_text(OH_TABLE, TABLE_B);
    host.reload_project(support::project(), Arc::new(sdk(io.as_ref())))
        .expect("the reload publishes");
    assert!(
        host.sys_table_sources().is_empty(),
        "the refused table is withdrawn"
    );
    let snapshot = host.snapshot();
    let inputs = snapshot
        .config()
        .sys_table
        .inputs
        .as_ref()
        .expect("an attempted surface publishes its reasons");
    assert!(inputs.declarations.is_empty());
    assert!(
        inputs
            .degraded
            .iter()
            .any(|reason| reason.contains("SHA-256")),
        "{:?}",
        inputs.degraded
    );
    let list = completion(&host, page, "const a = $r('sys.color.");
    assert!(list.items.is_empty(), "{:?}", labels(&list));
    assert!(definitions(&host, page, "verified_name").is_empty());
    assert!(
        diagnostics(&host).is_empty(),
        "a refused table claims no absence"
    );

    // Restoring the verified bytes re-publishes the same table on the next
    // load; the source record and the queries come back together.
    io.set_text(OH_TABLE, TABLE_A);
    host.reload_project(support::project(), Arc::new(sdk(io.as_ref())))
        .expect("the reload publishes");
    assert_eq!(host.sys_table_sources().len(), 1);
    assert_eq!(host.sys_table_sources()[0].sha256, digest(TABLE_A));
    let outcome = completion_outcome(&host, "const a = $r('sys.color.", "sys.color.");
    assert_eq!(outcome_labels(&outcome), ["verified_name"]);
    assert_eq!(definitions(&host, page, "verified_name").len(), 1);
    assert!(diagnostics(&host).is_empty());

    // Replacing the SDK model treats the old table as withdrawn from the next
    // publication onward: the snapshot still serving the previous generation
    // keeps its answer, and the load that follows publishes the honest Missing
    // state with no source record.
    host.set_sdk(Arc::new(SdkModel::empty()))
        .expect("the SDK generation publishes");
    assert_eq!(
        host.sys_table_sources().len(),
        1,
        "the published generation still answers while the replacement loads"
    );
    host.preload_project();
    assert!(host.sys_table_sources().is_empty());
    assert!(diagnostics(&host).is_empty());
}

/// The real-installation oracle: opt-in through `HAPX_DEVECO_ROOT`, read-only.
///
/// It verifies the recorded plan's digests against the installation the caller
/// names, prints the IDE version/shape and every published source, and proves
/// the real tables parse into every kind the build declares. It then drives the
/// protocol surfaces over the *same* published table: a temporary project whose
/// page references a real declaration is preloaded through `FsLoaderIo`, and
/// hover, completion, definition and the complete-table diagnostic all answer
/// from it at zero query-time reads. Unset is a skip; set-but-invalid fails.
#[test]
fn oracle_real_deveco_sys_table_publishes_and_answers() {
    use arkts_lsp::base_db::FsLoaderIo;
    use arkts_lsp_test_support::deveco;

    let Some(root) = deveco::opt_in_root_or_skip("the real SDK system-resource table") else {
        return;
    };
    let version = root.version().expect("a derivable DevEco version");
    let platform = root
        .platform_dir()
        .expect("a platform directory holding sdk-pkg.json");
    let model = SdkModel::new(platform.clone());
    let load = load_sys_table(
        &model,
        &FsLoaderIo,
        &SysTablePlan::verified(),
        &SysTableLimits::default(),
    );
    let inputs = load.inputs.as_ref().unwrap_or_else(|| {
        panic!(
            "the real installation publishes no table: {:?}",
            load.warnings
        )
    });
    println!(
        "oracle: IDE {} ({}), sources {}",
        version.value,
        root.shape().name(),
        load.sources.len()
    );
    for source in &load.sources {
        println!(
            "oracle source: tree={} relative={} file={} api={:?} sha256={} adapter={}",
            source.tree.name(),
            source.relative,
            source.file.display(),
            source.api,
            source.sha256,
            source.adapter
        );
    }
    // The recorded build's OpenHarmony table declares five of the six owned
    // kinds; `font` is a supported identity this SDK never declares. The oracle
    // records the real counts instead of pretending the family is uniform.
    for kind in SysResourceKind::ALL {
        let count = inputs
            .declarations
            .iter()
            .filter(|declaration| declaration.id.kind == *kind)
            .count();
        println!("oracle kind {}: {count} declarations", kind.name());
    }
    for kind in [
        SysResourceKind::Color,
        SysResourceKind::Float,
        SysResourceKind::String,
        SysResourceKind::Symbol,
        SysResourceKind::Media,
    ] {
        let count = inputs
            .declarations
            .iter()
            .filter(|declaration| declaration.id.kind == kind)
            .count();
        assert!(count > 0, "the verified table declares no {}", kind.name());
    }
    assert_eq!(load.sources.len(), 2, "{:?}", load.warnings);
    let verified = SysTablePlan::verified();
    assert_eq!(
        load.sources[0].sha256.as_str(),
        verified.entries()[0].expected_sha256.as_str()
    );
    assert_eq!(
        load.sources[1].sha256.as_str(),
        verified.entries()[1].expected_sha256.as_str()
    );
    assert!(!inputs.provenance.sdk.is_empty());
    assert_eq!(inputs.provenance.api, Some(26));
    println!("oracle provenance: {}", inputs.provenance.display());
    assert!(
        inputs.degraded.is_empty(),
        "the verified installation is complete: {:?}",
        inputs.degraded
    );

    // --- the protocol surfaces over the same real table -------------------
    //
    // A temporary project (removed with the tempdir on both paths) references a
    // name each verified tree declares plus one they do not. The host reads the
    // SDK through `FsLoaderIo`, so this is the production publication path over
    // the real bytes: every answer below comes from the table the loader just
    // verified, and no query reads the installation again.
    let temp = tempfile::tempdir().expect("a tempdir");
    let project_root = temp.path().join("project");
    write_sys_project(&project_root);
    let project = Arc::new(
        ProjectModel::discover_with_error(&project_root).expect("the temporary project discovers"),
    );
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform.clone())));
    let preload = host.preload_project();
    assert!(
        preload.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        preload.report.failures
    );
    let page = project_root.join("entry/src/main/ets/pages/Index.ets");
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, SYS_PAGE));
    let snapshot = host.snapshot();

    let published = snapshot
        .config()
        .resources
        .sys()
        .provenance()
        .expect("the real table is published")
        .clone();
    println!("oracle protocol provenance: {}", published.display());

    // Hover: identity, declared value and the SDK/API provenance.
    let caret = position_after(SYS_PAGE, "ohos_id_color_foreground", 0);
    let hover = resource::resource_hover(&snapshot, page_uri.as_str(), caret)
        .expect("the real table answers the hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("resource hover is markdown");
    };
    assert!(
        markup.value.contains("sys.color.ohos_id_color_foreground"),
        "{:?}",
        markup.value
    );
    assert!(
        markup.value.contains("value: `125829120`"),
        "{:?}",
        markup.value
    );
    assert!(
        markup.value.contains(&published.display()),
        "hover names the SDK identity and API level: {:?}",
        markup.value
    );

    // Definition: the real OpenHarmony table file and the exact name token.
    let locations = resource::resource_definitions(&snapshot, page_uri.as_str(), caret);
    assert_eq!(locations.len(), 1, "{locations:?}");
    let file = uri_to_path(locations[0].uri.as_str()).expect("the definition URI decodes");
    assert!(
        file.starts_with(&platform),
        "the definition stays inside the opted-in SDK: {}",
        file.display()
    );
    assert_eq!(
        file, load.sources[0].file,
        "the definition is the table the plan verified"
    );
    assert_eq!(
        locations[0].range,
        range_of_any(&load.sources[0].text, "ohos_id_color_foreground", 0),
        "the range selects the declaration's name inside the real table"
    );

    // Completion: the same spelling, from the same published table.
    let list = resource::resource_completion(&snapshot, page_uri.as_str(), caret)
        .expect("the real table answers completion");
    assert!(!list.is_incomplete, "a complete table is not incomplete");
    assert!(
        list.items
            .iter()
            .any(|item| item.label == "ohos_id_color_foreground"),
        "completion offers the name hover described and definition located: {:?}",
        list.items
            .iter()
            .map(|item| &item.label)
            .collect::<Vec<_>>()
    );

    // Diagnostics: the complete real table may claim the absent name and only
    // that name; the two declared spellings stay silent.
    let (diagnostics, _) = resource::resource_diagnostics(&snapshot, page_uri.as_str());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        diagnostics[0]
            .message
            .contains("sys.color.hapx_absent_probe"),
        "{diagnostics:?}"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "every protocol answer comes from the frozen publication"
    );
}

/// The real-oracle page: one OpenHarmony name, one HMS name and one the
/// verified SDK does not declare, so the complete table's diagnostic path is
/// exercised against real bytes too.
const SYS_PAGE: &str = "\
const a = $r('sys.color.ohos_id_color_foreground');
const b = $r('sys.string.ohos_app_name');
const c = $r('sys.color.hapx_absent_probe');
";

/// Write the temporary project the oracle's protocol half queries: the
/// bootstrap manifests and one element resource, the same shape the hermetic
/// fixtures use. The SDK is passed in read only; `tempfile::tempdir` removes
/// the project on both the success and the failure path.
fn write_sys_project(root: &std::path::Path) {
    let pages = root.join("entry/src/main/ets/pages");
    std::fs::create_dir_all(&pages).expect("source root");
    std::fs::create_dir_all(root.join("entry/src/main/resources/base/element"))
        .expect("resource root");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n",
    )
    .expect("module manifest");
    std::fs::write(
        root.join("entry/src/main/resources/base/element/string.json"),
        "{\n  \"string\": [\n    { \"name\": \"app_name\", \"value\": \"Real oracle\" }\n  ]\n}\n",
    )
    .expect("element resource");
    std::fs::write(pages.join("Index.ets"), SYS_PAGE).expect("page text");
}

/// Drive the loader directly over a provider + a model, the shape every
/// boundary case above uses.
fn load_table(io: &MemLoaderIo, plan: &SysTablePlan, limits: &SysTableLimits) -> SysTableLoad {
    let model = SdkModel::load(io, PathBuf::from(SDK_ROOT));
    load_sys_table(&model, io, plan, limits)
}
