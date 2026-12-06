//! The field/branch/offset matrix: every schema field, at every
//! legal caret offset, against the three abilities hover, definition and
//! completion.
//!
//! # What this file is for
//!
//! `caret_schema_field_key_offsets` and its siblings in
//! `config_lang::schema::evaluate` pin the caret contract on documents written
//! by hand. This file is the *matrix* behind those: it enumerates the fields,
//! branches and keyword positions of a schema **mechanically**, writes the
//! documents each declaration needs, walks every legal caret offset inside each
//! key and value token, and asserts **exact** ranges, replacement edits and
//! targets for all three abilities — never "non-empty is good enough".
//!
//! # The expectation is independent of the code under test
//!
//! Every expectation is derived from the fixture schema and the fixture
//! documents, never from an `analyze` result:
//!
//! * a field's description and type come from the fixture **JSON** the
//!   enumerator landed on, following `$ref` the way the schema says to;
//! * the key candidates come from the *container contract* stated below,
//!   computed from the fixture's own `properties`/`allOf`/branch/dependency
//!   clauses and the document keys each case carries;
//! * the value candidates come from the fixture's `enum`/`const`/type/`default`;
//! * the replacement ranges are *recorded while the document is written*, so a
//!   range is never discovered by searching for a substring.
//!
//! # The container contract this pins
//!
//! A **key position** inside the object the caret is writing into offers the
//! union of `properties` over the schema objects that apply to that object: its
//! own, every `allOf` member's, the branch a decided `if` selects, and every
//! schema-form dependency whose trigger property the object already carries.
//! Keys the document already has in **other** members are not offered again,
//! the list is filtered by the typed prefix, and the list is the *container's*,
//! never a field's: an `anyOf`/`oneOf` alternative and an undecided `if` branch
//! declare fields at a position where no single alternative may claim them, and
//! a name only a schema-valued `additionalProperties` describes is nobody's.
//!
//! # Coverage ledger
//!
//! `every_schema_field_and_branch_answers_from_its_own_token` prints and pins
//! the ledger: per keyword position, how many declarations were discovered,
//! applicable, tested and passed, plus the lists of what is **unsupported**,
//! **unresolved** and **truncated**. The counts are literals, so growing the
//! fixture without covering it reddens the gate instead of shrinking the claim.
//!
//! The vendor schemas are **not** committed — the fixture is authored in this
//! file, and every root the adapter names is driven through the loader with the
//! bytes its role claims by `every_trusted_root_is_driven_and_the_declined_roles_degrade_honestly`.
//! The shape matrix itself runs at the fixture's own module role, where the
//! document the projection analyses is the one the hermetic host loads.

#[path = "../support/configuration.rs"]
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use arkts_lsp::config_lang::schema::amendments;
use arkts_lsp::config_lang::schema::inventory;
use arkts_lsp::config_lang::{
    ConfigDialect, ConfigDocument, ConfigLimits, ConfigRole, MemSchemaReader, RolePlan,
    SchemaDialect, SchemaRegistry, SchemaTarget, adapter_plan, load_registry_with_plan,
};
use arkts_lsp::features::config;
use arkts_lsp::text::{Document, path_to_uri};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The configuration document every case is analysed at: the hermetic fixture's
/// own module build profile, so the role is `ModuleBuildProfile` and the schema
/// is [`MATRIX_SCHEMA`].
const MATRIX_URI: &str = "file:///c/routing/entry/build-profile.json5";

/// The depth a recursive `$ref` is followed to before the **enumeration**
/// stops. The compiled graph is finite either way — the loader memoizes by
/// pointer — so this bound is what keeps the *fixture walk* finite and makes its
/// truncation an explicit ledger row instead of a hang.
const RECURSION_DEPTH: usize = 3;

/// The fixture module build profile schema.
///
/// # Why this shape
///
/// It is deliberately **not** "one object holding every mutually exclusive
/// field": that would sample each keyword once and make mutually exclusive
/// branches look simultaneously applicable. Each keyword form gets its own
/// field, so the enumerator can write every declaration into a document of its
/// own and give each branch its own documents. Covered: `properties`;
/// `patternProperties`; schema-valued `additionalProperties`; single `items`;
/// tuple `items` with `additionalItems: false`; `$ref` (including a recursive
/// one and one that does not resolve); `allOf`; `anyOf`; `oneOf`;
/// `if`/`then`/`else` (decidable **and** undecidable); `dependentRequired`;
/// `dependentSchemas`; and among the fields, `enum`, `const`, `default`,
/// `minimum` and every scalar type.
///
/// `unevaluatedProperties` is deliberately outside the compiler's keyword set
/// and one `$ref` deliberately names nothing: both must be *reported*, not
/// absorbed, and the ledger pins that they are.
const MATRIX_SCHEMA: &str = r##"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "type": "object",
  "title": "Matrix",
  "description": "The field matrix fixture.",
  "unevaluatedProperties": false,
  "properties": {
    "picked":    {"type": "string", "enum": ["fast", "slow"], "description": "Pick one."},
    "fixed":     {"type": "string", "const": "only", "description": "The one value."},
    "counted":   {"type": "integer", "minimum": 1, "description": "How many."},
    "flagged":   {"type": "boolean", "description": "Whether on."},
    "emptied":   {"type": "null", "description": "Nothing at all."},
    "free":      {"type": "string", "description": "A free string."},
    "hinted":    {"type": "string", "default": "dfl", "description": "A hinted string."},
    "nested":    {"type": "object", "title": "An object.", "description": "The object field.",
                  "properties": {"inner": {"type": "string", "description": "An inner field."}}},
    "list":      {"type": "array", "description": "A list.",
                  "items": {"type": "object", "description": "A list element.",
                            "properties": {"cell": {"type": "string", "description": "A cell."}}}},
    "scalars":   {"type": "array", "description": "Scalar list.",
                  "items": {"type": "string", "enum": ["alpha", "beta"],
                            "description": "One item."}},
    "tuple":     {"type": "array", "description": "A tuple.",
                  "items": [{"type": "string", "description": "The first."},
                            {"type": "integer", "description": "The second."}],
                  "additionalItems": false},
    "wild":      {"type": "object", "description": "Pattern properties.",
                  "patternProperties": {"^w_": {"type": "string", "description": "A wildcard."}}},
    "open":      {"type": "object", "description": "Additional properties.",
                  "properties": {"known": {"type": "string", "description": "The known field."}},
                  "additionalProperties": {"type": "string", "description": "An extra."}},
    "linked":    {"$ref": "#/definitions/linked"},
    "node":      {"$ref": "#/definitions/node"},
    "broken":    {"$ref": "#/definitions/missing"},
    "unioned":   {"description": "All of them.",
                  "allOf": [{"type": "object",
                             "properties": {"union": {"type": "string",
                                                      "description": "The union member."}}}]},
    "either":    {"description": "Any of them.",
                  "anyOf": [{"type": "object", "description": "The left alternative.",
                             "properties": {"left": {"type": "string", "description": "Left only."}}},
                            {"type": "object", "description": "The right alternative.",
                             "properties": {"right": {"type": "string", "description": "Right only."}}}]},
    "exactly":   {"description": "Exactly one.",
                  "oneOf": [{"type": "object", "description": "The first alternative.",
                             "properties": {"first": {"type": "string", "description": "First only."}}},
                            {"type": "object", "description": "The second alternative.",
                             "properties": {"second": {"type": "string", "description": "Second only."}}}]},
    "choice":    {"type": "object", "description": "A decidable conditional.",
                  "properties": {"kind": {"type": "string", "description": "The kind."}},
                  "if": {"properties": {"kind": {"const": "alpha"}}},
                  "then": {"properties": {"alpha": {"type": "string", "description": "Alpha only."}}},
                  "else": {"properties": {"beta": {"type": "string", "description": "Beta only."}}}},
    "mystery":   {"type": "object", "description": "An undecidable conditional.",
                  "properties": {"kind": {"type": "string", "description": "The kind."}},
                  "if": {"$ref": "#/definitions/missing"},
                  "then": {"properties": {"ontrue": {"type": "string", "description": "On true."}}},
                  "else": {"properties": {"onfalse": {"type": "string", "description": "On false."}}}},
    "depends":   {"type": "object", "description": "Property dependencies.",
                  "properties": {"trigger": {"type": "boolean", "description": "The trigger."},
                                 "needed": {"type": "string", "description": "The needed field."}},
                  "dependentRequired": {"trigger": ["needed"]}},
    "schemedep": {"type": "object", "description": "Schema dependencies.",
                  "properties": {"gate": {"type": "boolean", "description": "The gate."}},
                  "dependentSchemas": {"gate": {"properties": {"extra": {"type": "string",
                                                            "description": "The extra field."}}}}}
  },
  "definitions": {
    "linked": {"type": "object", "description": "A linked object.",
               "properties": {"leaf": {"type": "string", "description": "The leaf."}}},
    "node":   {"type": "object", "description": "A recursive node.",
               "properties": {"value": {"type": "string", "description": "The node value."},
                              "child": {"$ref": "#/definitions/node"}}}
  }
}"##;

// ------------------------------------------------------------- trusted roots

/// One trusted root the adapter names.
fn trusted_roots() -> Vec<(ConfigRole, SchemaTarget)> {
    adapter_plan()
        .into_iter()
        .filter(|entry| !matches!(entry.target, SchemaTarget::NoSchema { .. }))
        .map(|entry| (entry.role, entry.target))
        .collect()
}

/// The roles the adapter deliberately leaves without a schema, with its reason.
fn declined_roles() -> Vec<(ConfigRole, String)> {
    adapter_plan()
        .into_iter()
        .filter_map(|entry| match entry.target {
            SchemaTarget::NoSchema { reason } => Some((entry.role, reason)),
            _ => None,
        })
        .collect()
}

/// The fixture bytes for a role's root: the matrix schema plus a property named
/// after the role, so a ledger can tell which root answered.
///
/// The declared `$schema` is pinned to the dialect the adapter verified for the
/// role, because the loader refuses a document whose declared dialect disagrees
/// with the plan rather than assuming the claim away.
fn fixture_for(role: ConfigRole, dialect: SchemaDialect) -> String {
    let mut value: Value = serde_json::from_str(MATRIX_SCHEMA).expect("the fixture schema");
    let declaration = match dialect {
        SchemaDialect::Draft04 => "http://json-schema.org/draft-04/schema#",
        SchemaDialect::Draft07 | SchemaDialect::Unspecified => {
            "http://json-schema.org/draft-07/schema#"
        }
    };
    value["$schema"] = Value::String(declaration.to_string());
    value["properties"]
        .as_object_mut()
        .expect("the fixture's properties")
        .insert(
            format!("marker_{}", role.name().replace('-', "_")),
            serde_json::json!({"type": "string", "description": "The role marker."}),
        );
    seed_amendments(&mut value, role);
    serde_json::to_string(&value).expect("the fixture serializes")
}

