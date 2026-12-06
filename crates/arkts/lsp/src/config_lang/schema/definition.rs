//! Where a configuration **field** is declared inside the trusted Schema.
//!
//!  gives a recognised config key a definition link. The rest of the
//! configuration pipeline already answers *values* — a `$type:name` reference
//! resolves through the resource index, a path-valued field through the frozen
//! path index — but nothing answered the key itself, because the Schema's `$ref`
//! machinery was deliberately kept out of user navigation. This module is that
//! new contract: on a member **key** it names the exact range of the property's
//! declaration inside the Schema the session validated against, and anywhere
//! else it answers nothing.
//!
//! # A field's Schema definition is not a value's project definition
//!
//! [`crate::features::config`] asks this module only for a key position, and only
//! the **Schema** declaration comes out of it. The resource and path answers
//! describe what a *value* points at in the project; the two lists are appended,
//! never merged, so `srcEntry`'s key gets its Schema declaration while its value
//! keeps its project file, and a free-form string is answered by neither — this
//! module only ever walks from a key, so no code path here can turn an arbitrary
//! string into a location.
//!
//! # What a target names
//!
//! A [`SchemaDefinition`] is a file the editor can open, the JSON Pointer of the
//! declaration inside that Schema document, and the byte range of the declaration
//! **within the Schema's own source text**. The range is the property's key token
//! — `"name"` inside `"properties": { "name": { … } }` — because that token *is*
//! the declaration of the field. A property declared as a `$ref` reports the
//! referenced definition's own key token (`"rule"` inside `"definitions"`)
//! instead: "the corresponding property, or its reference target". A position
//! with no key token of its own (the root, a tuple element) reports its own span,
//! which is still that position's exact range.
//!
//! # Which declarations are looked for
//!
//! The walk descends the Schema **source**, not the compiled graph, because only
//! the source carries positions. At each step it collects every Schema object
//! that can legally declare the segment:
//!
//! * `properties/<name>` — a declared property;
//! * a local `$ref` (`#`-prefixed) at any Schema position — followed to its
//!   target, chain bounded by [`ConfigLimits::max_ref_depth`] and cycle-checked,
//!   with the same sibling-insensitivity as [`super::compile`] (a `$ref` present
//!   *is* the declaration, so the target is answered rather than the `$ref` site);
//! * `allOf`/`anyOf`/`oneOf` items and a conditional's `if`/`then`/`else` —
//!   **all** of them, because a combinator or an undecided branch really does have
//!   more than one legal declaration site and the contract is to name each, and
//!   because an `if` schema constrains the same instance the caret is in, so a
//!   property it declares is a property of that object;
//! * `items` (single form, or the tuple element at that index, falling back to
//!   `additionalItems`) and a Schema-valued `additionalProperties` — positions a
//!   document path passes *through*; `additionalProperties` is never *reported*
//!   as a field's declaration, because a container's contract is not the field's
//!   definition.
//!
//! `not` is not a declaration site: it states what a value must **not** match, so
//! pointing a field's definition at it would name a contract that says the
//! opposite of what the field accepts. `patternProperties` and the Schema form of
//! `dependencies` are not walked either — they belong to the per-key and offset
//! matrix issue **** owns, and a link that had to guess which pattern a key
//! matches would be exactly the fabricated target this module exists to prevent.
//!
//! # Stable answers
//!
//! Several legal targets come back in a fixed order — path, then byte offset,
//! then pointer — with duplicates collapsed, so two runs over one snapshot
//! produce byte-identical results.
//!
//! # Fail closed, with zero query-time IO
//!
//! Every target derives from the Schema source the load published
//! ([`SchemaDefinitionSource`], built inside [`super::registry`]'s `load_role` from the
//! bytes whose SHA-256 the adapter verified); a query only walks that tree and
//! opens nothing. Each of these is a deliberate empty answer rather than a guess:
//!
//! * a role whose Schema state is `NoSchema`/`Unavailable`;
//! * a caret on anything but a member key — a value, a comment, punctuation, EOF;
//! * a document that does not parse, or whose tree hit a budget: a tree that lost
//!   bytes cannot hold an honest range;
//! * a key the Schema does not declare at that path (the walk stops at the first
//!   segment it cannot name, so an unknown field never inherits an ancestor's
//!   declaration);
//! * a `$ref` that is not local, does not resolve, or is past the reference
//!   budget — no reachable declaration means no claimed location, even though the
//!   property's own member exists;
//! * a declaration whose value is not a Schema, or a `properties` keyword that is
//!   not an object;
//! * an archive-backed Schema with no published read-only representation
//!   ([`SchemaPresentation::Unpublished`]).
//!
//! Every target that survives is then *verified*: its pointer is re-resolved
//! against the same tree and must land on the same range, so an escaping or
//! descent slip reports nothing instead of pointing a user at unrelated bytes.
//!
//! # Where an archive Schema's openable bytes come from
//!
//! Two verified adapter entries live only inside a version-stamped `*.jar`, where
//! a `file:` URI would open bytes no editor can read. Such a member's bytes are
//! therefore published under the caller's own cache root as a read-only,
//! content-addressed file, and [`SchemaPresentation::ArchiveMirror`] names the
//! file this module reports its ranges against.
//!
//! Publishing is deliberately **not** this module's job: [`super::mirror`] owns
//! the whole mirror lifecycle — replace on a new digest, `clear` on shutdown,
//! read-only bytes, never the toolchain root, nothing outside the cache root —
//! and it is the only module in `config_lang` that writes a file (`super::registry`
//! stays the single load-time *read* point). Keeping the
//! write seam in its own file is what lets the lexical IO guard allowlist *that
//! file* as load-time-only while this one, which a query does run, carries no such
//! allowance. A role whose mirror could not be published degrades to
//! [`SchemaPresentation::Unpublished`]: its fields have no definition link even
//! though the Schema still validates, and no location is invented.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use text_size::{TextRange, TextSize};

