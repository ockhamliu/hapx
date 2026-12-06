//! Compiling a JSON Schema document into the small, flat model the evaluator
//! walks.
//!
//! # Scope
//!
//! The adapter only ever hands this module the schemas that were verified
//! against the installed toolchain (six files plus one JAR member today), so the
//! keyword set below is the union of
//! what those documents use plus the keywords a schema author would expect a
//! "JSON Schema" implementation to honour. Anything outside that union is
//! recorded in [`CompiledSchema::degraded`] rather than ignored — including the
//! honest report that a `$ref` could not be resolved.
//!
//! The constraint keywords compiled into the evaluator's model are the
//! object/array/string/number keywords, the boolean combinators, local `$ref`,
//! `dependencies` in both its property-list and schema forms (with the 2019-09
//! spellings `dependentRequired`/`dependentSchemas` accepted as aliases),
//! `contains` with its `minContains`/`maxContains` companions, and
//! `if`/`then`/`else`.
//!
//! # Dialects
//!
//! Draft-04 and draft-07 differ in exactly the places that matter here:
//! `exclusiveMinimum`/`exclusiveMaximum` are booleans in draft-04 and numbers
//! in draft-07, and re-usable definitions live under `definitions` in draft-04
//! and either `definitions` or `$defs` in draft-07. Both spellings are accepted
//! regardless of the declared dialect, because the cost of accepting the wrong
//! one is a missed check, while the cost of rejecting it is a wrong answer.
//!
//! The same policy applies to the keywords a later draft introduced: `contains`
//! (draft-06), `if`/`then`/`else` (draft-07), and
//! `minContains`/`maxContains`/`dependentRequired`/`dependentSchemas`
//! (2019-09) are evaluated whenever they appear, and the divergence from the
//! *declared* dialect is recorded in [`CompiledSchema::degraded`] instead of
//! being silently assumed away. A schema that declares no dialect cannot
//! diverge, so it records nothing.
//!
//! `format` is the one deliberate exception: JSON Schema defines it as an
//! annotation by default, so it is honoured as an annotation and never
//! enforced. The remaining limits are listed in
//! `docs/arkts-lsp-design.md`.
//!
//! # Bounds
//!
//! Compilation is bounded by [`ConfigLimits::max_schema_nodes`] and by a
//! nesting cap derived from [`ConfigLimits::max_ref_depth`]. `$ref` targets are
//! memoized by their pointer, so a recursive schema compiles to a finite graph.
//! Regex patterns are additionally bounded by [`ConfigLimits::max_pattern_bytes`]
//! and [`ConfigLimits::max_regex_size`]. A subschema that could not be built —
//! an unresolvable `$ref`, a value that is not a schema, a nesting overflow —
//! becomes [`SchemaNode::Unknown`], never a silently permissive `true`.

use std::collections::BTreeMap;

use serde_json::Value;

use super::super::model::ConfigLimits;
use super::{SchemaDialect, SchemaIdentity};

/// Identifies one node in a [`CompiledSchema`]'s arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaNodeId(u32);

impl SchemaNodeId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// The JSON types a schema can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SchemaType {
    Null,
    Boolean,
    Object,
    Array,
    Number,
    Integer,
    String,
}

impl SchemaType {
    pub fn from_name(name: &str) -> Option<SchemaType> {
        Some(match name {
            "null" => SchemaType::Null,
            "boolean" => SchemaType::Boolean,
            "object" => SchemaType::Object,
            "array" => SchemaType::Array,
            "number" => SchemaType::Number,
            "integer" => SchemaType::Integer,
            "string" => SchemaType::String,
            _ => return None,
        })
    }

    pub const fn name(self) -> &'static str {
        match self {
            SchemaType::Null => "null",
            SchemaType::Boolean => "boolean",
            SchemaType::Object => "object",
            SchemaType::Array => "array",
            SchemaType::Number => "number",
            SchemaType::Integer => "integer",
            SchemaType::String => "string",
        }
    }
}

/// What a schema says about properties it does not name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdditionalProperties {
    /// Absent: anything is allowed.
    Allowed,
    /// `false`: nothing else is allowed.
    Denied,
    /// A schema every unnamed property's value must match.
    Schema(SchemaNodeId),
}

/// How a schema describes an array's items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Items {
    #[default]
    /// Absent: items are unconstrained.
    Unspecified,
    /// `items: {...}`.
    Single(SchemaNodeId),
    /// `items: [ {...}, ... ]`, with `additionalItems` deciding the tail.
    Tuple {
        prefix: Vec<SchemaNodeId>,
        additional: Option<SchemaNodeId>,
        additional_denied: bool,
    },
}

/// A `dependencies`/`dependentRequired` clause in its property-list form: when
/// `property` is present, every name in `requires` must be present too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyDependency {
    /// The property whose presence triggers the requirement.
    pub property: String,
    /// The properties it makes mandatory, sorted and deduplicated.
    pub requires: Vec<String>,
}

/// `contains` together with its optional `minContains`/`maxContains`
/// companions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contains {
    /// The subschema an item has to satisfy.
    pub schema: SchemaNodeId,
    /// `minContains`, or `None` when the keyword was absent.
    pub min: Option<usize>,
    /// `maxContains`, or `None` when the keyword was absent.
    pub max: Option<usize>,
}

impl Contains {
    /// The number of matching items the schema demands.
    ///
    /// An absent `minContains` means the draft-06/07 default of one match; an
    /// explicit `minContains: 0` (`Some(0)`) is what permits an array with no
    /// match at all.
    pub fn required_matches(&self) -> usize {
        self.min.unwrap_or(1)
    }
}

