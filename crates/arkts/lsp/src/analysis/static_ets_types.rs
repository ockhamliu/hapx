//! Static ETS primitive and literal type checks.
//!
//! Static ETS replaces the JavaScript numeric model with fixed-width primitive
//! types (`byte`, `short`, `int`, `long`, `float`, `double`, `char`, `boolean`,
//! `string`). Its assignment relation is not the ordinary ArkTS relation:
//! `let n: int = 1.5` is rejected, while `let n: int = 1.0` is accepted because
//! the literal is a constant that narrows exactly.
//!
//! This module owns a deliberately small, closed model:
//!
//! * primitive annotations (`byte`, `short`, `int`, `long`, `float`, `double`,
//!   `char`, `boolean`, `string`, and the `number` spelling rendered as
//!   `double`);
//! * string-literal annotations (`"on"`), the only literal type the static
//!   parser produces;
//! * numeric, string, character and boolean literal initializers;
//! * references to declarations this file itself annotates/infers, including
//!   annotated `const` declarations that keep the converted constant;
//! * annotated parameters, including their default initializers;
//! * class fields read through `this.field` or an unqualified member name.
//!
//! Everything else is [`Ty::Unknown`] and produces **no** diagnostic. That is
//! the module's fail-closed boundary: a type this stage cannot prove is never
//! turned into a guessed error. The boundary is what keeps the stage from
//! regressing ordinary ArkTS/JavaScript, which never enter it.
//!
//! # Relation
//!
//! * an assignment whose source is a **constant** may narrow as well as widen,
//!   but a floating-point constant may narrow to an integral target only when
//!   the converted value is exactly the source value (`1.0` fits `int`,
//!   `1.5` does not), and an integral constant must fit the target's range;
//! * a non-constant numeric value only widens
//!   (`byte → short → int → long → float → double`, with `char` widening to
//!   `int` and beyond, and `byte` widening to `char`);
//! * a string literal is assignable to `string` but not to a different literal
//!   type, and no numeric literal is assignable to `string`;
//! * integral constant arithmetic folds `char`/integral operands with the
//!   promoted result kind, including `**`, so `c'a' + 1` stays a constant and
//!   fits a `byte`;
//! * an annotated `float` constant converts through `f32` (`1.00000001`
//!   becomes `1.0f`); an `f`-suffixed literal narrows at parse time;
//! * a floating constant at the `long` boundary (2^63) is accepted, matching
//!   the fixed-width range check.
//!
//! Static ETS assignment diagnostics use `2318`, anchored on the **value
//! expression**, not on the declaration name. The declaration constraints are
//! `2083` for a native function/method body, `2084` for a native constructor
//! body, and `2178` for inheriting from a local `final` class. Native bodies are
//! anchored on the body's opening brace; final inheritance on the superclass
//! name.
//!
//! # Coverage
//!
//! This stage reports **semantic** diagnostics only, and only for the model
//! above. Deliberately outside this batch (each stays silent, not a guessed
//! error): generic/named/object/array/union types, calls and constructors,
//! nullability, enum member types, imported declarations, control-flow
//! narrowing, compound assignments, destructuring, return types, and duplicate
//! package members. The tests separate syntax and semantic coverage.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use crate::analysis::body::DeclKind;
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::scope::{Scope, lookup_symbol};
use crate::analysis::symbol::{Namespace, SymbolKind};
use crate::syntax::green::{GreenElement, GreenNode, GreenToken};
use crate::syntax::tree::{children_with_ranges, unquote_string};
use crate::syntax::{ParseOutput, SyntaxKind, TokenKind};
use crate::text::{TextPosition, TextRange};

/// The primitive types this batch models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prim {
    Boolean,
    Byte,
    Short,
    Int,
    Long,
    Float,
    Double,
    Char,
    String,
}

impl Prim {
    fn display(self) -> &'static str {
        match self {
            Prim::Boolean => "boolean",
            Prim::Byte => "byte",
            Prim::Short => "short",
            Prim::Int => "int",
            Prim::Long => "long",
            Prim::Float => "float",
            Prim::Double => "double",
            Prim::Char => "char",
            Prim::String => "String",
        }
    }

    fn is_numeric(self) -> bool {
        matches!(
            self,
            Prim::Byte
                | Prim::Short
                | Prim::Int
                | Prim::Long
                | Prim::Float
                | Prim::Double
                | Prim::Char
        )
    }
}

/// A literal's compile-time value, used only for the constant narrowing rules.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Const {
    Int(i128),
    Float(f64),
    Char(u32),
    Bool(bool),
}

/// The static type model of this batch.
#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Prim(Prim, Option<Const>),
    StringLiteral(String),
    Null,
    Undefined,
    Unknown,
}

impl Ty {
    fn unknown() -> Ty {
        Ty::Unknown
    }

    fn primitive(kind: Prim) -> Ty {
        Ty::Prim(kind, None)
    }

    fn display(&self) -> Option<String> {
        match self {
            Ty::Prim(kind, _) => Some(kind.display().to_string()),
            Ty::StringLiteral(value) => Some(format!("\"{value}\"")),
            Ty::Null => Some("null".to_string()),
            Ty::Undefined => Some("undefined".to_string()),
            Ty::Unknown => None,
        }
    }

    /// Widen a literal initializer the way an unannotated `let`/`var` binding
    /// does. An unannotated `const` keeps the literal (and its constant value).
    fn widened(self) -> Ty {
        match self {
            Ty::StringLiteral(_) => Ty::primitive(Prim::String),
            Ty::Prim(kind, Some(_)) => Ty::primitive(kind),
            other => other,
        }
    }
}

/// One lowered expression location: the node plus its absolute source range.
#[derive(Clone)]
struct ExprSite {
    node: GreenNode,
    range: TextRange,
}

/// One declaration this file writes.
#[derive(Clone)]
struct DeclInfo {
    annotation: Option<Ty>,
    initializer: Option<ExprSite>,
    kind: DeclKind,
}

/// One field of a class/struct declaration.
#[derive(Clone)]
struct FieldInfo {
    ty: Ty,
    initializer: Option<ExprSite>,
    readonly: bool,
}

/// One class/struct declaration of this file.
struct ClassInfo {
    body: TextRange,
    name_range: Option<TextRange>,
    is_final: bool,
    base: Option<(String, TextRange)>,
    fields: HashMap<String, FieldInfo>,
}

/// A relation waiting for every declaration of the file to be collected.
enum Pending {
    Value { target: Ty, value: ExprSite },
    Assignment { target: ExprSite, value: ExprSite },
}

/// Static ETS semantic diagnostics for one parsed file under its bound scope.
///
/// The caller runs this only for [`crate::syntax::LanguageMode::EtsStatic`],
/// so ordinary ArkTS and JavaScript keep `analysis::ty`'s stage unchanged.
pub(crate) fn diagnostics(parsed: &ParseOutput, scope: &Scope) -> Vec<Diagnostic> {
    let root = &parsed.green;
    let root_range = TextRange::new(TextPosition::new(0), root.text_len());
    let mut checker = StaticEtsTypes {
        scope,
        decls: HashMap::new(),
        classes: Vec::new(),
        pending: Vec::new(),
        resolved: RefCell::new(HashMap::new()),
        visiting: RefCell::new(HashSet::new()),
        diagnostics: Vec::new(),
    };
    checker.collect(root, root_range);
    checker.check_pending();
    checker.diagnostics
}

/// The state of one file's pass.
struct StaticEtsTypes<'a> {
    scope: &'a Scope,
    decls: HashMap<TextRange, DeclInfo>,
    classes: Vec<ClassInfo>,
    pending: Vec<Pending>,
    resolved: RefCell<HashMap<TextRange, Ty>>,
    visiting: RefCell<HashSet<TextRange>>,
    diagnostics: Vec<Diagnostic>,
}