use super::super::model::ConfigLimits;
use super::super::syntax::{Cst, CstKind, CstLimits, NodeId};
use crate::text::LineIndex;

/// The keyword holding a Schema object's declared properties.
const PROPERTIES: &str = "properties";
/// The keyword holding one array element's Schema.
const ITEMS: &str = "items";
/// The keyword holding the tail of a tuple.
const ADDITIONAL_ITEMS: &str = "additionalItems";
/// The keyword holding the Schema for unnamed properties.
const ADDITIONAL_PROPERTIES: &str = "additionalProperties";
/// The keyword naming a re-usable definition from a property.
const REF: &str = "$ref";

/// Combinator and conditional keywords whose items all declare the same value.
///
/// `not` is deliberately absent (see the module header): its schema describes an
/// excluded shape, not the field's contract.
const BRANCH_KEYWORDS: &[&str] = &["allOf", "anyOf", "oneOf", "if", "then", "else"];

/// How many Schema positions one definition walk may inspect before it says it
/// stopped.
///
/// One document path's declaration chain in a vendor Schema is tens of positions
/// deep, never thousands; the bound exists so a pathological Schema (a `oneOf` of
/// `oneOf`s over a wide tuple) costs bounded work and reports the shortfall
/// instead of spinning.
const MAX_WALKED_POSITIONS: usize = 8_192;

/// How many locations one field's definition answer may carry.
const MAX_TARGETS: usize = 64;

/// Where the editor can open a loaded Schema's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaPresentation {
    /// A file in the user's own installation, opened directly. hapx never writes
    /// to it; the recorded SHA-256 is what says these are the verified bytes.
    VendorFile { path: PathBuf },
    /// A Schema that exists only as an archive member, published read-only below
    /// the caller's cache root at load time (see [`super::mirror`]). `archive` and
    /// `member` stay in the value so an answer can name where the bytes came from.
    ArchiveMirror {
        path: PathBuf,
        archive: PathBuf,
        member: String,
    },
    /// No openable representation was published, so the role's fields have no
    /// definition link even though the Schema still validates.
    Unpublished { reason: String },
}