/// `if`/`then`/`else`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Conditional {
    /// The `if` subschema. It is never reported on its own: it only decides
    /// which branch applies.
    pub condition: SchemaNodeId,
    /// The branch taken when `if` matches.
    pub then: Option<SchemaNodeId>,
    /// The branch taken when `if` definitively fails.
    pub els: Option<SchemaNodeId>,
}

impl Conditional {
    /// Whether the schema declares anything to do with its `if`.
    ///
    /// A bare `if` is a no-op, so this is what tells a caller that an
    /// undecided condition actually costs information.
    pub fn has_branch(&self) -> bool {
        self.then.is_some() || self.els.is_some()
    }
}

/// A numeric bound and whether the bound itself is excluded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bound {
    pub value: f64,
    pub exclusive: bool,
}

/// Which engine evaluates a compiled pattern.
///
/// `Native` is the `regex` crate, used whenever it can compile the source (the
/// overwhelming majority of schema patterns, and the behaviour that predates the
/// ECMAScript engine). `Ecma` is the bounded ECMAScript matcher in
/// [`super::ecma_regex`], reached only when the `regex` crate declines a source —
/// which in practice means a look-around pattern the crate refuses. Routing a
/// pattern to `Ecma` can only ever replace a prior `Unsupported`, never a working
/// `Native` answer, so no already-correct match can regress.
#[derive(Debug, Clone)]
enum Matcher {
    Native(regex::Regex),
    Ecma(super::ecma_regex::EcmaRegex),
}

/// A compiled regular expression, or the source it could not compile from.
#[derive(Debug, Clone)]
pub struct CompiledPattern {
    pub source: String,
    /// `None` when the expression was over budget or did not compile under
    /// either engine; the reason is in [`CompiledSchema::degraded`].
    matcher: Option<Matcher>,
}

impl CompiledPattern {
    /// Whether either engine compiled this pattern into a matcher.
    pub fn is_compiled(&self) -> bool {
        self.matcher.is_some()
    }

    /// Tri-state match against `text`: `Some(true)`/`Some(false)` are definite,
    /// `None` means the pattern is unevaluable (uncompilable, or a bounded
    /// search hit its budget) and the caller must draw no conclusion.
    pub fn is_match(&self, text: &str) -> Option<bool> {
        use super::ecma_regex::Look;
        match &self.matcher {
            None => None,
            Some(Matcher::Native(regex)) => Some(regex.is_match(text)),
            Some(Matcher::Ecma(regex)) => match regex.is_match(text) {
                Look::Matched => Some(true),
                Look::Unmatched => Some(false),
                // A bounded search that hit its cap is inconclusive, never a
                // definite match or violation — the fail-safe the Unknown
                // semantics require.
                Look::Exhausted => None,
            },
        }
    }
}

/// The compiled form of one schema object.
#[derive(Debug, Clone, Default)]
pub struct SchemaObject {
    pub title: Option<String>,
    pub description: Option<String>,
    /// Empty means "any type".
    pub types: Vec<SchemaType>,
    pub properties: BTreeMap<String, SchemaNodeId>,
    pub required: Vec<String>,
    pub additional: Option<AdditionalProperties>,
    pub property_names: Option<SchemaNodeId>,
    pub pattern_properties: Vec<(CompiledPattern, SchemaNodeId)>,
    pub items: Items,
    pub min_properties: Option<usize>,
    pub max_properties: Option<usize>,
    pub min_items: Option<usize>,
    pub max_items: Option<usize>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub minimum: Option<Bound>,
    pub maximum: Option<Bound>,
    pub multiple_of: Option<f64>,
    pub enum_values: Vec<Value>,
    pub const_value: Option<Value>,
    pub pattern: Option<CompiledPattern>,
    pub unique_items: bool,
    pub all_of: Vec<SchemaNodeId>,
    pub any_of: Vec<SchemaNodeId>,
    pub one_of: Vec<SchemaNodeId>,
    pub not: Option<SchemaNodeId>,
    /// `dependencies`/`dependentRequired` in property-list form, sorted by the
    /// triggering property.
    pub property_dependencies: Vec<PropertyDependency>,
    /// `dependencies`/`dependentSchemas` in schema form: when the named
    /// property is present, the value must also satisfy this schema. Sorted by
    /// the triggering property.
    pub schema_dependencies: Vec<(String, SchemaNodeId)>,
    pub contains: Option<Contains>,
    pub conditional: Option<Conditional>,
    pub default: Option<Value>,
    pub examples: Vec<Value>,
    pub deprecated: bool,
}

impl SchemaObject {
    /// Whether the schema constrains a value at all. Used by the evaluator to
    /// avoid reporting a type error for a bare `{}`.
    pub fn is_unconstrained(&self) -> bool {
        self.types.is_empty()
            && self.enum_values.is_empty()
            && self.const_value.is_none()
            && self.pattern.is_none()
            && self.all_of.is_empty()
            && self.any_of.is_empty()
            && self.one_of.is_empty()
            && self.not.is_none()
            && self.property_dependencies.is_empty()
            && self.schema_dependencies.is_empty()
            && self.contains.is_none()
            && self.conditional.is_none()
    }

    /// The schema a named property is declared with, if any.
    pub fn property(&self, name: &str) -> Option<SchemaNodeId> {
        self.properties.get(name).copied()
    }

    /// Whether the schema has a `required` entry for `name`.
    pub fn is_required(&self, name: &str) -> bool {
        self.required.iter().any(|required| required == name)
    }
}

