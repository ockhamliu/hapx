//! Declarative **schema overlays**: hapx's own, typed rule vocabulary.
//!
//! # The three layers
//!
//! A HarmonyOS configuration rule has three possible homes, and this module is
//! the second one:
//!
//! 1. the **vendor schema** — everything a static `if`/`then`/`else`,
//!    `required`, `enum` or `const` can already state. It is compiled and
//!    evaluated by [`super::compile`] and [`super::evaluate`]; nothing here
//!    duplicates it.
//! 2. a **declarative overlay** — a hapx-authored, typed statement about a
//!    fact a vendor schema cannot see: another document's value, or a fact a
//!    load froze. This module owns that vocabulary and one evaluator per
//!    family.
//! 3. the **frozen facts** — the values a load published. The evaluator reads
//!    them through [`ConfigFacts`]; it reads nothing else.
//!
//! Only facts a standard schema cannot express belong in layer 2. A constraint
//! that is a static `enum`, `const`, `required` or `if`/`then`/`else` stays in
//! the vendor schema, and a context with a finite, known set of values is
//! projected into one — the overlay vocabulary is deliberately small.
//!
//! # One evaluator per family, fields as parameters
//!
//! A rule names a [`RelationSpec`] and the [`FieldRef`]s it reads. The
//! evaluator dispatches on the *declared* specification, never on a field's
//! spelling: there is no `if key == "modelVersion"` anywhere. Adding another
//! field of the same family is a declaration and a data test, not new code. A
//! field is a reference here only because a [`FieldRef`] names it — a plain
//! string whose *name* contains `name` or `path` is never guessed into a
//! reference.
//!
//! # What this revision implements, and what it does not
//!
//! Implemented: the `relation` family, with two specifications — `Equal` (the
//! same text in two configuration contexts) and `VersionInRange` (a declared
//! version inside a window a second declared fact publishes). This is issue
//! 's first batch: a **pure** evaluator with its own hermetic fixtures, and
//! observable compatibility kept for the existing
//! `srcEntry`/`srcPath`/`main`/`types`/`file:` behaviours (this module does not
//! touch [`super::super::paths`]).
//!
//! Implemented from: the `sdk` family. [`SdkRuleDescriptor`] declares
//! a configuration value that is only admissible for a stated
//! role/component/API-level window, and evaluates it against the typed
//! [`SdkFactSource`]. The allowed values are **facts** (a named matrix row),
//! never constants in the declaration, because the vendor publishes them; a
//! missing component, API level, matrix row or field is `Unknown`, and a rule
//! added for the same family is a declaration plus a data test.
//!
//! Deliberately not implemented here:
//!
//! * the `path`, `declaration` and `reference` families. Their tokens are
//!   **reserved** in the vocabulary, and [`SemanticFamily::resolve`] refuses
//!   one with [`DescriptorError::FamilyNotImplemented`] instead of letting it
//!   be evaluated on a guess.
//! * the protocol projection itself. [`super::overlay_facts`] turns an outcome
//!   into a finding with a source range; `features/config.rs` projects that one
//!   finding into a diagnostic, hover, completion candidate or definition. The
//!   evaluation stays protocol-free.
//! * the overlay's identity is separated from the vendor schema's
//!   ([`OverlayIdentity`] vs [`super::SchemaIdentity`], combined by
//!   [`CompositeIdentity`]); the vendor digest is never replaced. A query folds
//!   [`overlay_identity`], [`relation_rules_digest`] and the facts digest into
//!   its `resultId`; the vendor token stays its own half.
//!
//! # Failure is explicit
//!
//! A descriptor that names an unknown vocabulary or an unusable query path, or
//! whose two operands are the same field, is a [`DescriptorError`]. A missing
//! or incomplete fact, an unreadable version, a range that cannot be parsed and
//! a value over a budget are all [`RelationOutcome::Unknown`] — never a pass
//! and never a violation. Only a *proven* absence of a required operand and a
//! *proven* mismatch are violations.
//!
//! # Purity
//!
//! Nothing here reads a document, a schema, a directory or the environment. The
//! facts arrive already frozen, and an evaluation is a fold over them.

use super::collection::{COLLECTION_RULES, CollectionRuleDescriptor};
use std::collections::BTreeMap;
use std::fmt;

use super::super::model::ConfigRole;

/// The vocabulary revision every descriptor names.
///
/// It is part of a descriptor's identity exactly as the vendor adapter revision
/// is part of a schema's: a semantic change to a family or a specification is a
/// new token, so an old descriptor cannot be silently reinterpreted by a new
/// build.
pub const OVERLAY_VOCABULARY: &str = "hapx-config-overlay/1";

/// The most digits one version component may hold (`u64::MAX` fits in 20).
const MAX_COMPONENT_DIGITS: usize = 18;

/// The most dot-separated components a version may hold.
const MAX_COMPONENTS: usize = 8;

/// The semantic families the vocabulary reserves.
///
/// `relation`, `sdk`, `collection` and `path` (in
/// [`paths`](crate::config_lang::paths)) have evaluators; `declaration` and
/// `reference` are reserved tokens: they exist so that a declaration naming one
/// is recognised and refused, not mistaken for an unknown vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SemanticFamily {
    /// A relation between two configuration contexts, or between a context and
    /// a published fact: equality, a version window, or a dependency fact.
    Relation,
    /// An SDK business-matrix or resource-type rule: a configuration value that
    /// is admissible only for a declared SDK component and API-level window.
    Sdk,
    /// A path-valued field: its base, target kind, scheme and visibility.
    ///
    /// This revision **declares** the family ([`PATH_FAMILY`]) but evaluates it
    /// in `config_lang::paths` against the frozen path index, not over
    /// [`ConfigFacts`]. [`SemanticFamily::resolve`] therefore still refuses the
    /// token: a descriptor decoded from bytes has no evaluator here, and the
    /// declarations are consumed by the path model instead.
    Path,
    /// A whole-collection constraint: a membership partition, a per-element
    /// resource kind, case-insensitive name uniqueness or a cardinality over
    /// one member. Evaluated by `schema::collection` over frozen facts.
    Collection,
    /// A declaration site and the scope it declares in. Reserved.
    Declaration,
    /// A reference site and the declaration it names. Reserved (see ).
    Reference,
}

impl SemanticFamily {
    /// The stable, lower-case token a declaration spells.
    pub const fn token(self) -> &'static str {
        match self {
            SemanticFamily::Relation => "relation",
            SemanticFamily::Sdk => "sdk",
            SemanticFamily::Path => "path",
            SemanticFamily::Collection => "collection",
            SemanticFamily::Declaration => "declaration",
            SemanticFamily::Reference => "reference",
        }
    }

    /// The family `token` names, or `None` for a token the vocabulary does not
    /// reserve.
    pub fn from_token(token: &str) -> Option<SemanticFamily> {
        match token {
            "relation" => Some(SemanticFamily::Relation),
            "sdk" => Some(SemanticFamily::Sdk),
            "path" => Some(SemanticFamily::Path),
            "collection" => Some(SemanticFamily::Collection),
            "declaration" => Some(SemanticFamily::Declaration),
            "reference" => Some(SemanticFamily::Reference),
            _ => None,
        }
    }

    /// Whether this revision has an evaluator for the family.
    pub const fn implemented(self) -> bool {
        matches!(
            self,
            SemanticFamily::Relation | SemanticFamily::Sdk | SemanticFamily::Collection
        )
    }

    /// Resolve a family token, refusing anything this revision cannot evaluate.
    ///
    /// This is the vocabulary's meta-validation: an unreserved token is
    /// [`DescriptorError::UnknownFamily`] and a reserved-but-unimplemented one
    /// is [`DescriptorError::FamilyNotImplemented`]. A caller that decodes a
    /// declaration from bytes therefore fails closed rather than falling back
    /// to "ignore what you do not understand".
    pub fn resolve(token: &str) -> Result<SemanticFamily, DescriptorError> {
        match SemanticFamily::from_token(token) {
            Some(family) if family.implemented() => Ok(family),
            Some(family) => Err(DescriptorError::FamilyNotImplemented { family }),
            None => Err(DescriptorError::UnknownFamily {
                found: token.to_string(),
            }),
        }
    }
}

// --------------------------------------------------------------------- facts

/// One declared field a relation reads: a context plus a key path inside it.
///
/// `context` is an opaque key the caller chose (a role, a document's path, a
/// fact source); the evaluator compares it by exact equality and never parses
/// it. `path` is the exact sequence of object keys, so a shorter, longer or
/// differently-spelled key path is a different field, not a fuzzy match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldRef {
    pub context: &'static str,
    pub path: &'static [&'static str],
}

impl FieldRef {
    pub const fn new(context: &'static str, path: &'static [&'static str]) -> FieldRef {
        FieldRef { context, path }
    }
}

/// What the frozen facts say about one declared field.
///
/// The three states are deliberately distinct: [`FactValue::Absent`] is
/// evidence, while [`FactValue::Unknown`] is the *absence of evidence*, and
/// conflating them is exactly what turns a missing index entry into a false
/// positive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactValue {
    /// The context is part of the facts and the field holds this text.
    Text(String),
    /// The context is part of the facts and the field is **proven** absent.
    Absent,
    /// The context is part of the facts and the field is a container with no
    /// members. It is evidence ("present and empty"), not [`Absent`](Self::Absent)
    /// and not [`Unknown`](Self::Unknown): a whole-collection rule must be able
    /// to tell an empty array from one no load enumerated.
    Empty,
    /// The context is absent from the facts, the field is unenumerated, or an
    /// index was incomplete: the evaluator cannot decide and says so.
    Unknown(&'static str),
}

/// The frozen field facts a relation reads.
///
/// A load publishes one of these; the evaluator never mutates it and never
/// reaches past it. Publishing a new snapshot is how a change — a reload, a
/// closed buffer, a deleted fact — reaches a query, and the new snapshot simply
/// does not hold the removed context, which is why no stale answer survives a
/// publication.
#[derive(Debug, Clone, Default)]
pub struct ConfigFacts {
    contexts: BTreeMap<String, BTreeMap<Vec<String>, FactValue>>,
    /// The bytes one field's value was published from. A project document
    /// needs none (its value is the text); a toolchain-published fact carries
    /// the vendor files it was read from, so a finding can cite them.
    provenances: BTreeMap<(String, Vec<String>), Vec<SdkFactProvenance>>,
}

impl ConfigFacts {
    pub fn new() -> ConfigFacts {
        ConfigFacts::default()
    }

    /// Record one context's field value. A second insert for the same field
    /// replaces the first, so a snapshot carries one value per field.
    pub fn insert(&mut self, context: &str, path: &[&str], value: FactValue) {
        self.contexts
            .entry(context.to_string())
            .or_default()
            .insert(
                path.iter().map(|segment| (*segment).to_string()).collect(),
                value,
            );
    }

    /// Attach one source citation to the field at `path`.
    ///
    /// A field may have more than one source (the supported model window is
    /// assembled from two vendor files), so citations accumulate in insert
    /// order rather than replacing each other.
    pub fn add_provenance(&mut self, context: &str, path: &[&str], provenance: SdkFactProvenance) {
        self.provenances
            .entry((
                context.to_string(),
                path.iter().map(|segment| (*segment).to_string()).collect(),
            ))
            .or_default()
            .push(provenance);
    }

    /// The citations `reference`'s value was published from, in insert order.
    pub fn provenances(&self, reference: &FieldRef) -> Vec<SdkFactProvenance> {
        self.provenances
            .get(&(
                reference.context.to_string(),
                reference
                    .path
                    .iter()
                    .map(|segment| (*segment).to_string())
                    .collect(),
            ))
            .cloned()
            .unwrap_or_default()
    }

    /// Whether `context` contributed at least one field.
    pub fn has_context(&self, context: &str) -> bool {
        self.contexts
            .get(context)
            .is_some_and(|fields| !fields.is_empty())
    }

    /// The fact at exactly `path`, when the context enumerated it. `None` means
    /// the field was never enumerated, which is different from an explicit
    /// [`FactValue::Unknown`] the producer published.
    pub fn field(&self, context: &str, path: &[&str]) -> Option<&FactValue> {
        let fields = self.contexts.get(context)?;
        let key: Vec<String> = path.iter().map(|segment| (*segment).to_string()).collect();
        fields.get(&key)
    }

    /// Every enumerated `(path, value)` pair of `context`, sorted by path.
    ///
    /// A producer that must select one member of an array (the target product,
    /// for example) reads the flattened paths here instead of relying on field
    /// order; a context that contributed nothing yields no pairs.
    pub fn entries(&self, context: &str) -> impl Iterator<Item = (&[String], &FactValue)> {
        self.contexts
            .get(context)
            .into_iter()
            .flat_map(|fields| fields.iter().map(|(path, value)| (path.as_slice(), value)))
    }

    /// The numeric child indices of the fact path `prefix`, sorted.
    ///
    /// An array is flattened into `prefix.<index>` facts, so this is how a
    /// whole-collection rule enumerates its members without re-reading the
    /// document. A prefix with no numeric children yields nothing: an empty or
    /// absent array, which the caller distinguishes by the context it reads.
    pub fn indices(&self, context: &str, prefix: &[&str]) -> Vec<usize> {
        let Some(fields) = self.contexts.get(context) else {
            return Vec::new();
        };
        let mut indices: Vec<usize> = fields
            .keys()
            .filter_map(|path| {
                if path.len() <= prefix.len() {
                    return None;
                }
                if !path
                    .iter()
                    .zip(prefix)
                    .all(|(segment, expected)| segment == expected)
                {
                    return None;
                }
                path.get(prefix.len())?.parse().ok()
            })
            .collect();
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    /// Every text value of `context` whose last path segment is `name`.
    ///
    /// Canonical SDK fields use this to compare all occurrences (top-level and
    /// nested `app.products[]`): one value can be promoted, disagreement is
    /// ambiguous and must stay `Unknown`.
    pub fn field_values_named(&self, context: &str, name: &str) -> Vec<&str> {
        let Some(fields) = self.contexts.get(context) else {
            return Vec::new();
        };
        fields
            .iter()
            .filter_map(|(path, value)| match value {
                FactValue::Text(text) if path.last().is_some_and(|segment| segment == name) => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect()
    }

    /// A stable digest of every context, field and value in the snapshot.
    ///
    /// The configuration `resultId` folds this value, so a fact changing in
    /// another document (an unsaved `modelVersion`, a deleted field) moves the
    /// report even though this document's own text did not.
    pub fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        let mut input = |part: &str| {
            hasher.update(part.as_bytes());
            hasher.update([0xff]);
        };
        input("hapx-config-facts/1");
        for (context, fields) in &self.contexts {
            input("context");
            input(context);
            for (path, value) in fields {
                input("field");
                for segment in path {
                    input(segment);
                }
                match value {
                    FactValue::Text(text) => {
                        input("text");
                        input(text);
                    }
                    FactValue::Absent => input("absent"),
                    FactValue::Empty => input("empty"),
                    FactValue::Unknown(reason) => {
                        input("unknown");
                        input(reason);
                    }
                }
            }
        }
        for ((context, path), citations) in &self.provenances {
            input("cited-field");
            input(context);
            for segment in path {
                input(segment);
            }
            for citation in citations {
                input(&citation.citation());
            }
        }
        let digest = hasher.finalize();
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The fact `reference` names.
    ///
    /// A context the facts do not hold and a field they did not enumerate are
    /// both [`FactValue::Unknown`]: not being in the index is not evidence that
    /// the field is absent from the document.
    pub fn value(&self, reference: &FieldRef) -> FactValue {
        let Some(fields) = self.contexts.get(reference.context) else {
            return FactValue::Unknown("the context is not part of the frozen facts");
        };
        let path: Vec<String> = reference
            .path
            .iter()
            .map(|segment| (*segment).to_string())
            .collect();
        match fields.get(&path) {
            Some(value) => value.clone(),
            None => FactValue::Unknown("the field is not part of the frozen facts"),
        }
    }
}

// ------------------------------------------------------------------ versions

/// Why a version or a version window could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionError {
    /// The text was empty, or carried an empty dot-separated component.
    Empty,
    /// A component was not a run of decimal digits.
    NotDigits,
    /// A component was longer than [`MAX_COMPONENT_DIGITS`].
    ComponentTooLong,
    /// The version had more than [`MAX_COMPONENTS`] components.
    TooManyComponents,
    /// A window fact did not carry exactly two comma-separated bounds.
    MalformedWindow,
    /// A window fact's lower bound was above its upper bound.
    InvertedWindow,
}

impl fmt::Display for VersionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            VersionError::Empty => "an empty version",
            VersionError::NotDigits => "a component that is not decimal digits",
            VersionError::ComponentTooLong => "a component over 18 digits",
            VersionError::TooManyComponents => "more than 8 components",
            VersionError::MalformedWindow => "a window that is not `<min>,<max>`",
            VersionError::InvertedWindow => "a lower bound above its upper bound",
        };
        formatter.write_str(text)
    }
}

/// A dotted-decimal version.
///
/// Comparison is numeric, component by component, with a missing component read
/// as zero: `6.0` and `6.0.0` are the same version, which is what a
/// configuration `modelVersion` needs when one document writes the trailing
/// zero and another does not. The components keep the spelling they were parsed
/// from, so a message can quote the document's own text.
#[derive(Debug, Clone)]
pub struct Version {
    components: Vec<u64>,
}

impl Version {
    /// Parse a dotted-decimal version.
    pub fn parse(text: &str) -> Result<Version, VersionError> {
        if text.is_empty() {
            return Err(VersionError::Empty);
        }
        let mut components = Vec::new();
        for component in text.split('.') {
            if component.is_empty() {
                return Err(VersionError::Empty);
            }
            if !component.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(VersionError::NotDigits);
            }
            if component.len() > MAX_COMPONENT_DIGITS {
                return Err(VersionError::ComponentTooLong);
            }
            let value = component
                .parse::<u64>()
                .map_err(|_| VersionError::ComponentTooLong)?;
            components.push(value);
        }
        if components.len() > MAX_COMPONENTS {
            return Err(VersionError::TooManyComponents);
        }
        Ok(Version { components })
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Version) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for Version {}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Version) -> std::cmp::Ordering {
        let length = self.components.len().max(other.components.len());
        for index in 0..length {
            let left = self.components.get(index).copied().unwrap_or(0);
            let right = other.components.get(index).copied().unwrap_or(0);
            match left.cmp(&right) {
                std::cmp::Ordering::Equal => continue,
                order => return order,
            }
        }
        std::cmp::Ordering::Equal
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for component in &self.components {
            if !first {
                formatter.write_str(".")?;
            }
            first = false;
            write!(formatter, "{component}")?;
        }
        Ok(())
    }
}

/// An inclusive version window: `min <= version <= max`, with either bound open.
///
/// A window is a **fact**, not a constant. The supported `modelVersion` range
/// comes from the toolchain, so a declaration names the fact that publishes it
/// ([`RelationSpec::VersionInRange`]) and this type only parses what that fact
/// says. The spelling is two comma-separated bounds, `"<min>,<max>"`, where an
/// empty bound is open: `"5.0.0,7.0.0"`, `"5.0.0,"` and `",7.0.0"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionWindow {
    min: Option<Version>,
    max: Option<Version>,
}

impl VersionWindow {
    /// Parse `"<min>,<max>"`. Exactly two bounds are required; either may be
    /// empty for an open side.
    pub fn parse(text: &str) -> Result<VersionWindow, VersionError> {
        let mut parts = text.split(',');
        let Some(lower) = parts.next() else {
            return Err(VersionError::MalformedWindow);
        };
        let Some(upper) = parts.next() else {
            return Err(VersionError::MalformedWindow);
        };
        if parts.next().is_some() {
            return Err(VersionError::MalformedWindow);
        }
        let min = if lower.is_empty() {
            None
        } else {
            Some(Version::parse(lower)?)
        };
        let max = if upper.is_empty() {
            None
        } else {
            Some(Version::parse(upper)?)
        };
        if let (Some(min), Some(max)) = (&min, &max)
            && min > max
        {
            return Err(VersionError::InvertedWindow);
        }
        Ok(VersionWindow { min, max })
    }

    /// Whether `version` is inside the window, bounds inclusive.
    pub fn contains(&self, version: &Version) -> bool {
        if let Some(min) = &self.min
            && version < min
        {
            return false;
        }
        if let Some(max) = &self.max
            && version > max
        {
            return false;
        }
        true
    }
}

// ---------------------------------------------------------------- vocabulary

/// One relation between two declared facts.
///
/// Every operand is a [`FieldRef`], so a rule holds no environment data of its
/// own: even the supported version window is read from a fact, which is why no
/// invented constant can leak into a declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelationSpec {
    /// The two declared fields must hold the same text.
    Equal { left: FieldRef, right: FieldRef },
    /// The declared field must hold a version inside the window a second
    /// declared fact publishes (`"<min>,<max>"`).
    VersionInRange { value: FieldRef, window: FieldRef },
}

impl RelationSpec {
    /// The family every specification here belongs to.
    pub const fn family(&self) -> SemanticFamily {
        SemanticFamily::Relation
    }

