//! The real DevEco SDK, end to end (see `docs/arkts-lsp-design.md`).
//!
//! This file is the *optional* real-environment gate. It is deliberately not
//! part of the hermetic suite's contract: it is enabled only when
//! `HAPX_DEVECO_ROOT` names a DevEco Studio **Contents** directory, and it
//! reads `<HAPX_DEVECO_ROOT>/sdk/default` — the platform directory — read
//! only. It never guesses a default install, never scans a user directory and
//! never writes below either root: the project and the cache live in one
//! temporary directory, and the visited declaration files' metadata is
//! compared before and after the queries.
//!
//! Unset (or empty) `HAPX_DEVECO_ROOT` is a skip, with a line naming the
//! contract. **Set but invalid is a failure**: a root without
//! `sdk/default/sdk-pkg.json`, an SDK that indexes no kit package, or a
//! declared symbol that does not resolve all panic here rather than passing
//! silently. That is the whole point of the variable — an environment that
//! opted in gets a verdict, not a shrug.
//!
//! # What is verified
//!
//! The six real `@kit.*` symbols the plan names —
//! `AbilityConstant`, `ConfigurationConstant`, `UIAbility` and `Want` through
//! `@kit.AbilityKit`, `hilog` through `@kit.PerformanceAnalysisKit`, and
//! `window` through `@kit.ArkUI` — each resolve from a project page to the
//! `.d.ts` file that **declares** them (`@ohos.*`), never to the kit barrel
//! that re-exports them and never back to the project import site:
//!
//! * `textDocument/definition` at the use site and at the import-name token
//!   answer the same declaration file, under the SDK root;
//! * the answered declaration document is **not open** (`didOpen` never ran
//!   for it), so the answer comes from the preload's published inputs and the
//!   on-demand loader, not from an editor that happened to open the SDK file;
//! * the queries perform no provider read of their own: the preload published
//!   the closure, and `AnalysisSnapshot::provider_reads()` stays at zero;
//! * the declaration files' length and mtime are unchanged by the run.
//!
//! Hover follows the same identity: `textDocument/hover` on a use site and on
//! an ambient/global name renders the **SDK declaration**, never the project's
//! import binding. This file asserts that identity for the definition half and
//! the ambient half; the feature-by-feature hover content is pinned by
//! `crates/arkts/lsp/tests/features/hover.rs` (cross-file declarations) and
//! `crates/arkts/lsp/tests/resolution/sdk_type_surface.rs` (the ambient surface).
//!
//! # The public type surface
//!
//! The last test here drives the plan item §10.5-5 features over the **real**
//! SDK declarations: `textDocument/completion` offers the ambient names and a
//! component's declared members (through the `Text('x').` call-result chain),
//! and `textDocument/signatureHelp` presents the `Text` interface's declared
//! call signature. Every answer is read from the `.d.ts` text, and the
//! queries add no provider read.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::features::completion::{completion, completion_outcome};
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::diagnostics::document_diagnostics;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{RenameError, prepare_rename, rename};
use arkts_lsp::features::routing;
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, TextPosition, path_to_uri, uri_to_path};
use arkts_lsp_test_support::arkui::ARKUI_PAGE;
use arkts_lsp_test_support::coords::{
    offset_of, offset_of_any, position_after, position_at, position_of,
};
use arkts_lsp_test_support::deveco::{self, DevEcoRoot};
use arkts_lsp_test_support::optin;

/// The project page every assertion below asks about. Four symbols arrive
/// through one kit barrel, one through a second, one through a third; each is
/// then used once, so occurrence 0 of a name is its import specifier and
/// occurrence 1 is the use site.
const PAGE: &str = "import { AbilityConstant, ConfigurationConstant, UIAbility, Want } from '@kit.AbilityKit';\n\
                    import { hilog } from '@kit.PerformanceAnalysisKit';\n\
                    import { window } from '@kit.ArkUI';\n\
                    \n\
                    const a = AbilityConstant;\n\
                    const b = ConfigurationConstant;\n\
                    const c = UIAbility;\n\
                    const d = Want;\n\
                    const e = hilog;\n\
                    const f = window;\n";

/// The ambient/global page: the first-batch standard-library names arrive with
/// **no import at all**, in the realistic ArkUI shape — `Text` and `Column` are
/// callees at the head of a trailing block, and `fontSize` is an attribute of
/// the `Text` chain — plus `Resource` as a bare global type. `Text` and
/// `Column` come from the SDK's `component/` area, `Resource` from
/// `api/global/`, and `fontSize` is a member of the ambient `TextAttribute`
/// type body.
const AMBIENT_PAGE: &str = "\
@Component
struct Sample {
  build() {
    Column() {
      Text('x').fontSize(12)
    }
  }
}
let r: Resource;
";

/// The page the **surface** test drives: an ambient component chain, the typed
/// prefix `Res` for ambient-name completion, an imported `hilog` for the
/// import-binding member path, and a trailing `Text('x').` whose `.` is the
/// file's last token — so the caret question reads an empty member prefix and
/// the whole declared member list is requested.
const SURFACE_PAGE: &str = "\
import { hilog } from '@kit.PerformanceAnalysisKit';

@Component
struct Sample {
  build() {
    Column() {
      Text('x').fontSize(12)
    }
  }
}
Res
let r: Resource;
hilog.info(0x0000, 'tag', 'format');
Text('x').
";

/// The project manifests the discovery ladder needs (the same shape the
/// hermetic preload fixture uses).
const BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";

/// One symbol of the plan's six, with the declaration file the real SDK
/// declares it in. The file name is asserted because "somewhere under the SDK
/// root" would also accept the kit barrel — the very answer S1/S2 fixed.
struct Case {
    name: &'static str,
    /// Occurrence index of the name in [`PAGE`] that is the use site.
    use_index: usize,
    /// The `@ohos.*` declaration file, relative to the SDK's `ets/` area.
    declaration: &'static str,
}

const CASES: &[Case] = &[
    Case {
        name: "AbilityConstant",
        use_index: 1,
        declaration: "api/@ohos.app.ability.AbilityConstant.d.ts",
    },
    Case {
        name: "ConfigurationConstant",
        use_index: 1,
        declaration: "api/@ohos.app.ability.ConfigurationConstant.d.ts",
    },
    Case {
        name: "UIAbility",
        use_index: 1,
        declaration: "api/@ohos.app.ability.UIAbility.d.ts",
    },
    Case {
        name: "Want",
        use_index: 1,
        declaration: "api/@ohos.app.ability.Want.d.ts",
    },
    Case {
        name: "hilog",
        use_index: 1,
        declaration: "api/@ohos.hilog.d.ts",
    },
    Case {
        name: "window",
        use_index: 1,
        declaration: "api/@ohos.window.d.ts",
    },
];

/// The DevEco **Contents** directory, or `None` when the environment did not
/// opt in. An empty value is treated as unset: `FOO=` opts into nothing, and a
/// set-but-invalid root fails rather than skipping. The shared [`deveco`]
/// contract owns the normalization, so this file, `sdk_read_budget.rs`,
/// `config_resource_query_budget.rs` and the schema oracles accept the same
/// values.
fn opt_in_root(context: &str) -> Option<DevEcoRoot> {
    deveco::opt_in_root_or_skip(context)
}

/// The `sdk/default` platform directory below `contents`, which must exist
/// with its `sdk-pkg.json`. A set-but-wrong root is an error here, never a
/// fallback to a guessed install.
fn platform_dir(contents: &DevEcoRoot) -> PathBuf {
    contents
        .platform_dir()
        .unwrap_or_else(|reason| optin::fail_missing(&reason))
}

/// The SDK package metadata, printed for version-difference diagnosis.
fn sdk_metadata(platform: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(platform.join("sdk-pkg.json")) else {
        return "<sdk-pkg.json unreadable>".to_string();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return "<sdk-pkg.json not json>".to_string();
    };
    let data = value.get("data").unwrap_or(&value);
    let api = data
        .get("apiVersion")
        .and_then(|value| value.as_str())
        .unwrap_or("?");
    let display = data
        .get("displayName")
        .and_then(|value| value.as_str())
        .unwrap_or("?");
    format!("apiVersion={api} displayName={display}")
}

/// `(length, mtime)` of a declaration file, for the read-only comparison.
fn metadata(path: &Path) -> (u64, Option<SystemTime>) {
    let data = std::fs::metadata(path).expect("the declaration file exists");
    (data.len(), data.modified().ok())
}

/// The markdown body of a hover answer (the features' one contents shape).
fn markdown_of(hover: lsp_types::Hover) -> String {
    match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("hover uses markdown contents, got {other:?}"),
    }
}

/// Build the temporary project: the two manifests and the page, with the
/// project root returned. The SDK root is passed in as given — read only.
fn project_fixture(root: &Path) -> (Arc<ProjectModel>, PathBuf, String) {
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
        .expect("module manifest");
    let page = ets.join("pages/Index.ets");
    std::fs::write(&page, PAGE).expect("page text");
    let project =
        Arc::new(ProjectModel::discover_with_error(root).expect("the temporary project discovers"));
    (project, page, PAGE.to_string())
}