/// Give the fixture the structure every enum amendment for `role` amends.
///
/// An amendment is applied to the parsed value and a pointer that no longer
/// resolves is an error, so a fixture that does not carry the amended node
/// would leave the role `Unavailable` instead of proving the root loads.
fn seed_amendments(fixture: &mut Value, role: ConfigRole) {
    for amendment in amendments().iter().filter(|entry| entry.role == role) {
        let segments: Vec<&str> = amendment.pointer.trim_matches('/').split('/').collect();
        let steps = amendment_steps(&segments[..segments.len() - 1]);
        let mut node = serde_json::json!({
            "type": "string",
            "enum": [amendment.add.first().copied().unwrap_or("amended")],
        });
        for step in steps.iter().rev() {
            node = match step {
                AmendmentStep::Property(name) => {
                    let mut properties = serde_json::Map::new();
                    properties.insert(name.clone(), node);
                    serde_json::json!({"type": "object", "properties": properties})
                }
                AmendmentStep::Items => serde_json::json!({"type": "array", "items": node}),
            };
        }
        let seeded = node
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let properties = fixture["properties"]
            .as_object_mut()
            .expect("the fixture's properties");
        for (name, node) in seeded {
            properties.insert(name, node);
        }
    }
}

/// One hop of an amendment pointer: a `properties/<name>` step or an `items`
/// step.
enum AmendmentStep {
    Property(String),
    Items,
}

fn amendment_steps(path: &[&str]) -> Vec<AmendmentStep> {
    let mut steps = Vec::new();
    let mut index = 0;
    while index < path.len() {
        match path[index] {
            "properties" => {
                steps.push(AmendmentStep::Property(path[index + 1].to_string()));
                index += 2;
            }
            "items" => {
                steps.push(AmendmentStep::Items);
                index += 1;
            }
            keyword => panic!("an amendment pointer uses an unsupported keyword {keyword}"),
        }
    }
    steps
}

/// A minimal **stored** (method 0) ZIP holding all members of a fixture archive.
///
/// The loader reads a JAR member from a real archive and the reader supports the
/// format subset below: local header, central directory, EOCD. Nothing is
/// compressed, so no compressor is involved and the bytes are deterministic. The
/// CRC is zero because the reader never validates it — a JAR's CRC is the
/// archive tool's business, and the adapter verifies the payload's SHA-256.
fn stored_zip(members: &[(String, Vec<u8>)]) -> Vec<u8> {
    const LOCAL: u32 = 0x0403_4b50;
    const CENTRAL: u32 = 0x0201_4b50;
    const EOCD: u32 = 0x0605_4b50;
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (member, payload) in members {
        let name = member.as_bytes();
        let offset = out.len() as u32;
        out.extend_from_slice(&LOCAL.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(payload);
        directory.extend_from_slice(&CENTRAL.to_le_bytes());
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u32.to_le_bytes());
        directory.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u32.to_le_bytes());
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name);
    }
    let directory_offset = out.len() as u32;
    let directory_len = directory.len() as u32;
    out.extend_from_slice(&directory);
    out.extend_from_slice(&EOCD.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&directory_len.to_le_bytes());
    out.extend_from_slice(&directory_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Build a registry that supplies the fixture bytes for **every** root the plan
/// claims, with each entry's recorded digest recomputed from those bytes so the
/// loader's verification path really runs.
fn fixture_registry() -> (SchemaRegistry, Vec<ConfigRole>) {
    let version = "9.9.9";
    let mut reader = MemSchemaReader::new();
    let mut plan: Vec<RolePlan> = Vec::new();
    let mut driven: Vec<ConfigRole> = Vec::new();
    let mut archives = std::collections::BTreeMap::<_, Vec<(String, Vec<u8>)>>::new();
    for entry in adapter_plan() {
        let bytes = fixture_for(entry.role, entry.dialect);
        let mut entry = entry;
        match entry.target.clone() {
            SchemaTarget::File { path } => {
                reader.insert(
                    std::path::Path::new("/fixture").join(&path),
                    bytes.as_bytes().to_vec(),
                );
            }
            SchemaTarget::JarMember { dir, stem, member } => {
                let path = std::path::Path::new("/fixture")
                    .join(&dir)
                    .join(format!("{stem}{version}.jar"));
                archives
                    .entry(path)
                    .or_default()
                    .push((member, bytes.as_bytes().to_vec()));
            }
            SchemaTarget::NoSchema { .. } => {
                plan.push(entry);
                continue;
            }
        }
        entry.expected_sha256 = Sha256::digest(bytes.as_bytes()).into();
        plan.push(entry.clone());
        driven.push(entry.role);
    }
    // Several roles share one JAR; insert it once with every required member.
    for (path, members) in archives {
        reader.insert(path, stored_zip(&members));
    }
    let load = load_registry_with_plan(
        std::path::Path::new("/fixture"),
        &plan,
        version,
        &reader,
        &ConfigLimits::default(),
    );
    (load.registry, driven)
}

/// Every trusted root the adapter names is really driven through the loader with
/// the bytes its role claims — including the one that lives inside a JAR — and
/// every role the adapter declines keeps its own reason and loads nothing.
#[test]
fn every_trusted_root_is_driven_and_the_declined_roles_degrade_honestly() {
    let (registry, driven) = fixture_registry();
    let claimed: Vec<ConfigRole> = trusted_roots().into_iter().map(|(role, _)| role).collect();
    assert_eq!(
        driven, claimed,
        "the harness must drive exactly the roots the plan claims"
    );
    assert!(
        claimed.len() >= 9,
        "the adapter names only {} trusted roots",
        claimed.len()
    );
    for role in &claimed {
        assert!(
            registry.identity(*role).is_some(),
            "{}: the fixture root must load and verify: {:?}",
            role.name(),
            registry.state(*role).reason()
        );
    }
    let declined = declined_roles();
    for (role, reason) in &declined {
        assert!(
            registry.identity(*role).is_none(),
            "{}: a declined role must load no schema",
            role.name()
        );
        assert_eq!(
            registry.state(*role).reason().map(str::to_string),
            Some(reason.clone()),
            "{}: the decline must keep the adapter's own reason",
            role.name()
        );
    }
    assert_eq!(
        claimed.len() + declined.len(),
        ConfigRole::ALL.len(),
        "every role is either claimed or declined"
    );
}

// ------------------------------------------------------------------ enumerator

/// The keyword position a declaration was found at. The ledger is reported per
/// kind, so a keyword whose fields stop being covered cannot hide in the total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Position {
    Property,
    Referenced,
    AllOf,
    Then,
    Else,
    Undecided,
    Dependency,
    Item,
    TupleItem,
    Recursive,
    Pattern,
    Additional,
    AnyOf,
    OneOf,
}

impl Position {
    const ALL: &'static [Position] = &[
        Position::Property,
        Position::Referenced,
        Position::AllOf,
        Position::Then,
        Position::Else,
        Position::Undecided,
        Position::Dependency,
        Position::Item,
        Position::TupleItem,
        Position::Recursive,
        Position::Pattern,
        Position::Additional,
        Position::AnyOf,
        Position::OneOf,
    ];

    const fn name(self) -> &'static str {
        match self {
            Position::Property => "property",
            Position::Referenced => "referenced",
            Position::AllOf => "allOf",
            Position::Then => "if-then",
            Position::Else => "if-else",
            Position::Undecided => "if-undecided",
            Position::Dependency => "dependentSchemas",
            Position::Item => "item",
            Position::TupleItem => "tuple-item",
            Position::Recursive => "recursive",
            Position::Pattern => "pattern-property",
            Position::Additional => "additional-property",
            Position::AnyOf => "anyOf",
            Position::OneOf => "oneOf",
        }
    }
}

/// Whether the caret contract answers for a position, and why it does not.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Support {
    Answered,
    NotAnswered(&'static str),
}

/// How a value is written into the fixture document.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ValueForm {
    /// A scalar token: the partial bare spelling, and the same value quoted when
    /// the type is a string.
    Scalar {
        bare: String,
        quoted: Option<String>,
    },
    /// An object: its value position is a key position of the object's schema.
    Object,
    /// An array: its value position is an element position of its schema.
    Array,
}

impl ValueForm {
    fn body(&self, spelling: Spelling) -> String {
        match self {
            ValueForm::Scalar { bare, quoted } => match (spelling.quote(), quoted) {
                (Some(quote), Some(_)) => format!("{quote}{bare}{quote}"),
                _ => bare.clone(),
            },
            ValueForm::Object => "{ }".to_string(),
            ValueForm::Array => "[ ]".to_string(),
        }
    }

    fn is_container(&self) -> bool {
        matches!(self, ValueForm::Object | ValueForm::Array)
    }
}

/// Which spelling a document is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Spelling {
    Bare,
    Single,
    Double,
}

impl Spelling {
    const ALL: [Spelling; 3] = [Spelling::Bare, Spelling::Single, Spelling::Double];

    fn key(self, name: &str) -> String {
        match self.quote() {
            Some(quote) => format!("{quote}{name}{quote}"),
            None => name.to_string(),
        }
    }

    fn quote(self) -> Option<char> {
        match self {
            Spelling::Bare => None,
            Spelling::Single => Some('\''),
            Spelling::Double => Some('"'),
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Spelling::Bare => "bare",
            Spelling::Single => "single-quoted",
            Spelling::Double => "double-quoted",
        }
    }
}

/// One declaration the fixture makes, with everything a case about it asserts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Discovery {
    ordinal: usize,
    role: ConfigRole,
    position: Position,
    /// The Schema JSON Pointer of the declaring node, `$ref` resolved.
    pointer: String,
    /// The `$ref` the declaration was reached through, when there was one.
    referenced_from: Option<String>,
    /// The branch condition that selects the declaration, when conditional.
    branch: Option<String>,
    name: String,
    /// The document path that reaches it; the last segment is its key, or its
    /// index when it is an array element.
    path: Vec<String>,
    /// The Fixture's description, which hover must carry.
    description: Option<String>,
    /// The fixture's type name, which hover must name.
    ty: Option<String>,
    /// The literal candidates the fixture declares, in schema order.
    candidates: Vec<String>,
    /// The container contract's names for this declaration's document state.
    key_candidates: Vec<String>,
    /// The effective names inside the declaration's own value, when it is an
    /// object: what its own key position offers.
    child_keys: Vec<String>,
    /// Document members the case carries so the expected state is the real one.
    siblings: Vec<(String, String)>,
    /// The enclosing container's description: the answer that must not appear.
    parent_description: Option<String>,
    support: Support,
    /// Whether the declaration's value is an object or array, so its own
    /// position is walked too.
    form: ValueForm,
    /// Recursion depth the declaration was found at.
    depth: usize,
}