impl StaticEtsTypes<'_> {
    /// Collect declarations, classes, assignments and native bodies.
    ///
    /// Iterative on the green tree's child nodes: the parser can build very
    /// deep expression chains, so this walk owns a heap stack like every other
    /// analysis walk.
    fn collect(&mut self, root: &GreenNode, root_range: TextRange) {
        let mut stack = vec![(root.clone(), root_range, None::<DeclKind>)];
        while let Some((node, range, declaration_kind)) = stack.pop() {
            match node.kind() {
                SyntaxKind::VariableDeclaration => {
                    let kind = declaration_kind_of(&node, range);
                    for (child, child_range) in child_nodes(&node, range) {
                        stack.push((child, child_range, kind));
                    }
                    continue;
                }
                SyntaxKind::VariableDeclarator => {
                    self.collect_declarator(&node, range, declaration_kind);
                }
                SyntaxKind::ClassDeclaration
                | SyntaxKind::ClassExpression
                | SyntaxKind::StructDeclaration => {
                    self.collect_class(&node, range);
                }
                SyntaxKind::FunctionDeclaration => {
                    self.check_native_body(&node, range);
                    self.collect_parameters(&node, range);
                }
                SyntaxKind::FunctionExpression | SyntaxKind::ArrowFunctionExpression => {
                    self.collect_parameters(&node, range);
                }
                SyntaxKind::AssignmentExpression => {
                    if let Some((target, value)) = assignment_sites(&node, range) {
                        self.pending.push(Pending::Assignment { target, value });
                    }
                }
                _ => {}
            }
            for (child, child_range) in child_nodes(&node, range) {
                stack.push((child, child_range, None));
            }
        }
    }

    fn collect_declarator(&mut self, node: &GreenNode, range: TextRange, kind: Option<DeclKind>) {
        let Some(declaration) = declaration_site(node, range) else {
            return;
        };
        let annotation = declaration.annotation.as_ref().and_then(annotation_type);
        if let (Some(annotation), Some(initializer)) = (&annotation, &declaration.initializer) {
            self.pending.push(Pending::Value {
                target: annotation.clone(),
                value: initializer.clone(),
            });
        }
        let info = DeclInfo {
            annotation,
            initializer: declaration.initializer,
            kind: kind.unwrap_or(DeclKind::Let),
        };
        self.decls.insert(declaration.name_range, info);
    }

    /// Bind a callable's annotated parameters so assignments and default
    /// initializers use the declared type. Only parameters inside the
    /// parenthesised list are read; a return annotation and a body statement
    /// are outside it.
    fn collect_parameters(&mut self, node: &GreenNode, range: TextRange) {
        let mut depth = 0usize;
        let mut current: Option<(TextRange, Option<Ty>, Option<ExprSite>)> = None;
        for (child, child_range) in children_with_ranges(node, range.start()) {
            match child {
                GreenElement::Token(token) => match token_kind(token) {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen if depth > 0 => {
                        depth -= 1;
                        if depth == 0 {
                            self.finish_parameter(&mut current);
                            break;
                        }
                    }
                    TokenKind::Comma if depth == 1 => self.finish_parameter(&mut current),
                    TokenKind::Eq if depth == 1 => {
                        if let Some((_, _, initializer)) = current.as_mut()
                            && initializer.is_none()
                            && let Some(next) = next_node_after(node, range, child_range)
                        {
                            *initializer = Some(next);
                        }
                    }
                    _ => {}
                },
                GreenElement::Node(child) if depth == 1 => match child.kind() {
                    SyntaxKind::BindingIdentifier => {
                        self.finish_parameter(&mut current);
                        if let Some(token) = first_significant_token(&child, child_range) {
                            current = Some((token.range, None, None));
                        }
                    }
                    SyntaxKind::TypeAnnotation => {
                        if let Some((_, annotation, _)) = current.as_mut()
                            && annotation.is_none()
                        {
                            *annotation = annotation_type(&ExprSite {
                                node: child,
                                range: child_range,
                            });
                        }
                    }
                    _ => {}
                },
                GreenElement::Node(_) => {}
            }
        }
        self.finish_parameter(&mut current);
    }

    fn finish_parameter(
        &mut self,
        current: &mut Option<(TextRange, Option<Ty>, Option<ExprSite>)>,
    ) {
        let Some((name_range, annotation, initializer)) = current.take() else {
            return;
        };
        let Some(annotation) = annotation else {
            return;
        };
        if let Some(initializer) = &initializer {
            self.pending.push(Pending::Value {
                target: annotation.clone(),
                value: initializer.clone(),
            });
        }
        self.decls.insert(
            name_range,
            DeclInfo {
                annotation: Some(annotation),
                initializer,
                kind: DeclKind::Let,
            },
        );
    }

    fn collect_class(&mut self, node: &GreenNode, range: TextRange) {
        let Some(mut class) = class_info(node, range) else {
            return;
        };
        for (field, field_range) in child_nodes(node, range) {
            if field.kind() != SyntaxKind::FieldDeclaration {
                continue;
            }
            let Some(field) = field_site(&field, field_range) else {
                continue;
            };
            if let (Some(annotation), Some(initializer)) = (&field.ty, &field.info.initializer) {
                self.pending.push(Pending::Value {
                    target: annotation.clone(),
                    value: initializer.clone(),
                });
            }
            class.fields.insert(field.name, field.info);
        }
        self.classes.push(class);
    }

    /// Native function/method and native constructor bodies.
    fn check_native_body(&mut self, node: &GreenNode, range: TextRange) {
        let tokens = token_sites(node, range);
        let Some(paren) = tokens
            .iter()
            .position(|token| token.kind == TokenKind::LParen)
        else {
            return;
        };
        let function = tokens
            .iter()
            .position(|token| token.kind == TokenKind::Ident && token.text == "function");
        let name_index = function.map_or_else(
            || method_name_index(&tokens, paren),
            |function| {
                tokens
                    .iter()
                    .enumerate()
                    .skip(function + 1)
                    .take(paren.saturating_sub(function + 1))
                    .find(|(_, token)| token.kind == TokenKind::Ident)
                    .map(|(index, _)| index)
            },
        );
        let native = tokens
            .iter()
            .position(|token| token.kind == TokenKind::Ident && token.text == "native");
        // `native` is the modifier only when it precedes what it modifies. A
        // declaration named `native` (`function native() {}`) is not a native
        // function, and neither is an accessor named `native`.
        let Some(native) = native.filter(|native| {
            name_index.is_some_and(|name| *native < name)
                || function.is_some_and(|function| *native < function)
        }) else {
            return;
        };
        if native > paren {
            return;
        }
        // The parser keeps a function body's braces as direct tokens and its
        // statements as direct children (there is no `BlockStatement` node for
        // a declaration body), so the body-start anchor is the
        // opening brace token itself.
        let Some(body) = tokens
            .iter()
            .skip(paren)
            .find(|token| token.kind == TokenKind::LBrace)
        else {
            return;
        };
        let name = name_index.map(|index| tokens[index].text.as_str());
        let (code, message) = if name == Some("constructor") {
            (
                DiagnosticCode::StaticEtsNativeConstructorBody,
                "Native constructor declaration cannot have a body.",
            )
        } else {
            (
                DiagnosticCode::StaticEtsNativeFunctionBody,
                "Native, Abstract and Declare methods cannot have body.",
            )
        };
        self.diagnostics
            .push(Diagnostic::new(code, Severity::Error, body.range, message));
    }

    fn check_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        for relation in pending {
            match relation {
                Pending::Value { target, value } => {
                    let source = self.infer(&value, 0);
                    self.report(&source, &target, value.range);
                }
                Pending::Assignment { target, value } => {
                    let target_ty = self.target_type(&target);
                    let source = self.infer(&value, 0);
                    self.report(&source, &target_ty, value.range);
                }
            }
        }
        // A local `final` class is resolvable after the whole file is read, so
        // a base declared after its subclass is still checked. Resolution goes
        // through the binder: a same-named class outside this base's scope must
        // not make the relation fire.
        let finals: HashSet<TextRange> = self
            .classes
            .iter()
            .filter(|class| class.is_final)
            .filter_map(|class| class.name_range)
            .collect();
        let checks: Vec<(String, TextRange)> = self
            .classes
            .iter()
            .filter_map(|class| class.base.clone())
            .collect();
        for (base, range) in checks {
            let resolved = lookup_symbol(self.scope, range.start(), &base, Namespace::Type);
            if resolved.is_some_and(|symbol| finals.contains(&symbol.name_range)) {
                self.diagnostics.push(Diagnostic::new(
                    DiagnosticCode::StaticEtsExtendingFinal,
                    Severity::Error,
                    range,
                    "Cannot inherit with 'final' modifier.",
                ));
            }
        }
    }

    fn report(&mut self, source: &Ty, target: &Ty, range: TextRange) {
        if relation(source, target) != Some(false) {
            return;
        }
        let (Some(source), Some(target)) = (source.display(), target.display()) else {
            return;
        };
        self.diagnostics.push(Diagnostic::new(
            DiagnosticCode::StaticEtsTypeNotAssignable,
            Severity::Error,
            range,
            format!("Type '{source}' cannot be assigned to type '{target}'"),
        ));
    }

    fn target_type(&self, target: &ExprSite) -> Ty {
        match target.node.kind() {
            SyntaxKind::IdentifierExpression => {
                let Some(token) = first_significant_token(&target.node, target.range) else {
                    return Ty::unknown();
                };
                if token.text == "this" {
                    return Ty::unknown();
                }
                self.assignment_target_name(token.range.start(), &token.text)
            }
            SyntaxKind::MemberExpression => self.member_type_for(target, true),
            SyntaxKind::ParenthesizedExpression => {
                let child = child_nodes(&target.node, target.range).into_iter().next();
                match child {
                    Some((node, range)) => self.target_type(&ExprSite { node, range }),
                    None => Ty::unknown(),
                }
            }
            _ => Ty::unknown(),
        }
    }

    fn member_type(&self, target: &ExprSite) -> Ty {
        self.member_type_for(target, false)
    }

    fn member_type_for(&self, target: &ExprSite, write: bool) -> Ty {
        let nodes = child_nodes(&target.node, target.range);
        let Some((object, object_range)) = nodes.first() else {
            return Ty::unknown();
        };
        if object.kind() != SyntaxKind::IdentifierExpression {
            return Ty::unknown();
        }
        let Some(this) = first_significant_token(object, *object_range) else {
            return Ty::unknown();
        };
        if this.text != "this" {
            return Ty::unknown();
        }
        let Some(member) = member_name_token(&target.node, target.range) else {
            return Ty::unknown();
        };
        if write {
            self.writable_field_type(target.range.start(), &member.text)
        } else {
            self.field_type(target.range.start(), &member.text)
        }
    }

    fn field_type(&self, position: TextPosition, name: &str) -> Ty {
        self.enclosing_class(position)
            .and_then(|class| class.fields.get(name))
            .map(|field| field.ty.clone())
            .unwrap_or(Ty::Unknown)
    }

    fn writable_field_type(&self, position: TextPosition, name: &str) -> Ty {
        self.enclosing_class(position)
            .and_then(|class| class.fields.get(name))
            .filter(|field| !field.readonly)
            .map(|field| field.ty.clone())
            .unwrap_or(Ty::Unknown)
    }

    fn enclosing_class(&self, position: TextPosition) -> Option<&ClassInfo> {
        self.classes
            .iter()
            .filter(|class| class.body.start() <= position && position < class.body.end())
            .max_by_key(|class| class.body.start())
    }

    fn resolve_name(&self, position: TextPosition, name: &str) -> Ty {
        if let Some(symbol) = lookup_symbol(self.scope, position, name, Namespace::Value) {
            if self.decls.contains_key(&symbol.name_range) {
                return self.declaration_type(symbol.name_range);
            }
            if symbol.kind == SymbolKind::Field {
                return self.field_type(position, name);
            }
            return Ty::Unknown;
        }
        self.field_type(position, name)
    }

    /// A write target's type. A `const` binding and a `readonly` field are
    /// deliberately `Unknown`: their dedicated reassignment diagnostics are a
    /// later batch, and publishing a value-type mismatch at the value instead
    /// would be a different error.
    fn assignment_target_name(&self, position: TextPosition, name: &str) -> Ty {
        if let Some(symbol) = lookup_symbol(self.scope, position, name, Namespace::Value) {
            let Some(info) = self.decls.get(&symbol.name_range) else {
                return if symbol.kind == SymbolKind::Field {
                    self.writable_field_type(position, name)
                } else {
                    Ty::Unknown
                };
            };
            if info.kind == DeclKind::Const {
                return Ty::Unknown;
            }
            return self.declaration_type(symbol.name_range);
        }
        self.writable_field_type(position, name)
    }

    fn declaration_type(&self, range: TextRange) -> Ty {
        if let Some(cached) = self.resolved.borrow().get(&range) {
            return cached.clone();
        }
        let Some(info) = self.decls.get(&range).cloned() else {
            return Ty::Unknown;
        };
        if !self.visiting.borrow_mut().insert(range) {
            return Ty::Unknown;
        }
        let ty = match (info.annotation, info.initializer) {
            // A `const` keeps its converted constant type, converted to the
            // annotation when needed (`const c: int = 1.0` stays a constant
            // `int`, `const s: string = "on"` stays the literal `"on"`).
            (Some(annotation), Some(initializer)) if info.kind == DeclKind::Const => {
                let inferred = self.infer(&initializer, 0);
                declared_constant(&annotation, &inferred).unwrap_or(annotation)
            }
            (Some(annotation), _) => annotation,
            (None, Some(initializer)) => {
                let inferred = self.infer(&initializer, 0);
                if info.kind == DeclKind::Const {
                    inferred
                } else {
                    inferred.widened()
                }
            }
            (None, None) => Ty::Unknown,
        };
        self.visiting.borrow_mut().remove(&range);
        self.resolved.borrow_mut().insert(range, ty.clone());
        ty
    }

    fn infer(&self, site: &ExprSite, depth: usize) -> Ty {
        if depth > 64 {
            return Ty::unknown();
        }
        match site.node.kind() {
            SyntaxKind::LiteralExpression => literal_expression_type(&site.node, site.range),
            SyntaxKind::IdentifierExpression => {
                let Some(token) = first_significant_token(&site.node, site.range) else {
                    return Ty::unknown();
                };
                if let Some(literal) = keyword_literal(&token.text) {
                    literal
                } else if token.text == "this" {
                    Ty::unknown()
                } else {
                    self.resolve_name(token.range.start(), &token.text)
                }
            }
            SyntaxKind::ParenthesizedExpression => {
                let child = child_nodes(&site.node, site.range).into_iter().next();
                match child {
                    Some((node, range)) => self.infer(&ExprSite { node, range }, depth + 1),
                    None => Ty::unknown(),
                }
            }
            SyntaxKind::PrefixUnaryExpression => self.infer_unary(&site.node, site.range, depth),
            SyntaxKind::BinaryExpression => self.infer_binary(&site.node, site.range, depth),
            SyntaxKind::ConditionalExpression => {
                self.infer_conditional(&site.node, site.range, depth)
            }
            SyntaxKind::AssignmentExpression => assignment_sites(&site.node, site.range)
                .map(|(_, value)| self.infer(&value, depth + 1))
                .unwrap_or(Ty::Unknown),
            SyntaxKind::MemberExpression => self.member_type(site),
            SyntaxKind::NonNullExpression => {
                let child = child_nodes(&site.node, site.range).into_iter().next();
                match child {
                    Some((node, range)) => self.infer(&ExprSite { node, range }, depth + 1),
                    None => Ty::unknown(),
                }
            }
            SyntaxKind::SequenceExpression => {
                let child = child_nodes(&site.node, site.range).into_iter().last();
                match child {
                    Some((node, range)) => self.infer(&ExprSite { node, range }, depth + 1),
                    None => Ty::unknown(),
                }
            }
            _ => Ty::unknown(),
        }
    }

    fn infer_unary(&self, node: &GreenNode, range: TextRange, depth: usize) -> Ty {
        let tokens = token_sites(node, range);
        let Some(operator) = tokens
            .iter()
            .find(|token| {
                matches!(
                    token.kind,
                    TokenKind::Minus | TokenKind::Plus | TokenKind::Exclamation | TokenKind::Tilde
                )
            })
            .map(|token| token.kind)
        else {
            return Ty::unknown();
        };
        let Some((operand, operand_range)) = child_nodes(node, range).into_iter().next() else {
            return Ty::unknown();
        };
        let operand = self.infer(
            &ExprSite {
                node: operand,
                range: operand_range,
            },
            depth + 1,
        );
        match operator {
            TokenKind::Exclamation => Ty::primitive(Prim::Boolean),
            TokenKind::Minus | TokenKind::Plus => match operand {
                Ty::Prim(_, Some(Const::Int(value))) => {
                    let value = if operator == TokenKind::Minus {
                        -value
                    } else {
                        value
                    };
                    integer_literal_type(value)
                }
                Ty::Prim(kind, Some(Const::Float(value))) => {
                    let value = if operator == TokenKind::Minus {
                        -value
                    } else {
                        value
                    };
                    Ty::Prim(kind, Some(Const::Float(value)))
                }
                Ty::Prim(Prim::Char, Some(Const::Char(value))) => {
                    if operator == TokenKind::Minus {
                        integer_literal_type(-i128::from(value))
                    } else {
                        integer_literal_type(i128::from(value))
                    }
                }
                // Integer promotion: a non-constant `short`/`byte`/`char`
                // operand becomes `int`, which is why `let s: short = -b`
                // is the static ETS mismatch.
                Ty::Prim(Prim::Byte | Prim::Short | Prim::Char | Prim::Int, None) => {
                    Ty::primitive(Prim::Int)
                }
                Ty::Prim(Prim::Long, None) => Ty::primitive(Prim::Long),
                Ty::Prim(Prim::Float, None) => Ty::primitive(Prim::Float),
                Ty::Prim(Prim::Double, None) => Ty::primitive(Prim::Double),
                _ => Ty::unknown(),
            },
            TokenKind::Tilde => Ty::primitive(Prim::Int),
            _ => Ty::unknown(),
        }
    }

    fn infer_binary(&self, node: &GreenNode, range: TextRange, depth: usize) -> Ty {
        let nodes = child_nodes(node, range);
        if nodes.len() < 2 {
            return Ty::unknown();
        }
        let left = self.infer(
            &ExprSite {
                node: nodes[0].0.clone(),
                range: nodes[0].1,
            },
            depth + 1,
        );
        let right = self.infer(
            &ExprSite {
                node: nodes[1].0.clone(),
                range: nodes[1].1,
            },
            depth + 1,
        );
        let operator = binary_operator(node, range);
        if matches!(
            operator.as_deref(),
            Some("==" | "!=" | "===" | "!==" | "<" | ">" | "<=" | ">=" | "&&" | "||")
        ) {
            return Ty::primitive(Prim::Boolean);
        }
        match (left, right) {
            (left_ty, right_ty)
                if integral_constant(&left_ty).is_some()
                    && integral_constant(&right_ty).is_some() =>
            {
                let (Some(left), Some(right)) =
                    (integral_constant(&left_ty), integral_constant(&right_ty))
                else {
                    return Ty::unknown();
                };
                match operator.as_deref() {
                    Some("+" | "-" | "*" | "/" | "%" | "**") => {
                        let value = match operator.as_deref() {
                            Some("+") => left.checked_add(right),
                            Some("-") => left.checked_sub(right),
                            Some("*") => left.checked_mul(right),
                            Some("/") if right != 0 => Some(left / right),
                            Some("%") if right != 0 => Some(left % right),
                            Some("**") if (0..=i128::from(u32::MAX)).contains(&right) => {
                                left.checked_pow(right as u32)
                            }
                            _ => None,
                        };
                        let Some(value) = value else {
                            return Ty::unknown();
                        };
                        let promoted = match numeric_promotion(&left_ty, &right_ty) {
                            Ty::Prim(kind, _) => kind,
                            _ => return Ty::unknown(),
                        };
                        if constant_fits(Const::Int(value), promoted) {
                            Ty::Prim(promoted, Some(Const::Int(value)))
                        } else {
                            Ty::unknown()
                        }
                    }
                    _ => Ty::unknown(),
                }
            }
            (left, right)
                if left.is_numeric()
                    && right.is_numeric()
                    && matches!(
                        (&left, &right),
                        (
                            Ty::Prim(_, Some(Const::Float(_))),
                            Ty::Prim(_, Some(Const::Float(_) | Const::Int(_) | Const::Char(_)))
                        ) | (
                            Ty::Prim(_, Some(Const::Int(_) | Const::Char(_))),
                            Ty::Prim(_, Some(Const::Float(_)))
                        )
                    ) =>
            {
                let kind = match numeric_promotion(&left, &right) {
                    Ty::Prim(kind, _) => kind,
                    _ => Prim::Double,
                };
                let (Some(left), Some(right)) = (constant_float(&left), constant_float(&right))
                else {
                    return Ty::unknown();
                };
                let value = if kind == Prim::Float {
                    // Static ETS performs the operation in `f32`; computing in
                    // `f64` first would double-round and could guess a
                    // different constant.
                    let left = left as f32;
                    let right = right as f32;
                    match operator.as_deref() {
                        Some("+") => Some(f64::from(left + right)),
                        Some("-") => Some(f64::from(left - right)),
                        Some("*") => Some(f64::from(left * right)),
                        Some("/") => Some(f64::from(left / right)),
                        Some("%") => Some(f64::from(left % right)),
                        Some("**") => Some(f64::from(left.powf(right))),
                        _ => None,
                    }
                } else {
                    match operator.as_deref() {
                        Some("+") => Some(left + right),
                        Some("-") => Some(left - right),
                        Some("*") => Some(left * right),
                        Some("/") => Some(left / right),
                        Some("%") => Some(left % right),
                        Some("**") => Some(left.powf(right)),
                        _ => None,
                    }
                };
                let Some(value) = value else {
                    return Ty::unknown();
                };
                Ty::Prim(kind, Some(Const::Float(value)))
            }
            (left, right) if left.is_numeric() && right.is_numeric() => {
                numeric_promotion(&left, &right)
            }
            _ => Ty::unknown(),
        }
    }

    fn infer_conditional(&self, node: &GreenNode, range: TextRange, depth: usize) -> Ty {
        let nodes = child_nodes(node, range);
        if nodes.len() < 3 {
            return Ty::unknown();
        }
        let then_ty = self.infer(
            &ExprSite {
                node: nodes[1].0.clone(),
                range: nodes[1].1,
            },
            depth + 1,
        );
        let else_ty = self.infer(
            &ExprSite {
                node: nodes[2].0.clone(),
                range: nodes[2].1,
            },
            depth + 1,
        );
        if then_ty == else_ty {
            then_ty
        } else {
            Ty::unknown()
        }
    }
}

