//! The HarmonyOS configuration language: tolerant JSON/JSON5 syntax, schema
//! selection and evaluation, and the protocol-agnostic answers the LSP layer
//! projects.
//!
//! # Layering
//!
//! Nothing under `config_lang` depends on `lsp_types`. The module reads no
//! files, starts no processes and touches no network: schema bytes arrive
//! through [`schema::SchemaReader`], which the state owner calls at load time,
//! and every query works on a [`syntax::ConfigDocument`] it was handed.
//!
//! # Two parsers, two jobs
//!
//! * [`syntax::Cst`] is a **lossless tolerant** tree: every byte is a token,
//!   half-written input recovers, and positions are exact. It never claims a
//!   document is valid.
//! * The `json5` crate, through [`syntax::ConfigDocument::semantic`], is the
//!   **authoritative semantic** parse the repository requires for HarmonyOS
//!   `*.json5`.
//!
//! Schema answers require the semantic parse; syntax answers do not.

pub mod model;
pub mod names;
pub mod paths;
pub mod permission_catalog;
pub mod roles;
pub mod schema;
// The grammar/CST and its shared vocabulary have one owner in `hapx-config`
// Re-exporting the module keeps every `config_lang::syntax` and
// `config_lang::ConfigDocument` path in this crate and its tests intact, while
// the CLI/formatter consume the same parser without going through the LSP.
pub use hapx_config::syntax;

pub use model::{
    CompletionCompleteness, CompletionKind, CompletionOutcome, ConfigAnalysis, ConfigCompletion,
    ConfigDiagnostic, ConfigDialect, ConfigLimits, ConfigRole, Degraded, DiagnosticSeverity,
    HoverOutcome,
};
// The path module's protocol-facing surface: the four queries, the frozen
// target universe the state owner publishes, and the reference type the four
// queries share. The field enum and its table, the key-path segments, the
// resolution vocabulary and the index accessors stay crate-internal — they are
// the model's own shape, and nothing outside this crate matches on them.
pub(crate) use paths::path_definition_target;
pub use paths::{
    ConfigPathRef, PathIndex, PathInputs, PathModule, PathRuleFinding, build_path_index,
    path_completion, path_definitions, path_diagnostics, path_hover, path_references,
    path_rule_findings,
};
pub use permission_catalog::{
    BUNDLED_CATALOG, CATALOG_SCHEMA_VERSION, CatalogError, CatalogMetadata, CatalogNote,
    PermissionCatalog, PermissionEntry,
};
// The name module's protocol-facing surface: the four queries, the frozen
// declaration universe the state owner publishes, the live per-document scan the
// four queries share, and the input shape a load flattens into it. The field
// table, its key-path selectors and the scope-resolution rule stay
// crate-internal — they are the model's own shape, and nothing outside this
// crate matches on them.
pub use names::{
    NameDeclaration, NameDefinition, NameDocument, NameField, NameInputs, NameKind, NameLimits,
    NameModule, NamePosition, NameScan, NameScope, NameScopeState, ProjectNameIndex,
    ProjectNameRef, build_name_index, name_completion, name_definitions, name_diagnostics,
    name_hover, name_references,
};
pub use roles::ConfigLayout;
pub use schema::{
    ADAPTER, FsSchemaReader, MemSchemaReader, RolePlan, RoleSchemaState, SchemaCompleteness,
    SchemaDefinition, SchemaDefinitionKind, SchemaDefinitionOutcome, SchemaDefinitionSource,
    SchemaDialect, SchemaIdentity, SchemaLoad, SchemaMirror, SchemaPresentation, SchemaProduct,
    SchemaReader, SchemaRegistry, SchemaSource, SchemaTarget, VERIFIED_IDE_VERSION, adapter_plan,
    detect_version, evaluate_diagnostic_codes, hapx_keyword_for, hapx_syntax_verdict,
    keyword_to_hapx_code, load_registry, load_registry_with_mirror, load_registry_with_plan,
    measure_differential, normalized_hapx_finding, registry_for, render_path, role_for, sha256_hex,
    unescape_pointer_token,
};
pub use syntax::{ConfigDocument, Cst, CstLimits, DecodedString};
