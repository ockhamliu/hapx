//! Member answers: the declarations a type/namespace body offers.
//!
//! The rules are the existing declaration-driven surface's
//! ([`crate::analysis::sdk_surface`]): a class/struct/interface's own members
//! plus its `extends` bases, an enum's members, a namespace's children and the
//! names its `export { … }` rows publish, a type alias's aliased type's members,
//! and — for a whole imported module — the names its export table publishes.
//! The facade locates the declaration by its [`DefSite`] (the parser's own name
//! token) and hands the surface's answer back as handles; it does not walk a
//! body, merge a base or read a type expression itself. That is what keeps the
//! cursor rule and the member rule on one model: `def_at` finds the declaration,
//! `members_of` asks the same surface for what it offers.
//!
//! A member handle carries only its own name token, its name and role, the
//! surface's rendered detail line, whether it is optional or inherited, and the
//! [`ModelVersion`] it was minted under. It never holds a CST node, so minting
//! members cannot pin a file's text alive.
//! Every published member has a declaration identity: a surface entry with no
//! name token (a namespace `export { … }` row whose local name the surface
//! cannot resolve) is not published, and the set is marked incomplete instead.
//! That is the fail-closed half of the alias rule — an unresolved alias must not
//! look like a member with a wrong kind and an empty site.
//!
//! The member face answers one entry per name, which is the surface's own
//! policy: an overloaded method is one member carrying every signature, and a
//! duplicated property is one member beside the checker's duplicate diagnostic.
//! A name the model cannot prove absent because the surface is incomplete is
//! [`Absent::Partial`] rather than a fabricated "no such member"; inherited
//! members keep their own declaring site and are marked `inherited`.

use std::sync::Arc;

use crate::analysis::module_graph::LoadedModule;
use crate::analysis::sdk_surface::{
    Degradation, MemberSurface, SurfaceDecl, SurfaceSignature, SurfaceType,
};
use crate::analysis::version::ModelVersion;
use crate::base_db::FileId;
use crate::syntax::ast::AccessorKind;
use crate::syntax::{ItemKind, Token};

use super::Semantics;
use super::def::{
    Absent, Def, DefSite, PARTIAL_MEMBER_SURFACE, PARTIAL_PARSE_UNAVAILABLE,
    PARTIAL_UNLOCATED_DECLARATION,
};

/// One member of a declaration: a field, a method, an enum member or a nested
/// declaration, as the declaration-driven surface classified it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    site: DefSite,
    name: Box<str>,
    kind: ItemKind,
    /// The surface's rendered one-line detail (a callable's signature, a
    /// property's `name: Type`, or a nested declaration's kind + name). It is
    /// presentation data the surface already computed; the handle still holds
    /// no CST node.
    detail: Box<str>,
    completion_detail: Box<str>,
    overloads: usize,
    optional: bool,
    inherited: bool,
    accessor: Option<AccessorKind>,
    version: ModelVersion,
}

impl Member {
    pub(crate) fn new(
        site: DefSite,
        name: String,
        kind: ItemKind,
        detail: String,
        optional: bool,
        inherited: bool,
        version: ModelVersion,
    ) -> Member {
        Member {
            site,
            name: name.into_boxed_str(),
            kind,
            detail: detail.clone().into_boxed_str(),
            completion_detail: detail.into_boxed_str(),
            overloads: 0,
            optional,
            inherited,
            accessor: None,
            version,
        }
    }

    pub(crate) fn with_completion_detail(mut self, detail: String) -> Self {
        self.completion_detail = detail.into_boxed_str();
        self
    }

    pub(crate) fn with_accessor(mut self, accessor: Option<AccessorKind>) -> Self {
        self.accessor = accessor;
        self
    }

    pub(crate) fn with_overloads(mut self, overloads: usize) -> Member {
        self.overloads = overloads;
        self
    }