impl Ty {
    fn is_numeric(&self) -> bool {
        matches!(self, Ty::Prim(kind, _) if kind.is_numeric())
    }
}

/// The static ETS assignment relation. `None` means "not proven" (silence).
fn relation(source: &Ty, target: &Ty) -> Option<bool> {
    match (source, target) {
        (Ty::Unknown, _) | (_, Ty::Unknown) => None,
        // Nullability is a separate static-ETS rule (and a separate batch).
        (Ty::Null | Ty::Undefined, _) | (_, Ty::Null | Ty::Undefined) => None,
        (Ty::StringLiteral(source), Ty::StringLiteral(target)) => Some(source == target),
        (Ty::StringLiteral(_), Ty::Prim(Prim::String, _)) => Some(true),
        (Ty::Prim(Prim::String, _), Ty::StringLiteral(_)) => Some(false),
        (Ty::Prim(Prim::String, _), Ty::Prim(Prim::String, _)) => Some(true),
        (Ty::StringLiteral(_), Ty::Prim(_, _)) => Some(false),
        (Ty::Prim(Prim::Boolean, _), Ty::Prim(Prim::Boolean, _)) => Some(true),
        (Ty::Prim(_, _), Ty::Prim(Prim::Boolean, _)) => Some(false),
        (Ty::Prim(Prim::Boolean, _), Ty::Prim(_, _)) => Some(false),
        (Ty::Prim(source_kind, constant), Ty::Prim(target_kind, _)) => {
            Some(primitive_assignable(*source_kind, *constant, *target_kind))
        }
        (Ty::Prim(_, _), Ty::StringLiteral(_)) => Some(false),
    }
}