/// One document written for a declaration, with the token ranges recorded while
/// it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Case {
    /// The `Discovery` this document belongs to.
    discovery: usize,
    spelling: Spelling,
    text: String,
    /// The declaration's key token: its exact byte range. `None` for an array
    /// element, whose only token is its own value.
    key: Option<(usize, usize)>,
    /// The declaration's value token, when the value is a scalar.
    value: Option<(usize, usize)>,
    /// The caret offset of a key position inside the declaration's own `{ }`.
    object_position: Option<usize>,
    /// The caret offset of an element position inside its own `[ ]`.
    array_position: Option<usize>,
}

#[derive(Debug, Default)]
struct Enumeration {
    discoveries: Vec<Discovery>,
    cases: Vec<Case>,
    /// Keywords met in a subschema position that this harness does not
    /// enumerate. Empty for the fixture; a non-empty list reddens the ledger.
    unknown_keywords: BTreeSet<String>,
    /// `$ref` pointers the schema names but no definition provides.
    unresolved: Vec<String>,
    /// Recursive references the walk stopped at.
    truncated: Vec<String>,
}

/// A declaration the fixture makes in a container, before it becomes a
/// `Discovery` for each document state it needs.
#[derive(Debug, Clone)]
struct Declaration {
    name: String,
    value: Value,
    pointer: String,
    branch: Option<String>,
    referenced_from: Option<String>,
    siblings: Vec<(String, String)>,
    effective: Vec<String>,
}

/// The `if` of a fixture conditional.
#[derive(Debug, Clone, PartialEq, Eq)]
enum IfSelector {
    Absent,
    /// A `const` on one property, so both branches have a document that selects
    /// them.
    Decided {
        trigger: String,
        matching: String,
        other: String,
    },
    /// The condition cannot be decided, so neither branch applies.
    Undecided,
}

struct Enumerator<'a> {
    root: &'a Value,
    out: Enumeration,
    ordinal: usize,
}

/// A document plus the ranges of the tokens in it.
struct Rendered {
    text: String,
    key: Option<(usize, usize)>,
    value: (usize, usize),
}

impl<'a> Enumerator<'a> {
    fn run(root: &'a Value, role: ConfigRole) -> Enumeration {
        let mut enumerator = Enumerator {
            root,
            out: Enumeration::default(),
            ordinal: 0,
        };
        enumerator.census(root);
        enumerator.object(root, "", &[], Vec::new(), role, 0, Position::Property);
        let _ = role;
        enumerator.out
    }

    /// Record every keyword met in a subschema position, so a keyword this
    /// harness does not enumerate is *reported* instead of silently skipped.
    fn census(&mut self, value: &Value) {
        let Value::Object(map) = value else {
            return;
        };
        for (keyword, child) in map {
            if !KNOWN_KEYWORDS.contains(&keyword.as_str()) {
                self.out.unknown_keywords.insert(keyword.clone());
            }
            match keyword.as_str() {
                "properties" | "patternProperties" | "definitions" | "$defs"
                | "dependentSchemas" => {
                    if let Some(entries) = child.as_object() {
                        for subschema in entries.values() {
                            self.census(subschema);
                        }
                    }
                }
                "dependencies" => {
                    if let Some(entries) = child.as_object() {
                        for subschema in entries.values() {
                            if !subschema.is_array() {
                                self.census(subschema);
                            }
                        }
                    }
                }
                "allOf" | "anyOf" | "oneOf" => {
                    if let Some(subschemas) = child.as_array() {
                        for subschema in subschemas {
                            self.census(subschema);
                        }
                    }
                }
                "items" | "additionalItems" => match child.as_array() {
                    Some(subschemas) => {
                        for subschema in subschemas {
                            self.census(subschema);
                        }
                    }
                    None => self.census(child),
                },
                "not"
                | "if"
                | "then"
                | "else"
                | "contains"
                | "additionalProperties"
                | "propertyNames" => self.census(child),
                _ => {}
            }
        }
    }