impl SchemaPresentation {
    /// The file a definition target would be reported in, when there is one.
    pub fn path(&self) -> Option<&Path> {
        match self {
            SchemaPresentation::VendorFile { path }
            | SchemaPresentation::ArchiveMirror { path, .. } => Some(path),
            SchemaPresentation::Unpublished { .. } => None,
        }
    }

    /// Whether the bytes behind this presentation live inside an archive.
    pub fn is_archive_backed(&self) -> bool {
        matches!(self, SchemaPresentation::ArchiveMirror { .. })
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            SchemaPresentation::VendorFile { .. } => "vendor-file",
            SchemaPresentation::ArchiveMirror { .. } => "archive-mirror",
            SchemaPresentation::Unpublished { .. } => "unpublished",
        }
    }
}

/// One Schema's source text with its lossless tree, built at load time.
///
/// This is the only thing a definition query reads: the same bytes the adapter
/// hash-verified, parsed by the crate's own tolerant tree, so every range handed
/// out is a real byte range of the file the editor will open. Note that a
/// recorded [`super::registry::EnumAmendment`] widens an `enum` **value** array
/// in the in-memory copy the compiler sees; it never adds, moves or renames a
/// property declaration, so the ranges published here still describe the bytes on
/// disk exactly.
#[derive(Debug, Clone)]
pub struct SchemaDefinitionSource {
    cst: Cst,
    /// The line index over the Schema text, built once at load so projecting a
    /// range never re-lexes the file per query.
    line_index: LineIndex,
    presentation: SchemaPresentation,
}

impl SchemaDefinitionSource {
    /// Parse `text` into the tree one definition walk reads, or `None` when the
    /// tree is degraded or holds a syntax error — a tree that lost bytes cannot
    /// hold an honest range, and the role then keeps its Schema for validation
    /// with no definition links at all.
    pub fn build(
        text: &str,
        presentation: SchemaPresentation,
        limits: &ConfigLimits,
    ) -> Option<SchemaDefinitionSource> {
        let cst = Cst::parse_with_limits(text, &CstLimits::from_config_limits(limits));
        if cst.is_degraded() || !cst.errors().is_empty() {
            return None;
        }
        let line_index = LineIndex::new(text);
        Some(SchemaDefinitionSource {
            cst,
            line_index,
            presentation,
        })
    }

    pub fn text(&self) -> &str {
        self.cst.text()
    }

    pub fn line_index(&self) -> &LineIndex {
        &self.line_index
    }

    pub fn presentation(&self) -> &SchemaPresentation {
        &self.presentation
    }

    /// The text a range covers.
    pub fn text_at(&self, range: TextRange) -> Option<&str> {
        let text = self.text();
        let start = usize::from(range.start());
        let end = usize::from(range.end());
        if start > end || end > text.len() {
            return None;
        }
        text.get(start..end)
    }
}

/// What kind of declaration a target names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaDefinitionKind {
    /// The property's own member inside a `properties` object.
    Property,
    /// The definition a property's `$ref` resolves to.
    RefTarget,
}

impl SchemaDefinitionKind {
    pub const fn name(self) -> &'static str {
        match self {
            SchemaDefinitionKind::Property => "property",
            SchemaDefinitionKind::RefTarget => "ref-target",
        }
    }
}

/// One field's Schema declaration: which file opens, what the Schema calls this
/// position, and the exact bytes of the declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDefinition {
    /// The file the editor opens (the vendor file, or a read-only mirror).
    pub file: PathBuf,
    /// The JSON Pointer of the declaration inside the Schema document.
    pub pointer: String,
    /// The declaration's byte range in the Schema's own source text.
    pub range: TextRange,
    /// The property name the declaration names.
    pub name: String,
    /// Whether this is the property itself or the target of its `$ref`.
    pub kind: SchemaDefinitionKind,
    /// The document path the answer was walked from, for a provenance line.
    pub document_path: Vec<String>,
}