fn primitive_assignable(source: Prim, constant: Option<Const>, target: Prim) -> bool {
    if source == target {
        return true;
    }
    if target == Prim::String || source == Prim::String || target == Prim::Boolean {
        return false;
    }
    if let Some(constant) = constant {
        return constant_fits(constant, target);
    }
    match (source, target) {
        // Widening order: byte -> short -> int -> long -> float -> double.
        (Prim::Byte, Prim::Short | Prim::Int | Prim::Long | Prim::Float | Prim::Double) => true,
        (Prim::Short, Prim::Int | Prim::Long | Prim::Float | Prim::Double) => true,
        (Prim::Char, Prim::Int | Prim::Long | Prim::Float | Prim::Double) => true,
        (Prim::Int, Prim::Long | Prim::Float | Prim::Double) => true,
        (Prim::Long, Prim::Float | Prim::Double) => true,
        (Prim::Float, Prim::Double) => true,
        // `byte` is the one non-constant widening into `char`.
        (Prim::Byte, Prim::Char) => true,
        _ => false,
    }
}

/// The constant integral/character value, if the type carries one.
/// Arithmetic uses this form: a floating constant is not an integral operand.
fn integral_constant(ty: &Ty) -> Option<i128> {
    match ty {
        Ty::Prim(_, Some(Const::Int(value))) => Some(*value),
        Ty::Prim(_, Some(Const::Char(value))) => Some(i128::from(*value)),
        _ => None,
    }
}

