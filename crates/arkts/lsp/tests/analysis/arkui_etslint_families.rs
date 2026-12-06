//! Frozen S7b `etsLint` families: positive triggers and silent shapes.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::arkui_non_ui_syntax::diagnostics as non_ui_diagnostics;
use arkts_lsp::analysis::arkui_ui_consistency::diagnostics as consistency_diagnostics;
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::scope::bind_parsed;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::resources::parse_consistent_resources;
use arkts_lsp::syntax::{ParseConfig, parse};
use arkts_lsp::text::{Document, TextRange, path_to_uri};
use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};
use arkts_lsp_test_support::snapshot::{single_module_project, snapshot_for};

const URI: &str = "file:///workspace/project/page.ets";

const RESOURCE_TABLE: &str = "\
id:1, '#F1F3F5' 'background_color'\n\
id:2, '#E84026' 'warning_color'\n\
id:3, '12.0vp' 'card_radius'\n\
id:4, '8.0vp' 'content_padding'\n\
id:5, '4.0px' 'hairline'\n";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "etslint-families".to_string(),
    })
}

fn content_range(source: &str, needle: &str, occurrence: usize) -> TextRange {
    let mut from = 0usize;
    for index in 0..=occurrence {
        let start = source[from..].find(needle).expect("needle") + from;
        let end = start + needle.len();
        if index == occurrence {
            return TextRange::new((start as u32).into(), (end as u32).into());
        }
        from = end;
    }
    unreachable!("occurrence exists")
}

fn literal_range(source: &str, value: &str, occurrence: usize) -> TextRange {
    let needle = format!("'{value}'");
    content_range(source, &needle, occurrence)
}

fn consistency(source: &str, table: Option<&str>) -> Vec<Diagnostic> {
    let parsed = parse(source);
    let snapshot = snapshot_for(project(), URI, source);
    let file_id = snapshot
        .file_id_for_path(&PathBuf::from("/workspace/project/page.ets"))
        .expect("document id");
    let resources = table.map_or_else(arkts_lsp::resources::ConsistentResources::empty, |table| {
        parse_consistent_resources(table, PathBuf::from("/sdk/resources.txt").as_path(), "x")
    });
    consistency_diagnostics(
        &snapshot,
        file_id,
        &parsed,
        ParseConfig::arkts(),
        &resources,
    )
}

#[test]
fn ui_consistency_reports_each_supported_attribute_and_message_shape() {
    let source = r#"@Component
struct Page {
  backgroundColor(value: ResourceColor) {}
  warning(value: ResourceColor) {}
  borderRadius(value: Length) {}
  padding(value: Length) {}
  build() {
    this.backgroundColor('#F1F3F5');
    this.warning('#E84026');
    this.borderRadius('12vp');
    this.padding('8vp');
  }
}"#;
    let diagnostics = consistency(source, Some(RESOURCE_TABLE));
    assert_eq!(
        diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        vec![
            DiagnosticCode::ArkUiColorConsistent,
            DiagnosticCode::ArkUiColorConsistent,
            DiagnosticCode::ArkUiVpAndPxSize,
            DiagnosticCode::ArkUiVpSize,
        ]
    );
    assert_eq!(diagnostics[0].range, literal_range(source, "#F1F3F5", 0));
    assert_eq!(diagnostics[0].severity, Severity::Warning);
    assert_eq!(
        diagnostics[0].message,
        "It is recommended that you use layered parameters for easier color mode switching and theme color changing."
    );
    assert_eq!(
        diagnostics[2].message,
        "It is recommended that you use layered parameters for polymorphism development and resolution adaptation."
    );
}

#[test]
fn ui_consistency_is_silent_outside_structs_and_for_unlisted_literals() {
    let source = r"function helper() {
  const image = Image('#F1F3F5').padding('8vp');
}
@Component
struct Page {
  color(value: string) {}
  fontWeight(value: string) {}
  borderRadius(value: Length) {}
  padding(value: Length) {}
  build() {
    this.color('#F1F3F5');
    this.fontWeight('#F1F3F5');
    this.borderRadius('9vp');
    this.padding('10vp');
  }
}";
    assert!(consistency(source, Some(RESOURCE_TABLE)).is_empty());
}

#[test]
fn any_callable_name_is_reported_only_for_a_real_resource_color_parameter() {
    let source = r#"@Component
struct Page {
  color(value: string) {}
  paint(value: ResourceColor) {}
  build() {
    this.color('#F1F3F5');
    this.paint('#F1F3F5');
  }
}"#;
    let diagnostics = consistency(source, Some(RESOURCE_TABLE));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, DiagnosticCode::ArkUiColorConsistent);
    assert_eq!(diagnostics[0].range, literal_range(source, "#F1F3F5", 1));
}