impl SchemaDefinition {
    /// The identity a stable answer is ordered and deduplicated by.
    fn sort_key(&self) -> (String, u64, String) {
        (
            self.file.to_string_lossy().into_owned(),
            u64::from(u32::from(self.range.start())),
            self.pointer.clone(),
        )
    }
}

/// The answer to one definition query: the targets, plus what the walk refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaDefinitionOutcome {
    /// The targets, in the stable order [`SchemaDefinition::sort_key`] defines.
    pub definitions: Vec<SchemaDefinition>,
    /// One line per position the walk could not honour: an unresolvable `$ref`, a
    /// non-Schema declaration, a budget it stopped at. Nothing here silently
    /// claims completeness it did not reach.
    pub notes: Vec<String>,
}

impl SchemaDefinitionOutcome {
    /// No target and no note: not a key, no Schema, a broken document.
    pub fn empty() -> SchemaDefinitionOutcome {
        SchemaDefinitionOutcome::default()
    }

    /// Whether the walk said it stopped early somewhere.
    pub fn is_truncated(&self) -> bool {
        self.notes.iter().any(|note| {
            note.contains("budget") || note.contains("too deep") || note.contains("further")
        })
    }
}

/// A position in the Schema source: its node, the pointer naming it, and the key
/// token that declared it when it is an object member's value.
#[derive(Debug, Clone)]
struct Position {
    node: NodeId,
    pointer: String,
    /// The member's key token range when this position is a member's value.
    key_range: Option<TextRange>,
}

impl Position {
    /// The range a definition at this position reports: the declaring key token
    /// when there is one, the position's own span otherwise.
    fn target_range(&self, cst: &Cst) -> TextRange {
        self.key_range.unwrap_or_else(|| cst.node_range(self.node))
    }
}

/// A property's declaration as found in the Schema source.
struct Declaration {
    /// The declaring key token's range.
    key_range: TextRange,
    /// The property's Schema node.
    value: NodeId,
    /// The pointer naming the declaration.
    pointer: String,
}

/// Answer for the caret at `offset` in `document`, whose role's Schema is
/// `source`.
///
/// The offset is attributed by the evaluator's own caret logic — the same
/// boundary rules hover and completion follow, so a key's start byte belongs to
/// the `{`, `,` or `:` before it and its end byte belongs to the key — and an
/// answer is produced only for a member **key**.
pub fn definitions_at(
    source: &SchemaDefinitionSource,
    document: &super::super::syntax::ConfigDocument,
    offset: TextSize,
    limits: &ConfigLimits,
) -> SchemaDefinitionOutcome {
    if !document.is_structurally_complete() || document.cst().is_degraded() {
        return SchemaDefinitionOutcome::empty();
    }
    let caret = super::evaluate::Caret::at(document.cst(), offset);
    if !caret.key || caret.says_nothing {
        return SchemaDefinitionOutcome::empty();
    }
    let Some(key) = caret.key_name else {
        return SchemaDefinitionOutcome::empty();
    };
    let mut path = caret.path;
    path.push(key);
    declare(source, &path, limits)
}