/// One node of the compiled schema graph.
#[derive(Debug, Clone)]
pub enum SchemaNode {
    /// Accepts anything: `true`, or an object with no constraints of its own.
    Any,
    /// Accepts nothing (`false`).
    Deny,
    /// A subschema the compiler could not build: an unresolvable or
    /// non-local `$ref`, a value that is not a schema, or a nesting overflow.
    ///
    /// Nothing is known about it, so evaluation must neither report a violation
    /// nor accept the value: a probe on it is *inconclusive*, which is what
    /// keeps a degraded schema from producing an unreliable diagnostic.
    Unknown,
    /// Accepts what its [`SchemaObject`] says.
    Object(Box<SchemaObject>),
}

impl SchemaNode {
    pub fn object(&self) -> Option<&SchemaObject> {
        match self {
            SchemaNode::Object(object) => Some(object),
            _ => None,
        }
    }
}

/// A compiled schema plus its provenance.
#[derive(Debug, Clone)]
pub struct CompiledSchema {
    identity: SchemaIdentity,
    nodes: Vec<SchemaNode>,
    root: SchemaNodeId,
    degraded: Vec<String>,
}

impl CompiledSchema {
    pub fn identity(&self) -> &SchemaIdentity {
        &self.identity
    }

    pub fn root(&self) -> SchemaNodeId {
        self.root
    }

    pub fn node(&self, id: SchemaNodeId) -> &SchemaNode {
        // The root is always in range, and every id handed out came from this
        // arena, so the fallback is unreachable; returning `Any` rather than
        // panicking keeps a lookup total.
        self.nodes.get(id.index()).unwrap_or(&SchemaNode::Any)
    }

    pub fn object(&self, id: SchemaNodeId) -> Option<&SchemaObject> {
        self.node(id).object()
    }

    /// The properties a node declares, when it is an object schema.
    pub fn properties(&self, id: SchemaNodeId) -> Option<&BTreeMap<String, SchemaNodeId>> {
        self.object(id).map(|object| &object.properties)
    }

    /// Everything the compiler could not honour, in the order discovered.
    pub fn degraded(&self) -> &[String] {
        &self.degraded
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }
}

/// Keywords this compiler understands. Anything else (except an `x-`/`X-`/`_`
/// extension) is reported in `degraded`.
const KNOWN_KEYWORDS: &[&str] = &[
    "$schema",
    "$id",
    "id",
    "$ref",
    "$comment",
    "title",
    "description",
    "default",
    "examples",
    "readOnly",
    "writeOnly",
    "deprecated",
    "type",
    "enum",
    "const",
    "multipleOf",
    "maximum",
    "exclusiveMaximum",
    "minimum",
    "exclusiveMinimum",
    "maxLength",
    "minLength",
    "pattern",
    "additionalItems",
    "items",
    "maxItems",
    "minItems",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "maxProperties",
    "minProperties",
    "required",
    "additionalProperties",
    "definitions",
    "$defs",
    "properties",
    "patternProperties",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "propertyNames",
    "if",
    "then",
    "else",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "format",
    "contentMediaType",
    "contentEncoding",
    "$anchor",
    "$dynamicRef",
    "$recursiveRef",
];

/// Keywords that hold subschema **maps** whose children are compiled only when
/// referenced, so their keys must not be mistaken for unknown keywords.
const SUBSCHEMA_MAPS: &[&str] = &["properties", "patternProperties", "definitions", "$defs"];

fn is_extension_keyword(key: &str) -> bool {
    key.starts_with("x-") || key.starts_with("X-") || key.starts_with('_')
}

/// The draft that introduced `keyword`, as a comparable rank plus its name.
///
/// Only the keywords whose draft matters for the dialect note are listed; every
/// other keyword is either in both drafts this compiler implements or is
/// deliberately dialect-independent.
fn introduced_in(keyword: &str) -> Option<(u8, &'static str)> {
    match keyword {
        "contains" => Some((6, "draft-06")),
        "if" | "then" | "else" => Some((7, "draft-07")),
        "minContains" | "maxContains" | "dependentRequired" | "dependentSchemas" => {
            Some((9, "2019-09"))
        }
        _ => None,
    }
}

/// The rank of a *declared* dialect, or `None` when the schema declared none.
///
/// A schema without a `$schema` cannot diverge from a draft it never named, so
/// it records no dialect note at all.
fn declared_rank(dialect: SchemaDialect) -> Option<(u8, &'static str)> {
    match dialect {
        SchemaDialect::Draft04 => Some((4, "draft-04")),
        SchemaDialect::Draft07 => Some((7, "draft-07")),
        SchemaDialect::Unspecified => None,
    }
}

/// Compile `value` into a [`CompiledSchema`].
///
/// The only failure is a document that is not a JSON object or boolean at the
/// root, or one that exceeds the node budget before its root is built; every
/// other problem is a recorded degradation.
pub fn compile(
    value: &Value,
    identity: SchemaIdentity,
    limits: &ConfigLimits,
) -> Result<CompiledSchema, String> {
    match value {
        Value::Object(_) | Value::Bool(_) => {}
        other => {
            return Err(format!(
                "schema root is {}, not an object or boolean",
                type_name(other)
            ));
        }
    }
    let mut compiler = Compiler {
        root: value,
        limits,
        dialect: identity.dialect,
        nodes: Vec::new(),
        refs: BTreeMap::new(),
        degraded: Vec::new(),
        budget_hit: false,
        max_nesting: limits.max_ref_depth.saturating_mul(8).max(64),
    };
    let root = compiler.compile_value(value, 0);
    if compiler.budget_hit {
        return Err(format!(
            "schema exceeds the {}-node budget",
            limits.max_schema_nodes
        ));
    }
    let mut degraded = compiler.degraded;
    degraded.dedup();
    Ok(CompiledSchema {
        identity,
        nodes: compiler.nodes,
        root,
        degraded,
    })
}

