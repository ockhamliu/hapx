//! Evaluating a compiled schema against a tolerant syntax tree.
//!
//! # Why the CST and not `serde_json::Value`
//!
//! A diagnostic has to point at exact source bytes. `serde_json::Value` loses
//! every position, and re-deriving one by searching the text would be the
//! "text search as semantics" the plan forbids. The evaluator therefore walks
//! the lossless tree from [`super::super::syntax`] and reads values through
//! [`Cst`]: a member's key text comes from its key node, a string's value from
//! its decoded form, and every range handed to the caller is that node's own
//! byte range.
//!
//! # Half-written documents
//!
//! Completions run on exactly the document a user is still typing, so they
//! never require a sound parse. *Validation* does: while the semantic parse
//! fails, every "unknown property" or "missing required property" would be an
//! artefact of the missing text, so [`validate`] returns the empty list and the
//! caller reports the syntax errors from the tolerant tree instead.
//!
//! # One branch fact
//!
//! `allOf`, `if`/`then`/`else` and the schema form of `dependencies` all add
//! subschemas that apply to one value. Which of them apply is decided in
//! exactly one place — the branch walk in this module — and validation,
//! completion and hover all read that answer. A branch that cannot be decided
//! contributes nothing to any of them, so no consumer can describe or diagnose
//! a value as if it were in a branch the others rejected.

use std::collections::{BTreeSet, VecDeque};

use serde_json::Value;
use text_size::{TextRange, TextSize};

use super::super::model::{
    CompletionCompleteness, CompletionKind, CompletionOutcome, ConfigAnalysis, ConfigCompletion,
    ConfigDiagnostic, ConfigLimits, ConfigRole, Degraded, DiagnosticSeverity, HoverOutcome,
};
use super::super::syntax::{
    Cst, CstElement, CstKind, JsonToken, JsonTokenKind, NodeId, StringToken,
};
use super::{
    AdditionalProperties, CompiledPattern, CompiledSchema, Contains, Items, SchemaNode,
    SchemaNodeId, SchemaRegistry, SchemaType,
};

/// Analyze one caret position: completions and hover.
///
/// Schema diagnostics are *not* included: a completion or hover request should
/// not pay for a whole-document validation, and the LSP layer gets those from
/// [`validate`] when it publishes diagnostics. A `NoSchema` role still returns
/// an empty answer, which [`SchemaRegistry::analyze`] marks unavailable.
pub fn analyze(
    registry: &SchemaRegistry,
    document: &super::super::syntax::ConfigDocument,
    role: ConfigRole,
    offset: TextSize,
) -> ConfigAnalysis {
    let limits = registry.limits();
    let cst = document.cst();
    let mut degraded: Vec<Degraded> = cst.degraded().to_vec();
    let Some(schema) = registry.compiled(role) else {
        return ConfigAnalysis {
            completions: CompletionOutcome::unavailable(Degraded::NoSchema {
                role,
                reason: registry
                    .state(role)
                    .reason()
                    .unwrap_or("no schema is loaded")
                    .to_string(),
            }),
            hover: None,
            diagnostics: Vec::new(),
            degraded,
        };
    };
    for reason in schema.degraded() {
        degraded.push(Degraded::Schema {
            reason: reason.clone(),
        });
    }
    let caret = Caret::at(cst, offset);
    let mut completions = complete(schema, cst, &caret, limits);
    completions.degraded.extend(degraded.iter().cloned());
    let hover = hover(schema, cst, &caret, limits);
    ConfigAnalysis {
        completions,
        hover,
        diagnostics: Vec::new(),
        degraded,
    }
}

/// Validate a whole document against its role's schema.
///
/// The list is empty when there is no schema for the role, or when the document
/// is not sound enough for property-level claims. Reaching the diagnostic budget
/// appends one explicit `schema-budget` diagnostic rather than truncating
/// silently.
pub fn validate(
    registry: &SchemaRegistry,
    document: &super::super::syntax::ConfigDocument,
    role: ConfigRole,
) -> Vec<ConfigDiagnostic> {
    let Some(schema) = registry.compiled(role) else {
        return Vec::new();
    };
    validate_with(schema, document, registry.limits())
}

/// Validate one document against one compiled schema.
///
/// The registry uses this for the vendor Schema and for each hapx standard
/// Schema overlay, so both layers run through exactly the same evaluator and
/// diagnostic budget. A document that is not structurally complete yields no
/// property-level claims, whichever Schema is asking.
pub fn validate_with(
    schema: &CompiledSchema,
    document: &super::super::syntax::ConfigDocument,
    limits: &ConfigLimits,
) -> Vec<ConfigDiagnostic> {
    if !document.is_structurally_complete() {
        return Vec::new();
    }
    let cst = document.cst();
    let Some(root) = cst.root_value() else {
        return Vec::new();
    };
    let mut validator = Validator {
        schema,
        cst,
        limits,
        diagnostics: Vec::new(),
        truncated: false,
        flags: ProbeFlags::default(),
        path: Vec::new(),
        boolean_probe: false,
    };
    validator.validate_node(schema.root(), root, 0, None);
    if validator.flags.depth_truncated {
        let limit = max_nesting(limits);
        validator.diagnostics.push(ConfigDiagnostic::new(
            cst.node_range(root),
            DiagnosticSeverity::Information,
            "schema-depth",
            format!("stopped after {limit} schema nesting levels"),
            "schema",
        ));
    }
    if validator.truncated {
        let limit = limits.max_diagnostics;
        validator.diagnostics.push(ConfigDiagnostic::new(
            cst.node_range(root),
            DiagnosticSeverity::Information,
            "schema-budget",
            format!("stopped after {limit} schema diagnostics"),
            "schema",
        ));
    }
    validator.diagnostics
}

/// Which schema node answers for the caret, and what the replacement edit is.
///
/// The shape is `pub(crate)`-visible for one reason: [`super::definition`]
/// answers a field's Schema definition question and must attribute the caret
/// under **exactly** these boundary rules — an offset-attribution second
/// implementation is how a key and a value come to disagree about who owns the
/// caret. Only the four fields that question reads are exposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Caret {
    /// The schema node whose *properties* or *values* the caret completes.
    schema: Option<SchemaNodeId>,
    /// The decoded text before the caret inside the string it is in.
    prefix: String,
    /// The byte range a completion would replace.
    replace: TextRange,
    /// Whether the caret is in a property-name position.
    pub(crate) key: bool,
    /// The quote character of the string the caret is inside, when it is inside
    /// one. A completion replacing the content keeps the existing quotes.
    quote: Option<char>,
    /// The exact range of the token under the caret, for `Hover.range`.
    hover_range: TextRange,
    /// The property name the caret is editing, when it is in a key position.
    /// Hover needs it to describe the *property's* schema rather than the
    /// containing object's.
    pub(crate) key_name: Option<String>,
    /// The schema path the caret sits at, for hover text.
    pub(crate) path: Vec<String>,
    /// Whether the answer should be a property list (true) or a value list.
    pub(crate) says_nothing: bool,
}

impl Caret {
    /// The decoded text before the caret inside the string it is in.
    pub(crate) fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The byte range a completion would replace: exactly the string's content,
    /// never its quotes.
    pub(crate) fn replace(&self) -> TextRange {
        self.replace
    }

    /// The quote character of the string the caret is inside, when it is.
    pub(crate) fn quote(&self) -> Option<char> {
        self.quote
    }

    /// The exact range of the token under the caret, for `Hover.range`.
    pub(crate) fn hover_range(&self) -> TextRange {
        self.hover_range
    }

    /// Attribute one caret offset to the token it is in.
    ///
    /// # One contract for every spelling
    ///
    /// A key or a scalar value answers for itself whatever its spelling: a
    /// quoted string, a single-quoted string, an escaped key, or a bare
    /// identifier or number. Each spelling produces the same field identity —
    /// the property the token names, or the field the scalar belongs to — so
    /// a hover on `name` and on `"name"` is one answer, and neither is ever
    /// the containing object's description.
    ///
    /// # Boundary ownership
    ///
    /// * Inside a token (its first byte passed, its end offset included): the
    ///   token owns the caret. The prefix is the token's text before the caret
    ///   and the replacement covers the whole token, so a completion offered
    ///   for a partial `na` replaces `na` instead of inserting a second key.
    ///   The end offset belongs to the token — that is where typing the last
    ///   character leaves the caret — exactly as the closing quote does for a
    ///   string. The start offset does not: it belongs to whatever precedes
    ///   the token, which answers for itself.
    /// * After `{` or `,`: the innermost **object** the caret is writing into
    ///   owns the position and the caret completes a key.
    /// * After `[` or `,` inside an array: the **array** owns the position
    ///   and the caret completes the next element's value. Answering the
    ///   former for the latter is how a parent object's key list ends up
    ///   offered for an array element.
    /// * After `:`: the member's value position.
    /// * Whitespace, comments, brackets, a completed value, and EOF outside a
    ///   token: nothing here. The one exception is a key or value position,
    ///   which carries the *container's* own contract (its property list, its
    ///   schema) — never a sibling field's description.
    pub(crate) fn at(cst: &Cst, offset: TextSize) -> Caret {
        let floor = cst.node_at(offset);
        let hover_range = floor.map_or(TextRange::empty(offset), |id| cst.node_range(id));
        let mut caret = Caret {
            schema: None,
            prefix: String::new(),
            replace: TextRange::empty(offset),
            key: false,
            quote: None,
            hover_range,
            key_name: None,
            path: Vec::new(),
            says_nothing: false,
        };
        // A caret inside a comment gets no completions and no hover. The
        // surrounding position could be "colon after a key", which would offer
        // value candidates — but the user is typing a comment, so those
        // candidates would be wrong and, worse, the replacement range would sit
        // inside the comment. "Nothing here" is the honest answer.
        if comment_at(cst, offset) {
            caret.says_nothing = true;
            return caret;
        }
        if let Some(string) = string_at(cst, offset) {
            caret.prefix = prefix_of(&string, offset);
            caret.replace = string.content;
            caret.quote = Some(string.quote);
            caret.hover_range = string.full;
            attribute_token(cst, &mut caret, string.full);
            return caret;
        }
        // A bare word or number under the caret is a key or a value exactly
        // like a string is; the token itself carries the field identity.
        if let Some(token) = bare_token_at(cst, offset) {
            caret.prefix = bare_prefix(cst, token.range, offset);
            caret.replace = token.range;
            caret.hover_range = token.range;
            attribute_token(cst, &mut caret, token.range);
            return caret;
        }
        // No token under the caret: the token immediately before it decides
        // whether the caret expects a key, a value, or neither.
        match previous_significant(cst, offset) {
            Some((JsonTokenKind::LBrace | JsonTokenKind::Comma | JsonTokenKind::LBracket, _)) => {
                caret.replace = TextRange::empty(offset);
                match enclosing_container(cst, offset) {
                    // `{` starts an object and `,` or `[` continues the one the
                    // caret is in; in both cases the innermost container is the
                    // one whose keys or elements are being written, so an array
                    // element is answered from the element's schema and never
                    // from the parent object's key list.
                    Some(Container::Object(object)) => {
                        caret.key = true;
                        caret.path = cst.path_of(object).unwrap_or_default();
                    }
                    Some(Container::Array(array)) => {
                        caret.path = element_path(cst, array, offset);
                    }
                    None => caret.says_nothing = true,
                }
            }
            Some((JsonTokenKind::Colon, _)) => {
                let object = match enclosing_container(cst, offset) {
                    Some(Container::Object(object)) => Some(object),
                    _ => None,
                };
                let key = object
                    .and_then(|object| last_member_before(cst, object, offset))
                    .and_then(|member| cst.member_key(member))
                    .and_then(|key| cst.key_text(key));
                caret.path = object
                    .and_then(|object| cst.path_of(object))
                    .unwrap_or_default();
                if let Some(key) = key {
                    caret.path.push(key);
                } else {
                    caret.says_nothing = true;
                }
            }
            _ => caret.says_nothing = true,
        }
        caret
    }
}

/// The string token the caret is inside, if any.
fn string_at(cst: &Cst, offset: TextSize) -> Option<StringToken> {
    cst.strings()
        .into_iter()
        .find(|string| string.full.start() < offset && offset <= string.full.end())
}

/// The bare token — an identifier or a number — the caret is inside, if any.
///
/// These are the tokens a JSON5 document uses for a bare key (`buildOption`)
/// and for a `true`/`false`/`null` or numeric value. The containment matches
/// [`string_at`] exactly: the caret at the token's end offset counts as
/// inside it, because that is the position typing the last character leaves
/// the caret, while the caret at its start offset belongs to the `{`, `,` or
/// `:` before it.
fn bare_token_at(cst: &Cst, offset: TextSize) -> Option<JsonToken> {
    cst.tokens().iter().copied().find(|token| {
        matches!(
            token.kind,
            JsonTokenKind::Identifier | JsonTokenKind::Number
        ) && token.range.start() < offset
            && offset <= token.range.end()
    })
}

/// Give the token at `range` its role in the tree: a member key sets the key
/// position and names the property, anything else is a value at its own path.
///
/// This is the one place both spellings — a quoted string and a bare word or
/// number — receive their identity, which is what keeps a hover on `name`
/// and on `"name"` the same answer instead of the containing object's.
fn attribute_token(cst: &Cst, caret: &mut Caret, range: TextRange) {
    let Some(node) = node_of_token_range(cst, range) else {
        // The token survived the tree's own budget rather than becoming a
        // leaf, so no field can be attributed to it; the caller's defaults
        // (an empty path) stay, exactly as for a string in the same state.
        return;
    };
    if is_member_key(cst, node) {
        caret.key = true;
        caret.key_name = cst.key_text(node);
        caret.path = cst
            .path_of(cst.node(node).parent.unwrap_or(node))
            .unwrap_or_default();
    } else {
        caret.path = cst.path_of(node).unwrap_or_default();
    }
}

/// Whether the caret is inside a comment token. The half-open test matches
/// [`string_at`]: the caret at the closing end of the comment counts as inside
/// it, which for a line comment is exactly the typing position that matters.
fn comment_at(cst: &Cst, offset: TextSize) -> bool {
    cst.tokens().iter().any(|token| {
        token.kind == JsonTokenKind::Comment
            && token.range.start() < offset
            && offset <= token.range.end()
    })
}

/// The decoded text of `string` up to `offset`, computed through the
/// decoded→source map so an escape before the caret is not counted twice.
fn prefix_of(string: &StringToken, offset: TextSize) -> String {
    let decoded = &string.decoded.value;
    let mut end = 0;
    for (index, character) in decoded.char_indices() {
        let next = index + character.len_utf8();
        match string.decoded.source_at(index) {
            Some(range) if range.end() <= offset => end = next,
            _ => break,
        }
    }
    decoded[..end].to_string()
}

/// The decoded text of a bare token before the caret.
///
/// A caret can sit between the bytes of one multi-byte identifier (`名称` is a
/// single token), so the prefix stops at the last char boundary at or before
/// the offset: a completion never filters on half a character.
fn bare_prefix(cst: &Cst, range: TextRange, offset: TextSize) -> String {
    let text = cst.text();
    let start = usize::from(range.start());
    let mut end = usize::from(offset.min(range.end()));
    while end > start && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[start..end].to_string()
}

/// The leaf node whose range is exactly the token range `range`: a string,
/// a bare word or a number used as a key or as a value.
///
/// The kind is part of the match because a member whose colon and value are
/// still missing carries its key's exact range too; only the leaf is the
/// token's own node. The first match is the only match, since every token is
/// owned by exactly one node.
fn node_of_token_range(cst: &Cst, range: TextRange) -> Option<NodeId> {
    cst.nodes()
        .iter()
        .position(|node| {
            node.range == range
                && matches!(
                    node.kind,
                    CstKind::String | CstKind::Literal | CstKind::Number
                )
        })
        .map(NodeId::from_index)
}

fn is_member_key(cst: &Cst, node: NodeId) -> bool {
    let Some(parent) = cst.node(node).parent else {
        return false;
    };
    if cst.node(parent).kind != CstKind::Member {
        return false;
    }
    cst.member_key(parent) == Some(node)
}

/// The last non-trivia token that ends at or before `offset`.
fn previous_significant(cst: &Cst, offset: TextSize) -> Option<(JsonTokenKind, TextRange)> {
    cst.tokens()
        .iter()
        .rev()
        .find(|token| !token.kind.is_trivia() && token.range.end() <= offset)
        .map(|token| (token.kind, token.range))
}

/// The innermost object or array the caret is writing into.
///
/// Which of the two it is decides what the caret may be offered: an object's
/// keys or the array's next element. Treating an array element as a key
/// position is how a parent object's property list gets offered for an
/// element, which is the defect this distinction removes.
#[derive(Debug, Clone, Copy)]
enum Container {
    Object(NodeId),
    Array(NodeId),
}

/// The innermost object or array the caret is writing into.
///
/// The caret sits *after* the container's last token while the user is typing
/// (`{"a": |`), so a range containment test against the container would miss
/// exactly the case that matters. Instead the token immediately before the
/// caret is located, and its owning node's innermost object-or-array ancestor
/// is the answer: a colon belongs to a member inside an object, a comma or an
/// opening bracket belongs to the container itself.
fn enclosing_container(cst: &Cst, offset: TextSize) -> Option<Container> {
    let index = cst
        .tokens()
        .iter()
        .rposition(|token| !token.kind.is_trivia() && token.range.end() <= offset)?;
    let mut current = node_owning_token(cst, index)?;
    loop {
        match cst.node(current).kind {
            CstKind::Object => return Some(Container::Object(current)),
            CstKind::Array => return Some(Container::Array(current)),
            _ => current = cst.node(current).parent?,
        }
    }
}

/// The schema path an array-element position names: the element's own path
/// when the document already holds that element, and the array's own path
/// when it does not — the container that *does* exist. An element that is
/// still being typed has no document node, and the branch walk resolves
/// through document nodes, so claiming a schema for it would be a guess.
fn element_path(cst: &Cst, array: NodeId, offset: TextSize) -> Vec<String> {
    let mut path = cst.path_of(array).unwrap_or_default();
    let index = cst
        .array_items(array)
        .iter()
        .filter(|item| cst.node_range(**item).end() <= offset)
        .count();
    if cst.array_items(array).get(index).is_some() {
        path.push(index.to_string());
    }
    path
}

/// The node a token is a direct child of. Every token is owned by exactly one
/// node, so the first match is the only match.
fn node_owning_token(cst: &Cst, token: usize) -> Option<NodeId> {
    for (index, node) in cst.nodes().iter().enumerate() {
        let owns = node
            .children
            .iter()
            .any(|element| matches!(element, CstElement::Token(id) if id.index() == token));
        if owns {
            return Some(NodeId::from_index(index));
        }
    }
    None
}

/// The last member of `object` whose colon precedes `offset`.
fn last_member_before(cst: &Cst, object: NodeId, offset: TextSize) -> Option<NodeId> {
    let mut found = None;
    for member in cst.object_members(object) {
        let colon = colon_of(cst, member)?;
        if colon.end() <= offset {
            found = Some(member);
        }
    }
    found
}

/// The `:` token range of a member.
fn colon_of(cst: &Cst, member: NodeId) -> Option<TextRange> {
    let start = usize::from(cst.node_range(member).start());
    let end = usize::from(cst.node_range(member).end());
    cst.tokens()
        .iter()
        .find(|token| {
            token.kind == JsonTokenKind::Colon
                && start <= usize::from(token.range.start())
                && usize::from(token.range.end()) <= end
        })
        .map(|token| token.range)
}

// ---------------------------------------------------------------------------
// Completion
// ---------------------------------------------------------------------------

fn complete(
    schema: &CompiledSchema,
    cst: &Cst,
    caret: &Caret,
    limits: &ConfigLimits,
) -> CompletionOutcome {
    if caret.says_nothing {
        return CompletionOutcome::empty();
    }
    let Some(target) = resolve_path(
        Walk {
            schema,
            cst,
            limits,
        },
        &caret.path,
    ) else {
        // A path the schema does not describe: the honest answer is "nothing to
        // offer here", not a guess.
        return CompletionOutcome::empty();
    };
    let objects = target.objects(schema);
    let mut outcome = CompletionOutcome::empty();
    // An applicable branch that could not be decided means this value's property
    // list is not knowable; saying it is complete would describe a mutually
    // exclusive branch as if it applied.
    if target.branch_undecided {
        outcome.completeness = CompletionCompleteness::Truncated;
        outcome.degraded.push(Degraded::Schema {
            reason: "the schema branch that applies to this value could not be decided, \
                     so the property list may be incomplete"
                .to_string(),
        });
    }
    // A governing subschema the compiler could not build says nothing reliable
    // either: an empty list under it is "unknown", never "complete".
    if target
        .nodes
        .iter()
        .any(|id| matches!(schema.node(*id), SchemaNode::Unknown))
    {
        outcome.completeness = CompletionCompleteness::Truncated;
        outcome.degraded.push(Degraded::Schema {
            reason: "the schema that governs this value could not be compiled, \
                     so this property or value list may be incomplete"
                .to_string(),
        });
    }
    let mut items = Vec::new();
    // A pattern-only object has no finite property list; saying "nothing" would
    // be wrong, so the verdict is reported instead.
    if caret.key {
        let existing = enclosing_key_set(cst, caret, &caret.path);
        let required = required_by_dependencies(cst, &objects, target.node);
        let mut offered: BTreeSet<String> = BTreeSet::new();
        for object in &objects {
            for (name, property) in &object.properties {
                if existing.contains(name) || !offered.insert(name.clone()) {
                    continue;
                }
                let property_object = schema.object(*property);
                let is_required = objects.iter().any(|object| object.is_required(name))
                    || required.iter().any(|(_, required, _)| required == name);
                items.push(ConfigCompletion {
                    label: name.clone(),
                    kind: if is_required {
                        CompletionKind::Required
                    } else {
                        CompletionKind::Property
                    },
                    detail: property_object.map(type_summary),
                    documentation: property_object.and_then(documentation),
                    insert_text: insert_key(name, caret.quote),
                    insert_text_is_snippet: false,
                    replace: caret.replace,
                    sort_text: format!("{}{}", if is_required { "0" } else { "1" }, name),
                });
            }
        }
        if items.is_empty()
            && objects
                .iter()
                .any(|object| !object.pattern_properties.is_empty())
        {
            outcome.completeness = CompletionCompleteness::Truncated;
            outcome.degraded.push(Degraded::Schema {
                reason: "this object is described only by patternProperties, so no finite property list exists"
                    .to_string(),
            });
        }
    } else {
        for (literal, detail) in value_candidates(&objects) {
            items.push(value_completion(literal, caret, detail));
        }
    }
    if !caret.prefix.is_empty() {
        items.retain(|item| {
            item.insert_text
                .trim_matches(['"', '\''])
                .starts_with(&caret.prefix)
        });
    }
    truncate(&mut items, limits, &mut outcome);
    outcome.items = items;
    outcome
}