    /// The member's declared name as a value (`'q'` and `q` are the same name).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The label completion uses for this member: its rendered declaration,
    /// including the count of additional overloads.
    pub fn completion_label(&self) -> String {
        let mut label = match self.kind {
            ItemKind::Function if self.accessor.is_some() => {
                completion_value_label(&self.completion_detail)
            }
            ItemKind::Function => completion_function_label(&self.completion_detail),
            ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var => {
                completion_value_label(&self.completion_detail)
            }
            ItemKind::EnumMember => self.name.to_string(),
            ItemKind::Class
            | ItemKind::Struct
            | ItemKind::Interface
            | ItemKind::Annotation
            | ItemKind::Enum
            | ItemKind::Namespace => self.name.to_string(),
            ItemKind::TypeAlias => completion_type_alias_label(&self.completion_detail, &self.name),
            _ => completion_value_label(&self.completion_detail),
        };
        if self.kind == ItemKind::Function && self.accessor.is_none() && self.overloads > 1 {
            let additional = self.overloads - 1;
            let suffix = if additional == 1 {
                "overload"
            } else {
                "overloads"
            };
            label.push_str(&format!(" (+{additional} {suffix})"));
        }
        label
    }

    /// Completion inserts methods as calls and properties as names. An
    /// accessor remains callable in its signature label but is read as a
    /// property.
    pub fn completion_insert_text(&self) -> String {
        if self.kind == ItemKind::Function && self.accessor.is_none() {
            format!("{}()", self.name)
        } else {
            self.name.to_string()
        }
    }

    /// The member's declaration kind: [`ItemKind::Field`] for a property,
    /// [`ItemKind::Function`] for a method or accessor, and the declaration's
    /// own kind for an enum member or a nested declaration.
    pub fn kind(&self) -> ItemKind {
        self.kind
    }

    /// The surface's rendered one-line detail for this member.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// The member's own name token in its declaring file. For an inherited
    /// member this is a site in the base declaration's file, not the queried
    /// owner's.
    pub fn site(&self) -> DefSite {
        self.site
    }

    /// Whether the declaration marks the member optional (`name?: T`).
    pub fn optional(&self) -> bool {
        self.optional
    }

    /// Whether the member came from an `extends` base rather than the queried
    /// declaration's own body.
    pub fn inherited(&self) -> bool {
        self.inherited
    }

    /// Whether this member is a property/field.
    pub fn is_field(&self) -> bool {
        self.kind == ItemKind::Field
    }

    /// Whether this member is a callable (a method or an accessor).
    pub fn is_method(&self) -> bool {
        self.kind == ItemKind::Function
    }

    /// Whether this member is a getter or setter.
    pub fn is_accessor(&self) -> bool {
        self.accessor.is_some()
    }

    /// The model version this handle was minted under.
    pub fn version(&self) -> ModelVersion {
        self.version
    }
}

fn completion_function_label(detail: &str) -> String {
    let ending = completion_signature_spelling(detail);
    let mut label = normalize_default_parameters(&ending);
    if label.ends_with(')') {
        label.push_str(": void");
    }
    label
}

fn completion_value_label(detail: &str) -> String {
    completion_signature_spelling(detail)
}

fn completion_type_alias_label(detail: &str, name: &str) -> String {
    completion_signature_spelling(detail)
        .strip_prefix("type ")
        .filter(|alias| alias.starts_with(name) && alias.contains('='))
        .map_or_else(|| name.to_string(), str::to_string)
}

fn accessor_completion_detail(name: &str, signatures: &[SurfaceSignature]) -> String {
    let ty = signatures
        .iter()
        .find(|signature| signature.accessor == Some(AccessorKind::Get))
        .and_then(|signature| signature.return_type.clone())
        .or_else(|| {
            signatures
                .iter()
                .find(|signature| signature.accessor == Some(AccessorKind::Set))
                .and_then(|signature| signature.parameters.first())
                .map(|parameter| parameter.ty.display())
        })
        .unwrap_or_else(|| "unknown".to_string());
    format!("{name}: {ty}")
}