/// Fold `minimum`/`maximum` and their draft-04/draft-07 exclusivity into two
/// [`Bound`]s, order-independently.
fn compile_bounds(map: &serde_json::Map<String, Value>, object: &mut SchemaObject) {
    if let Some(value) = map.get("minimum").and_then(Value::as_f64) {
        object.minimum = Some(Bound {
            value,
            exclusive: false,
        });
    }
    if let Some(value) = map.get("maximum").and_then(Value::as_f64) {
        object.maximum = Some(Bound {
            value,
            exclusive: false,
        });
    }
    for (key, bound) in [
        ("exclusiveMinimum", &mut object.minimum),
        ("exclusiveMaximum", &mut object.maximum),
    ] {
        match map.get(key) {
            // draft-04: the keyword is a flag on the sibling bound.
            Some(Value::Bool(true)) => {
                if let Some(bound) = bound.as_mut() {
                    bound.exclusive = true;
                }
            }
            Some(Value::Bool(false)) | None => {}
            // draft-07: the keyword carries the bound itself.
            Some(other) => {
                if let Some(value) = other.as_f64() {
                    *bound = Some(Bound {
                        value,
                        exclusive: true,
                    });
                }
            }
        }
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Merge one property-list dependency clause into `object`.
///
/// `dependencies` and `dependentRequired` may name the same property; the
/// requirement is the union of what each spelling asks for, not whichever one
/// the map happened to hold last.
fn add_property_dependency(object: &mut SchemaObject, property: &str, requires: Vec<String>) {
    if let Some(existing) = object
        .property_dependencies
        .iter_mut()
        .find(|dependency| dependency.property == property)
    {
        for name in requires {
            if !existing.requires.contains(&name) {
                existing.requires.push(name);
            }
        }
        existing.requires.sort();
        return;
    }
    let mut requires = requires;
    requires.sort();
    requires.dedup();
    object.property_dependencies.push(PropertyDependency {
        property: property.to_string(),
        requires,
    });
}

struct Compiler<'a> {
    root: &'a Value,
    limits: &'a ConfigLimits,
    /// The dialect the document declared, for the notes that distinguish one
    /// draft's semantics from another's.
    dialect: SchemaDialect,
    nodes: Vec<SchemaNode>,
    refs: BTreeMap<String, SchemaNodeId>,
    degraded: Vec<String>,
    budget_hit: bool,
    max_nesting: usize,
}

impl<'a> Compiler<'a> {
    fn allocate(&mut self, node: SchemaNode) -> SchemaNodeId {
        let id = SchemaNodeId(self.nodes.len() as u32);
        self.nodes.push(node);
        id
    }

    fn degrade(&mut self, reason: String) {
        if self.degraded.len() < 64 && !self.degraded.contains(&reason) {
            self.degraded.push(reason);
        }
    }

    /// Record that `keyword` was evaluated although the declared dialect
    /// predates it.
    ///
    /// The keywords are accepted regardless of dialect (see the module header),
    /// so the honest thing is to say which semantics were applied rather than
    /// to imply that the declared draft defined the keyword.
    fn note_foreign_keyword(&mut self, keyword: &str) {
        let Some((declared, declared_name)) = declared_rank(self.dialect) else {
            return;
        };
        let Some((introduced, introduced_name)) = introduced_in(keyword) else {
            return;
        };
        if introduced > declared {
            self.degrade(format!(
                "schema declares {declared_name}; keyword `{keyword}` was added in \
                 {introduced_name} and was evaluated with {introduced_name} semantics"
            ));
        }
    }

    fn compile_value(&mut self, value: &'a Value, depth: usize) -> SchemaNodeId {
        if self.nodes.len() >= self.limits.max_schema_nodes {
            self.budget_hit = true;
            return self.allocate(SchemaNode::Any);
        }
        match value {
            Value::Bool(true) => self.allocate(SchemaNode::Any),
            Value::Bool(false) => self.allocate(SchemaNode::Deny),
            Value::Object(map) => {
                if depth > self.max_nesting {
                    self.degrade(format!(
                        "schema nesting deeper than {} levels was not compiled",
                        self.max_nesting
                    ));
                    return self.allocate(SchemaNode::Unknown);
                }
                if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                    return self.compile_ref(reference, depth);
                }
                let node = self.compile_object(map, depth);
                self.allocate(SchemaNode::Object(Box::new(node)))
            }
            other => {
                self.degrade(format!(
                    "schema position holds {}, not a schema",
                    type_name(other)
                ));
                self.allocate(SchemaNode::Unknown)
            }
        }
    }

    fn compile_ref(&mut self, reference: &str, depth: usize) -> SchemaNodeId {
        let Some(pointer) = reference.strip_prefix('#') else {
            self.degrade(format!("$ref {reference} is not a local reference"));
            return self.allocate(SchemaNode::Unknown);
        };
        if let Some(existing) = self.refs.get(pointer) {
            return *existing;
        }
        let (key, target) = if pointer.is_empty() {
            (String::new(), self.root)
        } else {
            match resolve_pointer(self.root, pointer) {
                Some(target) => (pointer.to_string(), target),
                None => {
                    self.degrade(format!("$ref {reference} does not resolve"));
                    return self.allocate(SchemaNode::Unknown);
                }
            }
        };
        // Memoize before compiling children so a self-referential schema closes
        // the cycle instead of recursing forever.
        let placeholder = self.allocate(SchemaNode::Any);
        self.refs.insert(key, placeholder);
        let compiled = self.compile_value(target, depth + 1);
        let compiled_node = self.nodes[compiled.index()].clone();
        if let Some(slot) = self.nodes.get_mut(placeholder.index()) {
            *slot = compiled_node;
        }
        placeholder
    }

    fn compile_object(
        &mut self,
        map: &'a serde_json::Map<String, Value>,
        depth: usize,
    ) -> SchemaObject {
        let mut object = SchemaObject::default();
        for (key, value) in map {
            if !KNOWN_KEYWORDS.contains(&key.as_str())
                && !is_extension_keyword(key)
                && !SUBSCHEMA_MAPS.contains(&key.as_str())
            {
                self.degrade(format!("schema keyword {key} is not evaluated"));
                continue;
            }
            match key.as_str() {
                "title" => object.title = value.as_str().map(str::to_string),
                "description" => object.description = value.as_str().map(str::to_string),
                "deprecated" => object.deprecated = value.as_bool().unwrap_or(false),
                "default" => object.default = Some(value.clone()),
                "examples" => {
                    if let Some(items) = value.as_array() {
                        object.examples = items.clone();
                    }
                }
                "type" => match value {
                    Value::String(name) => match SchemaType::from_name(name) {
                        Some(ty) => object.types.push(ty),
                        None => self.degrade(format!("unknown type {name}")),
                    },
                    Value::Array(names) => {
                        for name in names {
                            let Some(name) = name.as_str() else { continue };
                            match SchemaType::from_name(name) {
                                Some(ty) => object.types.push(ty),
                                None => self.degrade(format!("unknown type {name}")),
                            }
                        }
                    }
                    _ => {}
                },
                "enum" => {
                    if let Some(items) = value.as_array() {
                        object.enum_values = items.clone();
                    }
                }
                "const" => object.const_value = Some(value.clone()),
                "multipleOf" => object.multiple_of = value.as_f64(),
                // Bounds are handled after the loop: `serde_json` walks a map
                // alphabetically, so `exclusiveMinimum` arrives *before*
                // `minimum`, and the draft-04 boolean form has to see it.
                "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => {}
                "minLength" => object.min_length = value.as_u64().map(|value| value as usize),
                "maxLength" => object.max_length = value.as_u64().map(|value| value as usize),
                "minItems" => object.min_items = value.as_u64().map(|value| value as usize),
                "maxItems" => object.max_items = value.as_u64().map(|value| value as usize),
                "minProperties" => {
                    object.min_properties = value.as_u64().map(|value| value as usize)
                }
                "maxProperties" => {
                    object.max_properties = value.as_u64().map(|value| value as usize)
                }
                "uniqueItems" => object.unique_items = value.as_bool().unwrap_or(false),
                "pattern" => {
                    object.pattern = value.as_str().map(|source| self.compile_pattern(source));
                }
                "required" => {
                    if let Some(items) = value.as_array() {
                        object.required = items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect();
                    }
                }
                "properties" => {
                    if let Some(properties) = value.as_object() {
                        for (name, subschema) in properties {
                            let id = self.compile_value(subschema, depth + 1);
                            object.properties.insert(name.clone(), id);
                        }
                    }
                }
                "patternProperties" => {
                    if let Some(properties) = value.as_object() {
                        for (source, subschema) in properties {
                            let pattern = self.compile_pattern(source);
                            let id = self.compile_value(subschema, depth + 1);
                            object.pattern_properties.push((pattern, id));
                        }
                    }
                }
                "additionalProperties" => match value {
                    Value::Bool(true) => object.additional = Some(AdditionalProperties::Allowed),
                    Value::Bool(false) => object.additional = Some(AdditionalProperties::Denied),
                    other => {
                        let id = self.compile_value(other, depth + 1);
                        object.additional = Some(AdditionalProperties::Schema(id));
                    }
                },
                "propertyNames" => {
                    object.property_names = Some(self.compile_value(value, depth + 1));
                }
                // Handled after the loop: `additionalItems` must be read
                // *after* `items`, and the `contains`/`minContains`/
                // `maxContains` and `if`/`then`/`else` families have to be read
                // together rather than in `serde_json`'s alphabetical map
                // order.
                "items" | "additionalItems" | "contains" | "minContains" | "maxContains" | "if"
                | "then" | "else" => {}
                // Handled after the loop: a property may be described by both
                // `dependencies` and `dependentRequired`/`dependentSchemas`, and
                // the requirements have to be merged rather than applied in map
                // order.
                "dependencies" | "dependentRequired" | "dependentSchemas" => {}
                "allOf" | "anyOf" | "oneOf" => {
                    let Some(items) = value.as_array() else {
                        continue;
                    };
                    let ids: Vec<SchemaNodeId> = items
                        .iter()
                        .map(|item| self.compile_value(item, depth + 1))
                        .collect();
                    match key.as_str() {
                        "allOf" => object.all_of = ids,
                        "anyOf" => object.any_of = ids,
                        _ => object.one_of = ids,
                    }
                }
                "not" => object.not = Some(self.compile_value(value, depth + 1)),
                // Keywords the verified schemas use as annotations, or
                // that are outside this compiler's scope. The constraint
                // keywords among them are reported so the degradation is
                // visible instead of implying they were enforced.
                "$schema" | "$id" | "id" | "$comment" | "readOnly" | "writeOnly" | "format"
                | "contentMediaType" | "contentEncoding" | "$anchor" | "definitions" | "$defs" => {}
                "$dynamicRef" | "$recursiveRef" => {
                    self.degrade(format!("schema keyword {key} is not evaluated"));
                }
                _ => {}
            }
        }
        self.compile_items(map, &mut object, depth);
        self.compile_dependencies(map, &mut object, depth);
        self.compile_contains(map, &mut object, depth);
        self.compile_conditional(map, &mut object, depth);
        compile_bounds(map, &mut object);
        object
    }

    /// Compile `dependencies` in both its forms, plus the 2019-09 spellings
    /// `dependentRequired` (property list) and `dependentSchemas` (schema).
    ///
    /// All three spellings are merged per triggering property, so a schema that
    /// uses more than one of them gets one clause per property rather than
    /// duplicate diagnostics. A malformed spelling degrades and is skipped on
    /// its own; it never hides the clauses the other spellings declare.
    fn compile_dependencies(
        &mut self,
        map: &'a serde_json::Map<String, Value>,
        object: &mut SchemaObject,
        depth: usize,
    ) {
        if let Some(value) = map.get("dependencies") {
            if let Some(entries) = value.as_object() {
                for (property, entry) in entries {
                    match entry {
                        Value::Array(names) => {
                            let requires = names
                                .iter()
                                .filter_map(|name| name.as_str().map(str::to_string))
                                .collect();
                            add_property_dependency(object, property, requires);
                        }
                        other => {
                            let id = self.compile_value(other, depth + 1);
                            object.schema_dependencies.push((property.clone(), id));
                        }
                    }
                }
            } else {
                self.degrade("`dependencies` is not an object".to_string());
            }
        }
        if let Some(value) = map.get("dependentRequired") {
            self.note_foreign_keyword("dependentRequired");
            if let Some(entries) = value.as_object() {
                for (property, names) in entries {
                    let Some(names) = names.as_array() else {
                        self.degrade(format!(
                            "`dependentRequired` entry `{property}` is not a property list"
                        ));
                        continue;
                    };
                    let requires = names
                        .iter()
                        .filter_map(|name| name.as_str().map(str::to_string))
                        .collect();
                    add_property_dependency(object, property, requires);
                }
            } else {
                self.degrade("`dependentRequired` is not an object".to_string());
            }
        }
        if let Some(value) = map.get("dependentSchemas") {
            self.note_foreign_keyword("dependentSchemas");
            if let Some(entries) = value.as_object() {
                for (property, subschema) in entries {
                    let id = self.compile_value(subschema, depth + 1);
                    object.schema_dependencies.push((property.clone(), id));
                }
            } else {
                self.degrade("`dependentSchemas` is not an object".to_string());
            }
        }
        object
            .property_dependencies
            .sort_by(|left, right| left.property.cmp(&right.property));
        object
            .schema_dependencies
            .sort_by(|left, right| left.0.cmp(&right.0));
    }

    /// Compile `contains` with its `minContains`/`maxContains` companions.
    ///
    /// `minContains` and `maxContains` have no effect without `contains`, so a
    /// schema that declares them alone is compiled to no check at all — which
    /// is exactly what the specification says they mean.
    fn compile_contains(
        &mut self,
        map: &'a serde_json::Map<String, Value>,
        object: &mut SchemaObject,
        depth: usize,
    ) {
        let Some(value) = map.get("contains") else {
            return;
        };
        self.note_foreign_keyword("contains");
        let schema = self.compile_value(value, depth + 1);
        let min = map
            .get("minContains")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        if min.is_some() {
            self.note_foreign_keyword("minContains");
        }
        let max = map
            .get("maxContains")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        if max.is_some() {
            self.note_foreign_keyword("maxContains");
        }
        object.contains = Some(Contains { schema, min, max });
    }

    /// Compile `if`/`then`/`else`.
    ///
    /// `then`/`else` without an `if` have no effect; they are reported rather
    /// than silently dropped, so a schema author can see that the branch they
    /// wrote is not reachable.
    fn compile_conditional(
        &mut self,
        map: &'a serde_json::Map<String, Value>,
        object: &mut SchemaObject,
        depth: usize,
    ) {
        let Some(condition) = map.get("if") else {
            for keyword in ["then", "else"] {
                if map.contains_key(keyword) {
                    self.degrade(format!(
                        "`{keyword}` has no effect without `if` and was not evaluated"
                    ));
                }
            }
            return;
        };
        self.note_foreign_keyword("if");
        let condition = self.compile_value(condition, depth + 1);
        let then = match map.get("then") {
            Some(value) => {
                self.note_foreign_keyword("then");
                Some(self.compile_value(value, depth + 1))
            }
            None => None,
        };
        let els = match map.get("else") {
            Some(value) => {
                self.note_foreign_keyword("else");
                Some(self.compile_value(value, depth + 1))
            }
            None => None,
        };
        object.conditional = Some(Conditional {
            condition,
            then,
            els,
        });
    }

    /// Compile `items` (and its draft-04 `additionalItems` companion).
    fn compile_items(
        &mut self,
        map: &'a serde_json::Map<String, Value>,
        object: &mut SchemaObject,
        depth: usize,
    ) {
        if let Some(value) = map.get("items") {
            object.items = match value {
                Value::Array(prefix) => {
                    let prefix = prefix
                        .iter()
                        .map(|item| self.compile_value(item, depth + 1))
                        .collect();
                    Items::Tuple {
                        prefix,
                        additional: None,
                        additional_denied: false,
                    }
                }
                other => Items::Single(self.compile_value(other, depth + 1)),
            };
        }
        if let Some(value) = map.get("additionalItems")
            && let Items::Tuple {
                additional,
                additional_denied,
                ..
            } = &mut object.items
        {
            match value {
                Value::Bool(true) => {}
                Value::Bool(false) => *additional_denied = true,
                other => *additional = Some(self.compile_value(other, depth + 1)),
            }
        }
    }

    fn compile_pattern(&mut self, source: &str) -> CompiledPattern {
        if source.len() > self.limits.max_pattern_bytes {
            self.degrade(format!(
                "pattern of {} bytes exceeds the {}-byte budget",
                source.len(),
                self.limits.max_pattern_bytes
            ));
            return CompiledPattern {
                source: source.to_string(),
                matcher: None,
            };
        }
        match regex::RegexBuilder::new(source)
            .size_limit(self.limits.max_regex_size)
            .build()
        {
            Ok(regex) => CompiledPattern {
                source: source.to_string(),
                matcher: Some(Matcher::Native(regex)),
            },
            Err(error) => {
                // The `regex` crate has no look-around, so a valid ECMAScript
                // pattern it rejects is not a defect in the pattern. Offer it to
                // the bounded ECMAScript engine; only if *that* also cannot
                // honour a construct does the pattern stay unevaluable.
                if let Ok(ecma) = super::ecma_regex::EcmaRegex::compile(source) {
                    return CompiledPattern {
                        source: source.to_string(),
                        matcher: Some(Matcher::Ecma(ecma)),
                    };
                }
                self.degrade(format!("pattern {source} did not compile: {error}"));
                CompiledPattern {
                    source: source.to_string(),
                    matcher: None,
                }
            }
        }
    }
}

