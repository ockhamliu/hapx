//! Verified configuration schemas: provenance, selection, compilation, and the
//! two query entry points.
//!
//! # Where schemas come from
//!
//! A schema is loaded from an **allowlisted, versioned adapter** over the user's
//! installed DevEco Studio tree. The adapter names each role's file (or JAR
//! member) explicitly; it never searches the installation by file name, and it
//! never matches a schema to a role it was not verified for. `app.json5` and
//! `module.json5` are no exception: their Stage-model schemas are the SDK's
//! `toolchains/modulecheck/{app,module}.json`, and the FA-model
//! `HarmonyProfile.json` schemas in `toolchains/configcheck/` are never borrowed
//! for them (see [`registry`]).
//!
//! # Provenance
//!
//! Every loaded schema records role, product, toolchain version, dialect,
//! SHA-256, the exact relative path it came from and the licensing basis for the
//! bytes; [`SchemaIdentity::provenance`] renders that as one line, which hover
//! shows. A role with no verified schema is [`RoleSchemaState::NoSchema`], and
//! the answers for it are syntax-only — never a guess.
//!
//! # Redistribution
//!
//! Nothing is bundled. Hugging the user's own installation avoids any question
//! of redistributing Huawei's schema files, and it is what makes the recorded
//! SHA-256 meaningful: it identifies the bytes actually used on this machine.

pub mod collection;
pub mod compile;
pub mod definition;
pub mod differential;
pub mod differential_measure;
pub mod evaluate;
pub mod inventory;
pub mod overlay;
pub mod overlay_facts;

mod ecma_regex;
mod jar;
mod mirror;
mod registry;
pub mod rule_differential;

pub use collection::{
    COLLECTION_RULES, CollectionField, CollectionRuleDescriptor, CollectionSpec, CollectionVerdict,
    NameCollection, evaluate_collection, evaluate_collections,
};
pub use compile::{
    AdditionalProperties, Bound, CompiledPattern, CompiledSchema, Contains, Items, SchemaNode,
    SchemaNodeId, SchemaObject, SchemaType,
};
pub use definition::{
    SchemaDefinition, SchemaDefinitionKind, SchemaDefinitionOutcome, SchemaDefinitionSource,
    SchemaPresentation,
};
pub use differential::{
    diagnostic_codes as evaluate_diagnostic_codes, hapx_keyword_for, keyword_to_hapx_code,
    normalized_hapx_finding, render_path, role_for, unescape_pointer_token,
};
pub use differential_measure::{
    hapx_syntax_verdict, measure as measure_differential, registry_for,
};
pub use inventory::{
    Expressibility, INVENTORY, INVENTORY_IDE_VERSION, LedgerObligations, RulePhase, SURVEYED_FILES,
    SurveyedFile, UNINVESTIGATED_FILES, UninvestigatedFile, VendorRule, VendorSurface, ledger,
    non_schema_obligations, surveyed_file,
};
pub use mirror::SchemaMirror;
pub use registry::{
    ADAPTER, EnumAmendment, FsSchemaReader, MemSchemaReader, RolePlan, SchemaLoad, SchemaReader,
    SchemaTarget, SchemaWatchInputs, TOOLCHAIN_LICENSE, VERIFIED_IDE_VERSION, adapter_plan,
    amendments, compile_standard_overlays, detect_version, load_registry,
    load_registry_with_mirror, load_registry_with_plan, schema_generation, sha256_hex,
    watch_inputs,
};
pub use rule_differential::{hapx_rule_verdicts, measure as measure_rule_differential};

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::text::TextPosition;

use super::model::{ConfigAnalysis, ConfigDiagnostic, ConfigLimits, ConfigRole, Degraded};
use super::syntax::ConfigDocument;

/// The product a schema belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SchemaProduct {
    Hvigor,
    Ohpm,
    HarmonyStage,
    Resource,
}

impl SchemaProduct {
    pub const fn name(self) -> &'static str {
        match self {
            SchemaProduct::Hvigor => "hvigor",
            SchemaProduct::Ohpm => "ohpm",
            SchemaProduct::HarmonyStage => "harmony-stage",
            SchemaProduct::Resource => "resource",
        }
    }
}

/// The JSON Schema dialect a document declares (or the absence of one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SchemaDialect {
    Draft04,
    Draft07,
    Unspecified,
}