    /// Check the specification's own shape.
    fn validate(&self) -> Result<(), DescriptorError> {
        match self {
            RelationSpec::Equal { left, right } => {
                validate_field(left)?;
                validate_field(right)?;
                if left == right {
                    return Err(DescriptorError::SelfReference {
                        field: describe(left),
                    });
                }
            }
            RelationSpec::VersionInRange { value, window } => {
                validate_field(value)?;
                validate_field(window)?;
                if value == window {
                    return Err(DescriptorError::SelfReference {
                        field: describe(value),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Why a declaration cannot be interpreted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DescriptorError {
    /// The declaration names a vocabulary this build does not implement.
    UnknownVocabulary { found: String },
    /// The declaration names a semantic family the vocabulary does not reserve.
    UnknownFamily { found: String },
    /// The family is reserved but has no evaluator in this revision.
    FamilyNotImplemented { family: SemanticFamily },
    /// A declared query path is empty or spells an empty segment.
    InvalidQueryPath { context: String, path: String },
    /// A relation whose two operands are the same field.
    SelfReference { field: String },
    /// An SDK rule whose declared window, matrix row or origin is malformed.
    InvalidSdkRule { detail: String },
    /// A collection rule whose declared pattern, cap or origin is malformed.
    InvalidCollectionRule { detail: String },
    /// A path rule whose field or origin is malformed.
    InvalidPathRule { detail: String },
    /// A fact citation that does not name a file, method, build and digest.
    IncompleteProvenance { detail: String },
}

impl DescriptorError {
    /// A stable, machine-readable token.
    pub const fn token(&self) -> &'static str {
        match self {
            DescriptorError::UnknownVocabulary { .. } => "overlay-unknown-vocabulary",
            DescriptorError::UnknownFamily { .. } => "overlay-unknown-family",
            DescriptorError::FamilyNotImplemented { .. } => "overlay-family-not-implemented",
            DescriptorError::InvalidQueryPath { .. } => "overlay-invalid-query-path",
            DescriptorError::SelfReference { .. } => "overlay-self-reference",
            DescriptorError::InvalidSdkRule { .. } => "overlay-invalid-sdk-rule",
            DescriptorError::InvalidCollectionRule { .. } => "overlay-invalid-collection-rule",
            DescriptorError::InvalidPathRule { .. } => "overlay-invalid-path-rule",
            DescriptorError::IncompleteProvenance { .. } => "overlay-incomplete-provenance",
        }
    }
}

impl fmt::Display for DescriptorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DescriptorError::UnknownVocabulary { found } => {
                write!(formatter, "unknown overlay vocabulary `{found}`")
            }
            DescriptorError::UnknownFamily { found } => {
                write!(
                    formatter,
                    "`{found}` is not a semantic family this vocabulary reserves"
                )
            }
            DescriptorError::FamilyNotImplemented { family } => write!(
                formatter,
                "family `{}` is reserved and has no evaluator in {}",
                family.token(),
                OVERLAY_VOCABULARY
            ),
            DescriptorError::InvalidQueryPath { context, path } => {
                write!(formatter, "`{context}:{path}` is not a query path")
            }
            DescriptorError::SelfReference { field } => {
                write!(formatter, "the relation's two operands are both `{field}`")
            }
            DescriptorError::InvalidSdkRule { detail } => {
                write!(formatter, "the SDK rule is malformed: {detail}")
            }
            DescriptorError::InvalidCollectionRule { detail } => {
                write!(formatter, "the collection rule is malformed: {detail}")
            }
            DescriptorError::InvalidPathRule { detail } => {
                write!(formatter, "the path rule is malformed: {detail}")
            }
            DescriptorError::IncompleteProvenance { detail } => {
                write!(formatter, "the fact citation is incomplete: {detail}")
            }
        }
    }
}

/// One declarative overlay rule.
///
/// The descriptor's family is its specification's ([`Self::family`]); it is
/// derived rather than stored so a declaration cannot disagree with itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayDescriptor {
    /// A stable identifier, unique among the declared rules.
    pub id: &'static str,
    /// The vocabulary the declaration is written in.
    pub vocabulary: &'static str,
    /// The rule's specification.
    pub spec: RelationSpec,
}

impl OverlayDescriptor {
    /// A `relation` declaration in the current vocabulary.
    pub fn relation(id: &'static str, spec: RelationSpec) -> OverlayDescriptor {
        OverlayDescriptor {
            id,
            vocabulary: OVERLAY_VOCABULARY,
            spec,
        }
    }

    /// The family this declaration belongs to.
    pub const fn family(&self) -> SemanticFamily {
        self.spec.family()
    }

    /// Validate the declaration's own meta-shape.
    ///
    /// This is the typed validation the vocabulary requires: an unknown
    /// vocabulary, an unusable query path and a self-reference all fail here,
    /// so a malformed declaration is refused instead of evaluated.
    pub fn validate(&self) -> Result<(), DescriptorError> {
        if self.vocabulary != OVERLAY_VOCABULARY {
            return Err(DescriptorError::UnknownVocabulary {
                found: self.vocabulary.to_string(),
            });
        }
        self.spec.validate()
    }
}

/// Refuse a query path that is empty or spells an empty segment.
fn validate_field(reference: &FieldRef) -> Result<(), DescriptorError> {
    let invalid = reference.context.is_empty()
        || reference.path.is_empty()
        || reference.path.iter().any(|segment| segment.is_empty());
    if invalid {
        return Err(DescriptorError::InvalidQueryPath {
            context: reference.context.to_string(),
            path: reference.path.join("."),
        });
    }
    Ok(())
}

// ----------------------------------------------------------------- evaluator

/// What a relation decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelationOutcome {
    /// The facts prove the relation holds.
    Satisfied,
    /// The facts prove the relation does not hold.
    Violated { detail: String },
    /// The facts cannot decide: a missing fact, an unreadable version, a window
    /// that could not be parsed, or a value over a budget. Never a pass.
    Unknown { reason: String },
}

impl RelationOutcome {
    /// A stable, machine-readable token.
    pub const fn name(&self) -> &'static str {
        match self {
            RelationOutcome::Satisfied => "satisfied",
            RelationOutcome::Violated { .. } => "violated",
            RelationOutcome::Unknown { .. } => "unknown",
        }
    }
}

/// The budgets an evaluation runs under.
///
/// Both are fields rather than constants so a test can drive the truncation
/// path with a one-byte budget instead of hoping a large fixture trips it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationLimits {
    /// The most bytes a version or window fact may hold before it is unknown.
    pub max_version_bytes: usize,
    /// The most segments a declared query path may hold.
    pub max_path_segments: usize,
    /// The most values a published matrix row may hold before it is unknown.
    pub max_matrix_values: usize,
}

impl Default for RelationLimits {
    fn default() -> RelationLimits {
        RelationLimits {
            max_version_bytes: 64,
            max_path_segments: 32,
            max_matrix_values: 4096,
        }
    }
}

/// Evaluate a specification against the frozen facts.
///
/// The caller has validated the declaration ([`OverlayDescriptor::validate`]);
/// [`evaluate_descriptor`] is the entry that does both.
pub fn evaluate(
    spec: &RelationSpec,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> RelationOutcome {
    match spec {
        RelationSpec::Equal { left, right } => evaluate_equal(left, right, facts, limits),
        RelationSpec::VersionInRange { value, window } => {
            evaluate_version(value, window, facts, limits)
        }
    }
}

/// Validate a declaration and evaluate it. A malformed declaration is an error,
/// never a satisfied relation.
pub fn evaluate_descriptor(
    descriptor: &OverlayDescriptor,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> Result<RelationOutcome, DescriptorError> {
    descriptor.validate()?;
    Ok(evaluate(&descriptor.spec, facts, limits))
}

fn evaluate_equal(
    left: &FieldRef,
    right: &FieldRef,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> RelationOutcome {
    if let Some(reason) = over_budget(left, limits) {
        return RelationOutcome::Unknown { reason };
    }
    if let Some(reason) = over_budget(right, limits) {
        return RelationOutcome::Unknown { reason };
    }
    let left_value = facts.value(left);
    let right_value = facts.value(right);
    match (&left_value, &right_value) {
        (FactValue::Absent, _) => RelationOutcome::Violated {
            detail: format!("{} is absent", describe(left)),
        },
        (_, FactValue::Absent) => RelationOutcome::Violated {
            detail: format!("{} is absent", describe(right)),
        },
        (FactValue::Unknown(reason), _) => RelationOutcome::Unknown {
            reason: format!("{}: {reason}", describe(left)),
        },
        (_, FactValue::Unknown(reason)) => RelationOutcome::Unknown {
            reason: format!("{}: {reason}", describe(right)),
        },
        (FactValue::Empty, _) | (_, FactValue::Empty) => RelationOutcome::Unknown {
            reason: "a relation operand is an empty container, not a scalar".to_string(),
        },
        (FactValue::Text(left_text), FactValue::Text(right_text)) => {
            if left_text == right_text {
                RelationOutcome::Satisfied
            } else {
                RelationOutcome::Violated {
                    detail: format!(
                        "{} is `{left_text}` but {} is `{right_text}`",
                        describe(left),
                        describe(right)
                    ),
                }
            }
        }
    }
}

fn evaluate_version(
    value: &FieldRef,
    window: &FieldRef,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> RelationOutcome {
    if let Some(reason) = over_budget(value, limits) {
        return RelationOutcome::Unknown { reason };
    }
    if let Some(reason) = over_budget(window, limits) {
        return RelationOutcome::Unknown { reason };
    }
    // A window the facts prove absent is a *missing* fact, not a violation: the
    // relation cannot be decided without the window it is defined against.
    let window_text = match facts.value(window) {
        FactValue::Text(text) => text,
        FactValue::Absent => {
            return RelationOutcome::Unknown {
                reason: format!("{} is absent", describe(window)),
            };
        }
        FactValue::Empty => {
            return RelationOutcome::Unknown {
                reason: format!("{} is an empty container, not a window", describe(window)),
            };
        }
        FactValue::Unknown(reason) => {
            return RelationOutcome::Unknown {
                reason: format!("{}: {reason}", describe(window)),
            };
        }
    };
    if let Some(reason) = over_version_budget(window, &window_text, limits) {
        return RelationOutcome::Unknown { reason };
    }
    let parsed = match VersionWindow::parse(&window_text) {
        Ok(parsed) => parsed,
        Err(error) => {
            return RelationOutcome::Unknown {
                reason: format!("{} holds `{window_text}`: {error}", describe(window)),
            };
        }
    };
    let text = match facts.value(value) {
        FactValue::Text(text) => text,
        FactValue::Absent => {
            return RelationOutcome::Violated {
                detail: format!("{} is absent", describe(value)),
            };
        }
        FactValue::Empty => {
            return RelationOutcome::Unknown {
                reason: format!("{} is an empty container, not a version", describe(value)),
            };
        }
        FactValue::Unknown(reason) => {
            return RelationOutcome::Unknown {
                reason: format!("{}: {reason}", describe(value)),
            };
        }
    };
    if let Some(reason) = over_version_budget(value, &text, limits) {
        return RelationOutcome::Unknown { reason };
    }
    let version = match Version::parse(&text) {
        Ok(version) => version,
        Err(error) => {
            return RelationOutcome::Unknown {
                reason: format!("{} holds `{text}`: {error}", describe(value)),
            };
        }
    };
    if parsed.contains(&version) {
        RelationOutcome::Satisfied
    } else {
        RelationOutcome::Violated {
            detail: format!(
                "{} is {version}, outside the published window",
                describe(value)
            ),
        }
    }
}

/// The reason a declared query path is over the segment budget, when it is.
fn over_budget(reference: &FieldRef, limits: &RelationLimits) -> Option<String> {
    if reference.path.len() > limits.max_path_segments {
        return Some(format!(
            "{} has {} segments, over the {}-segment budget",
            describe(reference),
            reference.path.len(),
            limits.max_path_segments
        ));
    }
    None
}

/// The reason a version or window fact is over the byte budget, when it is.
fn over_version_budget(
    reference: &FieldRef,
    text: &str,
    limits: &RelationLimits,
) -> Option<String> {
    if text.len() > limits.max_version_bytes {
        return Some(format!(
            "{} holds {} bytes, over the {}-byte budget",
            describe(reference),
            text.len(),
            limits.max_version_bytes
        ));
    }
    None
}

/// `context:key.path`, the one spelling a message uses for a field.
fn describe(reference: &FieldRef) -> String {
    format!("{}:{}", reference.context, reference.path.join("."))
}

// -------------------------------------------------------- SDK fact interface

/// The SDK component a project's facts were resolved for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SdkComponent {
    Hms,
    OpenHarmony,
}

impl SdkComponent {
    /// The stable, lower-case token a log line or a diagnostic message spells.
    pub const fn name(self) -> &'static str {
        match self {
            SdkComponent::Hms => "hms",
            SdkComponent::OpenHarmony => "openharmony",
        }
    }
}

/// An SDK API level, as the toolchain names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SdkApiLevel(pub u32);

impl SdkApiLevel {
    /// Parse the documented HarmonyOS spelling: a bare API number or the
    /// `x.y.z(API)` form. Anything else is unknown rather than guessed.
    pub fn parse(text: &str) -> Option<SdkApiLevel> {
        let text = text.trim();
        if let Ok(level) = text.parse::<u32>() {
            return Some(SdkApiLevel(level));
        }
        let (_, suffix) = text.rsplit_once('(')?;
        suffix.strip_suffix(')')?.parse().ok().map(SdkApiLevel)
    }
}

/// Where one published SDK fact came from: the vendor file and method, the
/// build, and the SHA-256 of the bytes those facts were read from.
///
/// The four fields are the whole point of a *traceable* fact: a rule may not
/// answer from a component or API level whose producer cannot name its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkFactProvenance {
    pub file: String,
    pub method: String,
    pub version: String,
    pub sha256: String,
}

impl SdkFactProvenance {
    /// Check that the citation is complete: a file, a method, a build, and a
    /// 64-character hex digest. A SHA-256 of the literal string is not a
    /// substitute for a real one, so the literal is checked for *shape* here and
    /// for *agreement with the bytes* by the producer that recorded it.
    pub fn validate(&self) -> Result<(), DescriptorError> {
        if self.file.is_empty() || self.method.is_empty() || self.version.is_empty() {
            return Err(DescriptorError::IncompleteProvenance {
                detail: "file, method and version must all be named".to_string(),
            });
        }
        if !is_sha256_hex(&self.sha256) {
            return Err(DescriptorError::IncompleteProvenance {
                detail: format!("`{}` is not a 64-character hex SHA-256", self.sha256),
            });
        }
        Ok(())
    }

    /// The one-line citation a hover or a log line carries.
    pub fn citation(&self) -> String {
        format!(
            "{}::{} @ {} (sha256 {})",
            self.file, self.method, self.version, self.sha256
        )
    }
}

/// Whether `text` is exactly 64 lowercase/uppercase hex characters.
fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// An allowed-value set a fact source publishes for one matrix row.
///
/// The values are vendor data, not declaration data: a rule names the *row*,
/// and the producer that read the vendor's bytes publishes the values with the
/// citation they came from. An empty set is not "nothing is allowed" — a
/// producer that holds no values publishes nothing at all, so a present but
/// empty set is treated as an incomplete fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkFactSet {
    pub values: Vec<String>,
    pub provenance: SdkFactProvenance,
}

impl SdkFactSet {
    pub fn new(
        values: impl IntoIterator<Item = impl Into<String>>,
        provenance: SdkFactProvenance,
    ) -> SdkFactSet {
        SdkFactSet {
            values: values.into_iter().map(Into::into).collect(),
            provenance,
        }
    }
}

/// One row of a **minimum** matrix: a compile API level and the oldest
/// compatible level the vendor allows for it.
///
/// The entries are vendor data. A producer publishes them from the bytes it
/// read; a declaration names the row and never the numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkMinimumTable {
    pub entries: Vec<(SdkApiLevel, SdkApiLevel)>,
    pub provenance: SdkFactProvenance,
}

impl SdkMinimumTable {
    pub fn new(
        entries: impl IntoIterator<Item = (SdkApiLevel, SdkApiLevel)>,
        provenance: SdkFactProvenance,
    ) -> SdkMinimumTable {
        SdkMinimumTable {
            entries: entries.into_iter().collect(),
            provenance,
        }
    }

    /// The minimum compatible level published for `compile`, when the row has
    /// an entry for it.
    pub fn minimum_for(&self, compile: SdkApiLevel) -> Option<SdkApiLevel> {
        self.entries
            .iter()
            .find(|(key, _)| *key == compile)
            .map(|(_, minimum)| *minimum)
    }
}

/// One row of a **conditional-minimum** matrix: a named branch and the oldest
/// value the vendor allows on that branch.
///
/// The keys are vendor facts, not declaration constants: the producer reads the
/// branch names and thresholds from the vendor's own bytes, and a declaration
/// only names the row. Examples are the FA/Stage `apiType` branches and the
/// atomic-service split of the minimum compatible version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkThresholdTable {
    pub entries: Vec<(String, SdkApiLevel)>,
    pub provenance: SdkFactProvenance,
}

impl SdkThresholdTable {
    pub fn new(
        entries: impl IntoIterator<Item = (impl Into<String>, SdkApiLevel)>,
        provenance: SdkFactProvenance,
    ) -> SdkThresholdTable {
        SdkThresholdTable {
            entries: entries
                .into_iter()
                .map(|(key, level)| (key.into(), level))
                .collect(),
            provenance,
        }
    }

    /// The minimum published for `branch`, when the row has that branch.
    pub fn minimum_for(&self, branch: &str) -> Option<SdkApiLevel> {
        self.entries
            .iter()
            .find(|(key, _)| key == branch)
            .map(|(_, minimum)| *minimum)
    }
}

/// The resource kinds a configuration value can reference (`$media:`,
/// `$string:`, `$color:`, …).
///
/// The vocabulary is deliberately the resource layer's own: an earlier kind
/// token is never inferred from a field's spelling, and a kind this enum does
/// not name cannot be declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceKind {
    Media,
    Color,
    String,
    Float,
    Symbol,
    Font,
    Profile,
}

impl ResourceKind {
    /// The stable token the resource syntax spells after `$`.
    pub const fn token(self) -> &'static str {
        match self {
            ResourceKind::Media => "media",
            ResourceKind::Color => "color",
            ResourceKind::String => "string",
            ResourceKind::Float => "float",
            ResourceKind::Symbol => "symbol",
            ResourceKind::Font => "font",
            ResourceKind::Profile => "profile",
        }
    }

    /// The kind a `$token:` reference names, when the resource layer knows it.
    pub fn from_token(token: &str) -> Option<ResourceKind> {
        match token {
            "media" => Some(ResourceKind::Media),
            "color" => Some(ResourceKind::Color),
            "string" => Some(ResourceKind::String),
            "float" => Some(ResourceKind::Float),
            "symbol" => Some(ResourceKind::Symbol),
            "font" => Some(ResourceKind::Font),
            "profile" => Some(ResourceKind::Profile),
            _ => None,
        }
    }
}

/// The typed frozen SDK facts an SDK-matrix or resource-type rule reads.
///
/// This is the interface designed and evaluates against.
/// Every method returns an `Option` because a component, an API level and a
/// matrix row are **facts**, and a fact the project's load did not publish is
/// unknown: no rule may substitute the vendor constant it would have read.
/// The provenance methods are the traceability half — a rule that answers from
/// facts must be able to name the file, method, build and digest they came from.
pub trait SdkFactSource {
    /// The SDK component the context resolves against, when it is known.
    fn component(&self, context: &str) -> Option<SdkComponent>;

    /// The API level the context resolves against, when it is known.
    fn api_level(&self, context: &str) -> Option<SdkApiLevel>;

    /// The allowed values a named matrix row publishes for `context`, when the
    /// producer published that row.
    fn matrix(&self, _context: &str, _row: &str) -> Option<SdkFactSet> {
        None
    }

    /// The minimum-compatible matrix a named row publishes for `context`, when
    /// the producer published that row.
    fn minimum(&self, _context: &str, _row: &str) -> Option<SdkMinimumTable> {
        None
    }

    /// A named conditional-minimum row for `context`, when the producer
    /// published it. Each entry maps a published branch name to its minimum.
    fn threshold(&self, _context: &str, _row: &str) -> Option<SdkThresholdTable> {
        None
    }

    /// The members a named classification row publishes for `context`, when the
    /// producer published that row. The row names a vendor `Set`, not a set the
    /// declaration chose.
    fn classification(&self, _context: &str, _row: &str) -> Option<SdkFactSet> {
        None
    }

    /// Where the component/API-level facts for `context` came from, when the
    /// producer recorded it.
    fn provenance(&self, _context: &str) -> Option<SdkFactProvenance> {
        None
    }

    /// Why a component or API level is explicitly unknown, when the source can
    /// say more than "not published". `fact` is `"component"` or `"api"`.
    fn unknown_reason(&self, _context: &str, _fact: &str) -> Option<String> {
        None
    }
}

/// The vendor rows that classify a `deviceTypes` member.
///
/// The sets are vendor data published by the producer that read
/// `ValidateUtil.richDeviceTypes`/`liteDeviceTypes`; a declaration names a row
/// and never the member names.
pub const RICH_DEVICE_TYPES_ROW: &str = "device-types.rich";
pub const LITE_DEVICE_TYPES_ROW: &str = "device-types.lite";

/// The context the vendor installation-level classifications are published in.
///
/// It is separate from `build-profile`: device classes belong to the
/// installation's validator bytes, not to one project document.
pub const DEVICE_CLASS_CONTEXT: &str = "vendor-device-types";

/// One context's frozen SDK facts, as a loader publishes them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SdkContextFacts {
    pub component: Option<SdkComponent>,
    pub api_level: Option<SdkApiLevel>,
    pub provenance: Option<SdkFactProvenance>,
    matrix: BTreeMap<String, SdkFactSet>,
    minimum: BTreeMap<String, SdkMinimumTable>,
    threshold: BTreeMap<String, SdkThresholdTable>,
    classification: BTreeMap<String, SdkFactSet>,
}

impl SdkContextFacts {
    /// Facts with a known component and API level, cited from `provenance`.
    pub fn new(
        component: SdkComponent,
        api_level: SdkApiLevel,
        provenance: SdkFactProvenance,
    ) -> SdkContextFacts {
        SdkContextFacts {
            component: Some(component),
            api_level: Some(api_level),
            provenance: Some(provenance),
            matrix: BTreeMap::new(),
            minimum: BTreeMap::new(),
            threshold: BTreeMap::new(),
            classification: BTreeMap::new(),
        }
    }

    /// An empty context with an optional citation. The loader uses it to record
    /// *which* facts it could not publish, so an answer can still cite the
    /// source it tried while the missing component or API level stays `Unknown`.
    pub fn unpublished(provenance: Option<SdkFactProvenance>) -> SdkContextFacts {
        SdkContextFacts {
            component: None,
            api_level: None,
            provenance,
            matrix: BTreeMap::new(),
            minimum: BTreeMap::new(),
            threshold: BTreeMap::new(),
            classification: BTreeMap::new(),
        }
    }

    /// Publish one matrix row for this context.
    pub fn insert_matrix(&mut self, row: &str, set: SdkFactSet) {
        self.matrix.insert(row.to_string(), set);
    }

    /// Publish one minimum matrix row for this context.
    pub fn insert_minimum(&mut self, row: &str, table: SdkMinimumTable) {
        self.minimum.insert(row.to_string(), table);
    }

    /// Publish one conditional-minimum row for this context.
    pub fn insert_threshold(&mut self, row: &str, table: SdkThresholdTable) {
        self.threshold.insert(row.to_string(), table);
    }

    /// Publish one classification row for this context.
    pub fn insert_classification(&mut self, row: &str, set: SdkFactSet) {
        self.classification.insert(row.to_string(), set);
    }

    /// The matrix rows published for this context, in row-name order.
    pub fn matrix_rows(&self) -> impl Iterator<Item = (&str, &SdkFactSet)> {
        self.matrix.iter().map(|(row, set)| (row.as_str(), set))
    }

    /// The minimum matrix rows published for this context, in row-name order.
    pub fn minimum_rows(&self) -> impl Iterator<Item = (&str, &SdkMinimumTable)> {
        self.minimum
            .iter()
            .map(|(row, table)| (row.as_str(), table))
    }