fn completion_signature_spelling(detail: &str) -> String {
    let arrays = normalize_array_types(detail);
    strip_common_namespace_qualifier(&arrays)
}

/// Completion displays arrays as `T[]`, including nested array arguments.
fn normalize_array_types(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(start) = find_outside_literals(text, cursor, "Array<") {
        let before_is_qualified_or_identifier = text[..start]
            .chars()
            .next_back()
            .is_some_and(|character| is_identifier_continue(character) || character == '.');
        if before_is_qualified_or_identifier {
            let next = start + 1;
            normalized.push_str(&text[cursor..next]);
            cursor = next;
            continue;
        }
        let open = start + "Array".len();
        let Some(close) = matching_angle(text, open) else {
            break;
        };
        normalized.push_str(&text[cursor..start]);
        normalized.push_str(&normalize_array_types(&text[open + 1..close]));
        normalized.push_str("[]");
        cursor = close + 1;
    }
    normalized.push_str(&text[cursor..]);
    normalized
}

fn matching_angle(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (offset, byte) in text.as_bytes()[open..].iter().enumerate() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == active {
                quote = None;
            }
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(*byte),
            b'<' => depth += 1,
            b'>' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// `common` is the SDK's ambient facade namespace. Other module qualifiers are
/// part of the displayed type identity and stay in the label.
fn strip_common_namespace_qualifier(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(start) = find_outside_literals(text, cursor, "common.") {
        let before_is_qualifier = text[..start]
            .chars()
            .next_back()
            .is_some_and(|character| is_identifier_continue(character) || character == '.');
        let after = text[start + "common.".len()..].chars().next();
        if before_is_qualifier || !after.is_some_and(is_identifier_start) {
            let next = start + 1;
            normalized.push_str(&text[cursor..next]);
            cursor = next;
            continue;
        }
        normalized.push_str(&text[cursor..start]);
        cursor = start + "common.".len();
    }
    normalized.push_str(&text[cursor..]);
    normalized
}

fn find_outside_literals(text: &str, from: usize, needle: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let first = *needle.as_bytes().first()?;
    let mut index = from;
    let mut quote = None;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else if byte == first && text[index..].starts_with(needle) {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn normalize_default_parameters(label: &str) -> String {
    let Some(open) = label.find('(') else {
        return label.to_string();
    };
    let Some(close) = matching_delimiter(label, open, '(', ')') else {
        return label.to_string();
    };
    let parameters = split_top_level(&label[open + 1..close], ',')
        .into_iter()
        .map(optional_parameter)
        .collect::<Vec<_>>()
        .join(", ");
    format!("{}({parameters}){}", &label[..open], &label[close + 1..])
}

fn optional_parameter(parameter: &str) -> String {
    let Some(default) = top_level_byte(parameter, b'=') else {
        return parameter.to_string();
    };
    if parameter.as_bytes().get(default + 1) == Some(&b'>') {
        return parameter.to_string();
    }
    let prefix = parameter[..default].trim_end();
    let value = parameter[default + 1..].trim();
    if prefix.ends_with('?') || prefix.contains("?:") {
        return prefix.to_string();
    }
    if let Some(colon) = top_level_byte(prefix, b':') {
        return format!("{}?{}", &prefix[..colon], &prefix[colon..]);
    }
    let inferred = if value.starts_with('\'') || value.starts_with('"') {
        "string"
    } else if matches!(value, "true" | "false") {
        "boolean"
    } else if value.parse::<f64>().is_ok() {
        "number"
    } else {
        return prefix.to_string();
    };
    format!("{prefix}?: {inferred}")
}

fn split_top_level(text: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => quote = Some(character),
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            _ if character == delimiter && depth == 0 => {
                parts.push(text[start..index].trim());
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(text[start..].trim());
    parts
}

fn top_level_byte(text: &str, needle: u8) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, byte) in text.bytes().enumerate() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth = depth.saturating_sub(1),
            _ if byte == needle && depth == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

fn matching_delimiter(text: &str, open: usize, start: char, end: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (offset, character) in text[open..].char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active {
                quote = None;
            }
        } else if matches!(character, '\'' | '"' | '`') {
            quote = Some(character);
        } else if character == start {
            depth += 1;
        } else if character == end {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(open + offset);
            }
        }
    }
    None
}