/// The real SDK answers the six kit symbols from their declaring files, with
/// no SDK document open and no query-time provider read.
#[test]
fn the_real_sdk_resolves_the_six_kit_symbols_to_their_declarations() {
    let Some(contents) = opt_in_root("the six-kit-symbol check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, page_text) = project_fixture(&project_root);

    let sdk = Arc::new(SdkModel::new(platform.clone()));
    assert!(
        sdk.is_available(),
        "the opted-in SDK must index at least one package ({metadata_line})"
    );
    assert!(
        sdk.declaration_subroot().is_some(),
        "the opted-in SDK must expose a declaration subroot ({metadata_line})"
    );
    let expected_packages = [
        "@kit.AbilityKit",
        "@kit.PerformanceAnalysisKit",
        "@kit.ArkUI",
    ];
    for package in expected_packages {
        assert!(
            sdk.resolve_package(package).is_some(),
            "the opted-in SDK must index {package} ({metadata_line})"
        );
    }

    let mut host = AnalysisHost::new(project, sdk.clone());
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, &page_text));
    let snapshot = host.snapshot();

    eprintln!(
        "real SDK: {}={} ({}) identity={} {metadata_line}",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name(),
        sdk.identity()
    );

    // Resolve the declaration path of every case first, then compare metadata
    // before and after the queries, so "the run did not modify the SDK" is
    // measured over exactly the files the run touched.
    let mut resolved: Vec<(&Case, PathBuf)> = Vec::new();
    for case in CASES {
        let at_use = position_of(&page_text, case.name, case.use_index);
        let locations = definitions(&snapshot, &page_uri, at_use);
        assert_eq!(
            locations.len(),
            1,
            "{} must answer exactly one declaration, got {locations:?} ({metadata_line})",
            case.name
        );
        let location = &locations[0];
        let resolved_path = uri_to_path(location.uri.as_str()).expect("the definition URI decodes");
        assert!(
            resolved_path.starts_with(&platform),
            "{} definition must stay inside the SDK root {}: {} ({metadata_line})",
            case.name,
            platform.display(),
            resolved_path.display()
        );
        let expected = sdk
            .declaration_subroot()
            .expect("checked above")
            .join(case.declaration);
        assert_eq!(
            resolved_path, expected,
            "{} must resolve to the declaring file, not the kit barrel ({metadata_line})",
            case.name
        );
        assert!(
            snapshot.document(location.uri.as_str()).is_none(),
            "{} answered a declaration document that was never didOpen-ed",
            case.name
        );

        // The import-name token navigates to the same declaration: the S1/S2
        // contract that the token inside the clause enters the SDK file too.
        let at_import = position_of(&page_text, case.name, 0);
        assert_eq!(
            definitions(&snapshot, &page_uri, at_import),
            locations,
            "the import-name token of {} navigates to the same declaration",
            case.name
        );
        // Hover on the use site comes from the SDK symbol, not the project's
        // import binding: the markdown names the **declaring file** and never
        // the kit specifier. (An import-binding hover would read
        // `Import … from "@kit.…"`.)
        let markdown = markdown_of(
            hover(&snapshot, &page_uri, at_use)
                .unwrap_or_else(|| panic!("hover on {} ({metadata_line})", case.name)),
        );
        let declaration_file = Path::new(case.declaration)
            .file_name()
            .expect("the declaration file name")
            .to_string_lossy()
            .to_string();
        assert!(
            markdown.contains(&declaration_file),
            "hover on {} must come from {declaration_file} at {locations:?}, got {markdown:?}",
            case.name
        );
        assert!(
            !markdown.contains("@kit."),
            "hover on {} must not answer from the kit import site, got {markdown:?}",
            case.name
        );
        eprintln!("  {:<22} -> {}", case.name, resolved_path.display());
        resolved.push((case, resolved_path));
    }

    // The graph agrees with the feature about the identity.
    let graph = ModuleGraph::new(&snapshot);
    let page_path = page.clone();
    let page_file = graph.load(&page_path).expect("the page loads");
    let binding = page_file
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == CASES[0].name)
        .expect("the page binds AbilityConstant");
    let resolved_declaration = graph
        .resolve_binding(&page_file, binding)
        .expect("the kit barrel forwards AbilityConstant");
    assert_eq!(
        resolved_declaration.path, resolved[0].1,
        "the graph and the feature share one declaration identity"
    );

    // Read-only: the visited declarations' length and mtime are unchanged.
    let before: BTreeMap<PathBuf, (u64, Option<SystemTime>)> = resolved
        .iter()
        .map(|(_, path)| (path.clone(), metadata(path)))
        .collect();
    // A last query round after the "before" snapshot proves the queries
    // themselves touch nothing below the SDK root.
    for case in CASES {
        let at_use = position_of(&page_text, case.name, case.use_index);
        assert_eq!(definitions(&snapshot, &page_uri, at_use).len(), 1);
    }
    for (path, observed) in &before {
        assert_eq!(
            metadata(path),
            *observed,
            "the SDK declaration {} must not be modified by the run",
            path.display()
        );
    }

    // The queries answered from published inputs: the preload read the
    // closure, and the snapshot's own provider read count stayed at zero.
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the real SDK queries must not read the provider"
    );
    assert!(
        snapshot.project_inputs_complete(),
        "the real SDK preload must report a complete project table: {:?}",
        snapshot.input_completeness()
    );
}

/// The ambient half of the real-SDK gate: names with no import resolve into
/// the SDK's ambient declaration areas, and a component attribute resolves as
/// a member of the ambient component's attribute type body.
#[test]
fn the_real_sdk_resolves_ambient_stdlib_names_without_an_import() {
    let Some(contents) = opt_in_root("the real DevEco SDK ambient-stdlib check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, _) = project_fixture(&project_root);
    // Replace the page's text with the ambient fixture before anything opens it.
    std::fs::write(&page, AMBIENT_PAGE).expect("ambient page text");
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform.clone())));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(
        page_uri.clone(),
        &page,
        1,
        AMBIENT_PAGE,
    ));
    let snapshot = host.snapshot();

    let expected = [
        ("Text", "component/text.d.ts"),
        ("Column", "component/column.d.ts"),
        ("Resource", "api/global/resource.d.ts"),
    ];
    for (name, declaration) in expected {
        let at = position_of(AMBIENT_PAGE, name, 0);
        let locations = definitions(&snapshot, &page_uri, at);
        assert_eq!(
            locations.len(),
            1,
            "ambient {name} must answer one declaration, got {locations:?} ({metadata_line})"
        );
        let path = uri_to_path(locations[0].uri.as_str()).expect("the ambient URI decodes");
        let want = platform.join("openharmony/ets").join(declaration);
        assert_eq!(
            path, want,
            "ambient {name} must resolve into {declaration} ({metadata_line})"
        );
        eprintln!("  ambient {name:<10} -> {}", path.display());
        // The hover on the same name comes from the ambient declaration too —
        // an unresolvable name would have no hover at all, and the ArkUI
        // component summary never names a `.d.ts` file.
        let markdown = markdown_of(
            hover(&snapshot, &page_uri, at)
                .unwrap_or_else(|| panic!("hover on ambient {name} ({metadata_line})")),
        );
        let declaration_file = Path::new(declaration)
            .file_name()
            .expect("the declaration file name")
            .to_string_lossy()
            .to_string();
        assert!(
            markdown.contains(&declaration_file),
            "hover on {name} must come from {declaration_file}, got {markdown:?}"
        );
    }

    // An ArkUI component attribute: `.fontSize` on a `Text(…)` chain is a member
    // of `TextAttribute`'s type body in the same ambient file.
    let at = position_of(AMBIENT_PAGE, "fontSize", 0);
    let locations = definitions(&snapshot, &page_uri, at);
    assert_eq!(
        locations.len(),
        1,
        "the `fontSize` attribute must answer one declaration, got {locations:?} ({metadata_line})"
    );
    let attribute_path = uri_to_path(locations[0].uri.as_str()).expect("the attribute URI decodes");
    assert_eq!(
        attribute_path,
        platform.join("openharmony/ets/component/text.d.ts"),
        "the `fontSize` attribute must resolve into the ambient `text.d.ts` ({metadata_line})"
    );
    eprintln!("  ambient fontSize   -> {}", attribute_path.display());

    // Ambient resolution is served from the preload: no query-time read.
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "ambient queries must not read the provider"
    );
}

/// The public type surface over the real SDK (plan item §10.5-5): ambient name
/// completion, a component's declared member set reached through the
/// `Text('x').` call-result chain, the declared call signature of `Text`, and
/// the declaration identity of hover — all read from the SDK's `.d.ts` text,
/// with no query-time provider read.
#[test]
fn the_real_sdk_surfaces_the_public_type_surface() {
    let Some(contents) = opt_in_root("the real DevEco SDK type-surface check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, _) = project_fixture(&project_root);
    std::fs::write(&page, SURFACE_PAGE).expect("surface page text");
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform.clone())));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(
        page_uri.clone(),
        &page,
        1,
        SURFACE_PAGE,
    ));
    let snapshot = host.snapshot();
    let reads_before = snapshot.provider_reads();
    eprintln!(
        "real SDK surface: {}={} ({}) identity={} {metadata_line}",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name(),
        snapshot.sdk.identity()
    );

    // 1. Ambient name completion: the typed prefix `Res` offers the ambient
    //    `Resource` the SDK's `api/global/resource.d.ts` declares, with that
    //    declaration's own kind+name as the item detail.
    let at = position_after(SURFACE_PAGE, "Res", 0);
    let items = completion(&snapshot, &page_uri, at);
    let resource = items
        .iter()
        .find(|item| item.label == "Resource")
        .unwrap_or_else(|| {
            panic!(
                "completion on `Res` must offer the ambient `Resource` ({metadata_line}); \
                 got {:?}",
                items.iter().map(|item| &item.label).collect::<Vec<_>>()
            )
        });
    assert!(
        resource
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("Resource")),
        "the ambient item carries the declaration's headline, got {:?} ({metadata_line})",
        resource.detail
    );
    eprintln!("  ambient completion Res -> {}", resource.label);

    // 2. Member completion through the `Text('x').` call-result chain: the
    //    trailing `.` is the file's last token, so the whole declared member
    //    list is requested. `fontSize` must come from `TextAttribute`'s own
    //    declaration, with its declared signature as the item detail.
    let at = position_after(SURFACE_PAGE, "Text('x').", 1);
    let items = completion(&snapshot, &page_uri, at);
    let font_size = items
        .iter()
        .find(|item| item.label == "fontSize")
        .unwrap_or_else(|| {
            panic!(
                "completion after `Text('x').` must offer the declared `fontSize` \
                 ({metadata_line}); got {:?}",
                items.iter().map(|item| &item.label).collect::<Vec<_>>()
            )
        });
    let detail = font_size.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("fontSize(") && detail.contains("TextAttribute"),
        "`fontSize` comes from the declaration, got {detail:?} ({metadata_line})"
    );
    eprintln!("  chain completion Text('x'). -> {}", font_size.label);

    // 3. Signature help on the ambient component call: `Text`'s annotated
    //    `TextInterface` declares `(content?: string): TextAttribute`, so the
    //    presented signature is the declaration's own, optional marker included.
    let at = position_after(SURFACE_PAGE, "Text(", 0);
    let help = signature_help(&snapshot, &page_uri, at)
        .unwrap_or_else(|| panic!("signature help inside `Text(` ({metadata_line})"));
    assert!(
        help.signatures
            .iter()
            .any(|signature| signature.label.contains("content?: string")),
        "the declared optional call signature is presented: {:?} ({metadata_line})",
        help.signatures
            .iter()
            .map(|signature| &signature.label)
            .collect::<Vec<_>>()
    );
    eprintln!("  signature Text( -> {}", help.signatures[0].label.as_str());

    // 4. Hover identity: the ambient name comes from its `.d.ts`, and the
    //    imported `hilog` use site comes from `@ohos.hilog.d.ts`, never from
    //    the kit barrel.
    let markdown = markdown_of(
        hover(&snapshot, &page_uri, position_of(SURFACE_PAGE, "Text", 0))
            .unwrap_or_else(|| panic!("hover on ambient `Text` ({metadata_line})")),
    );
    assert!(
        markdown.contains("text.d.ts") && !markdown.contains("@kit."),
        "hover on `Text` names its ambient declaration file, got {markdown:?} ({metadata_line})"
    );
    let markdown = markdown_of(
        hover(&snapshot, &page_uri, position_of(SURFACE_PAGE, "hilog", 1))
            .unwrap_or_else(|| panic!("hover on the `hilog` use site ({metadata_line})")),
    );
    assert!(
        markdown.contains("hilog.d.ts") && !markdown.contains("@kit."),
        "hover on `hilog` names `@ohos.hilog.d.ts`, got {markdown:?} ({metadata_line})"
    );
    eprintln!("  hover Text -> text.d.ts, hilog -> hilog.d.ts");

    // 5. A qualified namespace member over the real SDK: `info` in
    //    `hilog.info(…)` is a member of the ambient `declare namespace hilog`,
    //    so definition reaches the declaration token in `@ohos.hilog.d.ts` and
    //    hover renders that declaration's own signature.
    let at = position_of(SURFACE_PAGE, "info", 0);
    let locations = definitions(&snapshot, &page_uri, at);
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str().contains("hilog.d.ts")),
        "definition on the `hilog.info` member must reach its declaration \
         ({metadata_line}): {locations:?}"
    );
    let markdown = markdown_of(
        hover(&snapshot, &page_uri, at)
            .unwrap_or_else(|| panic!("hover on the `hilog.info` member ({metadata_line})")),
    );
    assert!(
        markdown.contains("hilog.d.ts") && markdown.contains("info("),
        "hover on the `info` member renders its declaration signature, got \
         {markdown:?} ({metadata_line})"
    );
    eprintln!("  hilog.info -> member declaration in @ohos.hilog.d.ts");

    // 6. The member's references close over every spelling: the declaration in
    //    `@ohos.hilog.d.ts` and the page's own qualified use. `api/@ohos.*.d.ts`
    //    is not an ambient global, so neither an import binding nor a re-export
    //    entry enumerates this use; the SDK member's own use scan must.
    let found = references(&snapshot, &page_uri, at, true);
    assert!(
        found
            .iter()
            .any(|location| location.uri.as_str().contains("hilog.d.ts")),
        "references carry the member's declaration ({metadata_line}): {found:?}"
    );
    assert!(
        found
            .iter()
            .any(|location| location.uri.as_str() == page_uri),
        "references carry the page's own qualified use ({metadata_line}): {found:?}"
    );
    eprintln!("  hilog.info -> references close over the declaration and the use");

    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "the surface queries must not read the provider ({metadata_line})"
    );
}