    /// The conditional-minimum rows published for this context, in row-name
    /// order.
    pub fn threshold_rows(&self) -> impl Iterator<Item = (&str, &SdkThresholdTable)> {
        self.threshold
            .iter()
            .map(|(row, table)| (row.as_str(), table))
    }

    /// The classification rows published for this context, in row-name order.
    pub fn classification_rows(&self) -> impl Iterator<Item = (&str, &SdkFactSet)> {
        self.classification
            .iter()
            .map(|(row, set)| (row.as_str(), set))
    }
}

/// The production implementation of [`SdkFactSource`]: a frozen snapshot the
/// state owner publishes at load time.
///
/// It is the SDK-side counterpart of [`ConfigFacts`]: the evaluator never reads
/// a file through it, and publishing a new snapshot is how a reselected
/// component or API level reaches a query. A context absent from the snapshot is
/// [`Unknown`](SdkOutcome::Unknown), never the component a previous load named.
#[derive(Debug, Clone, Default)]
pub struct FrozenSdkFacts {
    contexts: BTreeMap<String, SdkContextFacts>,
}

impl FrozenSdkFacts {
    pub fn new() -> FrozenSdkFacts {
        FrozenSdkFacts::default()
    }

    /// Publish (or replace) one context's facts.
    pub fn insert(&mut self, context: &str, facts: SdkContextFacts) {
        self.contexts.insert(context.to_string(), facts);
    }

    /// The facts published for `context`, for a caller that wants them whole.
    pub fn context(&self, context: &str) -> Option<&SdkContextFacts> {
        self.contexts.get(context)
    }
}

impl SdkFactSource for FrozenSdkFacts {
    fn component(&self, context: &str) -> Option<SdkComponent> {
        self.contexts.get(context)?.component
    }

    fn api_level(&self, context: &str) -> Option<SdkApiLevel> {
        self.contexts.get(context)?.api_level
    }

    fn matrix(&self, context: &str, row: &str) -> Option<SdkFactSet> {
        self.contexts.get(context)?.matrix.get(row).cloned()
    }

    fn minimum(&self, context: &str, row: &str) -> Option<SdkMinimumTable> {
        self.contexts.get(context)?.minimum.get(row).cloned()
    }

    fn threshold(&self, context: &str, row: &str) -> Option<SdkThresholdTable> {
        self.contexts.get(context)?.threshold.get(row).cloned()
    }

    fn classification(&self, context: &str, row: &str) -> Option<SdkFactSet> {
        self.contexts.get(context)?.classification.get(row).cloned()
    }

    fn provenance(&self, context: &str) -> Option<SdkFactProvenance> {
        self.contexts.get(context)?.provenance.clone()
    }
}

// ------------------------------------------------------------ SDK rule family

/// The configuration value a rule observes and the matrix row that bounds it.
///
/// The rule holds no allowed-value literal, so a vendor's matrix can change
/// without editing a declaration, and a declaration cannot silently claim the
/// vendor's authority for a set hapx invented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdkAllowedSource {
    /// The values a named matrix row publishes for the resolved context.
    MatrixRow(&'static str),
    /// One value a named row publishes, compared with the declared field.
    ///
    /// This is the supported-version shape (`VersionConst.SUPPORT_COMPILE_
    /// VERSION`): the vendor compares against a single installed-toolchain
    /// version, not against a component-keyed matrix. The declared component
    /// guard still applies (the vendor checks compile only on its HarmonyOS
    /// branch), but no API level decides the answer.
    ///
    /// The comparison is exact text. The vendor parses both sides as
    /// `ApiVersion`s, so a fully parenthesized equivalent spelling could agree
    /// there and not here; that is a deliberate narrowness (the installed row
    /// and the build-profile spelling agree at the verified baseline), and it
    /// fails toward a reported difference rather than a silent pass.
    PublishedVersion(&'static str),
    /// A named minimum matrix row keyed by another declared field: the rule's
    /// field must be at least the minimum published for `by`'s value.
    MatrixMinimum { row: &'static str, by: FieldRef },
    /// A named conditional-minimum row: the rule's field must be at least the
    /// minimum the row publishes for `by`'s **text**. `applies_to` narrows the
    /// rule to one published branch (the FA/Stage split); `None` applies to
    /// every branch and selects the threshold from the fact.
    ConditionalMinimum {
        row: &'static str,
        by: FieldRef,
        applies_to: Option<&'static str>,
    },
    /// The rule's field must reference a resource of this kind (`$media:`,
    /// `$string:`, …). A value that is not a resource reference is outside the
    /// rule, and a configuration placeholder (`{...}`) cannot be decided.
    ResourceType(ResourceKind),
}

/// Which SDK components a rule applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentGuard {
    /// The rule applies whichever component resolved.
    Any,
    /// The rule applies only when this component resolved.
    Only(SdkComponent),
}

/// The inclusive API-level window a rule applies to.
///
/// `None` is open: `any()` applies at every level, `at_least(level)` at that
/// level and above. A rule outside its window is [`SdkOutcome::NotApplicable`],
/// which is an explicit, cited answer — not a pass and not a violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApiLevelWindow {
    pub min: Option<SdkApiLevel>,
    pub max: Option<SdkApiLevel>,
}

impl ApiLevelWindow {
    pub const fn any() -> ApiLevelWindow {
        ApiLevelWindow {
            min: None,
            max: None,
        }
    }

    pub const fn at_least(level: SdkApiLevel) -> ApiLevelWindow {
        ApiLevelWindow {
            min: Some(level),
            max: None,
        }
    }

    pub const fn between(min: SdkApiLevel, max: SdkApiLevel) -> ApiLevelWindow {
        ApiLevelWindow {
            min: Some(min),
            max: Some(max),
        }
    }

    /// Whether the window is open on both sides.
    pub const fn is_any(&self) -> bool {
        self.min.is_none() && self.max.is_none()
    }

    /// Whether `level` is inside the window, bounds inclusive.
    pub fn contains(&self, level: SdkApiLevel) -> bool {
        self.min.is_none_or(|min| min <= level) && self.max.is_none_or(|max| level <= max)
    }

    fn validate(&self) -> Result<(), DescriptorError> {
        if let (Some(min), Some(max)) = (self.min, self.max)
            && min > max
        {
            return Err(DescriptorError::InvalidSdkRule {
                detail: format!(
                    "the API-level window's lower bound {} is above its upper bound {}",
                    min.0, max.0
                ),
            });
        }
        Ok(())
    }
}

/// Where a rule's own semantics come from.
///
/// A vendor rule cites the exact vendor file, method, build and digest it was
/// transcribed from; a hapx product convention cites the convention instead and
/// **never** claims a vendor digest. Keeping the two forms distinct is what
/// stops "hapx thinks so" from being rendered as "DevEco enforces so".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleOrigin {
    Vendor {
        file: &'static str,
        method: &'static str,
        version: &'static str,
        sha256: &'static str,
    },
    Hapx {
        convention: &'static str,
    },
}

impl RuleOrigin {
    /// Whether this is a vendor rule, i.e. one that may be diffed against the
    /// vendor's own validator.
    pub const fn is_vendor(self) -> bool {
        matches!(self, RuleOrigin::Vendor { .. })
    }

    /// The one-line citation a hover or a log line carries.
    pub fn citation(self) -> String {
        match self {
            RuleOrigin::Vendor {
                file,
                method,
                version,
                sha256,
            } => format!("vendor {file}::{method} @ {version} (sha256 {sha256})"),
            RuleOrigin::Hapx { convention } => format!("hapx convention `{convention}`"),
        }
    }

    pub(crate) fn validate(self) -> Result<(), DescriptorError> {
        match self {
            RuleOrigin::Vendor {
                file,
                method,
                version,
                sha256,
            } => {
                if file.is_empty() || method.is_empty() || version.is_empty() {
                    return Err(DescriptorError::InvalidSdkRule {
                        detail: "a vendor rule must name its file, method and build".to_string(),
                    });
                }
                if !is_sha256_hex(sha256) {
                    return Err(DescriptorError::InvalidSdkRule {
                        detail: format!("`{sha256}` is not a 64-character hex SHA-256"),
                    });
                }
                Ok(())
            }
            RuleOrigin::Hapx { convention } => {
                if convention.is_empty() {
                    return Err(DescriptorError::InvalidSdkRule {
                        detail: "a hapx rule must name its convention".to_string(),
                    });
                }
                Ok(())
            }
        }
    }
}

/// A family-neutral verdict for a rule whose answer is one whole-collection or
/// one path-boundary decision.
///
/// The four states are kept distinct on purpose: `NotApplicable` is an explicit
/// answer (the rule's condition did not hold), `Unknown` is the absence of
/// evidence, and neither is a pass. Only `Violated` may become a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleOutcome {
    Satisfied,
    NotApplicable { detail: String },
    Violated { detail: String },
    Unknown { reason: String },
}

impl RuleOutcome {
    pub const fn name(&self) -> &'static str {
        match self {
            RuleOutcome::Satisfied => "satisfied",
            RuleOutcome::NotApplicable { .. } => "not-applicable",
            RuleOutcome::Violated { .. } => "violated",
            RuleOutcome::Unknown { .. } => "unknown",
        }
    }

    pub const fn is_violation(&self) -> bool {
        matches!(self, RuleOutcome::Violated { .. })
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            RuleOutcome::Violated { detail } | RuleOutcome::NotApplicable { detail } => {
                Some(detail)
            }
            RuleOutcome::Satisfied => None,
            RuleOutcome::Unknown { .. } => None,
        }
    }

    pub fn unknown_reason(&self) -> Option<&str> {
        match self {
            RuleOutcome::Unknown { reason } => Some(reason),
            _ => None,
        }
    }
}

/// One declarative SDK-matrix or resource-type rule.
///
/// # What a declaration states
///
/// * `role` — the configuration document the rule is about;
/// * `component` / `api_levels` — the SDK window the rule applies to;
/// * `field` — the declared configuration value it bounds;
/// * `allowed` — the **matrix row** that publishes the allowed values;
/// * `origin` — the vendor method/build/digest the rule was transcribed from, or
///   the hapx convention it implements.
///
/// # Adding a rule
///
/// A new rule of this family is one const [`SdkRuleDescriptor`] plus a data test
/// that publishes facts and asserts the outcome. The evaluator below has no
/// per-field branch: it dispatches on the declared window and the declared row,
/// never on a field's spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdkRuleDescriptor {
    pub id: &'static str,
    pub vocabulary: &'static str,
    pub role: ConfigRole,
    pub component: ComponentGuard,
    pub api_levels: ApiLevelWindow,
    pub field: FieldRef,
    pub allowed: SdkAllowedSource,
    pub origin: RuleOrigin,
}

impl SdkRuleDescriptor {
    /// The family every SDK declaration belongs to.
    pub const fn family(&self) -> SemanticFamily {
        SemanticFamily::Sdk
    }

    /// The stable diagnostic code a violation of this rule reports.
    pub const fn diagnostic_code(&self) -> &'static str {
        match self.allowed {
            SdkAllowedSource::MatrixRow(_)
            | SdkAllowedSource::PublishedVersion(_)
            | SdkAllowedSource::MatrixMinimum { .. }
            | SdkAllowedSource::ConditionalMinimum { .. } => "config-sdk-rule",
            SdkAllowedSource::ResourceType(_) => "config-resource-type-rule",
        }
    }

    /// Whether the declaration constrains the SDK window at all. A rule that
    /// does not must not require an SDK fact to answer.
    pub const fn constrains_sdk(&self) -> bool {
        !matches!(self.component, ComponentGuard::Any) || !self.api_levels.is_any()
    }

    /// Validate the declaration's own meta-shape.
    pub fn validate(&self) -> Result<(), DescriptorError> {
        if self.vocabulary != OVERLAY_VOCABULARY {
            return Err(DescriptorError::UnknownVocabulary {
                found: self.vocabulary.to_string(),
            });
        }
        if self.id.is_empty() {
            return Err(DescriptorError::InvalidSdkRule {
                detail: "the rule id is empty".to_string(),
            });
        }
        validate_field(&self.field)?;
        self.api_levels.validate()?;
        match self.allowed {
            SdkAllowedSource::MatrixRow("") => {
                return Err(DescriptorError::InvalidSdkRule {
                    detail: "the matrix row is empty".to_string(),
                });
            }
            SdkAllowedSource::MatrixRow(_) => {}
            SdkAllowedSource::PublishedVersion("") => {
                return Err(DescriptorError::InvalidSdkRule {
                    detail: "the published-version row is empty".to_string(),
                });
            }
            SdkAllowedSource::PublishedVersion(_) => {}
            SdkAllowedSource::MatrixMinimum { row: "", .. } => {
                return Err(DescriptorError::InvalidSdkRule {
                    detail: "the minimum matrix row is empty".to_string(),
                });
            }
            SdkAllowedSource::MatrixMinimum { row: _, by } => {
                validate_field(&by)?;
                if by == self.field {
                    return Err(DescriptorError::SelfReference {
                        field: describe(&by),
                    });
                }
            }
            SdkAllowedSource::ConditionalMinimum { row, by, .. } => {
                if row.is_empty() {
                    return Err(DescriptorError::InvalidSdkRule {
                        detail: "the conditional-minimum row is empty".to_string(),
                    });
                }
                validate_field(&by)?;
                if by == self.field {
                    return Err(DescriptorError::SelfReference {
                        field: describe(&by),
                    });
                }
            }
            SdkAllowedSource::ResourceType(_) => {}
        }
        self.origin.validate()
    }

    /// Whether this rule is about `role`.
    pub fn applies_to_role(&self, role: ConfigRole) -> bool {
        self.role == role
    }
}

/// What an SDK rule decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdkOutcome {
    /// The resolved SDK is inside the declared window and the value is one the
    /// published matrix row allows.
    Satisfied,
    /// The resolved SDK is *proven* outside the declared window: the rule does
    /// not apply to this project. An explicit answer, not a pass.
    NotApplicable { detail: String },
    /// The value is proven not to be one the published row allows.
    Violated { detail: String },
    /// A fact the rule needs was not published, or a fact was over budget or
    /// malformed. Never a pass and never a violation.
    Unknown { reason: String },
}

impl SdkOutcome {
    /// A stable, machine-readable token.
    pub const fn name(&self) -> &'static str {
        match self {
            SdkOutcome::Satisfied => "satisfied",
            SdkOutcome::NotApplicable { .. } => "not-applicable",
            SdkOutcome::Violated { .. } => "violated",
            SdkOutcome::Unknown { .. } => "unknown",
        }
    }

    /// Whether this outcome is a diagnostic. `Unknown` is incomplete, not an
    /// error: a diagnostic for it would report a violation the facts do not
    /// prove.
    pub const fn is_violation(&self) -> bool {
        matches!(self, SdkOutcome::Violated { .. })
    }

    /// The message a diagnostic would carry, when this outcome is a violation.
    pub fn diagnostic_message(&self) -> Option<&str> {
        match self {
            SdkOutcome::Violated { detail } => Some(detail),
            _ => None,
        }
    }
}

/// The verdict plus the citation of the facts that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkVerdict {
    pub outcome: SdkOutcome,
    /// Where the component/API level or the matrix row came from. `None` when
    /// the rule stopped before reading a cited fact (not applicable), or when
    /// the producer published a fact without a citation.
    pub provenance: Option<SdkFactProvenance>,
}

impl SdkVerdict {
    /// One line for a hover: the outcome, its reason when it has one, and the
    /// citation of the facts it read.
    pub fn hover_text(&self, rule: &SdkRuleDescriptor) -> String {
        let mut text = format!(
            "**{}**: {}",
            rule.id,
            match &self.outcome {
                SdkOutcome::Satisfied => "allowed".to_string(),
                SdkOutcome::NotApplicable { detail } => format!("not applicable — {detail}"),
                SdkOutcome::Violated { detail } => format!("not allowed — {detail}"),
                SdkOutcome::Unknown { reason } => format!("unknown — {reason}"),
            }
        );
        text.push_str(&format!("\n\n- rule: {}", rule.origin.citation()));
        if let Some(provenance) = &self.provenance {
            text.push_str(&format!("\n- facts: {}", provenance.citation()));
        }
        text
    }
}

/// Evaluate one SDK rule against the frozen configuration facts and the typed
/// SDK facts.
///
/// The order is deliberate: the declaration is validated first, then the rule's
/// role window, then the SDK window, and only then the value. A missing
/// component, API level or matrix row is `Unknown` — the rule does not fall back
/// to the values it would have read from a vendor constant.
pub fn evaluate_sdk(
    rule: &SdkRuleDescriptor,
    role: ConfigRole,
    facts: &ConfigFacts,
    sdk: &dyn SdkFactSource,
    limits: &RelationLimits,
) -> Result<SdkVerdict, DescriptorError> {
    rule.validate()?;
    let context = rule.field.context;
    if !rule.applies_to_role(role) {
        return Ok(not_applicable(format!(
            "the rule is declared for role `{}`, not `{}`",
            rule.role.name(),
            role.name()
        )));
    }
    if let Some(reason) = over_budget(&rule.field, limits) {
        return Ok(unknown(reason, None));
    }
    // A declaration that constrains no SDK window needs no SDK fact: a
    // resource-type rule gated only by the document must still answer when no
    // component or API level has been published.
    // A matrix rule reads the resolved component/API level even when its
    // declaration does not constrain the window: the matrix row is keyed by the
    // resolved context, and the verdict names the component it applied to.
    // `PublishedVersion` resolves its own component inside the branch and does
    // not need the API level: an API-26+ `compileSdkVersion` such as `26.0.0`
    // has no `(api)` suffix to parse, and requiring one would make the rule
    // silently Unknown for the very spelling the vendor accepts.
    let needs_window = !matches!(rule.allowed, SdkAllowedSource::PublishedVersion(_))
        && (rule.constrains_sdk()
            || matches!(
                rule.allowed,
                SdkAllowedSource::MatrixRow(_) | SdkAllowedSource::MatrixMinimum { .. }
            ));
    let window = if needs_window {
        match resolve_window(rule, sdk, context, limits)? {
            Ok(window) => Some(window),
            Err(verdict) => return Ok(verdict),
        }
    } else {
        None
    };
    let (component, api_level, provenance) = match &window {
        Some(window) => (
            Some(window.component),
            Some(window.api_level),
            window.provenance.clone(),
        ),
        None => (None, None, None),
    };
    match rule.allowed {
        SdkAllowedSource::MatrixRow(row) => {
            let component = match component {
                Some(component) => component,
                None => {
                    return Ok(unknown(
                        format!("the SDK component of `{context}` is not published"),
                        None,
                    ));
                }
            };
            let api_level = match api_level {
                Some(api_level) => api_level,
                None => {
                    return Ok(unknown(
                        format!("the SDK API level of `{context}` is not published"),
                        provenance,
                    ));
                }
            };
            let Some(set) = sdk.matrix(context, row) else {
                return Ok(unknown(
                    format!("the matrix row `{row}` of `{context}` is not published"),
                    provenance,
                ));
            };
            if set.values.len() > limits.max_matrix_values {
                return Ok(unknown(
                    format!(
                        "the matrix row `{row}` holds {} values, over the {}-value budget",
                        set.values.len(),
                        limits.max_matrix_values
                    ),
                    Some(set.provenance),
                ));
            }
            if let Err(error) = set.provenance.validate() {
                return Ok(unknown(
                    format!("the matrix row `{row}` has an incomplete citation: {error}"),
                    Some(set.provenance),
                ));
            }
            if set.values.is_empty() {
                return Ok(unknown(
                    format!("the matrix row `{row}` published no values"),
                    Some(set.provenance),
                ));
            }
            let value = match read_value(rule, facts, limits) {
                Ok(Some(value)) => value,
                Ok(None) => unreachable!("read_value returns a verdict instead of None"),
                Err(mut verdict) => {
                    if verdict.provenance.is_none() {
                        verdict.provenance = Some(set.provenance);
                    }
                    return Ok(*verdict);
                }
            };
            if set.values.iter().any(|allowed| allowed == &value) {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Satisfied,
                    provenance: Some(set.provenance),
                })
            } else {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Violated {
                        detail: format!(
                            "{} is `{value}`, which the `{row}` matrix row for component `{}` at API level {} does not allow",
                            describe(&rule.field),
                            component.name(),
                            api_level.0
                        ),
                    },
                    provenance: Some(set.provenance),
                })
            }
        }
        SdkAllowedSource::PublishedVersion(row) => {
            let provenance = sdk.provenance(context);
            let Some(component) = sdk.component(context) else {
                return Ok(unknown(
                    format!("the SDK component of `{context}` is not published"),
                    provenance,
                ));
            };
            if let ComponentGuard::Only(required) = rule.component
                && component != required
            {
                return Ok(not_applicable_cited(
                    format!(
                        "the rule applies to component `{}`, and the project resolved `{}`",
                        required.name(),
                        component.name()
                    ),
                    provenance,
                ));
            }
            let Some(set) = sdk.matrix(context, row) else {
                return Ok(unknown(
                    format!("the published-version row `{row}` of `{context}` is not published"),
                    provenance,
                ));
            };
            if set.values.len() > limits.max_matrix_values {
                return Ok(unknown(
                    format!(
                        "the published-version row `{row}` holds {} values, over the {}-value budget",
                        set.values.len(),
                        limits.max_matrix_values
                    ),
                    Some(set.provenance),
                ));
            }
            if let Err(error) = set.provenance.validate() {
                return Ok(unknown(
                    format!(
                        "the published-version row `{row}` has an incomplete citation: {error}"
                    ),
                    Some(set.provenance),
                ));
            }
            if set.values.is_empty() {
                return Ok(unknown(
                    format!("the published-version row `{row}` published no values"),
                    Some(set.provenance),
                ));
            }
            let value = match read_value(rule, facts, limits) {
                Ok(Some(value)) => value,
                Ok(None) => unreachable!("read_value returns a verdict instead of None"),
                Err(mut verdict) => {
                    if verdict.provenance.is_none() {
                        verdict.provenance = Some(set.provenance);
                    }
                    return Ok(*verdict);
                }
            };
            if set.values.iter().any(|allowed| allowed == &value) {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Satisfied,
                    provenance: Some(set.provenance),
                })
            } else {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Violated {
                        detail: format!(
                            "{} is `{value}`, but the installed toolchain publishes `{}` as the supported version",
                            describe(&rule.field),
                            set.values.join("`, `")
                        ),
                    },
                    provenance: Some(set.provenance),
                })
            }
        }
        SdkAllowedSource::MatrixMinimum { row, by } => {
            let component = match component {
                Some(component) => component,
                None => {
                    return Ok(unknown(
                        format!("the SDK component of `{context}` is not published"),
                        None,
                    ));
                }
            };
            let _api_level = match api_level {
                Some(api_level) => api_level,
                None => {
                    return Ok(unknown(
                        format!("the SDK API level of `{context}` is not published"),
                        provenance,
                    ));
                }
            };
            if let Some(reason) = over_budget(&by, limits) {
                return Ok(unknown(reason, provenance));
            }
            let Some(table) = sdk.minimum(context, row) else {
                return Ok(unknown(
                    format!("the minimum matrix row `{row}` of `{context}` is not published"),
                    provenance,
                ));
            };
            if table.entries.len() > limits.max_matrix_values {
                return Ok(unknown(
                    format!(
                        "the minimum matrix row `{row}` holds {} entries, over the {}-entry budget",
                        table.entries.len(),
                        limits.max_matrix_values
                    ),
                    Some(table.provenance),
                ));
            }
            if let Err(error) = table.provenance.validate() {
                return Ok(unknown(
                    format!("the minimum matrix row `{row}` has an incomplete citation: {error}"),
                    Some(table.provenance),
                ));
            }
            let key = match read_api_level(&by, facts, limits) {
                Ok(value) => value,
                Err(verdict) => return Ok(*verdict),
            };
            let Some(minimum) = table.minimum_for(key) else {
                // `ValidateUtil.hosApiMatrixCheck` answers `[true, -1]` when
                // the published map has no row for the compile level: the
                // vendor rule is silent, so the equivalent hapx rule passes.
                // Only a missing *row* is Unknown, never a missing key.
                return Ok(SdkVerdict {
                    outcome: SdkOutcome::Satisfied,
                    provenance: Some(table.provenance),
                });
            };
            let value = match read_api_level(&rule.field, facts, limits) {
                Ok(value) => value,
                Err(verdict) => return Ok(*verdict),
            };
            if value >= minimum {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Satisfied,
                    provenance: Some(table.provenance),
                })
            } else {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Violated {
                        detail: format!(
                            "{} is API level {}, below the `{row}` minimum {} for compile API level {} (component `{}`)",
                            describe(&rule.field),
                            value.0,
                            minimum.0,
                            key.0,
                            component.name()
                        ),
                    },
                    provenance: Some(table.provenance),
                })
            }
        }
        SdkAllowedSource::ConditionalMinimum {
            row,
            by,
            applies_to,
        } => {
            if let Some(reason) = over_budget(&by, limits) {
                return Ok(unknown(reason, provenance));
            }
            let branch = match read_field_text(&by, facts, limits) {
                Ok(branch) => branch,
                Err(verdict) => return Ok(*verdict),
            };
            if let Some(expected) = applies_to
                && branch != expected
            {
                return Ok(not_applicable_cited(
                    format!(
                        "the rule applies to `{expected}`, and {} is `{branch}`",
                        describe(&by)
                    ),
                    provenance,
                ));
            }
            let Some(table) = sdk.threshold(context, row) else {
                return Ok(unknown(
                    format!("the conditional-minimum row `{row}` of `{context}` is not published"),
                    provenance,
                ));
            };
            if table.entries.len() > limits.max_matrix_values {
                return Ok(unknown(
                    format!(
                        "the conditional-minimum row `{row}` holds {} entries, over the {}-entry budget",
                        table.entries.len(),
                        limits.max_matrix_values
                    ),
                    Some(table.provenance),
                ));
            }
            if let Err(error) = table.provenance.validate() {
                return Ok(unknown(
                    format!(
                        "the conditional-minimum row `{row}` has an incomplete citation: {error}"
                    ),
                    Some(table.provenance),
                ));
            }
            let Some(minimum) = table.minimum_for(&branch) else {
                return Ok(unknown(
                    format!(
                        "the conditional-minimum row `{row}` publishes no entry for `{branch}`"
                    ),
                    Some(table.provenance),
                ));
            };
            let value = match read_api_level(&rule.field, facts, limits) {
                Ok(value) => value,
                Err(verdict) => return Ok(*verdict),
            };
            if value >= minimum {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Satisfied,
                    provenance: Some(table.provenance),
                })
            } else {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Violated {
                        detail: format!(
                            "{} is API level {}, below the `{row}` minimum {} for `{branch}`",
                            describe(&rule.field),
                            value.0,
                            minimum.0
                        ),
                    },
                    provenance: Some(table.provenance),
                })
            }
        }
        SdkAllowedSource::ResourceType(expected) => {
            let value = match read_value(rule, facts, limits) {
                Ok(Some(value)) => value,
                Ok(None) => unreachable!("read_value returns a verdict instead of None"),
                Err(mut verdict) => {
                    if verdict.provenance.is_none() {
                        verdict.provenance = provenance;
                    }
                    return Ok(*verdict);
                }
            };
            if value.contains('{') || value.contains('}') {
                return Ok(unknown(
                    format!(
                        "{} is a configuration placeholder, which the load cannot resolve",
                        describe(&rule.field)
                    ),
                    provenance,
                ));
            }
            let Some(rest) = value.strip_prefix('$') else {
                return Ok(not_applicable_cited(
                    format!(
                        "{} is `{value}`, which is not a resource reference",
                        describe(&rule.field)
                    ),
                    provenance,
                ));
            };
            let Some((kind, name)) = rest.split_once(':') else {
                return Ok(not_applicable_cited(
                    format!(
                        "{} is `{value}`, which is not a resource reference",
                        describe(&rule.field)
                    ),
                    provenance,
                ));
            };
            let Some(actual) = ResourceKind::from_token(kind) else {
                return Ok(unknown(
                    format!(
                        "{} names the unknown resource kind `{kind}`",
                        describe(&rule.field)
                    ),
                    provenance,
                ));
            };
            if actual == expected {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Satisfied,
                    provenance,
                })
            } else {
                Ok(SdkVerdict {
                    outcome: SdkOutcome::Violated {
                        detail: format!(
                            "{} is `{value}`, a `{}` resource named `{name}`, but this rule requires `${}:`",
                            describe(&rule.field),
                            actual.token(),
                            expected.token()
                        ),
                    },
                    provenance,
                })
            }
        }
    }
}