fn is_identifier_start(character: char) -> bool {
    character == '_' || character == '$' || character.is_alphabetic()
}

fn is_identifier_continue(character: char) -> bool {
    is_identifier_start(character) || character.is_ascii_digit()
}

/// What a member query proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Members {
    /// The owner's members, in source order (possibly empty).
    Set(MemberSet),
    /// The model cannot answer, with the reason.
    Absent(Absent),
}

impl Members {
    /// The member set, or `None` when the query had no answer.
    pub fn set(&self) -> Option<&MemberSet> {
        match self {
            Members::Set(set) => Some(set),
            Members::Absent(_) => None,
        }
    }
}

/// What a [`MemberSet`] belongs to.
///
/// The four shapes are distinct on purpose: a whole-module surface, a merged
/// declaration group and a projected expression all used to answer `None`, so a
/// consumer could not tell which question it had asked. The group shape carries
/// every declaration site the surface resolved, so a caller that needs the
/// group's declarations does not have to re-resolve the name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberOwner {
    /// One declaration's own members.
    Declaration(DefSite),
    /// A declaration group's member union (an overload, merged `var`, or SDK
    /// ambient group), in resolution order. A site the surface could not
    /// locate is absent from the list rather than fabricated.
    Group(Box<[DefSite]>),
    /// A whole imported module's published surface.
    Module,
    /// The members of a projected receiver expression.
    Expression,
}

impl MemberOwner {
    /// The one declaration site, for [`MemberOwner::Declaration`].
    pub fn declaration(&self) -> Option<DefSite> {
        match self {
            MemberOwner::Declaration(site) => Some(*site),
            _ => None,
        }
    }

    /// Every declaration site the owner names, in resolution order.
    pub fn declarations(&self) -> &[DefSite] {
        match self {
            MemberOwner::Declaration(site) => std::slice::from_ref(site),
            MemberOwner::Group(sites) => sites,
            MemberOwner::Module | MemberOwner::Expression => &[],
        }
    }
}

/// The members one owner offers, in source order.
///
/// The owner is the [`MemberOwner`] the query named: one declaration, a
/// declaration group (with its sites), a whole module's public surface
/// ([`Semantics::module_members`]), or a projected receiver expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberSet {
    owner: MemberOwner,
    members: Box<[Member]>,
    complete: bool,
    degraded: Box<[Degradation]>,
}

impl MemberSet {
    /// What these members belong to: one declaration, a declaration group (with
    /// its sites), a whole module, or a projected expression.
    pub fn owner(&self) -> &MemberOwner {
        &self.owner
    }

    /// Every member, in source order.
    pub fn members(&self) -> &[Member] {
        &self.members
    }

    /// The members that are properties/fields.
    pub fn fields(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().filter(|member| member.is_field())
    }

    /// The members that are callables (methods and accessors).
    pub fn methods(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().filter(|member| member.is_method())
    }

