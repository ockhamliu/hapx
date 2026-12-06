//! The **contextual object literal key** readers: whether the key
//! of a value object literal spells a type-body member because the literal's
//! **written context** names that body, and which member it is.
//!
//! The context is read from the source shape alone — a declarator/parameter
//! annotation (`const value: Count = { payment: 0 }`, `@State count: Count =
//! …`, a parameter default), or an assignment target whose own declaration
//! states the type (`this.value = { payment: 1 }`, `receiver.value = …`,
//! `value = …`). A direct array element can inherit the element type from a
//! declarator or a contextual object member written as `T[]`.
//! A written type is resolved to the bodies its keys may belong
//! to through [`Navigation::written_type_bodies`], which follows `type X = …`
//! aliases (in this file or another) under [`AliasWalk`]; a context the layer
//! cannot pin down is [`ObjectLiteralContext::Ambiguous`] and a key inside it
//! fails closed.
//!
//! [`Navigation::contextual_object_key_member`] is the caret's proven
//! instance-side answer, and [`Navigation::contextual_object_key_context`] is
//! the spelling axis's classification (shorthand included); the two read one
//! fact, so the caret and the occurrence set cannot disagree.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`containers`](super::containers), [`syntax_regions`](super::syntax_regions),
//! [`object_literal`](super::object_literal),
//! [`type_annotation`](super::type_annotation), [`type_syntax`](super::type_syntax).

mod contextual_expression;
mod contextual_implicit;
mod contextual_shape;
mod contextual_written;

use self::contextual_expression::shared_multiple_value_type;
pub(crate) use self::contextual_implicit::has_omitted_receiver;
pub(super) use self::contextual_implicit::implicit_attribute_base;
use self::contextual_implicit::implicit_attribute_context;
pub(crate) use self::contextual_shape::contextual_string_key_identifier;
use self::contextual_shape::{
    LiteralValueBoundary, SourceObjectMember, SurfaceMemberChoice, argument_index,
    call_argument_index, callee_is_constructed, contextual_string_key_range,
    declarator_annotation_start, definition_members, direct_argument, direct_array_element,
    direct_literal_value_type, direct_object_value, element_types, initializer_eq_before,
    literal_group_of_string_key, literal_value_boundary, nested_literal_value_type,
    object_literal_members, parameter_types, pattern_annotation_before, unique_surface_member,
};
use super::{
    AliasWalk, AnchorTarget, EditShape, MemberProof, Navigation, ObjectLiteralContext,
    ObjectProperty, Occurrence, Receiver, Role, Side,
    containers::{type_bodies, type_body_heritage},
    declaration_lookup::member_at_token,
    syntax_regions::{declaration_initializer, type_body_body_brace},
    tokens::{
        GROUP_DEPTH, caret_offset, class_element_head, element_head_side, enclosing_group,
        identifier_chain, identifier_chain_at, matching_group_end, member_side_is, token_index_at,
        token_text,
    },
    type_annotation::declaration_type_region,
    type_syntax::{ThisGroup, this_group},
};
use crate::analysis::arkui::component_instance_in_file;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::binding_at;
use crate::analysis::sdk_surface::{
    SignatureSurface, SurfaceMember, SurfaceMemberShape, SurfaceType, canonical_member_name,
};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::features::resolver::caret_identifier;
use crate::syntax::{ItemKind, Token, TokenKind};
use crate::text::{TextRange, path_to_uri};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
struct SurfaceContext {
    module: Arc<LoadedModule>,
    ty: SurfaceType,
}

#[derive(Clone, Copy)]
pub(crate) enum UnionNarrowing {
    ByValue,
    ShapeOnly,
}

struct ParameterTypesRequest<'s, 'a, 'g> {
    semantics: &'s Semantics<'a, 'g>,
    signatures: &'s SignatureSurface,
    argument: usize,
    component_call: bool,
    module: &'s Arc<LoadedModule>,
    source_module: &'s Arc<LoadedModule>,
    members: Option<&'s [SourceObjectMember]>,
    key: &'s str,
    union_narrowing: UnionNarrowing,
}

struct SurfaceWalk<'s, 'a, 'g> {
    semantics: &'s Semantics<'a, 'g>,
    file: &'s Arc<LoadedModule>,
    tokens: &'s [Token],
    hovered_name: &'s str,
    arkui_component_callees: Option<HashSet<TextRange>>,
    union_narrowing: UnionNarrowing,
    out: &'s mut Vec<SurfaceContext>,
}