impl SchemaDialect {
    /// Read a dialect from a schema's `$schema` value.
    pub fn from_schema_uri(uri: &str) -> SchemaDialect {
        if uri.contains("draft-04") {
            SchemaDialect::Draft04
        } else if uri.contains("draft-07") {
            SchemaDialect::Draft07
        } else {
            SchemaDialect::Unspecified
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            SchemaDialect::Draft04 => "draft-04",
            SchemaDialect::Draft07 => "draft-07",
            SchemaDialect::Unspecified => "unspecified",
        }
    }
}

/// Where a schema's bytes came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SchemaSource {
    /// The user's installed toolchain (the only source today).
    Toolchain,
    /// A repository-bundled fallback. None is shipped yet.
    Bundled,
}

impl SchemaSource {
    pub const fn name(self) -> &'static str {
        match self {
            SchemaSource::Toolchain => "toolchain",
            SchemaSource::Bundled => "bundled",
        }
    }
}

/// A loaded schema's identity: everything a `resultId` or a log line needs to
/// distinguish one toolchain's schema from another's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SchemaIdentity {
    pub role: ConfigRole,
    pub product: SchemaProduct,
    /// The toolchain version the adapter was driven with.
    pub version: String,
    pub dialect: SchemaDialect,
    pub sha256: [u8; 32],
    pub source: SchemaSource,
    /// The exact relative path (or `jar!/member`) inside the toolchain root.
    pub origin: String,
    /// The adapter revision that produced this identity.
    pub adapter: &'static str,
    /// The licensing basis for using these bytes, one line. Toolchain bytes are
    /// read in place from the user's own installation and never bundled; a
    /// repository-authored schema states its own basis.
    pub license: &'static str,
    /// The recorded amendment (see [`EnumAmendment`]) that widened this schema
    /// before it was compiled, if any. The vendor bytes keep their own digest:
    /// an amended identity names both the bytes and the widening.
    pub amendment: Option<&'static str>,
}

impl SchemaIdentity {
    /// The lowercase hex SHA-256.
    pub fn sha256_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.sha256 {
            out.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0'));
            out.push(char::from_digit((byte & 0x0f) as u32, 16).unwrap_or('0'));
        }
        out
    }

    /// A short, stable token for a diagnostic `resultId`. An amended schema
    /// carries its amendment token, because the widened answer is not the one
    /// those bytes alone would give.
    pub fn short_token(&self) -> String {
        match self.amendment {
            Some(amendment) => format!(
                "{}:{}:{}:{}:{}",
                self.role.name(),
                self.product.name(),
                self.dialect.name(),
                &self.sha256_hex()[..16],
                amendment
            ),
            None => format!(
                "{}:{}:{}:{}",
                self.role.name(),
                self.product.name(),
                self.dialect.name(),
                &self.sha256_hex()[..16]
            ),
        }
    }

    /// The one-line provenance a user can act on: what the schema describes,
    /// where it came from, which build it was read from, its digest and how it
    /// may be used. Hover shows it; a log line can quote it verbatim.
    pub fn provenance(&self) -> String {
        let amended = match self.amendment {
            Some(amendment) => format!(" · amended {amendment}"),
            None => String::new(),
        };
        format!(
            "{} · {} · {} · build {} · sha256 {}{} · {}",
            self.product.name(),
            self.source.name(),
            self.origin,
            self.version,
            &self.sha256_hex()[..16],
            amended,
            self.license,
        )
    }
}

/// How complete the registry is for the project's roles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaCompleteness {
    /// Every role the adapter claims has a loaded schema (roles it does not
    /// claim are `NoSchema` by policy, not by failure).
    Complete,
    /// At least one claimed role failed to load or compile.
    Partial { reasons: Vec<String> },
    /// No schema at all: no toolchain root, or none of the expected files.
    Missing,
}

impl SchemaCompleteness {
    pub fn is_complete(&self) -> bool {
        matches!(self, SchemaCompleteness::Complete)
    }

    pub fn reasons(&self) -> &[String] {
        match self {
            SchemaCompleteness::Partial { reasons } => reasons,
            SchemaCompleteness::Complete | SchemaCompleteness::Missing => &[],
        }
    }

    pub fn token(&self) -> &'static str {
        match self {
            SchemaCompleteness::Complete => "complete",
            SchemaCompleteness::Partial { .. } => "partial",
            SchemaCompleteness::Missing => "missing",
        }
    }
}

/// One role's schema state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleSchemaState {
    /// A verified schema is loaded.
    Loaded(SchemaIdentity),
    /// The adapter has no verified schema for this role, by policy: syntax and
    /// resource answers only.
    NoSchema { reason: String },
    /// A schema was expected but could not be read or compiled.
    Unavailable { reason: String },
}