    /// The member that spells `name`.
    ///
    /// The member face answers **one** entry per name, by the surface's own
    /// rule: an overloaded method is one member carrying every signature
    /// ([`Semantics::signature_of`]), and a duplicated property declaration is
    /// one member plus the duplicate-member diagnostic the checker owns — the
    /// member list is not a second duplicate model. A name this set cannot
    /// prove absent because the surface is incomplete is [`Absent::Partial`]
    /// with [`PARTIAL_MEMBER_SURFACE`](super::PARTIAL_MEMBER_SURFACE), never
    /// [`Absent::NoBinding`].
    pub fn lookup(&self, name: &str) -> MemberLookup<'_> {
        match self
            .members
            .iter()
            .find(|member| member.name.as_ref() == name)
        {
            Some(member) => MemberLookup::One(member),
            None if self.complete => MemberLookup::Absent(Absent::NoBinding),
            None => MemberLookup::Absent(Absent::Partial(PARTIAL_MEMBER_SURFACE)),
        }
    }

    /// Whether every member (and inherited base) was read from a declaration
    /// with no degradation, and every surface entry had a declaration identity
    /// to publish.
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// The degradations that made the member list incomplete, in traversal
    /// order.
    pub fn degraded(&self) -> &[Degradation] {
        &self.degraded
    }
}

/// What a single-name member lookup proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberLookup<'s> {
    /// The member that spells the name.
    One(&'s Member),
    /// The model cannot name the member, with the reason.
    Absent(Absent),
}

/// A member's declared type, or why the model cannot name one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberType {
    /// The written type expression, with the surface's own one-line rendering.
    Known {
        /// The rendering of [`shape`](Self::Known::shape).
        display: String,
        /// The structured type expression the declaration wrote.
        shape: SurfaceType,
    },
    /// No type the model can prove; the reason is
    /// [`Absent::UnknownType`](super::Absent::UnknownType) for a declaration
    /// that states no annotation the model can read.
    Unknown(Absent),
}

impl Semantics<'_, '_> {
    /// The members `def` offers.
    ///
    /// A handle from another [`ModelVersion`] is [`Absent::Stale`](super::Absent::Stale):
    /// the declaration's members must be read from the generation that minted
    /// the handle, not from text it no longer describes.
    pub fn members_of(&self, def: &Def) -> Members {
        if def.version() != self.version() {
            return Members::Absent(Absent::Stale);
        }
        self.members_of_site(def.site())
    }

    /// The members the declaration at `site` offers.
    ///
    /// The site is the declaration's own name token, the same identity
    /// [`def_at`](Self::def_at) and [`site_of`](Self::site_of) use. A site the
    /// declaration-driven surface cannot locate answers
    /// [`Absent::Partial`] with
    /// [`PARTIAL_UNLOCATED_DECLARATION`](super::PARTIAL_UNLOCATED_DECLARATION).
    pub fn members_of_site(&self, site: DefSite) -> Members {
        if site.name_range.is_empty() {
            return Members::Absent(Absent::NoBinding);
        }
        let Some(declaration) = self.surface_decl_at(site) else {
            return Members::Absent(Absent::Partial(PARTIAL_UNLOCATED_DECLARATION));
        };
        let surface = self.surface();
        Members::Set(self.member_set(
            MemberOwner::Declaration(site),
            surface.members_of(&declaration),
        ))
    }

    /// The members the written name `name` offers in `module`.
    ///
    /// This is completion's name→members entry: it resolves the declaration
    /// group with the surface's one name→declaration rule and hands the group's
    /// member face back as the same [`Member`] handles
    /// [`members_of`](Self::members_of) uses, so a completion candidate and a
    /// cursor/member question share one identity. A dotted name walks the
    /// surface's member chain. No declaration answers
    /// [`Absent::NoBinding`]; a group keeps every resolved site in
    /// [`MemberOwner::Group`], a lone declaration is
    /// [`MemberOwner::Declaration`].
    pub fn members_of_name(&self, module: &Arc<LoadedModule>, name: &str) -> Members {
        let surface = self.surface();
        let declarations = surface.resolve_group_in(module, name);
        if declarations.is_empty() {
            return Members::Absent(Absent::NoBinding);
        }
        let owner = if declarations.len() == 1 && declarations[0].module_surface {
            MemberOwner::Module
        } else if declarations.len() == 1 {
            match self.surface_site(&declarations[0]) {
                Some(site) => MemberOwner::Declaration(site),
                None => MemberOwner::Group(Box::new([])),
            }
        } else {
            let sites: Vec<DefSite> = declarations
                .iter()
                .filter_map(|declaration| self.surface_site(declaration))
                .collect();
            MemberOwner::Group(sites.into_boxed_slice())
        };
        Members::Set(self.member_set(owner, surface.members_of_group(&declarations)))
    }