/// The SDK window a constrained rule resolves, with the citation of the facts
/// that named the component and API level.
struct SdkWindow {
    component: SdkComponent,
    api_level: SdkApiLevel,
    provenance: Option<SdkFactProvenance>,
}

/// Resolve the declared component/API window. The nested `Result` keeps the
/// distinction between a malformed declaration (`Err`) and a missing fact
/// (`Ok(Err(verdict))`).
fn resolve_window(
    rule: &SdkRuleDescriptor,
    sdk: &dyn SdkFactSource,
    context: &str,
    _limits: &RelationLimits,
) -> Result<Result<SdkWindow, SdkVerdict>, DescriptorError> {
    let Some(component) = sdk.component(context) else {
        let reason = sdk
            .unknown_reason(context, "component")
            .unwrap_or_else(|| format!("the SDK component of `{context}` is not published"));
        return Ok(Err(unknown(reason, None)));
    };
    let provenance = sdk.provenance(context);
    if let ComponentGuard::Only(required) = rule.component
        && component != required
    {
        return Ok(Err(not_applicable_cited(
            format!(
                "the rule applies to component `{}`, and the project resolved `{}`",
                required.name(),
                component.name()
            ),
            provenance,
        )));
    }
    let Some(api_level) = sdk.api_level(context) else {
        let reason = sdk
            .unknown_reason(context, "api")
            .unwrap_or_else(|| format!("the SDK API level of `{context}` is not published"));
        return Ok(Err(unknown(reason, provenance)));
    };
    if !rule.api_levels.contains(api_level) {
        return Ok(Err(not_applicable_cited(
            format!(
                "the rule applies to API levels [{}, {}], and the project resolved {}",
                rule.api_levels
                    .min
                    .map_or("any".to_string(), |level| level.0.to_string()),
                rule.api_levels
                    .max
                    .map_or("any".to_string(), |level| level.0.to_string()),
                api_level.0
            ),
            provenance,
        )));
    }
    Ok(Ok(SdkWindow {
        component,
        api_level,
        provenance,
    }))
}

/// The value a rule's field holds. `Ok(None)` means the facts cannot supply it;
/// `Err` carries the exact verdict explaining why (absent, unknown, over
/// budget), so a caller never re-derives a different reason.
fn read_value(
    rule: &SdkRuleDescriptor,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> Result<Option<String>, Box<SdkVerdict>> {
    read_field_text(&rule.field, facts, limits).map(Some)
}

/// The text a declared field holds, or a verdict explaining why it is unknown.
fn read_field_text(
    reference: &FieldRef,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> Result<String, Box<SdkVerdict>> {
    match facts.value(reference) {
        FactValue::Text(value) => {
            if value.len() > limits.max_version_bytes {
                return Err(Box::new(unknown(
                    format!(
                        "{} holds {} bytes, over the {}-byte budget",
                        describe(reference),
                        value.len(),
                        limits.max_version_bytes
                    ),
                    None,
                )));
            }
            Ok(value)
        }
        FactValue::Absent => Err(Box::new(unknown(
            format!("{} is proven absent", describe(reference)),
            None,
        ))),
        FactValue::Empty => Err(Box::new(unknown(
            format!("{} is an empty container, not a value", describe(reference)),
            None,
        ))),
        FactValue::Unknown(reason) => Err(Box::new(unknown(
            format!("{}: {reason}", describe(reference)),
            None,
        ))),
    }
}

/// The API level a declared field holds, or a verdict explaining why it cannot
/// be read.
fn read_api_level(
    reference: &FieldRef,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> Result<SdkApiLevel, Box<SdkVerdict>> {
    let value = match facts.value(reference) {
        FactValue::Text(value) => value,
        FactValue::Absent => {
            return Err(Box::new(unknown(
                format!("{} is proven absent", describe(reference)),
                None,
            )));
        }
        FactValue::Empty => {
            return Err(Box::new(unknown(
                format!(
                    "{} is an empty container, not an API level",
                    describe(reference)
                ),
                None,
            )));
        }
        FactValue::Unknown(reason) => {
            return Err(Box::new(unknown(
                format!("{}: {reason}", describe(reference)),
                None,
            )));
        }
    };
    if value.len() > limits.max_version_bytes {
        return Err(Box::new(unknown(
            format!(
                "{} holds {} bytes, over the {}-byte budget",
                describe(reference),
                value.len(),
                limits.max_version_bytes
            ),
            None,
        )));
    }
    SdkApiLevel::parse(&value).ok_or_else(|| {
        Box::new(unknown(
            format!(
                "{} holds `{value}`, not a readable API level",
                describe(reference)
            ),
            None,
        ))
    })
}

fn unknown(reason: String, provenance: Option<SdkFactProvenance>) -> SdkVerdict {
    SdkVerdict {
        outcome: SdkOutcome::Unknown { reason },
        provenance,
    }
}

fn not_applicable(detail: String) -> SdkVerdict {
    not_applicable_cited(detail, None)
}

fn not_applicable_cited(detail: String, provenance: Option<SdkFactProvenance>) -> SdkVerdict {
    SdkVerdict {
        outcome: SdkOutcome::NotApplicable { detail },
        provenance,
    }
}

// -------------------------------------------------------- SDK declarations

/// The vendor file the shipped SDK rule was transcribed from.
const VENDOR_VALIDATE_UTIL: &str =
    "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js";

/// The SHA-256 of that file at the surveyed build.
const VENDOR_STARTUP_CONFIG: &str =
    "tools/hvigor/hvigor-ohos-plugin/src/tasks/process-startup-config.js";
const VENDOR_STARTUP_CONFIG_SHA: &str =
    "a37dc15cdadd81a160b1ec4c975a7be2c602e7aca27ed1f0ad986e41b798feb2";

pub const VENDOR_VALIDATE_UTIL_SHA: &str =
    "5199f6b71f6938320df8ce435bd47e8dc5defb902bd3c3ad4cc0c701f7a64b0b";

/// The vendor file that publishes the supported model and compile versions.
pub const VENDOR_VERSION_CONST: &str = "tools/hvigor/hvigor-ohos-plugin/src/const/version-const.js";

/// The SHA-256 of that file at the surveyed build.
pub const VENDOR_VERSION_CONST_SHA: &str =
    "b782cfa8f1487964af27085e3f10c20717b20cb712a1e5baff0941fb57951b33";

/// The context the load publishes the supported `modelVersion` window in.
///
/// It is not a project document: the window is a toolchain fact, and the
/// relation rule reads it by name instead of carrying the bounds as constants.
pub const MODEL_VERSION_WINDOW_CONTEXT: &str = "vendor-version-const";

/// The matrix row the installed toolchain publishes its supported
/// `compileSdkVersion` in.
pub const SUPPORTED_COMPILE_SDK_ROW: &str = "supported.compileSdkVersion";

/// The context the FA legacy module configuration (`src/main/config.json`)
/// publishes its facts in.
pub const FA_MODULE_CONFIG_CONTEXT: &str = "fa-config";

/// The production SDK and resource-type rule declarations hapx ships.
///
/// The HOS API compatibility rule is the vendor's `hosApiCompatible` map: the
/// compile API level selects the oldest compatible one. The **values** are
/// vendor facts and are deliberately not bundled; the fact producer reads them
/// out of the vendor validator at load time and cites its bytes, so until that
/// producer publishes the row the rule answers `Unknown`. That is the honest
/// state, and it is what makes the family testable without copying vendor
/// constants into a declaration.
///
/// The resource-type rules are hapx conventions: the vendor Schema already
/// checks the `$media:`/`$string:` spelling for some fields, but it cannot say
/// which kinds a field may reference. These declarations state that contract
/// and cite `RuleOrigin::Hapx`, never a vendor method or digest.
///
/// Adding another rule of this family is one entry here plus a data test; no
/// evaluator code changes.
/// The conditional-minimum row the FA/Stage rules read. Its entries are the
/// vendor's `ApiType` branch names mapped to the oldest compatible API level the
/// branch allows.
pub const FA_STAGE_MINIMUM_ROW: &str = "sdk.api-compatible-minimum";

/// The conditional-minimum row the compatible-SDK rule reads. Its entries split
/// the minimum on the atomic-service branch actually configured.
pub const COMPATIBLE_MINIMUM_ROW: &str = "sdk.minimum-compatible";

pub const SDK_RULES: &[SdkRuleDescriptor] = &[
    SdkRuleDescriptor {
        id: "hos-api-compatibility/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ProjectBuildProfile,
        // `ValidateUtil.hosApiMatrixCheck` returns pass immediately for a
        // non-HarmonyOS project (`if (!e.isHarmonyOS()) ...`), so the rule is
        // not applicable to the OpenHarmony component.
        component: ComponentGuard::Only(SdkComponent::Hms),
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("build-profile", &["compatibleSdkVersion"]),
        allowed: SdkAllowedSource::MatrixMinimum {
            row: "hos.api-compatibility",
            by: FieldRef::new("build-profile", &["compileSdkVersion"]),
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.hosApiMatrixCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    SdkRuleDescriptor {
        id: "compatible-sdk-version-minimum/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ProjectBuildProfile,
        // `integrationVersionCheck` only compares the compatible minimum inside
        // its `isHarmonyOS()` branch; an OpenHarmony project is outside it.
        component: ComponentGuard::Only(SdkComponent::Hms),
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("build-profile", &["compatibleSdkVersion"]),
        allowed: SdkAllowedSource::ConditionalMinimum {
            row: COMPATIBLE_MINIMUM_ROW,
            by: FieldRef::new("build-profile", &["atomicService"]),
            applies_to: None,
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.integrationVersionCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    SdkRuleDescriptor {
        id: "fa-compatible-sdk-minimum/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ProjectBuildProfile,
        component: ComponentGuard::Any,
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("build-profile", &["compatibleSdkVersion"]),
        allowed: SdkAllowedSource::ConditionalMinimum {
            row: FA_STAGE_MINIMUM_ROW,
            by: FieldRef::new("module-build-profile", &["apiType"]),
            applies_to: Some("faMode"),
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.apiCompatibleCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    SdkRuleDescriptor {
        id: "stage-compatible-sdk-minimum/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ProjectBuildProfile,
        component: ComponentGuard::Any,
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("build-profile", &["compatibleSdkVersion"]),
        allowed: SdkAllowedSource::ConditionalMinimum {
            row: FA_STAGE_MINIMUM_ROW,
            by: FieldRef::new("module-build-profile", &["apiType"]),
            applies_to: Some("stageMode"),
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.apiCompatibleCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    SdkRuleDescriptor {
        id: "compile-sdk-version-supported/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ProjectBuildProfile,
        // `integrationVersionCheck` checks the compile SDK only inside its
        // `isHarmonyOS()` branch; an OpenHarmony project only has the
        // presence check (a different inventory rule).
        component: ComponentGuard::Only(SdkComponent::Hms),
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("build-profile", &["compileSdkVersion"]),
        allowed: SdkAllowedSource::PublishedVersion(SUPPORTED_COMPILE_SDK_ROW),
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.integrationVersionCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    SdkRuleDescriptor {
        id: "app-icon-media/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::AppManifest,
        component: ComponentGuard::Any,
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("app", &["app", "icon"]),
        allowed: SdkAllowedSource::ResourceType(ResourceKind::Media),
        origin: RuleOrigin::Hapx {
            convention: "app-icon-references-a-media-resource",
        },
    },
    SdkRuleDescriptor {
        id: "app-label-string/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::AppManifest,
        component: ComponentGuard::Any,
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("app", &["app", "label"]),
        allowed: SdkAllowedSource::ResourceType(ResourceKind::String),
        origin: RuleOrigin::Hapx {
            convention: "app-label-references-a-string-resource",
        },
    },
    SdkRuleDescriptor {
        id: "module-pages-profile/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ModuleManifest,
        component: ComponentGuard::Any,
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("module", &["module", "pages"]),
        allowed: SdkAllowedSource::ResourceType(ResourceKind::Profile),
        origin: RuleOrigin::Hapx {
            convention: "module-pages-references-a-profile-resource",
        },
    },
    SdkRuleDescriptor {
        id: "module-system-theme-profile/1",
        vocabulary: OVERLAY_VOCABULARY,
        role: ConfigRole::ModuleManifest,
        component: ComponentGuard::Any,
        api_levels: ApiLevelWindow::any(),
        field: FieldRef::new("module", &["module", "systemTheme"]),
        allowed: SdkAllowedSource::ResourceType(ResourceKind::Profile),
        origin: RuleOrigin::Hapx {
            convention: "module-system-theme-references-a-profile-resource",
        },
    },
];

/// The production `relation` declarations hapx ships.
///
/// The two halves of `ValidateUtil.modelVersionCheck`: the project's two
/// `modelVersion` declarations must agree, and the value must be inside the
/// window `version-const.js` publishes. Both operands are facts a load
/// publishes, so neither declaration carries a version bound of its own.
pub const RELATION_RULES: &[RelationRuleDescriptor] = &[
    RelationRuleDescriptor {
        id: "model-version-equality/1",
        role: ConfigRole::ProjectHvigorConfig,
        spec: RelationSpec::Equal {
            left: FieldRef::new("hvigor-config", &["modelVersion"]),
            right: FieldRef::new("oh-package", &["modelVersion"]),
        },
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.modelVersionCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    RelationRuleDescriptor {
        id: "model-version-supported/1",
        role: ConfigRole::ProjectHvigorConfig,
        spec: RelationSpec::VersionInRange {
            value: FieldRef::new("hvigor-config", &["modelVersion"]),
            window: FieldRef::new(MODEL_VERSION_WINDOW_CONTEXT, &["supportedModelVersion"]),
        },
        // The vendor bounds are `VersionConst.MINIMUM_MODEL_VERSION` and
        // `VersionConst.CURRENT_MODEL_VERSION`; the window fact is published
        // from those bytes and the installed SDK's own platform version.
        origin: RuleOrigin::Vendor {
            file: VENDOR_VERSION_CONST,
            method: "VersionConst.MINIMUM_MODEL_VERSION/CURRENT_MODEL_VERSION",
            version: "26.0.0.851",
            sha256: VENDOR_VERSION_CONST_SHA,
        },
    },
];

/// One hapx-authored **standard JSON Schema** overlay.
///
/// These rules are static-schema constraints the vendor validator enforces but
/// the shipped vendor Schema does not state. Writing them in a hapx-owned Schema
/// document — compiled and evaluated by the same [`super::compile`] and
/// [`super::evaluate`] engines as the vendor Schema — keeps the vendor bytes and
/// their identity untouched while giving each rule its own declaration,
/// diagnostic token and range. The document is a normal JSON Schema: nothing
/// here is a second evaluator, and adding a rule is another entry with the same
/// tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandardSchemaRule {
    /// The stable inventory rule id.
    pub id: &'static str,
    /// The configuration document the rule applies to.
    pub role: ConfigRole,
    /// The standard JSON Schema document that states the rule.
    pub schema: &'static str,
    /// The vendor method and bytes the rule was transcribed from.
    pub origin: RuleOrigin,
    /// The vendor's own diagnostic token, recorded for the rule's message.
    pub diagnostic: &'static str,
}

/// The five static-schema constraints of.
///
/// Each document repeats only the vendor validator's branch; a document that
/// lacks `app.products` (or `forms`) is outside the rule, so a synthetic Schema
/// and an unrelated project never gain a violation from it.
pub const STANDARD_SCHEMA_RULES: &[StandardSchemaRule] = &[
    StandardSchemaRule {
        id: "openharmony-requires-compile-sdk",
        role: ConfigRole::ProjectBuildProfile,
        schema: r#"{
  "properties": {
    "app": {
      "properties": {
        "products": {
          "items": {
            "if": {
              "properties": { "name": { "const": "default" } },
              "required": ["name"]
            },
            "then": {
              "if": {
                "properties": { "runtimeOS": { "const": "OpenHarmony" } },
                "required": ["runtimeOS"]
              },
              "then": { "required": ["compileSdkVersion"] }
            }
          }
        }
      }
    }
  }
}"#,
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.integrationVersionCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
        diagnostic: "OPENHARMONY_WITHOUT_COMPILESDKVERSION",
    },
    StandardSchemaRule {
        id: "compatible-sdk-version-required",
        role: ConfigRole::ProjectBuildProfile,
        schema: r#"{
  "properties": {
    "app": {
      "properties": {
        "products": {
          "items": {
            "if": {
              "properties": { "name": { "const": "default" } },
              "required": ["name"]
            },
            "then": { "required": ["compatibleSdkVersion"] }
          }
        }
      }
    }
  }
}"#,
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.apiConfigurationCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
        diagnostic: "NO_COMPATIBLESDKVERSION",
    },
    StandardSchemaRule {
        id: "openharmony-requires-compile-sdk-field",
        role: ConfigRole::ProjectBuildProfile,
        schema: r#"{
  "properties": {
    "app": {
      "properties": {
        "products": {
          "items": {
            "if": {
              "properties": { "name": { "const": "default" } },
              "required": ["name"]
            },
            "then": {
              "if": {
                "anyOf": [
                  {
                    "properties": { "runtimeOS": { "const": "OpenHarmony" } },
                    "required": ["runtimeOS"]
                  },
                  {
                    "properties": {
                      "compatibleSdkVersion": { "type": "number" }
                    },
                    "required": ["compatibleSdkVersion"]
                  }
                ]
              },
              "then": { "required": ["compileSdkVersion"] }
            }
          }
        }
      }
    }
  }
}"#,
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.apiConfigurationCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
        diagnostic: "NO_COMPILESDKVERSION_IN_OPENHARMONY",
    },
    StandardSchemaRule {
        id: "default-product-required",
        role: ConfigRole::ProjectBuildProfile,
        schema: r#"{
  "properties": {
    "app": {
      "properties": {
        "products": {
          "contains": {
            "properties": { "name": { "const": "default" } },
            "required": ["name"]
          }
        }
      }
    }
  }
}"#,
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.validateContainsDefault",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
        diagnostic: "NO_DEFAULT_PRODUCT",
    },
    StandardSchemaRule {
        id: "update-enabled-fields",
        role: ConfigRole::FormConfig,
        schema: r#"{
  "properties": {
    "forms": {
      "items": {
        "if": {
          "properties": { "updateEnabled": { "const": true } },
          "required": ["updateEnabled"]
        },
        "then": {
          "anyOf": [
            { "required": ["scheduledUpdateTime"] },
            { "required": ["updateDuration"] }
          ]
        }
      }
    }
  }
}"#,
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.checkUpdateEnable",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
        diagnostic: "WHEN_UPDATEENABLED_EXISTS_UPDATEDURATION_AND_SCHEDULEUPDATETIME_ARE_NOT_EMPTY",
    },
];

/// The rules that apply to `role`, in declaration order.
pub fn standard_schema_rules_for(
    role: ConfigRole,
) -> impl Iterator<Item = &'static StandardSchemaRule> {
    STANDARD_SCHEMA_RULES
        .iter()
        .filter(move |rule| rule.role == role)
}

/// A stable digest of the shipped path-boundary declarations.
///
/// The overlay identity folds this value, so a rule edit (a new suffix, a
/// changed applicability) moves the configuration `resultId`.
pub fn path_rules_digest(rules: &[PathRuleDescriptor]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut input = |part: &str| {
        hasher.update(part.as_bytes());
        hasher.update([0xff]);
    };
    input(OVERLAY_VOCABULARY);
    for rule in rules {
        input(rule.id);
        input(rule.role.name());
        input(&rule.origin.citation());
        input(rule.field_id.unwrap_or("none"));
        input(rule.field.context);
        for segment in rule.field.path {
            input(segment);
        }
        let kind = match rule.kind {
            PathRuleKind::NotAbsolute => "not-absolute",
            PathRuleKind::SuffixIn(extensions) => {
                for extension in extensions {
                    input(extension);
                }
                "suffix"
            }
            PathRuleKind::InsideModule => "inside-module",
            PathRuleKind::Exists => "exists",
            PathRuleKind::ProfileExists => "profile-exists",
            PathRuleKind::LocalDependencyInsideModule => "local-dependency",
            PathRuleKind::TargetResourceDirectory => "target-resource",
        };
        input(kind);
        input(match rule.applies {
            PathRuleApplies::EveryOccurrence => "every-occurrence",
            PathRuleApplies::StartupProfile => "startup-profile",
        });
    }
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A stable digest of the shipped `relation` declarations. `overlay_identity`
/// covers the path and SDK families; the relation rules are declared here and
/// folded into the configuration `resultId` through this value, so a rule edit
/// cannot leave a cached report unchanged.
pub fn relation_rules_digest(rules: &[RelationRuleDescriptor]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut input = |part: &str| {
        hasher.update(part.as_bytes());
        hasher.update([0xff]);
    };
    input(OVERLAY_VOCABULARY);
    input(OVERLAY_REVISION);
    for rule in rules {
        input(rule.id);
        input(rule.role.name());
        input(rule.origin.citation().as_str());
        match &rule.spec {
            RelationSpec::Equal { left, right } => {
                input("equal");
                input(left.context);
                for segment in left.path {
                    input(segment);
                }
                input(right.context);
                for segment in right.path {
                    input(segment);
                }
            }
            RelationSpec::VersionInRange { value, window } => {
                input("version-in-range");
                input(value.context);
                for segment in value.path {
                    input(segment);
                }
                input(window.context);
                for segment in window.path {
                    input(segment);
                }
            }
        }
    }
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// One `relation` declaration plus the document role its verdict is projected
/// on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationRuleDescriptor {
    pub id: &'static str,
    pub role: ConfigRole,
    pub spec: RelationSpec,
    pub origin: RuleOrigin,
}

impl RelationRuleDescriptor {
    /// Validate the declaration's own meta-shape.
    pub fn validate(&self) -> Result<(), DescriptorError> {
        if self.id.is_empty() {
            return Err(DescriptorError::InvalidSdkRule {
                detail: "the relation rule id is empty".to_string(),
            });
        }
        self.spec.validate()?;
        self.origin.validate()
    }

    /// The stable diagnostic code a violation of this rule reports.
    pub const fn diagnostic_code(&self) -> &'static str {
        "config-relation-rule"
    }
}

// ----------------------------------------------------------- path family

/// The directory a path-valued field's value is relative to.
///
/// This is a *declaration*: [`PATH_FAMILY`] names it once per field, and
/// `config_lang::paths` reads it instead of deriving "what a `srcEntry` is
/// relative to" from the field's spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathBase {
    /// The directory that holds the configuration file itself.
    ConfigDir,
    /// The module's `src/main` directory.
    ModuleSourceDir,
    /// The module's `src/main/resources` directory. Declared for the
    /// `$profile:` startup reference the path rule resolves, which the generic
    /// path abilities deliberately do not model (the resource layer owns
    /// `$profile:` references).
    ModuleResourcesDir,
}

impl PathBase {
    pub const fn name(self) -> &'static str {
        match self {
            PathBase::ConfigDir => "config-dir",
            PathBase::ModuleSourceDir => "module-source-dir",
            PathBase::ModuleResourcesDir => "module-resources-dir",
        }
    }
}

/// The kind of target a path field names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathTargetKind {
    File,
    Directory,
}

impl PathTargetKind {
    pub const fn name(self) -> &'static str {
        match self {
            PathTargetKind::File => "file",
            PathTargetKind::Directory => "directory",
        }
    }
}

/// Where a path field's completion candidates come from.
///
/// One source, declared rather than implied: the frozen target universe a load
/// published. A query never lists a directory to answer a completion, and no
/// second candidate source exists to disagree with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathCandidateSource {
    /// [`PathIndex`](super::super::paths::PathIndex), built at load time.
    FrozenTargets,
}

impl PathCandidateSource {
    pub const fn name(self) -> &'static str {
        match self {
            PathCandidateSource::FrozenTargets => "frozen-targets",
        }
    }
}