impl<'s, 'a, 'g> SurfaceWalk<'s, 'a, 'g> {
    fn expression_surface_contexts(&mut self, open: usize, depth: usize) {
        if depth >= GROUP_DEPTH {
            return;
        }
        let Some(parent) = enclosing_group(self.tokens, open) else {
            return;
        };
        match self.tokens[parent].kind {
            TokenKind::LParen => self.call_argument_contexts(parent, open),
            TokenKind::LBrace => self.object_member_contexts((parent, open), depth),
            TokenKind::LBracket => self.array_element_contexts((parent, open), depth),
            _ => {}
        }
    }

    fn call_argument_contexts(&mut self, call_open: usize, expression_open: usize) {
        let tokens = self.tokens;
        let Some(expression_close) = matching_group_end(tokens, expression_open) else {
            return;
        };
        let Some(call_close) = matching_group_end(tokens, call_open) else {
            return;
        };
        if !direct_argument(
            tokens,
            call_open,
            expression_open,
            expression_close,
            call_close,
        ) {
            return;
        }
        let argument = self
            .snapshot()
            .file_id_for_path(&self.file.path)
            .and_then(|id| self.snapshot().parse_id(id))
            .and_then(|parsed| {
                call_argument_index(
                    &parsed.output.green,
                    tokens[call_open].range,
                    TextRange::new(
                        tokens[expression_open].range.start(),
                        tokens[expression_close].range.end(),
                    ),
                )
            })
            .unwrap_or_else(|| argument_index(tokens, call_open, expression_open));
        let Some(callee_end) = call_open.checked_sub(1) else {
            return;
        };
        let text = self.file.document.text();
        if let Some((head, _)) = identifier_chain(tokens, callee_end) {
            let at = tokens[head].range.start();
            let name = token_text(text, tokens[head].range);
            if super::visible_declaration_at(
                &self.file.scope,
                at,
                name,
                self.file.namespaces.namespace_at(at),
            )
            .is_some_and(|symbol| {
                matches!(symbol.kind, crate::analysis::symbol::SymbolKind::Parameter)
                    || !self
                        .file
                        .scope
                        .symbols
                        .iter()
                        .any(|binding| binding.name_range == symbol.name_range)
            }) {
                return;
            }
        }
        let expression = self
            .semantics
            .surface()
            .project_expression(self.file, text, tokens, callee_end);
        if let Some(context) = expression
            .as_ref()
            .and_then(|expression| self.custom_component_argument_context(expression, argument))
        {
            self.out.push(context);
            return;
        }
        let projected = expression.and_then(|expression| {
            let declaration = expression.declaration.as_ref()?;
            let signatures = if callee_is_constructed(tokens, text, callee_end)
                && let Some(name) = declaration.name.as_deref()
            {
                self.semantics
                    .surface()
                    .constructor_signatures(&declaration.module, name)
            } else {
                expression.call_signatures
            }?;
            Some((declaration.module.clone(), signatures))
        });
        let Some((module, signatures)) = projected.or_else(|| {
            implicit_attribute_context(
                self.semantics,
                self.snapshot(),
                self.file,
                tokens,
                callee_end,
            )
        }) else {
            return;
        };
        let members = object_literal_members(tokens, text, expression_open);
        let source_members = members.as_ref().map(|members| {
            let file_id = self.snapshot().file_id_for_path(&self.file.path);
            members
                .iter()
                .map(|member| {
                    let value_start = member.value.and_then(|range| {
                        tokens
                            .iter()
                            .position(|token| token.range.start() == range.start())
                    });
                    let direct = value_start
                        .and_then(|start| direct_literal_value_type(tokens, text, start));
                    let inferred = member.value_offset.and_then(|offset| {
                        file_id.and_then(|file_id| {
                            crate::analysis::infer::surface_type_in_file(
                                self.snapshot(),
                                file_id,
                                offset,
                            )
                            .and_then(|ty| property_value_type(ty, &member.name))
                        })
                    });
                    let projected = member
                        .value
                        .and_then(|range| {
                            tokens
                                .iter()
                                .rposition(|token| token.range.end() == range.end())
                        })
                        .and_then(|end| {
                            self.semantics
                                .surface()
                                .project_expression(self.file, text, tokens, end)
                                .map(|expression| expression.ty)
                        });
                    let ty = if is_named_surface_type(projected.as_ref(), "any") {
                        projected
                    } else {
                        direct.or(inferred).or(projected).or_else(|| {
                            value_start.and_then(|start| {
                                nested_literal_value_type(
                                    self.semantics,
                                    self.file,
                                    tokens,
                                    text,
                                    start,
                                    0,
                                )
                            })
                        })
                    };
                    SourceObjectMember {
                        name: member.name.clone(),
                        ty,
                        checked: member.value.is_some(),
                    }
                })
                .collect::<Vec<_>>()
        });
        let component_call = self.arkui_component_callee(callee_end);
        parameter_types(
            ParameterTypesRequest {
                semantics: self.semantics,
                signatures: &signatures,
                argument,
                component_call: component_call
                    || !matches!(
                        tokens
                            .get(callee_end.saturating_sub(1))
                            .map(|token| token.kind),
                        Some(TokenKind::Dot | TokenKind::QuestionDot)
                    ),
                module: &module,
                source_module: self.file,
                members: source_members.as_deref(),
                key: self.hovered_name,
                union_narrowing: self.union_narrowing,
            },
            self.out,
        );
    }