    /// The members of the type the receiver expression ending at
    /// `tokens[receiver_end]` has (`Text('x').`, `Text('x').id('a').`).
    ///
    /// The expression walk is the surface's existing projection; the facade
    /// only maps its members onto the same handles. No projected expression
    /// answers [`Absent::NoBinding`].
    pub fn members_of_expression(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        receiver_end: usize,
    ) -> Members {
        let surface = self.surface();
        let Some(projected) = surface.project_expression(module, text, tokens, receiver_end) else {
            return Members::Absent(Absent::NoBinding);
        };
        Members::Set(self.member_set(MemberOwner::Expression, projected.members))
    }

    /// The members a whole imported module publishes (`import * as ns`).
    ///
    /// A module is not a declaration, so the set's owner is
    /// [`MemberOwner::Module`]; the members are the names its export table
    /// publishes, resolved through the same export ladder the module graph
    /// owns.
    pub fn module_members(&self, file: FileId) -> Members {
        let Some(path) = self.snapshot.path(file) else {
            return Members::Absent(Absent::Partial(PARTIAL_UNLOCATED_DECLARATION));
        };
        let Some(module) = self.graph().load(&path) else {
            return Members::Absent(Absent::Partial(PARTIAL_PARSE_UNAVAILABLE));
        };
        let surface = self.surface();
        Members::Set(self.member_set(MemberOwner::Module, surface.module_members(&module)))
    }

    /// The declared type of `member`, or an explicit unknown.
    ///
    /// The type is the declaration-driven surface's reading of the member's own
    /// annotation (a property), its callable shape (a method), or its declared
    /// name (a nested declaration) — the same reading completion, hover and
    /// inference consume, so a new type reader is not introduced here. A
    /// declaration with no readable annotation answers
    /// [`MemberType::Unknown`] rather than a guessed type.
    pub fn type_of(&self, member: &Member) -> MemberType {
        if member.version() != self.version() {
            return MemberType::Unknown(Absent::Stale);
        }
        let Some(declaration) = self.surface_decl_at(member.site()) else {
            return MemberType::Unknown(Absent::Partial(PARTIAL_UNLOCATED_DECLARATION));
        };
        let surface = self.surface();
        let shape = surface.value_type(&declaration);
        if shape == SurfaceType::Missing {
            return MemberType::Unknown(Absent::UnknownType);
        }
        MemberType::Known {
            display: shape.display(),
            shape,
        }
    }

    /// The declaration `site` names in the declaration-driven surface.
    ///
    /// This is the read every member/signature/type question starts from: the
    /// site is the parser's own name token, and the surface locates the
    /// declaration by that identity rather than by a name search.
    pub(crate) fn surface_decl_at(&self, site: DefSite) -> Option<SurfaceDecl> {
        let path = self.snapshot.path(site.file)?;
        let module = self.graph().load(&path)?;
        let surface = self.surface();
        surface.declaration_at(&module, site.name_range)
    }

    /// The generation-scoped site of a declaration the surface resolved.
    pub(crate) fn surface_site(&self, declaration: &SurfaceDecl) -> Option<DefSite> {
        let file = self.snapshot.file_id_for_path(&declaration.module.path)?;
        (!declaration.name_range.is_empty()).then_some(DefSite {
            file,
            name_range: declaration.name_range,
        })
    }

