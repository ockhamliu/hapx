//! Inferred `any`/`unknown` declarations for `arkts-no-any-unknown`.
//!
//! The textual restriction scan reports explicit type positions. This body
//! pass covers the safe inference half: an unannotated declarator whose
//! initializer resolves, through declarations in the same file, to a literal
//! `any` or `unknown` type. The type core merges both spellings with its
//! unresolved recovery sentinel, so this pass reads the source [`TypeRef`]
//! instead of treating every inferred `Unknown` as a diagnostic.
//!
//! Every lookup is deliberately narrow. A name with more than one declaration,
//! a member or imported call, a constructor, an overload group, and a shape not
//! handled below all fail closed. The report therefore proves the dynamic
//! return or binding from the same file rather than guessing it from `Unknown`.

use crate::analysis::body::{
    BinOp, Body, BodyMap, BodyOwner, Declarator, Expr, ExprId, TypeRef, TypeRefId,
};
use crate::analysis::def_map::Space;
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::syntax::ast::ItemKind;
use crate::text::TextRange;

pub const MESSAGE: &str =
    "Use explicit types instead of \"any\", \"unknown\" (arkts-no-any-unknown)";

const MAX_PROOF_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dynamic {
    Any,
    Unknown,
}

impl Dynamic {
    const fn diagnostic_code(self) -> DiagnosticCode {
        match self {
            Self::Any => DiagnosticCode::RestrictionExplicitAny,
            Self::Unknown => DiagnosticCode::RestrictionUnknownType,
        }
    }
}

struct Rule<'a> {
    map: &'a BodyMap,
}

/// Report unannotated declarators whose same-file inference proves `any` or
/// `unknown`.
pub fn diagnostics(map: &BodyMap) -> Vec<Diagnostic> {
    let rule = Rule { map };
    let mut out = Vec::new();
    for index in 0..map.def_count() {
        rule.walk_def(index, &mut out);
    }
    out
}

