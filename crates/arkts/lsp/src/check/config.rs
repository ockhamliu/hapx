// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Project-level configuration diagnostics for the batch checker.
//!
//! The LSP answers configuration documents one request at a time through
//! [`crate::features::config`]. The checker needs the same answers for every
//! descriptor document of the project, without an editor and without
//! `lsp_types`: this module enumerates the descriptor set, calls the shared,
//! protocol-free configuration pipeline and converts its byte ranges into the
//! checker's line/column diagnostic vocabulary.
//!
//! # Coverage
//!
//! The descriptor set is explicit:
//!
//! * `<root>/build-profile.json5`, `<root>/oh-package.json5`;
//! * `<root>/AppScope/app.json5`;
//! * `<root>/hvigor/hvigor-config.json5`, `<root>/code-linter.json5`;
//! * for every module: `<module>/build-profile.json5`,
//!   `<module>/oh-package.json5`, and the module manifest
//!   (`<module>/src/main/module.json5`);
//! * every published resource `element/*.json` and profile document under the
//!   module/AppScope resource roots (including `main_pages.json`,
//!   `backup_config.json` and `form_config.json`).
//!
//! The resource half reuses the frozen load's published texts and the role
//! layout (`resource_paths`), so the checker and the LSP validate the same
//! documents with the same shared pipeline.
//!
//! # What is not silently made complete
//!
//! A descriptor the discovery stage already rejected as a required input (an
//! unreadable or unparsable `module.json5`/`oh-package.json5`/`app.json5`) is
//! skipped here: that fact is already an incomplete report from the discovery
//! layer, and re-emitting it as a normal diagnostic would double-report the
//! same file. A document that the load did not publish is simply absent from
//! the descriptor set; it is not reported as clean.
//!
//! Schema validation uses the same [`SchemaRegistry`](crate::config_lang::SchemaRegistry)
//! the LSP uses. A checker built without a toolchain schema root has an empty
//! registry (every role `NoSchema`); syntax, path, resource and name
//! diagnostics still run, and [`ConfigReport::schema_available`] is false so
//! the caller can mark the configuration stage `partial` instead of claiming
//! schema coverage.
//!
//! For the v1 catalog of distributed modules, installed packages, and ambient
//! declarations, the `no residual` boundary is that a descriptor is
//! either read or explicitly absent; a descriptor that exists but cannot be
//! read has already made the project report incomplete.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::diagnostics::Severity;
use crate::check::excerpt::{DiagnosticSpan, SourceExcerpt};
use crate::check::{CheckIssue, CheckSession};
use crate::config_lang::{ConfigDiagnostic, ConfigRole, DiagnosticSeverity, RoleSchemaState};
use crate::features::config::config_document_diagnostics;
use crate::project::layout;
use crate::project::model::ProjectModel;
use crate::text::{TextRange, path_to_uri};

/// One configuration diagnostic, in the checker's renderer-neutral form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigCheckDiagnostic {
    /// Root-relative display path.
    pub path: String,
    /// 1-based line.
    pub line: u32,
    /// 1-based column in UTF-16 code units (the units LSP uses).
    pub column: u32,
    /// 0-based byte offset.
    pub offset: u32,
    pub severity: Severity,
    /// Stable configuration code (`json5-syntax`, `schema-required`, ...).
    pub code: &'static str,
    /// The producing stage: `json5`, `schema`, `resource`, `path` or `name`.
    pub source: &'static str,
    pub message: String,
    /// The validated half-open range in byte and UTF-16 coordinates, captured
    /// from the same document the configuration pipeline read. The human
    /// renderer never re-reads the descriptor.
    pub span: Option<DiagnosticSpan>,
    /// The bounded source excerpt, shared by every configuration diagnostic of
    /// this descriptor.
    pub excerpt: Option<Arc<SourceExcerpt>>,
}