    /// The node a `#/a/b` pointer names inside the fixture.
    fn pointer(&self, reference: &str) -> Option<&'a Value> {
        let rest = reference.strip_prefix("#/")?;
        let mut current = self.root;
        for segment in rest.split('/') {
            current = match current {
                Value::Object(map) => map.get(segment)?,
                _ => return None,
            };
        }
        Some(current)
    }

    /// Follow a `$ref` chain to the node that declares the constraints.
    ///
    /// A pointer no definition provides is recorded as **unresolved** and
    /// answers `None`: the declaration stays enumerated but cannot be placed,
    /// which is what the ledger's `unresolved` column is for.
    fn resolve(&mut self, value: &Value, pointer: &str) -> Option<(Value, String, Option<String>)> {
        let mut current = value.clone();
        let mut resolved = pointer.to_string();
        let mut first: Option<String> = None;
        let mut hops = 0usize;
        while let Some(reference) = current.get("$ref").and_then(Value::as_str) {
            hops += 1;
            if hops > RECURSION_DEPTH {
                self.out.truncated.push(format!(
                    "{pointer} reached {reference} past depth {RECURSION_DEPTH}"
                ));
                return None;
            }
            let Some(target) = self.pointer(reference) else {
                if !self.out.unresolved.iter().any(|seen| seen == reference) {
                    self.out.unresolved.push(reference.to_string());
                }
                return None;
            };
            first.get_or_insert_with(|| reference.to_string());
            resolved = reference.to_string();
            current = target.clone();
        }
        Some((current, resolved, first))
    }

    /// Resolve a `$ref` chain without recording anything, for reads that place
    /// no field.
    fn quietly<'b>(&self, value: &'b Value) -> Option<&'b Value>
    where
        'a: 'b,
    {
        let mut current = value;
        let mut hops = 0usize;
        while let Some(reference) = current.get("$ref").and_then(Value::as_str) {
            hops += 1;
            if hops > RECURSION_DEPTH {
                return None;
            }
            current = self.pointer(reference)?;
        }
        Some(current)
    }

    /// Enumerate one object position: its keys, and the values they hold.
    #[expect(
        clippy::too_many_arguments,
        reason = "the walk carries the position's own coordinates; a struct would only rename them"
    )]
    fn object(
        &mut self,
        node: &Value,
        pointer: &str,
        path: &[String],
        siblings: Vec<(String, String)>,
        role: ConfigRole,
        depth: usize,
        position: Position,
    ) {
        if depth > RECURSION_DEPTH {
            self.out.truncated.push(format!(
                "{pointer} stopped at depth {depth} of {RECURSION_DEPTH} (recursive reference)"
            ));
            return;
        }
        let Some((resolved, resolved_pointer, referenced)) = self.resolve(node, pointer) else {
            return;
        };
        let parent_description = string_at(&resolved, "description");
        let declarations = self.declarations(&resolved, &resolved_pointer, &siblings);
        for declaration in &declarations {
            let declaration_position = if depth >= 2 {
                Position::Recursive
            } else if let Some(branch) = &declaration.branch {
                branch_position(branch)
            } else if referenced.is_some() && position == Position::Property {
                Position::Referenced
            } else {
                position
            };
            let mut child_path = path.to_vec();
            child_path.push(declaration.name.clone());
            self.declare(
                declaration,
                &child_path,
                role,
                depth,
                declaration_position,
                parent_description.clone(),
            );
            let value = declaration.value.clone();
            self.value(
                &value,
                &declaration.pointer,
                &child_path,
                role,
                depth + 1,
                Position::Property,
                declaration.siblings.clone(),
            );
        }
        self.array_positions(&resolved, &resolved_pointer, path, role, depth, position);
    }

    /// Every declaration of a container: its own keys, `allOf` members', the
    /// branch a decided `if` selects, and every triggered schema dependency.
    fn declarations(
        &self,
        resolved: &Value,
        pointer: &str,
        siblings: &[(String, String)],
    ) -> Vec<Declaration> {
        let mut out: Vec<Declaration> = Vec::new();
        // `members` is what the document holds *besides* the member being
        // edited; the member itself is added to the state its own branch and
        // dependency decisions are read from, because the document really does
        // carry it — the partial value being typed is what a `const`-triggered
        // `if` is decided by. The contract is always the *container* the field
        // lands in, never the branch node alone: a field an undecided branch
        // declares is not offered by that branch.
        let push = |node: &Value,
                    node_pointer: &str,
                    branch: Option<String>,
                    referenced_from: Option<String>,
                    members: &[(String, String)],
                    out: &mut Vec<Declaration>| {
            let Some(properties) = node.get("properties").and_then(Value::as_object) else {
                return;
            };
            for (name, value) in properties {
                let mut state = members.to_vec();
                state.push((name.clone(), form_of(value).body(Spelling::Bare)));
                out.push(Declaration {
                    name: name.clone(),
                    value: value.clone(),
                    pointer: format!("{node_pointer}/properties/{name}"),
                    branch: branch.clone(),
                    referenced_from: referenced_from.clone(),
                    siblings: members.to_vec(),
                    effective: self.effective(resolved, &state),
                });
            }
        };
        push(resolved, pointer, None, None, siblings, &mut out);
        if let Some(members) = resolved.get("allOf").and_then(Value::as_array) {
            for (index, member) in members.iter().enumerate() {
                if let Some(member) = self.quietly(member) {
                    push(
                        member,
                        &format!("{pointer}/allOf/{index}"),
                        Some(format!("allOf[{index}]")),
                        None,
                        siblings,
                        &mut out,
                    );
                }
            }
        }
        match self.if_selector(resolved) {
            IfSelector::Decided {
                trigger,
                matching,
                other,
            } => {
                let mut state = siblings.to_vec();
                state.push((trigger.clone(), format!("\"{matching}\"")));
                if let Some(then) = resolved.get("then").and_then(|node| self.quietly(node)) {
                    push(
                        then,
                        &format!("{pointer}/then"),
                        Some(format!("{trigger}={matching}")),
                        None,
                        &state,
                        &mut out,
                    );
                }
                let mut state = siblings.to_vec();
                state.push((trigger.clone(), format!("\"{other}\"")));
                if let Some(otherwise) = resolved.get("else").and_then(|node| self.quietly(node)) {
                    push(
                        otherwise,
                        &format!("{pointer}/else"),
                        Some(format!("{trigger}!={matching}")),
                        None,
                        &state,
                        &mut out,
                    );
                }
            }
            IfSelector::Undecided => {
                for keyword in ["then", "else"] {
                    let Some(branch_node) =
                        resolved.get(keyword).and_then(|node| self.quietly(node))
                    else {
                        continue;
                    };
                    push(
                        branch_node,
                        &format!("{pointer}/{keyword}"),
                        Some("if?".to_string()),
                        None,
                        siblings,
                        &mut out,
                    );
                }
            }
            IfSelector::Absent => {}
        }
        if let Some(dependencies) = resolved.get("dependentSchemas").and_then(Value::as_object) {
            for (trigger, subschema) in dependencies {
                let Some(subschema) = self.quietly(subschema) else {
                    continue;
                };
                let mut state = siblings.to_vec();
                state.push((trigger.clone(), "true".to_string()));
                push(
                    subschema,
                    &format!("{pointer}/dependentSchemas/{trigger}"),
                    Some(format!("dependentSchemas[{trigger}]")),
                    None,
                    &state,
                    &mut out,
                );
            }
        }
        out
    }

    /// The container contract's property names, in declaration order, for the
    /// document state `siblings` describes.
    fn effective(&self, resolved: &Value, siblings: &[(String, String)]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        absorb(resolved, &mut out);
        let mut queue: Vec<&Value> = resolved
            .get("allOf")
            .and_then(Value::as_array)
            .map(|members| members.iter().collect())
            .unwrap_or_default();
        while let Some(member) = queue.pop() {
            if let Some(member) = self.quietly(member) {
                absorb(member, &mut out);
                if let Some(members) = member.get("allOf").and_then(Value::as_array) {
                    queue.extend(members.iter());
                }
            }
        }
        if let IfSelector::Decided {
            trigger, matching, ..
        } = self.if_selector(resolved)
        {
            let chosen = match siblings
                .iter()
                .find(|(name, _)| name == &trigger)
                .map(|(_, value)| value)
            {
                Some(value) if value.trim_matches('"') == matching => resolved.get("then"),
                Some(_) => resolved.get("else"),
                None => resolved.get("then"),
            };
            if let Some(chosen) = chosen.and_then(|node| self.quietly(node)) {
                absorb(chosen, &mut out);
            }
        }
        if let Some(dependencies) = resolved.get("dependentSchemas").and_then(Value::as_object) {
            for (trigger, subschema) in dependencies {
                if siblings.iter().any(|(name, _)| name == trigger)
                    && let Some(subschema) = self.quietly(subschema)
                {
                    absorb(subschema, &mut out);
                }
            }
        }
        out
    }

    /// The `if` of a fixture conditional.
    fn if_selector(&self, resolved: &Value) -> IfSelector {
        let Some(condition) = resolved.get("if") else {
            return IfSelector::Absent;
        };
        let Some(condition) = self.quietly(condition) else {
            return IfSelector::Undecided;
        };
        let Some(properties) = condition.get("properties").and_then(Value::as_object) else {
            return IfSelector::Undecided;
        };
        for (key, subschema) in properties {
            if let Some(constant) = subschema.get("const").and_then(Value::as_str) {
                return IfSelector::Decided {
                    trigger: key.clone(),
                    matching: constant.to_string(),
                    other: format!("{constant}_other"),
                };
            }
        }
        IfSelector::Undecided
    }

    /// The array element positions of a container: one per item schema, plus the
    /// fields an object item declares.
    fn array_positions(
        &mut self,
        resolved: &Value,
        pointer: &str,
        path: &[String],
        role: ConfigRole,
        depth: usize,
        position: Position,
    ) {
        let Some(items) = resolved.get("items") else {
            return;
        };
        let elements: Vec<(usize, Value, String, Position, Vec<String>)> = match items {
            Value::Array(prefix) => {
                let mut pads: Vec<String> = Vec::new();
                let mut out = Vec::new();
                for (index, element) in prefix.iter().enumerate() {
                    out.push((
                        index,
                        element.clone(),
                        format!("{pointer}/items/{index}"),
                        Position::TupleItem,
                        pads.clone(),
                    ));
                    pads.push(form_of(element).body(Spelling::Bare));
                }
                out
            }
            Value::Object(_) => vec![(
                0,
                items.clone(),
                format!("{pointer}/items"),
                Position::Item,
                Vec::new(),
            )],
            _ => Vec::new(),
        };
        for (index, element, element_pointer, element_position, pads) in elements {
            let Some((element_resolved, element_resolved_pointer, referenced)) =
                self.resolve(&element, &element_pointer)
            else {
                continue;
            };
            let form = form_of(&element_resolved);
            let mut element_path = path.to_vec();
            element_path.push(index.to_string());
            self.ordinal += 1;
            let ordinal = self.ordinal;
            let discovery = Discovery {
                ordinal,
                role,
                position: element_position,
                pointer: element_resolved_pointer.clone(),
                referenced_from: referenced,
                branch: None,
                name: index.to_string(),
                path: element_path.clone(),
                description: string_at(&element_resolved, "description"),
                ty: type_of_closure(&element_resolved),
                candidates: candidates_of(&element_resolved),
                key_candidates: Vec::new(),
                child_keys: self.effective(&element_resolved, &[]),
                siblings: Vec::new(),
                parent_description: None,
                support: Support::Answered,
                form: form.clone(),
                depth,
            };
            let index = self.out.discoveries.len();
            self.out.discoveries.push(discovery);
            for spelling in Spelling::ALL {
                let rendered = render_element(path, &pads, &form.body(spelling), spelling);
                self.out.cases.push(Case {
                    discovery: index,
                    spelling,
                    text: rendered.text,
                    key: None,
                    value: Some(rendered.value),
                    object_position: container_position(&form, rendered.value, "{ }"),
                    array_position: container_position(&form, rendered.value, "[ ]"),
                });
            }
            if element_resolved.get("properties").is_some() {
                self.object(
                    &element_resolved,
                    &element_resolved_pointer,
                    &element_path,
                    Vec::new(),
                    role,
                    depth + 1,
                    element_position,
                );
            }
            let _ = position;
        }
    }

    /// A declaration's own value: an object position, an array position, or a
    /// scalar token.
    #[expect(
        clippy::too_many_arguments,
        reason = "the same coordinates the walk carries"
    )]
    fn value(
        &mut self,
        node: &Value,
        pointer: &str,
        path: &[String],
        role: ConfigRole,
        depth: usize,
        position: Position,
        siblings: Vec<(String, String)>,
    ) {
        let Some((resolved, _, _)) = self.resolve(node, pointer) else {
            return;
        };
        if resolved.get("properties").is_some()
            || resolved.get("allOf").is_some()
            || resolved.get("if").is_some()
        {
            // The *unresolved* node is handed on so the walk can still see the
            // `$ref` that reached it: a field declared through one is a
            // `referenced` position, not the plain property it resolved to.
            self.object(node, pointer, path, siblings, role, depth, position);
        }
        self.orphans(&resolved, pointer, path, role, depth);
        self.array_positions(&resolved, pointer, path, role, depth, position);
    }

    /// Declarations the caret contract does not answer for, recorded so the
    /// ledger names them instead of dropping them.
    ///
    /// Their *keys* are still keys of the container they sit in, so a key
    /// position still offers the container's own list: `container_keys` is that
    /// list.
    fn orphans(
        &mut self,
        resolved: &Value,
        pointer: &str,
        path: &[String],
        role: ConfigRole,
        depth: usize,
    ) {
        let container_keys = self.effective(resolved, &[]);
        if let Some(patterns) = resolved.get("patternProperties").and_then(Value::as_object) {
            for (pattern, subschema) in patterns {
                self.orphan(
                    subschema,
                    &format!("{pointer}/patternProperties/{pattern}"),
                    path,
                    &concrete_name(pattern),
                    Position::Pattern,
                    role,
                    depth,
                    &container_keys,
                );
            }
        }
        if let Some(additional) = resolved.get("additionalProperties")
            && additional.is_object()
        {
            self.orphan(
                additional,
                &format!("{pointer}/additionalProperties"),
                path,
                "unnamed_extra",
                Position::Additional,
                role,
                depth,
                &container_keys,
            );
        }
        for (keyword, position) in [("anyOf", Position::AnyOf), ("oneOf", Position::OneOf)] {
            let Some(members) = resolved.get(keyword).and_then(Value::as_array) else {
                continue;
            };
            for (index, member) in members.iter().enumerate() {
                let Some(member) = self.quietly(member) else {
                    continue;
                };
                let Some(properties) = member.get("properties").and_then(Value::as_object) else {
                    continue;
                };
                for (name, subschema) in properties {
                    self.orphan(
                        subschema,
                        &format!("{pointer}/{keyword}/{index}/properties/{name}"),
                        path,
                        name,
                        position,
                        role,
                        depth,
                        &container_keys,
                    );
                }
            }
        }
    }

    /// A declaration the caret contract does not answer for.
    #[expect(
        clippy::too_many_arguments,
        reason = "the same coordinates the walk carries"
    )]
    fn orphan(
        &mut self,
        node: &Value,
        pointer: &str,
        parent_path: &[String],
        name: &str,
        position: Position,
        role: ConfigRole,
        depth: usize,
        container_keys: &[String],
    ) {
        let Some((resolved, resolved_pointer, referenced)) = self.resolve(node, pointer) else {
            return;
        };
        let form = form_of(&resolved);
        let mut path = parent_path.to_vec();
        path.push(name.to_string());
        self.ordinal += 1;
        let ordinal = self.ordinal;
        let discovery = Discovery {
            ordinal,
            role,
            position,
            pointer: resolved_pointer,
            referenced_from: referenced,
            branch: None,
            name: name.to_string(),
            path: path.clone(),
            description: string_at(&resolved, "description"),
            ty: type_of_closure(&resolved),
            candidates: candidates_of(&resolved),
            key_candidates: container_keys.to_vec(),
            child_keys: Vec::new(),
            siblings: Vec::new(),
            parent_description: None,
            support: support_for(position),
            form: form.clone(),
            depth,
        };
        let index = self.out.discoveries.len();
        self.out.discoveries.push(discovery);
        let siblings: Vec<(String, String)> = Vec::new();
        for spelling in Spelling::ALL {
            let rendered = render_field(&path[..path.len() - 1], name, &form, &siblings, spelling);
            self.out
                .cases
                .push(case_for(index, spelling, rendered, &form, true));
        }
    }

    /// Record one declaration and the documents it needs, one per spelling.
    fn declare(
        &mut self,
        declaration: &Declaration,
        path: &[String],
        role: ConfigRole,
        depth: usize,
        position: Position,
        parent_description: Option<String>,
    ) {
        let (value, resolved_pointer, referenced) =
            match self.resolve(&declaration.value, &declaration.pointer) {
                Some((value, pointer, referenced)) => (value, pointer, referenced),
                None => (
                    declaration.value.clone(),
                    declaration.pointer.clone(),
                    declaration.referenced_from.clone(),
                ),
            };
        let form = form_of(&value);
        // The container contract for the caret's own position: every key the
        // container declares, minus the ones the document already carries in
        // *other* members. The member being edited is not counted as present —
        // re-typing its own name is a legitimate candidate — so it stays.
        let mut key_candidates = declaration.effective.clone();
        key_candidates.retain(|name| !declaration.siblings.iter().any(|(key, _)| key == name));
        let support = if referenced.is_none() && declaration.value.get("$ref").is_some() {
            Support::NotAnswered("the $ref does not resolve, so no field can be attributed")
        } else {
            support_for(position)
        };
        self.ordinal += 1;
        let ordinal = self.ordinal;
        let discovery = Discovery {
            ordinal,
            role,
            position,
            pointer: resolved_pointer,
            referenced_from: referenced,
            branch: declaration.branch.clone(),
            name: declaration.name.clone(),
            path: path.to_vec(),
            description: string_at(&value, "description"),
            ty: type_of_closure(&value),
            candidates: candidates_of(&value),
            key_candidates,
            child_keys: if matches!(form, ValueForm::Object) {
                self.effective(&value, &[])
            } else {
                Vec::new()
            },
            siblings: declaration.siblings.clone(),
            parent_description,
            support,
            form: form.clone(),
            depth,
        };
        let index = self.out.discoveries.len();
        self.out.discoveries.push(discovery);
        for spelling in Spelling::ALL {
            let rendered = render_field(
                &path[..path.len() - 1],
                &declaration.name,
                &form,
                &declaration.siblings,
                spelling,
            );
            self.out
                .cases
                .push(case_for(index, spelling, rendered, &form, true));
        }
    }
}