    fn arkui_component_callee(&mut self, callee_end: usize) -> bool {
        let Some(file_id) = self.snapshot().file_id_for_path(&self.file.path) else {
            return false;
        };
        if self.arkui_component_callees.is_none() {
            self.arkui_component_callees = Some(
                crate::analysis::arkui::arkui_component_callee_ranges_in_published_file(
                    self.snapshot(),
                    file_id,
                ),
            );
        }
        self.arkui_component_callees
            .as_ref()
            .is_some_and(|ranges| ranges.contains(&self.tokens[callee_end].range))
    }

    fn custom_component_argument_context(
        &self,
        expression: &crate::analysis::sdk_surface::ExpressionType,
        argument: usize,
    ) -> Option<SurfaceContext> {
        if argument != 0 {
            return None;
        }
        let declaration = expression.declaration.as_ref()?;
        if declaration.kind != ItemKind::Struct {
            return None;
        }
        let file = self.snapshot().file_id_for_path(&declaration.module.path)?;
        if !component_instance_in_file(self.snapshot(), file, declaration.name_range) {
            return None;
        }
        Some(SurfaceContext {
            module: declaration.module.clone(),
            ty: SurfaceType::Name {
                path: vec![declaration.name.clone()?],
                args: Vec::new(),
            },
        })
    }

    fn object_member_contexts(&mut self, groups: (usize, usize), depth: usize) {
        let (object_open, expression_open) = groups;
        let tokens = self.tokens;
        let Some(expression_close) = matching_group_end(tokens, expression_open) else {
            return;
        };
        let Some(object_close) = matching_group_end(tokens, object_open) else {
            return;
        };
        let Some(colon) = expression_open.checked_sub(1) else {
            return;
        };
        if tokens[colon].kind != TokenKind::Colon {
            return;
        }
        let Some(key) = colon.checked_sub(1) else {
            return;
        };
        if !direct_object_value(
            tokens,
            object_open,
            expression_open,
            expression_close,
            object_close,
        ) {
            return;
        }
        let text = self.file.document.text();
        let name = token_text(text, tokens[key].range);
        let name = if tokens[key].kind == TokenKind::String {
            let Some(name) = name.get(1..name.len().saturating_sub(1)) else {
                return;
            };
            name
        } else if tokens[key].kind == TokenKind::Ident {
            name
        } else {
            return;
        };
        let mut parents = Vec::new();
        let mut walk = SurfaceWalk {
            semantics: self.semantics,
            file: self.file,
            tokens,
            hovered_name: self.hovered_name,
            arkui_component_callees: None,
            union_narrowing: self.union_narrowing,
            out: &mut parents,
        };
        walk.expression_surface_contexts(object_open, depth + 1);
        for parent in parents {
            if let Some(member) =
                self.semantics
                    .surface()
                    .member_of_type(&parent.module, &parent.ty, name)
            {
                self.out.push(SurfaceContext {
                    module: member.declaration.module.clone(),
                    ty: member.ty,
                });
            }
        }
    }

    fn array_element_contexts(&mut self, groups: (usize, usize), depth: usize) {
        let (array_open, expression_open) = groups;
        let tokens = self.tokens;
        let Some(expression_close) = matching_group_end(tokens, expression_open) else {
            return;
        };
        let Some(array_close) = matching_group_end(tokens, array_open) else {
            return;
        };
        if !direct_array_element(
            tokens,
            array_open,
            expression_open,
            expression_close,
            array_close,
        ) {
            return;
        }
        let index = argument_index(tokens, array_open, expression_open);
        let mut parents = Vec::new();
        let mut walk = SurfaceWalk {
            semantics: self.semantics,
            file: self.file,
            tokens,
            hovered_name: self.hovered_name,
            arkui_component_callees: None,
            union_narrowing: self.union_narrowing,
            out: &mut parents,
        };
        walk.expression_surface_contexts(array_open, depth + 1);
        for parent in parents {
            element_types(&parent.module, &parent.ty, index, self.out);
        }
    }