/// What the descriptor pass examined and found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigReport {
    pub diagnostics: Vec<ConfigCheckDiagnostic>,
    /// Descriptor documents the load published and this pass examined.
    pub files: usize,
    /// Optional descriptors that are absent (not published and not a load
    /// failure). The caller reports them as warnings, like discovery's
    /// missing-optional-manifest notices.
    pub missing: Vec<String>,
    /// At least one descriptor role loaded a verified schema.
    pub schema_available: bool,
}

/// Every descriptor path the pass considers, in deterministic order.
fn descriptor_paths(project: &ProjectModel) -> Vec<PathBuf> {
    let root = &project.root;
    let mut paths = vec![
        root.join("build-profile.json5"),
        root.join("oh-package.json5"),
        root.join("AppScope/app.json5"),
        root.join("hvigor/hvigor-config.json5"),
        root.join("code-linter.json5"),
    ];
    for module in &project.modules {
        paths.push(module.root.join("build-profile.json5"));
        paths.push(module.root.join("oh-package.json5"));
        paths.push(layout::module_manifest_path(&module.root));
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Optional descriptors whose absence is a warning, not an incomplete run.
///
/// The discovery-owned manifests (`app.json5`, module manifests and module
/// `oh-package.json5`) already get their missing-optional warnings from
/// [`ProjectModel`](crate::project::model::ProjectModel); this list covers the
/// descriptors the configuration pass added: hvigor/code-linter are optional
/// tool configuration, and a module-level build-profile is optional vocabulary
/// (the project root's build-profile is the one discovery requires).
fn optional_paths(snapshot: &crate::analysis::snapshot::AnalysisSnapshot) -> Vec<PathBuf> {
    let project = &snapshot.project;
    let root = &project.root;
    let mut paths = vec![
        root.join("hvigor/hvigor-config.json5"),
        root.join("code-linter.json5"),
    ];
    for module in &project.modules {
        paths.push(module.root.join("build-profile.json5"));
        // A module that ships resources is expected to have a pages profile;
        // one that ships none is not. backup_config/payload are only meaningful
        // when a module manifest references them, so their absence is not a
        // warning; a reference to a missing profile is a path diagnostic.
        let resources = module.root.join("src/main/resources");
        if snapshot
            .inputs()
            .file_paths()
            .any(|path| path.starts_with(&resources))
        {
            paths.push(resources.join("base/profile/main_pages.json"));
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Resource/profile configuration documents the frozen load published.
///
/// The loader already reads `element/*.json` and `profile/*.json` for the
/// resource index; the configuration pass reuses those frozen texts and the
/// role layout instead of re-reading the tree.
fn resource_paths(snapshot: &crate::analysis::snapshot::AnalysisSnapshot) -> Vec<PathBuf> {
    let layout = &snapshot.config().layout;
    snapshot
        .inputs()
        .file_paths()
        .filter(|path| {
            matches!(
                layout.role_of(path),
                ConfigRole::ElementResource
                    | ConfigRole::ProfileMainPages
                    | ConfigRole::ProfileBackupConfig
                    | ConfigRole::FormConfig
                    | ConfigRole::ProfilePayload
            )
        })
        .cloned()
        .collect()
}

/// The descriptor roles whose schema availability decides whether the config
/// stage may claim schema coverage.
const SCHEMA_ROLES: &[ConfigRole] = &[
    ConfigRole::ProjectBuildProfile,
    ConfigRole::ModuleBuildProfile,
    ConfigRole::ProjectPackage,
    ConfigRole::ModulePackage,
    ConfigRole::AppManifest,
    ConfigRole::ModuleManifest,
    ConfigRole::ProjectHvigorConfig,
    ConfigRole::ProjectCodeLinter,
    ConfigRole::ElementResource,
    ConfigRole::ProfileMainPages,
    ConfigRole::ProfileBackupConfig,
    ConfigRole::FormConfig,
];

fn display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

fn severity_of(severity: DiagnosticSeverity) -> Severity {
    match severity {
        DiagnosticSeverity::Error => Severity::Error,
        DiagnosticSeverity::Warning => Severity::Warning,
        DiagnosticSeverity::Information => Severity::Information,
        DiagnosticSeverity::Hint => Severity::Hint,
    }
}

fn convert(
    root: &Path,
    document: &crate::text::Document,
    path: &Path,
    diagnostic: ConfigDiagnostic,
) -> ConfigCheckDiagnostic {
    let start = diagnostic.range.start();
    let position = document.line_index().position(document.text(), start);
    // The shared configuration messages are user-facing and some embed the
    // absolute target path (a missing path reference). Strip the project root
    // so the checker's report stays root-relative and reproducible across
    // machines, like every other diagnostic it prints.
    let root_text = root.to_string_lossy();
    let root_prefix = format!("{}{}", root_text, std::path::MAIN_SEPARATOR);
    let message = diagnostic.message.replace(&root_prefix, "");
    ConfigCheckDiagnostic {
        path: display_path(root, path),
        // LSP positions are 0-based; the checker's contract is 1-based, and
        // `LineIndex` reports UTF-16 columns exactly like the editor.
        line: position.line + 1,
        column: position.character + 1,
        offset: u32::from(start),
        severity: severity_of(diagnostic.severity),
        code: diagnostic.code,
        source: diagnostic.source,
        message,
        span: DiagnosticSpan::from_range(document.text(), document.line_index(), diagnostic.range),
        excerpt: None,
    }
}

/// The root-relative descriptor path named by one required-input issue, if any.
///
/// The discovery layer formats these messages as
/// `required project input <rel> could not be ...`; the parser is deliberately
/// narrow and falls back to `None` for any other issue.
fn required_input_path(message: &str) -> Option<&str> {
    message
        .strip_prefix("required project input ")?
        .split(" could not ")
        .next()
}

/// Run the shared configuration pipeline over every published descriptor.
///
/// `discovery_issues` are the checker's project issues; descriptor paths named
/// by an `Error` issue are skipped so an unreadable/required-input failure is
/// reported once (as incomplete), not again as a normal diagnostic.
pub fn diagnostics(session: &CheckSession, discovery_issues: &[CheckIssue]) -> ConfigReport {
    let snapshot = session.snapshot();
    let root = snapshot.project.root.clone();
    let skipped = discovery_issues
        .iter()
        .filter(|issue| issue.severity == crate::project::model::ProjectSeverity::Error)
        .filter_map(|issue| required_input_path(&issue.message).map(str::to_owned))
        .collect::<Vec<_>>();

    let mut paths = descriptor_paths(&snapshot.project);
    paths.extend(resource_paths(&snapshot));
    paths.sort();
    paths.dedup();

    let mut diagnostics = Vec::new();
    let mut files = 0usize;
    for path in paths {
        if skipped
            .iter()
            .any(|skipped| skipped == &display_path(&root, &path))
        {
            continue;
        }
        let uri = path_to_uri(&path);
        let Some(document) = snapshot.input_document(&uri) else {
            continue;
        };
        let Some(found) = config_document_diagnostics(&snapshot, &uri) else {
            continue;
        };
        files += 1;
        let mut file_diagnostics = found
            .into_iter()
            .map(|diagnostic| convert(&root, &document, &path, diagnostic))
            .collect::<Vec<_>>();
        if let Some(excerpt) = SourceExcerpt::build(
            &display_path(&root, &path),
            document.text(),
            document.line_index(),
            file_diagnostics
                .iter()
                .filter_map(|diagnostic| diagnostic.span),
        ) {
            let excerpt = Arc::new(excerpt);
            for diagnostic in &mut file_diagnostics {
                diagnostic.excerpt = Some(Arc::clone(&excerpt));
            }
        }
        diagnostics.extend(file_diagnostics);
    }
    diagnostics.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.offset.cmp(&right.offset))
            .then_with(|| left.code.cmp(right.code))
            .then_with(|| left.message.cmp(&right.message))
    });
    diagnostics.dedup();

    let load = session.load_report();
    let failure_paths = load
        .map(|report| {
            report
                .failures
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // A truncated load has not enumerated every descriptor; an unpublished
    // path there is not evidence of absence, so it must not become a
    // missing-optional warning.
    let missing = if load.is_some_and(|report| report.truncated) {
        Vec::new()
    } else {
        optional_paths(&snapshot)
            .into_iter()
            .filter(|path| {
                snapshot.input_document(&path_to_uri(path)).is_none()
                    && !failure_paths.contains(path)
            })
            .map(|path| display_path(&root, &path))
            .collect()
    };

    let registry = snapshot.config().registry.as_ref();
    let schema_available = SCHEMA_ROLES
        .iter()
        .any(|role| matches!(registry.state(*role), RoleSchemaState::Loaded(_)));

    ConfigReport {
        diagnostics,
        files,
        missing,
        schema_available,
    }
}

/// The byte range of one configuration diagnostic, exposed for tests that need
/// to assert the anchor without re-parsing the document.
pub fn range(diagnostic: &ConfigDiagnostic) -> TextRange {
    diagnostic.range
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::check::CheckProfile;
    use crate::analysis::loader::LoadBudget;
    use crate::config_lang::{
        MemSchemaReader, RolePlan, SchemaDialect, SchemaProduct, SchemaTarget,
    };
    use sha2::{Digest, Sha256};
    use std::sync::Arc;

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn project(root: &Path) {
        write(
            root,
            "build-profile.json5",
            "{ app: { products: [{ name: 'default' }], buildModeSet: [{ name: 'debug' }] }, modules: [{ name: 'entry', srcPath: './entry', targets: [{ name: 'default' }] }] }",
        );
        write(
            root,
            "oh-package.json5",
            "{ name: 'fixture', version: '1.0.0', dependencies: {} }",
        );
        write(
            root,
            "AppScope/app.json5",
            "{ app: { bundleName: 'com.example.fixture', versionCode: 1, versionName: '1.0.0' } }",
        );
        write(
            root,
            "entry/oh-package.json5",
            "{ name: 'entry', version: '1.0.0', dependencies: {} }",
        );
        write(
            root,
            "entry/src/main/module.json5",
            "{ module: { name: 'entry', type: 'entry' } }",
        );
        write(root, "entry/build-profile.json5", "{ notModules: [] }");
        write(
            root,
            "entry/src/main/ets/pages/Index.ets",
            "@Entry\n@Component\nstruct Index { build() {} }\n",
        );
    }

    #[test]
    fn a_loaded_schema_makes_a_module_build_profile_violation_a_schema_diagnostic() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        project(&root);

        let schema =
            r#"{"type":"object","required":["modules"],"properties":{"modules":{"type":"array"}}}"#;
        let bytes = schema.as_bytes().to_vec();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let deveco = temp.path().join("fake-ide-6.0.0.851");
        std::fs::create_dir_all(&deveco).unwrap();
        let mut reader = MemSchemaReader::new();
        reader.insert(deveco.join("schemas/module-build-profile.json"), bytes);
        let plan = vec![RolePlan {
            role: ConfigRole::ModuleBuildProfile,
            product: SchemaProduct::Hvigor,
            dialect: SchemaDialect::Draft07,
            expected_sha256: digest,
            target: SchemaTarget::File {
                path: "schemas/module-build-profile.json".to_owned(),
            },
        }];

        let mut session = crate::check::CheckSession::new(
            root.clone(),
            temp.path().join("sdk"),
            CheckProfile::Full,
            LoadBudget::default(),
        )
        .unwrap()
        .with_schema_root(Some(deveco))
        .with_schema_reader(Arc::new(reader))
        .with_schema_plan(plan);
        let report = session.run();
        let config = diagnostics(&session, report.issues());

        assert!(
            config.schema_available,
            "the custom module-build-profile schema is loaded: {config:?}"
        );
        let diagnostic = config
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.path == "entry/build-profile.json5")
            .unwrap_or_else(|| panic!("no module build-profile diagnostic: {config:?}"));
        assert_eq!(diagnostic.source, "schema");
        assert!(
            diagnostic.code.starts_with("schema-"),
            "the shared schema code is used: {diagnostic:?}"
        );
        assert_eq!(diagnostic.severity, Severity::Error);
    }
    #[test]
    fn a_loaded_profile_schema_makes_a_main_pages_violation_a_schema_diagnostic() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        project(&root);
        write(
            &root,
            "entry/src/main/resources/base/profile/main_pages.json",
            "{}",
        );

        let schema =
            r#"{"type":"object","required":["src"],"properties":{"src":{"type":"array"}}}"#;
        let bytes = schema.as_bytes().to_vec();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let deveco = temp.path().join("fake-ide-6.0.0.851");
        std::fs::create_dir_all(&deveco).unwrap();
        let mut reader = MemSchemaReader::new();
        reader.insert(deveco.join("schemas/pages.json"), bytes);
        let plan = vec![RolePlan {
            role: ConfigRole::ProfileMainPages,
            product: SchemaProduct::HarmonyStage,
            dialect: SchemaDialect::Draft07,
            expected_sha256: digest,
            target: SchemaTarget::File {
                path: "schemas/pages.json".to_owned(),
            },
        }];

        let mut session = crate::check::CheckSession::new(
            root.clone(),
            temp.path().join("sdk"),
            CheckProfile::Full,
            LoadBudget::default(),
        )
        .unwrap()
        .with_schema_root(Some(deveco))
        .with_schema_reader(Arc::new(reader))
        .with_schema_plan(plan);
        let report = session.run();
        let config = diagnostics(&session, report.issues());

        assert!(config.schema_available, "{config:?}");
        let diagnostic = config
            .diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.path == "entry/src/main/resources/base/profile/main_pages.json"
                    && diagnostic.source == "schema"
            })
            .unwrap_or_else(|| panic!("no main_pages schema diagnostic: {config:?}"));
        assert!(diagnostic.code.starts_with("schema-"), "{diagnostic:?}");
    }
    #[test]
    fn hapx_check_enumerates_and_checks_form_config_overlays() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        project(&root);
        write(
            &root,
            "entry/src/main/resources/base/profile/form_config.json",
            r#"{ "forms": [ { "name": "Card", "updateEnabled": true } ] }"#,
        );

        let mut session = crate::check::CheckSession::new(
            root.clone(),
            temp.path().join("sdk"),
            CheckProfile::Full,
            LoadBudget::default(),
        )
        .unwrap();
        let report = session.run();
        let config = diagnostics(&session, report.issues());

        let diagnostic = config
            .diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.path == "entry/src/main/resources/base/profile/form_config.json"
                    && diagnostic.code == "config-standard-schema-rule"
            })
            .unwrap_or_else(|| panic!("form_config overlay diagnostic missing: {config:?}"));
        assert!(
            diagnostic.message.contains("update-enabled-fields"),
            "{diagnostic:?}"
        );
    }

    #[test]
    fn a_truncated_load_does_not_report_missing_optional_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        project(&root);

        let mut session = crate::check::CheckSession::new(
            root,
            temp.path().join("sdk"),
            CheckProfile::Full,
            LoadBudget {
                max_files: 0,
                ..LoadBudget::default()
            },
        )
        .unwrap();
        let report = session.run();
        let config = diagnostics(&session, report.issues());

        assert!(report.truncated(), "{report:?}");
        assert!(
            config.missing.is_empty(),
            "a truncated load cannot prove a descriptor absent: {config:?}"
        );
    }
}