impl RoleSchemaState {
    pub const fn name(&self) -> &'static str {
        match self {
            RoleSchemaState::Loaded(_) => "loaded",
            RoleSchemaState::NoSchema { .. } => "no-schema",
            RoleSchemaState::Unavailable { .. } => "unavailable",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            RoleSchemaState::Loaded(_) => None,
            RoleSchemaState::NoSchema { reason } | RoleSchemaState::Unavailable { reason } => {
                Some(reason)
            }
        }
    }
}

/// The compiled schemas this session answers from, one state per role.
///
/// A registry is built once by the state owner ([`load_registry`]) and is then
/// immutable: no request can change which schema answers, so a session's
/// answers cannot drift with a `resultId` that stayed the same.
#[derive(Debug, Clone)]
pub struct SchemaRegistry {
    roles: BTreeMap<ConfigRole, RoleSchema>,
    completeness: SchemaCompleteness,
    limits: ConfigLimits,
}

/// One role's whole Schema surface.
///
/// The three parts are published together on purpose: the state a caller may
/// report, the graph the evaluator walks, and the source tree a definition link
/// measures its ranges against. A role with a compiled Schema that never got a
/// source (a Schema whose bytes the loader could not re-read as a sound tree, or
/// an archive member with no read-only representation published) still validates
/// and still hovers — it simply answers no field definitions, which is the
/// fail-closed half of contract.
#[derive(Debug, Clone)]
struct RoleSchema {
    state: RoleSchemaState,
    compiled: Option<Arc<CompiledSchema>>,
    source: Option<Arc<SchemaDefinitionSource>>,
    standard: Vec<StandardOverlaySchema>,
}

/// One hapx-authored standard JSON Schema overlay compiled for a role.
///
/// The vendor Schema and this overlay are separate compiled graphs with separate
/// identities; the rule id, vendor diagnostic token and origin travel with the
/// graph so a violation can name the rule that produced it.
#[derive(Debug, Clone)]
pub struct StandardOverlaySchema {
    pub rule_id: &'static str,
    pub diagnostic: &'static str,
    pub origin: overlay::RuleOrigin,
    pub schema: Arc<CompiledSchema>,
}

impl StandardOverlaySchema {
    /// Validate one document against this overlay, attributing every violation
    /// to the rule by code and message while keeping the evaluator's range and
    /// severity.
    /// `existing` are the diagnostics already reported for this document. An
    /// overlay never repeats a vendor finding it agrees with: the same range
    /// and keyword code means the vendor Schema already reported the branch,
    /// and the rule's own evidence is its declaration and binding test.
    pub fn diagnostics(
        &self,
        document: &ConfigDocument,
        limits: &ConfigLimits,
        existing: &[ConfigDiagnostic],
    ) -> Vec<ConfigDiagnostic> {
        evaluate::validate_with(&self.schema, document, limits)
            .into_iter()
            .filter(|diagnostic| {
                !existing.iter().any(|reported| {
                    reported.range == diagnostic.range && reported.code == diagnostic.code
                })
            })
            .map(|mut diagnostic| {
                diagnostic.code = "config-standard-schema-rule";
                diagnostic.source = "overlay";
                diagnostic.message = format!(
                    "`{}`: {} — rule: {} — vendor diagnostic: {}",
                    self.rule_id,
                    diagnostic.message,
                    self.origin.citation(),
                    self.diagnostic
                );
                diagnostic
            })
            .collect()
    }
}

impl Default for SchemaRegistry {
    fn default() -> SchemaRegistry {
        SchemaRegistry::empty()
    }
}

impl SchemaRegistry {
    /// A process-local hash of everything this registry can answer from: each
    /// role's state and, for a loaded role, the verified bytes identity the
    /// compiled schema came from, plus the standard overlays.
    ///
    /// It exists so a load can tell whether re-reading the toolchain actually
    /// changed any configuration answer, without comparing compiled graphs.
    /// The hash is never persisted and its numeric value is not a contract;
    /// only equality between two readings of one process is.
    pub(crate) fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.completeness.token().hash(&mut hasher);
        self.completeness.reasons().hash(&mut hasher);
        for (role, schema) in &self.roles {
            role.hash(&mut hasher);
            schema.state.name().hash(&mut hasher);
            match &schema.state {
                RoleSchemaState::Loaded(identity) => identity.hash(&mut hasher),
                RoleSchemaState::NoSchema { reason } | RoleSchemaState::Unavailable { reason } => {
                    reason.hash(&mut hasher)
                }
            }
            for overlay in &schema.standard {
                overlay.rule_id.hash(&mut hasher);
                overlay.diagnostic.hash(&mut hasher);
            }
        }
        hasher.finish()
    }
}