    fn member_set(&self, owner: MemberOwner, surface: MemberSurface) -> MemberSet {
        let mut missing_identity = false;
        let members: Vec<Member> = surface
            .members
            .into_iter()
            .filter_map(|member| {
                // An entry the surface could not resolve to a declaration (a
                // namespace export row whose local name names nothing) carries
                // an empty name token and the row's own `Export` kind. Publishing
                // it would mint a `DefSite` no cursor can answer, so it is
                // dropped and the set is incomplete: absence of a name in an
                // incomplete set is not `NoBinding`.
                if member.declaration.name_range.is_empty()
                    || member.declaration.kind == ItemKind::Export
                {
                    missing_identity = true;
                    return None;
                }
                // A member's declaration is always in a module the graph loaded,
                // and every loaded module is a snapshot file; a member from a
                // module outside that table cannot be addressed by a `DefSite`,
                // so it is dropped and the set is marked incomplete instead of
                // publishing a handle that would answer for the wrong file.
                let Some(file) = self
                    .snapshot
                    .file_id_for_path(&member.declaration.module.path)
                else {
                    missing_identity = true;
                    return None;
                };
                let accessor = member
                    .signatures
                    .iter()
                    .find_map(|signature| signature.accessor);
                let completion_detail = if accessor.is_some() {
                    accessor_completion_detail(&member.name, &member.signatures)
                } else {
                    member.completion_detail
                };
                let overloads = member
                    .signatures
                    .iter()
                    .filter(|signature| signature.accessor.is_none() && !signature.has_body)
                    .count();
                Some(
                    Member::new(
                        DefSite {
                            file,
                            name_range: member.declaration.name_range,
                        },
                        member.name,
                        member.kind,
                        member.detail,
                        member.optional,
                        member.inherited,
                        self.version,
                    )
                    .with_completion_detail(completion_detail)
                    .with_accessor(accessor)
                    .with_overloads(overloads),
                )
            })
            .collect();
        MemberSet {
            owner,
            members: members.into_boxed_slice(),
            complete: surface.complete && !missing_identity,
            degraded: surface.degraded.into_boxed_slice(),
        }
    }
}

#[cfg(test)]
mod completion_label_tests {
    use super::*;

    #[test]
    fn completion_labels_use_reference_type_spellings() {
        assert_eq!(
            completion_value_label("values: Array<Array<common.Item>> | undefined"),
            "values: Item[][] | undefined"
        );
        assert_eq!(
            completion_function_label("run(value: Array<number>): Array<string>"),
            "run(value: number[]): string[]"
        );
        assert_eq!(
            completion_function_label(
                "render(title: string = ')', flag = true, count: number = 1): void"
            ),
            "render(title?: string, flag?: boolean, count?: number): void"
        );
        assert_eq!(
            completion_function_label("open<T extends Object>(value: T): Promise<void>"),
            "open<T extends Object>(value: T): Promise<void>"
        );
        assert_eq!(completion_function_label("build()"), "build(): void");
        assert_eq!(
            completion_value_label("context?: common.UIAbilityContext | undefined"),
            "context?: UIAbilityContext | undefined"
        );
        assert_eq!(
            completion_value_label("value: Record<string, common.Item>"),
            "value: Record<string, Item>"
        );
        assert_eq!(
            completion_value_label(
                "value: mycommon.Type | foo.common.Other | common.Item | Array<common.Item>"
            ),
            "value: mycommon.Type | foo.common.Other | Item | Item[]"
        );
        assert_eq!(
            completion_value_label(
                r#"value: "common.Item" | "Array<string>" | 'common.Item' | `Array<common.Item>` | common.Item | Array<string>"#
            ),
            r#"value: "common.Item" | "Array<string>" | 'common.Item' | `Array<common.Item>` | Item | string[]"#
        );
        assert_eq!(
            completion_value_label("value: my.Array<foo.Array<string>> | Array<my.Array<string>>"),
            "value: my.Array<foo.Array<string>> | my.Array<string>[]"
        );
    }
}