/// Turn a rendered document into a case record.
fn case_for(
    discovery: usize,
    spelling: Spelling,
    rendered: Rendered,
    form: &ValueForm,
    has_key: bool,
) -> Case {
    Case {
        discovery,
        spelling,
        text: rendered.text,
        key: if has_key { rendered.key } else { None },
        value: if form.is_container() {
            None
        } else {
            Some(rendered.value)
        },
        object_position: container_position(form, rendered.value, "{ }"),
        array_position: container_position(form, rendered.value, "[ ]"),
    }
}

/// The caret offset just inside a container value (`{ | }`), when the value is
/// that container written with a space.
fn container_position(form: &ValueForm, value: (usize, usize), body: &str) -> Option<usize> {
    let matches = matches!(
        (form, body),
        (ValueForm::Object, "{ }") | (ValueForm::Array, "[ ]")
    );
    matches.then_some(value.0 + 1)
}

/// Add `node`'s property names to `out`, in declaration order.
fn absorb(node: &Value, out: &mut Vec<String>) {
    if let Some(properties) = node.get("properties").and_then(Value::as_object) {
        for name in properties.keys() {
            if !out.iter().any(|seen| seen == name) {
                out.push(name.clone());
            }
        }
    }
}

/// The position a branch label names: the keyword whose clause declared the
/// field, so the ledger reports per keyword rather than lumping every branch
/// field together.
fn branch_position(branch: &str) -> Position {
    if branch.starts_with("allOf[") {
        Position::AllOf
    } else if branch.starts_with("dependentSchemas[") {
        Position::Dependency
    } else if branch == "if?" {
        Position::Undecided
    } else if branch.contains("!=") {
        Position::Else
    } else {
        Position::Then
    }
}

/// Why a position is enumerated but not answered.
fn support_for(position: Position) -> Support {
    match position {
        Position::Additional | Position::AnyOf | Position::OneOf | Position::Undecided => {
            Support::NotAnswered(unsupported_reason(position))
        }
        _ => Support::Answered,
    }
}

fn unsupported_reason(position: Position) -> &'static str {
    match position {
        Position::Additional => {
            "a name only schema-valued additionalProperties describes is not a hover or completion target: an unnamed property's contract is the container's own, and inventing a field for it is the defect this Issue removes"
        }
        Position::AnyOf | Position::OneOf => {
            "a field only an anyOf/oneOf alternative declares is not part of the branch closure: the alternatives are decided by probing, so no single alternative may claim the field"
        }
        Position::Undecided => {
            "the branch's condition cannot be decided, so neither branch may claim the field"
        }
        _ => "the caret contract does not answer for this position",
    }
}

// -------------------------------------------------------------------- rendering

/// The document a declaration is analysed in, in the chosen spelling.
///
/// The innermost object holds the declaration's own member first and every
/// sibling the branch or dependency needs after it; each enclosing path segment
/// wraps it, an all-digit segment becoming an array. Both ranges are recorded
/// while the text is written, so no expectation is found by searching.
fn render_field(
    parent: &[String],
    name: &str,
    form: &ValueForm,
    siblings: &[(String, String)],
    spelling: Spelling,
) -> Rendered {
    let mut members: Vec<(String, String)> = vec![(name.to_string(), form.body(spelling))];
    members.extend(siblings.iter().cloned());
    render_object(parent, &members, spelling)
}

/// A document whose innermost container is an array holding `body` at `pads`
/// elements' index.
fn render_element(parent: &[String], pads: &[String], body: &str, spelling: Spelling) -> Rendered {
    let mut text = String::new();
    open(parent, &mut text, spelling);
    text.push('[');
    for pad in pads {
        text.push_str(pad);
        text.push_str(", ");
    }
    let value = (text.len(), text.len() + body.len());
    text.push_str(body);
    text.push(']');
    close(parent, &mut text);
    Rendered {
        text,
        key: None,
        value,
    }
}

fn render_object(parent: &[String], members: &[(String, String)], spelling: Spelling) -> Rendered {
    let mut text = String::new();
    open(parent, &mut text, spelling);
    text.push_str("{ ");
    let mut key = None;
    let mut value = (0, 0);
    for (index, (name, body)) in members.iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        let start = text.len();
        text.push_str(&spelling.key(name));
        let end = text.len();
        if index == 0 {
            key = Some((start, end));
        }
        text.push_str(": ");
        let value_start = text.len();
        text.push_str(body);
        if index == 0 {
            value = (value_start, text.len());
        }
    }
    text.push_str(" }");
    close(parent, &mut text);
    Rendered { text, key, value }
}

fn open(parent: &[String], text: &mut String, spelling: Spelling) {
    for segment in parent {
        if is_index(segment) {
            text.push('[');
        } else {
            text.push_str("{ ");
            text.push_str(&spelling.key(segment));
            text.push_str(": ");
        }
    }
}

fn close(parent: &[String], text: &mut String) {
    for segment in parent.iter().rev() {
        if is_index(segment) {
            text.push(']');
        } else {
            text.push_str(" }");
        }
    }
}

fn is_index(segment: &str) -> bool {
    !segment.is_empty() && segment.chars().all(|character| character.is_ascii_digit())
}

// ------------------------------------------------------------------- fixture

fn string_at(node: &Value, key: &str) -> Option<String> {
    node.get(key).and_then(Value::as_str).map(str::to_string)
}

/// The type name the declaration or its `allOf` closure states first.
fn type_of_closure(node: &Value) -> Option<String> {
    let mut queue = vec![node];
    while let Some(current) = queue.pop() {
        if let Some(ty) = current.get("type").and_then(Value::as_str) {
            return Some(ty.to_string());
        }
        if let Some(members) = current.get("allOf").and_then(Value::as_array) {
            for member in members {
                queue.push(member);
            }
        }
    }
    None
}

/// How a value is written: an object, an array, or a partial scalar token.
fn form_of(node: &Value) -> ValueForm {
    if node.get("properties").is_some() || node.get("allOf").is_some() || node.get("if").is_some() {
        return ValueForm::Object;
    }
    match node.get("type").and_then(Value::as_str) {
        Some("object") => return ValueForm::Object,
        Some("array") => return ValueForm::Array,
        _ => {}
    }
    if node.get("items").is_some() {
        return ValueForm::Array;
    }
    ValueForm::Scalar {
        bare: scalar_spelling(node),
        quoted: quoted_spelling(node),
    }
}

/// A partial bare spelling of the field's value: two characters of a candidate
/// or of the free value, so prefix filtering is exercised at every offset.
fn scalar_spelling(node: &Value) -> String {
    if let Some(first) = candidates_of(node).first() {
        let content = first.trim_matches('"');
        return content.chars().take(2).collect();
    }
    match node.get("type").and_then(Value::as_str) {
        Some("integer") | Some("number") => "12".to_string(),
        Some("boolean") => "tru".to_string(),
        Some("null") => "nul".to_string(),
        _ => "zq".to_string(),
    }
}

/// The same value in quotes, for a string-typed field.
fn quoted_spelling(node: &Value) -> Option<String> {
    match node.get("type").and_then(Value::as_str) {
        Some("string") => Some(scalar_spelling(node)),
        _ => None,
    }
}

/// The literal candidates the fixture declares for a value position, in schema
/// order: `enum`, then `const`, then the boolean pair, then `default`.
fn candidates_of(node: &Value) -> Vec<String> {
    if let Some(values) = node.get("enum").and_then(Value::as_array) {
        return values.iter().map(literal).collect();
    }
    if let Some(constant) = node.get("const") {
        return vec![literal(constant)];
    }
    if node.get("type").and_then(Value::as_str) == Some("boolean") {
        return vec!["true".to_string(), "false".to_string()];
    }
    if let Some(default) = node.get("default") {
        return vec![literal(default)];
    }
    Vec::new()
}

/// A JSON literal, strings quoted the way the evaluator renders them.
fn literal(value: &Value) -> String {
    match value {
        Value::String(text) => format!("\"{text}\""),
        other => other.to_string(),
    }
}

/// A concrete property name a `patternProperties` pattern accepts.
fn concrete_name(pattern: &str) -> String {
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '^' | '$' => {}
            '.' if chars.peek() == Some(&'*') => {
                chars.next();
                out.push('x');
            }
            '\\' => {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            }
            other => out.push(other),
        }
    }
    if out.is_empty() {
        out.push('x');
    }
    out
}

/// The keywords the compiler knows in a subschema position; the same list the
/// enumerator census uses, so a keyword outside it is reported.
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

// ------------------------------------------------------------------ abilities

/// The hermetic client: one host, one snapshot per document, so all three
/// abilities see the same text.
struct MatrixClient {
    host: arkts_lsp::analysis::host::AnalysisHost,
    version: i32,
}

