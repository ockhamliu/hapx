//! Protocol-free configuration-language values shared by the language server
//! and the formatter backend.
//!
//! These are byte-range values only: no LSP type, no filesystem handle and no
//! schema object appears here. The language server re-exports this vocabulary
//! from its `config_lang::model` facade, so its public paths stay stable while
//! the definition has exactly one owner.

use std::path::Path;

use text_size::TextRange;

/// Which tolerant syntax the configuration pipeline parses.
///
/// Both dialects accept the JSON5 superset (bare keys, single quotes,
/// comments, trailing commas, `\x`/`\u` escapes, line continuations). HarmonyOS
/// tooling parses its `.json` resources through the same relaxed path, so
/// treating `.json` strictly for diagnostics would produce findings the real
/// build does not produce. The dialect therefore records which spelling the
/// document reports, and the semantic acceptance of both is the shared
/// `json5`/`serde_json` rule in [`crate::format`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigDialect {
    Json,
    Json5,
}

impl ConfigDialect {
    pub const fn name(self) -> &'static str {
        match self {
            ConfigDialect::Json => "json",
            ConfigDialect::Json5 => "json5",
        }
    }

    /// The dialect a path's extension names, when it names one.
    pub fn from_path(path: &Path) -> Option<ConfigDialect> {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("json") => Some(ConfigDialect::Json),
            Some("json5") => Some(ConfigDialect::Json5),
            _ => None,
        }
    }
}

/// The role a configuration file plays in a HarmonyOS project.
///
/// The role is what the schema registry maps to a schema; a role with no
/// verified schema (today: `ProfilePayload`, and any document no project role
/// claims) degrades to syntax plus resource references instead of borrowing a
/// similar-looking schema.
///
/// A `profile/` payload's **purpose** is part of its role because the verified
/// schemas are per-purpose: `main_pages.json`, `backup_config.json` and
/// `form_config.json` are different documents that share a directory and a role
/// is the only thing that may select a schema. A profile file whose purpose no
/// verified source names
/// stays [`ConfigRole::ProfilePayload`] — a file name alone is not evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConfigRole {
    /// `<project>/build-profile.json5`
    ProjectBuildProfile,
    /// `<module>/build-profile.json5`
    ModuleBuildProfile,
    /// `<project>/oh-package.json5`
    ProjectPackage,
    /// `<module>/oh-package.json5`
    ModulePackage,
    /// `<project>/AppScope/app.json5`
    AppManifest,
    /// `<module>/src/main/module.json5`
    ModuleManifest,
    /// `<module>/src/main/config.json` — the FA legacy module configuration.
    ///
    /// The document model is the FA one (`app`/`deviceConfig`/`module` at the
    /// top level), not the Stage `module.json5` wrapper. No single vendor
    /// schema is pinned: the installation ships rich/lite variants selected by
    /// the device type, which hapx does not choose. The role exists so the FA
    /// rules read the document the vendor's FA branch actually validates.
    FaModuleConfig,
    /// `<resource-root>/<variant>/element/*.json`
    ElementResource,
    /// `<resource-root>/<variant>/profile/main_pages.json`
    ProfileMainPages,
    /// `<resource-root>/<variant>/profile/backup_config.json`
    ProfileBackupConfig,
    /// `<resource-root>/<variant>/profile/form_config.json`
    ///
    /// The form configuration document `ValidateUtil.checkUpdateEnable` runs
    /// on. Its verified schema is the SDK's `modulecheck/forms.json`.
    FormConfig,
    /// A `<resource-root>/<variant>/profile/*.json` payload whose purpose no
    /// verified source names: syntax plus resource references only.
    ProfilePayload,
    /// `<project>/hvigor/hvigor-config.json5`
    ProjectHvigorConfig,
    /// `<project>/code-linter.json5`
    ProjectCodeLinter,
    /// A JSON/JSON5 file no project role claims: syntax only.
    Unknown,
}