impl Rule<'_> {
    fn walk_def(&self, index: usize, out: &mut Vec<Diagnostic>) {
        let Some(def) = self.map.def_at(index) else {
            return;
        };
        if let Some(declarator) = &def.body.declarator {
            self.walk_declarator(index, &def.body, declarator, out);
            if let Some(initializer) = declarator.initializer {
                self.walk_expr(index, initializer, 0, out);
            }
            return;
        }
        for parameter in &def.body.params {
            if let Some(initializer) = parameter.initializer {
                self.walk_expr(index, initializer, 0, out);
            }
        }
        if let Some(root) = def.body.root_expr {
            self.walk_expr(index, root, 0, out);
        }
    }

    fn walk_expr(&self, index: usize, id: ExprId, depth: usize, out: &mut Vec<Diagnostic>) {
        if depth > MAX_PROOF_DEPTH {
            return;
        }
        let Some(body) = self.map.def_at(index).map(|def| &def.body) else {
            return;
        };
        let Some(expr) = body.exprs.get(id.index()) else {
            return;
        };
        let next = depth + 1;
        match expr {
            Expr::Decl { declarators, .. } => {
                for declarator in declarators {
                    self.walk_declarator(index, body, declarator, out);
                    if let Some(initializer) = declarator.initializer {
                        self.walk_expr(index, initializer, next, out);
                    }
                }
            }
            Expr::Array(items) | Expr::Seq(items) | Expr::Template(items) => {
                for item in items {
                    self.walk_expr(index, *item, next, out);
                }
            }
            Expr::Object(members) => {
                for member in members {
                    self.walk_expr(index, member.value, next, out);
                }
            }
            Expr::Member { object, .. } => self.walk_expr(index, *object, next, out),
            Expr::Element {
                object,
                index: item,
                ..
            } => {
                self.walk_expr(index, *object, next, out);
                self.walk_expr(index, *item, next, out);
            }
            Expr::Call { callee, args, .. } => {
                self.walk_expr(index, *callee, next, out);
                for arg in args {
                    self.walk_expr(index, *arg, next, out);
                }
            }
            Expr::New { callee, args, .. } => {
                self.walk_expr(index, *callee, next, out);
                for arg in args {
                    self.walk_expr(index, *arg, next, out);
                }
            }
            Expr::Unary { operand, .. } => self.walk_expr(index, *operand, next, out),
            Expr::Binary { lhs, rhs, .. } => {
                self.walk_expr(index, *lhs, next, out);
                self.walk_expr(index, *rhs, next, out);
            }
            Expr::Cond { cond, then, els } => {
                for child in [*cond, *then, *els] {
                    self.walk_expr(index, child, next, out);
                }
            }
            Expr::Assign { target, value } => {
                self.walk_expr(index, *target, next, out);
                self.walk_expr(index, *value, next, out);
            }
            Expr::Assert { inner, .. } | Expr::Paren(inner) => {
                self.walk_expr(index, *inner, next, out);
            }
            Expr::Arrow(callable) | Expr::Function(callable) => {
                for parameter in &callable.params {
                    if let Some(initializer) = parameter.initializer {
                        self.walk_expr(index, initializer, next, out);
                    }
                }
                if let Some(body) = callable.body {
                    self.walk_expr(index, body, next, out);
                }
            }
            Expr::Block(statements) => {
                for statement in statements {
                    self.walk_expr(index, *statement, next, out);
                }
            }
            Expr::Return(value) | Expr::Throw(value) | Expr::Yield(value) => {
                if let Some(value) = value {
                    self.walk_expr(index, *value, next, out);
                }
            }
            Expr::If { cond, branches } => {
                self.walk_expr(index, *cond, next, out);
                for branch in branches {
                    self.walk_expr(index, *branch, next, out);
                }
            }
            Expr::While { cond, body } | Expr::DoWhile { cond, body } => {
                for child in [*cond, *body].into_iter().flatten() {
                    self.walk_expr(index, child, next, out);
                }
            }
            Expr::For {
                init,
                cond,
                update,
                body,
            } => {
                for child in [*init, *cond, *update, *body].into_iter().flatten() {
                    self.walk_expr(index, child, next, out);
                }
            }
            Expr::ForIn {
                head,
                iterable,
                body,
            } => {
                for child in [*head, *iterable, *body].into_iter().flatten() {
                    self.walk_expr(index, child, next, out);
                }
            }
            Expr::Try {
                block,
                catch_block,
                finally_block,
                ..
            } => {
                for child in [*block, *catch_block, *finally_block].into_iter().flatten() {
                    self.walk_expr(index, child, next, out);
                }
            }
            Expr::Switch {
                discriminant,
                cases,
            } => {
                if let Some(discriminant) = discriminant {
                    self.walk_expr(index, *discriminant, next, out);
                }
                for case in cases {
                    if let Some(expr) = case.expr {
                        self.walk_expr(index, expr, next, out);
                    }
                    for statement in &case.body {
                        self.walk_expr(index, *statement, next, out);
                    }
                }
            }
            Expr::With { cond, body } => {
                for child in [*cond, *body].into_iter().flatten() {
                    self.walk_expr(index, child, next, out);
                }
            }
            Expr::Labeled(body) => {
                if let Some(body) = body {
                    self.walk_expr(index, *body, next, out);
                }
            }
            Expr::TaggedTemplate(tag) | Expr::Spread(tag) => {
                if let Some(tag) = tag {
                    self.walk_expr(index, *tag, next, out);
                }
            }
            Expr::Error
            | Expr::Lit(_)
            | Expr::Name(_)
            | Expr::This
            | Expr::Empty
            | Expr::Component { .. } => {}
        }
    }

    fn walk_declarator(
        &self,
        index: usize,
        body: &Body,
        declarator: &Declarator,
        out: &mut Vec<Diagnostic>,
    ) {
        if declarator.type_ref.is_some() {
            return;
        }
        let Some(initializer) = declarator.initializer else {
            return;
        };
        let Some(dynamic) = self.expression_dynamic(index, body, initializer, 0) else {
            return;
        };
        let Some(def) = self.map.def_at(index) else {
            return;
        };
        let Some(pattern_range) = def.source_map.pat_range(declarator.pattern) else {
            return;
        };
        let Some(value_range) = def.source_map.expr_range(initializer) else {
            return;
        };
        out.push(Diagnostic::new(
            dynamic.diagnostic_code(),
            Severity::Error,
            TextRange::new(pattern_range.start(), value_range.end()),
            MESSAGE,
        ));
    }

    fn expression_dynamic(
        &self,
        index: usize,
        body: &Body,
        id: ExprId,
        depth: usize,
    ) -> Option<Dynamic> {
        if depth > MAX_PROOF_DEPTH {
            return None;
        }
        match body.exprs.get(id.index())? {
            Expr::Paren(inner) => self.expression_dynamic(index, body, *inner, depth + 1),
            Expr::Assert { inner, ty } => match ty {
                Some(ty) => self.type_ref_dynamic(index, *ty),
                None => self.expression_dynamic(index, body, *inner, depth + 1),
            },
            Expr::Assign { value, .. } => self.expression_dynamic(index, body, *value, depth + 1),
            Expr::Binary { op, lhs, rhs } => match op {
                BinOp::Assign => self.expression_dynamic(index, body, *rhs, depth + 1),
                BinOp::And | BinOp::Or | BinOp::Nullish => {
                    let left = self.expression_dynamic(index, body, *lhs, depth + 1);
                    let right = self.expression_dynamic(index, body, *rhs, depth + 1);
                    match (left, right) {
                        (Some(Dynamic::Any), _) | (_, Some(Dynamic::Any)) => Some(Dynamic::Any),
                        (Some(Dynamic::Unknown), _) | (_, Some(Dynamic::Unknown)) => {
                            Some(Dynamic::Unknown)
                        }
                        _ => None,
                    }
                }
                _ => None,
            },
            Expr::Cond { then, els, .. } => {
                let then = self.expression_dynamic(index, body, *then, depth + 1);
                let els = self.expression_dynamic(index, body, *els, depth + 1);
                match (then, els) {
                    (Some(Dynamic::Any), _) | (_, Some(Dynamic::Any)) => Some(Dynamic::Any),
                    (Some(Dynamic::Unknown), _) | (_, Some(Dynamic::Unknown)) => {
                        Some(Dynamic::Unknown)
                    }
                    _ => None,
                }
            }
            Expr::Seq(items) => self.expression_dynamic(index, body, *items.last()?, depth + 1),
            Expr::Name(name) => self.name_dynamic(name, depth + 1),
            Expr::Member {
                object,
                name: Some(member),
                optional: false,
            } => {
                let Expr::Name(object) = body.exprs.get(object.index())? else {
                    return None;
                };
                self.member_type_dynamic(object, member, depth + 1)
            }
            Expr::Call { callee, .. } => self.call_return_dynamic(*callee, body, depth + 1),
            _ => None,
        }
    }

    fn name_dynamic(&self, name: &str, depth: usize) -> Option<Dynamic> {
        if depth > MAX_PROOF_DEPTH {
            return None;
        }
        let ids = self.map.def_map().lookup(Space::Value, name)?;
        if ids.len() != 1 {
            return None;
        }
        let id = ids[0];
        let entry = self.map.tree().get(id)?;
        if !matches!(entry.kind, ItemKind::Const | ItemKind::Let | ItemKind::Var) {
            return None;
        }
        let def_index = self.map.def_index_for(&BodyOwner::Declaration(id))?;
        let def = self.map.def_at(def_index)?;
        let declarator = def.body.declarator.as_ref()?;
        if let Some(ty) = declarator.type_ref {
            return self.type_ref_dynamic(def_index, ty);
        }
        self.expression_dynamic(def_index, &def.body, declarator.initializer?, depth + 1)
    }

    fn member_type_dynamic(&self, object: &str, member: &str, depth: usize) -> Option<Dynamic> {
        if depth > MAX_PROOF_DEPTH {
            return None;
        }
        let ids = self.map.def_map().lookup(Space::Value, object)?;
        if ids.len() != 1 {
            return None;
        }
        let entry = self.map.tree().get(ids[0])?;
        if !matches!(entry.kind, ItemKind::Const | ItemKind::Let | ItemKind::Var) {
            return None;
        }
        let def_index = self.map.def_index_for(&BodyOwner::Declaration(ids[0]))?;
        let def = self.map.def_at(def_index)?;
        let ty = def.body.declarator.as_ref()?.type_ref?;
        let TypeRef::Name(type_name) = def.body.type_refs.get(ty.index())? else {
            return None;
        };
        let member = self.map.type_member_ref(type_name, member)?;
        self.type_ref_dynamic(self.map.def_index_for(&BodyOwner::Module)?, member.type_ref)
    }

    fn call_return_dynamic(&self, callee: ExprId, body: &Body, depth: usize) -> Option<Dynamic> {
        if depth > MAX_PROOF_DEPTH {
            return None;
        }
        let Expr::Name(name) = body.exprs.get(callee.index())? else {
            return None;
        };
        let ids = self.map.def_map().lookup(Space::Value, name)?;
        if ids.len() != 1 {
            return None;
        }
        let entry = self.map.tree().get(ids[0])?;
        if entry.kind != ItemKind::Function {
            return None;
        }
        let def_index = self.map.def_index_for(&BodyOwner::Declaration(ids[0]))?;
        let def = self.map.def_at(def_index)?;
        self.type_ref_dynamic(def_index, def.body.ret?)
    }

    fn type_ref_dynamic(&self, owner: usize, id: TypeRefId) -> Option<Dynamic> {
        let ty = self.map.def_at(owner)?.body.type_refs.get(id.index())?;
        match ty {
            TypeRef::Name(name) if name.as_ref() == "any" => Some(Dynamic::Any),
            TypeRef::Name(name) if name.as_ref() == "unknown" => Some(Dynamic::Unknown),
            TypeRef::Union(members) => {
                let kinds = members
                    .iter()
                    .map(|member| self.type_ref_dynamic(owner, *member))
                    .collect::<Option<Vec<_>>>()?;
                if kinds.contains(&Dynamic::Any) {
                    Some(Dynamic::Any)
                } else if kinds.contains(&Dynamic::Unknown) {
                    Some(Dynamic::Unknown)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::body::BodyMap;

    fn diagnostics_for(source: &str) -> Vec<Diagnostic> {
        let parsed = crate::syntax::parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        diagnostics(&BodyMap::lower(&parsed))
    }

    #[test]
    fn a_local_any_return_and_binding_infer_any() {
        let source = "\
function dynamic(): any { return 1; }
const direct = dynamic();
const indirect = direct;
";
        let diagnostics = diagnostics_for(source);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code == DiagnosticCode::RestrictionExplicitAny)
        );
    }

    #[test]
    fn a_local_unknown_return_and_member_infer_unknown() {
        let source = "\
function dynamic(): unknown { return 1; }
const direct = dynamic();
interface Holder { value: unknown; }
const holder: Holder = { value: 1 };
const member = holder.value;
";
        let diagnostics = diagnostics_for(source);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code == DiagnosticCode::RestrictionUnknownType)
        );
    }

    #[test]
    fn annotations_concrete_returns_and_unresolved_imports_stay_silent() {
        let source = "\
function concrete(): number { return 1; }
const annotated: any = concrete();
const concreteValue = concrete();
const unresolved = imported();
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn a_concrete_assertion_replaces_the_inner_dynamic_type() {
        let source = "\
function anyValue(): any { return 1; }
function unknownValue(): unknown { return 1; }
const anyAsNumber = anyValue() as number;
const unknownAsNumber = unknownValue() as number;
";
        assert!(diagnostics_for(source).is_empty());
    }

    #[test]
    fn assertions_to_any_and_unknown_report_their_target() {
        let source = "\
function anyValue(): any { return 1; }
function unknownValue(): unknown { return 1; }
const anyAsAny = anyValue() as any;
const unknownAsUnknown = unknownValue() as unknown;
";
        let diagnostics = diagnostics_for(source);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, DiagnosticCode::RestrictionExplicitAny);
        assert_eq!(diagnostics[1].code, DiagnosticCode::RestrictionUnknownType);
    }

    #[test]
    fn overloaded_and_ambiguous_names_fail_closed() {
        let source = "\
function overloaded(): any;
function overloaded(): number;
function overloaded(): number { return 1; }
const inferred = overloaded();
";
        assert!(diagnostics_for(source).is_empty());
    }
}