/// The same completion boundary on the common ArkUI coordinates used by the
/// real project corpus: an existing modifier after `.`, the enclosing component
/// after `this.`, and a chain through `getUIContext()`.
#[test]
fn the_real_project_completion_surface_keeps_existing_member_context() {
    let Some(contents) = opt_in_root("the real-project completion surface check") else {
        return;
    };
    let Some(project_root) = std::env::var_os("HAPX_SAMPLE_PROJECT_ROOT").map(PathBuf::from) else {
        eprintln!("HAPX-SKIP: set HAPX_SAMPLE_PROJECT_ROOT to the sample-project checkout");
        return;
    };
    assert!(
        project_root.is_dir(),
        "HAPX_SAMPLE_PROJECT_ROOT must name a project checkout"
    );
    let platform = platform_dir(&contents);
    let project = Arc::new(
        ProjectModel::discover_with_error(&project_root)
            .expect("discover the HarmonyOS sample project"),
    );
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform)));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real project preload reports no failure: {:?}",
        load.report.failures
    );
    let page = project_root.join("entry/src/main/ets/view/DemoComponent.ets");
    let text = std::fs::read_to_string(&page).expect("the component source reads");
    let uri = path_to_uri(&page);
    host.open(Document::from_path(uri.clone(), &page, 1, &text));
    let snapshot = host.snapshot();

    let modifier = completion_outcome(
        &snapshot,
        &uri,
        position_at(
            &text,
            offset_of_any(&text, "          .width(", 0) + "          .".len(),
        ),
    );
    assert!(
        modifier.complete,
        "the component modifier surface is complete"
    );
    assert!(
        modifier
            .items
            .iter()
            .any(|item| item.label.starts_with("width(value: Length): RowAttribute")),
        "existing `.width` text must not narrow the modifier list: {:?}",
        modifier
            .items
            .iter()
            .map(|item| &item.label)
            .collect::<Vec<_>>()
    );

    let this = completion_outcome(&snapshot, &uri, position_after(&text, "this.", 1));
    assert!(this.complete, "the component member surface is complete");
    assert!(
        this.items
            .iter()
            .any(|item| item.label == "aheadIndex: number"),
        "the enclosing component's own fields are present"
    );
    assert!(
        this.items
            .iter()
            .any(|item| item.label == "aboutToAppear(): void"),
        "the component lifecycle is present: {:?}",
        this.items
            .iter()
            .map(|item| &item.label)
            .collect::<Vec<_>>()
    );
    assert!(
        this.items.iter().any(|item| item
            .label
            .starts_with("width(value: Length): CommonAttribute")),
        "the inherited ArkUI attribute surface is present"
    );

    let chain = completion_outcome(
        &snapshot,
        &uri,
        position_after(&text, "this.getUIContext().", 0),
    );
    assert!(chain.complete, "the UIContext member surface is complete");
    assert!(
        chain
            .items
            .iter()
            .any(|item| item.label == "getFont(): Font"),
        "a declaration before the existing `animateTo` text remains visible"
    );
    assert!(
        chain
            .items
            .iter()
            .any(|item| item.label.starts_with("animateTo(value: AnimateParam")),
        "the existing call keeps its rendered signature label"
    );
}

/// Replay the completion-only coordinates from a differential run against the
/// saved official top-20 labels. The case file is produced from the semantic
/// ledger, so this reruns the owned feature once rather than the 50k matrix.
#[test]
#[ignore = "requires a real SDK, a sample-project checkout, and saved completion cases"]
fn the_real_completion_corpus_replays_against_saved_official_labels() {
    let Some(contents) = opt_in_root("the real completion corpus replay") else {
        return;
    };
    let project_root = std::env::var_os("HAPX_SAMPLE_PROJECT_ROOT")
        .map(PathBuf::from)
        .expect("HAPX_SAMPLE_PROJECT_ROOT must point to the project used to record the completion cases");
    let cases_path = std::env::var_os("HAPX_COMPLETION_CASES_FILE")
        .map(PathBuf::from)
        .expect("HAPX_COMPLETION_CASES_FILE must name the saved completion cases");
    let report_path = std::env::var_os("HAPX_COMPLETION_REPORT_FILE")
        .map(PathBuf::from)
        .expect("HAPX_COMPLETION_REPORT_FILE must name the report output");
    let platform = platform_dir(&contents);
    let project = Arc::new(
        ProjectModel::discover_with_error(&project_root)
            .expect("discover the HarmonyOS sample project"),
    );
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform)));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real project preload reports no failure: {:?}",
        load.report.failures
    );
    let cases_text = std::fs::read_to_string(&cases_path).expect("the completion cases read");
    let cases: Vec<serde_json::Value> = cases_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("one completion case"))
        .collect();
    let mut files = BTreeMap::<String, String>::new();
    for case in &cases {
        let file = case["file"].as_str().expect("a relative file");
        if files.contains_key(file) {
            continue;
        }
        let path = project_root.join(file);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("case source {} reads: {error}", path.display()));
        let uri = path_to_uri(&path);
        host.open(Document::from_path(uri, &path, 1, &text));
        files.insert(file.to_string(), text);
    }
    let snapshot = host.snapshot();
    let mut before = BTreeMap::<String, usize>::new();
    let mut after = BTreeMap::<String, usize>::new();
    let mut transitions = BTreeMap::<String, usize>::new();
    let mut records = Vec::with_capacity(cases.len());
    for case in cases {
        let file = case["file"].as_str().expect("a relative file");
        let line = u32::try_from(case["line"].as_u64().expect("a line")).expect("u32 line");
        let character =
            u32::try_from(case["character"].as_u64().expect("a character")).expect("u32 character");
        let old_reason = case["oldReason"].as_str().expect("the saved reason");
        let official_labels: BTreeSet<String> = case["officialLabels"]
            .as_array()
            .expect("the official labels")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
        let uri = path_to_uri(&project_root.join(file));
        let params = lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("the case URI parses"),
                },
                position: lsp_types::Position { line, character },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        };
        let outcome = routing::document_completion(&snapshot, &params)
            .items
            .into_iter()
            .take(20);
        let hapx_labels: BTreeSet<String> = outcome.map(|item| item.label).collect();
        let shared = hapx_labels.intersection(&official_labels).count();
        let hapx_only = hapx_labels.difference(&official_labels).count();
        let official_only = official_labels.difference(&hapx_labels).count();
        let new_reason = if hapx_labels.is_empty() && official_labels.is_empty() {
            "empty"
        } else if hapx_labels.is_empty() {
            "missing-native"
        } else if official_labels.is_empty() {
            "missing-official"
        } else if shared == 0 {
            "disjoint-labels"
        } else if official_only == 0 {
            "partial-extra-native-labels"
        } else if hapx_only == 0 {
            "partial-missing-native-labels"
        } else if hapx_labels == official_labels {
            "top20-labels-equal"
        } else {
            "different-labels"
        };
        *before.entry(old_reason.to_string()).or_default() += 1;
        *after.entry(new_reason.to_string()).or_default() += 1;
        *transitions
            .entry(format!("{old_reason}->{new_reason}"))
            .or_default() += 1;
        records.push(serde_json::json!({
            "case": case["case"],
            "file": file,
            "line": line,
            "character": character,
            "before": old_reason,
            "after": new_reason,
            "hapxCount": hapx_only + shared,
            "officialCount": official_only + shared,
            "hapxOnly": hapx_only,
            "officialOnly": official_only,
            "shared": shared,
        }));
    }
    let report = serde_json::json!({
        "before": before,
        "after": after,
        "transitions": transitions,
        "cases": records,
    });
    std::fs::write(
        &report_path,
        serde_json::to_vec_pretty(&report).expect("the replay report serializes"),
    )
    .expect("the replay report writes");
    eprintln!("completion replay report: {}", report_path.display());
}

/// The page the **inference** test drives: annotations and member accesses
/// whose types only the real `.d.ts` declarations can supply — an ambient
/// component value whose call result is the ambient `TextAttribute`, a real
/// SDK generic (`Array<Want>`) with an element access, and an **imported**
/// SDK type (`Want`) whose declared member is read. Every binding is a value
/// the project itself declares; nothing about them is re-declared here.
const INFERENCE_PAGE: &str = "\
import { Want } from '@kit.AbilityKit';

const want: Want = source;
const bundle = want.bundleName;
const list: Array<Want> = source;
const first = list[0];
const text = Text('x');
const attr = text.fontSize(12);
const chain = Text('x').fontSize(12).fontColor(0);
const direct: TextAttribute = source;
";

/// The real SDK types project expressions through its own declarations: an
/// ambient component call continues into the ambient attribute type, a real
/// SDK generic substitutes its argument positionally, and an imported SDK
/// type's declared member is read — each observed through the snapshot
/// inference façade and printed, so a version drift shows the answer it
/// actually produced. The member questions are then asked again through the
/// features (hover, completion) so the seam is observed end to end, and the
/// run performs no provider read.
#[test]
fn the_real_sdk_types_project_expressions_through_its_declarations() {
    let Some(contents) = opt_in_root("the real DevEco SDK inference check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, _) = project_fixture(&project_root);
    std::fs::write(&page, INFERENCE_PAGE).expect("inference page text");
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform.clone())));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(
        page_uri.clone(),
        &page,
        1,
        INFERENCE_PAGE,
    ));
    let snapshot = host.snapshot();
    let reads_before = snapshot.provider_reads();
    eprintln!(
        "real SDK inference: {}={} ({}) identity={} {metadata_line}",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name(),
        snapshot.sdk.identity()
    );

    // The type the façade displays for the `occurrence`-th whole-word `needle`
    // of the page.
    let file = snapshot.file_id(&page_uri).expect("the page is interned");
    let display = |needle: &str, occurrence: usize| {
        let offset = offset_of(INFERENCE_PAGE, needle, occurrence);
        let at = arkts_lsp::analysis::infer::expr_type_in_file(
            &snapshot,
            file,
            TextPosition::new(u32::try_from(offset).expect("offset fits in u32")),
        )
        .unwrap_or_else(|| panic!("`{needle}` #{occurrence} has a type ({metadata_line})"));
        assert!(
            !at.is_recovery,
            "`{needle}` #{occurrence} must not be a recovery answer, got {} ({metadata_line})",
            at.display
        );
        at.display
    };

    // 1. An **imported** SDK type's declared member: `want.bundleName` is the
    //    `Want` interface's own `string` member, read from the declaring file.
    assert_eq!(
        display("want", 0),
        "Want",
        "an imported SDK type annotation types the binding ({metadata_line})"
    );
    assert_eq!(
        display("bundle", 0),
        "string",
        "the imported type's declared member keeps its declared type ({metadata_line})"
    );
    eprintln!("  want -> Want, want.bundleName -> string");

    // 2. A real SDK **generic**: `Array<Want>` substitutes its argument, and
    //    the element access continues into the same imported declaration.
    assert_eq!(
        display("list", 0),
        "Array<Want>",
        "a real SDK generic keeps its argument ({metadata_line})"
    );
    assert_eq!(
        display("first", 0),
        "Want",
        "the element of `Array<Want>` is the substituted argument ({metadata_line})"
    );
    eprintln!("  list -> Array<Want>, list[0] -> Want");

    // 3. An **ambient** component value: `Text('x')` continues into the ambient
    //    call signature's return type, and the attribute chain keeps going
    //    through that type's members.
    assert_eq!(
        display("text", 0),
        "TextAttribute",
        "an ambient component call continues into its declared return type ({metadata_line})"
    );
    assert_eq!(
        display("attr", 0),
        "TextAttribute",
        "an ambient attribute call returns the ambient attribute type ({metadata_line})"
    );
    assert_eq!(
        display("chain", 0),
        "TextAttribute",
        "a two-step ambient attribute chain keeps the declared type ({metadata_line})"
    );
    assert_eq!(
        display("direct", 0),
        "TextAttribute",
        "the ambient attribute type is itself a resolvable named type ({metadata_line})"
    );
    eprintln!("  Text('x') -> TextAttribute, chained -> TextAttribute");

    // 4. The seam end to end: hover on a binding the SDK member typed shows the
    //    inferred type line, and member completion on the imported type offers
    //    the SDK's own member.
    let markdown = markdown_of(
        hover(
            &snapshot,
            &page_uri,
            position_of(INFERENCE_PAGE, "bundle", 0),
        )
        .unwrap_or_else(|| panic!("hover on `bundle` ({metadata_line})")),
    );
    assert!(
        markdown.contains("type: string"),
        "hover on an SDK-typed binding shows its inferred type, got {markdown:?} ({metadata_line})"
    );
    let at = position_after(INFERENCE_PAGE, "want.", 0);
    let items = completion(&snapshot, &page_uri, at);
    assert!(
        items.iter().any(|item| item.label == "bundleName"),
        "member completion on the imported `Want` offers its declared member ({metadata_line}); \
         got {:?}",
        items.iter().map(|item| &item.label).collect::<Vec<_>>()
    );
    eprintln!("  hover bundle -> type: string, completion want. -> bundleName");

    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "the inference queries must not read the provider ({metadata_line})"
    );
}