impl ConfigRole {
    /// A stable, lower-case name for logs, `resultId` inputs and completions.
    pub const fn name(self) -> &'static str {
        match self {
            ConfigRole::ProjectBuildProfile => "project-build-profile",
            ConfigRole::ModuleBuildProfile => "module-build-profile",
            ConfigRole::ProjectPackage => "project-package",
            ConfigRole::ModulePackage => "module-package",
            ConfigRole::AppManifest => "app-manifest",
            ConfigRole::ModuleManifest => "module-manifest",
            ConfigRole::FaModuleConfig => "fa-module-config",
            ConfigRole::ElementResource => "element-resource",
            ConfigRole::ProfileMainPages => "profile-main-pages",
            ConfigRole::ProfileBackupConfig => "profile-backup-config",
            ConfigRole::FormConfig => "form-config",
            ConfigRole::ProfilePayload => "profile-payload",
            ConfigRole::ProjectHvigorConfig => "project-hvigor-config",
            ConfigRole::ProjectCodeLinter => "project-code-linter",
            ConfigRole::Unknown => "unknown",
        }
    }

    /// Every role, in a stable order. Used to build a registry with one state
    /// per role and to make "no role is silently absent" testable.
    pub const ALL: &'static [ConfigRole] = &[
        ConfigRole::ProjectBuildProfile,
        ConfigRole::ModuleBuildProfile,
        ConfigRole::ProjectPackage,
        ConfigRole::ModulePackage,
        ConfigRole::AppManifest,
        ConfigRole::ModuleManifest,
        ConfigRole::FaModuleConfig,
        ConfigRole::ElementResource,
        ConfigRole::ProfileMainPages,
        ConfigRole::ProfileBackupConfig,
        ConfigRole::FormConfig,
        ConfigRole::ProfilePayload,
        ConfigRole::ProjectHvigorConfig,
        ConfigRole::ProjectCodeLinter,
        ConfigRole::Unknown,
    ];
}

/// Severity of a configuration diagnostic, spelled without `lsp_types`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

/// One configuration diagnostic: syntax, schema, or resource reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    pub range: TextRange,
    pub severity: DiagnosticSeverity,
    /// A stable machine-readable code (`json5-syntax`, `schema-required`, ...).
    pub code: &'static str,
    pub message: String,
    /// The producer: `json5`, `schema`, or `resource`.
    pub source: &'static str,
}

impl ConfigDiagnostic {
    pub fn new(
        range: TextRange,
        severity: DiagnosticSeverity,
        code: &'static str,
        message: impl Into<String>,
        source: &'static str,
    ) -> ConfigDiagnostic {
        ConfigDiagnostic {
            range,
            severity,
            code,
            message: message.into(),
            source,
        }
    }
}

/// Why an answer is smaller than the truth. Every truncation reports one, so a
/// degraded answer is observable instead of silent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Degraded {
    /// A cap was reached (candidates, diagnostics, nodes, depth, regex bytes).
    Budget { what: &'static str, limit: usize },
    /// No verified schema matched the document's role.
    NoSchema { role: ConfigRole, reason: String },
    /// A schema was loaded but something about it was not fully understood.
    Schema { reason: String },
    /// A versioned catalog was requested but could not be used. Completion
    /// reports `Unavailable` rather than an empty list that would claim the
    /// catalog has no candidates.
    Catalog { reason: String },
    /// The document did not parse well enough to answer.
    Syntax { reason: String },
}

impl Degraded {
    pub fn message(&self) -> String {
        match self {
            Degraded::Budget { what, limit } => {
                format!("stopped at the {what} budget of {limit}")
            }
            Degraded::NoSchema { role, reason } => {
                format!("no schema for role {}: {reason}", role.name())
            }
            Degraded::Schema { reason } => format!("schema degraded: {reason}"),
            Degraded::Catalog { reason } => format!("catalog degraded: {reason}"),
            Degraded::Syntax { reason } => format!("syntax degraded: {reason}"),
        }
    }
}

/// The budgets every configuration query runs under.
///
/// The defaults are the P0 values the plan names. They are fields, not
/// constants, so a test can drive the truncation path with a one-candidate
/// budget and assert the observable truncation instead of hoping a large
/// fixture trips it.
///
/// There is deliberately **no hover byte budget**: a hover is a
/// reader-requested view of one schema node, so it returns the node's title,
/// type, description, every enumerated value, default and deprecation in full.
/// What bounds it is the schema input's own byte limit plus the node budget
/// above — the resource protections that decide how much schema *exists*, not a
/// fixed prefix budget that would cut the answer's tail and its Markdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLimits {
    pub max_completions: usize,
    /// One schema document's node budget.
    pub max_schema_nodes: usize,
    pub max_ref_depth: usize,
    /// Number of regex bytes a single `pattern` may hold.
    pub max_pattern_bytes: usize,
    pub max_regex_size: usize,
    pub max_diagnostics: usize,
    pub max_string_bytes: usize,
}

impl Default for ConfigLimits {
    fn default() -> ConfigLimits {
        ConfigLimits {
            max_completions: 256,
            max_schema_nodes: 200_000,
            max_ref_depth: 32,
            max_pattern_bytes: 4 * 1024,
            max_regex_size: 1 << 20,
            max_diagnostics: 256,
            max_string_bytes: 64 * 1024,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_has_a_distinct_stable_name() {
        let mut names: Vec<&str> = ConfigRole::ALL.iter().map(|role| role.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ConfigRole::ALL.len());
    }

    #[test]
    fn the_default_limits_are_the_p0_values() {
        let limits = ConfigLimits::default();
        assert_eq!(limits.max_completions, 256);
        assert_eq!(limits.max_ref_depth, 32);
        assert!(limits.max_diagnostics > 0);
    }
}