/// A constant that can be converted to an integral/character target, including
/// an exactly integral floating constant.
fn exact_integral_constant(ty: &Ty) -> Option<i128> {
    integral_constant(ty).or_else(|| match ty {
        Ty::Prim(_, Some(Const::Float(value))) if value.fract() == 0.0 => Some(*value as i128),
        _ => None,
    })
}

/// The type a `const` declaration hands to its uses. Static ETS converts a
/// constant initializer to the annotation's type and keeps the constant; a
/// string annotation keeps the string-literal type. An f-suffixed literal has
/// already been rounded to `f32` by [`numeric_type`]; this function is the
/// separate annotated-constant path. Only a proven conversion is preserved,
/// otherwise the annotation (or its absence) speaks and the declaration fails
/// closed.
fn declared_constant(annotation: &Ty, source: &Ty) -> Option<Ty> {
    if relation(source, annotation) != Some(true) {
        return None;
    }
    match annotation {
        Ty::Prim(kind @ (Prim::Byte | Prim::Short | Prim::Int | Prim::Long), _) => {
            let value = exact_integral_constant(source)?;
            // The range check compares against `long::MAX` rounded
            // to `double` (2^63), so that boundary is accepted. Its conversion
            // is a plain static cast; clamping keeps this model in range and
            // fail-closed for narrower targets.
            let value = if *kind == Prim::Long {
                value.clamp(i128::from(i64::MIN), i128::from(i64::MAX))
            } else {
                value
            };
            Some(Ty::Prim(*kind, Some(Const::Int(value))))
        }
        Ty::Prim(Prim::Char, _) => {
            let value = exact_integral_constant(source)?;
            if !(0..=65535).contains(&value) {
                return None;
            }
            Some(Ty::Prim(Prim::Char, Some(Const::Char(value as u32))))
        }
        Ty::Prim(Prim::Float, _) => {
            // The annotation conversion performs a plain f32 cast; NaN and
            // infinities survive it.
            let value = constant_float(source)? as f32;
            Some(Ty::Prim(Prim::Float, Some(Const::Float(f64::from(value)))))
        }
        Ty::Prim(Prim::Double, _) => Some(Ty::Prim(
            Prim::Double,
            Some(Const::Float(constant_float(source)?)),
        )),
        Ty::Prim(Prim::Boolean, _) => match source {
            Ty::Prim(Prim::Boolean, Some(Const::Bool(value))) => {
                Some(Ty::Prim(Prim::Boolean, Some(Const::Bool(*value))))
            }
            _ => None,
        },
        Ty::Prim(Prim::String, _) => match source {
            Ty::StringLiteral(value) => Some(Ty::StringLiteral(value.clone())),
            _ => None,
        },
        Ty::StringLiteral(expected) => match source {
            Ty::StringLiteral(actual) if expected == actual => Some(source.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn constant_fits(constant: Const, target: Prim) -> bool {
    match (constant, target) {
        (Const::Int(value), Prim::Byte) => (-128..=127).contains(&value),
        (Const::Int(value), Prim::Short) => (-32768..=32767).contains(&value),
        (Const::Int(value), Prim::Int) => {
            i128::from(i32::MIN) <= value && value <= i128::from(i32::MAX)
        }
        (Const::Int(value), Prim::Long) => {
            i128::from(i64::MIN) <= value && value <= i128::from(i64::MAX)
        }
        (Const::Int(value), Prim::Char) => (0..=65535).contains(&value),
        (Const::Int(value), Prim::Float) => {
            let value = value as f32;
            value.is_finite()
        }
        (Const::Int(_), Prim::Double) => true,
        (Const::Char(value), Prim::Char) => value <= 65535,
        (Const::Char(value), Prim::Byte) => value <= 127,
        (Const::Char(value), Prim::Short) => value <= 32767,
        (Const::Char(_), Prim::Int | Prim::Long | Prim::Float | Prim::Double) => true,
        (Const::Float(value), Prim::Byte) => exact_integer(value, -128.0, 127.0),
        (Const::Float(value), Prim::Short) => exact_integer(value, -32768.0, 32767.0),
        (Const::Float(value), Prim::Int) => {
            exact_integer(value, f64::from(i32::MIN), f64::from(i32::MAX))
        }
        (Const::Float(value), Prim::Long) => {
            // The range check compares against `long::MAX` converted to `double`,
            // which rounds up to 2^63, so 2^63 itself is accepted.
            value.fract() == 0.0
                && (-9_223_372_036_854_775_808.0..=9_223_372_036_854_775_808.0).contains(&value)
        }
        (Const::Float(value), Prim::Char) => exact_integer(value, 0.0, 65535.0),
        (Const::Float(value), Prim::Float) => !value.is_finite() || value.abs() <= f32::MAX as f64,
        (Const::Float(_), Prim::Double) => true,
        (Const::Bool(_), Prim::Boolean) => true,
        (Const::Bool(_), _) | (_, Prim::Boolean | Prim::String) => false,
    }
}

fn exact_integer(value: f64, min: f64, max: f64) -> bool {
    value.is_finite() && value.fract() == 0.0 && (min..=max).contains(&value)
}

fn constant_float(ty: &Ty) -> Option<f64> {
    match ty {
        Ty::Prim(_, Some(Const::Int(value))) => Some(*value as f64),
        Ty::Prim(_, Some(Const::Float(value))) => Some(*value),
        Ty::Prim(_, Some(Const::Char(value))) => Some(f64::from(*value)),
        _ => None,
    }
}

fn numeric_promotion(left: &Ty, right: &Ty) -> Ty {
    let rank = |ty: &Ty| match ty {
        Ty::Prim(Prim::Byte, _) => 1,
        Ty::Prim(Prim::Short, _) => 2,
        Ty::Prim(Prim::Char, _) => 3,
        Ty::Prim(Prim::Int, _) => 4,
        Ty::Prim(Prim::Long, _) => 5,
        Ty::Prim(Prim::Float, _) => 6,
        Ty::Prim(Prim::Double, _) => 7,
        _ => 0,
    };
    let kind = match rank(left).max(rank(right)) {
        0..=4 => Prim::Int,
        5 => Prim::Long,
        6 => Prim::Float,
        _ => Prim::Double,
    };
    Ty::primitive(kind)
}

/// One source token with its kind, spelling and absolute range.
struct TokenSite {
    kind: TokenKind,
    text: String,
    range: TextRange,
}

/// A declaration extracted from a `VariableDeclarator`/`FieldDeclaration`.
struct DeclarationSite {
    name_range: TextRange,
    annotation: Option<ExprSite>,
    initializer: Option<ExprSite>,
}

/// A field's static facts.
struct FieldSite {
    name: String,
    info: FieldInfo,
    ty: Option<Ty>,
}

fn token_kind(token: &GreenToken) -> TokenKind {
    match token.kind() {
        SyntaxKind::Token(kind) => kind,
        _ => TokenKind::Unknown,
    }
}

fn child_nodes(node: &GreenNode, range: TextRange) -> Vec<(GreenNode, TextRange)> {
    children_with_ranges(node, range.start())
        .into_iter()
        .filter_map(|(child, child_range)| match child {
            GreenElement::Node(node) => Some((node, child_range)),
            GreenElement::Token(_) => None,
        })
        .collect()
}

fn token_sites(node: &GreenNode, range: TextRange) -> Vec<TokenSite> {
    children_with_ranges(node, range.start())
        .into_iter()
        .filter_map(|(child, child_range)| match child {
            GreenElement::Token(token) if !token.kind().is_trivia() => Some(TokenSite {
                kind: token_kind(token),
                text: token.text().to_string(),
                range: child_range,
            }),
            GreenElement::Token(_) | GreenElement::Node(_) => None,
        })
        .collect()
}

fn first_significant_token(node: &GreenNode, range: TextRange) -> Option<TokenSite> {
    let mut offset = range.start();
    for token in node.tokens() {
        let token_range = TextRange::new(offset, offset + token.text_len());
        offset = token_range.end();
        if !token.kind().is_trivia() {
            return Some(TokenSite {
                kind: token_kind(token),
                text: token.text().to_string(),
                range: token_range,
            });
        }
    }
    None
}

fn member_name_token(node: &GreenNode, range: TextRange) -> Option<TokenSite> {
    token_sites(node, range)
        .into_iter()
        .rev()
        .find(|token| matches!(token.kind, TokenKind::Ident | TokenKind::PrivateIdent))
}

fn declaration_site(node: &GreenNode, range: TextRange) -> Option<DeclarationSite> {
    let name = child_nodes(node, range)
        .into_iter()
        .find(|(child, _)| child.kind() == SyntaxKind::BindingIdentifier)
        .and_then(|(child, range)| first_significant_token(&child, range))?;
    let annotation = child_nodes(node, range)
        .into_iter()
        .find(|(child, _)| child.kind() == SyntaxKind::TypeAnnotation)
        .map(|(node, range)| ExprSite { node, range });
    Some(DeclarationSite {
        name_range: name.range,
        annotation,
        initializer: initializer_after_equals(node, range),
    })
}

fn field_site(node: &GreenNode, range: TextRange) -> Option<FieldSite> {
    let tokens = token_sites(node, range);
    let name = tokens
        .iter()
        .find(|token| token.kind == TokenKind::Ident && !is_member_modifier(&token.text))?;
    let annotation = child_nodes(node, range)
        .into_iter()
        .find(|(child, _)| child.kind() == SyntaxKind::TypeAnnotation)
        .map(|(node, range)| ExprSite { node, range });
    let ty = annotation.as_ref().and_then(annotation_type);
    let readonly = tokens
        .iter()
        .any(|token| token.kind == TokenKind::Ident && token.text == "readonly");
    Some(FieldSite {
        name: name.text.clone(),
        info: FieldInfo {
            ty: ty.clone().unwrap_or(Ty::Unknown),
            initializer: initializer_after_equals(node, range),
            readonly,
        },
        ty,
    })
}

/// The first child node after `token_range` in `node`, if any.
fn next_node_after(node: &GreenNode, range: TextRange, token_range: TextRange) -> Option<ExprSite> {
    let mut after = false;
    for (child, child_range) in children_with_ranges(node, range.start()) {
        if child_range == token_range {
            after = true;
            continue;
        }
        if after && let GreenElement::Node(child) = child {
            return Some(ExprSite {
                node: child,
                range: child_range,
            });
        }
    }
    None
}

fn initializer_after_equals(node: &GreenNode, range: TextRange) -> Option<ExprSite> {
    let mut after_equals = false;
    for (child, child_range) in children_with_ranges(node, range.start()) {
        match child {
            GreenElement::Token(token) if token_kind(token) == TokenKind::Eq => after_equals = true,
            GreenElement::Node(child) if after_equals => {
                return Some(ExprSite {
                    node: child,
                    range: child_range,
                });
            }
            GreenElement::Token(_) | GreenElement::Node(_) => {}
        }
    }
    None
}

fn assignment_sites(node: &GreenNode, range: TextRange) -> Option<(ExprSite, ExprSite)> {
    let tokens = token_sites(node, range);
    if !tokens.iter().any(|token| token.kind == TokenKind::Eq) {
        return None;
    }
    let nodes = child_nodes(node, range);
    let target = nodes.first()?;
    let value = nodes.get(1)?;
    Some((
        ExprSite {
            node: target.0.clone(),
            range: target.1,
        },
        ExprSite {
            node: value.0.clone(),
            range: value.1,
        },
    ))
}

fn binary_operator(node: &GreenNode, range: TextRange) -> Option<String> {
    token_sites(node, range)
        .into_iter()
        .find(|token| {
            matches!(
                token.kind,
                TokenKind::Plus
                    | TokenKind::Minus
                    | TokenKind::Star
                    | TokenKind::Slash
                    | TokenKind::Percent
                    | TokenKind::StarStar
                    | TokenKind::EqEq
                    | TokenKind::BangEq
                    | TokenKind::EqEqEq
                    | TokenKind::BangEqEq
                    | TokenKind::Lt
                    | TokenKind::Gt
                    | TokenKind::LtEq
                    | TokenKind::GtEq
                    | TokenKind::AmpAmp
                    | TokenKind::PipePipe
            )
        })
        .map(|token| token.text)
}

/// The declared name index of a method/constructor head (`name(...)`), skipping
/// an optional `?` and a `<...>` type-parameter list. `None` when the token
/// before the `(` is not a name this reader can identify.
fn method_name_index(tokens: &[TokenSite], paren: usize) -> Option<usize> {
    let mut index = paren.checked_sub(1)?;
    if tokens[index].kind == TokenKind::Question {
        index = index.checked_sub(1)?;
    }
    if tokens[index].kind == TokenKind::Gt {
        let mut depth = 1usize;
        while index > 0 {
            index -= 1;
            match tokens[index].kind {
                TokenKind::Gt => depth += 1,
                TokenKind::GtGt => depth += 2,
                TokenKind::GtGtGt => depth += 3,
                TokenKind::Lt => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        index = index.checked_sub(1)?;
    }
    (tokens[index].kind == TokenKind::Ident).then_some(index)
}

fn class_info(node: &GreenNode, range: TextRange) -> Option<ClassInfo> {
    let tokens = token_sites(node, range);
    let class = tokens
        .iter()
        .position(|token| token.kind == TokenKind::Ident && token.text == "class")?;
    let is_final = tokens[..class]
        .iter()
        .any(|token| token.kind == TokenKind::Ident && token.text == "final");
    let name = tokens.get(class + 1).and_then(|token| {
        (token.kind == TokenKind::Ident
            && !matches!(token.text.as_str(), "extends" | "implements" | "{"))
        .then(|| (token.text.clone(), token.range))
    });
    let header_start = if name.is_some() { class + 2 } else { class + 1 };
    let mut angles = 0usize;
    let mut body_start = None;
    let mut base = None;
    for (index, token) in tokens.iter().enumerate().skip(header_start) {
        match token.text.as_str() {
            "<" => angles += 1,
            ">" => angles = angles.saturating_sub(1),
            ">>" => angles = angles.saturating_sub(2),
            ">>>" => angles = angles.saturating_sub(3),
            "{" if angles == 0 => {
                body_start = Some(token.range);
                break;
            }
            "implements" if angles == 0 => continue,
            "extends" if angles == 0 => {
                let Some(next) = tokens.get(index + 1) else {
                    continue;
                };
                if next.kind == TokenKind::Ident
                    && !matches!(next.text.as_str(), "implements" | "{")
                {
                    let followed_by_dot = tokens
                        .get(index + 2)
                        .is_some_and(|token| token.kind == TokenKind::Dot);
                    if !followed_by_dot {
                        base = Some((next.text.clone(), next.range));
                    }
                }
            }
            _ => {}
        }
    }
    let body_start = body_start?;
    let body_end = tokens
        .iter()
        .rev()
        .find(|token| token.kind == TokenKind::RBrace)
        .map(|token| token.range.end())
        .unwrap_or(range.end());
    Some(ClassInfo {
        body: TextRange::new(body_start.start(), body_end),
        name_range: name.map(|(_, range)| range),
        is_final,
        base,
        fields: HashMap::new(),
    })
}

fn declaration_kind_of(node: &GreenNode, range: TextRange) -> Option<DeclKind> {
    token_sites(node, range)
        .into_iter()
        .find_map(|token| match token.text.as_str() {
            "const" => Some(DeclKind::Const),
            "let" => Some(DeclKind::Let),
            "var" => Some(DeclKind::Var),
            _ => None,
        })
}

fn annotation_type(annotation: &ExprSite) -> Option<Ty> {
    let (node, range) = child_nodes(&annotation.node, annotation.range)
        .into_iter()
        .next()?;
    match node.kind() {
        SyntaxKind::TypeReference => {
            let tokens = token_sites(&node, range);
            if tokens.len() != 1 {
                return Some(Ty::Unknown);
            }
            Some(primitive_named(&tokens[0].text).unwrap_or(Ty::Unknown))
        }
        // The static parser produces a literal type only for a string. A
        // numeric/boolean/character literal in annotation position is not a
        // static-ETS type this batch models, so it fails closed.
        SyntaxKind::LiteralType => Some(match token_sites(&node, range).as_slice() {
            [token] if token.kind == TokenKind::String => {
                Ty::StringLiteral(unquote_string(&token.text).to_string())
            }
            _ => Ty::Unknown,
        }),
        _ => Some(Ty::Unknown),
    }
}

fn primitive_named(name: &str) -> Option<Ty> {
    Some(match name {
        "boolean" => Ty::primitive(Prim::Boolean),
        "byte" => Ty::primitive(Prim::Byte),
        "short" => Ty::primitive(Prim::Short),
        "int" => Ty::primitive(Prim::Int),
        "long" => Ty::primitive(Prim::Long),
        "float" => Ty::primitive(Prim::Float),
        "double" | "number" => Ty::primitive(Prim::Double),
        "char" => Ty::primitive(Prim::Char),
        "string" => Ty::primitive(Prim::String),
        "null" => Ty::Null,
        "undefined" => Ty::Undefined,
        _ => return None,
    })
}

/// The boolean and nullish words are lexed as identifiers but are literal
/// values in expression position.
fn keyword_literal(text: &str) -> Option<Ty> {
    match text {
        "true" => Some(Ty::Prim(Prim::Boolean, Some(Const::Bool(true)))),
        "false" => Some(Ty::Prim(Prim::Boolean, Some(Const::Bool(false)))),
        "null" => Some(Ty::Null),
        "undefined" => Some(Ty::Undefined),
        _ => None,
    }
}

fn literal_expression_type(node: &GreenNode, range: TextRange) -> Ty {
    let tokens = token_sites(node, range);
    literal_tokens_type(&tokens).unwrap_or(Ty::Unknown)
}

fn literal_tokens_type(tokens: &[TokenSite]) -> Option<Ty> {
    match tokens {
        [token] if token.kind == TokenKind::String => {
            Some(Ty::StringLiteral(unquote_string(&token.text).to_string()))
        }
        [token] if token.kind == TokenKind::Number => numeric_type(&token.text, false),
        [token] if token.kind == TokenKind::Char => char_type(&token.text),
        [token] if token.kind == TokenKind::Ident && token.text == "true" => {
            Some(Ty::Prim(Prim::Boolean, Some(Const::Bool(true))))
        }
        [token] if token.kind == TokenKind::Ident && token.text == "false" => {
            Some(Ty::Prim(Prim::Boolean, Some(Const::Bool(false))))
        }
        [token] if token.kind == TokenKind::Ident && token.text == "null" => Some(Ty::Null),
        [token] if token.kind == TokenKind::Ident && token.text == "undefined" => {
            Some(Ty::Undefined)
        }
        [minus, number] if minus.kind == TokenKind::Minus && number.kind == TokenKind::Number => {
            numeric_type(&number.text, true)
        }
        _ => Some(Ty::Unknown),
    }
}

fn char_type(text: &str) -> Option<Ty> {
    let value = text.strip_prefix('c')?;
    let decoded = unquote_string(value);
    let code = decoded.chars().next()? as u32;
    Some(Ty::Prim(Prim::Char, Some(Const::Char(code))))
}

fn numeric_type(text: &str, negative: bool) -> Option<Ty> {
    let text = text.replace('_', "");
    let sign = if negative { -1.0 } else { 1.0 };
    let radix = text.starts_with("0x")
        || text.starts_with("0X")
        || text.starts_with("0o")
        || text.starts_with("0O")
        || text.starts_with("0b")
        || text.starts_with("0B");
    if !radix && text.ends_with('f') {
        // The lexer parses the spelling as a double and immediately narrows
        // the f-suffixed literal to `f32`, so `1.00000001f` is exactly `1.0f`.
        let value = text[..text.len() - 1].parse::<f64>().ok()? * sign;
        let value = f64::from(value as f32);
        return value
            .is_finite()
            .then_some(Ty::Prim(Prim::Float, Some(Const::Float(value))));
    }
    if !radix && (text.contains('.') || text.contains('e') || text.contains('E')) {
        let value = text.parse::<f64>().ok()? * sign;
        return Some(Ty::Prim(Prim::Double, Some(Const::Float(value))));
    }
    let (digits, radix) =
        if let Some(digits) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            (digits, 16)
        } else if let Some(digits) = text.strip_prefix("0o").or_else(|| text.strip_prefix("0O")) {
            (digits, 8)
        } else if let Some(digits) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
            (digits, 2)
        } else {
            (text.as_str(), 10)
        };
    let value = i128::from_str_radix(digits, radix).ok()?;
    let value = if negative { -value } else { value };
    Some(integer_literal_type(value))
}

fn integer_literal_type(value: i128) -> Ty {
    let kind = if i128::from(i32::MIN) <= value && value <= i128::from(i32::MAX) {
        Prim::Int
    } else {
        Prim::Long
    };
    Ty::Prim(kind, Some(Const::Int(value)))
}

fn is_member_modifier(text: &str) -> bool {
    matches!(
        text,
        "public"
            | "private"
            | "protected"
            | "static"
            | "readonly"
            | "abstract"
            | "final"
            | "native"
            | "override"
            | "declare"
            | "accessor"
            | "async"
            | "get"
            | "set"
            | "export"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(value: i128) -> Ty {
        Ty::Prim(Prim::Int, Some(Const::Int(value)))
    }

    fn double(value: f64) -> Ty {
        Ty::Prim(Prim::Double, Some(Const::Float(value)))
    }

    #[test]
    fn numeric_literal_spellings_keep_their_radix() {
        assert_eq!(numeric_type("0xdead", false), Some(int(0xdead)));
        assert_eq!(numeric_type("0b101", false), Some(int(5)));
        assert_eq!(numeric_type("1_000", false), Some(int(1_000)));
        assert_eq!(
            numeric_type("1.25f", false),
            Some(Ty::Prim(Prim::Float, Some(Const::Float(1.25))))
        );
        assert_eq!(
            numeric_type("1.00000001f", false),
            Some(Ty::Prim(Prim::Float, Some(Const::Float(1.0))))
        );
        assert_eq!(
            numeric_type("0.999999999999f", false),
            Some(Ty::Prim(Prim::Float, Some(Const::Float(1.0))))
        );
        assert_eq!(
            numeric_type("1e3", false),
            Some(Ty::Prim(Prim::Double, Some(Const::Float(1_000.0))))
        );
    }

    #[test]
    fn integer_constants_narrow_only_when_they_fit() {
        assert_eq!(relation(&int(1), &Ty::primitive(Prim::Byte)), Some(true));
        assert_eq!(relation(&int(128), &Ty::primitive(Prim::Byte)), Some(false));
        assert_eq!(relation(&int(65), &Ty::primitive(Prim::Char)), Some(true));
        assert_eq!(relation(&int(-1), &Ty::primitive(Prim::Char)), Some(false));
    }

    #[test]
    fn floating_constants_narrow_only_exactly() {
        assert_eq!(
            relation(&double(1.0), &Ty::primitive(Prim::Int)),
            Some(true)
        );
        assert_eq!(
            relation(&double(1.5), &Ty::primitive(Prim::Int)),
            Some(false)
        );
        assert_eq!(
            relation(&double(1.5), &Ty::primitive(Prim::Float)),
            Some(true)
        );
        assert_eq!(
            relation(&double(f64::INFINITY), &Ty::primitive(Prim::Int)),
            Some(false)
        );
    }

    #[test]
    fn declared_constants_convert_and_keep_the_declared_type() {
        assert_eq!(
            declared_constant(&Ty::primitive(Prim::Byte), &int(1)),
            Some(Ty::Prim(Prim::Byte, Some(Const::Int(1))))
        );
        assert_eq!(
            declared_constant(&Ty::primitive(Prim::Int), &double(1.0)),
            Some(Ty::Prim(Prim::Int, Some(Const::Int(1))))
        );
        assert_eq!(
            declared_constant(&Ty::primitive(Prim::Char), &int(65)),
            Some(Ty::Prim(Prim::Char, Some(Const::Char(65))))
        );
        assert_eq!(
            declared_constant(
                &Ty::primitive(Prim::String),
                &Ty::StringLiteral("on".to_string())
            ),
            Some(Ty::StringLiteral("on".to_string()))
        );
    }

    #[test]
    fn double_rounded_long_boundary_is_the_range_boundary() {
        assert_eq!(
            relation(
                &double(9_223_372_036_854_775_808.0),
                &Ty::primitive(Prim::Long)
            ),
            Some(true)
        );
        assert_eq!(
            relation(&double(1e19), &Ty::primitive(Prim::Long)),
            Some(false)
        );
        assert_eq!(
            declared_constant(
                &Ty::primitive(Prim::Long),
                &double(9_223_372_036_854_775_808.0)
            ),
            Some(Ty::Prim(Prim::Long, Some(Const::Int(i128::from(i64::MAX)))))
        );
    }

    #[test]
    fn float_declarations_convert_through_f32() {
        assert_eq!(
            declared_constant(&Ty::primitive(Prim::Float), &double(1.000_000_01)),
            Some(Ty::Prim(Prim::Float, Some(Const::Float(1.0))))
        );
        assert_eq!(
            declared_constant(&Ty::primitive(Prim::Float), &double(0.999_999_999_999)),
            Some(Ty::Prim(Prim::Float, Some(Const::Float(1.0))))
        );
        assert_eq!(
            declared_constant(&Ty::primitive(Prim::Float), &double(f64::INFINITY)),
            Some(Ty::Prim(Prim::Float, Some(Const::Float(f64::INFINITY))))
        );
        let nan = declared_constant(&Ty::primitive(Prim::Float), &double(f64::NAN))
            .expect("a NaN double converts to a NaN float");
        assert!(matches!(
            nan,
            Ty::Prim(Prim::Float, Some(Const::Float(value))) if value.is_nan()
        ));
    }

    #[test]
    fn non_constant_numbers_only_widen() {
        assert_eq!(
            relation(&Ty::primitive(Prim::Byte), &Ty::primitive(Prim::Int)),
            Some(true)
        );
        assert_eq!(
            relation(&Ty::primitive(Prim::Int), &Ty::primitive(Prim::Short)),
            Some(false)
        );
        assert_eq!(
            relation(&Ty::primitive(Prim::Float), &Ty::primitive(Prim::Double)),
            Some(true)
        );
        assert_eq!(
            relation(&Ty::primitive(Prim::Double), &Ty::primitive(Prim::Float)),
            Some(false)
        );
    }

    #[test]
    fn unknown_and_nullish_relations_fail_closed() {
        assert_eq!(relation(&Ty::Unknown, &Ty::primitive(Prim::Int)), None);
        assert_eq!(relation(&Ty::Null, &Ty::primitive(Prim::Int)), None);
        assert_eq!(relation(&Ty::Undefined, &Ty::primitive(Prim::Int)), None);
    }

    #[test]
    fn strings_follow_literal_identity_and_annotation_widening() {
        assert_eq!(
            relation(
                &Ty::StringLiteral("on".to_string()),
                &Ty::StringLiteral("on".to_string())
            ),
            Some(true)
        );
        assert_eq!(
            relation(
                &Ty::StringLiteral("off".to_string()),
                &Ty::StringLiteral("on".to_string())
            ),
            Some(false)
        );
        assert_eq!(
            relation(
                &Ty::StringLiteral("on".to_string()),
                &Ty::primitive(Prim::String)
            ),
            Some(true)
        );
        assert_eq!(
            relation(
                &Ty::primitive(Prim::String),
                &Ty::StringLiteral("on".to_string())
            ),
            Some(false)
        );
    }
}