/// The SDK is read-only input: a rename anchored on a symbol the SDK declares
/// is refused in every table state, and `prepareRename` must not advertise an
/// edit the `rename` that follows would reject. This is the rename half of the
/// read-only source-root policy, on the real declarations the definition
/// assertions above land in.
#[test]
fn the_real_sdk_declaration_is_read_only_for_rename() {
    let Some(contents) = opt_in_root("the real DevEco SDK rename policy check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, page_text) = project_fixture(&project_root);
    let sdk = Arc::new(SdkModel::new(platform.clone()));
    let mut host = AnalysisHost::new(project, sdk);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, &page_text));
    let snapshot = host.snapshot();

    let at_use = position_of(&page_text, "AbilityConstant", 1);
    let locations = definitions(&snapshot, &page_uri, at_use);
    assert_eq!(locations.len(), 1, "the anchor resolves: {locations:?}");
    let declaration_path =
        uri_to_path(locations[0].uri.as_str()).expect("the rename anchor URI decodes");
    assert!(
        declaration_path.starts_with(&platform),
        "the rename anchor must sit on an SDK-owned declaration: {:?}",
        locations[0].uri
    );

    assert!(
        prepare_rename(&snapshot, &page_uri, at_use).is_none(),
        "prepareRename must not offer an edit on an SDK-owned declaration"
    );
    match rename(&snapshot, &page_uri, at_use, "renamed") {
        Err(RenameError::IncompleteProject(incomplete)) => {
            assert!(
                incomplete.0.contains("SDK"),
                "the refusal names the SDK's ownership: {}",
                incomplete.0
            );
        }
        other => panic!("rename on an SDK-owned declaration must be refused, got {other:?}"),
    }
}

/// The opt-in contract itself, hermetic and independent of the environment:
/// the shared [`DevEcoRoot`] refuses a path that is not a DevEco Contents
/// directory (no user-directory probing, no default-install guess) and a
/// Contents directory without `sdk/default/sdk-pkg.json` still has no platform
/// directory — an error rather than a silent skip.
#[test]
fn the_opt_in_contract_fails_closed_on_an_invalid_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    assert!(
        DevEcoRoot::resolve(temp.path()).is_err(),
        "a directory with neither Resources/product-info.json nor sdk/default/sdk-pkg.json \
         is not a Contents directory"
    );
    assert!(
        DevEcoRoot::resolve(&temp.path().join("absent")).is_err(),
        "a path that is not a directory is an error, not a guess"
    );

    let contents = temp.path().join("Contents");
    std::fs::create_dir_all(contents.join("sdk/default")).expect("sdk/default");
    assert!(
        DevEcoRoot::resolve(&contents).is_err(),
        "sdk/default without sdk-pkg.json is still not an SDK"
    );
    std::fs::write(contents.join("sdk/default/sdk-pkg.json"), "{}").expect("metadata");
    let root = DevEcoRoot::resolve(&contents).expect("now a Contents directory");
    assert_eq!(
        platform_dir(&root),
        contents.join("sdk/default"),
        "the contract reads sdk/default below the Contents directory"
    );
}

// ------------------------------------------------ the closure plan's page

/// The temporary project whose page is the full ArkUI page. The page is the
/// shared fixture [`ARKUI_PAGE`], so this real-SDK test and the hermetic,
/// protocol and stdio layers all ask about the same text.
fn arkui_project_fixture(root: &Path) -> (Arc<ProjectModel>, PathBuf) {
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
        .expect("module manifest");
    let page = ets.join("pages/Index.ets");
    std::fs::write(&page, ARKUI_PAGE).expect("page text");
    let project =
        Arc::new(ProjectModel::discover_with_error(root).expect("the temporary project discovers"));
    (project, page)
}

/// The range of the `name` token inside the first occurrence of `declaration`
/// in `source`.
fn declaration_range(source: &str, declaration: &str, name: &str) -> lsp_types::Range {
    let base = offset_of_any(source, declaration, 0);
    let at = base
        + declaration
            .find(name)
            .unwrap_or_else(|| panic!("{name:?} is part of {declaration:?}"));
    lsp_types::Range {
        start: position_at(source, at),
        end: position_at(source, at + name.len()),
    }
}

/// The range of `name` inside the first `needle` after `anchor` in `source`.
fn member_range_after(source: &str, anchor: &str, needle: &str, name: &str) -> lsp_types::Range {
    let base = offset_of_any(source, anchor, 0);
    let at = base
        + source[base..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} follows {anchor:?}"));
    let within = source[at..]
        .find(name)
        .unwrap_or_else(|| panic!("{name:?} is part of {needle:?}"));
    lsp_types::Range {
        start: position_at(source, at + within),
        end: position_at(source, at + within + name.len()),
    }
}

/// The closure plan's page, end to end against the **real** HarmonyOS SDK:
/// `Text`/`RelativeContainer` hover carries the declared call shape,
/// `id → fontSize → fontWeight → alignRules → onClick` and the container's
/// `height → width` each navigate to their real declaration, the two
/// same-named `Center` members stay distinct, and no query reads the provider.
///
/// This is the S4 half of P0-E: the earlier real-SDK tests stopped at the
/// first chain segment (`Text('x').fontSize(12)`); this one drives the whole
/// page. It fails, rather than skipping, when the opted-in SDK's layout cannot
/// answer — the point of the variable is a verdict, not a shrug.
#[test]
fn the_real_sdk_closes_the_arkui_editor_chain() {
    let Some(contents) = opt_in_root("the real DevEco SDK ArkUI chain check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page) = arkui_project_fixture(&project_root);
    let sdk = Arc::new(SdkModel::new(platform.clone()));
    let subroot = sdk
        .declaration_subroot()
        .unwrap_or_else(|| {
            panic!("the opted-in SDK exposes a declaration subroot ({metadata_line})")
        })
        .to_path_buf();

    let mut host = AnalysisHost::new(project, sdk.clone());
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, ARKUI_PAGE));
    let snapshot = host.snapshot();
    let reads_before = snapshot.provider_reads();
    eprintln!(
        "real SDK ArkUI chain: {}={} ({}) identity={} {metadata_line}",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name(),
        snapshot.sdk.identity()
    );

    let text_path = subroot.join("component/text.d.ts");
    let common_path = subroot.join("component/common.d.ts");
    let enums_path = subroot.join("component/enums.d.ts");
    let text_source = std::fs::read_to_string(&text_path).expect("the real text declaration");
    let common_source = std::fs::read_to_string(&common_path).expect("the real common declaration");
    let enums_source = std::fs::read_to_string(&enums_path).expect("the real enums declaration");
    let text_uri = path_to_uri(&text_path);
    let common_uri = path_to_uri(&common_path);
    let enums_uri = path_to_uri(&enums_path);

    // The declaration metadata, for the read-only comparison after the queries.
    let visited = [
        metadata(&text_path),
        metadata(&common_path),
        metadata(&enums_path),
    ];

    // 1. The chain: every page attribute navigates to its real declaration.
    //    `id`/`alignRules`/`onClick`/`height`/`width` are inherited from
    //    `CommonMethod<T>` in another file; `fontSize`/`fontWeight` are the
    //    `TextAttribute`'s own members.
    let targets: [(&str, &str, &str, &str); 7] = [
        ("id", "id(value: string): T;", "id", common_uri.as_str()),
        (
            "fontSize",
            "fontSize(value: number | string | Resource): TextAttribute;",
            "fontSize",
            text_uri.as_str(),
        ),
        (
            "fontWeight",
            "fontWeight(value: number | FontWeight | ResourceStr): TextAttribute;",
            "fontWeight",
            text_uri.as_str(),
        ),
        (
            "alignRules",
            "alignRules(value: AlignRuleOption): T;",
            "alignRules",
            common_uri.as_str(),
        ),
        (
            "onClick",
            "onClick(event: (event: ClickEvent) => void): T;",
            "onClick",
            common_uri.as_str(),
        ),
        (
            "height",
            "height(value: Length): T;",
            "height",
            common_uri.as_str(),
        ),
        (
            "width",
            "width(value: Length): T;",
            "width",
            common_uri.as_str(),
        ),
    ];
    for (needle, declaration, name, uri) in targets {
        let source = if uri == text_uri {
            &text_source
        } else {
            &common_source
        };
        let expected = lsp_types::Location {
            uri: uri.parse().expect("valid URI"),
            range: declaration_range(source, declaration, name),
        };
        let answers = definitions(&snapshot, &page_uri, position_of(ARKUI_PAGE, needle, 0));
        assert_eq!(
            answers.first(),
            Some(&expected),
            "`{needle}` must navigate to its real declaration ({metadata_line}), got {answers:?}"
        );
        eprintln!("  {needle} -> {}", expected.uri.path().as_str());
    }

    // 2. The component hover is not the bare `const Text`: it carries the
    //    declared value type, the call overloads, the returned attribute type
    //    and the declaring file.
    let text_hover = markdown_of(
        hover(&snapshot, &page_uri, position_of(ARKUI_PAGE, "Text", 0))
            .unwrap_or_else(|| panic!("`Text` hover answers ({metadata_line})")),
    );
    for required in [
        "TextInterface",
        "(content?: string | Resource, value?: TextOptions): TextAttribute",
        "text.d.ts",
    ] {
        assert!(
            text_hover.contains(required),
            "the real `Text` hover must contain {required:?}, got {text_hover:?} ({metadata_line})"
        );
    }
    let container_hover = markdown_of(
        hover(
            &snapshot,
            &page_uri,
            position_of(ARKUI_PAGE, "RelativeContainer", 0),
        )
        .unwrap_or_else(|| panic!("`RelativeContainer` hover answers ({metadata_line})")),
    );
    for required in ["RelativeContainerInterface", "RelativeContainerAttribute"] {
        assert!(
            container_hover.contains(required),
            "the real `RelativeContainer` hover must contain {required:?}, got \
             {container_hover:?} ({metadata_line})"
        );
    }
    // 3. A member hover names its owner and its declared signature.
    let font_size_hover = markdown_of(
        hover(&snapshot, &page_uri, position_of(ARKUI_PAGE, "fontSize", 0))
            .unwrap_or_else(|| panic!("`fontSize` hover answers ({metadata_line})")),
    );
    for required in ["TextAttribute", "fontSize", "text.d.ts"] {
        assert!(
            font_size_hover.contains(required),
            "the real `fontSize` hover must contain {required:?}, got {font_size_hover:?} \
             ({metadata_line})"
        );
    }

    // 4. The two `Center` members are distinct declarations with distinct
    //    owner-qualified hovers.
    let vertical = member_range_after(
        &enums_source,
        "declare enum VerticalAlign",
        "Center,",
        "Center",
    );
    let horizontal = member_range_after(
        &enums_source,
        "declare enum HorizontalAlign",
        "Center,",
        "Center",
    );
    assert_ne!(vertical, horizontal, "the two members have distinct spans");
    let vertical_answer = definitions(&snapshot, &page_uri, position_of(ARKUI_PAGE, "Center", 0));
    assert_eq!(
        vertical_answer.first(),
        Some(&lsp_types::Location {
            uri: enums_uri.parse().expect("valid URI"),
            range: vertical,
        }),
        "`VerticalAlign.Center` navigates to its own member ({metadata_line})"
    );
    let horizontal_answer = definitions(&snapshot, &page_uri, position_of(ARKUI_PAGE, "Center", 1));
    assert_eq!(
        horizontal_answer.first(),
        Some(&lsp_types::Location {
            uri: enums_uri.parse().expect("valid URI"),
            range: horizontal,
        }),
        "`HorizontalAlign.Center` navigates to its own member ({metadata_line})"
    );
    let vertical_hover = markdown_of(
        hover(&snapshot, &page_uri, position_of(ARKUI_PAGE, "Center", 0))
            .unwrap_or_else(|| panic!("`VerticalAlign.Center` hover answers ({metadata_line})")),
    );
    assert!(
        vertical_hover.contains("VerticalAlign.Center"),
        "the enum member hover is owner-qualified, got {vertical_hover:?} ({metadata_line})"
    );
    let horizontal_hover = markdown_of(
        hover(&snapshot, &page_uri, position_of(ARKUI_PAGE, "Center", 1))
            .unwrap_or_else(|| panic!("`HorizontalAlign.Center` hover answers ({metadata_line})")),
    );
    assert!(
        horizontal_hover.contains("HorizontalAlign.Center"),
        "the other enum member hover is owner-qualified, got {horizontal_hover:?} \
         ({metadata_line})"
    );

    // 5. The whole run reads no provider after the preload, and the SDK
    //    declaration files are untouched.
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "the ArkUI chain queries must not read the provider ({metadata_line})"
    );
    assert_eq!(
        [
            metadata(&text_path),
            metadata(&common_path),
            metadata(&enums_path)
        ],
        visited,
        "the SDK declarations are read-only ({metadata_line})"
    );
}