/// Resolve a `#/a/b` JSON pointer, with `~0`/`~1` unescaping and `-` handled as
/// a literal member name (schemas never use it as an array append).
fn resolve_pointer<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    let mut current = root;
    for raw in pointer.split('/').skip(1) {
        let token = raw.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(&token)?,
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// The dialect a compiled schema declares, for logging and identity checks.
pub fn declared_dialect(value: &Value) -> SchemaDialect {
    value
        .get("$schema")
        .and_then(Value::as_str)
        .map(SchemaDialect::from_schema_uri)
        .unwrap_or(SchemaDialect::Unspecified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_lang::ConfigRole;
    use crate::config_lang::schema::{SchemaProduct, SchemaSource};

    fn identity(role: ConfigRole, dialect: SchemaDialect) -> SchemaIdentity {
        SchemaIdentity {
            role,
            product: SchemaProduct::Hvigor,
            version: "test".to_string(),
            dialect,
            sha256: [0; 32],
            source: SchemaSource::Toolchain,
            origin: "test".to_string(),
            adapter: super::super::ADAPTER,
            license: super::super::TOOLCHAIN_LICENSE,
            amendment: None,
        }
    }

    fn compile_with(text: &str, dialect: SchemaDialect) -> CompiledSchema {
        let value: Value = serde_json::from_str(text).expect("valid json");
        compile(
            &value,
            identity(ConfigRole::ProjectBuildProfile, dialect),
            &ConfigLimits::default(),
        )
        .expect("compiles")
    }

    fn compile_str(text: &str) -> CompiledSchema {
        compile_with(text, SchemaDialect::Draft07)
    }

    #[test]
    fn a_root_that_is_not_a_schema_is_refused() {
        let error = compile(
            &Value::String("nope".to_string()),
            identity(ConfigRole::Unknown, SchemaDialect::Draft07),
            &ConfigLimits::default(),
        )
        .expect_err("refused");
        assert!(error.contains("not an object or boolean"), "{error}");
    }

    #[test]
    fn properties_required_and_types_compile() {
        let schema = compile_str(
            r#"{"type":"object","required":["name"],
                 "properties":{"name":{"type":"string"},"size":{"type":"integer"}}}"#,
        );
        let root = schema.object(schema.root()).expect("object");
        assert!(root.is_required("name"));
        assert_eq!(root.properties.len(), 2);
        let size = root.property("size").expect("size");
        assert_eq!(
            schema.object(size).expect("object").types,
            vec![SchemaType::Integer]
        );
    }

    #[test]
    fn a_recursive_local_ref_compiles_to_a_finite_graph() {
        let schema = compile_str(
            r##"{"definitions":{"node":{"type":"object","properties":{"child":{"$ref":"#/definitions/node"}}}},
                 "type":"object","properties":{"root":{"$ref":"#/definitions/node"}}}"##,
        );
        let root = schema.object(schema.root()).expect("object");
        let first = root.property("root").expect("root");
        let child = schema
            .object(first)
            .expect("object")
            .property("child")
            .expect("child");
        assert_eq!(first, child, "the ref closes the cycle at the same node");
    }

    #[test]
    fn an_unresolvable_ref_degrades_instead_of_failing() {
        let schema = compile_str(r##"{"properties":{"a":{"$ref":"#/definitions/missing"}}}"##);
        assert!(
            schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("does not resolve")),
            "{:?}",
            schema.degraded()
        );
    }

    #[test]
    fn an_unknown_keyword_is_reported_and_annotation_keywords_are_not() {
        let schema = compile_str(r#"{"title":"t","description":"d","x-huawei":"ok","weird":1}"#);
        assert_eq!(
            schema
                .degraded()
                .iter()
                .filter(|reason| reason.contains("weird"))
                .count(),
            1
        );
        assert!(
            !schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("title") || reason.contains("x-huawei")),
            "{:?}",
            schema.degraded()
        );
    }

    #[test]
    fn draft04_boolean_exclusive_bounds_fold_into_the_numeric_bound() {
        let schema = compile_str(r#"{"minimum":1,"exclusiveMinimum":true,"maximum":9}"#);
        let root = schema.object(schema.root()).expect("object");
        assert_eq!(
            root.minimum,
            Some(Bound {
                value: 1.0,
                exclusive: true
            })
        );
        assert_eq!(
            root.maximum,
            Some(Bound {
                value: 9.0,
                exclusive: false
            })
        );
    }

    #[test]
    fn an_oversized_pattern_degrades_and_records_the_source() {
        let limits = ConfigLimits {
            max_pattern_bytes: 4,
            ..ConfigLimits::default()
        };
        let value: Value = serde_json::from_str(r#"{"pattern":"^abcdef$"}"#).expect("valid json");
        let schema = compile(
            &value,
            identity(ConfigRole::ProjectBuildProfile, SchemaDialect::Draft07),
            &limits,
        )
        .expect("compiles");
        let root = schema.object(schema.root()).expect("object");
        let pattern = root.pattern.as_ref().expect("pattern recorded");
        assert_eq!(pattern.source, "^abcdef$");
        assert_eq!(pattern.is_match("abcdef"), None);
        assert!(
            schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("exceeds the 4-byte budget"))
        );
    }

    #[test]
    fn dependencies_compile_in_both_forms_and_merge_their_spellings() {
        let schema = compile_str(
            r#"{"dependencies":{"a":["b"],"c":{"required":["d"]}},
                 "dependentRequired":{"a":["e"]},
                 "dependentSchemas":{"f":{"required":["g"]}}}"#,
        );
        let root = schema.object(schema.root()).expect("object");
        assert_eq!(
            root.property_dependencies.len(),
            1,
            "only `a` is a property-list clause; `c` is the schema form"
        );
        let a = root
            .property_dependencies
            .iter()
            .find(|dependency| dependency.property == "a")
            .expect("a");
        assert_eq!(a.requires, ["b", "e"], "one clause per property, merged");
        assert!(
            root.schema_dependencies.iter().any(|(name, _)| name == "c"),
            "{:?}",
            root.schema_dependencies
        );
        assert!(root.schema_dependencies.iter().any(|(name, _)| name == "f"));
    }

    #[test]
    fn a_malformed_dependencies_value_never_hides_the_other_spellings() {
        // `dependencies` is not an object here, so it degrades alone: the
        // `dependentRequired`/`dependentSchemas` clauses on the same object are
        // still compiled, and the failure is recorded rather than silent.
        let schema = compile_str(
            r#"{"dependencies":[],
                 "dependentRequired":{"a":["b"]},
                 "dependentSchemas":{"c":{"required":["d"]}}}"#,
        );
        assert!(
            schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("`dependencies` is not an object")),
            "{:?}",
            schema.degraded()
        );
        let root = schema.object(schema.root()).expect("object");
        assert_eq!(root.property_dependencies.len(), 1);
        assert_eq!(root.property_dependencies[0].property, "a");
        assert_eq!(root.property_dependencies[0].requires, ["b"]);
        assert_eq!(root.schema_dependencies.len(), 1);
        assert_eq!(root.schema_dependencies[0].0, "c");
    }

    #[test]
    fn contains_and_a_conditional_compile_with_their_companions() {
        let schema = compile_str(
            r#"{"contains":{"type":"string"},"minContains":0,"maxContains":2,
                 "if":{"type":"object"},"then":{"required":["a"]},"else":{"required":["b"]}}"#,
        );
        let root = schema.object(schema.root()).expect("object");
        let contains = root.contains.expect("contains");
        assert_eq!(contains.required_matches(), 0);
        assert_eq!(contains.max, Some(2));
        let conditional = root.conditional.expect("conditional");
        assert!(conditional.has_branch());
        assert!(conditional.then.is_some());
        assert!(conditional.els.is_some());
        assert!(
            schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("added in 2019-09")),
            "a draft-07 schema that uses 2019-09 companions says so: {:?}",
            schema.degraded()
        );
    }

    #[test]
    fn an_absent_min_contains_means_one_match_and_a_later_draft_is_reported() {
        let schema = compile_with(r#"{"contains":{"type":"string"}}"#, SchemaDialect::Draft04);
        let root = schema.object(schema.root()).expect("object");
        assert_eq!(root.contains.expect("contains").required_matches(), 1);
        assert!(
            schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("added in draft-06")),
            "{:?}",
            schema.degraded()
        );
    }

    #[test]
    fn a_dependency_in_a_draft04_schema_records_no_dialect_note() {
        // `dependencies` is defined by draft-04 itself, so the note that
        // distinguishes the drafts must not appear for it.
        let schema = compile_with(r#"{"dependencies":{"a":["b"]}}"#, SchemaDialect::Draft04);
        assert!(schema.degraded().is_empty(), "{:?}", schema.degraded());
    }

    #[test]
    fn a_then_without_an_if_is_reported_rather_than_dropped() {
        let schema = compile_str(r#"{"then":{"required":["a"]}}"#);
        assert!(
            schema
                .object(schema.root())
                .expect("object")
                .conditional
                .is_none()
        );
        assert!(
            schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("has no effect without `if`")),
            "{:?}",
            schema.degraded()
        );
    }

    #[test]
    fn format_stays_an_annotation_and_a_degraded_ref_becomes_unknown() {
        let schema = compile_str(
            r#"{"format":"hostname","properties":{"a":{"$ref":"https://example.com/x"}}}"#,
        );
        assert!(
            !schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("format")),
            "format is an annotation, not a degradation: {:?}",
            schema.degraded()
        );
        let a = schema
            .object(schema.root())
            .expect("object")
            .property("a")
            .expect("a");
        assert!(
            matches!(schema.node(a), SchemaNode::Unknown),
            "an unresolvable ref must not become a permissive `true`"
        );
    }

    #[test]
    fn a_dependency_value_that_is_not_a_schema_becomes_unknown() {
        let schema = compile_str(r#"{"dependencies":{"a":7}}"#);
        let root = schema.object(schema.root()).expect("object");
        let (_, dependency) = root.schema_dependencies.first().expect("clause");
        assert!(matches!(schema.node(*dependency), SchemaNode::Unknown));
        assert!(
            schema
                .degraded()
                .iter()
                .any(|reason| reason.contains("not a schema")),
            "{:?}",
            schema.degraded()
        );
    }
}