#[test]
fn a_non_literal_first_argument_keeps_the_second_resource_color_parameter_slot() {
    let source = r#"@Component
struct Page {
  value: number = 0;
  paint(index: number, color: ResourceColor) {}
  build() {
    this.paint(this.value, '#F1F3F5');
  }
}"#;
    let diagnostics = consistency(source, Some(RESOURCE_TABLE));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, DiagnosticCode::ArkUiColorConsistent);
    assert_eq!(diagnostics[0].range, literal_range(source, "#F1F3F5", 0));
}

#[test]
fn same_named_string_method_on_an_object_initializer_stays_silent() {
    let source = r#"@Component
struct Page {
  private helper = {
    color(value: string) {}
  };
  build() {
    this.helper.color('#F1F3F5');
  }
}"#;
    assert!(consistency(source, Some(RESOURCE_TABLE)).is_empty());
}

#[test]
fn ui_consistency_stays_silent_without_the_sdk_value_table() {
    let source = "@Component\nstruct Page { build() { Column().backgroundColor('#F1F3F5') } }";
    assert!(consistency(source, None).is_empty());
}

fn non_ui(source: &str) -> Vec<Diagnostic> {
    let parsed = parse(source);
    let scope = bind_parsed(&parsed);
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    let snapshot = host.snapshot();
    let file_id = snapshot
        .file_id_for_path(&PathBuf::from("/workspace/project/page.ets"))
        .expect("document id");
    non_ui_diagnostics(
        &snapshot,
        file_id,
        &parsed,
        ParseConfig::arkts(),
        Some(&scope),
    )
}

#[test]
fn an_imported_call_in_build_is_reported_with_the_reference_anchor() {
    let source = r"import { MapComponent } from '@kit.MapKit';
@Component
struct Page {
  build() {
    Stack() {
      MapComponent({ options: this.options, callback: this.callback });
    }
  }
}";
    let diagnostics = non_ui(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, DiagnosticCode::ArkUiNoNonUISyntax);
    assert_eq!(diagnostics[0].severity, Severity::Error);
    assert_eq!(
        diagnostics[0].range,
        content_range(
            source,
            "MapComponent({ options: this.options, callback: this.callback });",
            0
        )
    );
    assert_eq!(
        diagnostics[0].message,
        "Only UI component syntax can be written here."
    );
}

#[test]
fn imported_calls_inside_if_branches_are_checked_without_rewriting_offsets() {
    let source = r"import { MapComponent } from '@kit.MapKit';
@Component
struct Page {
  build() {
    Stack() {
      if (this.visible) {
        MapComponent({ options: this.options });
      }
    }
  }
}";
    let diagnostics = non_ui(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].range,
        content_range(source, "MapComponent({ options: this.options });", 0)
    );
}

#[test]
fn this_calls_and_component_shapes_are_valid_build_syntax() {
    let source = r"@Component
struct Child { build() { } }
@Component
struct Page {
  Helper() { }
  build() {
    Column() {
      this.Helper();
      Child()
      Text('ok')
    }
  }
}";
    assert!(non_ui(source).is_empty());
}

#[test]
fn imported_calls_outside_build_or_builder_are_not_reported() {
    let source = r"import { helper } from './helper';
@Component
struct Page {
  aboutToAppear() { helper(); }
  build() { }
}";
    assert!(non_ui(source).is_empty());
}

fn with_sdk_sources(source: &str, files: &[(&str, &str)]) -> Vec<Diagnostic> {
    let fixture = files.iter().fold(
        SdkFixture::new().project_file(PAGE_REL, source),
        |fixture, (relative, text)| fixture.sdk_file(relative, *text),
    );
    let io = fixture.mem_io();
    let source_root = fixture.project_path("entry/src/main/ets");
    let project = single_module_project(
        fixture.project_root(),
        &source_root,
        &[],
        SdkVersions::default(),
        "etslint-arkui-kit",
    );
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    host.preload_project();
    let path = fixture.project_path(PAGE_REL);
    let uri = path_to_uri(&path);
    host.open_document(Document::from_lsp(uri.clone(), "arkts", 1, source));
    internal_diagnostics(&host.snapshot(), &uri)
}