/// The real `common.d.ts` — the largest ArkUI component declaration the SDK
/// ships, and the file the SDK declaration-diagnostics repair was measured on.
///
/// Parser, binder, publication and analysis are asserted separately so an
/// empty editor report cannot conceal an unsupported declaration grammar.
#[test]
fn the_real_sdk_common_declarations_parse_and_publish_no_diagnostics() {
    let Some(contents) = opt_in_root("the real DevEco `common.d.ts` declaration check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);
    let common = platform.join("openharmony/ets/component/common.d.ts");
    assert!(
        common.is_file(),
        "the opted-in SDK must ship openharmony/ets/component/common.d.ts ({metadata_line}); \
         {} is missing",
        common.display()
    );
    let common_metadata = metadata(&common);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, page_text) = project_fixture(&project_root);
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform.clone())));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preloads ({metadata_line}): {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri, &page, 1, &page_text));

    // The declaration text is read only to open it, exactly the way an editor
    // does after following a definition into it.
    let text = std::fs::read_to_string(&common).expect("common.d.ts is readable");
    let uri = path_to_uri(&common);
    host.open(Document::from_path(uri.clone(), &common, 1, &text));
    let snapshot = host.snapshot();
    let file_id = snapshot.file_id(&uri).expect("common.d.ts is interned");
    let reads_before = snapshot.provider_reads();

    eprintln!(
        "real SDK common.d.ts: {}={} ({}) identity={} {metadata_line}",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name(),
        snapshot.sdk.identity()
    );

    // 1. Parser syntax diagnostics: zero.
    let syntax = arkts_lsp::analysis::check::diagnostics(
        &snapshot,
        file_id,
        arkts_lsp::analysis::check::CheckProfile::SyntaxOnly,
    );
    assert!(
        syntax.is_empty(),
        "common.d.ts must parse with no syntax diagnostic ({metadata_line}); got {}: {}",
        syntax.len(),
        syntax
            .iter()
            .take(20)
            .map(|diagnostic| format!(
                "{} @{}: {}",
                diagnostic.code.number(),
                u32::from(diagnostic.range.start()),
                diagnostic.message
            ))
            .collect::<Vec<_>>()
            .join("; ")
    );

    // 2. Binder duplicates: none. The semantic profile is filtered to the two
    //    duplicate-declaration codes rather than asserted wholly empty: a
    //    standalone `.d.ts` legitimately reports unresolved *types* (names its
    //    sibling declaration files declare | a cross-file claim this profile
    //    cannot make), and those are not this repair's subject.
    let semantic = arkts_lsp::analysis::check::diagnostics(
        &snapshot,
        file_id,
        arkts_lsp::analysis::check::CheckProfile::Semantic,
    );
    let duplicates: Vec<_> = semantic
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                arkts_lsp::analysis::diagnostics::DiagnosticCode::DeclarationDuplicateName
                    | arkts_lsp::analysis::diagnostics::DiagnosticCode::DeclarationDuplicateTypeMember
            )
        })
        .collect();
    assert!(
        duplicates.is_empty(),
        "common.d.ts must produce no duplicate-declaration diagnostic ({metadata_line}); got {}: {}",
        duplicates.len(),
        duplicates
            .iter()
            .take(20)
            .map(|diagnostic| format!(
                "{} @{}: {}",
                diagnostic.code.number(),
                u32::from(diagnostic.range.start()),
                diagnostic.message
            ))
            .collect::<Vec<_>>()
            .join("; ")
    );
    eprintln!(
        "  parser syntax diagnostics: 0, duplicate-declaration diagnostics: 0 \
         (semantic profile total: {})",
        semantic.len()
    );

    // 3. Publication: a full report with no items, then `Unchanged`.
    let (id, published) = document_diagnostics(&snapshot, &uri, None);
    let id = id.expect("the SDK declaration has a result id");
    assert!(
        published.is_empty(),
        "an SDK declaration publishes no LSP diagnostics ({metadata_line}); got {}: {:?}",
        published.len(),
        published
            .iter()
            .take(20)
            .map(|diagnostic| (&diagnostic.code, &diagnostic.message))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        document_diagnostics(&snapshot, &uri, Some(&id)).0,
        None,
        "a repeat pull is `Unchanged`"
    );

    // 4. Analysis: the file is open, outlined and navigable.
    assert!(
        snapshot.document(&uri).is_some(),
        "the SDK declaration must stay a document (silencing it by refusing the didOpen \
         would prove nothing)"
    );
    let symbols = arkts_lsp::features::document_symbols(&snapshot, &uri)
        .unwrap_or_else(|| panic!("common.d.ts has an outline ({metadata_line})"));
    for name in ["CommonMethod", "DrawModifier", "ScrollableCommonMethod"] {
        assert!(
            symbols.iter().any(|symbol| symbol.name == name),
            "common.d.ts's outline must name {name} ({metadata_line}); got {}",
            symbols
                .iter()
                .take(20)
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    // A representative declaration is still queryable **inside** the file: the
    // definition of `DrawModifier.drawForeground`'s name is its own token, and
    // hover renders that declaration's signature.
    let at = position_of(&text, "drawForeground", 0);
    let locations = definitions(&snapshot, &uri, at);
    assert_eq!(
        locations.len(),
        1,
        "definition inside common.d.ts answers one location ({metadata_line}): {locations:?}"
    );
    // The URI is percent-encoded (the managed-toolchain path holds a space),
    // so the answer is decoded before it is compared: a raw `Uri::path()` keeps
    // the `%20`.
    assert_eq!(
        arkts_lsp::text::uri_to_path(locations[0].uri.as_str()).expect("the URI decodes"),
        common,
        "the definition stays inside common.d.ts"
    );
    let markdown = markdown_of(
        hover(&snapshot, &uri, at)
            .unwrap_or_else(|| panic!("hover inside common.d.ts ({metadata_line})")),
    );
    assert!(
        markdown.contains("drawForeground"),
        "hover inside common.d.ts renders the declaration ({metadata_line}): {markdown:?}"
    );
    // The declaration's own leading JSDoc is the in-file declaration's
    // documentation surface: it must render *inside* the declaring file, not
    // only for a project use site, and the packaging noise tag must drop.
    assert!(
        markdown.contains("drawforeground Method."),
        "hover inside common.d.ts renders the declaration's own JSDoc \
         ({metadata_line}): {markdown:?}"
    );
    assert!(
        !markdown.contains("@syscap"),
        "the in-file hover drops the packaging noise tag ({metadata_line}): {markdown:?}"
    );
    let location = markdown
        .lines()
        .find(|line| line.starts_with("declared at line"))
        .unwrap_or_else(|| panic!("the in-file hover carries a location line ({metadata_line})"));
    assert!(
        !location.contains(" in "),
        "the in-file location line carries no ` in <file>` clause ({metadata_line}): {location:?}"
    );

    // The queries performed no provider read, and the SDK is untouched.
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "the common.d.ts queries must not read the provider ({metadata_line})"
    );
    assert_eq!(
        metadata(&common),
        common_metadata,
        "common.d.ts must not be modified by the run ({metadata_line})"
    );
}

// ------------------------------ real text.d.ts method return types

/// Position of the class **name token** in `declaration`, which is the last
/// `TextAttribute` the declaration line spells.
///
/// The declaration is located whole (`declare class TextAttribute …`), never by
/// a whole-file occurrence index: the real file's JSDoc contains the word many
/// times, so an index would be a moving target.
fn text_declaration_name_token(source: &str, declaration: &str) -> lsp_types::Position {
    let at = offset_of_any(source, declaration, 0);
    let name = declaration
        .rfind("TextAttribute")
        .expect("the declaration spells the class name");
    position_at(source, at + name)
}

/// Position of the last `TextAttribute` on the declaration line that starts at
/// the first occurrence of `signature` — the method's return type.
///
/// The JSDoc above the method also spells `TextAttribute` (`@returns {
/// TextAttribute }`), so only the method's own line is searched.
fn text_method_return_type_token(source: &str, signature: &str) -> lsp_types::Position {
    let at = offset_of_any(source, signature, 0);
    let end = source[at..]
        .find('\n')
        .map_or(source.len(), |offset| at + offset);
    let line = &source[at..end];
    let returned = line
        .rfind("TextAttribute")
        .expect("the method returns TextAttribute");
    position_at(source, at + returned)
}