/// The values a value position may hold, given every schema object that applies.
///
/// A value has to satisfy *every* applicable object, so an `enum`/`const` list
/// is intersected rather than unioned: offering a value one applicable object
/// forbids would be a wrong completion. An empty intersection legitimately
/// offers nothing, because no valid value exists.
fn value_candidates(objects: &[&super::SchemaObject]) -> Vec<(String, Option<String>)> {
    let mut allowed: Option<Vec<Value>> = None;
    for object in objects {
        // Every membership claim of every applicable object narrows the set:
        // an object declaring both `enum` and `const` contributes its enum list
        // and its const, and only a value present in both satisfies the schema.
        let mut memberships: Vec<Vec<Value>> = Vec::new();
        if !object.enum_values.is_empty() {
            memberships.push(object.enum_values.clone());
        }
        if let Some(value) = &object.const_value {
            memberships.push(vec![value.clone()]);
        }
        for membership in memberships {
            allowed = Some(match allowed {
                Some(existing) => intersect_values(&existing, &membership),
                None => membership,
            });
        }
    }
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    let mut push = |literal: String, detail: &str| {
        if !out.iter().any(|(seen, _)| seen == &literal) {
            out.push((literal, Some(detail.to_string())));
        }
    };
    if let Some(allowed) = &allowed {
        for value in allowed {
            // A value that comes from a `const` anywhere in the applicable set
            // is described as one; otherwise it is an `enum` member.
            let constant = objects.iter().any(|object| {
                object
                    .const_value
                    .as_ref()
                    .is_some_and(|constant| scalar_equals(constant, value))
            });
            push(
                literal_for(value),
                if constant { "constant" } else { "enum value" },
            );
        }
        return out;
    }
    let boolean_only = objects
        .iter()
        .all(|object| object.types.is_empty() || object.types == [SchemaType::Boolean])
        && objects
            .iter()
            .any(|object| object.types == [SchemaType::Boolean]);
    if boolean_only {
        push("true".to_string(), "boolean");
        push("false".to_string(), "boolean");
    }
    // Annotations are suggestions, not constraints: a `default` or an `example`
    // from any applicable object is worth offering, and a value the user does
    // not pick is validated normally.
    for object in objects {
        for example in object.examples.iter().take(8) {
            push(literal_for(example), "example");
        }
        if let Some(default) = &object.default {
            push(literal_for(default), "default value");
        }
    }
    out
}

/// The values both lists allow, compared the way JSON Schema compares them.
fn intersect_values(left: &[Value], right: &[Value]) -> Vec<Value> {
    left.iter()
        .filter(|value| right.iter().any(|other| scalar_equals(value, other)))
        .cloned()
        .collect()
}

fn truncate(
    items: &mut Vec<ConfigCompletion>,
    limits: &ConfigLimits,
    outcome: &mut CompletionOutcome,
) {
    if items.len() > limits.max_completions {
        items.truncate(limits.max_completions);
        outcome.completeness = CompletionCompleteness::Truncated;
        outcome.degraded.push(Degraded::Budget {
            what: "completion",
            limit: limits.max_completions,
        });
    }
}

/// The text a property-name completion inserts.
///
/// Inside an existing string the quotes are already in the document and outside
/// the replaced content range, so only the name's own bytes are inserted (and
/// escaped for that quote). At a bare position the completion supplies the
/// quotes itself.
fn insert_key(name: &str, quote: Option<char>) -> String {
    match quote {
        Some(quote) => escape_string(name, quote),
        None => format!("\"{}\"", escape_string(name, '"')),
    }
}

fn value_completion(literal: String, caret: &Caret, detail: Option<String>) -> ConfigCompletion {
    let insert_text = match caret.quote {
        // The quotes are already in the document and outside the replaced
        // range, so only the content is inserted, escaped for that quote.
        Some(quote) => escape_string(literal.trim_matches(['"', '\'']), quote),
        None => literal.clone(),
    };
    ConfigCompletion {
        label: literal.clone(),
        kind: CompletionKind::EnumMember,
        detail,
        documentation: None,
        insert_text: insert_text.clone(),
        insert_text_is_snippet: false,
        replace: caret.replace,
        sort_text: format!("2{literal}"),
    }
}

/// The keys already present in the object the caret completes into, excluding
/// the member the caret itself is inside.
fn enclosing_key_set(cst: &Cst, caret: &Caret, path: &[String]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let Some(object) = node_at_path(cst, path) else {
        return keys;
    };
    if cst.node(object).kind != CstKind::Object {
        return keys;
    }
    let editing = cst
        .node_at(caret.replace.start())
        .and_then(|node| cst.node(node).parent)
        .filter(|parent| cst.node(*parent).kind == CstKind::Member);
    for member in cst.object_members(object) {
        if Some(member) == editing {
            continue;
        }
        if let Some(key) = cst.member_key(member).and_then(|key| cst.key_text(key)) {
            keys.insert(key);
        }
    }
    keys
}

/// Resolve a key path from the root value, following both object members and
/// array elements. [`Cst::value_at_path`] deliberately follows only members;
/// this one is the schema-path walker, where an array index is a segment.
fn node_at_path(cst: &Cst, path: &[String]) -> Option<NodeId> {
    let mut current = cst.root_value()?;
    for segment in path {
        current = match cst.node(current).kind {
            CstKind::Object => {
                let member = cst.member(current, segment)?;
                cst.member_value(member)?
            }
            CstKind::Array => {
                let index = segment.parse::<usize>().ok()?;
                *cst.array_items(current).get(index)?
            }
            _ => return None,
        };
    }
    Some(current)
}

// ---------------------------------------------------------------------------
// Hover
// ---------------------------------------------------------------------------

/// Hover for the property or value under the caret.
///
/// The answer is the node's reader-facing content only: title, type summary,
/// description, value constraints, enumerated/default/constant values and the
/// deprecation note. It carries no schema provenance trailer. The identity that
/// used to be appended here ([`SchemaIdentity::provenance`]) still exists and
/// still feeds the diagnostic `resultId`; hover simply does not render it.
///
/// # What the body carries, and why it is not cut
///
/// The body is the node's whole reader-facing content in reading order: the
/// title, the type summary, the description, **every** enumerated value, the
/// default and the deprecation note, with nothing dropped from the tail. It is
/// deliberately not truncated. A fixed prefix budget used to cut the body at
/// `max_hover_bytes`, which lost `Default:`/`_Deprecated._` behind the cut and
/// could leave the Markdown half-written; the reader could not tell a complete
/// answer from a cut one. What bounds the answer now is what bounds the schema
/// itself — the schema document's byte limit
/// ([`crate::base_db::MAX_INPUT_FILE_BYTES`]) and the node budget the registry
/// compiles under — so hover returns the node that was parsed rather than a
/// fixed prefix of it. Scrolling is the client's business.
///
/// A literal the reader can type is rendered as a CommonMark code span
/// ([`code_span`]); prose is not. A node whose body ends up empty answers
/// `None`, never an empty hover.
fn hover(
    schema: &CompiledSchema,
    cst: &Cst,
    caret: &Caret,
    limits: &ConfigLimits,
) -> Option<HoverOutcome> {
    if caret.says_nothing {
        return None;
    }
    let mut path = caret.path.clone();
    if caret.key
        && let Some(name) = &caret.key_name
    {
        path.push(name.clone());
    }
    let target = resolve_path(
        Walk {
            schema,
            cst,
            limits,
        },
        &path,
    )?;
    // The description is assembled from every schema object that applies to the
    // value, so an `allOf` member or the selected `if` branch contributes its
    // title, description and default. An undecided branch contributes nothing,
    // which is what keeps hover from describing a mutually exclusive branch.
    let objects = target.objects(schema);
    if objects.is_empty() {
        return None;
    }
    let mut markdown = String::new();
    if let Some(title) = objects.iter().find_map(|object| object.title.as_deref()) {
        markdown.push_str(&format!("**{title}**\n\n"));
    }
    let types = objects
        .iter()
        .find(|object| !object.types.is_empty())
        .map(|object| type_summary(object))
        .unwrap_or_default();
    if !types.is_empty() {
        markdown.push_str(&format!("`{types}`\n\n"));
    }
    if let Some(description) = objects
        .iter()
        .find_map(|object| object.description.as_deref())
    {
        markdown.push_str(description);
        markdown.push_str("\n\n");
    }
    // Value constraints, aggregated across every applicable schema object:
    // a value has to satisfy **all** of them, so a numeric/length/items/
    // property bound is the intersection (the tightest lower and the tightest
    // upper the applicable set declares) rather than the first object's, and
    // the selected conditional branch is included while the rejected branch
    // contributes nothing. Each line names a keyword the schema actually
    // declares; nothing here is inferred from the document. A pattern whose
    // regex the engine could not build is still shown, but marked as not
    // enforced — never silently dropped as if matched, never presented as a
    // definite constraint.
    if let Some(line) = range_line(&objects) {
        markdown.push_str(&line);
        markdown.push('\n');
        markdown.push('\n');
    }
    if let Some(line) = multiple_of_line(&objects) {
        markdown.push_str(&line);
        markdown.push_str("\n\n");
    }
    if let Some(line) = length_line(&objects) {
        markdown.push_str(&line);
        markdown.push_str("\n\n");
    }
    for line in pattern_lines(&objects) {
        markdown.push_str(&line);
        markdown.push_str("\n\n");
    }
    if let Some(line) = items_line(&objects) {
        markdown.push_str(&line);
        markdown.push_str("\n\n");
    }
    if objects.iter().any(|object| object.unique_items) {
        markdown.push_str("Items must be unique\n\n");
    }
    if let Some(line) = properties_line(&objects) {
        markdown.push_str(&line);
        markdown.push_str("\n\n");
    }
    if let Some(line) = required_line(&objects) {
        markdown.push_str(&line);
        markdown.push_str("\n\n");
    }
    // Enum candidates narrowed across every applicable object that declares
    // one: a value has to be in every enumerated set at once, so `allOf` does
    // not take only the first object's list.
    let allowed = allowed_values(&objects);
    if !allowed.is_empty() {
        // Every value the schema enumerates, in schema order: the list is the
        // node's own declared content, bounded by the schema document, so a
        // reader-requested hover does not drop the tail of it. Each value is a
        // code span because it is a literal the reader can type, and the span
        // keeps the ASCII `"` visible rather than letting a client's smart
        // punctuation rewrite prose.
        let values: Vec<String> = allowed
            .iter()
            .map(|value| code_span(&literal_for(value)))
            .collect();
        markdown.push_str(&format!("Allowed: {}\n\n", values.join(", ")));
    }
    if let Some(line) = const_line(&objects) {
        markdown.push_str(&line);
        markdown.push_str("\n\n");
    }
    if let Some(default) = objects.iter().find_map(|object| object.default.as_ref()) {
        markdown.push_str(&format!(
            "Default: {}\n\n",
            code_span(&literal_for(default))
        ));
    }
    if objects.iter().any(|object| object.deprecated) {
        markdown.push_str("_Deprecated._\n\n");
    }
    // A conditional that declared a branch it could not decide: hover does not
    // claim the branch's constraints, and it says so — the reader can tell
    // "the schema does not constrain this" from "one applicable branch is
    // unknown" instead of being handed a partial answer presented as complete.
    if target.branch_undecided {
        markdown.push_str("_A conditional branch could not be decided; constraints from that branch are not shown._\n\n");
    }
    // No body, no hover. This is the guard that keeps a node whose only
    // rendered fact would have been the removed provenance trailer from
    // answering with empty or whitespace Markdown.
    if markdown.trim().is_empty() {
        return None;
    }
    Some(HoverOutcome {
        markdown,
        range: caret.hover_range,
    })
}

/// Render one f64 with the least invention that still reads: an integral
/// value keeps no `.0` tail (a JSON `1` stays `1`, not `1.0`), and a
/// non-integral value uses Rust's default which round-trips the source.
fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.is_finite() {
        format!("{}", value as i128)
    } else {
        format!("{value}")
    }
}

/// The effective numeric range every applicable object jointly declares.
///
/// Lower bound: the tightest (largest) `minimum`/`exclusiveMinimum`; when two
/// applicable objects declare the same value at the same boundary, the
/// exclusive form is the tighter one and wins. Upper bound: the tightest
/// (smallest) `maximum`/`exclusiveMaximum`; same tie-break. Bracket notation
/// names exclusivity explicitly so a reader never mistakes `(` for a rounding
/// or a display artefact.
fn range_line(objects: &[&super::SchemaObject]) -> Option<String> {
    let lower = objects
        .iter()
        .filter_map(|object| object.minimum)
        .max_by(|a, b| {
            a.value
                .partial_cmp(&b.value)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.exclusive.cmp(&b.exclusive))
        });
    let upper = objects
        .iter()
        .filter_map(|object| object.maximum)
        .min_by(|a, b| {
            a.value
                .partial_cmp(&b.value)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.exclusive.cmp(&a.exclusive))
        });
    match (lower, upper) {
        (None, None) => None,
        (Some(lo), Some(hi)) => Some(format!(
            "Range: {}{}, {}{}",
            if lo.exclusive { "(" } else { "[" },
            format_number(lo.value),
            format_number(hi.value),
            if hi.exclusive { ")" } else { "]" },
        )),
        (Some(lo), None) => Some(format!(
            "Range: {} {}",
            if lo.exclusive { ">" } else { ">=" },
            format_number(lo.value),
        )),
        (None, Some(hi)) => Some(format!(
            "Range: {} {}",
            if hi.exclusive { "<" } else { "<=" },
            format_number(hi.value),
        )),
    }
}

/// Every `multipleOf` the applicable objects name, de-duplicated.
///
/// A value must be a multiple of all of them at once; showing each source
/// fact is honest and lets a reader combine them rather than guessing whether
/// a hidden `allOf` narrowed the set further.
fn multiple_of_line(objects: &[&super::SchemaObject]) -> Option<String> {
    let mut seen: Vec<f64> = Vec::new();
    for object in objects {
        if let Some(value) = object.multiple_of
            && !seen.iter().any(|known| known == &value)
        {
            seen.push(value);
        }
    }
    if seen.is_empty() {
        return None;
    }
    let parts: Vec<String> = seen.iter().copied().map(format_number).collect();
    Some(format!("Multiple of: {}", parts.join(", ")))
}

/// The effective string length the applicable objects jointly declare,
/// labelled with its unit.
fn length_line(objects: &[&super::SchemaObject]) -> Option<String> {
    let min = objects.iter().filter_map(|object| object.min_length).max();
    let max = objects.iter().filter_map(|object| object.max_length).min();
    match (min, max) {
        (None, None) => None,
        (Some(a), Some(b)) if a == b => Some(format!("Length: {a} characters")),
        (Some(a), Some(b)) => Some(format!("Length: {a} to {b} characters")),
        (Some(a), None) => Some(format!("Length: at least {a} characters")),
        (None, Some(b)) => Some(format!("Length: at most {b} characters")),
    }
}

/// The `pattern` lines the applicable objects declare.
///
/// Each unique source is named once. When its regex could not be built, the
/// line says so explicitly: the reader sees the pattern the schema declares,
/// but the hover does not present it as a constraint this engine enforces.
/// Never silently dropped, never falsely claimed.
fn pattern_lines(objects: &[&super::SchemaObject]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for object in objects {
        let Some(pattern) = &object.pattern else {
            continue;
        };
        if seen.iter().any(|known| known == &pattern.source) {
            continue;
        }
        seen.push(pattern.source.clone());
        if pattern.is_compiled() {
            out.push(format!("Pattern: `{}`", pattern.source));
        } else {
            out.push(format!(
                "Pattern: `{}` (declared, not enforced by this engine)",
                pattern.source
            ));
        }
    }
    out
}

/// The effective array length the applicable objects jointly declare.
fn items_line(objects: &[&super::SchemaObject]) -> Option<String> {
    let min = objects.iter().filter_map(|object| object.min_items).max();
    let max = objects.iter().filter_map(|object| object.max_items).min();
    match (min, max) {
        (None, None) => None,
        (Some(a), Some(b)) if a == b => Some(format!("Items: exactly {a}")),
        (Some(a), Some(b)) => Some(format!("Items: {a} to {b}")),
        (Some(a), None) => Some(format!("Items: at least {a}")),
        (None, Some(b)) => Some(format!("Items: at most {b}")),
    }
}

/// The effective object property count the applicable objects jointly declare.
fn properties_line(objects: &[&super::SchemaObject]) -> Option<String> {
    let min = objects
        .iter()
        .filter_map(|object| object.min_properties)
        .max();
    let max = objects
        .iter()
        .filter_map(|object| object.max_properties)
        .min();
    match (min, max) {
        (None, None) => None,
        (Some(a), Some(b)) if a == b => Some(format!("Properties: exactly {a}")),
        (Some(a), Some(b)) => Some(format!("Properties: {a} to {b}")),
        (Some(a), None) => Some(format!("Properties: at least {a}")),
        (None, Some(b)) => Some(format!("Properties: at most {b}")),
    }
}

/// The union of every `required` list across the applicable objects.
///
/// A key that any applicable object requires is required of the value, so the
/// set is a union; naming it lets a reader see the mandatory keys even when
/// the schema gave no prose description.
fn required_line(objects: &[&super::SchemaObject]) -> Option<String> {
    let mut names: Vec<&str> = Vec::new();
    for object in objects {
        for name in &object.required {
            if !names.contains(&name.as_str()) {
                names.push(name.as_str());
            }
        }
    }
    if names.is_empty() {
        return None;
    }
    let parts: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    Some(format!("Required: {}", parts.join(", ")))
}

/// Enum values narrowed by every applicable object that declares one.
///
/// A value has to appear in **every** enumerated set the applicable schema
/// names, so an `allOf` contributes an intersection — the first object's list
/// alone would over-report the domain.
fn allowed_values(objects: &[&super::SchemaObject]) -> Vec<Value> {
    let mut acc: Option<Vec<Value>> = None;
    for object in objects {
        if object.enum_values.is_empty() {
            continue;
        }
        acc = Some(match acc {
            None => object.enum_values.clone(),
            Some(existing) => intersect_values(&existing, &object.enum_values),
        });
    }
    acc.unwrap_or_default()
}

/// Every `const` value the applicable objects name, de-duplicated by their
/// literal form. A value must equal each of them at once, and showing all of
/// them is honest when two objects disagree (no value satisfies both).
fn const_line(objects: &[&super::SchemaObject]) -> Option<String> {
    let mut seen: Vec<String> = Vec::new();
    for object in objects {
        let Some(constant) = &object.const_value else {
            continue;
        };
        let literal = literal_for(constant);
        if !seen.iter().any(|known| known == &literal) {
            seen.push(literal);
        }
    }
    if seen.is_empty() {
        return None;
    }
    let parts: Vec<String> = seen.iter().map(|literal| code_span(literal)).collect();
    Some(format!("Constant: {}", parts.join(", ")))
}

fn type_summary(object: &super::SchemaObject) -> String {
    object
        .types
        .iter()
        .map(|ty| ty.name())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// How many enumerated values one **diagnostic** message names before it says
/// how many it left out.
///
/// A hover is a reader-requested view of one schema node, so it returns every
/// value; a diagnostic is server-pushed and one message must stay readable even
/// for a schema that enumerates thousands of values. The bound therefore stays,
/// but it is no longer silent: the message carries the count of the values it
/// did not name.
const MAX_DIAGNOSTIC_ENUM_VALUES: usize = 16;

/// The enumerated values one `schema-enum` message names: the first
/// [`MAX_DIAGNOSTIC_ENUM_VALUES`] literals in schema order, followed by an
/// explicit `… and <n> more` when the schema enumerates more, so a bounded
/// message never reads as the whole set.
fn enumerated_values(object: &super::SchemaObject) -> String {
    let mut shown: Vec<String> = object
        .enum_values
        .iter()
        .take(MAX_DIAGNOSTIC_ENUM_VALUES)
        .map(literal_for)
        .collect();
    let omitted = object
        .enum_values
        .len()
        .saturating_sub(MAX_DIAGNOSTIC_ENUM_VALUES);
    if omitted > 0 {
        shown.push(format!("… and {omitted} more"));
    }
    shown.join(", ")
}

fn documentation(object: &super::SchemaObject) -> Option<String> {
    object.description.clone()
}

/// One document node a key path names, and the schema nodes that govern it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedPath {
    /// The document node the path names.
    node: NodeId,
    /// Every schema node whose own constraints apply to `node`, in the order the
    /// shared branch walk produced them: the node the path resolved to first,
    /// then its `allOf` members, its selected conditional branch and its
    /// applicable schema-form dependencies.
    nodes: Vec<SchemaNodeId>,
    /// A conditional on the way declared a branch that could not be decided, so
    /// no consumer may claim a complete answer for this value.
    branch_undecided: bool,
}

impl ResolvedPath {
    /// The applicable schema objects, in the walk's order.
    fn objects<'a>(&self, schema: &'a CompiledSchema) -> Vec<&'a super::SchemaObject> {
        self.nodes
            .iter()
            .filter_map(|id| schema.object(*id))
            .collect()
    }
}

/// Resolve a key path against a compiled schema *and* a document, following
/// `properties`, `patternProperties`, array `items`, and the branch facts that
/// apply to each value on the way.
///
/// The document is needed because `if`/`then`/`else` and property-triggered
/// dependencies are decided by the value, not by the path: hover and completion
/// must read the same decision validation does, or they would describe a
/// mutually exclusive branch as if it applied.
fn resolve_path(walk: Walk<'_>, path: &[String]) -> Option<ResolvedPath> {
    let mut node = walk.cst.root_value()?;
    let mut start = walk.schema.root();
    let mut branch_undecided = false;
    for segment in path {
        let (child, target, undecided) = descend(walk, node, start, segment)?;
        node = child;
        start = target;
        branch_undecided |= undecided;
    }
    let mut flags = ProbeFlags::default();
    let nodes = applicable_nodes(walk, &[], start, node, 0, &mut flags)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    branch_undecided |= flags.branch_undecided;
    Some(ResolvedPath {
        node,
        nodes,
        branch_undecided,
    })
}

/// The document node and the schema node for one path segment, seen through the
/// schema objects that apply to `node`.
///
/// The first applicable object that declares the segment wins, so a branch can
/// only contribute a property that the *selected* branch declares; a property
/// that only an unselected — or undecided — branch declares is not found, and
/// the caller answers "nothing here" instead of guessing. The third value says
/// whether a conditional on `node` declared a branch it could not decide.
fn descend(
    walk: Walk<'_>,
    node: NodeId,
    start: SchemaNodeId,
    segment: &str,
) -> Option<(NodeId, SchemaNodeId, bool)> {
    let mut flags = ProbeFlags::default();
    let applicable: Vec<SchemaNodeId> = applicable_nodes(walk, &[], start, node, 0, &mut flags)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let undecided = flags.branch_undecided;
    match walk.cst.node(node).kind {
        CstKind::Object => {
            let member = walk.cst.member(node, segment)?;
            let value = walk.cst.member_value(member)?;
            for id in applicable {
                let Some(object) = walk.schema.object(id) else {
                    continue;
                };
                if let Some(target) = object.property(segment) {
                    return Some((value, target, undecided));
                }
                match pattern_property(object, segment) {
                    // A matched pattern schema definitely applies, with or
                    // without an unevaluable sibling, so the hover/completion
                    // walk may descend into it; `Uncertain` claims nothing.
                    PatternPropertyMatch::Matched(target)
                    | PatternPropertyMatch::MatchedUncertain(target) => {
                        return Some((value, target, undecided));
                    }
                    PatternPropertyMatch::NotMatched | PatternPropertyMatch::Uncertain => {}
                }
            }
            None
        }
        CstKind::Array => {
            let index = segment.parse::<usize>().ok()?;
            let value = *walk.cst.array_items(node).get(index)?;
            for id in applicable {
                let Some(object) = walk.schema.object(id) else {
                    continue;
                };
                match &object.items {
                    Items::Single(item) => return Some((value, *item, undecided)),
                    Items::Tuple {
                        prefix,
                        additional,
                        additional_denied,
                    } => {
                        if let Some(item) = prefix.get(index) {
                            return Some((value, *item, undecided));
                        }
                        if let Some(item) = additional {
                            return Some((value, *item, undecided));
                        }
                        if *additional_denied {
                            return None;
                        }
                    }
                    Items::Unspecified => {}
                }
            }
            None
        }
        _ => None,
    }
}