impl SchemaRegistry {
    /// A registry with no **vendor** schema for any role: every configuration
    /// document gets syntax answers plus the hapx-authored standard Schema
    /// overlays, which need no toolchain bytes. This is the honest state when no
    /// toolchain was found, and the state the hermetic tests start from.
    pub fn empty() -> SchemaRegistry {
        SchemaRegistry::from_states(
            ConfigRole::ALL
                .iter()
                .map(|role| {
                    (
                        *role,
                        RoleSchemaState::NoSchema {
                            reason: "no schema registry was built".to_string(),
                        },
                    )
                })
                .collect(),
            ConfigLimits::default(),
        )
    }

    pub(crate) fn from_states(
        roles: BTreeMap<ConfigRole, RoleSchemaState>,
        limits: ConfigLimits,
    ) -> SchemaRegistry {
        let mut reasons = Vec::new();
        for role in ConfigRole::ALL {
            if let Some(RoleSchemaState::Unavailable { reason }) = roles.get(role) {
                reasons.push(format!("{}: {reason}", role.name()));
            }
        }
        let loaded = roles
            .values()
            .any(|state| matches!(state, RoleSchemaState::Loaded(_)));
        let completeness = if !reasons.is_empty() {
            SchemaCompleteness::Partial { reasons }
        } else if loaded {
            SchemaCompleteness::Complete
        } else {
            SchemaCompleteness::Missing
        };
        let mut registry = SchemaRegistry {
            roles: roles
                .into_iter()
                .map(|(role, state)| {
                    (
                        role,
                        RoleSchema {
                            state,
                            compiled: None,
                            source: None,
                            standard: Vec::new(),
                        },
                    )
                })
                .collect(),
            completeness,
            limits: limits.clone(),
        };
        // The standard Schema overlays are repository-authored and need no
        // vendor bytes, so every registry carries them — including one with no
        // toolchain, where they are the only schema rules that can answer.
        for role in ConfigRole::ALL {
            if let Ok(overlays) = registry::compile_standard_overlays(*role, &limits) {
                registry.attach_standard(*role, overlays);
            }
        }
        registry
    }

    pub(crate) fn attach(&mut self, role: ConfigRole, schema: Arc<CompiledSchema>) {
        if let Some(entry) = self.roles.get_mut(&role) {
            entry.compiled = Some(schema);
        }
    }

    /// Publish the compiled hapx standard Schema overlays for one role.
    pub(crate) fn attach_standard(
        &mut self,
        role: ConfigRole,
        overlays: Vec<StandardOverlaySchema>,
    ) {
        if let Some(entry) = self.roles.get_mut(&role) {
            entry.standard = overlays;
        }
    }

    /// The standard Schema overlays that apply to `role`, in declaration order.
    pub fn standard_overlays(&self, role: ConfigRole) -> &[StandardOverlaySchema] {
        self.roles
            .get(&role)
            .map(|entry| entry.standard.as_slice())
            .unwrap_or(&[])
    }

    /// Publish the source tree one role's field definitions are measured in.
    ///
    /// Load-time only, by the same caller that attached the compiled Schema, so
    /// a query can reach a position without opening a file.
    pub(crate) fn attach_source(&mut self, role: ConfigRole, source: Arc<SchemaDefinitionSource>) {
        if let Some(entry) = self.roles.get_mut(&role) {
            entry.source = Some(source);
        }
    }

    pub fn limits(&self) -> &ConfigLimits {
        &self.limits
    }

    pub fn completeness(&self) -> &SchemaCompleteness {
        &self.completeness
    }

    pub fn state(&self, role: ConfigRole) -> RoleSchemaState {
        self.roles
            .get(&role)
            .map(|entry| entry.state.clone())
            .unwrap_or(RoleSchemaState::NoSchema {
                reason: "unknown role".to_string(),
            })
    }

    pub fn identity(&self, role: ConfigRole) -> Option<&SchemaIdentity> {
        match self.roles.get(&role).map(|entry| &entry.state) {
            Some(RoleSchemaState::Loaded(identity)) => Some(identity),
            _ => None,
        }
    }

    pub fn compiled(&self, role: ConfigRole) -> Option<&Arc<CompiledSchema>> {
        self.roles
            .get(&role)
            .and_then(|entry| entry.compiled.as_ref())
    }