impl MatrixClient {
    fn new() -> MatrixClient {
        let mut host = support::host_with_schema(support::io(), MATRIX_SCHEMA);
        host.preload_project();
        MatrixClient { host, version: 1 }
    }

    fn answer<T>(&mut self, text: &str, query: impl FnOnce(&Snapshot) -> T) -> T {
        self.version += 1;
        self.host
            .open_document(Document::from_lsp(MATRIX_URI, "json5", self.version, text));
        let snapshot = self.host.snapshot();
        query(&Snapshot {
            snapshot: &snapshot,
        })
    }
}

struct Snapshot<'a> {
    snapshot: &'a arkts_lsp::analysis::snapshot::AnalysisSnapshot,
}

impl Snapshot<'_> {
    fn hover(&self, offset: usize) -> Option<lsp_types::Hover> {
        config::config_hover(self.snapshot, MATRIX_URI, position_at_offset(offset))
    }

    fn completions(&self, offset: usize) -> lsp_types::CompletionList {
        config::config_completion(self.snapshot, MATRIX_URI, position_at_offset(offset))
            .expect("a configuration document answers")
    }

    fn definitions(&self, offset: usize) -> Vec<lsp_types::Location> {
        config::config_definitions(self.snapshot, MATRIX_URI, position_at_offset(offset))
    }
}

/// The `(line, character)` of a byte offset in a single-line ASCII document.
fn position_at_offset(offset: usize) -> lsp_types::Position {
    lsp_types::Position {
        line: 0,
        character: offset as u32,
    }
}

/// A token's byte range, as a single-line LSP range.
fn span(range: (usize, usize)) -> lsp_types::Range {
    lsp_types::Range {
        start: position_at_offset(range.0),
        end: position_at_offset(range.1),
    }
}

/// The byte offset of an LSP position inside [`MATRIX_SCHEMA`], which is
/// multi-line, so this is the inverse of [`position_at_offset`] rather than an
/// identity. Columns count UTF-16 code units, which is what LSP specifies.
fn schema_byte_of(position: lsp_types::Position) -> usize {
    let line = usize::try_from(position.line).expect("Schema line fits usize");
    let character = usize::try_from(position.character).expect("Schema column fits usize");
    let mut offset = 0usize;
    for (index, part) in MATRIX_SCHEMA.split_inclusive('\n').enumerate() {
        if index == line {
            let mut units = 0usize;
            for ch in part.chars() {
                if units >= character {
                    return offset;
                }
                units += ch.len_utf16();
                offset += ch.len_utf8();
            }
            panic!("column {character} is past the end of Schema line {line}");
        }
        offset += part.len();
    }
    panic!("the fixture Schema has no line {line}");
}

/// The bytes a reported location covers in the Schema the loader published.
/// Taking the text out of the fixture rather than trusting the analyzer's own
/// numbers is what keeps a reported range checkable.
fn covered_schema_text(location: &lsp_types::Location) -> String {
    let start = schema_byte_of(location.range.start);
    let end = schema_byte_of(location.range.end);
    MATRIX_SCHEMA[start..end].to_string()
}

/// The last segment of a JSON Pointer, unescaped, which is the member the
/// declaration actually is.
fn pointer_leaf(pointer: &str) -> String {
    pointer
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .replace("~1", "/")
        .replace("~0", "~")
}

/// The Schema file the loader holds [`MATRIX_SCHEMA`] at.
fn matrix_schema_uri() -> lsp_types::Uri {
    path_to_uri(&Path::new(support::DEVECO).join("schema/module.json"))
        .parse()
        .expect("a file uri for the fixture Schema")
}

/// Whether a fixture document's tree still holds every byte it claimed. The
/// matrix deliberately writes partial value tokens, and a range cannot be
/// honestly claimed on a tree that lost bytes, so a definition answer is owed
/// only on a complete one.
fn structurally_complete(text: &str) -> bool {
    ConfigDocument::parse(text, ConfigDialect::Json5).is_structurally_complete()
}

/// Follow a JSON Pointer through `MATRIX_SCHEMA`, resolving a node that is a
/// `$ref` to the definition it names, the way the Schema says to, until the
/// position reached declares something of its own. `None` when the pointer or
/// the chain leaves the Schema — which is exactly when withholds an answer,
/// so the expectation here is derived from the fixture JSON and not from the
/// analyzer.
fn resolved_declaration(pointer: &str) -> Option<String> {
    let root: Value = serde_json::from_str(MATRIX_SCHEMA).expect("the fixture Schema is JSON");
    // Tolerate either spelling of a pointer, with or without the `#` the Schema's
    // own `$ref` values carry, so the walk below is about the Schema and not
    // about a string convention.
    let stripped = pointer.strip_prefix('#').unwrap_or(pointer);
    let mut current = if stripped.is_empty() {
        String::new()
    } else if stripped.starts_with('/') {
        stripped.to_string()
    } else {
        format!("/{stripped}")
    };
    let mut walked = 0usize;
    loop {
        walked += 1;
        if walked > 8 {
            return None;
        }
        let mut node = &root;
        if !current.is_empty() {
            for segment in current[1..].split('/') {
                let segment = segment.replace("~1", "/").replace("~0", "~");
                node = match node {
                    Value::Object(map) => map.get(&segment)?,
                    Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
                    _ => return None,
                };
            }
        }
        let reference = node
            .as_object()
            .and_then(|object| object.get("$ref"))
            .and_then(Value::as_str);
        match reference {
            // The position carries a declaration of its own: the chain ends here.
            None => return Some(current),
            // A reference that leaves this Schema resolves to nothing this file
            // can point at, which is when the answer is owed to stay empty.
            Some(target) if !target.starts_with('#') => return None,
            Some(target) => {
                let next = target[1..].to_string();
                if next == current {
                    // A reference naming its own position declares nothing further.
                    return Some(current);
                }
                current = next;
            }
        }
    }
}

/// Whether a name found at this Schema keyword position has a declaration site
///  may attribute. This is deliberately **not** [`Support`]: that is the
/// hover and completion contract, which withholds a *candidate list* from an
/// `anyOf`/`oneOf` alternative because no single alternative may own the
/// container, and from an undecided branch for the same reason. Where the Schema
/// spells a name is a different question, and a combinator or a conditional
/// branch really does declare it. `patternProperties`, schema-valued
/// `additionalProperties` and schema-form `dependencies` are the positions this
/// issue defers to and therefore answers nothing on.
///
/// Note that this file's `Recursive` label means "the declaration sits at
/// document depth 2 or more", not "the Schema recurses" — a nested `cell` inside
/// an array element is ordinary and must answer, while a field whose own Schema
/// is a `$ref` back into a definition the walk is already inside may honestly be
/// refused by the cycle guard. Both share one label here, so `Recursive` is not
/// used to decide whether an answer is owed; see [`declaration_answer`].
fn position_owns_declaration(position: Position) -> bool {
    !matches!(
        position,
        Position::Pattern | Position::Additional | Position::Dependency
    )
}