/// The result of matching a property name against `patternProperties`.
///
/// A pattern that could not be compiled (look-around, over budget, …) makes the
/// match uncertain: the caller must neither claim a match nor treat the name as
/// unmatched, because doing the latter would turn a degraded constraint into a
/// false "additional property" violation. Uncertainty also propagates through
/// [`ProbeFlags::unknown_seen`] so a boolean probe that rests on these
/// constraints (an `if` condition, `not`, `contains`, `anyOf`/`oneOf`) reports
/// "I could not decide" instead of claiming an empty-diagnostic match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatternPropertyMatch {
    /// A pattern matched, and every pattern was evaluated conclusively; the
    /// associated schema fully answers for the name.
    Matched(SchemaNodeId),
    /// A pattern matched, but another pattern could not be evaluated: the
    /// associated schema applies, yet it is not the whole answer, because the
    /// unevaluated pattern's schema may apply to the same name as well.
    MatchedUncertain(SchemaNodeId),
    /// No pattern matched, and every pattern was evaluated conclusively.
    NotMatched,
    /// At least one pattern could not be evaluated and none matched; the name
    /// may or may not belong to a pattern property.
    Uncertain,
}

fn pattern_property(object: &super::SchemaObject, name: &str) -> PatternPropertyMatch {
    let mut uncertain = false;
    let mut matched: Option<SchemaNodeId> = None;
    for (pattern, id) in &object.pattern_properties {
        match pattern.is_match(name) {
            Some(true) => {
                // Declaration order decides which matched schema answers, as
                // before; the scan continues only to learn whether a later
                // pattern is also unevaluable.
                if matched.is_none() {
                    matched = Some(*id);
                }
            }
            Some(false) => {}
            None => uncertain = true,
        }
    }
    match (matched, uncertain) {
        (Some(target), false) => PatternPropertyMatch::Matched(target),
        (Some(target), true) => PatternPropertyMatch::MatchedUncertain(target),
        (None, true) => PatternPropertyMatch::Uncertain,
        (None, false) => PatternPropertyMatch::NotMatched,
    }
}

/// The `dependencies`/`dependentRequired` obligations the properties present in
/// `node` create.
///
/// Each entry is `(triggering property, required property, the trigger key's
/// range)`. Validation reports one diagnostic per entry and completion marks
/// the same names as required, so the two can never disagree about what a
/// present property makes mandatory.
fn required_by_dependencies(
    cst: &Cst,
    objects: &[&super::SchemaObject],
    node: NodeId,
) -> Vec<(String, String, TextRange)> {
    let mut out = Vec::new();
    for object in objects {
        for dependency in &object.property_dependencies {
            let Some(trigger) = cst.member(node, &dependency.property) else {
                continue;
            };
            let range = cst
                .member_key(trigger)
                .map(|key| cst.node_range(key))
                .unwrap_or_else(|| cst.node_range(node));
            for required in &dependency.requires {
                if cst.member(node, required).is_none() {
                    out.push((dependency.property.clone(), required.clone(), range));
                }
            }
        }
    }
    out
}

fn escape_string(value: &str, quote: char) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' if quote == '"' => out.push_str("\\\""),
            '\'' if quote == '\'' => out.push_str("\\'"),
            other => out.push(other),
        }
    }
    out
}

/// A JSON5 literal for a schema-provided value.
fn literal_for(value: &Value) -> String {
    match value {
        Value::String(text) => format!("\"{}\"", escape_string(text, '"')),
        other => other.to_string(),
    }
}

/// Wrap one literal in a CommonMark code span that reproduces it byte for byte.
///
/// The fence is one backtick longer than the longest run of backticks inside
/// the literal, so a value that itself contains a backtick cannot close the
/// span early (CommonMark §6.1). One space is added immediately inside each
/// fence in exactly two cases: when the literal starts or ends with a backtick
/// (that boundary backtick would otherwise merge with the fence into one
/// longer delimiter run, which is neither a valid opener nor a valid closer),
/// and when it both starts and ends with a space (CommonMark removes one space
/// from each end of such content, so the padding is what gets stripped and the
/// rendered text keeps the literal's own spaces). A literal of nothing but
/// spaces is never padded, because CommonMark does not strip all-space
/// content.
///
/// The literal is never empty: every caller passes [`literal_for`] output,
/// which is at least one byte, and CommonMark has no code-span spelling for
/// empty content. [`code_span`] therefore asserts the precondition in debug
/// builds rather than returning markdown that would not render.
///
/// Everything else — `"`, `\`, `*`, `_`, `[`, `<`, Unicode — is literal inside
/// a code span, so no additional escaping is applied and no Markdown rule can
/// interpret it. [`literal_for`] has already escaped control characters and the
/// embedding quote, so the input is a single line.
fn code_span(literal: &str) -> String {
    debug_assert!(
        !literal.is_empty(),
        "a code span cannot reproduce empty content byte for byte"
    );
    let longest_run = literal
        .chars()
        .fold((0usize, 0usize), |(longest, run), character| {
            if character == '`' {
                (longest.max(run + 1), run + 1)
            } else {
                (longest, 0)
            }
        })
        .0;
    let fence = "`".repeat(longest_run + 1);
    let boundary_backtick = literal.starts_with('`') || literal.ends_with('`');
    let padded_spaces = literal.starts_with(' ')
        && literal.ends_with(' ')
        && literal.chars().any(|character| character != ' ');
    if boundary_backtick || padded_spaces {
        format!("{fence} {literal} {fence}")
    } else {
        format!("{fence}{literal}{fence}")
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

struct Validator<'a> {
    schema: &'a CompiledSchema,
    cst: &'a Cst,
    limits: &'a ConfigLimits,
    diagnostics: Vec<ConfigDiagnostic>,
    truncated: bool,
    /// What the walk could not decide; reported once by [`validate`].
    flags: ProbeFlags,
    /// The `(schema node, document node)` pairs on the current descent. A pair
    /// seen twice on one path is a schema cycle applied to the same value, and
    /// re-checking it can neither change the verdict nor terminate; combinators
    /// such as `{"allOf":[{"$ref":"#"}]}` would otherwise recurse until the
    /// depth cap.
    path: Vec<(SchemaNodeId, NodeId)>,
    /// Whether this validator only answers "does this match?" instead of
    /// reporting violations.
    ///
    /// A boolean probe — the `if` condition and the `anyOf`/`oneOf`/`not`/
    /// `contains` subschemas — decides on assertion failures alone.
    /// Annotation-style hints such as `deprecated` (draft 2020-12 §9.3, a
    /// metadata annotation, not an assertion) are suppressed at the source here
    /// so they can never flip an empty-diagnostics match check; every real
    /// diagnostic keeps flowing so budget, cycle and unknown fail-closed
    /// behaviour is unchanged.
    boolean_probe: bool,
}

/// What a walk or a boolean probe could not decide.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ProbeFlags {
    /// The nesting cap was reached.
    depth_truncated: bool,
    /// A schema cycle was cut short, making at least one check inconclusive.
    cycle_skipped: bool,
    /// A subschema the compiler degraded ([`SchemaNode::Unknown`]) was reached:
    /// neither a violation nor a match may be claimed for it.
    unknown_seen: bool,
    /// An `if`/`then`/`else` that declares a branch could not be decided, so no
    /// branch was applied.
    branch_undecided: bool,
}

impl ProbeFlags {
    fn merge(&mut self, other: ProbeFlags) {
        self.depth_truncated |= other.depth_truncated;
        self.cycle_skipped |= other.cycle_skipped;
        self.unknown_seen |= other.unknown_seen;
        self.branch_undecided |= other.branch_undecided;
    }

    /// Whether the walk stopped before it could decide anything.
    const fn is_inconclusive(self) -> bool {
        self.depth_truncated || self.cycle_skipped || self.unknown_seen
    }
}

/// The verdict of a boolean-only sub-validation, where "I could not decide" is
/// a third answer rather than a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchOutcome {
    Matched,
    Failed,
    /// A cycle or a budget stopped the probe before it could decide.
    Unknown,
}

/// Which branch of an `if`/`then`/`else` applies to one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConditionalBranch {
    /// The `if` matched: `then` applies.
    Then,
    /// The `if` definitively failed: `else` applies.
    Else,
    /// There is no usable `if`, or the probe was inconclusive. Callers must
    /// claim neither branch.
    Undecided,
}

/// The nesting cap every schema walk in this module shares.
fn max_nesting(limits: &ConfigLimits) -> usize {
    limits.max_ref_depth.saturating_mul(8).max(64)
}

/// The three inputs every schema walk needs, so passing them stays readable.
#[derive(Debug, Clone, Copy)]
struct Walk<'a> {
    schema: &'a CompiledSchema,
    cst: &'a Cst,
    limits: &'a ConfigLimits,
}

/// A validator with no diagnostic sink that inherits `path`.
///
/// A boolean probe must not report the diagnostics it discovers; it only needs
/// to know whether there were any, and whether the walk was inconclusive.
/// Annotation-style hints (`deprecated`) are not assertions, so the probe
/// suppresses them at the source: no warning may flip the boolean result of an
/// `if`/`then`/`else`, `anyOf`, `oneOf`, `not` or `contains` decision.
fn probe_validator<'a>(walk: Walk<'a>, path: &[(SchemaNodeId, NodeId)]) -> Validator<'a> {
    Validator {
        schema: walk.schema,
        cst: walk.cst,
        limits: walk.limits,
        diagnostics: Vec::new(),
        truncated: false,
        flags: ProbeFlags::default(),
        path: path.to_vec(),
        boolean_probe: true,
    }
}

/// The schema nodes whose own constraints apply to `node`, starting from
/// `start`.
///
/// This is the **one** place a schema branch is decided. The walk collects the
/// closure of:
///
/// - `start` itself;
/// - every `allOf` member, transitively;
/// - the `then`/`else` branch selected by a decided `if`;
/// - every schema-form `dependencies`/`dependentSchemas` clause whose trigger
///   property is present in `node`.
///
/// `anyOf`, `oneOf` and `not` are *not* part of the closure: they are decided
/// by probing, and only a definite failure or match is reported.
///
/// `path` is the caller's descent. A pair already on it is a cycle and is cut
/// short, exactly as [`Validator::validate_node`] cuts it. `undecided` is armed
/// when a conditional that declares a branch could not be decided.
fn applicable_nodes(
    walk: Walk<'_>,
    path: &[(SchemaNodeId, NodeId)],
    start: SchemaNodeId,
    node: NodeId,
    depth: usize,
    flags: &mut ProbeFlags,
) -> Vec<(SchemaNodeId, usize)> {
    let mut seen: BTreeSet<(usize, usize)> = path
        .iter()
        .map(|(id, node)| (id.index(), node.index()))
        .collect();
    let mut queue: VecDeque<(SchemaNodeId, usize)> = VecDeque::new();
    let mut out = Vec::new();
    queue.push_back((start, depth));
    while let Some((id, depth)) = queue.pop_front() {
        if !seen.insert((id.index(), node.index())) {
            flags.cycle_skipped = true;
            continue;
        }
        if depth > max_nesting(walk.limits) {
            flags.depth_truncated = true;
            continue;
        }
        out.push((id, depth));
        let Some(object) = walk.schema.object(id) else {
            // `Any`, `Deny` and `Unknown` carry no subschemas; the caller
            // decides what each of them means.
            continue;
        };
        for member in &object.all_of {
            queue.push_back((*member, depth + 1));
        }
        if let Some(conditional) = &object.conditional {
            // The condition is probed with `(id, node)` on its own path, so a
            // conditional that reaches itself is a cycle — inconclusive — rather
            // than a descent to the depth cap that would then default to
            // "matched" and report the wrong branch.
            let mut probe_path = path.to_vec();
            probe_path.push((id, node));
            let (branch, branch_flags) = conditional_branch(walk, &probe_path, object, node, depth);
            flags.merge(branch_flags);
            let chosen = match branch {
                ConditionalBranch::Then => conditional.then,
                ConditionalBranch::Else => conditional.els,
                ConditionalBranch::Undecided => {
                    // A bare `if` with no branch is a no-op; only a conditional
                    // that declares one can leave an answer incomplete.
                    flags.branch_undecided |= conditional.has_branch();
                    None
                }
            };
            if let Some(chosen) = chosen {
                queue.push_back((chosen, depth + 1));
            }
        }
        for (property, subschema) in &object.schema_dependencies {
            if walk.cst.member(node, property).is_some() {
                queue.push_back((*subschema, depth + 1));
            }
        }
    }
    out
}

/// The one place `if`/`then`/`else` is decided.
///
/// The probe inherits the caller's descent, so a condition that recurses into
/// itself is inconclusive rather than infinite, and a condition that reaches a
/// degraded subschema is inconclusive rather than a false match.
fn conditional_branch(
    walk: Walk<'_>,
    path: &[(SchemaNodeId, NodeId)],
    object: &super::SchemaObject,
    node: NodeId,
    depth: usize,
) -> (ConditionalBranch, ProbeFlags) {
    let Some(conditional) = object.conditional else {
        return (ConditionalBranch::Undecided, ProbeFlags::default());
    };
    let mut probe = probe_validator(walk, path);
    probe.validate_node(conditional.condition, node, depth + 1, None);
    let flags = probe.flags;
    if flags.is_inconclusive() || probe.truncated {
        return (ConditionalBranch::Undecided, flags);
    }
    if probe.diagnostics.is_empty() {
        (ConditionalBranch::Then, flags)
    } else {
        (ConditionalBranch::Else, flags)
    }
}

impl<'a> Validator<'a> {
    /// The bundle of inputs this validator was built with.
    fn walk(&self) -> Walk<'a> {
        Walk {
            schema: self.schema,
            cst: self.cst,
            limits: self.limits,
        }
    }

    fn push(
        &mut self,
        range: TextRange,
        severity: DiagnosticSeverity,
        code: &'static str,
        message: impl Into<String>,
    ) {
        if self.diagnostics.len() >= self.limits.max_diagnostics {
            self.truncated = true;
            return;
        }
        self.diagnostics.push(ConfigDiagnostic::new(
            range, severity, code, message, "schema",
        ));
    }

    fn validate_node(
        &mut self,
        id: SchemaNodeId,
        node: NodeId,
        depth: usize,
        property: Option<&str>,
    ) {
        if depth > max_nesting(self.limits) {
            self.flags.depth_truncated = true;
            return;
        }
        // A `(schema node, document node)` pair already on this descent is a
        // cycle. Re-validating it cannot change the verdict and, for a
        // `$ref`/combinator cycle, would only stop at the depth cap.
        if self.path.contains(&(id, node)) {
            self.flags.cycle_skipped = true;
            return;
        }
        // One fact, computed once and read by validation, completion and hover:
        // which subschemas apply to this value.
        let members = {
            let mut flags = ProbeFlags::default();
            let members = applicable_nodes(self.walk(), &self.path, id, node, depth, &mut flags);
            self.flags.merge(flags);
            members
        };
        for (member, member_depth) in members {
            if self.path.contains(&(member, node)) {
                self.flags.cycle_skipped = true;
                continue;
            }
            match self.schema.node(member) {
                // The compiler could not build it: neither a violation nor a
                // match is a defensible answer, so the walk records that it
                // could not decide and reports nothing.
                SchemaNode::Unknown => self.flags.unknown_seen = true,
                // `false` accepts nothing, and that *is* a definite answer
                // wherever the subschema applies — including a `then`/`else`
                // branch and an `allOf` member.
                SchemaNode::Deny => self.push(
                    self.cst.node_range(node),
                    DiagnosticSeverity::Error,
                    "schema-false",
                    "the schema forbids this value",
                ),
                SchemaNode::Any => {}
                SchemaNode::Object(object) => {
                    self.path.push((member, node));
                    self.validate_object_node(object, node, member_depth, property);
                    self.path.pop();
                }
            }
        }
    }

    fn validate_object_node(
        &mut self,
        object: &super::SchemaObject,
        node: NodeId,
        depth: usize,
        property: Option<&str>,
    ) {
        if object.deprecated && !self.boolean_probe {
            // `deprecated` is a metadata annotation (draft 2020-12 §9.3): a
            // hint, never an assertion. Normal validation shows it; a boolean
            // probe must not let it decide whether the subschema matched.
            let name = property.unwrap_or("value");
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Warning,
                "schema-deprecated",
                format!("`{name}` is deprecated by the schema"),
            );
        }
        // Type first: every other check reads the value as a particular kind.
        let kind = ValueKind::of(self.cst, node);
        if !object.types.is_empty() && !kind.matches(&object.types) {
            let expected: Vec<&str> = object.types.iter().map(|ty| ty.name()).collect();
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-type",
                format!("expected {}, found {}", expected.join(" | "), kind.name()),
            );
            return;
        }
        // `allOf`, the selected `if`/`then`/`else` branch and the schema-form
        // dependencies are already in the applicable set this node was reached
        // through, so they are not re-walked here.
        if !object.any_of.is_empty() {
            // Only a shape where *every* branch definitively failed is a
            // violation; an inconclusive branch (cycle or budget) must not be
            // reported as a failure.
            let mut matched = false;
            let mut unknown = false;
            for subschema in &object.any_of {
                match self.matches(*subschema, node, depth + 1) {
                    MatchOutcome::Matched => {
                        matched = true;
                        break;
                    }
                    MatchOutcome::Unknown => unknown = true,
                    MatchOutcome::Failed => {}
                }
            }
            if !matched && !unknown {
                self.push(
                    self.cst.node_range(node),
                    DiagnosticSeverity::Error,
                    "schema-any-of",
                    "value matches none of the allowed shapes",
                );
            }
        }
        if !object.one_of.is_empty() {
            let mut matches = 0usize;
            let mut unknown = false;
            for subschema in &object.one_of {
                match self.matches(*subschema, node, depth + 1) {
                    MatchOutcome::Matched => matches += 1,
                    MatchOutcome::Unknown => unknown = true,
                    MatchOutcome::Failed => {}
                }
            }
            if !unknown && matches != 1 {
                self.push(
                    self.cst.node_range(node),
                    DiagnosticSeverity::Error,
                    "schema-one-of",
                    format!("value matches {matches} of the alternatives, exactly one is required"),
                );
            }
        }
        if let Some(negated) = object.not
            && self.matches(negated, node, depth + 1) == MatchOutcome::Matched
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-not",
                "value matches a shape the schema forbids",
            );
        }
        if !object.enum_values.is_empty() || object.const_value.is_some() {
            self.validate_scalar_membership(object, node);
        }
        match kind {
            ValueKind::Object => self.validate_object(object, node, depth),
            ValueKind::Array => self.validate_array(object, node, depth),
            ValueKind::String(text) => self.validate_string(object, node, &text),
            ValueKind::Number(number) => self.validate_number(object, node, number),
            // An integer literal is still a number for `minimum`/`maximum`/
            // `multipleOf`; only the type check treats the two differently.
            ValueKind::Integer(integer) => self.validate_number(object, node, integer as f64),
            _ => {}
        }
    }

    /// A boolean-only probe: does `node` satisfy `id`?
    ///
    /// The probe inherits the current descent's path, so a schema cycle that
    /// reaches the probe is reported as [`MatchOutcome::Unknown`] instead of
    /// recursing. Any budget stop is likewise inconclusive: the combinators
    /// above must fail open rather than turn "I stopped early" into a reported
    /// violation.
    fn matches(&mut self, id: SchemaNodeId, node: NodeId, depth: usize) -> MatchOutcome {
        let mut probe = probe_validator(self.walk(), &self.path);
        probe.validate_node(id, node, depth, None);
        self.flags.merge(probe.flags);
        if probe.flags.is_inconclusive() || probe.truncated {
            return MatchOutcome::Unknown;
        }
        if probe.diagnostics.is_empty() {
            MatchOutcome::Matched
        } else {
            MatchOutcome::Failed
        }
    }

    fn validate_scalar_membership(&mut self, object: &super::SchemaObject, node: NodeId) {
        let Some(scalar) = scalar_of(self.cst, node) else {
            return;
        };
        self.check_membership(object, node, &scalar);
    }

    /// `const`/`enum` membership for one already-decoded scalar. A property
    /// *name* is a string value for these two keywords, so
    /// [`Validator::validate_property_name`] reuses this rather than
    /// reimplementing the comparison.
    fn check_membership(&mut self, object: &super::SchemaObject, node: NodeId, scalar: &Value) {
        if let Some(constant) = &object.const_value
            && !scalar_equals(scalar, constant)
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-const",
                format!("must be {}", literal_for(constant)),
            );
            return;
        }
        if !object.enum_values.is_empty()
            && !object
                .enum_values
                .iter()
                .any(|allowed| scalar_equals(scalar, allowed))
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-enum",
                format!("must be one of {}", enumerated_values(object)),
            );
        }
    }

    fn validate_object(&mut self, object: &super::SchemaObject, node: NodeId, depth: usize) {
        let members = self.cst.object_members(node);
        if let Some(min) = object.min_properties
            && members.len() < min
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-min-properties",
                format!("needs at least {min} properties, found {}", members.len()),
            );
        }
        if let Some(max) = object.max_properties
            && members.len() > max
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-max-properties",
                format!("allows at most {max} properties, found {}", members.len()),
            );
        }
        let open_range = self
            .cst
            .tokens()
            .iter()
            .find(|token| {
                token.kind == JsonTokenKind::LBrace
                    && token.range.start() == self.cst.node_range(node).start()
            })
            .map(|token| token.range)
            .unwrap_or_else(|| self.cst.node_range(node));
        let mut seen: Vec<Option<String>> = Vec::with_capacity(members.len());
        for member in &members {
            let key_node = self.cst.member_key(*member);
            let key = key_node.and_then(|key| self.cst.key_text(key));
            if let Some(key_node) = key_node
                && let Some(names) = object.property_names
            {
                self.validate_property_name(names, key_node);
            }
            let value = self.cst.member_value(*member);
            match key.as_deref() {
                Some(key) if object.properties.contains_key(key) => {
                    if let Some(value) = value
                        && let Some(property) = object.property(key)
                    {
                        self.validate_node(property, value, depth + 1, Some(key));
                    }
                }
                Some(key) => {
                    let pattern = pattern_property(object, key);
                    match (pattern, &object.additional) {
                        (PatternPropertyMatch::Matched(pattern_schema), _) => {
                            if let Some(value) = value {
                                self.validate_node(pattern_schema, value, depth + 1, Some(key));
                            }
                        }
                        // A pattern could not be evaluated: the property may or
                        // may not belong to a pattern property, so neither an
                        // "additional property" violation nor a pattern-schema
                        // validation may be claimed for it. Recording
                        // `unknown_seen` is what stops an enclosing boolean
                        // probe from reading this silence as a match.
                        (PatternPropertyMatch::Uncertain, _) => {
                            self.flags.unknown_seen = true;
                        }
                        // A compiled pattern matched and its schema is a
                        // definite requirement, but an unevaluable sibling
                        // pattern may impose more: the check below is real, and
                        // the probe verdict around it is still inconclusive.
                        (PatternPropertyMatch::MatchedUncertain(pattern_schema), _) => {
                            if let Some(value) = value {
                                self.validate_node(pattern_schema, value, depth + 1, Some(key));
                            }
                            self.flags.unknown_seen = true;
                        }
                        (PatternPropertyMatch::NotMatched, Some(AdditionalProperties::Denied)) => {
                            let range = key_node
                                .map(|key_node| self.cst.node_range(key_node))
                                .unwrap_or_else(|| self.cst.node_range(*member));
                            self.push(
                                range,
                                DiagnosticSeverity::Error,
                                "schema-additional-property",
                                format!("property `{key}` is not allowed here"),
                            );
                        }
                        (
                            PatternPropertyMatch::NotMatched,
                            Some(AdditionalProperties::Schema(subschema)),
                        ) => {
                            if let Some(value) = value {
                                self.validate_node(*subschema, value, depth + 1, Some(key));
                            }
                        }
                        (PatternPropertyMatch::NotMatched, Some(AdditionalProperties::Allowed))
                        | (PatternPropertyMatch::NotMatched, None) => {}
                    }
                }
                None => {}
            }
            seen.push(key);
        }
        for required in &object.required {
            if !seen
                .iter()
                .any(|key| key.as_deref() == Some(required.as_str()))
            {
                self.push(
                    open_range,
                    DiagnosticSeverity::Error,
                    "schema-required",
                    format!("missing required property `{required}`"),
                );
            }
        }
        self.validate_property_dependencies(object, node);
    }

    /// `dependencies`/`dependentRequired` in property-list form.
    ///
    /// Each diagnostic points at the *triggering* property's key, which is the
    /// exact source of the obligation; the missing property has no range of its
    /// own to point at.
    fn validate_property_dependencies(&mut self, object: &super::SchemaObject, node: NodeId) {
        for (trigger, required, range) in
            required_by_dependencies(self.cst, std::slice::from_ref(&object), node)
        {
            self.push(
                range,
                DiagnosticSeverity::Error,
                "schema-dependency",
                format!("property `{trigger}` requires `{required}`"),
            );
        }
    }

    /// Validate a property *name* against a `propertyNames` schema. The tree
    /// gives the key node directly, so the name's own range is the diagnostic
    /// range — no synthetic value is invented for it.
    ///
    /// A name is a string value, so `pattern`, `minLength`/`maxLength` and the
    /// `enum`/`const` membership check all apply to it. The membership half is
    /// what turns `propertyNames: {enum: [...]}` — the way the shipped Stage
    /// manifest schemas forbid an unknown top-level key — into a diagnostic that
    /// covers exactly the offending key.
    fn validate_property_name(&mut self, id: SchemaNodeId, key_node: NodeId) {
        let Some(object) = self.schema.object(id) else {
            return;
        };
        let Some(text) = self.cst.key_text(key_node) else {
            return;
        };
        self.validate_string(object, key_node, &text);
        self.check_membership(object, key_node, &Value::String(text));
    }

    fn validate_array(&mut self, object: &super::SchemaObject, node: NodeId, depth: usize) {
        let items = self.cst.array_items(node);
        if let Some(min) = object.min_items
            && items.len() < min
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-min-items",
                format!("needs at least {min} items, found {}", items.len()),
            );
        }
        if let Some(max) = object.max_items
            && items.len() > max
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-max-items",
                format!("allows at most {max} items, found {}", items.len()),
            );
        }
        if object.unique_items {
            let mut seen: Vec<String> = Vec::with_capacity(items.len());
            for item in &items {
                let key = canonical_item(self.cst, *item);
                if seen.contains(&key) {
                    self.push(
                        self.cst.node_range(*item),
                        DiagnosticSeverity::Error,
                        "schema-unique-items",
                        "duplicate array item",
                    );
                }
                seen.push(key);
            }
        }
        for (index, item) in items.iter().enumerate() {
            match &object.items {
                Items::Single(subschema) => {
                    self.validate_node(*subschema, *item, depth + 1, None);
                }
                Items::Tuple {
                    prefix,
                    additional,
                    additional_denied,
                } => {
                    if let Some(subschema) = prefix.get(index) {
                        self.validate_node(*subschema, *item, depth + 1, None);
                    } else if let Some(subschema) = additional {
                        self.validate_node(*subschema, *item, depth + 1, None);
                    } else if *additional_denied {
                        self.push(
                            self.cst.node_range(*item),
                            DiagnosticSeverity::Error,
                            "schema-additional-items",
                            format!("item {index} is beyond the {} declared items", prefix.len()),
                        );
                    }
                }
                Items::Unspecified => {}
            }
        }
        if let Some(contains) = &object.contains {
            self.validate_contains(contains, node, &items, depth);
        }
    }

    /// `contains` with `minContains`/`maxContains`.
    ///
    /// The count needs a definite verdict for every item. One inconclusive item
    /// probe (a cycle, a budget stop, a subschema the compiler degraded) makes
    /// the whole count unknown, and an unknown count is never reported as a
    /// violation.
    fn validate_contains(
        &mut self,
        contains: &Contains,
        node: NodeId,
        items: &[NodeId],
        depth: usize,
    ) {
        let mut matched = 0usize;
        let mut matched_ranges: Vec<TextRange> = Vec::new();
        for item in items {
            match self.matches(contains.schema, *item, depth + 1) {
                MatchOutcome::Matched => {
                    matched += 1;
                    matched_ranges.push(self.cst.node_range(*item));
                }
                MatchOutcome::Failed => {}
                MatchOutcome::Unknown => return,
            }
        }
        let required = contains.required_matches();
        if matched < required {
            let message = if required == 1 {
                "no array item matches `contains`".to_string()
            } else {
                format!("needs at least {required} items matching `contains`, found {matched}")
            };
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-contains",
                message,
            );
        }
        if let Some(max) = contains.max
            && matched > max
        {
            // The first item past the allowance is the precise source of the
            // violation, not the whole array.
            let range = matched_ranges
                .get(max)
                .copied()
                .unwrap_or_else(|| self.cst.node_range(node));
            self.push(
                range,
                DiagnosticSeverity::Error,
                "schema-contains",
                format!("allows at most {max} items matching `contains`, found {matched}"),
            );
        }
    }

    fn validate_string(&mut self, object: &super::SchemaObject, node: NodeId, text: &str) {
        self.check_pattern_string(object.pattern.as_ref(), node, text, "value");
        let length = text.chars().count();
        if let Some(min) = object.min_length
            && length < min
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-min-length",
                format!("is {length} characters, the schema needs at least {min}"),
            );
        }
        if let Some(max) = object.max_length
            && length > max
        {
            self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-max-length",
                format!("is {length} characters, the schema allows at most {max}"),
            );
        }
    }

    fn validate_number(&mut self, object: &super::SchemaObject, node: NodeId, number: f64) {
        if let Some(minimum) = object.minimum {
            let violated = if minimum.exclusive {
                number <= minimum.value
            } else {
                number < minimum.value
            };
            if violated {
                let comparison = if minimum.exclusive { ">" } else { ">=" };
                self.push(
                    self.cst.node_range(node),
                    DiagnosticSeverity::Error,
                    "schema-minimum",
                    format!("must be {comparison} {}", minimum.value),
                );
            }
        }
        if let Some(maximum) = object.maximum {
            let violated = if maximum.exclusive {
                number >= maximum.value
            } else {
                number > maximum.value
            };
            if violated {
                let comparison = if maximum.exclusive { "<" } else { "<=" };
                self.push(
                    self.cst.node_range(node),
                    DiagnosticSeverity::Error,
                    "schema-maximum",
                    format!("must be {comparison} {}", maximum.value),
                );
            }
        }
        if let Some(multiple) = object.multiple_of
            && multiple > 0.0
        {
            let quotient = number / multiple;
            if (quotient - quotient.round()).abs() > 1e-9 {
                self.push(
                    self.cst.node_range(node),
                    DiagnosticSeverity::Error,
                    "schema-multiple-of",
                    format!("must be a multiple of {multiple}"),
                );
            }
        }
    }

    fn check_pattern_string(
        &mut self,
        pattern: Option<&CompiledPattern>,
        node: NodeId,
        text: &str,
        name: &str,
    ) {
        let Some(pattern) = pattern else {
            return;
        };
        match pattern.is_match(text) {
            Some(true) => {}
            Some(false) => self.push(
                self.cst.node_range(node),
                DiagnosticSeverity::Error,
                "schema-pattern",
                format!("{name} does not match `{}`", pattern.source),
            ),
            // The pattern could not be compiled (look-around, over budget, …):
            // neither a match nor a violation may be claimed. Setting
            // `unknown_seen` makes any enclosing probe inconclusive, so a
            // conditional whose condition rests on this pattern selects
            // neither branch instead of guessing.
            None => {
                self.flags.unknown_seen = true;
            }
        }
    }
}