/// The declaration walk for one document path — property names and array indices
/// from the document root down to the field.
///
/// Used directly by tests and by [`definitions_at`]; the path is what the
/// document says, never a Schema-side guess.
pub fn declare(
    source: &SchemaDefinitionSource,
    path: &[String],
    limits: &ConfigLimits,
) -> SchemaDefinitionOutcome {
    if path.is_empty() {
        return SchemaDefinitionOutcome::empty();
    }
    let cst = &source.cst;
    let Some(root) = cst.root_value() else {
        return SchemaDefinitionOutcome::empty();
    };
    // Only an object Schema (or a boolean one, which declares nothing) can hold a
    // declaration; a root that is a string or an array is not a Schema document.
    if !matches!(cst.node(root).kind, CstKind::Object | CstKind::Literal) {
        return SchemaDefinitionOutcome::empty();
    }
    let mut walker = Walker {
        cst,
        presentation: &source.presentation,
        limits,
        visited: BTreeSet::new(),
        walked: 0,
        notes: Vec::new(),
    };
    let root_position = Position {
        node: root,
        pointer: String::new(),
        key_range: None,
    };
    let mut targets: Vec<SchemaDefinition> = Vec::new();
    let mut frontier = vec![root_position];
    for (depth, segment) in path.iter().enumerate() {
        let is_final = depth + 1 == path.len();
        let mut next: Vec<Position> = Vec::new();
        for position in frontier {
            // One fresh cycle guard per position: a recursive Schema closes here
            // exactly as the compiler's memoized `$ref` table closes it.
            walker.visited.clear();
            for object in walker.declaring_objects(&position) {
                if is_final {
                    if let Some(found) = walker.property_declaration(&object, segment, path) {
                        targets.push(found);
                    }
                } else {
                    next.extend(walker.child_positions(&object, segment));
                }
            }
        }
        if next.is_empty() && !is_final {
            // The path leaves the Schema's declared shape: an intermediate the
            // Schema names no property for. Nothing below it can be claimed.
            break;
        }
        frontier = next;
    }
    targets.sort_by_key(|target| target.sort_key());
    targets.dedup_by(|left, right| {
        left.sort_key() == right.sort_key() && left.name == right.name && left.kind == right.kind
    });
    if targets.len() > MAX_TARGETS {
        let dropped = targets.split_off(MAX_TARGETS);
        walker.note(format!(
            "definition walk kept the first {MAX_TARGETS} declaration(s) and dropped {} \
             further ones for `{}`",
            dropped.len(),
            path.last().map(String::as_str).unwrap_or_default()
        ));
    }
    let definitions = walker.verify(targets);
    SchemaDefinitionOutcome {
        definitions,
        notes: walker.notes,
    }
}

/// The walk's state over one Schema source.
struct Walker<'a> {
    cst: &'a Cst,
    presentation: &'a SchemaPresentation,
    limits: &'a ConfigLimits,
    /// Pointers already reached through a `$ref` on the way in, so a recursive
    /// Schema costs a finite walk.
    visited: BTreeSet<String>,
    walked: usize,
    notes: Vec<String>,
}