/// The real SDK's `component/text.d.ts` method return types: a definition on
/// the `TextAttribute` returned by `font(...)` and `fontColor(...)` resolves to
/// the `declare class TextAttribute` name token in the same file, whether the
/// SDK declaration is closed or open in the editor.
///
/// This is the real-SDK half of the hermetic
/// `protocol_sdk_navigation::the_text_attribute_method_return_types_navigate_to_the_class_declaration`
/// and the server-side counterpart of the Zed `d.ts` routing fix in
/// `editors/zed-arkts`: once Zed follows a definition from an `.ets` page into
/// this file, the buffer is served by `hapx` as an ArkTS declaration.
#[test]
fn the_real_sdk_text_attribute_return_types_navigate_to_the_class_declaration() {
    let Some(contents) = opt_in_root("the real DevEco `text.d.ts` return-type check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);
    let text_path = platform.join("openharmony/ets/component/text.d.ts");
    assert!(
        text_path.is_file(),
        "the opted-in SDK must ship openharmony/ets/component/text.d.ts ({metadata_line}); \
         {} is missing",
        text_path.display()
    );
    let text = std::fs::read_to_string(&text_path).expect("text.d.ts is readable");
    let original = metadata(&text_path);

    // The page names the ambient type, so the declaration that declares it is
    // part of the preload closure — the same file an `.ets` `Text(...)` chain
    // reaches in a real project.
    let page_text = "let attribute: TextAttribute;\n";
    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, _) = project_fixture(&project_root);
    std::fs::write(&page, page_text).expect("page text");
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform.clone())));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preloads ({metadata_line}): {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri, &page, 1, page_text));

    let declaration_uri = path_to_uri(&text_path);
    let class_name = text_declaration_name_token(&text, "declare class TextAttribute");
    let expected = lsp_types::Location {
        uri: declaration_uri.parse().expect("the declaration URI parses"),
        range: lsp_types::Range {
            start: class_name,
            end: lsp_types::Position {
                line: class_name.line,
                character: class_name.character + "TextAttribute".len() as u32,
            },
        },
    };
    let signatures = ["font(fontValue: Font", "fontColor(value: ResourceColor)"];

    // Closed: the client holds the page only; the SDK declaration answers from
    // the preloaded inputs.
    let snapshot = host.snapshot();
    let reads_before = snapshot.provider_reads();
    let mut closed = Vec::new();
    for signature in signatures {
        let at = text_method_return_type_token(&text, signature);
        let found = definitions(&snapshot, &declaration_uri, at);
        assert_eq!(
            found.len(),
            1,
            "`{signature}` must answer one declaration ({metadata_line}), got {found:?}"
        );
        assert_eq!(
            uri_to_path(found[0].uri.as_str()).expect("the declaration URI decodes"),
            text_path,
            "`{signature}` must answer inside text.d.ts ({metadata_line})"
        );
        assert_eq!(
            found[0], expected,
            "`{signature}` must land on the `declare class TextAttribute` name token \
             ({metadata_line})"
        );
        eprintln!(
            "  text.d.ts {signature} -> declare class TextAttribute @{}:{}",
            expected.range.start.line, expected.range.start.character
        );
        closed.push(found[0].clone());
    }

    // Open: the editor followed the definition into the SDK file and holds it
    // with the `ets` language id Zed sends for ArkTS. The answers must not
    // change.
    host.open(Document::from_lsp(
        declaration_uri.clone(),
        "ets",
        1,
        text.clone(),
    ));
    let snapshot = host.snapshot();
    for (index, signature) in signatures.iter().enumerate() {
        let at = text_method_return_type_token(&text, signature);
        let found = definitions(&snapshot, &declaration_uri, at);
        assert_eq!(
            found.len(),
            1,
            "with text.d.ts open, `{signature}` must still answer one declaration \
             ({metadata_line}), got {found:?}"
        );
        assert_eq!(
            found[0], closed[index],
            "opening the SDK declaration must not change `{signature}`'s answer \
             ({metadata_line})"
        );
    }

    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "the return-type navigation must not read the provider ({metadata_line})"
    );
    assert_eq!(
        metadata(&text_path),
        original,
        "the SDK declaration is read-only ({metadata_line})"
    );
}
// ---------------------------------------------------------------------------
// Import completion and auto-import against the real SDK
// ---------------------------------------------------------------------------

/// The page the import-completion checks start from: one bare SDK type name, one
/// bare SDK value name, and nothing imported. Each name is used once, and the
/// specifier strings below are built by the test, so no assertion depends on the
/// *n*-th occurrence of a short string in a declaration file.
const IMPORT_PAGE: &str = "const ability: UIAb\nconst logger = hil\n";

/// The full declaration prefix of the SDK's `UIAbility` class, used as a
/// **declaration substring** to locate the declaration rather than by
/// occurrence counting.
const UI_ABILITY_DECLARATION: &str = "declare class UIAbility extends";

/// The real SDK answers the three import questions, and the edits it offers
/// apply to text that then navigates into the real declaration file:
///
/// * `@kit.Ab` completes the `@kit.AbilityKit` module path;
/// * a named clause lists `UIAbility`;
/// * the bare `UIAbility` and `hilog` carry the kit import edits, and the
///   applied edits define/hover to the declaring `.d.ts` under the SDK root;
/// * the catalog reports its own size, completeness and retained bytes, and the
///   queries perform no provider read.
#[test]
fn the_real_sdk_answers_import_completion_and_auto_import() {
    let Some(contents) = opt_in_root("the real DevEco SDK import-completion check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(project_root.join("entry/src/main/ets/pages")).expect("source root");
    std::fs::write(project_root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(
        project_root.join("entry/src/main/module.json5"),
        MODULE_MANIFEST,
    )
    .expect("module manifest");
    let page = project_root.join("entry/src/main/ets/pages/Index.ets");
    std::fs::write(&page, IMPORT_PAGE).expect("page text");
    let project = Arc::new(ProjectModel::discover_with_error(&project_root).expect("discovers"));
    let sdk = Arc::new(SdkModel::new(platform.clone()));
    assert!(
        sdk.is_available(),
        "the opted-in SDK must index at least one package ({metadata_line})"
    );

    let mut host = AnalysisHost::new(project, sdk.clone());
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, IMPORT_PAGE));

    // The one bounded import-surface preparation a real session runs: it
    // publishes the SDK's package entries and their re-export closure.
    let started = std::time::Instant::now();
    let attempt = host.prepare_import_surface(&page);
    let prepare_ms = started.elapsed().as_millis();
    assert!(
        matches!(
            attempt,
            arkts_lsp::analysis::host::ImportSurfaceAttempt::Loaded
        ),
        "the SDK surface was unpublished, so the preparation published it"
    );

    // --- A. Module path completion: `@kit.Ab` → `@kit.AbilityKit`.
    let path_source = "import { x } from '@kit.Ab'";
    host.change(
        &page_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: path_source.to_string(),
        }],
    )
    .expect("the page changes");
    let snapshot = host.snapshot();
    let reads_before = snapshot.provider_reads();
    let at = position_at(
        path_source,
        offset_of_any(path_source, "@kit.Ab", 0) + "@kit.Ab".len(),
    );
    let outcome = completion_outcome(&snapshot, &page_uri, at);
    let kit = outcome
        .items
        .iter()
        .find(|item| item.label == "@kit.AbilityKit")
        .unwrap_or_else(|| {
            panic!(
                "`@kit.Ab` completes the kit package: {:?}{metadata_line}",
                outcome
                    .items
                    .iter()
                    .map(|item| item.label.clone())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(kit.kind, Some(lsp_types::CompletionItemKind::MODULE));
    let kit_edit = match kit.text_edit.as_ref() {
        Some(lsp_types::CompletionTextEdit::Edit(edit)) => edit.clone(),
        other => panic!("a plain text edit is expected, got {other:?}"),
    };
    assert_eq!(kit_edit.new_text, "@kit.AbilityKit");

    // --- B. Named clause completion: `UIAbility` is listed, as is `Want`.
    let named_source = "import { UIA } from '@kit.AbilityKit';\nconst probe = 1;\n";
    host.change(
        &page_uri,
        3,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: named_source.to_string(),
        }],
    )
    .expect("the page changes");
    let snapshot = host.snapshot();
    let at = position_at(
        named_source,
        offset_of_any(named_source, "UIA", 0) + "UIA".len(),
    );
    let named = completion_outcome(&snapshot, &page_uri, at);
    let labels: Vec<String> = named
        .items
        .iter()
        .filter(|item| item.additional_text_edits.is_some())
        .map(|item| item.label.clone())
        .collect();
    assert!(
        labels.iter().any(|label| label == "UIAbility"),
        "the named clause lists the kit's `UIAbility`: {labels:?}{metadata_line}"
    );
    let want_source = "import { Wan } from '@kit.AbilityKit';\nconst probe = 1;\n";
    host.change(
        &page_uri,
        4,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: want_source.to_string(),
        }],
    )
    .expect("the page changes");
    let snapshot = host.snapshot();
    let at = position_at(
        want_source,
        offset_of_any(want_source, "Wan", 0) + "Wan".len(),
    );
    let want = completion_outcome(&snapshot, &page_uri, at);
    assert!(
        want.items.iter().any(|item| item.label == "Want"),
        "the named clause lists the kit's `Want`: {:?}{metadata_line}",
        want.items
            .iter()
            .map(|item| item.label.clone())
            .collect::<Vec<_>>()
    );

    // --- C. Auto-import: the bare names carry their kit imports.
    host.change(
        &page_uri,
        5,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: IMPORT_PAGE.to_string(),
        }],
    )
    .expect("the page changes");
    let snapshot = host.snapshot();
    let ability_at = position_at(
        IMPORT_PAGE,
        offset_of_any(IMPORT_PAGE, "UIAb", 0) + "UIAb".len(),
    );
    let ability = completion_outcome(&snapshot, &page_uri, ability_at);
    let ability_item = ability
        .items
        .iter()
        .find(|item| item.label == "UIAbility")
        .unwrap_or_else(|| {
            panic!(
                "the bare type name is offered: {:?}{metadata_line}",
                ability
                    .items
                    .iter()
                    .map(|item| item.label.clone())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        ability_item
            .label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("from '@kit.AbilityKit'")
    );
    let ability_edits = applied_import(IMPORT_PAGE, ability_item);
    assert!(
        ability_edits.contains("import { UIAbility } from '@kit.AbilityKit';"),
        "the accepted candidate adds the kit import: {ability_edits:?}"
    );

    let hilog_at = position_at(
        IMPORT_PAGE,
        offset_of_any(IMPORT_PAGE, "hil", 0) + "hil".len(),
    );
    let hilog = completion_outcome(&snapshot, &page_uri, hilog_at);
    let hilog_item = hilog
        .items
        .iter()
        .find(|item| item.label == "hilog")
        .unwrap_or_else(|| {
            panic!(
                "the bare `hilog` is offered: {:?}{metadata_line}",
                hilog
                    .items
                    .iter()
                    .map(|item| item.label.clone())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        hilog_item
            .label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("from '@kit.PerformanceAnalysisKit'"),
        "`hilog` resolves through its own kit{metadata_line}"
    );
    let hilog_edits = applied_import(IMPORT_PAGE, hilog_item);
    assert!(
        hilog_edits.contains("import { hilog } from '@kit.PerformanceAnalysisKit';"),
        "the accepted `hilog` candidate adds its kit import: {hilog_edits:?}"
    );

    // --- D. The applied edits navigate and hover in the real declaration.
    let both = ability_edits.clone();
    std::fs::write(&page, &both).expect("the edited page is written");
    host.change(
        &page_uri,
        6,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: both.clone(),
        }],
    )
    .expect("the page changes");
    // A `didChange` that introduces a specifier is the case the anchor top-up
    // exists for; the surface is already published, so this reads nothing.
    host.prepare_import_surface(&page);
    let snapshot = host.snapshot();
    let use_at = position_of(&both, "UIAbility", 1);
    let locations = definitions(&snapshot, &page_uri, use_at);
    assert_eq!(
        locations.len(),
        1,
        "the inserted `UIAbility` import resolves"
    );
    let declaration_uri = locations[0].uri.to_string();
    assert!(
        declaration_uri.ends_with("@ohos.app.ability.UIAbility.d.ts"),
        "the definition names the declaring file: {declaration_uri}{metadata_line}"
    );
    let declaration_path = uri_to_path(&declaration_uri).expect("a file URI");
    let declaration_text =
        std::fs::read_to_string(&declaration_path).expect("the declaration file reads");
    assert!(
        declaration_text.contains(UI_ABILITY_DECLARATION),
        "the declaration file holds the class declaration"
    );
    let hover = hover(&snapshot, &page_uri, use_at)
        .unwrap_or_else(|| panic!("the inserted import hovers{metadata_line}"));
    assert!(
        markdown_of(hover).contains("@ohos.app.ability.UIAbility.d.ts"),
        "the hover describes the SDK declaration{metadata_line}"
    );

    // --- E. Completeness, size and zero provider reads.
    let catalog = snapshot.import_catalog();
    let stats = catalog.stats();
    assert_eq!(
        stats.provider_reads, 0,
        "catalog construction reads nothing"
    );
    assert!(
        catalog.coverage().sdk_packages > 0 && catalog.coverage().sdk_loaded > 0,
        "the SDK packages are indexed: {:?}",
        catalog.coverage()
    );
    let reads_after = host.snapshot().provider_reads();
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "the completion queries performed no provider read"
    );
    assert!(
        reads_after == reads_before,
        "and neither did the definition/hover requests"
    );
    let cache = snapshot.parse_cache();
    eprintln!(
        "REAL-SDK import completion: {metadata_line}\n\
         kit modules={} ohos modules={} exports={} project files={}/{}\n\
         sdk packages={} loaded={} complete={} gaps={} truncated modules={}\n\
         retained_bytes={} catalog_builds={} prepare_ms={prepare_ms} \
         parse_cache_entries={} parse_cache_bytes={} provider_reads={}",
        stats.sdk_kit_modules,
        stats.sdk_ohos_modules,
        stats.exports,
        catalog.coverage().project_loaded,
        catalog.coverage().project_files,
        catalog.coverage().sdk_packages,
        catalog.coverage().sdk_loaded,
        catalog.is_complete(),
        catalog.coverage().gaps.len(),
        catalog.coverage().truncated_modules,
        stats.retained_bytes,
        snapshot.import_catalog_builds(),
        cache.len(),
        cache.resident_bytes(),
        snapshot.provider_reads(),
    );
}