/// Where a path field's missing/wrong-kind diagnostic comes from.
///
/// One source, declared rather than implied: the frozen input sets (enumerated
/// parents and negative probes) a load published. An unprovable target is
/// silent, never a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathDiagnosticSource {
    /// The frozen [`PathInputs`](super::super::paths::PathInputs) evidence.
    FrozenInputs,
}

impl PathDiagnosticSource {
    pub const fn name(self) -> &'static str {
        match self {
            PathDiagnosticSource::FrozenInputs => "frozen-inputs",
        }
    }
}

/// One declared path-valued field.
///
/// The five facts a path reference needs — base, target kind, scheme gate,
/// candidate source and diagnostic source — each have exactly one home: this
/// declaration. `config_lang::paths` dereferences it for every field and every
/// one of the four protocol abilities, so a second table cannot state a
/// different base or target without failing
/// `every_field_has_exactly_one_declaration`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathFieldDeclaration {
    /// The stable id the selector table and `PathField` share.
    pub id: &'static str,
    /// The name hovers and diagnostics spell.
    pub name: &'static str,
    pub base: PathBase,
    pub target: PathTargetKind,
    /// The URI scheme the value must carry before its path text, when gated.
    pub scheme: Option<&'static str>,
    pub candidates: PathCandidateSource,
    pub diagnostic: PathDiagnosticSource,
}

/// One key-path segment of a field selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSegment {
    /// An object key that must match exactly.
    Key(&'static str),
    /// Any single segment: an array index or a dynamic-key name.
    Any,
}

/// One selector: for `role`, a value at `segments` is the field with id
/// `field`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathSelectorDeclaration {
    pub role: ConfigRole,
    pub segments: &'static [PathSegment],
    pub field: &'static str,
}

/// The compiled path-rule family: the declarations plus the selectors that bind
/// them to documents.
///
/// This is the one artefact the four abilities compile and share; `paths` reads
/// it rather than keeping a table of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathFamily {
    pub fields: &'static [PathFieldDeclaration],
    pub selectors: &'static [PathSelectorDeclaration],
}

/// The ten declared path-valued fields.
///
/// The inventory was checked against a real DevEco `26.0.0.851` installation: a
/// Stage `module.json5` is wrapped in one `module` object, `main`/`types` exist
/// only in the module-level `oh-package.json5` schema, and only a `file:`
/// dependency is a path.
pub const PATH_FIELD_DECLARATIONS: &[PathFieldDeclaration] = &[
    PathFieldDeclaration {
        id: "module-src-entry",
        name: "module srcEntry",
        base: PathBase::ModuleSourceDir,
        target: PathTargetKind::File,
        scheme: None,
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "ability-src-entry",
        name: "ability srcEntry",
        base: PathBase::ModuleSourceDir,
        target: PathTargetKind::File,
        scheme: None,
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "extension-ability-src-entry",
        name: "extensionAbility srcEntry",
        base: PathBase::ModuleSourceDir,
        target: PathTargetKind::File,
        scheme: None,
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "module-src-path",
        name: "module srcPath",
        base: PathBase::ConfigDir,
        target: PathTargetKind::Directory,
        scheme: None,
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "package-main",
        name: "package main",
        base: PathBase::ConfigDir,
        target: PathTargetKind::File,
        scheme: None,
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "package-types",
        name: "package types",
        base: PathBase::ConfigDir,
        target: PathTargetKind::File,
        scheme: None,
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "file-dependency",
        name: "local file dependency",
        base: PathBase::ConfigDir,
        target: PathTargetKind::Directory,
        scheme: Some("file:"),
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "startup-src-entry",
        name: "startup task srcEntry",
        base: PathBase::ModuleSourceDir,
        target: PathTargetKind::File,
        scheme: None,
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "target-resource-dir",
        name: "target resource directory",
        base: PathBase::ConfigDir,
        target: PathTargetKind::Directory,
        scheme: None,
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
    PathFieldDeclaration {
        id: "app-startup-profile",
        name: "app startup profile",
        base: PathBase::ModuleResourcesDir,
        target: PathTargetKind::File,
        scheme: Some("$profile:"),
        candidates: PathCandidateSource::FrozenTargets,
        diagnostic: PathDiagnosticSource::FrozenInputs,
    },
];

/// The selectors that bind each declared field to a role and key path.
///
/// `ConfigRole::ProjectPackage` appears only for the `file:` dependency: the
/// project-level `oh-package.json5` schema declares no `main`/`types`, so
/// offering them there would be a rule the real toolchain does not have.
pub const PATH_SELECTORS: &[PathSelectorDeclaration] = &[
    PathSelectorDeclaration {
        role: ConfigRole::ModuleManifest,
        segments: &[PathSegment::Key("module"), PathSegment::Key("srcEntry")],
        field: "module-src-entry",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ModuleManifest,
        segments: &[
            PathSegment::Key("module"),
            PathSegment::Key("abilities"),
            PathSegment::Any,
            PathSegment::Key("srcEntry"),
        ],
        field: "ability-src-entry",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ModuleManifest,
        segments: &[
            PathSegment::Key("module"),
            PathSegment::Key("extensionAbilities"),
            PathSegment::Any,
            PathSegment::Key("srcEntry"),
        ],
        field: "extension-ability-src-entry",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ProjectBuildProfile,
        segments: &[
            PathSegment::Key("modules"),
            PathSegment::Any,
            PathSegment::Key("srcPath"),
        ],
        field: "module-src-path",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ModulePackage,
        segments: &[PathSegment::Key("main")],
        field: "package-main",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ModulePackage,
        segments: &[PathSegment::Key("types")],
        field: "package-types",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ModulePackage,
        segments: &[PathSegment::Key("dependencies"), PathSegment::Any],
        field: "file-dependency",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ModulePackage,
        segments: &[PathSegment::Key("devDependencies"), PathSegment::Any],
        field: "file-dependency",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ProjectPackage,
        segments: &[PathSegment::Key("dependencies"), PathSegment::Any],
        field: "file-dependency",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ProjectPackage,
        segments: &[PathSegment::Key("devDependencies"), PathSegment::Any],
        field: "file-dependency",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ProfilePayload,
        segments: &[
            PathSegment::Key("startupTasks"),
            PathSegment::Any,
            PathSegment::Key("srcEntry"),
        ],
        field: "startup-src-entry",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ProfilePayload,
        segments: &[PathSegment::Key("configEntry")],
        field: "startup-src-entry",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ModuleBuildProfile,
        segments: &[
            PathSegment::Key("targets"),
            PathSegment::Any,
            PathSegment::Key("resource"),
            PathSegment::Key("directories"),
            PathSegment::Any,
        ],
        field: "target-resource-dir",
    },
    PathSelectorDeclaration {
        role: ConfigRole::ModuleManifest,
        segments: &[PathSegment::Key("module"), PathSegment::Key("appStartup")],
        field: "app-startup-profile",
    },
];

/// The compiled path family, built once from the two declaration tables.
pub const PATH_FAMILY: PathFamily = PathFamily {
    fields: PATH_FIELD_DECLARATIONS,
    selectors: PATH_SELECTORS,
};

impl PathFamily {
    /// The declaration with `id`, when one is declared.
    pub fn field(&self, id: &str) -> Option<&'static PathFieldDeclaration> {
        self.fields.iter().find(|field| field.id == id)
    }

    /// The declared field `role` selects at key path `segments`.
    ///
    /// The selector, not a field's spelling, decides: a plain string whose name
    /// contains `path` or `entry` is never guessed into a path.
    pub fn field_for(
        &self,
        role: ConfigRole,
        segments: &[String],
    ) -> Option<&'static PathFieldDeclaration> {
        let selector = self.selectors.iter().find(|selector| {
            selector.role == role && matches_segments(selector.segments, segments)
        })?;
        self.field(selector.field)
    }
}

fn matches_segments(pattern: &[PathSegment], segments: &[String]) -> bool {
    pattern.len() == segments.len()
        && pattern.iter().zip(segments).all(|(pattern, segment)| {
            matches!(pattern, PathSegment::Any)
                || matches!(pattern, PathSegment::Key(key) if key == segment)
        })
}

/// What a path rule requires of one occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRuleKind {
    /// The value is not an absolute filesystem path.
    NotAbsolute,
    /// The resolved target's extension is one of the listed spellings.
    SuffixIn(&'static [&'static str]),
    /// The resolved target stays inside the module root, compared lexically the
    /// way the vendor's `String#startsWith` does.
    InsideModule,
    /// The resolved target exists.
    Exists,
    /// A `$profile:name` reference names an existing
    /// `<module>/src/main/resources/base/profile/<name>.json`.
    ProfileExists,
    /// A local dependency stays inside the module root, under the vendor's
    /// `strictMode.harLocalDependencyCheck` condition.
    LocalDependencyInsideModule,
    /// A `targets[].resource.directories[]` value has the vendor's accepted
    /// spelling and resolves to an existing path.
    TargetResourceDirectory,
}

/// When a path rule claims a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRuleApplies {
    /// Every occurrence of the declared path field in a document of `role`.
    EveryOccurrence,
    /// Only the startup profile document a module manifest declares.
    StartupProfile,
}

/// One path-boundary rule.
///
/// The rule names either a declared [`PATH_FAMILY`] field (`field_id`) or a
/// rule-owned `FieldRef`; `origin` keeps vendor semantics and hapx conventions
/// distinguishable. Evaluation runs in `config_lang::paths` against the frozen
/// path index, so a query performs no IO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathRuleDescriptor {
    pub id: &'static str,
    pub role: ConfigRole,
    /// The [`PATH_FAMILY`] field whose occurrences the rule reads, when it
    /// reads a declared path field.
    pub field_id: Option<&'static str>,
    /// The field the finding anchors on and the message names.
    pub field: FieldRef,
    pub applies: PathRuleApplies,
    pub kind: PathRuleKind,
    pub origin: RuleOrigin,
}

impl PathRuleDescriptor {
    /// The stable diagnostic code a violation reports.
    pub const fn diagnostic_code(&self) -> &'static str {
        "config-path-rule"
    }

    /// Validate the declaration's own shape.
    pub fn validate(&self) -> Result<(), DescriptorError> {
        if self.id.is_empty() {
            return Err(DescriptorError::InvalidPathRule {
                detail: "the path rule id is empty".to_string(),
            });
        }
        if self.field.context.is_empty() || self.field.path.is_empty() {
            return Err(DescriptorError::InvalidPathRule {
                detail: format!("`{}` names an empty field", self.id),
            });
        }
        if let Some(field_id) = self.field_id
            && PATH_FAMILY.field(field_id).is_none()
        {
            return Err(DescriptorError::InvalidPathRule {
                detail: format!("`{}` names undeclared path field `{field_id}`", self.id),
            });
        }
        self.origin.validate()
    }
}

/// The production path-boundary rules.
pub const PATH_RULES: &[PathRuleDescriptor] = &[
    PathRuleDescriptor {
        id: "local-dependency-inside-module/1",
        role: ConfigRole::ModulePackage,
        field_id: Some("file-dependency"),
        field: FieldRef::new("module-package", &["dependencies"]),
        applies: PathRuleApplies::EveryOccurrence,
        kind: PathRuleKind::LocalDependencyInsideModule,
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.validateLocalDependency",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    PathRuleDescriptor {
        id: "target-customize-resource-path/1",
        role: ConfigRole::ModuleBuildProfile,
        field_id: Some("target-resource-dir"),
        field: FieldRef::new("module-build-profile", &["targets"]),
        applies: PathRuleApplies::EveryOccurrence,
        kind: PathRuleKind::TargetResourceDirectory,
        origin: RuleOrigin::Vendor {
            file: VENDOR_VALIDATE_UTIL,
            method: "ValidateUtil.validateTargetCustomizeResources",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATE_UTIL_SHA,
        },
    },
    PathRuleDescriptor {
        id: "startup-src-entry-absolute/1",
        role: ConfigRole::ProfilePayload,
        field_id: Some("startup-src-entry"),
        field: FieldRef::new("startup", &["startupTasks"]),
        applies: PathRuleApplies::StartupProfile,
        kind: PathRuleKind::NotAbsolute,
        origin: RuleOrigin::Vendor {
            file: VENDOR_STARTUP_CONFIG,
            method: "ProcessStartupConfig.checkStartupPath",
            version: "26.0.0.851",
            sha256: VENDOR_STARTUP_CONFIG_SHA,
        },
    },
    PathRuleDescriptor {
        id: "startup-src-entry-suffix/1",
        role: ConfigRole::ProfilePayload,
        field_id: Some("startup-src-entry"),
        field: FieldRef::new("startup", &["startupTasks"]),
        applies: PathRuleApplies::StartupProfile,
        kind: PathRuleKind::SuffixIn(&["ets", "ts", "js"]),
        origin: RuleOrigin::Vendor {
            file: VENDOR_STARTUP_CONFIG,
            method: "ProcessStartupConfig.checkStartupPath",
            version: "26.0.0.851",
            sha256: VENDOR_STARTUP_CONFIG_SHA,
        },
    },
    PathRuleDescriptor {
        id: "startup-src-entry-inside-module/1",
        role: ConfigRole::ProfilePayload,
        field_id: Some("startup-src-entry"),
        field: FieldRef::new("startup", &["startupTasks"]),
        applies: PathRuleApplies::StartupProfile,
        kind: PathRuleKind::InsideModule,
        origin: RuleOrigin::Vendor {
            file: VENDOR_STARTUP_CONFIG,
            method: "ProcessStartupConfig.checkStartupPath",
            version: "26.0.0.851",
            sha256: VENDOR_STARTUP_CONFIG_SHA,
        },
    },
    PathRuleDescriptor {
        id: "startup-src-entry-exists/1",
        role: ConfigRole::ProfilePayload,
        field_id: Some("startup-src-entry"),
        field: FieldRef::new("startup", &["startupTasks"]),
        applies: PathRuleApplies::StartupProfile,
        kind: PathRuleKind::Exists,
        origin: RuleOrigin::Vendor {
            file: VENDOR_STARTUP_CONFIG,
            method: "ProcessStartupConfig.checkStartupPath",
            version: "26.0.0.851",
            sha256: VENDOR_STARTUP_CONFIG_SHA,
        },
    },
    PathRuleDescriptor {
        id: "startup-profile-file-exists/1",
        role: ConfigRole::ModuleManifest,
        field_id: None,
        field: FieldRef::new("module", &["module", "appStartup"]),
        applies: PathRuleApplies::EveryOccurrence,
        kind: PathRuleKind::ProfileExists,
        origin: RuleOrigin::Vendor {
            file: VENDOR_STARTUP_CONFIG,
            method: "ProcessStartupConfig.checkResReferenceConfig",
            version: "26.0.0.851",
            sha256: VENDOR_STARTUP_CONFIG_SHA,
        },
    },
];

// ---------------------------------------------------------------- identities

/// The source token every hapx overlay identity records.
pub const OVERLAY_SOURCE: &str = "hapx";

/// The overlay **declaration** revision.
///
/// It is deliberately separate from [`OVERLAY_VOCABULARY`]: the vocabulary says
/// which tokens exist, this revision says which declarations hapx ships. A
/// semantic change to a declaration table (a base, a target kind, a scheme, a
/// matrix row, a selector) is a new revision, so a cached answer derived from
/// the old declarations cannot be silently reused.
pub const OVERLAY_REVISION: &str = "hapx-overlay/1";

/// The identity of one role's hapx-authored overlay declarations.
///
/// The vendor's [`SchemaIdentity`](super::SchemaIdentity) and this identity are
/// **separate**: each keeps its own version, source, role, component and
/// SHA-256. A composite answer names both, and the vendor digest is never
/// replaced by an overlay digest — the pair is what a cache or a revision hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayIdentity {
    /// The vocabulary the declarations are written in.
    pub vocabulary: &'static str,
    /// The declaration revision (see [`OVERLAY_REVISION`]).
    pub revision: &'static str,
    /// Who authored the declarations (`hapx`).
    pub source: &'static str,
    /// The configuration role the declarations apply to.
    pub role: ConfigRole,
    /// The SDK component the declarations are restricted to, when exactly one
    /// component is declared. Path declarations carry no component: the role and
    /// the document decide.
    pub component: Option<SdkComponent>,
    /// How many declarations (fields plus rules) the digest covers.
    pub rules: usize,
    /// SHA-256 of the canonical declaration text for this role.
    pub sha256: [u8; 32],
}