/// The value a CST node holds, as far as the evaluator needs it.
#[derive(Debug, Clone, PartialEq)]
enum ValueKind {
    Null,
    Boolean,
    Object,
    Array,
    Number(f64),
    Integer(i64),
    String(String),
    Unknown,
}

impl ValueKind {
    fn of(cst: &Cst, node: NodeId) -> ValueKind {
        match cst.node(node).kind {
            CstKind::Object => ValueKind::Object,
            CstKind::Array => ValueKind::Array,
            CstKind::String => cst
                .decoded(node)
                .map(|decoded| ValueKind::String(decoded.value.clone()))
                .unwrap_or(ValueKind::Unknown),
            CstKind::Number => {
                let text = &cst.text()[cst.node_range(node)];
                number_of_literal(text).unwrap_or(ValueKind::Unknown)
            }
            CstKind::Literal => {
                let text = &cst.text()[cst.node_range(node)];
                match text {
                    "true" | "false" => ValueKind::Boolean,
                    "null" => ValueKind::Null,
                    // `Infinity` and `NaN` are bare words in the token stream
                    // (an identifier), but JSON5 numbers in the language.
                    "Infinity" | "NaN" => number_of_literal(text).unwrap_or(ValueKind::Unknown),
                    _ => ValueKind::Unknown,
                }
            }
            CstKind::Root | CstKind::Member | CstKind::Error => ValueKind::Unknown,
        }
    }

    fn matches(&self, types: &[SchemaType]) -> bool {
        if *self == ValueKind::Unknown {
            // The tolerant tree could not classify the value; refusing to guess
            // avoids a false positive on half-written input.
            return true;
        }
        types.iter().any(|ty| match ty {
            SchemaType::Null => *self == ValueKind::Null,
            SchemaType::Boolean => *self == ValueKind::Boolean,
            SchemaType::Object => *self == ValueKind::Object,
            SchemaType::Array => *self == ValueKind::Array,
            SchemaType::Number => {
                matches!(self, ValueKind::Number(_) | ValueKind::Integer(_))
            }
            SchemaType::Integer => matches!(self, ValueKind::Integer(_)),
            SchemaType::String => matches!(self, ValueKind::String(_)),
        })
    }

    fn name(&self) -> &'static str {
        match self {
            ValueKind::Null => "null",
            ValueKind::Boolean => "boolean",
            ValueKind::Object => "object",
            ValueKind::Array => "array",
            ValueKind::Number(_) => "number",
            ValueKind::Integer(_) => "integer",
            ValueKind::String(_) => "string",
            ValueKind::Unknown => "an unrecognized value",
        }
    }
}

/// A scalar value as JSON, for `enum`/`const` comparison. Objects and arrays
/// return `None`: structural equality is left to the type check rather than
/// faked.
fn scalar_of(cst: &Cst, node: NodeId) -> Option<Value> {
    match ValueKind::of(cst, node) {
        ValueKind::Null => Some(Value::Null),
        ValueKind::Boolean => cst.text()[cst.node_range(node)]
            .parse::<bool>()
            .ok()
            .map(Value::Bool),
        ValueKind::Integer(integer) => Some(Value::from(integer)),
        ValueKind::Number(number) => serde_json::Number::from_f64(number).map(Value::Number),
        ValueKind::String(text) => Some(Value::String(text)),
        ValueKind::Object | ValueKind::Array | ValueKind::Unknown => None,
    }
}

/// Whether two scalar values are equal under JSON Schema's rules.
///
/// `serde_json` keeps an integer and a float in different variants, so its own
/// `PartialEq` reports `1 != 1.0`. JSON Schema compares numbers numerically, so
/// an `enum: [1]` must accept the document value `1.0` (and vice versa). Numbers
/// are therefore compared as `f64`; every other type uses structural equality,
/// which for strings is already equality of the *decoded* value on both sides.
fn scalar_equals(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => match (left.as_f64(), right.as_f64()) {
            (Some(left), Some(right)) => left == right,
            _ => left == right,
        },
        _ => left == right,
    }
}

/// Interpret a JSON5 number spelling the way the language does.
///
/// Rust's `str::parse` already covers decimal forms with exponents and a sign
/// (including `5.`, `.5` and `+1`), but not hexadecimal integers, and it spells
/// `Infinity`/`NaN` only in its English short forms. This handles all of them so
/// a JSON5 value is typed as a number instead of "unrecognized".
fn number_of_literal(text: &str) -> Option<ValueKind> {
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if let Some(digits) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        let magnitude = i64::from_str_radix(digits, 16).ok()?;
        return Some(ValueKind::Integer(if negative {
            -magnitude
        } else {
            magnitude
        }));
    }
    match unsigned {
        "Infinity" => {
            return Some(ValueKind::Number(if negative {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }));
        }
        "NaN" => return Some(ValueKind::Number(f64::NAN)),
        _ => {}
    }
    if let Ok(integer) = text.parse::<i64>() {
        return Some(ValueKind::Integer(integer));
    }
    text.parse::<f64>().ok().map(ValueKind::Number)
}

/// A canonical, whitespace-insensitive structural key for `uniqueItems`.
///
/// Comparing raw source text made `[{"a":1},{"a": 1}]` look distinct, which is
/// a false negative the schema's `uniqueItems` exists to catch. The key encodes
/// the *decoded* value: object members are sorted (JSON object equality ignores
/// order), strings are length-prefixed and decoded, and numbers are normalized
/// so `1` and `1.0` collide. `Unknown` values (half-written input) fall back to
/// their source text, where nothing better exists.
fn canonical_item(cst: &Cst, node: NodeId) -> String {
    match ValueKind::of(cst, node) {
        ValueKind::Object => {
            let mut members: Vec<String> = cst
                .object_members(node)
                .into_iter()
                .map(|member| {
                    let key = cst
                        .member_key(member)
                        .and_then(|key| cst.key_text(key))
                        .unwrap_or_default();
                    let value = cst
                        .member_value(member)
                        .map(|value| canonical_item(cst, value))
                        .unwrap_or_default();
                    format!("{}:{key}={value}", key.len())
                })
                .collect();
            members.sort_unstable();
            format!("{{{}}}", members.join(","))
        }
        ValueKind::Array => {
            let items: Vec<String> = cst
                .array_items(node)
                .into_iter()
                .map(|item| canonical_item(cst, item))
                .collect();
            format!("[{}]", items.join(","))
        }
        ValueKind::String(text) => format!("s{}:{text}", text.len()),
        ValueKind::Number(number) => format!("n{:?}", normalize_zero(number)),
        ValueKind::Integer(integer) => format!("n{:?}", normalize_zero(integer as f64)),
        ValueKind::Boolean => "b".to_string(),
        ValueKind::Null => "z".to_string(),
        ValueKind::Unknown => {
            let raw = &cst.text()[cst.node_range(node)];
            format!("u{}:{raw}", raw.len())
        }
    }
}