/// The document text after applying an item's `textEdit` and its
/// `additionalTextEdits`, through the shared answer driver.
fn applied_import(source: &str, item: &lsp_types::CompletionItem) -> String {
    let mut edits: Vec<(lsp_types::Range, String)> = Vec::new();
    match item.text_edit.as_ref() {
        Some(lsp_types::CompletionTextEdit::Edit(edit)) => {
            edits.push((edit.range, edit.new_text.clone()))
        }
        other => panic!("a plain text edit is expected, got {other:?}"),
    }
    for edit in item.additional_text_edits.as_deref().unwrap_or(&[]) {
        edits.push((edit.range, edit.new_text.clone()));
    }
    arkts_lsp_test_support::answers::apply_edits(source, &edits)
}

// --------------------------------------------- the HMS declaration tree

/// The page that imports the HMS Kit barrel the issue's reproduction names, and
/// uses the symbol the barrel forwards.
const HMS_PAGE: &str = "\
import { ScrollEffectType } from '@kit.UIDesignKit';
const effect = ScrollEffectType.COMMON_BLUR;
";

/// A real DevEco SDK declares **two** sibling trees below its platform
/// directory. Both must be modelled: the OpenHarmony Kit the six-symbol test
/// above already pins, and the HMS Kit this test pins. The `@kit.UIDesignKit`
/// barrel must live in the HMS tree, its `ScrollEffectType` re-export chain must
/// reach `@hms.hds.hdsBaseComponent`, and the whole chain must be on the
/// catalog's public surface.
///
/// This is the hermetic `sdk_multi_root.rs` contract driven over the real
/// installation. It is deliberately **structural about the tree, not about the
/// symbol**: an SDK whose UIDesignKit happens to move would fail here rather
/// than pass on a stale assumption, which is the point of an opt-in gate.
#[test]
fn the_real_sdk_aggregates_the_hms_declaration_tree() {
    let Some(contents) = opt_in_root("the dual-tree HMS check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);
    let hms_root = platform.join("hms/ets");

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    // The fixture's own page is replaced by the HMS page on disk, so the
    // document opened below must carry **that** text too: an overlay holding
    // the six-kit page while the file holds the HMS page would resolve every
    // caret against the wrong document.
    let (project, page, _) = project_fixture(&project_root);
    std::fs::write(&page, HMS_PAGE).expect("HMS page text");

    // Both spellings of the installation (`…/sdk` and `…/sdk/default`) must
    // model the same trees.
    let mut roots = Vec::new();
    for spelling in [
        platform.clone(),
        platform.parent().expect("sdk/").to_path_buf(),
    ] {
        let sdk = SdkModel::new(spelling.clone());
        assert!(
            sdk.declaration_roots().len() >= 2,
            "{} must model both declaration trees of the platform ({metadata_line}): {:?}",
            spelling.display(),
            sdk.declaration_roots()
        );
        assert!(
            sdk.declaration_roots()
                .iter()
                .any(|root| root.starts_with(&hms_root)),
            "{} must include the HMS tree {hms_root:?} ({metadata_line}): {:?}",
            spelling.display(),
            sdk.declaration_roots()
        );
        roots.push(sdk);
    }

    let sdk = Arc::new(SdkModel::new(platform.clone()));
    for package in [
        "@kit.UIDesignKit",
        "@kit.StoreKit",
        "@kit.ShareKit",
        "@kit.SpeechKit",
        "@kit.Penkit",
        "@kit.AbilityKit",
    ] {
        assert!(
            sdk.resolve_package(package).is_some(),
            "the opted-in SDK must index {package} ({metadata_line})"
        );
    }
    let barrel = sdk
        .resolve_package("@kit.UIDesignKit")
        .expect("the HMS barrel resolves")
        .clone();
    assert!(
        barrel.starts_with(&hms_root),
        "`@kit.UIDesignKit` must resolve inside the HMS tree, got {}",
        barrel.display()
    );

    let mut host = AnalysisHost::with_loader_io(
        project,
        sdk.clone(),
        Arc::new(arkts_lsp::base_db::FsLoaderIo),
    );
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, HMS_PAGE));
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel_module = graph
        .load(&barrel)
        .expect("the preload published the HMS barrel");

    // The `ScrollEffectType` chain reaches the HMS declaration, not the barrel.
    let hms_declaration = platform.join("hms/ets/api/@hms.hds.hdsBaseComponent.d.ets");
    let mut reached = None;
    if hms_declaration.is_file() {
        let exported = arkts_lsp::analysis::imports::catalog::find_export(
            &graph,
            &barrel_module,
            "ScrollEffectType",
        )
        .unwrap_or_else(|| {
            panic!("the real HMS barrel must publish `ScrollEffectType` ({metadata_line})")
        });
        reached = Some(exported.declaration.path.clone());
        assert_eq!(
            reached.as_deref(),
            Some(hms_declaration.as_path()),
            "the public symbol must reach the HMS declaration ({metadata_line})"
        );
    }

    // The project page resolves the barrel through the ladder, and the
    // definition lands in the HMS tree — never back at the import site.
    let at = position_of(HMS_PAGE, "ScrollEffectType", 0);
    let definitions = definitions(&snapshot, page_uri.as_str(), at);
    assert_eq!(
        definitions.len(),
        1,
        "one definition for the HMS barrel binding ({metadata_line})"
    );
    let target = PathBuf::from(definitions[0].uri.path().as_str());
    assert!(
        target.starts_with(&hms_root),
        "the definition must land in the HMS tree, got {} ({metadata_line})",
        target.display()
    );

    eprintln!(
        "REAL-SDK dual tree: {metadata_line}\n\
         declaration_roots={:?}\n\
         both spellings agree on packages={}\n\
         @kit.UIDesignKit={}\n\
         ScrollEffectType reached={reached:?}\n\
         definition={}",
        roots[0].declaration_roots(),
        roots[0].packages() == roots[1].packages(),
        barrel.display(),
        target.display(),
    );
}

/// The `(specifier, caret)` pairs of every `import`/`export … from` clause at
/// the top of a declaration file: the quoted module path and a position one
/// character into its content.
///
/// The scan is the test's own — a clause line is a line whose first word is
/// `import` or `export` and which spells a quoted path — so the positions the
/// assertions use are not read back out of the code under test.
fn specifier_positions(text: &str) -> Vec<(String, lsp_types::Position)> {
    let mut out = Vec::new();
    let mut line_start = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let is_clause = trimmed.starts_with("import ") || trimmed.starts_with("export ");
        if is_clause
            && let (Some(open), Some(close)) = (line.find('\''), line.rfind('\''))
            && open < close
        {
            out.push((
                line[open + 1..close].to_string(),
                position_at(text, line_start + open + 1),
            ));
        }
        line_start += line.len();
    }
    out
}