impl OverlayIdentity {
    /// The lowercase hex digest.
    pub fn sha256_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.sha256 {
            out.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0'));
            out.push(char::from_digit((byte & 0x0f) as u32, 16).unwrap_or('0'));
        }
        out
    }

    /// Whether these declarations are written in the vocabulary and revision
    /// this build evaluates.
    ///
    /// An identity from another revision is readable (it still names its own
    /// digest), but it does not apply: a cache key must not treat a stale
    /// overlay as the current one.
    pub fn is_applicable(&self) -> bool {
        self.vocabulary == OVERLAY_VOCABULARY && self.revision == OVERLAY_REVISION
    }

    /// A short, cache-keyable token: revision, source, role and a digest prefix.
    pub fn short_token(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.revision,
            self.source,
            self.role.name(),
            &self.sha256_hex()[..16]
        )
    }
}

/// The composite identity of one role's answer: the vendor Schema identity plus
/// the hapx overlay identity, when the role has overlay declarations.
///
/// Both halves stay readable. [`Self::revision`] hashes both identities, so a
/// change to either invalidates a cached result; [`Self::vendor_sha256`] still
/// returns the vendor's **original** digest, which an overlay never replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositeIdentity {
    pub vendor: super::SchemaIdentity,
    pub overlay: Option<OverlayIdentity>,
}

impl CompositeIdentity {
    /// SHA-256 over the complete vendor identity and the applicable overlay
    /// identity.
    ///
    /// Every field that can change a vendor answer participates explicitly:
    /// role, product, toolchain version, dialect, the **full** 32-byte digest,
    /// source, origin, adapter revision, license basis and amendment token.
    /// [`super::SchemaIdentity::short_token`] is deliberately not used: it
    /// truncates the digest and omits version/source/origin, so it is a display
    /// token, not a cache key.
    pub fn revision(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(b"hapx-config-composite/2");
        {
            let mut field = |part: &[u8]| {
                hasher.update([0xff]);
                hasher.update(part);
            };
            field(b"vendor");
            field(self.vendor.role.name().as_bytes());
            field(self.vendor.product.name().as_bytes());
            field(self.vendor.version.as_bytes());
            field(self.vendor.dialect.name().as_bytes());
            field(&self.vendor.sha256);
            field(self.vendor.source.name().as_bytes());
            field(self.vendor.origin.as_bytes());
            field(self.vendor.adapter.as_bytes());
            field(self.vendor.license.as_bytes());
            match self.vendor.amendment {
                Some(amendment) => field(amendment.as_bytes()),
                None => field(b"no-amendment"),
            }
            field(b"overlay");
            match &self.overlay {
                Some(overlay) if overlay.is_applicable() => {
                    field(overlay.vocabulary.as_bytes());
                    field(overlay.revision.as_bytes());
                    field(overlay.source.as_bytes());
                    field(overlay.role.name().as_bytes());
                    field(&overlay.sha256);
                }
                // A stale overlay revision is readable but not applicable: it
                // must not move a cache key, exactly as if this build had no
                // overlay.
                Some(_) | None => field(b"no-overlay"),
            }
        }
        hasher.finalize().into()
    }

    /// The composite digest as lowercase hex.
    pub fn revision_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.revision() {
            out.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0'));
            out.push(char::from_digit((byte & 0x0f) as u32, 16).unwrap_or('0'));
        }
        out
    }

    /// The vendor's own digest, untouched by any overlay.
    pub fn vendor_sha256(&self) -> [u8; 32] {
        self.vendor.sha256
    }

    /// The vendor's own short token, untouched by any overlay.
    pub fn vendor_token(&self) -> String {
        self.vendor.short_token()
    }
}

