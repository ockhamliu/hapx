//! The query-time IO and latency budget of the configuration and resource
//! pipelines (see `docs/arkts-lsp-design.md`).
//!
//! What this pins, and why it needs a real installation:
//!
//! * **zero provider reads.** Every query below is run [`ITERATIONS`] times on
//!   one snapshot, and [`AnalysisSnapshot::provider_reads`] must not move. The
//!   discovery, the schema load and the resource index are all *load-time*
//!   work; a query that reads is a query whose answer depends on live disk
//!   state no revision describes.
//! * **a latency budget.** Config completion/hover/definition and `$r`
//!   completion/hover/definition answer within
//!   [`POSITION_QUERY_P95`]; a whole-document configuration report answers
//!   within [`DIAGNOSTIC_P95`]. Both are measured over real work (the
//!   assertions below prove the answers are non-empty before timing them), not
//!   over no-ops, and the numbers are printed.
//! * **an edit budget.** One element file's overlay edit, the derived view it
//!   invalidates and the next query together stay within [`SHARD_EDIT_P95`] and
//!   perform no provider read, so one element file's edit does not rescan the
//!   project.
//!
//! The schema half reads the user's own DevEco installation through the
//! allowlisted adapter, so this test **skips** (with a line naming why) unless
//! `HAPX_DEVECO_ROOT` names one. The resource half is hermetic: its project is
//! a tempdir the test writes itself.
//!
//! ```text
//! HAPX_DEVECO_ROOT="$HOME/Library/Application Support/hapx/toolchains/\
//! api-26.0.0.105-ide-26.0.0.821/ide" \
//!   cargo test -p arkts-lsp --test config_resource_query_budget -- --nocapture
//! ```
//!
//! What it does **not** claim: GUI behaviour, watcher behaviour, or that a
//! *different* DevEco build loads the element schema. The adapter reports such
//! a build as `Unavailable`, and this test asserts the opted-in one is
//! `Loaded` rather than silently measuring an empty registry.

use std::{
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use arkts_lsp::{
    analysis::host::AnalysisHost,
    config_lang::{ConfigRole, RoleSchemaState},
    features::{config as config_feature, resource as resource_feature},
    project::model::ProjectModel,
    resolution::sdk::SdkModel,
    text::{Document, path_to_uri},
};
use arkts_lsp_test_support::coords::{position_of, position_of_any};
use arkts_lsp_test_support::deveco;
use arkts_lsp_test_support::paths::location_path;

/// Repetitions per query. Enough for a stable p95 without a long run.
const ITERATIONS: usize = 40;
/// Plan §12.3: a warm position query answers in under 20 ms.
const POSITION_QUERY_P95: Duration = Duration::from_millis(20);
/// Plan §12.3: a whole-document configuration report answers in under 50 ms.
const DIAGNOSTIC_P95: Duration = Duration::from_millis(50);
/// Plan §12.3: one element-shard update answers in under 30 ms on a typical
/// file. Measured end to end (edit + derived view + next query).
const SHARD_EDIT_P95: Duration = Duration::from_millis(30);

// ---------------------------------------------------------------------------
// The hermetic project
// ---------------------------------------------------------------------------

const BUILD_PROFILE: &str = "{ modules: [{ name: 'entry', srcPath: './entry' }] }";
const APP_JSON5: &str = "{ app: { bundleName: 'com.example.budget' } }";
const MODULE_JSON5: &str = r#"{
  "module": {
    "name": "entry",
    "description": "$string:module_desc",
    "pages": "$profile:main_pages",
    "abilities": [
      {
        "name": "EntryAbility",
        "icon": "$media:layered_image",
        "startWindowBackground": "$color:start_window_background"
      }
    ]
  }
}"#;
const STRING_JSON: &str =
    "{\n  \"string\": [{ \"name\": \"module_desc\", \"value\": \"module description\" }]\n}";
/// The same file with one more declaration, for the edit measurement.
const EDITED_STRING_JSON: &str = "{\n  \"string\": [\n    { \"name\": \"module_desc\", \"value\": \"module description\" },\n    { \"name\": \"extra\", \"value\": \"x\" }\n  ]\n}";
const COLOR_BASE_JSON: &str =
    "{\n  \"color\": [{ \"name\": \"start_window_background\", \"value\": \"#FFFFFF\" }]\n}";
const COLOR_DARK_JSON: &str =
    "{\n  \"color\": [{ \"name\": \"start_window_background\", \"value\": \"#000000\" }]\n}";
const FLOAT_JSON: &str =
    "{\n  \"float\": [{ \"name\": \"page_text_font_size\", \"value\": \"50fp\" }]\n}";