/// The declaration file a **relative** specifier names, by plain lexical
/// joining: the suffix ladder and the `index` names are spelled out here rather
/// than asked of the resolver, so the definition answers are compared against
/// an oracle the feature cannot influence.
fn lexical_target(from: &Path, specifier: &str) -> Option<PathBuf> {
    let base = from.parent()?;
    let mut joined = PathBuf::new();
    for component in base.join(specifier).components() {
        match component {
            std::path::Component::ParentDir => {
                joined.pop();
            }
            std::path::Component::CurDir => {}
            other => joined.push(other.as_os_str()),
        }
    }
    for suffix in ["", ".d.ts", ".d.ets", ".ets", ".ts"] {
        let candidate = PathBuf::from(format!("{}{suffix}", joined.display()));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    ["index.d.ts", "index.d.ets", "index.ets", "index.ts"]
        .iter()
        .map(|index| joined.join(index))
        .find(|candidate| candidate.is_file())
}

/// The Definition location for a module: its first non-comment source byte
/// through the document end, projected to UTF-16 protocol coordinates.
fn module_target_location(path: &Path) -> lsp_types::Location {
    let text = std::fs::read_to_string(path).expect("the declaration target is UTF-8");
    let document = Document::from_path(path_to_uri(path), path, 1, &text);
    let bytes = text.as_bytes();
    let mut start = usize::from(bytes.starts_with(&[0xef, 0xbb, 0xbf])) * 3;
    while start < bytes.len() {
        if bytes[start].is_ascii_whitespace() {
            start += 1;
            continue;
        }
        if bytes[start..].starts_with(b"//") {
            start = bytes[start..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |line| start + line + 1);
            continue;
        }
        if bytes[start..].starts_with(b"/*") {
            start = bytes[start + 2..]
                .windows(2)
                .position(|pair| pair == b"*/")
                .map_or(bytes.len(), |close| start + 2 + close + 2);
            continue;
        }
        break;
    }
    let line_index = document.line_index();
    let start = u32::try_from(start).expect("the target fits the protocol's byte range");
    let end = u32::try_from(text.len()).expect("the target fits the protocol's byte range");
    lsp_types::Location {
        uri: path_to_uri(path).parse().expect("a valid URI"),
        range: lsp_types::Range {
            start: line_index.position(&text, TextPosition::new(start)),
            end: line_index.position(&text, TextPosition::new(end)),
        },
    }
}

/// The real SDK's own `Context.d.ts` — the file was reported on —
/// answers every relative path at its top with the declaration file that path
/// names, with the SDK tree untouched.
///
/// The comparison is file-for-file against [`lexical_target`], the test's own
/// join of the specifier, so the assertion is not the resolver checking itself.
/// The clause **names** beside those paths are recorded and required not to
/// fabricate a location outside the target file or the importing file, and the
/// `(length, mtime)` of the declaration and of every reached target are
/// compared before and after the queries.
#[test]
fn the_real_sdk_context_module_specifiers_navigate_to_their_declarations() {
    let Some(contents) = opt_in_root("the Context.d.ts module-specifier check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);
    let context = platform.join("openharmony/ets/api/application/Context.d.ts");
    assert!(
        context.is_file(),
        "the opted-in SDK must ship `openharmony/ets/api/application/Context.d.ts` \
         ({metadata_line})"
    );
    let text = std::fs::read_to_string(&context).expect("the declaration text");

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, page_text) = project_fixture(&project_root);
    let sdk = Arc::new(SdkModel::new(platform.clone()));
    let mut host = AnalysisHost::new(project, sdk);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, &page_text));

    // The declaration reaches the table the way the editor puts it there: one
    // `didOpen`, whose closure load publishes the files its paths name.
    let context_uri = path_to_uri(&context);
    host.open_document(Document::from_path(context_uri.clone(), &context, 1, &text));
    let snapshot = host.snapshot();

    // The relative clauses and their independently computed targets.
    let mut cases: Vec<(String, lsp_types::Position, PathBuf)> = Vec::new();
    for (specifier, at) in specifier_positions(&text) {
        if !specifier.starts_with('.') {
            continue;
        }
        let target = lexical_target(&context, &specifier).unwrap_or_else(|| {
            panic!("the specifier {specifier:?} must name a declaration file ({metadata_line})")
        });
        cases.push((specifier, at, target));
    }
    assert!(
        cases.len() >= 7,
        "the real declaration opens with its seven relative imports, found {} ({metadata_line})",
        cases.len()
    );

    let context_before = metadata(&context);
    let before: Vec<(PathBuf, (u64, Option<SystemTime>))> = cases
        .iter()
        .map(|(_, _, target)| (target.clone(), metadata(target)))
        .collect();

    for (specifier, at, target) in &cases {
        let answer = definitions(&snapshot, &context_uri, *at);
        assert_eq!(
            answer.as_slice(),
            [module_target_location(target)],
            "the caret in {specifier:?} must answer {} ({metadata_line})",
            target.display()
        );
    }

    // The names of the same clauses: every answer lands in the target file the
    // clause names or in the importing file (the documented in-file fallback
    // for an unresolved binding) — never in an unrelated file.
    let graph = ModuleGraph::new(&snapshot);
    let lowered = graph.load(&context).expect("the declaration lowers");
    let mut names = 0usize;
    for clause in &lowered.tree.import_clauses {
        let Some(target) = lexical_target(&context, &clause.specifier) else {
            continue;
        };
        for binding in &clause.bindings {
            let at = position_at(&text, u32::from(binding.binding_range.start()) as usize);
            let answer = definitions(&snapshot, &context_uri, at);
            assert!(
                !answer.is_empty(),
                "the name {:?} of {:?} must answer something ({metadata_line})",
                binding.binding,
                clause.specifier
            );
            for location in &answer {
                let reached = uri_to_path(location.uri.as_str()).expect("a file URI decodes");
                assert!(
                    reached == target || reached == context,
                    "the name {:?} of {:?} answered {}, which is neither the target nor \
                     the importing file ({metadata_line})",
                    binding.binding,
                    clause.specifier,
                    reached.display()
                );
            }
            names += 1;
        }
    }
    assert!(names >= 7, "the seven clauses bind their names ({names})");

    // Read-only: the declaration and every reached target are byte-for-byte
    // and mtime-for-mtime what the fixture found.
    assert_eq!(
        metadata(&context),
        context_before,
        "the SDK declaration is untouched ({metadata_line})"
    );
    for (path, expected) in &before {
        assert_eq!(
            metadata(path),
            *expected,
            "the reached declaration {} is untouched ({metadata_line})",
            path.display()
        );
    }

    eprintln!(
        "REAL-SDK Context.d.ts: {metadata_line}\n\
         relative module specifiers={}\n\
         names={names}\n\
         targets={:?}",
        cases.len(),
        cases
            .iter()
            .map(|(_, _, target)| target.display().to_string())
            .collect::<Vec<_>>(),
    );
}

///  over the **pinned** SDK: the annotations of a real declaration
/// become structured, block-preserving facts, and the device mapping comes from
/// the SDK's own `api/device-define/*.json` files.
///
/// The declaration read here is `TextAttribute.fontSize` in the real
/// `component/text.d.ts` — reached through the ambient `Text` surface, never
/// through a list this test carries — whose block states
/// `@since 7`, `@syscap SystemCapability.ArkUI.ArkUI.Full`,
/// `@crossplatform [since 10]`, `@form [since 9]` and
/// `@atomicservice [since 11]`. The assertions are structural; the run prints
/// the pinned file digests and the mapping generation so a version drift shows
/// the facts it actually read.
#[test]
fn the_real_sdk_publishes_structured_api_annotations() {
    use arkts_lsp::analysis::sdk_surface::{
        ApiVersion, AppModel, DeviceFacts, SdkSurface, Support, SupportQuery, TagSupport,
    };
    use arkts_lsp::resolution::sdk::DeviceLookup;
    use sha2::{Digest, Sha256};

    let Some(contents) = opt_in_root("the structured SDK annotation check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);

    let temp = tempfile::tempdir().expect("tempdir");
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project root");
    let (project, page, _) = project_fixture(&project_root);
    // The surface page references `Text('x')`, which is what makes the
    // preload publish the ambient component declaration this test reads.
    std::fs::write(&page, SURFACE_PAGE).expect("surface page text");
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::new(platform.clone())));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the real SDK preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(
        page_uri.clone(),
        &page,
        1,
        SURFACE_PAGE,
    ));
    let snapshot = host.snapshot();
    let reads_before = snapshot.provider_reads();

    // The pinned facts this run is measured against, printed as digests: the
    // declaration file, the device map and the SDK metadata are fixed inputs.
    let digest = |path: &Path| {
        let bytes = std::fs::read(path).unwrap_or_else(|_| Vec::new());
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        format!("{:x}", hasher.finalize())
    };
    let text_dts = platform.join("openharmony/ets/component/text.d.ts");
    let device_default = platform.join("openharmony/ets/api/device-define/default.json");
    eprintln!(
        "real SDK annotations: {}={} ({}) {metadata_line}\n  \
         text.d.ts sha256={}\n  device-define/default.json sha256={}",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name(),
        digest(&text_dts),
        digest(&device_default)
    );

    let graph = ModuleGraph::new(&snapshot);
    let module = graph.load(&page).expect("the page loads");
    let surface = SdkSurface::new(&snapshot, &graph);
    let members = surface
        .call_result_members(&module, "Text")
        .expect("the ambient `Text` call result has members");
    let font_size = members
        .member("fontSize")
        .expect("the real `TextAttribute.fontSize` is declared");
    let facts = surface
        .decl_annotations(&font_size.declaration)
        .expect("the declaration has annotation facts");
    assert!(
        facts.complete,
        "the pinned block parses completely ({metadata_line})"
    );
    let claims = facts.syscaps();
    let syscaps: Vec<&str> = claims
        .iter()
        .map(|claim| claim.capability.as_str())
        .collect();
    assert!(
        syscaps.contains(&"SystemCapability.ArkUI.ArkUI.Full"),
        "the declared capability is a fact, got {syscaps:?} ({metadata_line})"
    );
    // `@atomicservice [since 11]` is a **support** fact from 11, not the
    // declaration's `@since 7`.
    assert_eq!(
        facts.atomic_service(),
        TagSupport::Present(vec![arkts_lsp::analysis::sdk_surface::VersionRange::from(
            ApiVersion {
                major: 11,
                minor: 0,
                patch: 0
            }
        )]),
        "the marker keeps its own qualifier ({metadata_line})"
    );
    let crossplatform = facts
        .entries()
        .find(|(_, entry)| {
            entry.kind == arkts_lsp::analysis::sdk_surface::AnnotationKind::Crossplatform
        })
        .and_then(|(index, entry)| facts.entry_range(index, entry))
        .expect("the declaration states `@crossplatform [since 10]`");
    assert_eq!(crossplatform.from.major, 10, "{metadata_line}");
    // The source range is inside the declaration file and before the member's
    // own header, so the fact is traceable to the SDK text.
    let file_text = std::fs::read_to_string(&text_dts).expect("the SDK declaration reads");
    assert!(
        usize::from(facts.blocks[0].range.end()) <= file_text.len(),
        "the block range is a span of the SDK file ({metadata_line})"
    );

    // The device mapping is the SDK's own data, with a content generation.
    let mapping = snapshot.sdk.device_capabilities();
    assert!(
        mapping.has_device_area(),
        "the pinned SDK declares a device mapping ({metadata_line})"
    );
    assert!(
        !mapping.is_complete(),
        "the pinned SDK ships a 7.4 MB device-define file past the parse bound, so its mapping is not a complete device universe ({metadata_line})"
    );
    assert_eq!(
        mapping.oversized().len(),
        1,
        "the oversized file is recorded, not silently dropped ({metadata_line})"
    );
    eprintln!(
        "  device-define: skipped={} oversized={:?} unreadable={:?}",
        mapping.skipped(),
        mapping.oversized(),
        mapping.unreadable()
    );
    let names: Vec<&str> = mapping.names().collect();
    assert!(
        names.contains(&"default") && names.contains(&"tablet"),
        "the device names are the SDK's files, got {names:?} ({metadata_line})"
    );
    eprintln!(
        "  device mapping generation={} devices={names:?}",
        mapping.generation()
    );
    let DeviceLookup::Known(default) = mapping.lookup("default") else {
        panic!("the pinned SDK declares a complete `default` device ({metadata_line})");
    };
    assert!(
        default.is_complete(),
        "the `default` device's own files were all read ({metadata_line})"
    );
    assert!(
        default
            .syscaps()
            .contains("SystemCapability.ArkUI.ArkUI.Full"),
        "the declaration's capability is part of the device's declared set ({metadata_line})"
    );

    // 20: the block applies, the capability is declared, and the atomic-service
    // support fact is reported beside the answer — never as an exclusion.
    match surface.decl_support(
        &font_size.declaration,
        &SupportQuery {
            api_level: ApiVersion {
                major: 20,
                minor: 0,
                patch: 0,
            },
            model: Some(AppModel::Stage),
            device: DeviceFacts::Known {
                device: "default",
                syscaps: default.syscaps(),
            },
        },
    ) {
        Some(Support::Supported(evidence)) => {
            assert_eq!(evidence.since.major, 7, "{metadata_line}");
            assert!(evidence.atomic_service, "{metadata_line}");
        }
        other => panic!("expected support at API 20, got {other:?} ({metadata_line})"),
    }
    // 6 is below the declaration's own `@since 7`.
    assert_eq!(
        surface.decl_support(
            &font_size.declaration,
            &SupportQuery {
                api_level: ApiVersion {
                    major: 6,
                    minor: 0,
                    patch: 0,
                },
                model: Some(AppModel::Stage),
                device: DeviceFacts::Known {
                    device: "default",
                    syscaps: default.syscaps(),
                },
            }
        ),
        Some(Support::Unsupported(
            arkts_lsp::analysis::sdk_surface::Unsupported::NoBlockAtLevel
        )),
        "{metadata_line}"
    );

    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "the annotation queries must not read the provider ({metadata_line})"
    );
}