    /// The source tree `role`'s definitions are measured against, when the load
    /// published one.
    pub fn schema_source(&self, role: ConfigRole) -> Option<&Arc<SchemaDefinitionSource>> {
        self.roles
            .get(&role)
            .and_then(|entry| entry.source.as_ref())
    }

    /// Analyze one caret position: completions, hover and schema diagnostics.
    ///
    /// This is the whole query surface the LSP layer uses; it performs no IO.
    pub fn analyze(
        &self,
        document: &ConfigDocument,
        role: ConfigRole,
        offset: TextPosition,
    ) -> ConfigAnalysis {
        let mut analysis = evaluate::analyze(self, document, role, offset);
        if let RoleSchemaState::NoSchema { reason } | RoleSchemaState::Unavailable { reason } =
            self.state(role)
        {
            analysis.degraded.push(Degraded::NoSchema { role, reason });
            if !matches!(
                analysis.completions.completeness,
                super::model::CompletionCompleteness::Unavailable
            ) && analysis.completions.items.is_empty()
            {
                analysis.completions.completeness =
                    super::model::CompletionCompleteness::Unavailable;
            }
        }
        analysis
    }

    /// Validate a whole document against its role's schema and every hapx
    /// standard Schema overlay declared for that role.
    ///
    /// The overlay graph is evaluated by the same engine as the vendor Schema.
    /// A violation is attributed to its rule by code and message, and retains
    /// the evaluator's exact range and the overlay's error severity.
    pub fn validate(&self, document: &ConfigDocument, role: ConfigRole) -> Vec<ConfigDiagnostic> {
        let mut diagnostics = evaluate::validate(self, document, role);
        for overlay in self.standard_overlays(role) {
            let extra = overlay.diagnostics(document, &self.limits, &diagnostics);
            diagnostics.extend(extra);
        }
        diagnostics
    }

    /// Where in the role's Schema the field the caret is on is declared.
    ///
    /// The contract, and it reads no file: the answer comes from the
    /// source tree the load published, and the caret is attributed by
    /// [`evaluate::Caret`] — the same boundary rules hover and completion follow.
    /// Every miss case is the empty answer, not a location: a role with no
    /// Schema, a Schema with no published source, a caret that is not on a
    /// member key, a key the Schema does not declare, a broken document.
    pub fn field_definitions(
        &self,
        document: &ConfigDocument,
        role: ConfigRole,
        offset: TextPosition,
    ) -> definition::SchemaDefinitionOutcome {
        let Some(source) = self.schema_source(role) else {
            return definition::SchemaDefinitionOutcome::empty();
        };
        definition::definitions_at(source, document, offset, &self.limits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialect_is_read_from_the_schema_uri() {
        assert_eq!(
            SchemaDialect::from_schema_uri("http://json-schema.org/draft-04/schema#"),
            SchemaDialect::Draft04
        );
        assert_eq!(
            SchemaDialect::from_schema_uri("http://json-schema.org/draft-07/schema#"),
            SchemaDialect::Draft07
        );
        assert_eq!(
            SchemaDialect::from_schema_uri("https://json-schema.org/schema"),
            SchemaDialect::Unspecified
        );
    }

    #[test]
    fn an_empty_registry_claims_no_schema_and_says_so() {
        let registry = SchemaRegistry::empty();
        assert_eq!(registry.completeness(), &SchemaCompleteness::Missing);
        for role in ConfigRole::ALL {
            assert!(registry.identity(*role).is_none(), "{role:?}");
            assert!(matches!(
                registry.state(*role),
                RoleSchemaState::NoSchema { .. }
            ));
        }
    }

    #[test]
    fn the_identity_token_is_short_and_role_specific() {
        let identity = SchemaIdentity {
            role: ConfigRole::ElementResource,
            product: SchemaProduct::Resource,
            version: "26.0.0.821".to_string(),
            dialect: SchemaDialect::Draft07,
            sha256: [0xab; 32],
            source: SchemaSource::Toolchain,
            origin: "jar!/elementResourceSchema.json".to_string(),
            adapter: ADAPTER,
            license: TOOLCHAIN_LICENSE,
            amendment: None,
        };
        assert_eq!(identity.sha256_hex(), "ab".repeat(32));
        let token = identity.short_token();
        assert!(
            token.starts_with("element-resource:resource:draft-07:"),
            "{token}"
        );
        assert_eq!(
            token.len(),
            "element-resource:resource:draft-07:".len() + 16
        );
    }
}