const LAYERED_JSON: &str = "{\n  \"layered-image\": { \"background\": \"$media:background\", \"foreground\": \"$media:foreground\" }\n}";
const MAIN_PAGES_JSON: &str = "{ \"src\": [\"pages/Index\"] }";
const PAGE: &str = "import { Text } from '@kit.ArkUI';\n\n@Entry\n@Component\nstruct Index {\n  build() {\n    Text('hello').fontSize($r('app.float.page_text_font_size'));\n  }\n}\n";
/// A media file's bytes are never decoded; the index needs its existence.
const BACKGROUND_PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// A project containing one declaration of every shape the queries reach.
fn write_project(root: &Path) {
    let module = root.join("entry");
    let resources = module.join("src/main/resources");
    let base_element = resources.join("base/element");
    let dark_element = resources.join("dark/element");
    let media = resources.join("base/media");
    let profile = resources.join("base/profile");
    let pages = module.join("src/main/ets/pages");
    let app_scope = root.join("AppScope");
    for dir in [
        &base_element,
        &dark_element,
        &media,
        &profile,
        &pages,
        &app_scope,
    ] {
        fs::create_dir_all(dir).expect("a fixture directory");
    }
    let files: [(&Path, &str); 9] = [
        (&root.join("build-profile.json5"), BUILD_PROFILE),
        (&app_scope.join("app.json5"), APP_JSON5),
        (&module.join("src/main/module.json5"), MODULE_JSON5),
        (&base_element.join("string.json"), STRING_JSON),
        (&base_element.join("color.json"), COLOR_BASE_JSON),
        (&dark_element.join("color.json"), COLOR_DARK_JSON),
        (&base_element.join("float.json"), FLOAT_JSON),
        (&media.join("layered_image.json"), LAYERED_JSON),
        (&profile.join("main_pages.json"), MAIN_PAGES_JSON),
    ];
    for (path, text) in files {
        fs::write(path, text).expect("a fixture file");
    }
    fs::write(media.join("background.png"), BACKGROUND_PNG).expect("a media file");
    fs::write(pages.join("Index.ets"), PAGE).expect("the page");
}

// ---------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------

/// The samples of one query, with its name for the printed table.
struct Samples {
    name: &'static str,
    taken: Vec<Duration>,
}

impl Samples {
    /// The `quantile`-th sample after sorting (0.0 … 1.0).
    fn quantile(&self, quantile: f64) -> Duration {
        let mut sorted = self.taken.clone();
        sorted.sort_unstable();
        let index = ((sorted.len() - 1) as f64 * quantile).round() as usize;
        sorted[index]
    }

    fn report(&self, bound: Duration) {
        let p50 = self.quantile(0.5);
        let p95 = self.quantile(0.95);
        eprintln!(
            "  {:<34} p50={:>8.3}ms p95={:>8.3}ms (bound {:>5.1}ms, n={})",
            self.name,
            p50.as_secs_f64() * 1e3,
            p95.as_secs_f64() * 1e3,
            bound.as_secs_f64() * 1e3,
            self.taken.len(),
        );
        assert!(
            p95 <= bound,
            "{}: p95 {:.3}ms exceeds the {:.1}ms budget",
            self.name,
            p95.as_secs_f64() * 1e3,
            bound.as_secs_f64() * 1e3,
        );
    }
}

/// Time `query` [`ITERATIONS`] times after one warm-up call, and require the
/// snapshot's provider-read counter to be unchanged for the whole run.
fn measure(
    snapshot: &arkts_lsp::analysis::snapshot::AnalysisSnapshot,
    name: &'static str,
    mut query: impl FnMut(),
) -> Samples {
    query();
    let before = snapshot.provider_reads();
    let mut taken = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let start = Instant::now();
        query();
        taken.push(start.elapsed());
    }
    let after = snapshot.provider_reads();
    assert_eq!(
        after,
        before,
        "{name}: a query performed {} provider read(s); the answer must come from the \
         snapshot's frozen inputs",
        after - before,
    );
    Samples { name, taken }
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