impl Walker<'_> {
    fn note(&mut self, reason: String) {
        if self.notes.len() < 32 && !self.notes.contains(&reason) {
            self.notes.push(reason);
        }
    }

    /// Whether the walk may inspect one more Schema position.
    fn spend(&mut self) -> bool {
        if self.walked >= MAX_WALKED_POSITIONS {
            self.note(
                "definition walk hit its Schema-position budget; later declaration sites \
                 were not inspected"
                    .to_string(),
            );
            return false;
        }
        self.walked += 1;
        true
    }

    fn ref_budget(&self) -> usize {
        self.limits.max_ref_depth
    }

    /// Every Schema object position that can legally declare a property of the
    /// value at `position`, in source order.
    fn declaring_objects(&mut self, position: &Position) -> Vec<Position> {
        let mut out = Vec::new();
        self.collect(position, 0, &mut out);
        out
    }

    fn collect(&mut self, position: &Position, depth: usize, out: &mut Vec<Position>) {
        if !self.spend() {
            return;
        }
        let Some(resolved) = self.dereference(position, depth) else {
            return;
        };
        if !matches!(self.cst.node(resolved.node).kind, CstKind::Object) {
            // `true`/`false` accept or deny everything and declare no property;
            // anything else at a Schema position is not a Schema.
            return;
        }
        out.push(resolved.clone());
        if depth >= self.ref_budget() {
            self.note(format!(
                "branch aggregation at `{}` is deeper than the {}-level budget; the rest \
                 was not inspected",
                resolved.pointer,
                self.ref_budget()
            ));
            return;
        }
        for keyword in BRANCH_KEYWORDS {
            let Some(member) = self.cst.member(resolved.node, keyword) else {
                continue;
            };
            let Some(value) = self.cst.member_value(member) else {
                continue;
            };
            let base = format!("{}/{}", resolved.pointer, escape(keyword));
            match self.cst.node(value).kind {
                CstKind::Array => {
                    for (index, item) in self.cst.array_items(value).into_iter().enumerate() {
                        self.collect(
                            &Position {
                                node: item,
                                pointer: format!("{base}/{index}"),
                                key_range: None,
                            },
                            depth + 1,
                            out,
                        );
                    }
                }
                CstKind::Object => {
                    let key_range = self
                        .cst
                        .member_key(member)
                        .map(|key| self.cst.node_range(key));
                    self.collect(
                        &Position {
                            node: value,
                            pointer: base,
                            key_range,
                        },
                        depth + 1,
                        out,
                    );
                }
                // `allOf: true` constrains nothing and declares nothing.
                CstKind::Literal => {}
                _ => self.note(format!(
                    "`{base}` is not a Schema, so it declares no properties"
                )),
            }
        }
    }

    /// Follow `position`'s `$ref`, if it declares one; `None` when a present
    /// reference names nothing this Schema can reach.
    fn dereference(&mut self, position: &Position, depth: usize) -> Option<Position> {
        if !matches!(self.cst.node(position.node).kind, CstKind::Object) {
            return Some(position.clone());
        }
        let Some(reference) = self.string_member(position.node, REF) else {
            return Some(position.clone());
        };
        let Some(fragment) = reference.strip_prefix('#') else {
            self.note(format!(
                "$ref `{reference}` is not a local reference, so no definition is claimed"
            ));
            return None;
        };
        if depth >= self.ref_budget() {
            self.note(format!(
                "$ref `{reference}` is nested past the {}-level reference budget; the \
                 definition was not followed",
                self.ref_budget()
            ));
            return None;
        }
        let pointer = unescape_pointer(fragment);
        if pointer != position.pointer && !self.visited.insert(pointer.clone()) {
            // Already on the way in: its declarations are inspected from there.
            return None;
        }
        match self.resolve_pointer(&pointer) {
            Some(target) => Some(target),
            None => {
                self.note(format!(
                    "$ref `{reference}` does not resolve in this Schema, so no definition \
                     is claimed for the property"
                ));
                None
            }
        }
    }

    /// The node a local JSON Pointer names, with the key token that declared it
    /// when the pointer ends on an object member.
    fn resolve_pointer(&self, pointer: &str) -> Option<Position> {
        let root = self.cst.root_value()?;
        if pointer.is_empty() {
            return Some(Position {
                node: root,
                pointer: String::new(),
                key_range: None,
            });
        }
        let mut current = root;
        let mut built = String::new();
        let mut key_range = None;
        for segment in pointer.split('/').skip(1) {
            let segment = unescape_segment(segment);
            built.push('/');
            built.push_str(&escape(&segment));
            match self.cst.node(current).kind {
                CstKind::Object => {
                    let member = self.cst.member(current, &segment)?;
                    key_range = Some(self.cst.node_range(self.cst.member_key(member)?));
                    current = self.cst.member_value(member)?;
                }
                CstKind::Array => {
                    let index = segment.parse::<usize>().ok()?;
                    current = *self.cst.array_items(current).get(index)?;
                    // An array element declares no key of its own; the position
                    // reports its own span, which is how the walk builds it too.
                    key_range = None;
                }
                _ => return None,
            }
        }
        Some(Position {
            node: current,
            pointer: built,
            key_range,
        })
    }

    /// The declaration of `name` on the Schema object at `object`.
    fn property_declaration(
        &mut self,
        object: &Position,
        name: &str,
        path: &[String],
    ) -> Option<SchemaDefinition> {
        let declared = self.declaration(object, name)?;
        let file = self.presentation.path()?.to_path_buf();
        let document_path = path.to_vec();
        let position = Position {
            node: declared.value,
            pointer: declared.pointer.clone(),
            key_range: Some(declared.key_range),
        };
        if self.string_member(declared.value, REF).is_some() {
            // A property declared as a `$ref`: the referenced definition is the
            // answer. An unresolvable or remote reference therefore answers
            // nothing, rather than pointing at a member whose Schema this is not.
            // A chain (`a` → `b` → the shape) is followed to its end, because a
            // pointer that names another pointer declares nothing yet; the walk
            // stops at the first position that carries no `$ref` of its own, and
            // a chain that never ends, or that leaves the Schema, answers nothing.
            let mut target = self.dereference(&position, 0)?;
            let mut hop = 1;
            while hop <= self.ref_budget() {
                if self.string_member(target.node, REF).is_none() {
                    break;
                }
                let next = self.dereference(&target, hop)?;
                if next.pointer == target.pointer && next.node == target.node {
                    break;
                }
                target = next;
                hop += 1;
            }
            if hop > self.ref_budget() && self.string_member(target.node, REF).is_some() {
                self.note(format!(
                    "the `$ref` chain from `{}` is longer than the {}-level reference                      budget, so no definition is claimed",
                    position.pointer,
                    self.ref_budget()
                ));
                return None;
            }
            if target.pointer == position.pointer && target.node == position.node {
                // `{"$ref": "#/properties/x"}` on the property itself: the
                // reference names the very position it stands in, so the
                // property's own declaration is the honest answer.
                return Some(SchemaDefinition {
                    file,
                    pointer: declared.pointer,
                    range: declared.key_range,
                    name: name.to_string(),
                    kind: SchemaDefinitionKind::Property,
                    document_path,
                });
            }
            return Some(SchemaDefinition {
                file,
                pointer: target.pointer.clone(),
                range: target.target_range(self.cst),
                name: name.to_string(),
                kind: SchemaDefinitionKind::RefTarget,
                document_path,
            });
        }
        Some(SchemaDefinition {
            file,
            pointer: declared.pointer,
            range: declared.key_range,
            name: name.to_string(),
            kind: SchemaDefinitionKind::Property,
            document_path,
        })
    }

    /// The property's own member: `properties/<name>` on the object at `object`.
    fn declaration(&self, object: &Position, name: &str) -> Option<Declaration> {
        if !matches!(self.cst.node(object.node).kind, CstKind::Object) {
            return None;
        }
        let properties = self.cst.member(object.node, PROPERTIES)?;
        let properties_value = self.cst.member_value(properties)?;
        if !matches!(self.cst.node(properties_value).kind, CstKind::Object) {
            return None;
        }
        let member = self.cst.member(properties_value, name)?;
        let key = self.cst.member_key(member)?;
        let value = self.cst.member_value(member)?;
        // A declaration whose value is not a Schema names no shape, so it is not
        // a definition of the field.
        if !matches!(
            self.cst.node(value).kind,
            CstKind::Object | CstKind::Literal
        ) {
            return None;
        }
        Some(Declaration {
            key_range: self.cst.node_range(key),
            value,
            pointer: format!(
                "{}/{}/{}",
                object.pointer,
                escape(PROPERTIES),
                escape(&self.cst.key_text(key)?)
            ),
        })
    }

    /// The Schema positions a document path passes through at `segment`.
    fn child_positions(&mut self, object: &Position, segment: &str) -> Vec<Position> {
        if !matches!(self.cst.node(object.node).kind, CstKind::Object) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(declared) = self.declaration(object, segment) {
            out.push(Position {
                node: declared.value,
                pointer: declared.pointer,
                key_range: Some(declared.key_range),
            });
            return out;
        }
        // An array index passes through `items`: the single-Schema form, or the
        // tuple element at that index, falling back to `additionalItems`.
        if segment.parse::<usize>().is_ok() {
            let Some(items_member) = self.cst.member(object.node, ITEMS) else {
                return out;
            };
            let Some(items) = self.cst.member_value(items_member) else {
                return out;
            };
            let base = format!("{}/{}", object.pointer, escape(ITEMS));
            let key_range = self
                .cst
                .member_key(items_member)
                .map(|key| self.cst.node_range(key));
            match self.cst.node(items).kind {
                CstKind::Object | CstKind::Literal => out.push(Position {
                    node: items,
                    pointer: base,
                    key_range,
                }),
                CstKind::Array => {
                    let element = segment
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| self.cst.array_items(items).get(index).copied());
                    if let Some(item) = element {
                        out.push(Position {
                            node: item,
                            pointer: format!("{base}/{segment}"),
                            key_range: None,
                        });
                    } else if let Some(additional) = self
                        .cst
                        .member(object.node, ADDITIONAL_ITEMS)
                        .and_then(|member| self.cst.member_value(member))
                    {
                        out.push(Position {
                            node: additional,
                            pointer: format!("{}/{}", object.pointer, escape(ADDITIONAL_ITEMS)),
                            key_range: None,
                        });
                    }
                }
                _ => self.note(format!(
                    "`{base}` is not a Schema, so an element at `{segment}` is not declared"
                )),
            }
            return out;
        }
        // A name the object does not declare can still hold a real field of a
        // Schema-valued `additionalProperties`, so the walk passes through it —
        // without ever *reporting* `additionalProperties` as that field's
        // declaration.
        if let Some(additional) = self
            .cst
            .member(object.node, ADDITIONAL_PROPERTIES)
            .and_then(|member| self.cst.member_value(member))
            && matches!(
                self.cst.node(additional).kind,
                CstKind::Object | CstKind::Literal
            )
        {
            out.push(Position {
                node: additional,
                pointer: format!("{}/{}", object.pointer, escape(ADDITIONAL_PROPERTIES)),
                key_range: None,
            });
        }
        out
    }

    /// Drop any target whose pointer does not re-resolve to the same range.
    ///
    /// A pointer and a range are two spellings of one position; if the walk and a
    /// re-resolution ever disagreed, the range is a claim about bytes this module
    /// cannot stand behind, so it is withheld and noted instead of shown.
    fn verify(&mut self, targets: Vec<SchemaDefinition>) -> Vec<SchemaDefinition> {
        let mut kept = Vec::with_capacity(targets.len());
        for target in targets {
            match self.resolve_pointer(&target.pointer) {
                Some(position) if position.target_range(self.cst) == target.range => {
                    kept.push(target)
                }
                Some(_) => self.note(format!(
                    "`{}` does not re-resolve to the reported range, so the target was \
                     withheld",
                    target.pointer
                )),
                None => self.note(format!(
                    "`{}` is not a position in this Schema, so the target was withheld",
                    target.pointer
                )),
            }
        }
        kept
    }

    /// The string value of `object`'s member `key`.
    fn string_member(&self, object: NodeId, key: &str) -> Option<String> {
        let member = self.cst.member(object, key)?;
        let value = self.cst.member_value(member)?;
        match self.cst.node(value).kind {
            CstKind::String => self.cst.decoded(value).map(|decoded| decoded.value.clone()),
            // A bare `#` fragment spelled without quotes is not a reference this
            // Schema can mean, and a number never is.
            _ => None,
        }
    }
}

/// Percent-free JSON Pointer escaping of one segment (RFC 6901): a property whose
/// name holds a `/` — the code-linter Schema's
/// `plugin:@typescript-eslint/no-explicit-any` — keeps a pointer that re-resolves
/// to itself.
fn escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

/// The inverse of [`escape`] for one segment, in the order that keeps `~01` a
/// literal `~1`.
fn unescape_segment(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

/// [`unescape_segment`] over every segment of a `$ref` fragment.
fn unescape_pointer(pointer: &str) -> String {
    pointer
        .split('/')
        .map(unescape_segment)
        .collect::<Vec<_>>()
        .join("/")
}