    fn snapshot(&self) -> &'s AnalysisSnapshot {
        self.semantics.snapshot
    }
}

/// One contextual object key proved by a projected call argument or a written
/// value type.
pub(crate) struct CallContextualKeyMember {
    pub member: SurfaceMember,
    pub owner: String,
}

/// One object-literal property whose surrounding contextual union has several
/// proven declarations for the key. Its value type comes from the literal
/// itself, so no SDK branch supplies a guessed declaration identity.
pub(crate) struct InferredCallContextualKeyMember {
    pub name: String,
    pub ty: String,
}

/// The honest outcomes of a contextual-key query.
pub(crate) enum CallContextualKeyMemberResult {
    Unique(Box<CallContextualKeyMember>),
    UniqueInline(Box<SurfaceMemberShape>),
    Inferred(InferredCallContextualKeyMember),
    NoProof,
}

impl<'a> Navigation<'a> {
    /// The SDK declaration a key of a value object literal names when that
    /// literal is an argument or nested value of an SDK/project call, or when
    /// its written type is a type body or an array of one.
    ///
    /// This is intentionally narrower than inference: a call must have a
    /// complete syntactic argument and a written type must name one type body.
    /// The projected signatures or body members must then agree on one
    /// declaration for `name`, with every parameter or array type fully
    /// modelled. Nested objects and arrays inherit their parent context through
    /// the same proof.
    pub(crate) fn call_contextual_object_key_member(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
        union_narrowing: UnionNarrowing,
    ) -> CallContextualKeyMemberResult {
        let Some((property, context)) =
            self.contextual_object_key_context(file, tokens, index, name)
        else {
            return CallContextualKeyMemberResult::NoProof;
        };
        let multiple = match context {
            ObjectLiteralContext::Inferred => {
                let semantics = Semantics::with_graph_and_cache(
                    self.snapshot,
                    &self.graph,
                    self.sdk_modules.clone(),
                );
                let mut contexts = Vec::new();
                let mut walk = SurfaceWalk {
                    semantics: &semantics,
                    file,
                    tokens,
                    hovered_name: name,
                    arkui_component_callees: None,
                    union_narrowing,
                    out: &mut contexts,
                };
                walk.expression_surface_contexts(property.open, 0);
                match unique_surface_member(&semantics, contexts, name) {
                    SurfaceMemberChoice::Unique(member) => {
                        return CallContextualKeyMemberResult::Unique(member);
                    }
                    SurfaceMemberChoice::UniqueInline(member) => {
                        return CallContextualKeyMemberResult::UniqueInline(member);
                    }
                    SurfaceMemberChoice::Multiple(candidates) => candidates,
                    SurfaceMemberChoice::NoProof => return CallContextualKeyMemberResult::NoProof,
                }
            }
            ObjectLiteralContext::Bodies(bodies) => {
                return self
                    .written_contextual_key_member(file, name, &bodies)
                    .map_or(CallContextualKeyMemberResult::NoProof, |member| {
                        CallContextualKeyMemberResult::Unique(Box::new(member))
                    });
            }
            ObjectLiteralContext::Ambiguous => return CallContextualKeyMemberResult::NoProof,
        };
        if let Some(ty) = shared_multiple_value_type(&multiple, tokens, file.document.text(), index)
        {
            return CallContextualKeyMemberResult::Inferred(InferredCallContextualKeyMember {
                name: name.to_owned(),
                ty,
            });
        }
        if let Some(member) = shared_inline_surface_member(&multiple, name) {
            return CallContextualKeyMemberResult::UniqueInline(Box::new(member));
        }
        let semantics =
            Semantics::with_graph_and_cache(self.snapshot, &self.graph, self.sdk_modules.clone());
        self.inferred_call_contextual_key_member(&semantics, file, tokens, index, name)
            .map_or(
                CallContextualKeyMemberResult::NoProof,
                CallContextualKeyMemberResult::Inferred,
            )
    }