#[test]
fn config_and_resource_queries_answer_within_budget_and_without_io() {
    let Some(contents) =
        deveco::opt_in_root_or_skip("the configuration/resource budget measurement")
    else {
        return;
    };

    let temp = tempfile::tempdir().expect("a tempdir");
    let root = temp.path().join("project");
    write_project(&root);
    let project =
        Arc::new(ProjectModel::discover_with_error(&root).expect("the budget project discovers"));
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()))
        .with_deveco_root(Some(contents.contents().to_path_buf()));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the preload reports no failure: {:?}",
        load.report.failures
    );

    let module = root.join("entry");
    let base_element = module.join("src/main/resources/base/element");
    let dark_element = module.join("src/main/resources/dark/element");
    let media = module.join("src/main/resources/base/media");
    let page = module.join("src/main/ets/pages/Index.ets");
    let module_json5 = module.join("src/main/module.json5");
    let string_json = base_element.join("string.json");
    let color_json = base_element.join("color.json");
    let float_json = base_element.join("float.json");
    let layered_json = media.join("layered_image.json");
    let string_uri = path_to_uri(&string_json);
    let module_uri = path_to_uri(&module_json5);
    let page_uri = path_to_uri(&page);
    let layered_uri = path_to_uri(&layered_json);

    // The editor has the three query subjects open; every declaration file
    // stays closed, so the answers below are the closed-file answers.
    host.open(Document::from_path(
        string_uri.clone(),
        &string_json,
        1,
        STRING_JSON,
    ));
    host.open(Document::from_path(
        module_uri.clone(),
        &module_json5,
        1,
        MODULE_JSON5,
    ));
    host.open(Document::from_path(page_uri.clone(), &page, 1, PAGE));
    host.open(Document::from_path(
        layered_uri.clone(),
        &layered_json,
        1,
        LAYERED_JSON,
    ));

    let snapshot = host.snapshot();

    // The opted-in installation really loaded the element schema; measuring an
    // `Unavailable` registry would be measuring nothing.
    assert!(
        matches!(
            snapshot
                .config()
                .registry
                .state(ConfigRole::ElementResource),
            RoleSchemaState::Loaded { .. }
        ),
        "the opted-in installation must load the element schema: {:?}",
        snapshot
            .config()
            .registry
            .state(ConfigRole::ElementResource),
    );

    // --- preconditions: every timed query does real work -------------------
    // Just inside the root object: the position a client completes at.
    let root_inside = lsp_types::Position {
        line: 0,
        character: 1,
    };
    let completion = config_feature::config_completion(&snapshot, &string_uri, root_inside)
        .expect("string.json is a configuration document");
    let root_kinds: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    // `string` is already declared in this file, so the schema's 10 root kinds
    // arrive as the other 9: an existing property is not offered again.
    for kind in ["color", "float", "integer", "pattern"] {
        assert!(
            root_kinds.contains(&kind),
            "the element schema offers `{kind}` at the root: {root_kinds:?}"
        );
    }
    assert!(
        root_kinds.len() >= 9,
        "the element schema offers every not-yet-declared root kind: {root_kinds:?}"
    );
    assert!(
        config_feature::config_hover(
            &snapshot,
            &string_uri,
            position_of(STRING_JSON, "string", 0)
        )
        .is_some()
    );
    let module_desc = config_feature::config_definitions(
        &snapshot,
        &module_uri,
        position_of(MODULE_JSON5, "module_desc", 0),
    );
    assert_eq!(module_desc.len(), 1, "{module_desc:?}");
    let variants = config_feature::config_definitions(
        &snapshot,
        &module_uri,
        position_of(MODULE_JSON5, "start_window_background", 0),
    );
    assert!(
        variants.len() >= 2,
        "the base and dark declarations both answer: {variants:?}"
    );
    assert_eq!(
        location_path(&variants[0]).as_deref(),
        Some(color_json.as_path()),
        "the base declaration is first",
    );
    assert!(
        variants
            .iter()
            .any(|location| location_path(location).as_deref()
                == Some(dark_element.join("color.json").as_path())),
        "the dark qualifier is among the answers: {variants:?}"
    );
    let diagnostics = config_feature::config_pull_diagnostics(&snapshot, &string_uri)
        .expect("string.json is a configuration document");
    assert!(diagnostics.items.is_empty(), "{:?}", diagnostics.items);

    // `$r(...)`: completion after a partial key, definition and hover on the
    // name.
    let typed = "$r('app.float.page_";
    let app_prefix = position_of_any(PAGE, typed, 0);
    let after_app = lsp_types::Position {
        character: app_prefix.character + typed.len() as u32,
        ..app_prefix
    };
    let r_completion = resource_feature::resource_completion(&snapshot, &page_uri, after_app)
        .expect("the page is a source document");
    assert!(
        r_completion
            .items
            .iter()
            .any(|item| item.label == "page_text_font_size"),
        "the partial key offers its declared name: {:?}",
        r_completion
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>()
    );
    let r_definition = resource_feature::resource_definitions(
        &snapshot,
        &page_uri,
        position_of(PAGE, "page_text_font_size", 0),
    );
    assert!(
        r_definition
            .iter()
            .any(|location| location_path(location).as_deref() == Some(float_json.as_path())),
        "`$r('app.float.page_text_font_size')` reaches float.json: {r_definition:?}"
    );
    let hover = resource_feature::resource_hover(
        &snapshot,
        &page_uri,
        position_of(PAGE, "page_text_font_size", 0),
    )
    .expect("the reference hovers");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("the `$r` hover is markdown: {hover:?}");
    };
    assert!(
        markup.value.contains("50fp"),
        "the hover quotes the declared value: {:?}",
        markup.value
    );

    // A configuration `$media:name` reference reaches the media file itself.
    let media_definition = config_feature::config_definitions(
        &snapshot,
        &layered_uri,
        position_of(LAYERED_JSON, "background", 1),
    );
    assert!(
        media_definition
            .iter()
            .any(|location| location_path(location).as_deref()
                == Some(media.join("background.png").as_path())),
        "`$media:background` reaches background.png: {media_definition:?}"
    );

    // --- the budget -------------------------------------------------------
    eprintln!(
        "config/resource query budget ({}={} ({}), {} iterations):",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name(),
        ITERATIONS
    );

    let samples = [
        measure(&snapshot, "config completion (element schema)", || {
            let _ = config_feature::config_completion(&snapshot, &string_uri, root_inside);
        }),
        measure(&snapshot, "config hover (element schema)", || {
            let _ = config_feature::config_hover(
                &snapshot,
                &string_uri,
                position_of(STRING_JSON, "string", 0),
            );
        }),
        measure(&snapshot, "config diagnostics (whole document)", || {
            let _ = config_feature::config_pull_diagnostics(&snapshot, &string_uri);
        }),
        measure(&snapshot, "config `$type:` definition", || {
            let _ = config_feature::config_definitions(
                &snapshot,
                &module_uri,
                position_of(MODULE_JSON5, "module_desc", 0),
            );
        }),
        measure(&snapshot, "config `$type:` definition (variants)", || {
            let _ = config_feature::config_definitions(
                &snapshot,
                &module_uri,
                position_of(MODULE_JSON5, "start_window_background", 0),
            );
        }),
        measure(&snapshot, "config `$media:` definition", || {
            let _ = config_feature::config_definitions(
                &snapshot,
                &layered_uri,
                position_of(LAYERED_JSON, "background", 1),
            );
        }),
        measure(&snapshot, "`$r` completion", || {
            let _ = resource_feature::resource_completion(&snapshot, &page_uri, after_app);
        }),
        measure(&snapshot, "`$r` definition", || {
            let _ = resource_feature::resource_definitions(
                &snapshot,
                &page_uri,
                position_of(PAGE, "page_text_font_size", 0),
            );
        }),
        measure(&snapshot, "`$r` hover", || {
            let _ = resource_feature::resource_hover(
                &snapshot,
                &page_uri,
                position_of(PAGE, "page_text_font_size", 0),
            );
        }),
        measure(&snapshot, "resource diagnostics (whole document)", || {
            let _ = resource_feature::resource_diagnostics(&snapshot, &page_uri);
        }),
    ];
    for samples in &samples {
        let bound = if samples.name.contains("diagnostics") {
            DIAGNOSTIC_P95
        } else {
            POSITION_QUERY_P95
        };
        samples.report(bound);
    }
    eprintln!(
        "  provider reads for all {} queries: {}",
        samples.len(),
        snapshot.provider_reads()
    );

    // --- one element-file edit, end to end --------------------------------
    // The plan's third budget: an element shard update must not rescan the
    // project. The edit is an overlay, the derived resource index is rebuilt
    // from the snapshot's own published inputs, and the next query answers from
    // the new revision — so a provider read anywhere in that chain would mean
    // one element file's edit walked the project again. The samples time the
    // whole chain (apply + derived view + one query), not just the answer.
    let mut edits = Vec::with_capacity(ITERATIONS);
    for step in 0..ITERATIONS {
        let version = step as i32 + 2;
        let text = if step % 2 == 0 {
            EDITED_STRING_JSON
        } else {
            STRING_JSON
        };
        let start = Instant::now();
        host.change(
            &string_uri,
            version,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_owned(),
            }],
        )
        .expect("the element overlay edit applies");
        let edited = host.snapshot();
        let _ = config_feature::config_completion(&edited, &string_uri, root_inside);
        edits.push(start.elapsed());
    }
    let edited = host.snapshot();
    assert_eq!(
        edited.provider_reads(),
        0,
        "one element-file edit must not re-read the project through the provider"
    );
    Samples {
        name: "element edit + reindex + query",
        taken: edits,
    }
    .report(SHARD_EDIT_P95);
}