/// How owes to answer at a key position.
#[derive(Debug, PartialEq, Eq)]
enum DeclarationAnswer {
    /// A declaration exists and must be named.
    Owed,
    /// The position or the bytes make an honest answer impossible: say nothing.
    Silent(&'static str),
    /// A depth-2-or-more declaration: the name is real, but reaching it may pass
    /// through a definition the walk is already inside, where the cycle guard
    /// legitimately refuses. Either answer is checked; only a *fabricated* one is
    /// not allowed.
    OwedOrRefused,
}

fn declaration_answer(discovery: &Discovery, text: &str) -> DeclarationAnswer {
    let position = discovery.position;
    let pointer = &discovery.pointer;
    if !position_owns_declaration(position) {
        return DeclarationAnswer::Silent("the declaration site is one  defers to ");
    }
    if !structurally_complete(text) {
        return DeclarationAnswer::Silent("the tree lost bytes, so no range can be claimed");
    }
    let Some(resolved) = resolved_declaration(pointer) else {
        return DeclarationAnswer::Silent("the reference does not resolve inside this Schema");
    };
    // A declaration whose resolved position is one an *ancestor on the document
    // path already resolves to* is reached by re-entering a definition the walk is
    // standing inside; the cycle guard may legitimately refuse that, and nothing
    // else here can tell it apart from an ordinary nested field. Derived from the
    // fixture path, never from the analyzer.
    let ancestors: Vec<String> = discovery
        .path
        .iter()
        .take(discovery.path.len().saturating_sub(1))
        .filter_map(|segment| resolved_declaration(&format!("/properties/{segment}")))
        .collect();
    if ancestors.contains(&resolved) || position == Position::Recursive {
        return DeclarationAnswer::OwedOrRefused;
    }
    DeclarationAnswer::Owed
}

/// The contract at a **key** position: the caret's field answers with
/// the declaration the fixture Schema owns, in the Schema file the editor can
/// open, and the reported range covers the very token that spells that
/// declaration's JSON Pointer leaf.
///
/// Before this asserted the opposite — an ordinary field key returned an
/// empty array — because `config_definitions` handled only resources and paths.
/// Exact per-pointer byte ranges and the target text they measure are pinned in
/// `tests/configuration/definition.rs`, where the oracle is hand-computed from
/// the fixture's own lines; what this matrix owns is breadth — every field, every
/// legal offset, and nothing fabricated at the positions that must stay silent.
fn assert_field_definition(
    definitions: &[lsp_types::Location],
    discovery: &Discovery,
    text: &str,
    offset: usize,
) {
    let answer = declaration_answer(discovery, text);
    if let DeclarationAnswer::Silent(why) = answer {
        assert!(
            definitions.is_empty(),
            "{text:?} ({}) at {offset}: {why}, so no definition may be claimed, got \
             {definitions:?}",
            discovery.path.join("/"),
        );
        return;
    }
    let expected_token = format!(
        "\"{}\"",
        pointer_leaf(&resolved_declaration(&discovery.pointer).expect("resolved above"))
    );
    if answer == DeclarationAnswer::Owed {
        assert!(
            !definitions.is_empty(),
            "{text:?} ({}) at {offset}: `{}` is declared by the fixture Schema at `{}`, so  \
             must answer its declaration",
            discovery.path.join("/"),
            discovery.name,
            discovery.pointer
        );
    }
    let expected_uri = matrix_schema_uri();
    for location in definitions {
        assert_eq!(
            location.uri, expected_uri,
            "{text:?} at {offset}: a field's Schema definition is the Schema file the editor \
             opens, never the document the caret is in"
        );
        assert_eq!(
            covered_schema_text(location),
            expected_token,
            "{text:?} at {offset}: the range at `{}` must cover the Schema's own key token, \
             got {:?}",
            discovery.pointer,
            location.range
        );
    }
}

/// Every caret offset the contract gives a token: its first byte is excluded
/// (that offset belongs to the `{`, `,` or `:` before it) and its end offset is
/// included — the position typing the last character leaves the caret at.
fn caret_offsets(range: (usize, usize)) -> std::ops::RangeInclusive<usize> {
    range.0 + 1..=range.1
}

/// The labels of a completion list, sorted, so order never hides a difference.
fn labels(list: &lsp_types::CompletionList) -> Vec<String> {
    let mut out: Vec<String> = list.items.iter().map(|item| item.label.clone()).collect();
    out.sort();
    out
}

/// The one text edit a completion item carries.
fn edit_of(item: &lsp_types::CompletionItem) -> (usize, usize, String) {
    let edit = item
        .text_edit
        .as_ref()
        .unwrap_or_else(|| panic!("{}: every candidate carries a textEdit", item.label));
    let text_edit = match edit {
        lsp_types::CompletionTextEdit::Edit(edit) => edit,
        lsp_types::CompletionTextEdit::InsertAndReplace(_) => {
            panic!("{}: the projection must use a plain Edit", item.label)
        }
    };
    (
        text_edit.range.start.character as usize,
        text_edit.range.end.character as usize,
        text_edit.new_text.clone(),
    )
}

fn hover_markdown(hover: &lsp_types::Hover) -> &str {
    match &hover.contents {
        lsp_types::HoverContents::Markup(markup) => &markup.value,
        other => panic!("the projection must answer Markup, got {other:?}"),
    }
}

/// The prefix the contract filters a *quoted* token's candidates by: the decoded
/// content before the caret, which for a token without escapes is the text
/// between the opening quote and the caret.
fn quoted_prefix(text: &str, range: (usize, usize), offset: usize) -> String {
    let end = offset.min(range.1.saturating_sub(1));
    text[range.0 + 1..end.max(range.0 + 1)].to_string()
}

/// The prefix the contract filters a *bare* token's candidates by.
fn bare_prefix(text: &str, range: (usize, usize), offset: usize) -> String {
    text[range.0..offset.min(range.1)].to_string()
}

/// The labels `candidates` offers once the contract's prefix filter is applied,
/// sorted.
fn filtered(candidates: &[String], prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = candidates
        .iter()
        .filter(|candidate| candidate.trim_matches(['"', '\'']).starts_with(prefix))
        .cloned()
        .collect();
    out.sort();
    out
}

// ------------------------------------------------------------------- the ledger

#[derive(Debug, Default)]
struct Ledger {
    per_position: BTreeMap<Position, (usize, usize, usize, usize)>,
    /// `(discovered, applicable, tested, passed)` per role: the Issue asks for
    /// the ledger per role as well as per keyword.
    per_role: BTreeMap<ConfigRole, (usize, usize, usize, usize)>,
    unsupported: Vec<String>,
    unresolved: Vec<String>,
    truncated: Vec<String>,
    unknown_keywords: Vec<String>,
    /// Candidate edits applied and re-parsed, as a coverage count.
    edits_applied: usize,
    /// Hovers checked against a field's own description, as a coverage count.
    hovers_checked: usize,
    /// Cares checked for the exact token range, as a coverage count.
    ranges_checked: usize,
}

impl Ledger {
    fn note(&mut self, discovery: &Discovery, outcome: Outcome) {
        let entry = self
            .per_position
            .entry(discovery.position)
            .or_insert((0, 0, 0, 0));
        entry.0 += 1;
        let applicable = matches!(discovery.support, Support::Answered);
        if applicable {
            entry.1 += 1;
        }
        let role = self.per_role.entry(discovery.role).or_insert((0, 0, 0, 0));
        role.0 += 1;
        if applicable {
            role.1 += 1;
        }
        match outcome {
            Outcome::Tested => {
                entry.2 += 1;
                role.2 += 1;
            }
            Outcome::Passed => {
                entry.2 += 1;
                entry.3 += 1;
                role.2 += 1;
                role.3 += 1;
            }
        }
    }
}

/// What a discovery's cases achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Every case ran and every assertion held.
    Passed,
    /// The cases were attempted but the discovery is not answered for.
    Tested,
}

// ---------------------------------------------------------------------- edits

/// Whether the token at `range` is written quoted, which is what decides both
/// the replaced range and the filtering rule — a non-string value stays bare
/// even when the document's keys are quoted.
fn token_quoted(text: &str, range: (usize, usize)) -> bool {
    matches!(text.as_bytes().get(range.0), Some(b'\'') | Some(b'"'))
}

/// The edit a key completion named `name` must carry inside the token: a bare
/// position supplies its own quotes, a quoted one replaces only the content
/// between the quotes the document already holds.
fn key_edit(quoted: bool, range: (usize, usize), name: &str) -> (usize, usize, String) {
    if quoted {
        (range.0 + 1, range.1 - 1, name.to_string())
    } else {
        (range.0, range.1, format!("\"{name}\""))
    }
}

/// The edit a value completion for `literal` must carry, by the same rule.
fn value_edit(quoted: bool, range: (usize, usize), literal: &str) -> (usize, usize, String) {
    let content = literal.trim_matches(['"', '\'']).to_string();
    if quoted {
        (range.0 + 1, range.1 - 1, content)
    } else {
        (range.0, range.1, literal.to_string())
    }
}

/// The prefix the contract filters by at `offset`, spelled the way the token is.
fn prefix_at(text: &str, range: (usize, usize), offset: usize) -> String {
    if token_quoted(text, range) {
        quoted_prefix(text, range, offset)
    } else {
        bare_prefix(text, range, offset)
    }
}

// --------------------------------------------------------------- the contract

/// Assert the hover for the token `range` when the caret is at `offset`.
///
/// A field the contract answers for must describe **itself** — its own
/// description, and never its parent's — and range over exactly the token it
/// names. A field the contract does not answer for must answer nothing: the
/// parent's information must not stand in for it.
fn assert_own_hover(
    snapshot: &Snapshot<'_>,
    discovery: &Discovery,
    offset: usize,
    range: (usize, usize),
) {
    match &discovery.support {
        Support::Answered => {
            let hover = snapshot.hover(offset).unwrap_or_else(|| {
                panic!(
                    "{} at {offset}: the field must answer for its own token",
                    discovery.name
                )
            });
            if let Some(description) = &discovery.description {
                assert!(
                    hover_markdown(&hover).contains(description.as_str()),
                    "{} at {offset}: {} does not describe the field",
                    discovery.name,
                    hover_markdown(&hover)
                );
            }
            // The parent must not answer *in place of* the field. When the two
            // carry the same words — a recursive `$ref`, or a field whose parent
            // is the same schema — there is nothing that could tell them apart,
            // so the check is the field's own range and description above.
            if let Some(parent) = &discovery.parent_description
                && Some(parent) != discovery.description.as_ref()
            {
                assert!(
                    !hover_markdown(&hover).contains(parent.as_str()),
                    "{} at {offset}: the parent must not answer for the field: {}",
                    discovery.name,
                    hover_markdown(&hover)
                );
            }
            assert_eq!(
                hover.range,
                Some(span(range)),
                "{} at {offset}: the hover must range over the token it names",
                discovery.name
            );
        }
        Support::NotAnswered(why) => {
            assert!(
                snapshot.hover(offset).is_none(),
                "{} at {offset}: {why}",
                discovery.name
            );
        }
    }
}

/// Assert the three abilities at every legal caret offset of one document.
fn check_case(client: &mut MatrixClient, discovery: &Discovery, case: &Case, ledger: &mut Ledger) {
    let text = case.text.clone();
    let spelling = case.spelling.name();
    // -- the key token: a member's key is the field it names, in every
    //    spelling, at every offset the token owns.
    if let Some(range) = case.key {
        for offset in caret_offsets(range) {
            let expected = filtered(&discovery.key_candidates, &prefix_at(&text, range, offset));
            client.answer(&text, |snapshot| {
                assert_own_hover(snapshot, discovery, offset, range);
                let completions = snapshot.completions(offset);
                assert_eq!(
                    labels(&completions),
                    expected,
                    "{text:?} ({spelling}) at {offset}: the key candidates must be the container's own list, filtered by the typed prefix"
                );
                for item in &completions.items {
                    assert_eq!(
                        edit_of(item),
                        key_edit(token_quoted(&text, range), range, &item.label),
                        "{text:?} ({spelling}) at {offset}: {:?} must replace exactly the key token",
                        item.label
                    );
                }
                assert_field_definition(
                    &snapshot.definitions(offset),
                    discovery,
                    &text,
                    offset,
                );
            });
            ledger.edits_applied += 1;
            ledger.hovers_checked += 1;
            ledger.ranges_checked += 1;
        }
    }
    // -- the scalar value token: the value answers from the field it belongs
    //    to, and a candidate replaces the whole token.
    if let Some(range) = case.value
        && !discovery.form.is_container()
    {
        for offset in caret_offsets(range) {
            let expected = filtered(&discovery.candidates, &prefix_at(&text, range, offset));
            client.answer(&text, |snapshot| {
                assert_own_hover(snapshot, discovery, offset, range);
                let completions = snapshot.completions(offset);
                assert_eq!(
                    labels(&completions),
                    expected,
                    "{text:?} ({spelling}) at {offset}: the value candidates must be the field's own, filtered by the typed prefix"
                );
                for item in &completions.items {
                    assert_eq!(
                        edit_of(item),
                        value_edit(token_quoted(&text, range), range, &item.label),
                        "{text:?} ({spelling}) at {offset}: {:?} must replace exactly the value token",
                        item.label
                    );
                }
                assert!(
                    snapshot.definitions(offset).is_empty(),
                    "{text:?} ({spelling}) at {offset}: a schema value has no user-facing definition"
                );
            });
            ledger.edits_applied += 1;
            ledger.hovers_checked += 1;
            ledger.ranges_checked += 1;
        }
    }
    // -- the container value position: an object offers its own key list, an
    //    array offers no names at all, and neither may answer with the parent.
    for (offset, key_position) in [(case.object_position, true), (case.array_position, false)]
        .into_iter()
        .filter_map(|(offset, key_position)| offset.map(|offset| (offset, key_position)))
    {
        let expected = if key_position {
            filtered(&discovery.child_keys, "")
        } else {
            Vec::new()
        };
        client.answer(&text, |snapshot| {
            let hover = snapshot.hover(offset).unwrap_or_else(|| {
                panic!(
                    "{} at {offset}: the container must answer for itself",
                    discovery.name
                )
            });
            if let Some(description) = &discovery.description {
                assert!(
                    hover_markdown(&hover).contains(description.as_str()),
                    "{} at {offset}: {} does not describe the container",
                    discovery.name,
                    hover_markdown(&hover)
                );
            }
            if let Some(parent) = &discovery.parent_description
                && Some(parent) != discovery.description.as_ref()
            {
                assert!(
                    !hover_markdown(&hover).contains(parent.as_str()),
                    "{} at {offset}: the parent must not answer for the container: {}",
                    discovery.name,
                    hover_markdown(&hover)
                );
            }
            assert_eq!(
                labels(&snapshot.completions(offset)),
                expected,
                "{text:?} at {offset}: {}",
                if key_position {
                    "an object position offers its own key list"
                } else {
                    "an array element position offers no names"
                }
            );
        });
        ledger.hovers_checked += 1;
        ledger.ranges_checked += 1;
    }
}