/// Build the overlay identity for `role` from a path family and the SDK rules
/// that apply to it.
///
/// `None` means "this role has no hapx-authored overlay declarations": it is not
/// the same as an empty declaration set, which would hash to a value. The digest
/// covers declarations only — never a document, a fact or a timestamp — so the
/// same build always produces the same identity.
pub fn overlay_identity(
    family: &PathFamily,
    role: ConfigRole,
    sdk_rules: &[SdkRuleDescriptor],
) -> Option<OverlayIdentity> {
    use sha2::{Digest, Sha256};

    let field_ids: BTreeMap<&'static str, &'static PathFieldDeclaration> = family
        .selectors
        .iter()
        .filter(|selector| selector.role == role)
        .filter_map(|selector| family.field(selector.field))
        .map(|declaration| (declaration.id, declaration))
        .collect();
    let selectors: Vec<&PathSelectorDeclaration> = family
        .selectors
        .iter()
        .filter(|selector| selector.role == role)
        .collect();
    let rules: Vec<&SdkRuleDescriptor> = sdk_rules
        .iter()
        .filter(|rule| rule.applies_to_role(role))
        .collect();
    let standard: Vec<&StandardSchemaRule> = standard_schema_rules_for(role).collect();
    let collection_rules: Vec<&CollectionRuleDescriptor> = COLLECTION_RULES
        .iter()
        .filter(|rule| rule.role == role)
        .collect();
    let path_rules: Vec<&PathRuleDescriptor> =
        PATH_RULES.iter().filter(|rule| rule.role == role).collect();
    if field_ids.is_empty()
        && rules.is_empty()
        && standard.is_empty()
        && collection_rules.is_empty()
        && path_rules.is_empty()
    {
        return None;
    }

    let mut hasher = Sha256::new();
    let mut input = |part: &str| {
        hasher.update(part.as_bytes());
        hasher.update([0xff]);
    };
    input(OVERLAY_VOCABULARY);
    input(OVERLAY_REVISION);
    input(OVERLAY_SOURCE);
    input(role.name());
    // Whole-collection and path-boundary declarations are part of the overlay
    // identity too: editing a rule must move the cached report.
    let collection_rules: Vec<CollectionRuleDescriptor> = COLLECTION_RULES
        .iter()
        .filter(|rule| rule.role == role)
        .copied()
        .collect();
    input(&super::collection::collection_rules_digest(
        &collection_rules,
    ));
    let path_rule_set: Vec<PathRuleDescriptor> = PATH_RULES
        .iter()
        .filter(|rule| rule.role == role)
        .copied()
        .collect();
    input(&path_rules_digest(&path_rule_set));
    for selector in &selectors {
        input("selector");
        input(selector.role.name());
        input(selector.field);
        for segment in selector.segments {
            match segment {
                PathSegment::Key(key) => {
                    input("key");
                    input(key);
                }
                PathSegment::Any => input("any"),
            }
        }
    }
    for declaration in field_ids.values() {
        input("field");
        input(declaration.id);
        input(declaration.name);
        input(declaration.base.name());
        input(declaration.target.name());
        input(declaration.scheme.unwrap_or("none"));
        input(declaration.candidates.name());
        input(declaration.diagnostic.name());
    }
    for rule in &rules {
        input("sdk-rule");
        input(rule.id);
        input(rule.origin.citation().as_str());
        input(rule.field.context);
        for segment in rule.field.path {
            input(segment);
        }
        match rule.component {
            ComponentGuard::Any => input("any-component"),
            ComponentGuard::Only(component) => input(component.name()),
        }
        input(
            &rule
                .api_levels
                .min
                .map_or("any".to_string(), |level| level.0.to_string()),
        );
        input(
            &rule
                .api_levels
                .max
                .map_or("any".to_string(), |level| level.0.to_string()),
        );
        match rule.allowed {
            SdkAllowedSource::MatrixRow(row) => {
                input("matrix-row");
                input(row);
            }
            SdkAllowedSource::PublishedVersion(row) => {
                input("published-version");
                input(row);
            }
            SdkAllowedSource::MatrixMinimum { row, by } => {
                input("matrix-minimum");
                input(row);
                input(by.context);
                for segment in by.path {
                    input(segment);
                }
            }
            SdkAllowedSource::ConditionalMinimum {
                row,
                by,
                applies_to,
            } => {
                input("conditional-minimum");
                input(row);
                input(by.context);
                for segment in by.path {
                    input(segment);
                }
                input(applies_to.unwrap_or("any"));
            }
            SdkAllowedSource::ResourceType(kind) => {
                input("resource-type");
                input(kind.token());
            }
        }
    }
    for rule in &standard {
        input("standard-schema-rule");
        input(rule.id);
        input(rule.role.name());
        input(rule.origin.citation().as_str());
        input(rule.diagnostic);
        input(rule.schema);
    }

    let component = rules.first().and_then(|first| match first.component {
        ComponentGuard::Only(component)
            if rules.iter().all(|rule| rule.component == first.component) =>
        {
            Some(component)
        }
        _ => None,
    });
    Some(OverlayIdentity {
        vocabulary: OVERLAY_VOCABULARY,
        revision: OVERLAY_REVISION,
        source: OVERLAY_SOURCE,
        role,
        component,
        rules: field_ids.len()
            + rules.len()
            + standard.len()
            + collection_rules.len()
            + path_rules.len(),
        sha256: hasher.finalize().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two documents of the motivating rule: the project's
    /// `hvigor/hvigor-config.json5` and its `oh-package.json5`.
    const HV: &str = "hvigor-config";
    const PKG: &str = "oh-package";
    /// The context the toolchain publishes its own facts in.
    const SDK: &str = MODEL_VERSION_WINDOW_CONTEXT;

    fn text(value: &str) -> FactValue {
        FactValue::Text(value.to_string())
    }

    fn equal_model_version() -> RelationSpec {
        RelationSpec::Equal {
            left: FieldRef::new(HV, &["modelVersion"]),
            right: FieldRef::new(PKG, &["modelVersion"]),
        }
    }

    fn model_version_in_range() -> RelationSpec {
        RelationSpec::VersionInRange {
            value: FieldRef::new(HV, &["modelVersion"]),
            window: FieldRef::new(SDK, &["supportedModelVersion"]),
        }
    }

    fn range_facts(version: &str, window: &str) -> ConfigFacts {
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["modelVersion"], text(version));
        facts.insert(SDK, &["supportedModelVersion"], text(window));
        facts
    }

    fn evaluate_range(version: &str, window: &str) -> RelationOutcome {
        evaluate(
            &model_version_in_range(),
            &range_facts(version, window),
            &RelationLimits::default(),
        )
    }

    #[test]
    fn the_vocabulary_token_round_trips_and_reserved_families_are_recognised() {
        for family in [
            SemanticFamily::Relation,
            SemanticFamily::Sdk,
            SemanticFamily::Path,
            SemanticFamily::Declaration,
            SemanticFamily::Reference,
        ] {
            assert_eq!(SemanticFamily::from_token(family.token()), Some(family));
        }
        assert_eq!(OVERLAY_VOCABULARY, "hapx-config-overlay/1");
        assert!(SemanticFamily::Relation.implemented());
        assert!(SemanticFamily::Sdk.implemented());
        assert_eq!(SemanticFamily::resolve("sdk").unwrap(), SemanticFamily::Sdk);
        for family in [
            SemanticFamily::Path,
            SemanticFamily::Declaration,
            SemanticFamily::Reference,
        ] {
            assert!(!family.implemented(), "{}", family.token());
        }
    }

    #[test]
    fn a_declaration_with_an_unknown_vocabulary_fails_closed() {
        let mut descriptor = OverlayDescriptor::relation("x", equal_model_version());
        descriptor.vocabulary = "hapx-config-overlay/2";
        assert_eq!(
            descriptor.validate(),
            Err(DescriptorError::UnknownVocabulary {
                found: "hapx-config-overlay/2".to_string()
            })
        );
        assert_eq!(
            descriptor.validate().unwrap_err().token(),
            "overlay-unknown-vocabulary"
        );
    }

    #[test]
    fn a_family_token_that_is_not_reserved_is_unknown() {
        assert_eq!(
            SemanticFamily::resolve("nonsense"),
            Err(DescriptorError::UnknownFamily {
                found: "nonsense".to_string()
            })
        );
        assert_eq!(
            SemanticFamily::resolve("relation").unwrap(),
            SemanticFamily::Relation
        );
    }

    #[test]
    fn a_reserved_family_without_an_evaluator_is_refused() {
        for family in [
            SemanticFamily::Path,
            SemanticFamily::Declaration,
            SemanticFamily::Reference,
        ] {
            assert_eq!(
                SemanticFamily::resolve(family.token()),
                Err(DescriptorError::FamilyNotImplemented { family })
            );
        }
    }

    #[test]
    fn an_empty_or_segmented_query_path_is_invalid() {
        let cases = [
            FieldRef::new(HV, &[]),
            FieldRef::new(HV, &[""]),
            FieldRef::new(HV, &["module", ""]),
            FieldRef::new("", &["modelVersion"]),
        ];
        for field in cases {
            let spec = RelationSpec::Equal {
                left: field,
                right: FieldRef::new(PKG, &["modelVersion"]),
            };
            let descriptor = OverlayDescriptor::relation("x", spec);
            assert_eq!(
                descriptor.validate().unwrap_err().token(),
                "overlay-invalid-query-path",
                "{field:?}"
            );
        }
    }

    #[test]
    fn a_relation_of_one_field_with_itself_is_a_self_reference() {
        let same = FieldRef::new(HV, &["modelVersion"]);
        let equal = OverlayDescriptor::relation(
            "x",
            RelationSpec::Equal {
                left: same,
                right: same,
            },
        );
        assert_eq!(
            equal.validate(),
            Err(DescriptorError::SelfReference {
                field: "hvigor-config:modelVersion".to_string()
            })
        );
        let range = OverlayDescriptor::relation(
            "x",
            RelationSpec::VersionInRange {
                value: same,
                window: same,
            },
        );
        assert_eq!(
            range.validate().unwrap_err().token(),
            "overlay-self-reference"
        );
    }

    #[test]
    fn equality_is_satisfied_only_when_both_contexts_hold_the_same_text() {
        let limits = RelationLimits::default();
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["modelVersion"], text("6.0.7"));
        facts.insert(PKG, &["modelVersion"], text("6.0.7"));
        assert_eq!(
            evaluate(&equal_model_version(), &facts, &limits),
            RelationOutcome::Satisfied
        );

        facts.insert(PKG, &["modelVersion"], text("6.0.8"));
        let outcome = evaluate(&equal_model_version(), &facts, &limits);
        assert_eq!(outcome.name(), "violated");
        assert!(
            matches!(&outcome, RelationOutcome::Violated { detail } if detail.contains("6.0.7") && detail.contains("6.0.8")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_provenly_absent_operand_is_a_violation() {
        let limits = RelationLimits::default();
        for absent in [HV, PKG] {
            let mut facts = ConfigFacts::new();
            facts.insert(HV, &["modelVersion"], text("6.0.7"));
            facts.insert(PKG, &["modelVersion"], text("6.0.7"));
            facts.insert(absent, &["modelVersion"], FactValue::Absent);
            let outcome = evaluate(&equal_model_version(), &facts, &limits);
            assert!(
                matches!(&outcome, RelationOutcome::Violated { detail } if detail.contains(absent)),
                "{absent}: {outcome:?}"
            );
        }
    }

    #[test]
    fn a_missing_fact_is_unknown_and_never_a_pass_or_a_violation() {
        let limits = RelationLimits::default();
        // No context at all.
        let outcome = evaluate(&equal_model_version(), &ConfigFacts::new(), &limits);
        assert_eq!(outcome.name(), "unknown");
        // The context is published but the field was never enumerated.
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["somethingElse"], text("6.0.7"));
        facts.insert(PKG, &["modelVersion"], text("6.0.7"));
        let outcome = evaluate(&equal_model_version(), &facts, &limits);
        assert_eq!(outcome.name(), "unknown");
        assert!(
            matches!(&outcome, RelationOutcome::Unknown { reason } if reason.contains("hvigor-config:modelVersion")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_version_inside_the_published_window_is_satisfied() {
        assert_eq!(
            evaluate_range("6.0.7", "5.0.0,7.0.0"),
            RelationOutcome::Satisfied
        );
    }

    #[test]
    fn the_window_bounds_are_inclusive() {
        assert_eq!(
            evaluate_range("5.0.0", "5.0.0,7.0.0"),
            RelationOutcome::Satisfied
        );
        assert_eq!(
            evaluate_range("7.0.0", "5.0.0,7.0.0"),
            RelationOutcome::Satisfied
        );
    }

    #[test]
    fn a_version_below_the_lower_bound_is_a_violation() {
        let outcome = evaluate_range("4.9.9", "5.0.0,7.0.0");
        assert_eq!(outcome.name(), "violated");
    }

    /// The `model-version-supported` inventory rule is expressed by the
    /// relation family as a window on the rule's own `modelVersion` field, with
    /// its own context and diagnostic — not by a generic range test.
    #[test]
    fn the_model_version_window_rule_binds_to_its_own_field() {
        let rule = RELATION_RULES
            .iter()
            .find(|rule| rule.id == "model-version-supported/1")
            .expect("the shipped supported-window declaration");
        assert_eq!(rule.role, ConfigRole::ProjectHvigorConfig);
        assert_eq!(
            rule.spec,
            RelationSpec::VersionInRange {
                value: FieldRef::new(HV, &["modelVersion"]),
                window: FieldRef::new(SDK, &["supportedModelVersion"]),
            }
        );
        let limits = RelationLimits::default();
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["modelVersion"], text("6.0.7"));
        facts.insert(SDK, &["supportedModelVersion"], text("5.0.0,7.0.0"));
        assert_eq!(
            evaluate(&rule.spec, &facts, &limits),
            RelationOutcome::Satisfied
        );

        facts.insert(HV, &["modelVersion"], text("4.9.9"));
        let outcome = evaluate(&rule.spec, &facts, &limits);
        assert!(
            matches!(&outcome, RelationOutcome::Violated { detail } if detail.contains("modelVersion") && detail.contains("4.9.9")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_version_above_the_upper_bound_is_a_violation() {
        let outcome = evaluate_range("7.0.1", "5.0.0,7.0.0");
        assert_eq!(outcome.name(), "violated");
    }

    #[test]
    fn an_open_bound_leaves_that_side_unconstrained() {
        assert_eq!(
            evaluate_range("99.0.0", "5.0.0,"),
            RelationOutcome::Satisfied
        );
        assert_eq!(
            evaluate_range("1.0.0", ",7.0.0"),
            RelationOutcome::Satisfied
        );
        assert_eq!(evaluate_range("0.1.0", "5.0.0,").name(), "violated");
    }

    #[test]
    fn a_window_proven_absent_is_unknown_not_a_violation() {
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["modelVersion"], text("6.0.7"));
        facts.insert(SDK, &["supportedModelVersion"], FactValue::Absent);
        let outcome = evaluate(
            &model_version_in_range(),
            &facts,
            &RelationLimits::default(),
        );
        assert_eq!(outcome.name(), "unknown");
    }

    #[test]
    fn a_version_that_is_not_numeric_is_unknown() {
        let outcome = evaluate_range("six", "5.0.0,7.0.0");
        assert_eq!(outcome.name(), "unknown");
        assert!(
            matches!(&outcome, RelationOutcome::Unknown { reason } if reason.contains("`six`")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_non_ascii_value_is_not_a_version() {
        let outcome = evaluate_range("六.0.7", "5.0.0,7.0.0");
        assert_eq!(outcome.name(), "unknown");
    }

    #[test]
    fn a_malformed_window_fact_is_unknown() {
        for window in ["5.0.0", "5.0.0,7.0.0,8.0.0", "5.0.0,,", "5..0,7.0.0"] {
            let outcome = evaluate_range("6.0.7", window);
            assert_eq!(outcome.name(), "unknown", "{window}");
        }
    }

    #[test]
    fn an_inverted_window_fact_is_unknown() {
        let outcome = evaluate_range("6.0.7", "7.0.0,5.0.0");
        assert_eq!(outcome.name(), "unknown");
    }

    #[test]
    fn trailing_zero_components_compare_equal() {
        assert_eq!(
            Version::parse("6.0").unwrap(),
            Version::parse("6.0.0").unwrap()
        );
        assert!(Version::parse("6.0").unwrap() < Version::parse("6.1").unwrap());
        assert!(Version::parse("6.0.0").unwrap() < Version::parse("6.0.1").unwrap());
        // A window written without the trailing zero still bounds the three-part
        // spelling, which is the whole point of reading them as the same version.
        assert_eq!(
            evaluate_range("6.0.0", "6.0,6.0"),
            RelationOutcome::Satisfied
        );
    }

    #[test]
    fn a_version_over_the_byte_budget_is_unknown() {
        let limits = RelationLimits {
            max_version_bytes: 3,
            ..RelationLimits::default()
        };
        let outcome = evaluate(
            &model_version_in_range(),
            &range_facts("6.0.7", "5.0.0,7.0.0"),
            &limits,
        );
        assert_eq!(outcome.name(), "unknown");
        assert!(
            matches!(&outcome, RelationOutcome::Unknown { reason } if reason.contains("budget")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_declared_path_over_the_segment_budget_is_unknown() {
        let limits = RelationLimits {
            max_path_segments: 2,
            ..RelationLimits::default()
        };
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["a", "b", "c"], text("x"));
        facts.insert(PKG, &["a", "b", "c"], text("x"));
        let spec = RelationSpec::Equal {
            left: FieldRef::new(HV, &["a", "b", "c"]),
            right: FieldRef::new(PKG, &["a", "b", "c"]),
        };
        let outcome = evaluate(&spec, &facts, &limits);
        assert_eq!(outcome.name(), "unknown");
    }

    #[test]
    fn an_undeclared_name_is_never_treated_as_a_reference() {
        let mut facts = ConfigFacts::new();
        // The context holds only lookalikes: `name`, `path`, `mainPath`,
        // `srcEntry`. The declared field is `modelVersion`, so none of them is
        // it — no substring, prefix or suffix match makes a name a reference.
        for name in ["name", "path", "mainPath", "srcEntry"] {
            facts.insert(HV, &[name], text("6.0.7"));
        }
        facts.insert(PKG, &["modelVersion"], text("6.0.7"));
        let outcome = evaluate(&equal_model_version(), &facts, &RelationLimits::default());
        assert_eq!(outcome.name(), "unknown");

        assert!(matches!(
            facts.value(&FieldRef::new(HV, &["main"])),
            FactValue::Unknown(_)
        ));
        assert!(matches!(
            facts.value(&FieldRef::new(HV, &["modelVersion", "name"])),
            FactValue::Unknown(_)
        ));
    }

    #[test]
    fn publishing_a_facts_snapshot_without_a_context_yields_unknown_not_a_stale_answer() {
        let limits = RelationLimits::default();
        let mut before = ConfigFacts::new();
        before.insert(HV, &["modelVersion"], text("6.0.7"));
        before.insert(PKG, &["modelVersion"], text("6.0.7"));
        assert_eq!(
            evaluate(&equal_model_version(), &before, &limits),
            RelationOutcome::Satisfied
        );

        // A reload publishes a snapshot with no `oh-package` context: the answer
        // is unknown, never the satisfied answer the removed fact produced.
        let mut after = ConfigFacts::new();
        after.insert(HV, &["modelVersion"], text("6.0.7"));
        assert_eq!(
            evaluate(&equal_model_version(), &after, &limits).name(),
            "unknown"
        );
    }

    #[test]
    fn a_valid_declaration_evaluates_through_its_own_validation() {
        let limits = RelationLimits::default();
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["modelVersion"], text("6.0.7"));
        facts.insert(PKG, &["modelVersion"], text("6.0.7"));
        let descriptor =
            OverlayDescriptor::relation("hvigor-model-version-equal/1", equal_model_version());
        assert_eq!(descriptor.family(), SemanticFamily::Relation);
        assert_eq!(descriptor.validate(), Ok(()));
        assert_eq!(
            evaluate_descriptor(&descriptor, &facts, &limits),
            Ok(RelationOutcome::Satisfied)
        );

        // The same entry point refuses a malformed declaration instead of
        // answering it.
        let mut malformed = descriptor;
        malformed.vocabulary = "hapx-config-overlay/0";
        assert!(evaluate_descriptor(&malformed, &facts, &limits).is_err());
    }

    #[test]
    fn the_typed_sdk_fact_interface_is_usable() {
        struct FixtureSdk;

        impl SdkFactSource for FixtureSdk {
            fn component(&self, context: &str) -> Option<SdkComponent> {
                (context == HV).then_some(SdkComponent::Hms)
            }

            fn api_level(&self, context: &str) -> Option<SdkApiLevel> {
                (context == HV).then_some(SdkApiLevel(12))
            }
        }

        let source = FixtureSdk;
        assert_eq!(source.component(HV), Some(SdkComponent::Hms));
        assert_eq!(source.component(PKG), None);
        assert_eq!(source.api_level(HV), Some(SdkApiLevel(12)));
        assert_eq!(source.api_level(PKG), None);
        assert!(SdkApiLevel(9) < SdkApiLevel(12));
        // The defaults are the honest ones: a source that records no matrix and
        // no citation answers `None`, never a guessed set.
        assert!(source.matrix(HV, "modulecheck.deviceTypes").is_none());
        assert!(source.provenance(HV).is_none());
    }

    // ------------------------------------------------------------- SDK family

    /// A cited vendor module-check schema, as the adapter records it.
    const SDK_SCHEMA_FILE: &str = "sdk/default/hms/toolchains/modulecheck/module.json";
    const SDK_SCHEMA_SHA: &str = "85ac44d502cf190f8e9999c56c1df98f09e8b2e77df8ecac5a5ca0e63281cfce";
    const VENDOR_VALIDATOR: &str = "hvigor-ohos-plugin/src/utils/validate/validate-util.js";
    const VENDOR_VALIDATOR_SHA: &str =
        "0000000000000000000000000000000000000000000000000000000000000001";

    fn fact_provenance() -> SdkFactProvenance {
        SdkFactProvenance {
            file: SDK_SCHEMA_FILE.to_string(),
            method: "ModuleCheckSchemaFileProvider.getSchemaInModuleCheck".to_string(),
            version: "26.0.0.851".to_string(),
            sha256: SDK_SCHEMA_SHA.to_string(),
        }
    }

    fn vendor_origin() -> RuleOrigin {
        RuleOrigin::Vendor {
            file: VENDOR_VALIDATOR,
            method: "validate-util.hosApiMatrixCheck",
            version: "26.0.0.851",
            sha256: VENDOR_VALIDATOR_SHA,
        }
    }

    /// The motivating declaration: an HMS-only, API-9-and-above manifest rule
    /// whose allowed values are the `modulecheck.deviceTypes` matrix row.
    fn device_type_rule() -> SdkRuleDescriptor {
        SdkRuleDescriptor {
            id: "module-device-type-hms/1",
            vocabulary: OVERLAY_VOCABULARY,
            role: ConfigRole::ModuleManifest,
            component: ComponentGuard::Only(SdkComponent::Hms),
            api_levels: ApiLevelWindow::at_least(SdkApiLevel(9)),
            field: FieldRef::new(HV, &["module", "deviceTypes"]),
            allowed: SdkAllowedSource::MatrixRow("modulecheck.deviceTypes"),
            origin: vendor_origin(),
        }
    }

    /// The second declaration: same family, different role/field/row, **no new
    /// evaluator code** — which is what "adding a rule is a declaration and a
    /// data test" means in practice.
    fn package_main_rule() -> SdkRuleDescriptor {
        SdkRuleDescriptor {
            id: "package-main-extension/1",
            vocabulary: OVERLAY_VOCABULARY,
            role: ConfigRole::ModulePackage,
            component: ComponentGuard::Any,
            api_levels: ApiLevelWindow::any(),
            field: FieldRef::new(PKG, &["main"]),
            allowed: SdkAllowedSource::MatrixRow("ohpm.mainExtensions"),
            origin: RuleOrigin::Hapx {
                convention: "hapx accepts only the entry extensions the toolchain documents",
            },
        }
    }

    fn sdk_facts() -> FrozenSdkFacts {
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(12), fact_provenance());
        context.insert_matrix(
            "modulecheck.deviceTypes",
            SdkFactSet::new(["phone", "tablet", "2in1"], fact_provenance()),
        );
        context.insert_matrix(
            "ohpm.mainExtensions",
            SdkFactSet::new(["ets", "ts", "js"], fact_provenance()),
        );
        let mut sdk = FrozenSdkFacts::new();
        sdk.insert(HV, context.clone());
        sdk.insert(PKG, context);
        sdk
    }

    fn sdk_value(value: &str) -> ConfigFacts {
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["module", "deviceTypes"], text(value));
        facts
    }

    fn evaluate_device(value: &str) -> SdkVerdict {
        evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value(value),
            &sdk_facts(),
            &RelationLimits::default(),
        )
        .expect("a valid declaration")
    }

    #[test]
    fn an_sdk_rule_declares_its_role_component_api_level_value_and_origin() {
        let rule = device_type_rule();
        assert_eq!(rule.family(), SemanticFamily::Sdk);
        assert_eq!(rule.validate(), Ok(()));
        assert_eq!(rule.diagnostic_code(), "config-sdk-rule");
        assert_eq!(rule.role, ConfigRole::ModuleManifest);
        assert_eq!(rule.component, ComponentGuard::Only(SdkComponent::Hms));
        assert_eq!(rule.api_levels, ApiLevelWindow::at_least(SdkApiLevel(9)));
        assert_eq!(
            rule.allowed,
            SdkAllowedSource::MatrixRow("modulecheck.deviceTypes")
        );
        assert!(rule.origin.is_vendor());
        assert!(rule.origin.citation().contains(VENDOR_VALIDATOR));
        assert!(rule.origin.citation().contains("26.0.0.851"));
        // A hapx rule never claims a vendor digest.
        assert!(!package_main_rule().origin.is_vendor());
        assert!(
            package_main_rule()
                .origin
                .citation()
                .contains("hapx convention")
        );
    }

    #[test]
    fn a_published_matrix_row_allows_a_listed_value_and_rejects_another() {
        assert_eq!(evaluate_device("phone").outcome, SdkOutcome::Satisfied);
        let verdict = evaluate_device("watch");
        assert_eq!(verdict.outcome.name(), "violated");
        assert!(verdict.outcome.is_violation());
        let message = verdict.outcome.diagnostic_message().expect("a violation");
        assert!(message.contains("`watch`"), "{message}");
        assert!(message.contains("modulecheck.deviceTypes"), "{message}");
        assert!(message.contains("hms"), "{message}");
        assert!(message.contains("12"), "{message}");
        assert_eq!(
            verdict.provenance.expect("cited").citation(),
            fact_provenance().citation()
        );
    }

    #[test]
    fn empty_and_unicode_values_are_proven_non_members_not_unknown() {
        // An empty string is a *value*, and the published row proves it is not
        // allowed: that is a violation, not an incomplete fact.
        assert!(evaluate_device("").outcome.is_violation());
        // A non-ASCII value is compared byte-for-byte like any other text.
        assert!(evaluate_device("手机").outcome.is_violation());
        // A value inside the row is still allowed even with non-ASCII siblings.
        let mut sdk = sdk_facts();
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(12), fact_provenance());
        context.insert_matrix(
            "modulecheck.deviceTypes",
            SdkFactSet::new(["手机", "phone"], fact_provenance()),
        );
        sdk.insert(HV, context);
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("手机"),
            &sdk,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome, SdkOutcome::Satisfied);
    }

    #[test]
    fn a_missing_component_api_level_row_or_field_is_unknown_never_a_pass() {
        // No context at all.
        let empty = FrozenSdkFacts::new();
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &empty,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome.name(), "unknown");
        assert!(!verdict.outcome.is_violation());

        // The component is published but the API level is not.
        let mut no_level = FrozenSdkFacts::new();
        let mut context = SdkContextFacts {
            component: Some(SdkComponent::Hms),
            provenance: Some(fact_provenance()),
            ..SdkContextFacts::default()
        };
        context.insert_matrix(
            "modulecheck.deviceTypes",
            SdkFactSet::new(["phone"], fact_provenance()),
        );
        no_level.insert(HV, context);
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &no_level,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome.name(), "unknown");
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::Unknown { reason } if reason.contains("API level")
        ));

        // Component and API level are known but the row is missing.
        let mut no_row = FrozenSdkFacts::new();
        no_row.insert(
            HV,
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(12), fact_provenance()),
        );
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &no_row,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::Unknown { reason } if reason.contains("matrix row")
        ));

        // The field itself was never enumerated.
        let mut missing_field = ConfigFacts::new();
        missing_field.insert(HV, &["module", "somethingElse"], text("phone"));
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &missing_field,
            &sdk_facts(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome.name(), "unknown");
    }

    #[test]
    fn a_rule_outside_its_component_or_api_window_is_not_applicable() {
        // The project resolved OpenHarmony: the HMS-only rule does not apply,
        // and that is a cited, explicit answer.
        let mut sdk = sdk_facts();
        let mut context = SdkContextFacts::new(
            SdkComponent::OpenHarmony,
            SdkApiLevel(12),
            fact_provenance(),
        );
        context.insert_matrix(
            "modulecheck.deviceTypes",
            SdkFactSet::new(["default"], fact_provenance()),
        );
        sdk.insert(HV, context);
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("watch"),
            &sdk,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome.name(), "not-applicable");
        assert!(!verdict.outcome.is_violation());
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::NotApplicable { detail } if detail.contains("openharmony")
        ));

        // The API level is below the declared minimum.
        let mut low = sdk_facts();
        low.insert(
            HV,
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(8), fact_provenance()),
        );
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &low,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome.name(), "not-applicable");
    }

    #[test]
    fn a_rule_outside_its_declared_role_is_not_applicable() {
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ProjectPackage,
            &sdk_value("phone"),
            &sdk_facts(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::NotApplicable { detail } if detail.contains("module-manifest")
        ));
    }

    #[test]
    fn an_absent_or_unknown_field_is_unknown_not_a_pass() {
        let mut absent = ConfigFacts::new();
        absent.insert(HV, &["module", "deviceTypes"], FactValue::Absent);
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &absent,
            &sdk_facts(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::Unknown { reason } if reason.contains("absent")
        ));

        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &ConfigFacts::new(),
            &sdk_facts(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::Unknown { reason } if reason.contains("not part of the frozen facts")
        ));
    }

    #[test]
    fn an_empty_or_oversized_matrix_row_is_unknown_not_a_violation() {
        let mut sdk = sdk_facts();
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(12), fact_provenance());
        context.insert_matrix(
            "modulecheck.deviceTypes",
            SdkFactSet::new(Vec::<String>::new(), fact_provenance()),
        );
        sdk.insert(HV, context);
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &sdk,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome.name(), "unknown");

        let limits = RelationLimits {
            max_matrix_values: 1,
            ..RelationLimits::default()
        };
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &sdk_facts(),
            &limits,
        )
        .expect("valid");
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::Unknown { reason } if reason.contains("budget")
        ));

        // A value over the byte budget is unknown for the same reason.
        let limits = RelationLimits {
            max_version_bytes: 2,
            ..RelationLimits::default()
        };
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &sdk_facts(),
            &limits,
        )
        .expect("valid");
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::Unknown { reason } if reason.contains("budget")
        ));
    }

    #[test]
    fn a_malformed_sdk_rule_fails_closed_instead_of_evaluating() {
        let cases: Vec<(SdkRuleDescriptor, &str)> = vec![
            (
                SdkRuleDescriptor {
                    id: "",
                    ..device_type_rule()
                },
                "overlay-invalid-sdk-rule",
            ),
            (
                SdkRuleDescriptor {
                    vocabulary: "hapx-config-overlay/0",
                    ..device_type_rule()
                },
                "overlay-unknown-vocabulary",
            ),
            (
                SdkRuleDescriptor {
                    api_levels: ApiLevelWindow::between(SdkApiLevel(12), SdkApiLevel(9)),
                    ..device_type_rule()
                },
                "overlay-invalid-sdk-rule",
            ),
            (
                SdkRuleDescriptor {
                    allowed: SdkAllowedSource::MatrixRow(""),
                    ..device_type_rule()
                },
                "overlay-invalid-sdk-rule",
            ),
            (
                SdkRuleDescriptor {
                    origin: RuleOrigin::Vendor {
                        file: VENDOR_VALIDATOR,
                        method: "m",
                        version: "26.0.0.851",
                        sha256: "not-a-digest",
                    },
                    ..device_type_rule()
                },
                "overlay-invalid-sdk-rule",
            ),
            (
                SdkRuleDescriptor {
                    field: FieldRef::new("", &[]),
                    ..device_type_rule()
                },
                "overlay-invalid-query-path",
            ),
        ];
        for (rule, token) in cases {
            let error = evaluate_sdk(
                &rule,
                ConfigRole::ModuleManifest,
                &sdk_value("phone"),
                &sdk_facts(),
                &RelationLimits::default(),
            )
            .expect_err("a malformed declaration is refused");
            assert_eq!(error.token(), token, "{rule:?}");
        }
    }

    #[test]
    fn adding_a_second_rule_of_the_family_is_a_declaration_and_a_data_test() {
        // The same `evaluate_sdk` evaluates a declaration that shares no field,
        // role, component guard or API window with the first: no evaluator
        // change was needed for it.
        let mut facts = ConfigFacts::new();
        facts.insert(PKG, &["main"], text("ets"));
        let verdict = evaluate_sdk(
            &package_main_rule(),
            ConfigRole::ModulePackage,
            &facts,
            &sdk_facts(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome, SdkOutcome::Satisfied);

        facts.insert(PKG, &["main"], text("json"));
        let verdict = evaluate_sdk(
            &package_main_rule(),
            ConfigRole::ModulePackage,
            &facts,
            &sdk_facts(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(verdict.outcome.is_violation());
    }

    #[test]
    fn the_facts_citation_is_traceable_and_an_incomplete_citation_is_unknown() {
        assert_eq!(
            fact_provenance().citation(),
            "sdk/default/hms/toolchains/modulecheck/module.json::\
             ModuleCheckSchemaFileProvider.getSchemaInModuleCheck @ 26.0.0.851 \
             (sha256 85ac44d502cf190f8e9999c56c1df98f09e8b2e77df8ecac5a5ca0e63281cfce)"
        );
        let incomplete = SdkFactProvenance {
            file: SDK_SCHEMA_FILE.to_string(),
            method: "m".to_string(),
            version: "26.0.0.851".to_string(),
            sha256: "deadbeef".to_string(),
        };
        assert_eq!(
            incomplete.validate().unwrap_err().token(),
            "overlay-incomplete-provenance"
        );
        let mut sdk = sdk_facts();
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(12), fact_provenance());
        context.insert_matrix(
            "modulecheck.deviceTypes",
            SdkFactSet::new(["phone"], incomplete),
        );
        sdk.insert(HV, context);
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &sdk,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(matches!(
            &verdict.outcome,
            SdkOutcome::Unknown { reason } if reason.contains("citation")
        ));
    }

    #[test]
    fn the_verdict_renders_a_hover_and_only_a_violation_is_a_diagnostic() {
        assert!(
            evaluate_device("phone")
                .outcome
                .diagnostic_message()
                .is_none()
        );
        assert!(
            evaluate_device("watch")
                .outcome
                .diagnostic_message()
                .is_some()
        );

        let satisfied = evaluate_device("phone");
        let hover = satisfied.hover_text(&device_type_rule());
        assert!(hover.contains("allowed"), "{hover}");
        assert!(hover.contains(VENDOR_VALIDATOR), "{hover}");
        assert!(hover.contains("ModuleCheckSchemaFileProvider"), "{hover}");

        let violated = evaluate_device("watch");
        let hover = violated.hover_text(&device_type_rule());
        assert!(hover.contains("not allowed"), "{hover}");
        assert!(hover.contains("`watch`"), "{hover}");
    }

    #[test]
    fn a_new_sdk_snapshot_without_the_context_yields_unknown_not_a_stale_answer() {
        let before = evaluate_device("phone");
        assert_eq!(before.outcome, SdkOutcome::Satisfied);
        // A reload reselects the SDK and publishes a snapshot with no `HV`
        // context: the answer is unknown, never the previous satisfied verdict.
        let after = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &sdk_value("phone"),
            &FrozenSdkFacts::new(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(after.outcome.name(), "unknown");
    }

    #[test]
    fn the_sdk_and_relation_families_read_the_same_frozen_facts() {
        // One snapshot, two families: the relation decides equality while the
        // SDK rule decides the matrix membership, and neither re-reads the
        // other's facts.
        let mut facts = ConfigFacts::new();
        facts.insert(HV, &["modelVersion"], text("6.0.7"));
        facts.insert(PKG, &["modelVersion"], text("6.0.7"));
        facts.insert(HV, &["module", "deviceTypes"], text("watch"));
        assert_eq!(
            evaluate(&equal_model_version(), &facts, &RelationLimits::default()),
            RelationOutcome::Satisfied
        );
        let verdict = evaluate_sdk(
            &device_type_rule(),
            ConfigRole::ModuleManifest,
            &facts,
            &sdk_facts(),
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(verdict.outcome.is_violation());
    }

    // ------------------------------------------------------------ identities

    fn vendor_identity() -> super::super::SchemaIdentity {
        use super::super::{ADAPTER, SchemaDialect, SchemaIdentity, SchemaProduct, SchemaSource};
        SchemaIdentity {
            role: ConfigRole::ModuleManifest,
            product: SchemaProduct::HarmonyStage,
            version: "26.0.0.851".to_string(),
            dialect: SchemaDialect::Draft07,
            sha256: [7; 32],
            source: SchemaSource::Toolchain,
            origin: "sdk/default/hms/toolchains/modulecheck/module.json".to_string(),
            adapter: ADAPTER,
            license: "read from your own installation",
            amendment: None,
        }
    }

    #[test]
    fn the_overlay_identity_is_separate_from_the_vendor_identity() {
        let vendor = vendor_identity();
        let overlay = overlay_identity(&PATH_FAMILY, ConfigRole::ModuleManifest, &[])
            .expect("the module manifest has path declarations");
        assert_eq!(overlay.vocabulary, OVERLAY_VOCABULARY);
        assert_eq!(overlay.revision, OVERLAY_REVISION);
        assert_eq!(overlay.source, OVERLAY_SOURCE);
        assert_eq!(overlay.role, ConfigRole::ModuleManifest);
        assert_eq!(overlay.component, None);
        assert!(overlay.rules >= 3, "{}", overlay.rules);
        assert_ne!(
            overlay.sha256_hex(),
            vendor.sha256_hex(),
            "the overlay digest is its own, not the vendor's"
        );

        let composite = CompositeIdentity {
            vendor: vendor.clone(),
            overlay: Some(overlay.clone()),
        };
        assert_eq!(composite.vendor_sha256(), [7; 32]);
        assert_eq!(composite.vendor_token(), vendor.short_token());
        assert_ne!(composite.revision_hex(), vendor.sha256_hex());
        assert!(composite.revision_hex().len() == 64);
        assert!(overlay.short_token().contains(OVERLAY_REVISION));
        assert!(overlay.short_token().contains("hapx"));
    }

    #[test]
    fn an_overlay_identity_exists_only_for_roles_it_declares() {
        // Path declarations cover these three roles.
        for role in [
            ConfigRole::ModuleManifest,
            ConfigRole::ProjectBuildProfile,
            ConfigRole::ModulePackage,
        ] {
            assert!(
                overlay_identity(&PATH_FAMILY, role, &[]).is_some(),
                "{role:?}"
            );
        }
        // No path declaration and no SDK rule claims this role.
        assert!(overlay_identity(&PATH_FAMILY, ConfigRole::AppManifest, &[]).is_none());
        assert!(overlay_identity(&PATH_FAMILY, ConfigRole::Unknown, &[]).is_none());
        // The identity is deterministic: the same build hashes to the same value.
        assert_eq!(
            overlay_identity(&PATH_FAMILY, ConfigRole::ModuleManifest, &[]),
            overlay_identity(&PATH_FAMILY, ConfigRole::ModuleManifest, &[])
        );
    }

    #[test]
    fn the_composite_revision_changes_with_the_overlay_and_keeps_the_vendor_digest() {
        let vendor = vendor_identity();
        let before = overlay_identity(&PATH_FAMILY, ConfigRole::ModuleManifest, &[]).unwrap();

        // A different declared base is a different declaration: the overlay
        // digest and the composite revision move, the vendor digest does not.
        let mut fields = PATH_FIELD_DECLARATIONS.to_vec();
        fields[0].base = PathBase::ConfigDir;
        let changed_family = PathFamily {
            fields: Box::leak(fields.into_boxed_slice()),
            selectors: PATH_SELECTORS,
        };
        let after = overlay_identity(&changed_family, ConfigRole::ModuleManifest, &[]).unwrap();
        assert_ne!(before.sha256_hex(), after.sha256_hex());

        let before_composite = CompositeIdentity {
            vendor: vendor.clone(),
            overlay: Some(before),
        };
        let after_composite = CompositeIdentity {
            vendor: vendor.clone(),
            overlay: Some(after),
        };
        assert_ne!(
            before_composite.revision_hex(),
            after_composite.revision_hex()
        );
        assert_eq!(
            before_composite.vendor_sha256(),
            after_composite.vendor_sha256()
        );
        assert_eq!(
            before_composite.vendor_token(),
            after_composite.vendor_token()
        );

        // Removing the overlay entirely also moves the composite revision; the
        // vendor half still answers its own digest.
        let vendor_only = CompositeIdentity {
            vendor,
            overlay: None,
        };
        assert_ne!(vendor_only.revision_hex(), before_composite.revision_hex());
        assert_eq!(vendor_only.vendor_sha256(), [7; 32]);
    }

    #[test]
    fn the_shipped_sdk_rule_is_a_declaration_that_never_invents_its_matrix() {
        // Four resource-type conventions (the two ability fields moved to the
        // collection family), the vendor matrix rule and the three
        // conditional-minimum rules; every one is a declaration, and none
        // carries the matrix values.
        assert_eq!(SDK_RULES.len(), 9);
        let rule = &SDK_RULES[0];
        assert_eq!(rule.validate(), Ok(()));
        assert_eq!(rule.role, ConfigRole::ProjectBuildProfile);
        assert!(rule.origin.is_vendor());
        assert!(rule.origin.citation().contains(VENDOR_VALIDATE_UTIL));

        // No fact producer has published the matrix row: the shipped rule
        // answers unknown, never a pass and never a violation.
        let facts = {
            let mut facts = ConfigFacts::new();
            facts.insert("build-profile", &["compatibleSdkVersion"], text("12"));
            facts
        };
        let verdict = evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &FrozenSdkFacts::new(),
            &RelationLimits::default(),
        )
        .expect("the shipped declaration is valid");
        assert_eq!(verdict.outcome.name(), "unknown");
        assert!(!verdict.outcome.is_violation());
    }

    /// The `compile-sdk-version-supported` inventory rule is expressed by the
    /// sdk family as membership in the published supported-version row, with
    /// the rule's own field and role — not by a generic deviceTypes test.
    #[test]
    fn the_compile_sdk_membership_rule_binds_to_its_own_field() {
        let rule = SDK_RULES
            .iter()
            .find(|rule| rule.id == "compile-sdk-version-supported/1")
            .expect("the shipped supported-compile declaration");
        assert_eq!(rule.validate(), Ok(()));
        assert_eq!(
            rule.field,
            FieldRef::new("build-profile", &["compileSdkVersion"])
        );
        assert_eq!(
            rule.allowed,
            SdkAllowedSource::PublishedVersion(SUPPORTED_COMPILE_SDK_ROW)
        );
        assert_eq!(
            rule.component,
            ComponentGuard::Only(SdkComponent::Hms),
            "the vendor checks the compile version only on the HarmonyOS branch"
        );

        let mut sdk = FrozenSdkFacts::new();
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(12), fact_provenance());
        context.insert_matrix(
            SUPPORTED_COMPILE_SDK_ROW,
            SdkFactSet::new(["6.0.0"], fact_provenance()),
        );
        sdk.insert("build-profile", context);

        let mut facts = ConfigFacts::new();
        facts.insert("build-profile", &["compileSdkVersion"], text("6.0.0"));
        let verdict = evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &sdk,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert_eq!(verdict.outcome, SdkOutcome::Satisfied);

        facts.insert("build-profile", &["compileSdkVersion"], text("6.0.1"));
        let verdict = evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &sdk,
            &RelationLimits::default(),
        )
        .expect("valid");
        assert!(verdict.outcome.is_violation());
        assert!(
            verdict
                .outcome
                .diagnostic_message()
                .is_some_and(|message| message.contains("compileSdkVersion")),
            "the violation names the rule's own field"
        );
    }

    /// The `hos-api-compatibility-matrix` inventory rule is the shipped
    /// declaration: it checks the project's `compatibleSdkVersion` against the
    /// `hos.api-compatibility` row, with the rule's own field, role and
    /// diagnostic — not by a generic matrix-row test.
    #[test]
    fn the_hos_api_matrix_rule_binds_to_its_own_field() {
        let rule = &SDK_RULES[0];
        assert_eq!(rule.field.context, "build-profile");
        assert_eq!(rule.field.path, &["compatibleSdkVersion"]);
        assert_eq!(rule.role, ConfigRole::ProjectBuildProfile);
        assert_eq!(
            rule.component,
            ComponentGuard::Only(SdkComponent::Hms),
            "the vendor matrix returns pass for a non-HarmonyOS project"
        );
        assert_eq!(
            rule.allowed,
            SdkAllowedSource::MatrixMinimum {
                row: "hos.api-compatibility",
                by: FieldRef::new("build-profile", &["compileSdkVersion"]),
            }
        );

        let mut sdk = FrozenSdkFacts::new();
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(42), fact_provenance());
        context.insert_minimum(
            "hos.api-compatibility",
            SdkMinimumTable::new([(SdkApiLevel(42), SdkApiLevel(41))], fact_provenance()),
        );
        sdk.insert("build-profile", context);

        let mut facts = ConfigFacts::new();
        // The vendor keys that row by `compileSdkVersion`; the rule's own field
        // is the `compatibleSdkVersion` it checks against the row.
        facts.insert("build-profile", &["compileSdkVersion"], text("42"));
        facts.insert("build-profile", &["compatibleSdkVersion"], text("41"));
        let verdict = evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &sdk,
            &RelationLimits::default(),
        )
        .expect("the shipped declaration is valid");
        assert_eq!(verdict.outcome, SdkOutcome::Satisfied);

        facts.insert("build-profile", &["compatibleSdkVersion"], text("40"));
        let verdict = evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &sdk,
            &RelationLimits::default(),
        )
        .expect("the shipped declaration is valid");
        assert!(verdict.outcome.is_violation());
        assert!(
            verdict.outcome.diagnostic_message().is_some_and(|message| {
                message.contains("compatibleSdkVersion")
                    && message.contains("hos.api-compatibility")
                    && message.contains("minimum 41")
            }),
            "{:?}",
            verdict.outcome
        );

        // The row publishes no entry for this compile level. The vendor's own
        // map answers `[true, -1]` there, so the equivalent rule passes; only a
        // missing *row* (no published fact at all) is Unknown.
        facts.insert("build-profile", &["compileSdkVersion"], text("7"));
        let verdict = evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &sdk,
            &RelationLimits::default(),
        )
        .expect("the shipped declaration is valid");
        assert_eq!(verdict.outcome, SdkOutcome::Satisfied);
    }

    #[test]
    fn the_shipped_matrix_rule_is_not_applicable_to_openharmony() {
        let rule = &SDK_RULES[0];
        let mut sdk = FrozenSdkFacts::new();
        let mut context = SdkContextFacts::new(
            SdkComponent::OpenHarmony,
            SdkApiLevel(42),
            fact_provenance(),
        );
        context.insert_minimum(
            "hos.api-compatibility",
            SdkMinimumTable::new([(SdkApiLevel(42), SdkApiLevel(41))], fact_provenance()),
        );
        sdk.insert("build-profile", context);
        let mut facts = ConfigFacts::new();
        facts.insert("build-profile", &["compileSdkVersion"], text("42"));
        facts.insert("build-profile", &["compatibleSdkVersion"], text("40"));
        let verdict = evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &sdk,
            &RelationLimits::default(),
        )
        .expect("the declaration is valid");
        assert!(matches!(verdict.outcome, SdkOutcome::NotApplicable { .. }));
        assert!(!verdict.outcome.is_violation());
    }

    #[test]
    fn the_shipped_sdk_rule_cites_the_surveyed_vendor_bytes() {
        use super::super::inventory;
        let RuleOrigin::Vendor {
            file,
            method,
            version,
            sha256,
        } = SDK_RULES[0].origin
        else {
            panic!("the shipped rule is a vendor rule");
        };
        let surveyed = inventory::surveyed_file(file, version).expect("the file is surveyed");
        assert_eq!(surveyed.sha256, sha256);
        assert_eq!(version, inventory::INVENTORY_IDE_VERSION);
        assert!(method.contains("hosApiMatrixCheck"), "{method}");
    }

    #[test]
    fn a_disagreeing_component_guard_leaves_the_overlay_component_unknown() {
        let only_openharmony = SdkRuleDescriptor {
            component: ComponentGuard::Only(SdkComponent::OpenHarmony),
            ..device_type_rule()
        };
        let identity = overlay_identity(
            &PATH_FAMILY,
            ConfigRole::ModuleManifest,
            &[device_type_rule(), only_openharmony],
        )
        .expect("the module manifest declares path fields and two SDK rules");
        assert_eq!(identity.component, None);
        assert!(identity.rules >= 5);
    }

    #[test]
    fn an_overlay_from_another_revision_is_readable_but_not_applicable() {
        let base = overlay_identity(&PATH_FAMILY, ConfigRole::ModuleManifest, &[])
            .expect("the module manifest declares path fields");
        assert!(base.is_applicable());
        let mut stale = base.clone();
        stale.revision = "hapx-overlay/2";
        assert!(!stale.is_applicable());
        // It is still readable: the identity keeps its own revision and digest.
        assert_eq!(stale.revision, "hapx-overlay/2");
        assert!(!stale.short_token().is_empty());

        let vendor = vendor_identity();
        let current = CompositeIdentity {
            vendor: vendor.clone(),
            overlay: Some(base),
        };
        let stale_composite = CompositeIdentity {
            vendor: vendor.clone(),
            overlay: Some(stale),
        };
        let no_overlay = CompositeIdentity {
            vendor,
            overlay: None,
        };
        assert_ne!(current.revision_hex(), no_overlay.revision_hex());
        assert_eq!(
            stale_composite.revision_hex(),
            no_overlay.revision_hex(),
            "an inapplicable overlay revision must not move the composite revision"
        );
    }

    #[test]
    fn the_composite_revision_folds_the_complete_vendor_identity() {
        use super::super::{SchemaDialect, SchemaProduct, SchemaSource};
        let overlay = overlay_identity(&PATH_FAMILY, ConfigRole::ModuleManifest, &[]);
        let vendor = vendor_identity();
        let plain = CompositeIdentity {
            vendor: vendor.clone(),
            overlay: overlay.clone(),
        };
        let mut variants: Vec<(&str, CompositeIdentity)> = Vec::new();
        let mut push = |label: &'static str, mutate: &dyn Fn(&mut super::super::SchemaIdentity)| {
            let mut changed = vendor.clone();
            mutate(&mut changed);
            variants.push((
                label,
                CompositeIdentity {
                    vendor: changed,
                    overlay: overlay.clone(),
                },
            ));
        };
        push("adapter", &|identity| identity.adapter = "deveco-res/6");
        push("version", &|identity| {
            identity.version = "26.0.0.900".to_string()
        });
        push("source", &|identity| {
            identity.source = SchemaSource::Bundled
        });
        push("origin", &|identity| {
            identity.origin = "sdk/default/hms/toolchains/modulecheck/other.json".to_string()
        });
        push("product", &|identity| {
            identity.product = SchemaProduct::Resource
        });
        push("dialect", &|identity| {
            identity.dialect = SchemaDialect::Draft04
        });
        push("amendment", &|identity| {
            identity.amendment = Some("stage-extension-type-union/1")
        });
        for (label, changed) in &variants {
            assert_ne!(
                plain.revision_hex(),
                changed.revision_hex(),
                "the {label} change must move the composite revision"
            );
            assert_eq!(
                plain.vendor_sha256(),
                changed.vendor_sha256(),
                "the {label} change must not change the vendor digest"
            );
        }
        assert_eq!(plain.vendor_token(), vendor.short_token());
    }

    #[test]
    fn a_selector_change_moves_the_overlay_identity() {
        let before = overlay_identity(&PATH_FAMILY, ConfigRole::ModuleManifest, &[])
            .expect("the module manifest has path declarations");

        // The same field declarations, bound by a selector with a different key
        // path: the digest must move even though no field declaration changed.
        let mut selectors = PATH_SELECTORS.to_vec();
        let entry = selectors
            .iter_mut()
            .find(|selector| selector.field == "module-src-entry")
            .expect("the module srcEntry selector");
        entry.segments = &[
            PathSegment::Key("module"),
            PathSegment::Key("srcEntryRenamed"),
        ];
        let changed = PathFamily {
            fields: PATH_FIELD_DECLARATIONS,
            selectors: Box::leak(selectors.into_boxed_slice()),
        };
        let after = overlay_identity(&changed, ConfigRole::ModuleManifest, &[])
            .expect("the changed selector still binds a declared field");
        assert_ne!(before.sha256_hex(), after.sha256_hex());
        assert_ne!(before.short_token(), after.short_token());
    }

    #[test]
    fn sdk_rules_enter_the_overlay_identity_of_their_own_role() {
        let without = overlay_identity(&PATH_FAMILY, ConfigRole::ModuleManifest, &[]).unwrap();
        let with = overlay_identity(
            &PATH_FAMILY,
            ConfigRole::ModuleManifest,
            &[device_type_rule()],
        )
        .unwrap();
        assert_ne!(without.sha256_hex(), with.sha256_hex());
        assert_eq!(with.rules, without.rules + 1);
        assert_eq!(with.component, Some(SdkComponent::Hms));
        // A rule for another role does not enter this role's identity.
        assert_eq!(
            overlay_identity(
                &PATH_FAMILY,
                ConfigRole::ModuleManifest,
                &[package_main_rule()]
            )
            .unwrap(),
            without
        );
    }

    fn standard_rule(id: &str) -> &'static StandardSchemaRule {
        STANDARD_SCHEMA_RULES
            .iter()
            .find(|rule| rule.id == id)
            .unwrap_or_else(|| panic!("{id} is not a declared standard Schema rule"))
    }

    fn standard_diagnostics(id: &str, text: &str) -> Vec<crate::config_lang::ConfigDiagnostic> {
        use crate::config_lang::{ConfigDialect, ConfigDocument};
        let rule = standard_rule(id);
        let limits = crate::config_lang::ConfigLimits::default();
        let overlays = super::super::compile_standard_overlays(rule.role, &limits)
            .expect("the repository overlay compiles");
        let overlay = overlays
            .iter()
            .find(|overlay| overlay.rule_id == id)
            .unwrap_or_else(|| panic!("{id} did not compile for {:?}", rule.role));
        let document = ConfigDocument::parse(text, ConfigDialect::Json5);
        assert!(document.is_structurally_complete(), "{text}");
        overlay.diagnostics(&document, &limits, &[])
    }

    #[test]
    fn standard_schema_overlays_are_compiled_standard_documents() {
        let limits = crate::config_lang::ConfigLimits::default();
        for rule in STANDARD_SCHEMA_RULES {
            let value: serde_json::Value =
                serde_json::from_str(rule.schema).expect("the overlay is JSON");
            assert!(value.is_object(), "{}: a Schema root object", rule.id);
            assert!(
                rule.origin.is_vendor(),
                "{}: a static vendor rule cites its bytes",
                rule.id
            );
            assert!(!rule.diagnostic.is_empty(), "{}", rule.id);
            let overlays = super::super::compile_standard_overlays(rule.role, &limits)
                .expect("every overlay compiles");
            assert!(
                overlays.iter().any(|overlay| overlay.rule_id == rule.id),
                "{}: the role's compiled overlays name the rule",
                rule.id
            );
        }
        // The role split is deliberate: the SDK rules are project-level, the
        // update rule is a module manifest.
        assert_eq!(
            standard_schema_rules_for(ConfigRole::ProjectBuildProfile).count(),
            4
        );
        assert_eq!(standard_schema_rules_for(ConfigRole::FormConfig).count(), 1);
        assert_eq!(standard_schema_rules_for(ConfigRole::Unknown).count(), 0);
    }

    #[test]
    fn standard_openharmony_compile_sdk_rule_fires_only_for_openharmony() {
        let id = "openharmony-requires-compile-sdk";
        // A HarmonyOS product does not need compileSdkVersion in this branch.
        let harmony = r#"{ app: { products: [ { name: "default", compatibleSdkVersion: "5.0.0(12)", runtimeOS: "HarmonyOS" } ] } }"#;
        assert!(standard_diagnostics(id, harmony).is_empty(), "{harmony}");
        // OpenHarmony without it is a violation.
        let open = r#"{ app: { products: [ { name: "default", compatibleSdkVersion: "5.0.0(12)", runtimeOS: "OpenHarmony" } ] } }"#;
        let diagnostics = standard_diagnostics(id, open);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, "config-standard-schema-rule");
        assert!(
            diagnostics[0].message.contains(id),
            "{}",
            diagnostics[0].message
        );
        assert!(
            diagnostics[0]
                .message
                .contains("OPENHARMONY_WITHOUT_COMPILESDKVERSION"),
            "{}",
            diagnostics[0].message
        );
        assert_eq!(
            diagnostics[0].severity,
            crate::config_lang::DiagnosticSeverity::Error
        );
        // With it, the branch is satisfied.
        let open_with = r#"{ app: { products: [ { name: "default", compileSdkVersion: "5.0.0(12)", compatibleSdkVersion: "5.0.0(12)", runtimeOS: "OpenHarmony" } ] } }"#;
        assert!(standard_diagnostics(id, open_with).is_empty());
        // A document outside the rule's shape is not a violation.
        assert!(standard_diagnostics(id, "{}").is_empty());
    }

    #[test]
    fn standard_compatible_sdk_required_rule_binds_to_the_product() {
        let id = "compatible-sdk-version-required";
        let missing = r#"{ app: { products: [ { name: "default" } ] } }"#;
        let diagnostics = standard_diagnostics(id, missing);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].message.contains("NO_COMPATIBLESDKVERSION"));
        assert!(diagnostics[0].message.contains(id));
        // The value is present (even the wrong type is another rule's job).
        let present =
            r#"{ app: { products: [ { name: "default", compatibleSdkVersion: "5.0.0(12)" } ] } }"#;
        assert!(standard_diagnostics(id, present).is_empty());
        // No products array means no product to require it on.
        assert!(standard_diagnostics(id, r#"{ app: { } }"#).is_empty());
    }

    #[test]
    fn standard_numeric_compatible_also_requires_compile_sdk() {
        let id = "openharmony-requires-compile-sdk-field";
        // A numeric compatibleSdkVersion requires the compile SDK even on HarmonyOS.
        let numeric = r#"{ app: { products: [ { name: "default", compatibleSdkVersion: 12, runtimeOS: "HarmonyOS" } ] } }"#;
        let diagnostics = standard_diagnostics(id, numeric);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0]
                .message
                .contains("NO_COMPILESDKVERSION_IN_OPENHARMONY")
        );
        // A string version on HarmonyOS does not, which is the vendor's exact branch.
        let string = r#"{ app: { products: [ { name: "default", compatibleSdkVersion: "5.0.0(12)", runtimeOS: "HarmonyOS" } ] } }"#;
        assert!(standard_diagnostics(id, string).is_empty());
        // OpenHarmony requires it regardless of the compatible spelling.
        let open = r#"{ app: { products: [ { name: "default", compatibleSdkVersion: "5.0.0(12)", runtimeOS: "OpenHarmony" } ] } }"#;
        assert_eq!(standard_diagnostics(id, open).len(), 1);
        // Adding the field satisfies both trigger branches.
        let fixed = r#"{ app: { products: [ { name: "default", compileSdkVersion: 12, compatibleSdkVersion: 12, runtimeOS: "HarmonyOS" } ] } }"#;
        assert!(standard_diagnostics(id, fixed).is_empty());
    }

    #[test]
    fn standard_compile_sdk_rules_judge_only_the_target_product() {
        // `findTargetProduct` selects the `default` product (no CLI product
        // override exists in hapx); another product must not be judged by a
        // project-level target-product rule.
        let other = r#"{ app: { products: [ { name: "other", runtimeOS: "OpenHarmony" } ] } }"#;
        for id in [
            "openharmony-requires-compile-sdk",
            "openharmony-requires-compile-sdk-field",
            "compatible-sdk-version-required",
        ] {
            assert!(standard_diagnostics(id, other).is_empty(), "{id}: {other}");
        }
        // The default product in the same shape is judged.
        let default = r#"{ app: { products: [ { name: "default", runtimeOS: "OpenHarmony" } ] } }"#;
        assert_eq!(
            standard_diagnostics("openharmony-requires-compile-sdk", default).len(),
            1
        );
        assert_eq!(
            standard_diagnostics("compatible-sdk-version-required", default).len(),
            1
        );
    }

    #[test]
    fn standard_default_product_rule_covers_empty_and_named_products() {
        let id = "default-product-required";
        for text in [
            r#"{ app: { products: [] } }"#,
            r#"{ app: { products: [ { name: "other" } ] } }"#,
        ] {
            let diagnostics = standard_diagnostics(id, text);
            assert_eq!(diagnostics.len(), 1, "{text}: {diagnostics:?}");
            assert!(diagnostics[0].message.contains("NO_DEFAULT_PRODUCT"));
        }
        for text in [
            r#"{ app: { products: [ { name: "default" } ] } }"#,
            r#"{ app: { products: [ { name: "other" }, { name: "default" } ] } }"#,
        ] {
            assert!(standard_diagnostics(id, text).is_empty(), "{text}");
        }
        assert!(standard_diagnostics(id, r#"{ app: { } }"#).is_empty());
    }

    #[test]
    fn standard_update_enabled_rule_covers_both_fields_and_missing() {
        let id = "update-enabled-fields";
        let neither = r#"{ forms: [ { name: "Card", updateEnabled: true } ] }"#;
        let diagnostics = standard_diagnostics(id, neither);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].message.contains(id));
        assert!(diagnostics[0].message.contains(
            "WHEN_UPDATEENABLED_EXISTS_UPDATEDURATION_AND_SCHEDULEUPDATETIME_ARE_NOT_EMPTY"
        ));
        // Either associated field satisfies the branch.
        for text in [
            r#"{ forms: [ { updateEnabled: true, scheduledUpdateTime: "00:00" } ] }"#,
            r#"{ forms: [ { updateEnabled: true, updateDuration: 1 } ] }"#,
            r#"{ forms: [ { updateEnabled: false } ] }"#,
            r#"{ forms: [ { name: "Card" } ] }"#,
        ] {
            assert!(standard_diagnostics(id, text).is_empty(), "{text}");
        }
        // No forms array is outside the rule.
        assert!(standard_diagnostics(id, r#"{ }"#).is_empty());
    }

    #[test]
    fn the_path_rule_digest_moves_with_a_rule() {
        assert_ne!(
            path_rules_digest(PATH_RULES),
            path_rules_digest(&PATH_RULES[..1])
        );
        assert_eq!(path_rules_digest(PATH_RULES).len(), 64);
        assert_ne!(path_rules_digest(PATH_RULES), path_rules_digest(&[]));
    }
}