    fn written_contextual_key_member(
        &self,
        file: &Arc<LoadedModule>,
        name: &str,
        bodies: &[(PathBuf, TextRange)],
    ) -> Option<CallContextualKeyMember> {
        let [(body_path, body_identity)] = bodies else {
            return None;
        };
        let body_module = if body_path == &file.path {
            Arc::clone(file)
        } else {
            self.graph.load(body_path)?
        };
        let body = type_bodies(&body_module)
            .into_iter()
            .find(|candidate| candidate.identity == *body_identity)?;
        let (member_path, member_identity) =
            self.contextual_member(file, name, ObjectLiteralContext::Bodies(bodies.to_vec()))?;
        let ty = SurfaceType::Name {
            path: vec![body.name.clone()],
            args: Vec::new(),
        };
        let semantics =
            Semantics::with_graph_and_cache(self.snapshot, &self.graph, self.sdk_modules.clone());
        let member = semantics
            .surface()
            .member_of_type(&body_module, &ty, name)?;
        if member.declaration.module.path != member_path
            || member.declaration.name_range != member_identity
        {
            return None;
        }
        let owner = if member.qualifies_owner() {
            ty.display()
        } else {
            String::new()
        };
        Some(CallContextualKeyMember { member, owner })
    }

    /// The **type-body member a contextual object literal's key names**, when
    /// the caret sits on that key: the class/interface member whose type the
    /// literal's written context is, and whose name the key spells.
    ///
    /// Only the proven instance-side case answers: the literal's context must
    /// name exactly one type body that declares `name` on its instance side. A
    /// **shorthand** key is not answered here — the token also reads the local
    /// it spells, and the local's own anchor owns it; the member's occurrence
    /// set still rewrites the key as `new_name: local` (see
    /// [`Self::contextual_object_key_context`] and [`super::spelling`]).
    pub(super) fn contextual_object_key_member(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<(PathBuf, TextRange)> {
        let (property, context) = self.contextual_object_key_context(file, tokens, index, name)?;
        if property.shorthand {
            return None;
        }
        self.contextual_member(file, name, context)
    }

    pub(crate) fn contextual_object_key_definition(
        &self,
        uri: &str,
        position: lsp_types::Position,
    ) -> Vec<Occurrence> {
        let Some(file) = self.graph.load_uri(uri) else {
            return Vec::new();
        };
        let document = &file.document;
        let tokens = self.tokens(&file);
        let (identifier, index) = if let Some(identifier) = caret_identifier(document, position) {
            let Some(index) = token_index_at(&tokens, identifier.range.start()) else {
                return Vec::new();
            };
            if tokens[index].range != identifier.range {
                return Vec::new();
            }
            (identifier, index)
        } else {
            let Some(index) = token_index_at(&tokens, caret_offset(document, position)) else {
                return Vec::new();
            };
            let Some(identifier) =
                contextual_string_key_identifier(&tokens, document.text(), index)
            else {
                return Vec::new();
            };
            (identifier, index)
        };
        let Some((property, context)) =
            self.contextual_object_key_context(&file, &tokens, index, &identifier.text)
        else {
            return Vec::new();
        };
        if property.shorthand {
            return Vec::new();
        }
        let declarations = match context {
            ObjectLiteralContext::Inferred => {
                let semantics = self.semantics();
                let mut contexts = Vec::new();
                let mut walk = SurfaceWalk {
                    semantics: &semantics,
                    file: &file,
                    tokens: &tokens,
                    hovered_name: &identifier.text,
                    arkui_component_callees: None,
                    union_narrowing: UnionNarrowing::ShapeOnly,
                    out: &mut contexts,
                };
                walk.expression_surface_contexts(property.open, 0);
                definition_members(&semantics, contexts, &identifier.text)
            }
            written => self
                .contextual_member(&file, &identifier.text, written)
                .map(|(path, range)| vec![(path, range)])
                .unwrap_or_default(),
        };
        declarations
            .into_iter()
            .map(|(path, range)| Occurrence {
                uri: path_to_uri(&path),
                range,
                renamable: false,
                role: Role::Declaration,
                text: identifier.text.clone(),
                edit: EditShape::Plain,
            })
            .collect()
    }

    fn contextual_member(
        &self,
        file: &Arc<LoadedModule>,
        name: &str,
        context: ObjectLiteralContext,
    ) -> Option<(PathBuf, TextRange)> {
        let ObjectLiteralContext::Bodies(bodies) = context else {
            return None;
        };
        let [(path, identity)] = &bodies[..] else {
            return None;
        };
        let declaring = match path == &file.path {
            true => Arc::clone(file),
            false => self.graph.load(path)?,
        };
        let declaring_tokens = self.tokens(&declaring);
        let body = type_bodies(&declaring)
            .into_iter()
            .find(|candidate| candidate.identity == *identity)?;
        let text = declaring.document.text();
        if let Some(member) = body.children.iter().find(|child| {
            child.name == name && member_side_is(&declaring_tokens, text, child, Side::Instance)
        }) {
            return Some((path.clone(), self.member_key(&declaring, body, member)));
        }
        // An ancestor may declare the member the key spells
        // (`class Sub extends Base` + `const value: Sub = { payment: 0 }`).
        self.inherited_member_identity(&declaring, &declaring_tokens, body, name, Side::Instance, 0)
    }

    /// The **context** of a value object literal's key token: the key's own
    /// property shape (shorthand included) and what the literal's written
    /// context proves about the type the key belongs to.
    ///
    /// `None` when the token is not a top-level key of a value object literal.
    /// A key may be an identifier, a quoted string or a statically-computed
    /// string; a string key's [`ObjectProperty::key`] is its **content** range
    /// (the edit target), not the token including quotes.
    ///
    /// The context is read from the source shape alone — a declarator/parameter
    /// annotation, or an assignment to a target whose own declaration states
    /// the type — never from the literal's content, so a key of an unannotated
    /// literal keeps its inferred property symbol.
    pub(super) fn contextual_object_key_context(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<(ObjectProperty, ObjectLiteralContext)> {
        let text = file.document.text();
        let token = tokens.get(index)?;
        let (open, property) = match token.kind {
            TokenKind::Ident => {
                if token_text(text, token.range) != name {
                    return None;
                }
                let open = enclosing_group(tokens, index)?;
                let close = matching_group_end(tokens, open)?;
                let property = self.object_literal_key(file, tokens, open, close, name)?;
                if property.key != token.range {
                    return None;
                }
                (open, property)
            }
            // A quoted or statically-computed key (`{ 'payment': 0 }`,
            // `{ ['payment']: 0 }`) spells the same member. The edit range is
            // the string **content**, like the `x['m']` string-key spelling.
            TokenKind::String => {
                let open = literal_group_of_string_key(tokens, index)?;
                let close = matching_group_end(tokens, open)?;
                let key = contextual_string_key_range(tokens, text, open, close, index, name)?;
                (
                    open,
                    ObjectProperty {
                        key,
                        shorthand: false,
                        open,
                        close,
                    },
                )
            }
            TokenKind::Number | TokenKind::BigInt => {
                let open = enclosing_group(tokens, index)?;
                let close = matching_group_end(tokens, open)?;
                if !index.checked_sub(1).is_some_and(|before| {
                    matches!(tokens[before].kind, TokenKind::LBrace | TokenKind::Comma)
                }) || tokens.get(index + 1)?.kind != TokenKind::Colon
                    || canonical_member_name(token.kind, token_text(text, token.range))? != name
                {
                    return None;
                }
                (
                    open,
                    ObjectProperty {
                        key: token.range,
                        shorthand: false,
                        open,
                        close,
                    },
                )
            }
            _ => return None,
        };
        let close = property.close;
        let namespace = file.namespaces.namespace_at(tokens[index].range.start());
        if !self.object_literal_group_is_value(file, tokens, open, namespace) {
            return None;
        }
        let mut walk = AliasWalk::default();
        let context = self.object_literal_context(file, tokens, open, close, &mut walk, 0);
        Some((property, context))
    }

    /// What the value object literal braced by `open`/`close` writes as its own
    /// **type context**, if anything.
    ///
    /// Parentheses that enclose exactly the literal pass the annotation
    /// through (`const value: Count = ({ … })`), so that shape is the same
    /// context. A **binding pattern** head with a written type
    /// (`const { a }: Count = { … }`) is `Ambiguous`: the annotation types the
    /// value, so the literal's key may be the member's, and answering the
    /// declaration and the read without it would be a partial edit.
    fn object_literal_context(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        open: usize,
        close: usize,
        walk: &mut AliasWalk,
        depth: usize,
    ) -> ObjectLiteralContext {
        if depth >= GROUP_DEPTH {
            return ObjectLiteralContext::Ambiguous;
        }
        let text = file.document.text();
        // The literal may be wrapped in parentheses that enclose exactly it
        // (`const value: Count = ({ payment: 0 })`), and those wrappers pass
        // the value through: the annotation before the `=` is still the
        // literal's written context.
        let Some((eq, outer)) = initializer_eq_before(tokens, open, close) else {
            return self.array_element_context(file, tokens, open, close, walk, depth);
        };
        // The annotation only types the initializer when the literal (after
        // its wrappers) **is** that value. `= { … }.member`, `= { … } as T`
        // and `= { … } satisfies T` are expressions whose key belongs to
        // another context; an ASI/unknown right boundary is no proof either.
        let boundary = literal_value_boundary(tokens, text, outer);
        if boundary == LiteralValueBoundary::Subexpression {
            return ObjectLiteralContext::Inferred;
        }
        let context = if let Some(start) = declarator_annotation_start(tokens, text, eq) {
            self.written_context(file, tokens, start, walk)
        } else if pattern_annotation_before(tokens, eq) {
            // A **destructuring declaration** with a written type
            // (`const { a }: Count = { payment: 0 }`) annotates the value but
            // its head is a pattern, not a name this reader models. Refuse
            // rather than answer the declaration and the read while leaving
            // the key stale.
            ObjectLiteralContext::Ambiguous
        } else {
            self.assignment_context(file, tokens, eq, close, walk)
        };
        match boundary {
            LiteralValueBoundary::Value => context,
            // A written context exists but the literal's right boundary cannot
            // prove it is the whole value: a key here may be the member's, so
            // refuse rather than drop it.
            LiteralValueBoundary::Unknown if !matches!(context, ObjectLiteralContext::Inferred) => {
                ObjectLiteralContext::Ambiguous
            }
            LiteralValueBoundary::Unknown => ObjectLiteralContext::Inferred,
            LiteralValueBoundary::Subexpression => ObjectLiteralContext::Inferred,
        }
    }

    /// How the context body at `(path, identity)` relates to the member
    /// `proof` is classifying: the body itself or the **nearest** ancestor that
    /// declares the same instance member is [`Receiver::Same`], another
    /// declaration (including a **nearer override** between the context body and
    /// the member's class) or a fully read chain that never reaches the member
    /// is [`Receiver::Different`], and a heritage chain this layer cannot read
    /// is [`Receiver::Unprovable`] (the caller refuses).
    ///
    /// The identity comparison is the caret's own
    /// ([`Self::inherited_member_identity`] / [`Self::member_key`]): a key of a
    /// `class Sub extends Base { payment: … }` literal belongs to `Sub.payment`,
    /// so the same token is never in both members' sets.
    pub(super) fn contextual_body_receiver(
        &self,
        proof: &MemberProof<'_>,
        path: &std::path::Path,
        identity: TextRange,
    ) -> Receiver {
        if path == proof.declaring.path && identity == proof.class.identity {
            return Receiver::Same(Side::Instance);
        }
        let declaring = match path == proof.declaring.path {
            true => Arc::clone(proof.declaring),
            false => match self.graph.load(path) {
                Some(module) => module,
                None => return Receiver::Unprovable,
            },
        };
        let tokens = self.tokens(&declaring);
        let text = declaring.document.text();
        let Some(body) = type_bodies(&declaring)
            .into_iter()
            .find(|candidate| candidate.identity == identity)
        else {
            return Receiver::Unprovable;
        };
        // The context body itself may **shadow** the member: a
        // `class Sub extends Base { payment: 0 }` literal's key belongs to
        // `Sub.payment`, not to the `Base.payment` being classified. The
        // shadow check reads the same instance side the key spells, and the
        // ancestor walk below starts past this body.
        if body.children.iter().any(|child| {
            child.name == proof.member.name && member_side_is(&tokens, text, child, Side::Instance)
        }) {
            return Receiver::Different;
        }
        match type_body_heritage(&declaring, &tokens, text, body.name_range) {
            // No `extends`/`implements` clause: a different body cannot be a
            // subtype of the member's, so the key is provably not this member.
            Some(false) => Receiver::Different,
            Some(true) => {
                let Some(open) = type_body_body_brace(&tokens, body) else {
                    return Receiver::Unprovable;
                };
                match self.heritage_reaches_class(proof, &declaring, &tokens, open, 0) {
                    Some(false) => Receiver::Different,
                    None => Receiver::Unprovable,
                    Some(true) => {
                        // Reaching the member's class is not enough: a nearer
                        // ancestor may declare the same instance member and
                        // shadow it. The key belongs to the **nearest**
                        // declaration, exactly as the caret's
                        // `inherited_member_identity` answers, so only that
                        // member's own identity is `Same`.
                        let own = (
                            proof.declaring.path.clone(),
                            self.member_key(proof.declaring, proof.class, proof.member),
                        );
                        match self.inherited_member_identity(
                            &declaring,
                            &tokens,
                            body,
                            proof.member.name.as_str(),
                            Side::Instance,
                            0,
                        ) {
                            Some(found) if found == own => Receiver::Same(Side::Instance),
                            Some(_) => Receiver::Different,
                            None => Receiver::Unprovable,
                        }
                    }
                }
            }
            None => Receiver::Unprovable,
        }
    }

    /// The bodies a **written annotation** at `start` proves
    /// ([`Self::written_type_bodies`]); a shape it cannot pin is `Ambiguous`.
    fn written_context(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
        walk: &mut AliasWalk,
    ) -> ObjectLiteralContext {
        match self.written_type_bodies(module, tokens, start, walk) {
            Some(bodies) => ObjectLiteralContext::Bodies(bodies),
            None => ObjectLiteralContext::Ambiguous,
        }
    }

    /// The type body a `this` at `index` is bound to, and the side of the class
    /// element it sits in: the innermost group that establishes a `this`
    /// ([`this_group`]), walking out of the groups that inherit it. `None` for
    /// a `this` an object literal binds, a plain top-level function's dynamic
    /// `this`, and an unplaced group — no body such a `this` could assign
    /// through.
    fn this_owning_type_body(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
    ) -> Option<(usize, Side)> {
        let text = file.document.text();
        let mut at = index;
        for _ in 0..GROUP_DEPTH {
            let open = enclosing_group(tokens, at)?;
            match this_group(tokens, text, open, &file.braces) {
                ThisGroup::Transparent => at = open,
                ThisGroup::ObjectLiteral | ThisGroup::Unknown => return None,
                ThisGroup::TypeBody { .. } => {
                    let side = class_element_head(tokens, open, at)
                        .and_then(|head| element_head_side(tokens, text, head, at))?;
                    return Some((open, side));
                }
                ThisGroup::FunctionLike => {
                    let owner = enclosing_group(tokens, open)?;
                    if !matches!(
                        this_group(tokens, text, owner, &file.braces),
                        ThisGroup::TypeBody { .. }
                    ) {
                        return None;
                    }
                    let side = class_element_head(tokens, owner, open)
                        .and_then(|head| element_head_side(tokens, text, head, open))?;
                    return Some((owner, side));
                }
            }
        }
        None
    }

    /// The declaration token of the member `name` on `side` in the type body
    /// whose body brace is `body_open`; `None` when the body declares none.
    fn member_declaration_at_brace(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        body_open: usize,
        name: &str,
        side: Side,
    ) -> Option<usize> {
        let text = file.document.text();
        let body = type_bodies(file)
            .into_iter()
            .find(|candidate| type_body_body_brace(tokens, candidate) == Some(body_open))?;
        let member = body
            .children
            .iter()
            .find(|child| child.name == name && member_side_is(tokens, text, child, side))?;
        tokens
            .iter()
            .position(|token| token.range == member.name_range)
    }
}

fn shared_inline_surface_member(
    candidates: &[CallContextualKeyMember],
    name: &str,
) -> Option<SurfaceMemberShape> {
    let first = candidates.first()?.member.clone();
    let same_shape = candidates.iter().all(|candidate| {
        candidate.member.kind == first.kind
            && candidate.member.detail == first.detail
            && candidate.member.completion_detail == first.completion_detail
            && candidate.member.signatures == first.signatures
            && candidate.member.optional == first.optional
            && candidate.member.ty == first.ty
    });
    same_shape.then(|| SurfaceMemberShape {
        name: name.to_owned(),
        ty: if first.optional {
            optional_read_type(first.ty)
        } else {
            first.ty
        },
        optional: first.optional,
        method: !first.signatures.is_empty(),
    })
}

fn optional_read_type(ty: SurfaceType) -> SurfaceType {
    let undefined = SurfaceType::Name {
        path: vec!["undefined".to_owned()],
        args: Vec::new(),
    };
    let already_includes_undefined = match &ty {
        SurfaceType::Union(elements) => elements.contains(&undefined),
        other => other == &undefined,
    };
    if already_includes_undefined {
        return ty;
    }
    match ty {
        SurfaceType::Union(mut elements) => {
            elements.push(undefined);
            SurfaceType::Union(elements)
        }
        other => SurfaceType::Union(vec![other, undefined]),
    }
}

fn property_value_type(ty: SurfaceType, name: &str) -> Option<SurfaceType> {
    match ty {
        SurfaceType::Object(members) => members
            .into_iter()
            .find(|member| member.name == name)
            .map(|member| member.ty),
        ty => Some(ty),
    }
}

fn is_named_surface_type(ty: Option<&SurfaceType>, expected: &str) -> bool {
    matches!(
        ty,
        Some(SurfaceType::Name { path, args })
            if args.is_empty() && path.len() == 1 && path[0] == expected
    )
}