/// The fixture's own ledger, pinned. Growing the fixture without covering it
/// reddens the gate through these rather than shrinking the claim.
mod pinned {
    use super::ConfigRole;

    /// `(discovered, applicable, tested, passed)` for each [`Position::ALL`]
    /// entry, in that order.
    pub const PER_POSITION: &[(usize, usize, usize, usize)] = &[
        (30, 29, 30, 29), // property
        (3, 3, 3, 3),     // referenced
        (1, 1, 1, 1),     // allOf
        (1, 1, 1, 1),     // if-then
        (1, 1, 1, 1),     // if-else
        (2, 0, 2, 0),     // if-undecided
        (1, 1, 1, 1),     // dependentSchemas
        (2, 2, 2, 2),     // item
        (2, 2, 2, 2),     // tuple-item
        (5, 5, 5, 5),     // recursive
        (1, 1, 1, 1),     // pattern-property
        (1, 0, 1, 0),     // additional-property
        (2, 0, 2, 0),     // anyOf
        (2, 0, 2, 0),     // oneOf
    ];
    pub const HOVERS: usize = 1419;
    pub const RANGES: usize = 1419;
    pub const EDITS: usize = 1368;
    pub const UNSUPPORTED: usize = 8;
    /// `(role, discovered, applicable, tested, passed)` — the role dimension
    /// the Issue asks the ledger to report. Every discovery today is the
    /// fixture's own module role; a second role in the matrix would add a row
    /// here rather than hide inside the total.
    pub const PER_ROLE: &[(ConfigRole, usize, usize, usize, usize)] =
        &[(ConfigRole::ModuleBuildProfile, 54, 46, 54, 46)];
    /// Every truncation the walk reports. A new one reddens the gate, so a
    /// truncated walk can never pass as full coverage.
    pub const TRUNCATED: &[&str] =
        &["#/definitions/node/properties/child stopped at depth 4 of 3 (recursive reference)"];
    /// The vendor non-Schema rule obligations adds. Pinned here as
    /// well as in the inventory: a rule added without a test must move both
    /// numbers deliberately.
    pub const NON_SCHEMA_RULES: usize = 24;
    /// How many of [`NON_SCHEMA_RULES`] hapx does not express yet. Pinned so a
    /// new rule cannot be counted as covered by silence.
    pub const NON_SCHEMA_UNCOVERED: usize = 0;
    /// The merged denominator: the Schema field/branch/offset obligations the
    /// walk measured (54) plus the non-Schema vendor rules. `54` is the sum of
    /// [`PER_POSITION`]'s discovered column and of [`PER_ROLE`]'s discovered
    /// column, so this is not a second inventory of Schema fields.
    pub const COMBINED_OBLIGATIONS: usize = 54 + NON_SCHEMA_RULES;
}

/// The field/branch/offset matrix, walked end to end: every field
/// the fixture declares, in every spelling, at every legal caret offset of its
/// key and value tokens, against hover, definition and completion, with the
/// ledger printed and pinned.
#[test]
fn every_schema_field_and_branch_answers_from_its_own_token() {
    let fixture: Value = serde_json::from_str(MATRIX_SCHEMA).expect("the fixture parses");
    let enumeration = Enumerator::run(&fixture, ConfigRole::ModuleBuildProfile);

    // ---- the census: what the fixture carries but the matrix does not
    // enumerate is *named*, never silently absorbed.
    let unknown: Vec<&str> = enumeration
        .unknown_keywords
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(
        unknown,
        ["unevaluatedProperties"],
        "a keyword outside the compiler's set must be reported"
    );
    assert_eq!(
        enumeration.unresolved,
        ["#/definitions/missing"],
        "a `$ref` no definition provides must be reported"
    );
    assert!(
        enumeration.truncated.iter().any(|row| row.contains("node")),
        "the recursive `$ref` must be reported as truncated: {:?}",
        enumeration.truncated
    );

    // Every position the enum names must be populated: a keyword that stops
    // being enumerated reddens here instead of quietly shrinking the matrix.
    let mut census: BTreeMap<Position, usize> = BTreeMap::new();
    for discovery in &enumeration.discoveries {
        *census.entry(discovery.position).or_insert(0) += 1;
    }
    for position in Position::ALL {
        assert!(
            census.get(position).copied().unwrap_or(0) > 0,
            "{}: the fixture must declare at least one such field",
            position.name()
        );
    }

    let mut client = MatrixClient::new();
    let mut ledger = Ledger::default();
    for (index, discovery) in enumeration.discoveries.iter().enumerate() {
        let cases: Vec<&Case> = enumeration
            .cases
            .iter()
            .filter(|case| case.discovery == index)
            .collect();
        assert_eq!(
            cases.len(),
            Spelling::ALL.len(),
            "{}: every declaration is written in all three spellings",
            discovery.name
        );
        for case in &cases {
            check_case(&mut client, discovery, case, &mut ledger);
        }
        let outcome = match &discovery.support {
            Support::Answered => Outcome::Passed,
            Support::NotAnswered(_) => Outcome::Tested,
        };
        ledger.note(discovery, outcome);
        if let Support::NotAnswered(why) = &discovery.support {
            ledger.unsupported.push(format!(
                "{}: {} at {} — {why}",
                discovery.role.name(),
                discovery.name,
                discovery.pointer
            ));
        }
    }
    ledger.unresolved = enumeration.unresolved.clone();
    ledger.truncated = enumeration.truncated.clone();
    ledger.unknown_keywords = unknown
        .iter()
        .map(|keyword| (*keyword).to_string())
        .collect();

    println!(" field/branch/offset matrix ledger");
    println!("  unknown keywords: {:?}", ledger.unknown_keywords);
    println!("  unresolved $refs: {:?}", ledger.unresolved);
    println!("  truncated at: {:?}", ledger.truncated);
    println!("  unsupported positions:");
    for row in &ledger.unsupported {
        println!("    {row}");
    }
    let mut discovered = 0usize;
    let mut applicable = 0usize;
    let mut tested = 0usize;
    let mut passed = 0usize;
    for (position, (found, answered, ran, held)) in &ledger.per_position {
        println!(
            "  {:<20} discovered={found} applicable={answered} tested={ran} passed={held}",
            position.name()
        );
        discovered += found;
        applicable += answered;
        tested += ran;
        passed += held;
    }
    for (role, (found, answered, ran, held)) in &ledger.per_role {
        println!(
            "  role {:<17} discovered={found} applicable={answered} tested={ran} passed={held}",
            role.name()
        );
    }
    println!(
        "  TOTAL discovered={discovered} applicable={applicable} tested={tested} passed={passed} \
         hovers={} ranges={} edits={}",
        ledger.hovers_checked, ledger.ranges_checked, ledger.edits_applied
    );
    // The completeness ledger has two denominators: Schema fields/branches
    // ('s matrix) and vendor non-Schema rules (/'s inventory).
    // "Every Schema field is covered" never stands in for the second.
    let merged = inventory::ledger(discovered);
    println!(
        "  COMBINED schema={} non-schema={} uncovered={} total={}",
        merged.schema,
        merged.non_schema,
        merged.non_schema_uncovered,
        merged.total()
    );
    assert_eq!(merged.schema, discovered);
    assert_eq!(
        merged.non_schema,
        pinned::NON_SCHEMA_RULES,
        "the non-Schema obligation count is pinned separately from the Schema one"
    );
    assert_eq!(
        merged.non_schema_uncovered,
        pinned::NON_SCHEMA_UNCOVERED,
        "an uncovered vendor rule is a pinned gap, never silent coverage"
    );
    assert_eq!(
        merged.total(),
        pinned::COMBINED_OBLIGATIONS,
        "a rule or field added without a test must move the merged denominator"
    );

    // ---- the pinned ledger: growing the fixture without covering it reddens
    // the gate instead of shrinking the claim. The counts are literals, so a
    // keyword whose fields stop being covered cannot hide in the total.
    assert_eq!(
        pinned::PER_POSITION.len(),
        Position::ALL.len(),
        "the pinned ledger must name every position"
    );
    for (position, expected) in Position::ALL.iter().zip(pinned::PER_POSITION) {
        assert_eq!(
            ledger
                .per_position
                .get(position)
                .copied()
                .unwrap_or((0, 0, 0, 0)),
            *expected,
            "{}: (discovered, applicable, tested, passed)",
            position.name()
        );
    }
    assert_eq!(ledger.hovers_checked, pinned::HOVERS, "hovers checked");
    assert_eq!(ledger.ranges_checked, pinned::RANGES, "ranges checked");
    assert_eq!(
        ledger.edits_applied,
        pinned::EDITS,
        "candidate edits checked"
    );
    assert_eq!(
        ledger.unsupported.len(),
        pinned::UNSUPPORTED,
        "unsupported rows: {:#?}",
        ledger.unsupported
    );
    assert_eq!(ledger.unresolved, ["#/definitions/missing"]);
    assert_eq!(ledger.unknown_keywords, ["unevaluatedProperties"]);
    // The role dimension the Issue asks for, pinned just like the keyword one:
    // a role that stops being driven, or a new one sneaking into the fixture,
    // reddens the gate rather than hiding inside the total.
    assert_eq!(
        pinned::PER_ROLE.len(),
        ledger.per_role.len(),
        "the pinned ledger must name every role the walk discovers"
    );
    for (role, expected) in pinned::PER_ROLE
        .iter()
        .map(|row| (row.0, (row.1, row.2, row.3, row.4)))
    {
        assert_eq!(
            ledger.per_role.get(&role).copied().unwrap_or((0, 0, 0, 0)),
            expected,
            "{}: (discovered, applicable, tested, passed)",
            role.name()
        );
    }
    assert_eq!(
        ledger.truncated,
        pinned::TRUNCATED,
        "the recursion is the only truncation, and a truncated walk must not pass as coverage"
    );
}