/// Collapse `-0.0` into `0.0`, because JSON Schema compares numbers numerically
/// and `-0.0 == 0.0`.
fn normalize_zero(number: f64) -> f64 {
    if number == 0.0 { 0.0 } else { number }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::config_lang::ConfigDialect;
    use crate::config_lang::schema::{
        ADAPTER, RoleSchemaState, SchemaDialect, SchemaIdentity, SchemaProduct, SchemaSource,
        compile,
    };
    use crate::config_lang::syntax::ConfigDocument;

    const SCHEMA: &str = r##"{
      "$schema": "http://json-schema.org/draft-07/schema#",
      "type": "object",
      "title": "Test schema",
      "required": ["name"],
      "additionalProperties": false,
      "properties": {
        "name": {"type": "string", "description": "The resource name.",
                 "pattern": "^[a-z][a-z0-9_]*$", "minLength": 2},
        "mode": {"description": "Pick one.", "enum": ["fast", "slow"]},
        "count": {"type": "integer", "minimum": 1, "maximum": 8},
        "flag": {"type": "boolean"},
        "items": {"type": "array", "minItems": 1, "uniqueItems": true,
                  "items": {"type": "string"}},
        "rows": {"type": "array", "items": {"type": "object",
                  "properties": {"cell": {"type": "string", "description": "A cell."}}}},
        "nested": {"type": "object", "properties": {"deep": {"type": "string"}}}
      }
    }"##;

    fn registry_with(schema: &str, role: ConfigRole, limits: ConfigLimits) -> SchemaRegistry {
        let value: serde_json::Value = serde_json::from_str(schema).expect("schema json");
        let identity = SchemaIdentity {
            role,
            product: SchemaProduct::Hvigor,
            version: "test".to_string(),
            dialect: SchemaDialect::Draft07,
            sha256: [0; 32],
            source: SchemaSource::Toolchain,
            origin: "test".to_string(),
            adapter: ADAPTER,
            license: crate::config_lang::schema::TOOLCHAIN_LICENSE,
            amendment: None,
        };
        let compiled = compile::compile(&value, identity.clone(), &limits).expect("compiles");
        let mut states = BTreeMap::new();
        for role in ConfigRole::ALL {
            states.insert(
                *role,
                RoleSchemaState::NoSchema {
                    reason: "test".to_string(),
                },
            );
        }
        states.insert(role, RoleSchemaState::Loaded(identity));
        let mut registry = SchemaRegistry::from_states(states, limits);
        registry.attach(role, Arc::new(compiled));
        registry
    }

    fn registry() -> SchemaRegistry {
        registry_with(
            SCHEMA,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        )
    }

    fn document(text: &str) -> ConfigDocument {
        ConfigDocument::parse(text, ConfigDialect::Json5)
    }

    fn at(text: &str, needle: &str) -> TextSize {
        TextSize::new(text.find(needle).expect("the needle") as u32)
    }

    fn labels(items: &[ConfigCompletion]) -> Vec<&str> {
        items.iter().map(|item| item.label.as_str()).collect()
    }

    fn codes(diagnostics: &[ConfigDiagnostic]) -> Vec<&'static str> {
        diagnostics.iter().map(|d| d.code).collect()
    }

    #[test]
    fn a_bare_key_position_offers_properties_and_put_required_ones_first() {
        let text = "{ }";
        let analysis = registry().analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, " "),
        );
        assert!(
            analysis
                .completions
                .items
                .iter()
                .any(|item| item.label == "name")
        );
        let name = analysis
            .completions
            .items
            .iter()
            .find(|item| item.label == "name")
            .expect("name");
        assert_eq!(name.kind, CompletionKind::Required);
        assert_eq!(name.insert_text, "\"name\"");
        assert_eq!(name.replace, TextRange::empty(at(text, " ")));
        assert!(name.sort_text.starts_with('0'));
        assert!(!analysis.completions.is_incomplete());
        assert!(
            analysis
                .degraded
                .iter()
                .all(|degraded| !matches!(degraded, Degraded::Budget { .. })),
            "{:?}",
            analysis.degraded
        );
    }

    #[test]
    fn a_partial_key_filters_and_replaces_only_the_string_content() {
        let text = "{\"na\"}";
        let caret = at(text, "\"}");
        let analysis = registry().analyze(&document(text), ConfigRole::ProjectBuildProfile, caret);
        assert_eq!(labels(&analysis.completions.items), ["name"]);
        let item = &analysis.completions.items[0];
        assert_eq!(item.insert_text, "name", "the quotes stay in the document");
        assert_eq!(&text[item.replace], "na");
        assert_eq!(usize::from(item.replace.start()), 2);
    }

    #[test]
    fn a_key_already_present_is_not_offered_again() {
        let text = "{\"name\": \"x\", }";
        let caret = TextSize::new((text.len() - 1) as u32);
        let analysis = registry().analyze(&document(text), ConfigRole::ProjectBuildProfile, caret);
        assert!(
            !analysis
                .completions
                .items
                .iter()
                .any(|item| item.label == "name")
        );
        assert!(
            analysis
                .completions
                .items
                .iter()
                .any(|item| item.label == "mode")
        );
    }

    #[test]
    fn a_value_position_after_a_colon_offers_the_enum_and_boolean_values() {
        let mode_text = "{\"mode\": }";
        let analysis = registry().analyze(
            &document(mode_text),
            ConfigRole::ProjectBuildProfile,
            at(mode_text, "}"),
        );
        assert_eq!(
            labels(&analysis.completions.items),
            ["\"fast\"", "\"slow\""]
        );
        assert_eq!(analysis.completions.items[0].insert_text, "\"fast\"");

        let flag_text = "{\"flag\": }";
        let analysis = registry().analyze(
            &document(flag_text),
            ConfigRole::ProjectBuildProfile,
            at(flag_text, "}"),
        );
        assert_eq!(labels(&analysis.completions.items), ["true", "false"]);
        assert_eq!(analysis.completions.items[0].insert_text, "true");
    }

    #[test]
    fn a_value_inside_a_string_replaces_content_without_touching_the_quotes() {
        let text = "{\"mode\": \"fa\"}";
        let caret = TextSize::new(text.find("\"}").expect("caret") as u32);
        let analysis = registry().analyze(&document(text), ConfigRole::ProjectBuildProfile, caret);
        assert_eq!(labels(&analysis.completions.items), ["\"fast\""]);
        let item = &analysis.completions.items[0];
        assert_eq!(item.insert_text, "fast");
        assert_eq!(&text[item.replace], "fa");
    }

    #[test]
    fn an_object_inside_an_array_resolves_through_the_index_segment() {
        let text = "{\"rows\": [{\"\"}]}";
        let caret = at(text, "\"\"");
        let analysis = registry().analyze(&document(text), ConfigRole::ProjectBuildProfile, caret);
        assert_eq!(labels(&analysis.completions.items), ["cell"]);
    }

    #[test]
    fn hover_describes_the_property_under_the_caret() {
        let text = "{\"name\": \"x\"}";
        let key = at(text, "name");
        let analysis = registry().analyze(&document(text), ConfigRole::ProjectBuildProfile, key);
        let hover = analysis.hover.expect("hover");
        assert!(
            hover.markdown.contains("The resource name."),
            "{}",
            hover.markdown
        );
        assert!(hover.markdown.contains("`string`"), "{}", hover.markdown);
        assert_eq!(&text[hover.range], "\"name\"");

        let value = at(text, "x");
        let analysis = registry().analyze(&document(text), ConfigRole::ProjectBuildProfile, value);
        let hover = analysis.hover.expect("hover on the value");
        assert!(
            hover.markdown.contains("The resource name."),
            "{}",
            hover.markdown
        );
    }

    /// Hover renders the body and nothing else: the provenance trailer is gone
    /// from every answer, while the identity behind it still carries the same
    /// facts for the diagnostic `resultId`.
    #[test]
    fn hover_carries_no_provenance_trailer_but_the_identity_keeps_it() {
        let registry = registry();
        let text = r#"{"name": "x"}"#;
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "name"),
        );
        let markdown = analysis.hover.expect("hover").markdown;
        assert!(
            !markdown.contains("_Schema:"),
            "the provenance trailer must not be rendered: {markdown}"
        );
        assert!(
            !markdown.contains("\n---\n"),
            "the trailer separator must not be rendered either: {markdown}"
        );
        assert!(markdown.contains("The resource name."), "{markdown}");
        assert!(markdown.contains("`string`"), "{markdown}");
        assert!(
            markdown.contains("Length: at least 2 characters"),
            "the body constraints stay complete: {markdown}"
        );

        // The identity-level facts the removed line used to show are untouched
        // and remain the single source for the diagnostic `resultId`.
        let provenance = registry
            .identity(ConfigRole::ProjectBuildProfile)
            .expect("identity")
            .provenance();
        assert!(provenance.contains("toolchain"), "{provenance}");
        assert!(provenance.contains("test"), "{provenance}");
        assert!(provenance.contains("sha256"), "{provenance}");
        assert!(provenance.contains("not redistributed"), "{provenance}");
    }

    /// The removed `max_hover_bytes` budget cut the body at 4 KiB. A
    /// description at and around that boundary now comes back whole — the tail
    /// the prefix cut used to drop is present — and the `Default:` and
    /// `_Deprecated._` lines that followed the description in body order are
    /// still rendered after it instead of falling behind the cut.
    #[test]
    fn a_description_around_the_old_four_kib_budget_keeps_its_tail() {
        const TAIL: &str = "TAIL-MARKER";
        for length in [4_095usize, 4_096, 4_097] {
            let description = format!("{}{TAIL}", "d".repeat(length - TAIL.len()));
            assert_eq!(description.len(), length);
            let schema = format!(
                r#"{{"type":"object","properties":{{"name":{{"type":"string",
                   "description":"{description}","default":"fallback","deprecated":true}}}}}}"#
            );
            let registry = registry_with(
                &schema,
                ConfigRole::ProjectBuildProfile,
                ConfigLimits::default(),
            );
            let text = r#"{"name": "x"}"#;
            let markdown = registry
                .analyze(
                    &document(text),
                    ConfigRole::ProjectBuildProfile,
                    at(text, "name"),
                )
                .hover
                .unwrap_or_else(|| panic!("hover at {length} bytes"))
                .markdown;
            assert_eq!(
                markdown.matches(TAIL).count(),
                1,
                "the description tail survives a {length}-byte description: {}",
                markdown.len()
            );
            assert!(
                markdown.contains("Default: `\"fallback\"`"),
                "the default follows the description: {markdown}"
            );
            assert!(
                markdown.contains("_Deprecated._"),
                "the deprecation note follows the description: {markdown}"
            );
            assert!(
                !markdown.contains("_Schema:") && !markdown.contains("\n---\n"),
                "a complete hover carries neither trailer nor separator: {markdown}"
            );
            assert!(
                !markdown.contains('…'),
                "a complete hover carries no cut marker: {markdown}"
            );
        }
    }

    /// A schema that enumerates 15, 16 and 17 values renders **every** one of
    /// them: the hover used to stop at 16 values without saying so, which is
    /// the omission the audit removed.
    #[test]
    fn a_hover_names_every_enumerated_value_across_the_old_cap() {
        for count in [15usize, 16, 17] {
            let values: Vec<String> = (0..count).map(|index| format!("\"v{index:02}\"")).collect();
            let schema = format!(
                r#"{{"type":"object","properties":{{"mode":{{"enum":[{}]}}}}}}"#,
                values.join(",")
            );
            let registry = registry_with(
                &schema,
                ConfigRole::ProjectBuildProfile,
                ConfigLimits::default(),
            );
            let text = r#"{"mode": "v00"}"#;
            let markdown = registry
                .analyze(
                    &document(text),
                    ConfigRole::ProjectBuildProfile,
                    at(text, "mode"),
                )
                .hover
                .unwrap_or_else(|| panic!("hover with {count} enum values"))
                .markdown;
            for index in 0..count {
                let value = format!("v{index:02}");
                assert!(
                    markdown.contains(&value),
                    "the {count}-value hover names {value}: {markdown}"
                );
            }
            assert!(
                !markdown.contains('…'),
                "a complete enumeration carries no omission marker: {markdown}"
            );
        }
    }

    /// The one bounded list the audit kept: the server-pushed `schema-enum`
    /// message names the first [`MAX_DIAGNOSTIC_ENUM_VALUES`] values and then
    /// **says how many it left out**, so a bounded message never reads as the
    /// whole set.
    #[test]
    fn a_schema_enum_diagnostic_counts_the_values_it_omits() {
        let values: Vec<String> = (0..17).map(|index| format!("\"v{index:02}\"")).collect();
        let schema = format!(
            r#"{{"type":"object","properties":{{"mode":{{"enum":[{}]}}}}}}"#,
            values.join(",")
        );
        let registry = registry_with(
            &schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let text = r#"{"mode": "v99"}"#;
        let diagnostics = validate(&registry, &document(text), ConfigRole::ProjectBuildProfile);
        let message = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "schema-enum")
            .unwrap_or_else(|| panic!("{diagnostics:?}"))
            .message
            .clone();
        assert!(message.contains("v00"), "{message}");
        assert!(
            !message.contains("v16"),
            "the message stops at the named bound: {message}"
        );
        assert!(
            message.contains("and 1 more"),
            "the message counts the value it omitted: {message}"
        );
    }

    /// The provenance line is still bounded by the identity, not by the schema
    /// or the document — it is one line whatever answered — and it is now an
    /// identity fact instead of a hover trailing line.
    #[test]
    fn the_identity_provenance_line_stays_small_and_hover_omits_it() {
        let registry = registry();
        let provenance = registry
            .identity(ConfigRole::ProjectBuildProfile)
            .expect("identity")
            .provenance();
        assert!(
            provenance.len() < 256,
            "the provenance line must stay one line, not a page: {provenance}"
        );
        assert!(!provenance.contains('\n'), "{provenance}");
        let text = r#"{"name": "x"}"#;
        let hover = registry
            .analyze(
                &document(text),
                ConfigRole::ProjectBuildProfile,
                at(text, "name"),
            )
            .hover
            .expect("hover");
        assert!(
            !hover.markdown.contains(provenance.as_str()),
            "{:?}",
            hover.markdown
        );
    }

    #[test]
    fn validate_reports_a_missing_required_property_at_the_object() {
        let registry = registry();
        let diagnostics = validate(&registry, &document("{}"), ConfigRole::ProjectBuildProfile);
        assert_eq!(codes(&diagnostics), ["schema-required"]);
        assert_eq!(&"{}"[diagnostics[0].range], "{");
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diagnostics[0].source, "schema");
    }

    #[test]
    fn validate_reports_an_unknown_property_at_its_key() {
        let text = "{\"nope\": 1}";
        let diagnostics = validate(
            &registry(),
            &document(text),
            ConfigRole::ProjectBuildProfile,
        );
        assert_eq!(
            codes(&diagnostics),
            ["schema-additional-property", "schema-required"],
            "the unknown property is reported, and `name` is still missing"
        );
        assert_eq!(&text[diagnostics[0].range], "\"nope\"");
    }

    #[test]
    fn validate_reports_a_type_error_at_the_value() {
        let text = "{\"name\": 3}";
        let diagnostics = validate(
            &registry(),
            &document(text),
            ConfigRole::ProjectBuildProfile,
        );
        assert_eq!(codes(&diagnostics), ["schema-type"]);
        assert_eq!(&text[diagnostics[0].range], "3");
        assert!(
            diagnostics[0]
                .message
                .contains("expected string, found integer")
        );
    }

    #[test]
    fn validate_reports_pattern_length_enum_range_and_uniqueness() {
        let cases: &[(&str, &str)] = &[
            ("{\"name\": \"A_b\"}", "schema-pattern"),
            ("{\"name\": \"a\"}", "schema-min-length"),
            ("{\"mode\": \"medium\"}", "schema-enum"),
            ("{\"count\": 0}", "schema-minimum"),
            ("{\"count\": 9}", "schema-maximum"),
            ("{\"count\": 2.5}", "schema-type"),
            ("{\"items\": []}", "schema-min-items"),
            ("{\"items\": [\"a\", \"a\"]}", "schema-unique-items"),
        ];
        let registry = registry();
        for (text, expected) in cases {
            let diagnostics = validate(&registry, &document(text), ConfigRole::ProjectBuildProfile);
            // Every fixture is missing the required `name`, which is not what
            // each case is about; the constraint under test is the other code.
            let reported: Vec<&str> = codes(&diagnostics)
                .into_iter()
                .filter(|code| *code != "schema-required")
                .collect();
            assert_eq!(reported, [*expected], "{text}");
        }
    }

    #[test]
    fn validate_stays_silent_while_the_document_is_half_written() {
        let text = "{\"name\": ";
        let registry = registry();
        assert!(!document(text).is_structurally_complete());
        assert!(
            validate(&registry, &document(text), ConfigRole::ProjectBuildProfile).is_empty(),
            "a half-written document must not produce schema diagnostics"
        );
        // Completions still work, which is the point of the tolerant tree.
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            TextSize::new(9),
        );
        assert!(
            analysis.hover.is_some() || !analysis.completions.items.is_empty(),
            "{analysis:?}"
        );
    }

    #[test]
    fn validate_reaches_the_budget_and_says_so_instead_of_truncating_silently() {
        let limits = ConfigLimits {
            max_diagnostics: 1,
            ..ConfigLimits::default()
        };
        let text = "{\"nope\": 1, \"alsoNope\": 2}";
        let registry = registry_with(SCHEMA, ConfigRole::ProjectBuildProfile, limits);
        let diagnostics = validate(&registry, &document(text), ConfigRole::ProjectBuildProfile);
        assert_eq!(
            codes(&diagnostics),
            ["schema-additional-property", "schema-budget"]
        );
        assert!(diagnostics[1].message.contains("stopped after 1"));
    }

    #[test]
    fn a_completion_budget_reports_truncation_as_incomplete() {
        let limits = ConfigLimits {
            max_completions: 1,
            ..ConfigLimits::default()
        };
        let registry = registry_with(SCHEMA, ConfigRole::ProjectBuildProfile, limits);
        let text = "{ }";
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, " "),
        );
        assert_eq!(analysis.completions.items.len(), 1);
        assert!(analysis.completions.is_incomplete());
        assert!(
            analysis
                .completions
                .degraded
                .iter()
                .any(|degraded| matches!(
                    degraded,
                    Degraded::Budget {
                        what: "completion",
                        limit: 1
                    }
                ))
        );
    }

    #[test]
    fn a_role_without_a_schema_is_unavailable_rather_than_empty() {
        let text = "{ }";
        let analysis = registry().analyze(&document(text), ConfigRole::AppManifest, at(text, " "));
        assert_eq!(
            analysis.completions.completeness,
            CompletionCompleteness::Unavailable
        );
        assert!(analysis.completions.is_incomplete());
        assert!(analysis.degraded.iter().any(|degraded| matches!(
            degraded,
            Degraded::NoSchema {
                role: ConfigRole::AppManifest,
                ..
            }
        )));
    }

    #[test]
    fn byte_ranges_stay_exact_across_multi_byte_characters() {
        // Two astral characters precede the key, so any UTF-16-based offset
        // arithmetic would land in the wrong place.
        let text = "{\"😀😀\": 1, \"na\"}";
        let caret = TextSize::new(text.rfind('"').expect("the closing quote") as u32);
        let analysis = registry().analyze(&document(text), ConfigRole::ProjectBuildProfile, caret);
        assert_eq!(labels(&analysis.completions.items), ["name"]);
        let item = &analysis.completions.items[0];
        assert_eq!(&text[item.replace], "na");
        assert_eq!(
            usize::from(item.replace.start()),
            text.find("\"na\"").expect("the key") + 1
        );
    }

    #[test]
    fn a_pattern_only_object_reports_that_no_finite_list_exists() {
        let schema = r##"{"type":"object","patternProperties":{"^x-":{"type":"string"}}}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let text = "{ }";
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, " "),
        );
        assert!(analysis.completions.items.is_empty());
        assert!(analysis.completions.is_incomplete());
        assert!(
            analysis
                .completions
                .degraded
                .iter()
                .any(|degraded| matches!(degraded, Degraded::Schema { .. }))
        );
    }

    #[test]
    fn a_schema_degradation_reaches_the_answer() {
        let schema = r##"{"type":"object","properties":{"a":{"$ref":"#/definitions/gone"}}}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let text = "{ }";
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, " "),
        );
        assert!(analysis.degraded.iter().any(|degraded| matches!(
            degraded,
            Degraded::Schema { reason } if reason.contains("does not resolve")
        )));
    }

    #[test]
    fn combinator_ref_cycles_terminate_instead_of_recursing() {
        // Without a cycle guard each of these would recurse until the depth cap
        // (256 with the defaults); with one, the answer comes back immediately
        // and is honest about being inconclusive.
        let registry = registry_with(
            r##"{"allOf":[{"$ref":"#"}]}"##,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        assert!(validate(&registry, &document("{}"), ConfigRole::ProjectBuildProfile).is_empty());

        let registry = registry_with(
            r##"{"anyOf":[{"$ref":"#/definitions/a"}],"definitions":{"a":{"anyOf":[{"$ref":"#/definitions/a"}]}}}"##,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        assert!(validate(&registry, &document("{}"), ConfigRole::ProjectBuildProfile).is_empty());

        let registry = registry_with(
            r##"{"not":{"$ref":"#"}}"##,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let codes = codes(&validate(
            &registry,
            &document("{}"),
            ConfigRole::ProjectBuildProfile,
        ));
        assert!(
            !codes.contains(&"schema-not"),
            "an inconclusive self-negation must not be reported: {codes:?}"
        );
    }

    #[test]
    fn mutually_recursive_refs_validate_a_document_and_stop_at_the_depth_budget() {
        let schema = r##"{
          "definitions": {
            "A": {"type": "array", "items": {"$ref": "#/definitions/B"}},
            "B": {"type": "object", "properties": {"x": {"$ref": "#/definitions/A"}}}
          },
          "$ref": "#/definitions/A"
        }"##;
        // A correctly nested document terminates at its own end.
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let text = r#"[{"x": [{"x": [1]}]}]"#;
        let reported = codes(&validate(
            &registry,
            &document(text),
            ConfigRole::ProjectBuildProfile,
        ));
        assert!(
            reported.contains(&"schema-type"),
            "the innermost array is not an object `x` accepts: {reported:?}"
        );

        // A document deeper than the depth cap stops and reports the stop.
        let limits = ConfigLimits {
            max_ref_depth: 1,
            ..ConfigLimits::default()
        };
        let registry = registry_with(schema, ConfigRole::ProjectBuildProfile, limits);
        // The nesting cap is `max_ref_depth * 8, at least 64`, and each level of
        // this document costs two schema levels, so 50 levels is well past it.
        let mut text = String::new();
        for _ in 0..50 {
            text.push_str("[{\"x\": ");
        }
        text.push('1');
        for _ in 0..50 {
            text.push_str("}]");
        }
        let diagnostics = validate(&registry, &document(&text), ConfigRole::ProjectBuildProfile);
        assert!(
            codes(&diagnostics).contains(&"schema-depth"),
            "the depth budget must be observable: {diagnostics:?}"
        );
    }

    #[test]
    fn enum_and_const_compare_numbers_numerically_and_strings_by_decoded_value() {
        let schema = r##"{"type":"object","properties":{
          "mode": {"enum": [1, 2]},
          "word": {"enum": ["a"]},
          "exact": {"const": 1.0}
        }}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        // `1.0` must satisfy `enum: [1]`, and `1` must satisfy `const: 1.0`.
        for good in [r#"{"mode": 1.0}"#, r#"{"exact": 1}"#, r#"{"word": "a"}"#] {
            let diagnostics = validate(&registry, &document(good), ConfigRole::ProjectBuildProfile);
            assert!(diagnostics.is_empty(), "{good}: {diagnostics:?}");
        }
        // A `\u0061` escape decodes to `a`, so it must satisfy `enum: ["a"]`
        // even though its source bytes differ.
        let diagnostics = validate(
            &registry,
            &document(r#"{"word": "\u0061"}"#),
            ConfigRole::ProjectBuildProfile,
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        // And the negatives still fail.
        for bad in [r#"{"mode": 3}"#, r#"{"exact": 2}"#, r#"{"word": "b"}"#] {
            let diagnostics = validate(&registry, &document(bad), ConfigRole::ProjectBuildProfile);
            assert!(!diagnostics.is_empty(), "{bad} must be rejected");
        }
    }

    #[test]
    fn json5_number_forms_type_check_and_infinity_violates_a_numeric_bound() {
        let schema = r##"{"type":"object","properties":{"n":{"type":"number","maximum":1000}}}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        for good in [
            r#"{"n": .5}"#,
            r#"{"n": 5.}"#,
            r#"{"n": 0xFF}"#,
            r#"{"n": +1}"#,
            r#"{"n": -Infinity}"#,
            r#"{"n": NaN}"#,
        ] {
            let diagnostics = validate(&registry, &document(good), ConfigRole::ProjectBuildProfile);
            assert!(
                !codes(&diagnostics).contains(&"schema-type"),
                "{good} must type-check as a number: {diagnostics:?}"
            );
        }
        let diagnostics = validate(
            &registry,
            &document(r#"{"n": Infinity}"#),
            ConfigRole::ProjectBuildProfile,
        );
        assert!(
            codes(&diagnostics).contains(&"schema-maximum"),
            "Infinity must violate `maximum`: {diagnostics:?}"
        );
        // A string is still a type error, so the positive cases are meaningful.
        let diagnostics = validate(
            &registry,
            &document(r#"{"n": "5"}"#),
            ConfigRole::ProjectBuildProfile,
        );
        assert!(codes(&diagnostics).contains(&"schema-type"));
    }

    #[test]
    fn unique_items_compares_decoded_structure_not_source_text() {
        let schema =
            r##"{"type":"object","properties":{"rows":{"type":"array","uniqueItems":true}}}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        for duplicate in [
            r#"{"rows": [{"a": 1}, {"a": 1}]}"#,
            r#"{"rows": [{"a": 1}, {"a": 1}]}"#,
            r#"{"rows": [{"a": 1, "b": 2}, {"b": 2, "a": 1}]}"#,
            r#"{"rows": [["a"], ["a"]]}"#,
            r#"{"rows": ["a", "\u0061"]}"#,
            r#"{"rows": [1, 1.0]}"#,
        ] {
            let diagnostics = validate(
                &registry,
                &document(duplicate),
                ConfigRole::ProjectBuildProfile,
            );
            assert!(
                codes(&diagnostics).contains(&"schema-unique-items"),
                "{duplicate} must be a duplicate: {diagnostics:?}"
            );
        }
        for distinct in [
            r#"{"rows": [{"a": 1}, {"b": 1}]}"#,
            r#"{"rows": [{"a": 1}, {"a": 2}]}"#,
            r#"{"rows": ["ab", "a", "b"]}"#,
            r#"{"rows": [1, 2]}"#,
        ] {
            let diagnostics = validate(
                &registry,
                &document(distinct),
                ConfigRole::ProjectBuildProfile,
            );
            assert!(
                !codes(&diagnostics).contains(&"schema-unique-items"),
                "{distinct} must be distinct: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn property_names_validates_bare_word_and_quoted_keys_alike() {
        let schema = r##"{"type":"object","propertyNames":{"pattern":"^[a-z]+$"}}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        for good in [r#"{name: 1}"#, r#"{"name": 1}"#] {
            let diagnostics = validate(&registry, &document(good), ConfigRole::ProjectBuildProfile);
            assert!(diagnostics.is_empty(), "{good}: {diagnostics:?}");
        }
        for bad in [r#"{Name: 1}"#, r#"{"Name": 1}"#] {
            let diagnostics = validate(&registry, &document(bad), ConfigRole::ProjectBuildProfile);
            assert!(
                codes(&diagnostics).contains(&"schema-pattern"),
                "{bad}: {diagnostics:?}"
            );
        }
    }

    /// A `propertyNames` schema also *enumerates*: that is how a schema written
    /// with a fixed top-level key set (`{"propertyNames":{"enum":["module"]}}`,
    /// as the shipped Stage manifest schemas are) forbids an unknown key, and
    /// the diagnostic has to cover the key itself.
    #[test]
    fn property_names_membership_is_checked_at_the_key() {
        let schema = r##"{"type":"object","propertyNames":{"enum":["module"]},
          "properties":{"module":{"type":"object"}}}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        for good in [r#"{module: {}}"#, r#"{"module": {}}"#] {
            let diagnostics = validate(&registry, &document(good), ConfigRole::ProjectBuildProfile);
            assert!(diagnostics.is_empty(), "{good}: {diagnostics:?}");
        }
        for bad in [r#"{modul: {}}"#, r#"{"modul": {}}"#] {
            let diagnostics = validate(&registry, &document(bad), ConfigRole::ProjectBuildProfile);
            let diagnostic = diagnostics
                .iter()
                .find(|item| item.code == "schema-enum")
                .unwrap_or_else(|| panic!("{bad}: {diagnostics:?}"));
            // The range covers the name as written — quoted or bare — and
            // never the value.
            let slice = &bad[diagnostic.range];
            assert!(
                slice == "modul" || slice == "\"modul\"",
                "{bad}: the range covers {slice:?}"
            );
        }
    }

    #[test]
    fn property_item_and_numeric_bounds_have_positive_and_negative_cases() {
        let schema = r##"{"type":"object","properties":{
          "obj": {"type":"object","minProperties":1,"maxProperties":2},
          "arr": {"type":"array","minItems":1,"maxItems":2},
          "num": {"type":"number","multipleOf":3},
          "ex": {"type":"number","exclusiveMinimum":1,"exclusiveMaximum":5}
        }}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let cases: &[(&str, &[&str])] = &[
            // (document, codes that must be present)
            (r#"{"obj": {"a": 1}}"#, &[]),
            (r#"{"obj": {}}"#, &["schema-min-properties"]),
            (
                r#"{"obj": {"a": 1, "b": 2, "c": 3}}"#,
                &["schema-max-properties"],
            ),
            (r#"{"arr": [1]}"#, &[]),
            (r#"{"arr": []}"#, &["schema-min-items"]),
            (r#"{"arr": [1, 2, 3]}"#, &["schema-max-items"]),
            (r#"{"num": 3}"#, &[]),
            (r#"{"num": 4}"#, &["schema-multiple-of"]),
            (r#"{"ex": 3}"#, &[]),
            (r#"{"ex": 1}"#, &["schema-minimum"]),
            (r#"{"ex": 5}"#, &["schema-maximum"]),
        ];
        for (text, expected) in cases {
            let diagnostics = validate(&registry, &document(text), ConfigRole::ProjectBuildProfile);
            let reported = codes(&diagnostics);
            for code in *expected {
                assert!(reported.contains(code), "{text}: {reported:?}");
            }
            if expected.is_empty() {
                assert!(diagnostics.is_empty(), "{text}: {reported:?}");
            }
        }
    }

    #[test]
    fn hover_is_none_for_a_key_the_schema_does_not_declare() {
        let schema = r##"{"type":"object","additionalProperties":false,
          "properties":{"name":{"type":"string","description":"Declared."}}}"##;
        let registry = registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let text = r#"{"nope": 1}"#;
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "nope"),
        );
        assert!(
            analysis.hover.is_none(),
            "hover must not describe an undeclared key: {:?}",
            analysis.hover
        );
        let declared = r#"{"name": "x"}"#;
        let analysis = registry.analyze(
            &document(declared),
            ConfigRole::ProjectBuildProfile,
            at(declared, "name"),
        );
        assert!(analysis.hover.is_some());
    }

    #[test]
    fn a_caret_inside_a_comment_offers_nothing() {
        let registry = registry();
        // Value position, block comment.
        let text = r#"{"mode": /* pick a value */ }"#;
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "pick"),
        );
        assert!(
            analysis.completions.items.is_empty(),
            "{:?}",
            analysis.completions.items
        );
        assert!(analysis.hover.is_none());
        // Key position, block comment.
        let text = r#"{ /* a key goes here */ }"#;
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "a key"),
        );
        assert!(analysis.completions.items.is_empty());
        // Line comment at the end of the object.
        let text = "{\"mode\": \"fast\" // trailing\n}";
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "trailing"),
        );
        assert!(analysis.completions.items.is_empty());
    }

    #[test]
    fn a_key_in_the_second_array_element_resolves_to_its_element_schema() {
        let registry = registry();
        let text = r#"{"rows": [{"cell": "a"}, {"x"}]}"#;
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "x"),
        );
        assert_eq!(labels(&analysis.completions.items), ["cell"]);

        // The same shape with an empty second-element key.
        let text = r#"{"rows": [{"cell": "a"}, {""}]}"#;
        let caret = TextSize::new(text.find("\"\"").expect("the empty key") as u32 + 1);
        let analysis = registry.analyze(&document(text), ConfigRole::ProjectBuildProfile, caret);
        assert_eq!(labels(&analysis.completions.items), ["cell"]);
    }

    // ---------------------------------------------------------------- caret
    //
    // The caret-attribution matrix for. `Caret::at` decides which
    // token owns a byte offset; the tests below pin the offsets the Issue
    // names — key offsets, scalar offsets, the bare-key prefix edit,
    // array-item offsets and the trivia boundaries — with the last one
    // walking every offset of a realistic module profile.

    /// The answer for one caret offset.
    fn caret_analysis(registry: &SchemaRegistry, text: &str, offset: usize) -> ConfigAnalysis {
        registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            TextSize::new(offset as u32),
        )
    }

    /// The offsets inside the token `spelling` of `text`: from just after its
    /// first byte through its end offset — the containment rule `Caret::at`
    /// applies to every token, quoted or bare alike.
    fn offsets_inside(text: &str, spelling: &str) -> std::ops::RangeInclusive<usize> {
        let start = text.find(spelling).expect("the token");
        start + 1..=start + spelling.len()
    }

    /// The candidate labels, asserted against the exact expectation.
    fn assert_labels(items: &[ConfigCompletion], expected: &[&str], context: &str) {
        assert_eq!(
            labels(items),
            expected,
            "{context}: the offered labels must be exactly the expected ones"
        );
    }

    /// Hover and completion are both absent: the honest answer for a position
    /// that owns no token.
    fn assert_silent(registry: &SchemaRegistry, text: &str, offset: usize, why: &str) {
        let analysis = caret_analysis(registry, text, offset);
        assert!(
            analysis.hover.is_none(),
            "{text} at {offset} ({why}): hover must be None, got {:?}",
            analysis.hover.map(|hover| hover.markdown)
        );
        assert!(
            analysis.completions.items.is_empty(),
            "{text} at {offset} ({why}): completions must be empty, got {:?}",
            labels(&analysis.completions.items)
        );
    }

    /// Every caret offset inside a schema-declared key answers with **that
    /// field** — its description and its type — whatever the key's spelling:
    /// bare, double- or single-quoted, or written with escapes.
    ///
    /// The defect this pins: a bare key used to fall through to the token
    /// before it, so hover answered with the containing object (`buildOption`
    /// described the profile object, and `name` inside `targets` described the
    /// element object) instead of the field the key names.
    #[test]
    fn caret_schema_field_key_offsets() {
        let registry = registry_with(
            r##"{
              "type": "object",
              "title": "Profile",
              "properties": {
                "name": {"type": "string", "description": "Name of configurations."},
                "nested": {"type": "object", "title": "Nested options.",
                           "properties": {"deep": {"type": "string",
                                                  "description": "The deep field."}}},
                "名称": {"type": "string", "description": "中文名称。"}
              }
            }"##,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        // (document, the key token's exact spelling, the fragment hover must
        // carry, the type it must name).
        let cases: &[(&str, &str, &str, &str)] = &[
            ("{name: 1}", "name", "Name of configurations.", "`string`"),
            (
                r#"{"name": 1}"#,
                r#""name""#,
                "Name of configurations.",
                "`string`",
            ),
            (
                "{'name': 1}",
                "'name'",
                "Name of configurations.",
                "`string`",
            ),
            // An escaped spelling decodes to the same key: the same field, and
            // the hover range is the spelling as written.
            (
                r#"{"na\u006de": 1}"#,
                r#""na\u006de""#,
                "Name of configurations.",
                "`string`",
            ),
            (
                "{nested: {deep: 1}}",
                "nested",
                "Nested options.",
                "`object`",
            ),
            ("{nested: {deep: 1}}", "deep", "The deep field.", "`string`"),
            (
                r#"{"nested": {"deep": 1}}"#,
                r#""deep""#,
                "The deep field.",
                "`string`",
            ),
            // A multi-byte bare key: the offsets between the bytes of one
            // character are legal caret positions and keep the field.
            ("{名称: 1}", "名称", "中文名称。", "`string`"),
        ];
        for (text, spelling, description, ty) in cases {
            for offset in offsets_inside(text, spelling) {
                let analysis = caret_analysis(&registry, text, offset);
                let hover = analysis
                    .hover
                    .unwrap_or_else(|| panic!("{text} at {offset} must describe {spelling}"));
                assert!(
                    hover.markdown.contains(description),
                    "{text} at {offset}: {} does not describe the field",
                    hover.markdown
                );
                assert!(
                    hover.markdown.contains(ty),
                    "{text} at {offset}: {} does not name the type",
                    hover.markdown
                );
                assert_eq!(
                    &text[hover.range], *spelling,
                    "{text} at {offset}: hover must range over the key token"
                );
            }
        }
        // An undeclared key — complete or partial — answers nothing: the
        // containing object's description may not stand in for a field that
        // does not exist, in either spelling.
        for (text, spelling) in [("{nam: 1}", "nam"), (r#"{"nam": 1}"#, r#""nam""#)] {
            for offset in offsets_inside(text, spelling) {
                let analysis = caret_analysis(&registry, text, offset);
                assert!(
                    analysis.hover.is_none(),
                    "{text} at {offset}: an undeclared key must not borrow a field: {:?}",
                    analysis.hover.map(|hover| hover.markdown)
                );
            }
        }
    }

    /// Every caret offset inside a scalar value answers with the field the
    /// scalar belongs to — boolean, number, null and enum alike — and the
    /// candidates replace the whole scalar token, filtered by what is typed.
    ///
    /// The defect this pins: a scalar used to fall through to the colon before
    /// it, so the candidate list was unfiltered and the edit was an empty
    /// range at the caret — accepting a candidate inserted a second value
    /// inside the one being typed (`tr|ue` became `trtrueue`).
    #[test]
    fn caret_scalar_value_offsets() {
        let registry = registry_with(
            r##"{
              "type": "object",
              "properties": {
                "flag": {"type": "boolean", "description": "Whether it is on."},
                "count": {"type": "integer", "minimum": 1, "description": "How many."},
                "nothing": {"type": "null", "description": "Nothing at all."},
                "mode": {"type": "string", "enum": ["fast", "slow"], "description": "Pick one."}
              }
            }"##,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        // (document, the scalar token's spelling, the field's description, the
        // type hover must name).
        let cases: &[(&str, &str, &str, &str)] = &[
            ("{flag: true}", "true", "Whether it is on.", "`boolean`"),
            (
                r#"{"flag": true}"#,
                "true",
                "Whether it is on.",
                "`boolean`",
            ),
            ("{flag: fals}", "fals", "Whether it is on.", "`boolean`"),
            ("{count: 12}", "12", "How many.", "`integer`"),
            ("{nothing: null}", "null", "Nothing at all.", "`null`"),
            ("{mode: 'fast'}", "'fast'", "Pick one.", "`string`"),
            (r#"{"mode": "slow"}"#, r#""slow""#, "Pick one.", "`string`"),
            ("{mode: fa}", "fa", "Pick one.", "`string`"),
        ];
        for (text, spelling, description, ty) in cases {
            for offset in offsets_inside(text, spelling) {
                let analysis = caret_analysis(&registry, text, offset);
                let hover = analysis
                    .hover
                    .unwrap_or_else(|| panic!("{text} at {offset} must describe the field"));
                assert!(
                    hover.markdown.contains(description),
                    "{text} at {offset}: {} does not describe the field",
                    hover.markdown
                );
                assert!(
                    hover.markdown.contains(ty),
                    "{text} at {offset}: {} does not name the type",
                    hover.markdown
                );
                assert_eq!(
                    &text[hover.range], *spelling,
                    "{text} at {offset}: hover must range over the scalar token"
                );
            }
        }
        // The candidates themselves at every offset inside the scalar: the
        // labels are filtered by the typed prefix and the edit replaces the
        // whole token. A free number invents no candidates.
        let offered: &[(&str, &str, &[&str], &str)] = &[
            ("{flag: fals}", "fals", &["false"], "fals"),
            ("{flag: true}", "true", &["true"], "true"),
            ("{count: 12}", "12", &[], "12"),
            ("{nothing: null}", "null", &[], "null"),
            ("{mode: fa}", "fa", &["\"fast\""], "fa"),
        ];
        for (text, spelling, expected, replaced) in offered {
            for offset in offsets_inside(text, spelling) {
                let analysis = caret_analysis(&registry, text, offset);
                assert_labels(
                    &analysis.completions.items,
                    expected,
                    &format!("{text} at {offset}"),
                );
                for item in &analysis.completions.items {
                    assert_eq!(&text[item.replace], *replaced, "{text} at {offset}");
                }
            }
        }
        // A quoted scalar keeps its quotes: only the content between them is
        // replaced. The offset just inside the opening quote has typed nothing
        // yet, so the whole enum is offered; past the first character the
        // prefix filters it down to one.
        let text = "{mode: 'fast'}";
        let both = caret_analysis(&registry, text, 8);
        assert_labels(&both.completions.items, &["\"fast\"", "\"slow\""], text);
        for offset in 9..=13 {
            let analysis = caret_analysis(&registry, text, offset);
            assert_labels(
                &analysis.completions.items,
                &["\"fast\""],
                &format!("{text} at {offset}"),
            );
            assert_eq!(
                &text[analysis.completions.items[0].replace], "fast",
                "{text} at {offset}"
            );
        }
    }

    /// A bare key under edit answers with the property it prefixes, and the
    /// candidate replaces the whole token: in `{rows: [{ce}]}` accepting
    /// `cell` yields `{"cell"}`, never a second key inserted in front of `ce`.
    /// The quotes, colon, value, comma and comments around the token survive
    /// the edit, and the result re-parses as the document the user meant.
    #[test]
    fn completion_bare_key_prefix_edit() {
        let registry = registry();
        // (document, the same document once the candidate's edit is applied).
        let cases: &[(&str, &str)] = &[
            (r#"{rows: [{ce: "a"}]}"#, r#"{rows: [{"cell": "a"}]}"#),
            (r#"{rows: [{ce: "a",}]}"#, r#"{rows: [{"cell": "a",}]}"#),
            (
                r#"{rows: [{ce: "a"} /* keep */]}"#,
                r#"{rows: [{"cell": "a"} /* keep */]}"#,
            ),
        ];
        for (text, expected) in cases {
            for offset in offsets_inside(text, "ce") {
                let analysis = caret_analysis(&registry, text, offset);
                assert_labels(
                    &analysis.completions.items,
                    &["cell"],
                    &format!("{text} at {offset}"),
                );
                let item = &analysis.completions.items[0];
                assert_eq!(item.insert_text, "\"cell\"", "{text} at {offset}");
                assert_eq!(&text[item.replace], "ce", "{text} at {offset}");
                // Applying the candidate's own edit reproduces the intended
                // document: the token is replaced and nothing around it moves.
                let edited = format!(
                    "{}{}{}",
                    &text[..usize::from(item.replace.start())],
                    item.insert_text,
                    &text[usize::from(item.replace.end())..]
                );
                assert_eq!(edited, *expected, "{text} at {offset}");
            }
        }
        // The edited document is the one the user meant: it parses, and the
        // member the edit produced still holds its value.
        let edited = r#"{rows: [{"cell": "a"}]}"#;
        let document = document(edited);
        assert!(document.is_structurally_complete(), "{edited}");
        let cst = document.cst();
        let rows = cst
            .member(cst.root_value().expect("the root"), "rows")
            .expect("rows");
        let array = cst.member_value(rows).expect("the rows array");
        let element = cst.array_items(array)[0];
        let cell = cst.member(element, "cell").expect("the edited member");
        let value = cst.member_value(cell).expect("the edited member's value");
        assert_eq!(&edited[cst.node_range(value)], "\"a\"");
        // The boundary before the token: nothing is typed yet, so the candidate
        // inserts its own quotes at the caret and there is no token to replace.
        let text = r#"{rows: [{ }]}"#;
        let offset = text.find(" }").expect("the caret inside the element");
        let analysis = caret_analysis(&registry, text, offset);
        assert_labels(&analysis.completions.items, &["cell"], text);
        let item = &analysis.completions.items[0];
        assert_eq!(
            item.insert_text, "\"cell\"",
            "a bare position supplies its own quotes"
        );
        assert!(item.replace.is_empty(), "there is no token to replace");
        assert_eq!(usize::from(item.replace.start()), offset);
    }

    /// An array-element position answers from the element's schema, never from
    /// the parent object's key list.
    ///
    /// The defect this pins: the caret after `[`, or after a `,` inside an
    /// array, fell through to the object-completion branch, which offered the
    /// enclosing object's properties (`name`, `mode`, …) for a position that is
    /// inside the array.
    #[test]
    fn completion_array_item_offsets() {
        let registry = registry();
        // After `[` and after a `,` no element is typed yet, so the position is
        // answered by the array field itself — the container that exists — and
        // by nothing else.
        for text in [
            r#"{"rows": [ ]}"#,
            r#"{"rows": [{}, ]}"#,
            r#"{"rows": [{"cell": "a"}, ]}"#,
        ] {
            let offset = text.find(']').expect("the array close") - 1;
            let analysis = caret_analysis(&registry, text, offset);
            let hover = analysis.hover.expect("the array field answers here");
            assert!(
                hover.markdown.contains("`array`"),
                "{text} at {offset}: {hover:?}"
            );
            assert!(
                !hover.markdown.contains("Test schema"),
                "{text} at {offset}: the parent object must not answer: {hover:?}"
            );
            assert!(
                analysis.completions.items.is_empty(),
                "{text} at {offset}: {:?}",
                labels(&analysis.completions.items)
            );
        }
        // A key inside an element is that element's key position: the element
        // schema's properties, and the bare token replaced whole.
        for text in [
            r#"{"rows": [{ce}]}"#,
            r#"{"rows": [{ce: "a"}]}"#,
            r#"{"rows": [{"cell": "a"}, {ce}]}"#,
        ] {
            // `ce` is a prefix of `cell`, which the first element declares, so
            // the bare key is located by the brace that opens it.
            let start = text.find("{ce").expect("the partial key") + 1;
            for offset in start + 1..=start + "ce".len() {
                let analysis = caret_analysis(&registry, text, offset);
                assert_labels(
                    &analysis.completions.items,
                    &["cell"],
                    &format!("{text} at {offset}"),
                );
                let item = &analysis.completions.items[0];
                assert_eq!(&text[item.replace], "ce", "{text} at {offset}");
                assert_eq!(item.insert_text, "\"cell\"", "{text} at {offset}");
            }
        }
        // The key set is the element's own: `cell` is offered in the second
        // element even though the first one already declares it.
        let text = r#"{"rows": [{"cell": "a"}, { }]}"#;
        let offset = text.rfind('{').expect("the second element") + 1;
        let analysis = caret_analysis(&registry, text, offset);
        assert_labels(&analysis.completions.items, &["cell"], text);
        // An element that is itself a scalar: the item schema answers, the
        // candidate replaces the bare token, and the prefix filters.
        let registry = registry_with(
            r##"{"type":"object","properties":{"modes":{"type":"array",
                "items":{"type":"string","enum":["fast","slow"],"description":"Pick one."}}}}"##,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let text = "{modes: [fa]}";
        for offset in offsets_inside(text, "fa") {
            let analysis = caret_analysis(&registry, text, offset);
            let hover = analysis.hover.expect("the item schema answers here");
            assert!(hover.markdown.contains("Pick one."), "{hover:?}");
            assert_eq!(&text[hover.range], "fa", "{text} at {offset}");
            assert_labels(
                &analysis.completions.items,
                &["\"fast\""],
                &format!("{text} at {offset}"),
            );
            assert_eq!(
                &text[analysis.completions.items[0].replace], "fa",
                "{text} at {offset}"
            );
        }
    }

    /// The trivia boundaries: whitespace, comments, brackets, EOF and a
    /// completed value answer nothing — or the container's own contract — and
    /// never a field that does not own the position.
    ///
    /// The contrast that makes the negatives meaningful: the whitespace
    /// *before* a colon belongs to neither side, while the colon and the
    /// whitespace *after* it belong to the member and answer its field.
    #[test]
    fn caret_trivia_boundary_negative() {
        let registry = registry();
        // A bare key's end offset belongs to the key itself — it is where
        // typing the last character leaves the caret, exactly as the closing
        // quote is for a quoted key — so everything from the space after the
        // token through the colon character belongs to neither side, and the
        // colon's end resumes the member's value position.
        let text = "{name  : 1}";
        for offset in [5, 8] {
            let analysis = caret_analysis(&registry, text, offset);
            let hover = analysis
                .hover
                .unwrap_or_else(|| panic!("{text} at {offset} must describe the field"));
            assert!(
                hover.markdown.contains("The resource name."),
                "{text} at {offset}: {hover:?}"
            );
        }
        for offset in [6, 7] {
            assert_silent(
                &registry,
                text,
                offset,
                "after the key token, at or before the colon",
            );
        }
        // A comment, a closing bracket, EOF and a completed value.
        assert_silent(&registry, r#"{"name": /* c */ 1}"#, 12, "inside a comment");
        assert_silent(
            &registry,
            "{nested: {}}",
            12,
            "after the root object closes",
        );
        assert_silent(&registry, r#"{"rows": [{}]}"#, 13, "after the array closes");
        assert_silent(
            &registry,
            "{count: 7}",
            10,
            "at EOF after a completed value",
        );
        assert_silent(&registry, "{count: 7 ,}", 10, "after a completed scalar");
        // A key position with no key typed carries the container's own
        // contract — its property list and its schema — and never a sibling
        // field's description.
        let container = caret_analysis(&registry, "{ }", 1);
        let mut offered = labels(&container.completions.items);
        offered.sort_unstable();
        assert_eq!(
            offered,
            ["count", "flag", "items", "mode", "name", "nested", "rows"]
        );
        let hover = container.hover.expect("the container contract answers");
        assert!(hover.markdown.contains("Test schema"), "{hover:?}");
        assert!(
            !hover.markdown.contains("The resource name."),
            "the container must not describe a sibling field: {hover:?}"
        );
        // The offsets *before* a key token — before the bare word and before
        // the opening quote alike — are the container position, not the field.
        for text in ["{name: 1}", r#"{"name": 1}"#] {
            let analysis = caret_analysis(&registry, text, 1);
            let hover = analysis.hover.expect("the container contract answers");
            assert!(hover.markdown.contains("Test schema"), "{text}: {hover:?}");
            assert!(
                !hover.markdown.contains("The resource name."),
                "{text}: the untokenized offset must not describe the field: {hover:?}"
            );
        }
    }

    /// The offset matrix, walked end to end on one realistic module profile:
    /// every caret offset is classified by the token that owns it, and the
    /// answer is checked against the field that token names — never its
    /// parent. This is the ledger the Issue asks for: the matrix is pinned per
    /// offset rather than sampled.
    #[test]
    fn every_caret_offset_answers_from_the_field_its_token_names() {
        const TEXT: &str = r#"{
  apiType: 'stageMode',
  buildOption: { arkOptions: {} },
  targets: [{ name: 'default', applyToProducts: ['default'] }],
  retryCount: 3,
  strict: true,
  nothing: null,
  mode: 'fast',
  extra: 1,
  part: 2,
}"#;
        let registry = registry_with(
            r##"{
              "type": "object",
              "title": "Module build profile",
              "properties": {
                "apiType": {"type": "string", "enum": ["stageMode", "faMode"],
                            "description": "API type."},
                "buildOption": {"type": "object", "title": "Build options.",
                                "properties": {"arkOptions": {"type": "object",
                                                             "description": "Ark options."}}},
                "targets": {"type": "array", "description": "The targets array.",
                            "items": {"type": "object", "properties": {
                              "name": {"type": "string", "description": "Name of configurations."},
                              "applyToProducts": {"type": "array",
                                                  "description": "The products array.",
                                                  "items": {"type": "string",
                                                            "description": "One product."}}}}},
                "retryCount": {"type": "integer", "minimum": 0, "description": "How many retries."},
                "strict": {"type": "boolean", "description": "Strict mode."},
                "nothing": {"type": "null", "description": "Nothing at all."},
                "mode": {"type": "string", "enum": ["fast", "slow"], "description": "Pick one."}
              }
            }"##,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        );
        let document = document(TEXT);
        let cst = document.cst();

        /// The fragment a declared field's hover carries, or `None` when the
        /// schema does not declare it. `value` distinguishes the member's own
        /// schema from the schema of its value — the schema an array element's
        /// item, for instance.
        fn fragment(field: &str, value: bool) -> Option<&'static str> {
            match (field, value) {
                ("apiType", _) => Some("API type."),
                ("buildOption", _) => Some("Build options."),
                ("arkOptions", _) => Some("Ark options."),
                ("targets", _) => Some("The targets array."),
                ("name", _) => Some("Name of configurations."),
                ("applyToProducts", false) => Some("The products array."),
                ("applyToProducts", true) => Some("One product."),
                ("retryCount", _) => Some("How many retries."),
                ("strict", _) => Some("Strict mode."),
                ("nothing", _) => Some("Nothing at all."),
                ("mode", _) => Some("Pick one."),
                _ => None,
            }
        }

        /// The field a value token belongs to: its own member's key, or the key
        /// of the member whose array holds it.
        fn owning_field(cst: &Cst, node: NodeId) -> Option<String> {
            let mut current = cst.node(node).parent?;
            loop {
                match cst.node(current).kind {
                    CstKind::Member => {
                        return cst.member_key(current).and_then(|key| cst.key_text(key));
                    }
                    CstKind::Array => current = cst.node(current).parent?,
                    _ => return None,
                }
            }
        }

        let mut inside_tokens = 0usize;
        let mut field_hovers = 0usize;
        let mut edits_checked = 0usize;
        for offset in 0..=TEXT.len() {
            let offset = TextSize::new(offset as u32);
            let analysis = registry.analyze(&document, ConfigRole::ProjectBuildProfile, offset);
            // Every candidate's edit is scoped to one token: at no offset does
            // an edit eat a quote, a colon, a comma, a comment or a bracket.
            for item in &analysis.completions.items {
                edits_checked += 1;
                let scoped = cst.tokens().iter().any(|token| match token.kind {
                    JsonTokenKind::Identifier | JsonTokenKind::Number => {
                        item.replace == token.range && !item.replace.is_empty()
                    }
                    JsonTokenKind::String => {
                        item.replace == token.range
                            || cst.strings().iter().any(|string| {
                                string.full == token.range && string.content == item.replace
                            })
                    }
                    _ => false,
                });
                assert!(
                    item.replace.is_empty() || scoped,
                    "{TEXT:?} at {offset:?}: {:?} replaces {:?}, which is not one token",
                    item.label,
                    &TEXT[item.replace]
                );
            }
            // The token that owns the offset, if any.
            let Some(token) = cst.tokens().iter().copied().find(|token| {
                matches!(
                    token.kind,
                    JsonTokenKind::String | JsonTokenKind::Identifier | JsonTokenKind::Number
                ) && token.range.start() < offset
                    && offset <= token.range.end()
            }) else {
                continue;
            };
            inside_tokens += 1;
            let node = node_of_token_range(cst, token.range).expect("the token's leaf node");
            let is_key = is_member_key(cst, node);
            let field = if is_key {
                cst.key_text(node).expect("a key names itself")
            } else {
                owning_field(cst, node).unwrap_or_default()
            };
            match fragment(&field, !is_key) {
                Some(fragment) => {
                    field_hovers += 1;
                    let hover = analysis
                        .hover
                        .unwrap_or_else(|| panic!("{TEXT:?} at {offset:?} must describe {field}"));
                    assert!(
                        hover.markdown.contains(fragment),
                        "{TEXT:?} at {offset:?}: {} does not describe {field}",
                        hover.markdown
                    );
                    assert_eq!(
                        hover.range, token.range,
                        "{TEXT:?} at {offset:?}: hover must range over the token"
                    );
                }
                None => assert!(
                    analysis.hover.is_none(),
                    "{TEXT:?} at {offset:?}: no schema declares {field}, so nothing may answer: {:?}",
                    analysis.hover.map(|hover| hover.markdown)
                ),
            }
            // The two halves of the prefix edit, at every offset inside a bare
            // token: the candidates are filtered by what is typed, and the
            // edit replaces the whole token.
            if matches!(
                token.kind,
                JsonTokenKind::Identifier | JsonTokenKind::Number
            ) {
                let mut end = usize::from(offset);
                while end > usize::from(token.range.start()) && !TEXT.is_char_boundary(end) {
                    end -= 1;
                }
                let prefix = &TEXT[usize::from(token.range.start())..end];
                for item in &analysis.completions.items {
                    assert!(
                        item.insert_text
                            .trim_matches(['"', '\''])
                            .starts_with(prefix),
                        "{TEXT:?} at {offset:?}: {:?} does not match the prefix {prefix:?}",
                        item.insert_text
                    );
                    assert_eq!(
                        item.replace, token.range,
                        "{TEXT:?} at {offset:?}: the edit must replace the whole token"
                    );
                }
            }
        }
        // The matrix is pinned, not sampled: these counts are the fixture's
        // own offset ledger, so a shrinking matrix fails here.
        println!(
            "caret matrix: {inside_tokens} token offsets, {field_hovers} field hovers, \
             {edits_checked} scoped edits over {} offsets",
            TEXT.len() + 1
        );
        assert_eq!(inside_tokens, 136, "the fixture's token-owning offsets");
        assert_eq!(field_hovers, 125, "the fixture's declared-field hovers");
    }

    /// A registry whose only schema is the given document, compiled as draft-07.
    fn schema_registry(schema: &str) -> SchemaRegistry {
        registry_with(
            schema,
            ConfigRole::ProjectBuildProfile,
            ConfigLimits::default(),
        )
    }

    fn diagnostics_for(schema: &str, text: &str) -> Vec<ConfigDiagnostic> {
        validate(
            &schema_registry(schema),
            &document(text),
            ConfigRole::ProjectBuildProfile,
        )
    }

    #[test]
    fn a_property_dependency_reports_the_missing_property_at_the_trigger() {
        let schema = r#"{"type":"object","dependencies":{"a":["b"]}}"#;
        let text = r#"{"a": 1}"#;
        let diagnostics = diagnostics_for(schema, text);
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "schema-dependency")
            .expect("the missing companion is reported");
        assert_eq!(
            &text[diagnostic.range], "\"a\"",
            "the diagnostic points at the trigger's key, the exact source of the obligation"
        );
        assert!(
            diagnostic.message.contains("requires `b`"),
            "{diagnostic:?}"
        );

        // The trigger is absent: nothing is required.
        assert!(diagnostics_for(schema, r#"{"c": 1}"#).is_empty());
        // The companion is present: nothing is reported.
        assert!(diagnostics_for(schema, r#"{"a": 1, "b": 2}"#).is_empty());
    }

    #[test]
    fn a_dependency_value_can_be_a_schema_and_the_newer_spellings_agree() {
        let schema = r#"{"type":"object","dependencies":{"a":{"required":["b"]}}}"#;
        let diagnostics = diagnostics_for(schema, r#"{"a": 1}"#);
        assert_eq!(codes(&diagnostics), ["schema-required"]);
        assert!(diagnostics[0].message.contains("`b`"), "{diagnostics:?}");

        let aliases = r#"{"type":"object","dependentRequired":{"a":["b"]},
                          "dependentSchemas":{"a":{"properties":{"c":{"type":"integer"}}}}}"#;
        let reported = codes(&diagnostics_for(aliases, r#"{"a": 1, "b": 2, "c": "x"}"#));
        assert_eq!(reported, ["schema-type"]);
        assert!(diagnostics_for(aliases, r#"{"a": 1, "b": 2, "c": 3}"#).is_empty());
    }

    #[test]
    fn if_then_and_else_select_exactly_one_branch() {
        let schema = r#"{"type":"object",
          "if":{"properties":{"kind":{"const":"a"}},"required":["kind"]},
          "then":{"required":["onlyForA"]},
          "else":{"required":["onlyForB"]}}"#;
        let then = diagnostics_for(schema, r#"{"kind":"a"}"#);
        assert_eq!(codes(&then), ["schema-required"]);
        assert!(then[0].message.contains("onlyForA"), "{then:?}");
        let otherwise = diagnostics_for(schema, r#"{"kind":"b"}"#);
        assert_eq!(codes(&otherwise), ["schema-required"]);
        assert!(otherwise[0].message.contains("onlyForB"), "{otherwise:?}");
        // A document that satisfies the branch it selected reports nothing, and
        // the other branch's requirement is not applied to it.
        assert!(diagnostics_for(schema, r#"{"kind":"a","onlyForA":1}"#).is_empty());
        assert!(diagnostics_for(schema, r#"{"kind":"a","onlyForB":1}"#).len() == 1);
    }

    #[test]
    fn a_bare_if_and_a_then_false_branch_behave_as_written() {
        // `if` with no branch is a no-op, so an unsatisfied condition costs
        // nothing.
        assert!(diagnostics_for(r#"{"type":"object","if":{"required":["a"]}}"#, "{}").is_empty());
        // `then: false` forbids every value the condition selects.
        let schema = r#"{"type":"object","if":{"required":["a"]},"then":false}"#;
        assert_eq!(
            codes(&diagnostics_for(schema, r#"{"a":1}"#)),
            ["schema-false"]
        );
        assert!(diagnostics_for(schema, r#"{"b":1}"#).is_empty());
        // `allOf: [false]` is the same definite answer.
        assert_eq!(
            codes(&diagnostics_for(r#"{"allOf":[false]}"#, "{}")),
            ["schema-false"]
        );
    }

    #[test]
    fn contains_demands_a_match_and_honours_its_companions() {
        let schema = r#"{"type":"array","contains":{"const":1}}"#;
        assert!(diagnostics_for(schema, "[1, 2]").is_empty());
        let missing = diagnostics_for(schema, "[2, 3]");
        assert_eq!(codes(&missing), ["schema-contains"]);
        assert_eq!(
            &"[2, 3]"[missing[0].range], "[2, 3]",
            "no item is at fault, so the array is the range"
        );
        assert_eq!(codes(&diagnostics_for(schema, "[]")), ["schema-contains"]);

        // An explicit `minContains: 0` is what permits no match at all.
        let permissive = r#"{"type":"array","contains":{"const":1},"minContains":0}"#;
        assert!(diagnostics_for(permissive, "[]").is_empty());
        assert!(diagnostics_for(permissive, "[2]").is_empty());
        // `minContains` without `contains` has no effect.
        assert!(diagnostics_for(r#"{"type":"array","minContains":2}"#, "[]").is_empty());

        // `maxContains` points at the first item past the allowance.
        let bounded = r#"{"type":"array","contains":{"const":1},"maxContains":1}"#;
        let text = "[1, 1]";
        let diagnostics = diagnostics_for(bounded, text);
        assert_eq!(codes(&diagnostics), ["schema-contains"]);
        assert_eq!(
            usize::from(diagnostics[0].range.start()),
            4,
            "{diagnostics:?}"
        );
        assert_eq!(&text[diagnostics[0].range], "1");
    }

    #[test]
    fn an_undecidable_condition_applies_neither_branch_and_reports_nothing() {
        // The condition cannot be decided: an unresolvable `$ref` compiles to
        // `Unknown`, and a probe on it is inconclusive. Claiming either branch
        // would be a guess, and `then` would have reported a violation here.
        let schema = r##"{"type":"object","if":{"$ref":"#/definitions/missing"},
          "then":{"required":["thenOnly"]},"else":false}"##;
        assert!(diagnostics_for(schema, "{}").is_empty());
    }

    #[test]
    fn completion_offers_the_selected_branch_and_the_dependency_it_pulls_in() {
        let schema = r#"{"type":"object",
          "properties":{"kind":{"type":"string"},"companion":{"type":"string"}},
          "dependencies":{"kind":["companion"]},
          "if":{"properties":{"kind":{"const":"a"}},"required":["kind"]},
          "then":{"properties":{"onlyForA":{"type":"string"}}},
          "else":{"properties":{"onlyForB":{"type":"string"}}}}"#;
        let registry = schema_registry(schema);
        let text = r#"{"kind": "a", }"#;
        let caret = TextSize::new((text.len() - 1) as u32);
        let analysis = registry.analyze(&document(text), ConfigRole::ProjectBuildProfile, caret);
        assert_eq!(
            labels(&analysis.completions.items),
            ["companion", "onlyForA"],
            "the else branch must not be offered for a value in the then branch"
        );
        let companion = &analysis.completions.items[0];
        assert_eq!(
            companion.kind,
            CompletionKind::Required,
            "the dependency that the present `kind` triggers is reused by completion"
        );
        assert_eq!(analysis.completions.items[1].kind, CompletionKind::Property);

        // The other branch is offered only for the value that selects it.
        let text = r#"{"kind": "b", }"#;
        let caret = TextSize::new((text.len() - 1) as u32);
        let analysis = registry.analyze(&document(text), ConfigRole::ProjectBuildProfile, caret);
        let labels = labels(&analysis.completions.items);
        assert!(
            labels.contains(&"onlyForB") && !labels.contains(&"onlyForA"),
            "{labels:?}"
        );
    }

    #[test]
    fn hover_describes_only_the_branch_the_value_selected() {
        let schema = r#"{"type":"object","properties":{"kind":{"type":"string"}},
          "if":{"properties":{"kind":{"const":"a"}},"required":["kind"]},
          "then":{"properties":{"onlyForA":{"type":"string","description":"Only when kind is a."}}},
          "else":{"properties":{"onlyForB":{"type":"string","description":"Only when kind is not a."}}}}"#;
        let registry = schema_registry(schema);
        let text = r#"{"kind":"a","onlyForA": 1}"#;
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "onlyForA"),
        );
        let hover = analysis.hover.expect("the then branch declares it");
        assert!(hover.markdown.contains("Only when kind is a."), "{hover:?}");

        let text = r#"{"kind":"b","onlyForA": 1}"#;
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "onlyForA"),
        );
        assert!(
            analysis.hover.is_none(),
            "hover must not describe a property of the branch this value did not select"
        );
    }

    #[test]
    fn a_conditional_that_cannot_be_decided_says_the_property_list_may_be_incomplete() {
        let schema = r##"{"type":"object","if":{"$ref":"#/definitions/missing"},
          "then":{"properties":{"thenOnly":{"type":"string"}}}}"##;
        let registry = schema_registry(schema);
        let text = "{}";
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "}"),
        );
        assert_eq!(
            analysis.completions.completeness,
            CompletionCompleteness::Truncated
        );
        assert!(
            analysis
                .completions
                .degraded
                .iter()
                .any(|degraded| matches!(
                    degraded,
                    Degraded::Schema { reason } if reason.contains("could not be decided")
                )),
            "{:?}",
            analysis.completions.degraded
        );
    }

    #[test]
    fn completion_under_an_uncompilable_subschema_admits_it_may_be_incomplete() {
        // The value's only governing subschema degraded to `Unknown`. Nothing
        // is knowable about the values it would have allowed, so an empty list
        // must be marked incomplete rather than claimed as complete.
        let schema =
            r##"{"type":"object","properties":{"slot":{"$ref":"#/definitions/missing"}}}"##;
        let registry = schema_registry(schema);
        let text = "{\"slot\": }";
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "}"),
        );
        assert!(
            analysis.completions.items.is_empty(),
            "{:?}",
            analysis.completions.items
        );
        assert_eq!(
            analysis.completions.completeness,
            CompletionCompleteness::Truncated,
            "an unknown governing schema is not a complete answer"
        );
        assert!(
            analysis
                .completions
                .degraded
                .iter()
                .any(|degraded| matches!(
                    degraded,
                    Degraded::Schema { reason } if reason.contains("could not be compiled")
                )),
            "{:?}",
            analysis.completions.degraded
        );
    }

    #[test]
    fn a_contains_that_could_not_be_compiled_stays_silent_in_both_directions() {
        // An unresolvable `contains` subschema compiles to `Unknown`: the
        // match count is undecidable for a non-empty array, so neither "no
        // item matched" nor "too many matched" may be claimed.
        let minimum = r##"{"type":"object","properties":{"list":{"type":"array",
            "contains":{"$ref":"#/definitions/missing"}}}}"##;
        assert!(diagnostics_for(minimum, r#"{"list": [1, 2]}"#).is_empty());
        // A degraded probe silently counted as a match would turn this
        // `maxContains` line into an invented violation.
        let maximum = r##"{"type":"object","properties":{"list":{"type":"array",
            "contains":{"$ref":"#/definitions/missing"},"maxContains":1}}}"##;
        assert!(diagnostics_for(maximum, r#"{"list": [1, 2]}"#).is_empty());
    }

    #[test]
    fn enum_and_const_on_one_object_offer_only_the_value_both_allow() {
        // A value must satisfy `enum` and `const` alike, so the offered set is
        // their intersection, not the `enum` alone.
        let schema = r#"{"type":"object","properties":{"slot":{"type":"string",
            "enum":["a","b"],"const":"b"}}}"#;
        let registry = schema_registry(schema);
        let text = "{\"slot\": }";
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "}"),
        );
        assert_eq!(labels(&analysis.completions.items), ["\"b\""]);
    }

    // -----------------------------------------------------------------------
    // hover renders the Schema's value constraints — numeric
    // ranges, string lengths, patterns, array/property counts, const and the
    // constraints of the branch the value selected.
    //
    // Every expected string below is hand-derived from the fixture's own
    // declared keywords (the field contract of draft-07 as the compiler
    // documents it: `minimum`/`exclusiveMinimum` fold into one closed/open
    // lower bound, the *tightest* bound across applicable objects wins,
    // lengths are measured in characters), never copied from what the
    // analyzer rendered.
    // -----------------------------------------------------------------------

    /// The offset just past the end of `needle` — the caret position typing
    /// the last character of that token leaves, which the token claims.
    fn offset_after(text: &str, needle: &str) -> TextSize {
        TextSize::new(text.find(needle).expect("the needle") as u32 + needle.len() as u32)
    }

    fn hover_at(registry: &SchemaRegistry, text: &str, offset: TextSize) -> HoverOutcome {
        registry
            .analyze(&document(text), ConfigRole::ProjectBuildProfile, offset)
            .hover
            .expect("a hover")
    }

    /// The hover body, so an assertion pins the exact rendered answer rather
    /// than a substring of it. Hover no longer appends a provenance trailer, so
    /// the whole markdown is the body.
    fn hover_body(markdown: &str) -> &str {
        markdown
    }

    #[test]
    fn hover_numeric_bounds() {
        // Independent contract, read off the fixture keyword by keyword:
        // `minimum:1, maximum:8` is the closed interval [1, 8]; a draft-07
        // numeric `exclusiveMinimum:0` opens the lower end; draft-04 boolean
        // flags toggle the sibling bound; several applicable objects share one
        // value only through the *intersection* (the tightest lower, the
        // tightest upper), and on an equal value the exclusive spelling is the
        // narrower one, so it wins and the interval is never widened.
        let schema = r#"{"type":"object","properties":{
            "count":{"type":"integer","minimum":1,"maximum":8},
            "score":{"type":"number","exclusiveMinimum":0,"maximum":100},
            "step":{"type":"number","minimum":0.5,"exclusiveMaximum":10,"multipleOf":2.5},
            "minOnly":{"type":"integer","minimum":5},
            "maxOnly":{"type":"integer","maximum":-3},
            "draft4":{"type":"integer","minimum":2,"exclusiveMinimum":true,
                      "maximum":6,"exclusiveMaximum":true},
            "wide":{"type":"integer","allOf":[{"minimum":1},{"minimum":5},
                                              {"maximum":10},{"maximum":7}]},
            "tight":{"type":"integer","minimum":3,"allOf":[{"exclusiveMinimum":3}]}
        }}"#;
        let registry = schema_registry(schema);
        let text = "{\n  // 数字约束\n  count: 6,\n  score: 42.5,\n  step: 5,\n  minOnly: 9,\n  maxOnly: -5,\n  draft4: 4,\n  wide: 6,\n  tight: 4,\n}\n";

        // Key position: the caret at the first character of `count` is still
        // typing the key, so the answer is the containing object's own node.
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "count"),
        );
        assert_eq!(
            hover_body(&analysis.hover.expect("root").markdown),
            "`object`\n\n"
        );

        // Last character of the key: the key's own schema, with the exact
        // interval the two keywords declare.
        let hover = hover_at(&registry, text, offset_after(text, "count"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nRange: [1, 8]\n\n"
        );
        assert_eq!(
            &text[hover.range], "count",
            "the hover ranges over the key token"
        );

        // Middle of the key: same answer.
        let hover = hover_at(&registry, text, at(text, "count") + TextSize::of("co"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nRange: [1, 8]\n\n"
        );

        // Value position right after the colon: still the property's schema.
        let hover = hover_at(&registry, text, offset_after(text, "count:"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nRange: [1, 8]\n\n"
        );

        // The value token itself: same constraints, ranged over the value.
        let hover = hover_at(&registry, text, offset_after(text, " 6"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nRange: [1, 8]\n\n"
        );
        assert_eq!(&text[hover.range], "6");

        // One-sided bounds name the inequality, never invent the other side.
        let hover = hover_at(&registry, text, offset_after(text, "minOnly"));
        assert_eq!(hover_body(&hover.markdown), "`integer`\n\nRange: >= 5\n\n");
        let hover = hover_at(&registry, text, offset_after(text, "maxOnly"));
        assert_eq!(hover_body(&hover.markdown), "`integer`\n\nRange: <= -3\n\n");

        // Exclusive bounds are explicit: `(` / `)` never read as rounding.
        let hover = hover_at(&registry, text, offset_after(text, "score"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`number`\n\nRange: (0, 100]\n\n"
        );
        let hover = hover_at(&registry, text, offset_after(text, "draft4"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nRange: (2, 6)\n\n"
        );

        // fractional bounds keep their exact spelling; `multipleOf` is its own
        // line, not folded into the interval.
        let hover = hover_at(&registry, text, offset_after(text, "step"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`number`\n\nRange: [0.5, 10)\n\nMultiple of: 2.5\n\n"
        );

        // Aggregation across `allOf`: [1,∞) ∩ [5,∞) ∩ (-∞,10] ∩ (-∞,7] = [5, 7].
        // A hover that took the first object's bound would render [1, 10].
        let hover = hover_at(&registry, text, offset_after(text, "wide"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nRange: [5, 7]\n\n"
        );

        // Same value, two spellings: 3 ≤ x and 3 < x intersect to x > 3.
        let hover = hover_at(&registry, text, offset_after(text, "tight"));
        assert_eq!(hover_body(&hover.markdown), "`integer`\n\nRange: > 3\n\n");

        // A comment answers nothing, and so does the position after `}`.
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "数字约") + TextSize::of("数"),
        );
        assert!(analysis.hover.is_none(), "inside a comment");
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            TextSize::new(text.len() as u32),
        );
        assert!(analysis.hover.is_none(), "after the document ends");

        // The same field contract, answered from a strict-JSON document.
        let json = ConfigDocument::parse("{\"count\": 6}", ConfigDialect::Json);
        let analysis = registry.analyze(
            &json,
            ConfigRole::ProjectBuildProfile,
            offset_after("{\"count\": 6}", "6"),
        );
        assert_eq!(
            hover_body(&analysis.hover.expect("json hover").markdown),
            "`integer`\n\nRange: [1, 8]\n\n"
        );
    }

    #[test]
    fn hover_string_constraints() {
        // Independent contract: `minLength`/`maxLength` bound the *character*
        // count of the value, and the hover names the unit; applicable objects
        // intersect (the larger minimum, the smaller maximum). A `pattern` is
        // shown verbatim from the schema source; one whose regex the engine
        // could not build stays visible but is labelled as not enforced —
        // never a fabricated guarantee, never a silent drop.
        let schema = r#"{"type":"object","properties":{
            "name":{"type":"string","minLength":2,"maxLength":6},
            "code":{"type":"string","minLength":4},
            "tag":{"type":"string","maxLength":3},
            "exact":{"type":"string","minLength":5,"maxLength":5},
            "sha":{"type":"string","pattern":"^[a-f0-9]+$"},
            "ecma":{"type":"string","pattern":"^(?!bad).*$"},
            "weird":{"type":"string","pattern":"^[a-z"},
            "both":{"type":"string","allOf":[{"minLength":1},{"minLength":3},
                                             {"maxLength":9}]},
            "名称":{"type":"string","minLength":1,"maxLength":2,
                    "description":"中文名。"}
        }}"#;
        let registry = schema_registry(schema);

        // Strict JSON, with an escaped quote inside the value.
        let json_text = "{\n  \"name\": \"a\\\"b\",\n  \"sha\": \"ff07\",\n}\n";
        let json = ConfigDocument::parse(json_text, ConfigDialect::Json);
        let analysis = registry.analyze(
            &json,
            ConfigRole::ProjectBuildProfile,
            offset_after(json_text, "name"),
        );
        let hover = analysis.hover.expect("the key");
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nLength: 2 to 6 characters\n\n"
        );
        assert_eq!(&json_text[hover.range], "\"name\"");

        // Mid-key (a partial key still names the field) and the value token
        // with the escape: the same contract, ranged over the value.
        let analysis =
            registry.analyze(&json, ConfigRole::ProjectBuildProfile, at(json_text, "me"));
        assert_eq!(
            hover_body(&analysis.hover.expect("partial key").markdown),
            "`string`\n\nLength: 2 to 6 characters\n\n"
        );
        let analysis = registry.analyze(
            &json,
            ConfigRole::ProjectBuildProfile,
            offset_after(json_text, "\"a\\\"b\""),
        );
        let hover = analysis.hover.expect("the escaped value");
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nLength: 2 to 6 characters\n\n"
        );
        assert_eq!(&json_text[hover.range], "\"a\\\"b\"");

        // A compiled pattern is shown as the constraint it is; the
        // un-compilable one is shown *and* labelled as unenforced.
        let hover = hover_at(&registry, json_text, offset_after(json_text, "sha"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nPattern: `^[a-f0-9]+$`\n\n"
        );
        assert!(
            !hover.markdown.contains("not enforced"),
            "a compiled pattern must not read as degraded: {}",
            hover.markdown
        );

        // A pattern compiled by the ECMAScript fallback is enforced too.
        let text = r#"{"ecma":"good"}"#;
        let hover = hover_at(&registry, text, offset_after(text, "ecma"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nPattern: `^(?!bad).*$`\n\n"
        );

        // JSON5 with comments (the JSONC spelling of this repository's
        // dialects), bare and single-quoted keys, and a Chinese key.
        let text = "{\n  // 字符串约束\n  tag: 'ab',\n  '名称': '哈',\n  code: \"abc\\\"d\",\n  exact: \"12345\",\n  both: \"zz\",\n  weird: \"q\",\n}\n";
        let hover = hover_at(&registry, text, offset_after(text, "tag"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nLength: at most 3 characters\n\n"
        );
        assert_eq!(&text[hover.range], "tag");

        // The value of a single-quoted key: same answer, ranged over 'ab'.
        let hover = hover_at(&registry, text, offset_after(text, "'ab'"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nLength: at most 3 characters\n\n"
        );
        assert_eq!(&text[hover.range], "'ab'");

        // 中文 key and value: the length contract is about characters and the
        // description is the schema's own.
        let hover = hover_at(&registry, text, offset_after(text, "'名称'"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\n中文名。\n\nLength: 1 to 2 characters\n\n"
        );
        assert_eq!(&text[hover.range], "'名称'");
        let hover = hover_at(&registry, text, offset_after(text, "'哈'"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\n中文名。\n\nLength: 1 to 2 characters\n\n"
        );

        // minLength ∩ maxLength on one object, and across `allOf`
        // ([1,∞) ∩ [3,∞) ∩ (-∞,9] = [3, 9] characters).
        let hover = hover_at(&registry, text, offset_after(text, "code"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nLength: at least 4 characters\n\n"
        );
        let hover = hover_at(&registry, text, offset_after(text, "exact"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nLength: 5 characters\n\n"
        );
        let hover = hover_at(&registry, text, offset_after(text, "both"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nLength: 3 to 9 characters\n\n"
        );

        // The pattern that cannot be compiled: declared, but honestly not
        // presented as enforced.
        let hover = hover_at(&registry, text, offset_after(text, "weird"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nPattern: `^[a-z` (declared, not enforced by this engine)\n\n"
        );

        // A comment owns its interior: nothing is claimed inside it, and a
        // half-written document still answers the key it has typed.
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "字符串约") + TextSize::of("字"),
        );
        assert!(analysis.hover.is_none(), "inside a comment");
        let partial = "{ code: \"ab";
        let hover = hover_at(&registry, partial, TextSize::new(partial.len() as u32));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nLength: at least 4 characters\n\n"
        );
    }

    #[test]
    fn hover_array_object_constraints() {
        // Independent contract: `minItems`/`maxItems` bound the number of
        // array elements, `minProperties`/`maxProperties` the number of
        // members, `uniqueItems` forbids duplicates, and `required` names the
        // keys any applicable object demands (a union — one object requiring
        // `a` and another `b` means both). Applicable objects intersect the
        // counts, exactly as for numeric bounds.
        let schema = r#"{"type":"object","properties":{
            "rows":{"type":"array","minItems":1,"maxItems":4,"uniqueItems":true,
                    "items":{"type":"string","maxLength":3},
                    "description":"Table rows."},
            "pair":{"type":"array","minItems":2,"maxItems":2},
            "lo":{"type":"array","minItems":3},
            "hi":{"type":"array","maxItems":6},
            "bundle":{"type":"object","minProperties":2,"maxProperties":5,
                      "required":["a","b"]},
            "tightObj":{"type":"object","minProperties":1,
                        "allOf":[{"minProperties":4},{"maxProperties":6}]}
        }}"#;
        let registry = schema_registry(schema);
        let text = "{\n  rows: ['a', 'b'],\n  // 数组与对象\n  bundle: { a: 1 },\n  tightObj: {},\n  pair: [1, 2], lo: [], hi: [],\n}\n";

        // Key position: the array's own count contract, its description, and
        // the uniqueness line — three distinct facts of the fixture.
        let hover = hover_at(&registry, text, offset_after(text, "rows"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`array`\n\nTable rows.\n\nItems: 1 to 4\n\nItems must be unique\n\n"
        );
        assert_eq!(&text[hover.range], "rows");

        // Value position (caret on `[`, after the colon): the array's own
        // constraints, never an element's.
        let hover = hover_at(&registry, text, at(text, "['a'"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`array`\n\nTable rows.\n\nItems: 1 to 4\n\nItems must be unique\n\n"
        );

        // Element positions — just after `[`, and just after the array comma —
        // answer from the *element* schema, not the parent array's key list.
        let element_body = "`string`\n\nLength: at most 3 characters\n\n";
        let hover = hover_at(&registry, text, at(text, "['a'") + TextSize::of("["));
        assert_eq!(hover_body(&hover.markdown), element_body);
        let hover = hover_at(&registry, text, offset_after(text, "'a',"));
        assert_eq!(hover_body(&hover.markdown), element_body);
        let hover = hover_at(&registry, text, offset_after(text, "'a'"));
        assert_eq!(hover_body(&hover.markdown), element_body);
        assert_eq!(&text[hover.range], "'a'");

        // Exactly-one form when both bounds agree; one-sided forms name only
        // what is declared.
        let hover = hover_at(&registry, text, offset_after(text, "pair"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`array`\n\nItems: exactly 2\n\n"
        );
        let hover = hover_at(&registry, text, offset_after(text, "lo"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`array`\n\nItems: at least 3\n\n"
        );
        let hover = hover_at(&registry, text, offset_after(text, "hi"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`array`\n\nItems: at most 6\n\n"
        );

        // Object member counts with an explicit unit, plus the required union.
        let bundle_body = "`object`\n\nProperties: 2 to 5\n\nRequired: `a`, `b`\n\n";
        let hover = hover_at(&registry, text, offset_after(text, "bundle"));
        assert_eq!(hover_body(&hover.markdown), bundle_body);
        // The value position of `bundle` (on its `{`) is the same answer.
        let hover = hover_at(&registry, text, at(text, "{ a: 1 }"));
        assert_eq!(hover_body(&hover.markdown), bundle_body);
        // A key position just inside the nested object — the `{` starts it —
        // also belongs to `bundle`, not to the root.
        let hover = hover_at(&registry, text, offset_after(text, "bundle: { "));
        assert_eq!(hover_body(&hover.markdown), bundle_body);

        // `allOf` member-count aggregation: [1,∞) ∩ [4,∞) ∩ (-∞,6] = [4, 6].
        let hover = hover_at(&registry, text, offset_after(text, "tightObj"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`object`\n\nProperties: 4 to 6\n\n"
        );

        // The object-level comma after `rows`' value is a key position of the
        // root; a comment interior and the end of the document say nothing.
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            offset_after(text, "],"),
        );
        assert_eq!(
            hover_body(&analysis.hover.expect("root at a comma").markdown),
            "`object`\n\n"
        );
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "与对象") + TextSize::of("对"),
        );
        assert!(analysis.hover.is_none(), "inside a comment");
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            TextSize::new(text.len() as u32),
        );
        assert!(analysis.hover.is_none(), "after the document ends");
    }

    #[test]
    fn hover_const_enum_default() {
        // Independent contract: `enum` lists the values that satisfy the node
        // and `allOf` narrows that list by intersection (a value must be in
        // every set at once — the first object's list alone over-reports);
        // `const` names exactly one value; `default` is the schema's own
        // default, not the document's value; `deprecated` is the schema's own
        // marker. Strings keep ASCII quotes inside a code span, numbers and
        // booleans keep their own literal type inside a code span, escapes are
        // preserved — all from the fixture, none invented.
        let schema = r#"{"type":"object","properties":{
            "pin":{"const":"abc","description":"Fixed."},
            "mode":{"enum":["fast","slow"],"default":"slow"},
            "narrow":{"enum":["fast","slow","bold"],
                      "allOf":[{"enum":["slow","bold"]}]},
            "quote":{"const":"a\"b"},
            "rocket":{"const":"🚀"},
            "num":{"const":7},
            "flag":{"enum":[true,false],"default":true,"deprecated":true},
            "dual":{"const":"same","allOf":[{"const":"same"},{"const":"other"}]}
        }}"#;
        let registry = schema_registry(schema);
        let text = "{\n  // 常量与枚举\n  pin: \"abc\",\n  mode: 'slow',\n  narrow: \"bold\",\n  quote: \"a\\\"b\",\n  rocket: \"🚀\",\n  num: 7,\n  flag: true,\n  dual: \"same\",\n}\n";

        // A const with a description but no default: the hover must not turn
        // the const into a default, nor claim an enumeration.
        let hover = hover_at(&registry, text, offset_after(text, "pin"));
        assert_eq!(
            hover_body(&hover.markdown),
            "Fixed.\n\nConstant: `\"abc\"`\n\n"
        );
        assert!(!hover.markdown.contains("Default:"), "{}", hover.markdown);
        assert!(!hover.markdown.contains("Allowed:"), "{}", hover.markdown);

        // Enum in schema order, then the schema's own default.
        let hover = hover_at(&registry, text, offset_after(text, "mode"));
        assert_eq!(
            hover_body(&hover.markdown),
            "Allowed: `\"fast\"`, `\"slow\"`\n\nDefault: `\"slow\"`\n\n"
        );
        assert!(
            !hover.markdown.contains("_Deprecated._"),
            "a marker the fixture does not declare: {}",
            hover.markdown
        );
        // The value `'slow'` answers with the same contract, ranged over the
        // single-quoted token.
        let hover = hover_at(&registry, text, offset_after(text, "'slow'"));
        assert_eq!(
            hover_body(&hover.markdown),
            "Allowed: `\"fast\"`, `\"slow\"`\n\nDefault: `\"slow\"`\n\n"
        );
        assert_eq!(&text[hover.range], "'slow'");

        // `allOf` narrows the enumerated set: {fast,slow,bold} ∩ {slow,bold}.
        let hover = hover_at(&registry, text, offset_after(text, "narrow"));
        assert_eq!(
            hover_body(&hover.markdown),
            "Allowed: `\"slow\"`, `\"bold\"`\n\n"
        );
        assert!(
            !hover.markdown.contains("fast"),
            "the intersection must not over-report: {}",
            hover.markdown
        );

        // Escaped quotes, emoji and bare numbers render from the fixture's
        // values exactly.
        let hover = hover_at(&registry, text, offset_after(text, "quote"));
        assert_eq!(hover_body(&hover.markdown), "Constant: `\"a\\\"b\"`\n\n");
        let hover = hover_at(&registry, text, offset_after(text, "rocket"));
        assert_eq!(hover_body(&hover.markdown), "Constant: `\"🚀\"`\n\n");
        let hover = hover_at(&registry, text, offset_after(text, "num"));
        assert_eq!(hover_body(&hover.markdown), "Constant: `7`\n\n");
        let hover = hover_at(&registry, text, offset_after(text, "num: 7"));
        assert_eq!(hover_body(&hover.markdown), "Constant: `7`\n\n");
        assert_eq!(&text[hover.range], "7");

        // Booleans enumerate bare; the deprecated marker is the schema's own.
        let hover = hover_at(&registry, text, offset_after(text, "flag"));
        assert_eq!(
            hover_body(&hover.markdown),
            "Allowed: `true`, `false`\n\nDefault: `true`\n\n_Deprecated._\n\n"
        );
        let hover = hover_at(&registry, text, offset_after(text, "true"));
        assert_eq!(
            hover_body(&hover.markdown),
            "Allowed: `true`, `false`\n\nDefault: `true`\n\n_Deprecated._\n\n"
        );
        assert_eq!(&text[hover.range], "true");

        // Two consts that disagree name both, de-duplicated, in applicable
        // order — a reader sees that no value satisfies both.
        let hover = hover_at(&registry, text, offset_after(text, "dual"));
        assert_eq!(
            hover_body(&hover.markdown),
            "Constant: `\"same\"`, `\"other\"`\n\n"
        );

        // The body carries no provenance trailer; the identity still does, and
        // still answers the diagnostic `resultId`.
        let hover = hover_at(&registry, text, offset_after(text, "flag"));
        assert!(!hover.markdown.contains("_Schema:"), "{}", hover.markdown);
        assert!(!hover.markdown.contains("\n---\n"), "{}", hover.markdown);
        let identity = registry
            .identity(ConfigRole::ProjectBuildProfile)
            .expect("identity");
        assert!(
            !hover.markdown.contains(identity.provenance().as_str()),
            "the identity text must not leak into hover: {}",
            hover.markdown
        );
        let analysis = registry.analyze(
            &document(text),
            ConfigRole::ProjectBuildProfile,
            at(text, "与枚举") + TextSize::of("枚"),
        );
        assert!(analysis.hover.is_none(), "inside a comment");
    }

    /// Every enumerated literal — string, number, boolean and null — is an
    /// inline code span on both key and value hover, strings keep ASCII U+0022,
    /// and non-strings keep their own literal type (no quotes).
    #[test]
    fn hover_renders_every_enum_literal_as_a_code_span() {
        let schema = r#"{"type":"object","properties":{
            "apiType":{"enum":["faMode","stageMode"]},
            "level":{"enum":[1,2.5,-3]},
            "enabled":{"enum":[true,false]},
            "nothing":{"enum":[null]},
            "choice":{"enum":["only"]},
            "empty":{"enum":[],"description":"No value satisfies this."}
        }}"#;
        let registry = schema_registry(schema);
        let text = r#"{ apiType: "stageMode", level: 2.5, enabled: true, nothing: null, choice: "only", empty: 1 }"#;

        let cases = [
            ("apiType", "Allowed: `\"faMode\"`, `\"stageMode\"`\n\n"),
            (
                "\"stageMode\"",
                "Allowed: `\"faMode\"`, `\"stageMode\"`\n\n",
            ),
            ("level", "Allowed: `1`, `2.5`, `-3`\n\n"),
            ("2.5", "Allowed: `1`, `2.5`, `-3`\n\n"),
            ("enabled", "Allowed: `true`, `false`\n\n"),
            ("true", "Allowed: `true`, `false`\n\n"),
            ("nothing", "Allowed: `null`\n\n"),
            ("null", "Allowed: `null`\n\n"),
            ("choice", "Allowed: `\"only\"`\n\n"),
        ];
        for (needle, expected) in cases {
            let hover = hover_at(&registry, text, offset_after(text, needle));
            assert_eq!(hover_body(&hover.markdown), expected, "at {needle}");
            assert!(
                !hover.markdown.contains('\u{201c}') && !hover.markdown.contains('\u{201d}'),
                "hover must carry ASCII quotes, not smart punctuation: {}",
                hover.markdown
            );
            assert!(
                !hover.markdown.contains("_Schema:"),
                "no provenance trailer: {}",
                hover.markdown
            );
        }

        // An empty `enum` states no allowed value at all: the description is
        // shown, an `Allowed:` line is not invented.
        let hover = hover_at(&registry, text, offset_after(text, "empty"));
        assert_eq!(
            hover_body(&hover.markdown),
            "No value satisfies this.\n\n",
            "{}",
            hover.markdown
        );
        assert!(!hover.markdown.contains("Allowed:"), "{}", hover.markdown);
    }

    /// Backticks, ASCII quotes, backslashes, Markdown-significant characters and
    /// Unicode survive a code span byte for byte: the fence grows past the
    /// longest backtick run and nothing is escaped a second time.
    #[test]
    fn hover_code_spans_survive_backticks_quotes_backslashes_markdown_and_unicode() {
        let schema = r#"{"type":"object","properties":{"weird":{"enum":[
            "a`b","a\"b","a\\b","*emph*","[link](x)","<b>&amp;</b>","🚀 中文",
            "`start","end`","both`quoted"," x "
        ]}}}"#;
        let registry = schema_registry(schema);
        let text = r#"{"weird": 1}"#;
        let hover = hover_at(&registry, text, offset_after(text, "weird"));
        for span in [
            r#"``"a`b"``"#,
            r#"`"a\"b"`"#,
            r#"`"a\\b"`"#,
            r#"`"*emph*"`"#,
            r#"`"[link](x)"`"#,
            r#"`"<b>&amp;</b>"`"#,
            r#"`"🚀 中文"`"#,
            r#"``"`start"``"#,
            r#"``"end`"``"#,
            r#"``"both`quoted"``"#,
            r#"`" x "`"#,
        ] {
            assert!(
                hover.markdown.contains(span),
                "the code span {span} is missing from {}",
                hover.markdown
            );
        }
        assert!(
            hover.markdown.starts_with("Allowed: "),
            "{}",
            hover.markdown
        );
        assert_eq!(
            hover.markdown.matches("`, ").count(),
            10,
            "every literal but the last is followed by a comma: {}",
            hover.markdown
        );
        assert!(
            !hover.markdown.contains('\u{201c}') && !hover.markdown.contains('\u{201d}'),
            "{}",
            hover.markdown
        );
    }

    /// The helper's guarantee is checked by rendering, not by comparing to an
    /// expected string: the generated markdown is fed to the workspace's
    /// CommonMark parser, and the single inline-code event it produces must
    /// carry exactly the original literal — boundary backticks and boundary
    /// spaces included.
    #[test]
    fn the_code_span_helper_round_trips_every_literal_through_a_markdown_parser() {
        use pulldown_cmark::{Event, Options, Parser};

        fn rendered_code_span(markdown: &str) -> String {
            let mut spans: Vec<String> = Parser::new_ext(markdown, Options::empty())
                .filter_map(|event| match event {
                    Event::Code(text) => Some(text.into_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                spans.len(),
                1,
                "expected exactly one code span in {markdown:?}"
            );
            spans.pop().expect("one code span was collected")
        }

        for literal in [
            // A backtick at either boundary abuts the fence; without padding
            // the two runs merge and the result is not a code span at all.
            "`",
            "`leading",
            "trailing`",
            "`wrapped`",
            // CommonMark strips one space from each end only when the content
            // both starts and ends with a space, so padding restores it.
            " padded ",
            // All-space content is never stripped and must stay unpadded.
            "   ",
            // A backtick run inside the literal grows the fence.
            "a``b",
            "a`b",
            // The ordinary hover case: a quoted enum value.
            "\"only\"",
        ] {
            let markdown = code_span(literal);
            assert_eq!(
                rendered_code_span(&markdown),
                literal,
                "code_span({literal:?}) produced {markdown:?}, which must render the literal"
            );
        }
    }

    /// A node with nothing reader-facing to say answers no hover at all: after
    /// the trailer removal no query may fall back to an empty or
    /// whitespace-only Markdown answer.
    #[test]
    fn a_schema_node_with_no_displayable_body_answers_no_hover() {
        let schema = r#"{"type":"object","properties":{"anonymous":{}}}"#;
        let registry = schema_registry(schema);
        let text = r#"{"anonymous": 1}"#;
        for needle in ["anonymous", "anonymous\":", "1"] {
            let analysis = registry.analyze(
                &document(text),
                ConfigRole::ProjectBuildProfile,
                offset_after(text, needle),
            );
            assert!(
                analysis.hover.is_none(),
                "at {needle} there is no body, so there must be no hover: {:?}",
                analysis.hover
            );
        }
    }

    #[test]
    fn hover_selected_branch_constraints() {
        // Independent contract: hover aggregates across `allOf` and the ONE
        // conditional branch the value selected — the rejected branch must
        // contribute nothing, so a shared property's two mutually exclusive
        // ranges never mix; a branch that could not be decided is neither
        // applied as a definite constraint nor dropped silently, but named.
        let schema = r#"{"type":"object","properties":{"kind":{"type":"string"}},
            "if":{"properties":{"kind":{"const":"a"}},"required":["kind"]},
            "then":{"properties":{
                "onlyForA":{"type":"integer","minimum":100,"exclusiveMaximum":120,
                            "description":"Applicable only in the a branch."},
                "special":{"type":"number","minimum":100}}},
            "else":{"properties":{
                "onlyForB":{"type":"string","maxLength":3,
                            "description":"Applicable only when kind is not a."},
                "special":{"type":"number","maximum":-2}}}}"#;
        let registry = schema_registry(schema);

        // kind = "a" selects `then`: onlyForA and then's `special` answer,
        // and else's -2 / length contract never appears.
        let text = "{ kind: \"a\", onlyForA: 105, special: 500 }";
        let hover = hover_at(&registry, text, offset_after(text, "onlyForA"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nApplicable only in the a branch.\n\nRange: [100, 120)\n\n"
        );
        assert_eq!(&text[hover.range], "onlyForA");
        let hover = hover_at(&registry, text, offset_after(text, "special"));
        assert_eq!(hover_body(&hover.markdown), "`number`\n\nRange: >= 100\n\n");
        assert!(
            !hover.markdown.contains("-2"),
            "the rejected branch leaked: {}",
            hover.markdown
        );
        // The value token of `special` answers the same contract.
        let hover = hover_at(&registry, text, offset_after(text, "500"));
        assert_eq!(hover_body(&hover.markdown), "`number`\n\nRange: >= 100\n\n");
        assert_eq!(&text[hover.range], "500");

        // kind = "b" selects `else`: else's facts answer, then's 100 and its
        // interval never appear.
        let text = "{ kind: \"b\", onlyForB: \"xy\", special: 7 }";
        let hover = hover_at(&registry, text, offset_after(text, "onlyForB"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`string`\n\nApplicable only when kind is not a.\n\nLength: at most 3 characters\n\n"
        );
        let hover = hover_at(&registry, text, offset_after(text, "special"));
        assert_eq!(hover_body(&hover.markdown), "`number`\n\nRange: <= -2\n\n");
        assert!(
            !hover.markdown.contains("100"),
            "the rejected branch leaked: {}",
            hover.markdown
        );

        // A property the selected branch declares: the value position after
        // the colon answers from the branch schema too.
        let text = "{ kind: \"a\", onlyForA: 105 }";
        let hover = hover_at(&registry, text, offset_after(text, "onlyForA:"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nApplicable only in the a branch.\n\nRange: [100, 120)\n\n"
        );

        // An undecided branch: the unconditional constraints are still
        // trustworthy, the branch's are withheld, and the hover says which is
        // which instead of presenting a partial answer as the whole one.
        let undecided = r##"{"type":"object",
            "properties":{"count":{"type":"integer","minimum":1,"maximum":8}},
            "if":{"$ref":"#/definitions/missing"},
            "then":{"properties":{"special":{"type":"integer","minimum":100}}}}"##;
        let registry = schema_registry(undecided);
        let text = "{ count: 5 }";
        let hover = hover_at(&registry, text, offset_after(text, "count"));
        assert_eq!(
            hover_body(&hover.markdown),
            "`integer`\n\nRange: [1, 8]\n\n\
             _A conditional branch could not be decided; \
             constraints from that branch are not shown._\n\n"
        );
        assert!(
            !hover.markdown.contains(">= 100"),
            "an undecided branch must not contribute a definite constraint: {}",
            hover.markdown
        );
        // The note is the last body line: no provenance trailer follows it.
        assert!(
            hover
                .markdown
                .ends_with("constraints from that branch are not shown._\n\n"),
            "{hover:?}"
        );
        assert!(!hover.markdown.contains("_Schema:"), "{hover:?}");
    }
}