#[test]
fn arkui_kit_component_import_is_ui_syntax() {
    let source = r"import { SegmentButton } from '@kit.ArkUI';
@Component
struct Page {
  build() {
    Stack() {
      SegmentButton({ options: this.options });
    }
  }
}";
    let diagnostics = with_sdk_sources(
        source,
        &[
            (
                "openharmony/ets/kits/@kit.ArkUI.d.ts",
                "import { SegmentButton } from '@ohos.arkui.advanced.SegmentButton';\nexport { SegmentButton };\n",
            ),
            (
                "openharmony/ets/api/@ohos.arkui.advanced.SegmentButton.d.ets",
                "@Component\nexport struct SegmentButton { build() {} }\n",
            ),
        ],
    );
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::ArkUiNoNonUISyntax),
        "{diagnostics:#?}"
    );
}

fn with_api(source: &str, api: u32) -> Vec<Diagnostic> {
    let dir = tempfile::tempdir().expect("temporary SDK");
    let default = dir.path().join("default");
    std::fs::create_dir_all(&default).expect("SDK default");
    std::fs::write(
        default.join("sdk-pkg.json"),
        format!(
            "{{\"meta\":{{\"version\":\"1.0.0\"}},\"data\":{{\"apiVersion\":\"{api}\",\"platformVersion\":\"26.0.0\"}}}}"
        ),
    )
    .expect("SDK metadata");
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::new(dir.path().to_path_buf())));
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    internal_diagnostics(&host.snapshot(), URI)
}

#[test]
fn one_full_diagnostic_request_lowers_the_arkui_hir_once() {
    let source = r#"@Entry
@Component
struct Page {
  @State value: number = 0;
  build() {
    List() { }
  }
}"#;
    let dir = tempfile::tempdir().expect("temporary SDK");
    let default = dir.path().join("default");
    std::fs::create_dir_all(&default).expect("SDK default");
    std::fs::write(
        default.join("sdk-pkg.json"),
        r#"{"meta":{"version":"1.0.0"},"data":{"apiVersion":"12","platformVersion":"26.0.0"}}"#,
    )
    .expect("SDK metadata");
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::new(dir.path().to_path_buf())));
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    let snapshot = host.snapshot();
    let diagnostics = internal_diagnostics(&snapshot, URI);
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::ArkUiInvalidInitOfList)
    );
    assert_eq!(snapshot.query_executions(QueryKind::ArkUiHir), 1);
}

#[test]
fn entry_fields_reject_prop_link_and_object_link_at_their_decorators() {
    let source = r"@Entry
@Component
struct Page {
  @Prop title: string = '';
  @Link count: number = 0;
  @ObjectLink model: Model;
  @State local: number = 0;
  build() { }
}";
    let diagnostics = with_api(source, 12)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::ArkUiDisallowDecoratorInEntry)
        .collect::<Vec<_>>();
    assert_eq!(diagnostics.len(), 3, "{diagnostics:#?}");
    for (diagnostic, decorator) in diagnostics.iter().zip(["@Prop", "@Link", "@ObjectLink"]) {
        assert_eq!(diagnostic.range, content_range(source, decorator, 0));
        assert_eq!(diagnostic.severity, Severity::Warning);
    }
    assert!(diagnostics[0].message.contains("'@Entry' component 'Page'"));
}

#[test]
fn non_entry_fields_allow_entry_disallowed_decorators() {
    let source = r"@Component
struct Page {
  @Prop title: string = '';
  @Link count: number = 0;
  build() { }
}";
    assert!(
        with_api(source, 12)
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::ArkUiDisallowDecoratorInEntry)
    );
}

#[test]
fn state_any_is_reported_from_api_nine_at_the_property_name() {
    let source = r"@Component
struct Page {
  @State value: any = 1;
  @State typed: number = 1;
  build() { }
}";
    let diagnostics = with_api(source, 12)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::ArkUiPropertyTypeNoAny)
        .collect::<Vec<_>>();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].range, content_range(source, "value", 0));
    assert_eq!(diagnostics[0].severity, Severity::Error);
    assert_eq!(
        diagnostics[0].message,
        "The type of the '@State' decorated attribute 'value' cannot be any. Assign an explicit type."
    );
}

#[test]
fn state_any_waits_for_a_known_api_level_at_least_nine() {
    let source = "@Component\nstruct Page { @State value: any = 1; build() { } }";
    assert!(
        with_api(source, 8)
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::ArkUiPropertyTypeNoAny)
    );
}

#[test]
fn state_explicit_named_type_is_not_treated_as_any() {
    let source = r"@Component
struct Page {
  @State mapOption: string = '';
  @State inferred = 1;
  build() { }
}";
    let diagnostics = with_api(source, 12);
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::ArkUiPropertyTypeNoAny),
        "an explicit named type and an inferred initializer are not intrinsic any: {diagnostics:#?}"
    );
}
