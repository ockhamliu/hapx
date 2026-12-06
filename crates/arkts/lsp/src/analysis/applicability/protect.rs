//! Protection facts from a **real use position**.
//!
//! The applicability kernel ([`crate::analysis::sdk_surface::applicability`])
//! only states which guard forms the pinned vendor checker understands; it does
//! not read source. This module is the producer of the `ProtectionFacts` a
//! consumer passes in: it walks the lowered HIR from the body root to the use
//! and records the reach of each recognised `if` guard, plus
//! `@SuppressWarnings` on an enclosing declaration.
//!
//! # Recognised forms
//!
//! Matching the kernel's contract exactly:
//!
//! * a version comparison (`>`, `>=`, `==`, `===`) between a device-info
//!   version field (`*.sdkApiVersion`, `*.apiVersion`) and a numeric literal,
//!   in the **then** branch of an `if`;
//! * a `canIUse("<syscap>")` condition in the **then** branch;
//! * `@SuppressWarnings` carrying `COMPATIBILITY` or `SYSCAP` on an enclosing
//!   declaration (the annotation exists from API 23).
//!
//! Everything else is recorded in [`ProtectionFacts::unrecognized`], never
//! treated as proof: a guard in the `else` branch is [`GuardReach::Unguarded`],
//! a disjunction, a negation, a `<`/`<=` comparison and a version comparison
//! outside the use's then branch are explicit limitations. An early-return
//! guard (`if (… < 12) return; use();`) is also unrecognised: the kernel's
//! contract is the true-branch form, and modelling more here would make the
//! consumer disagree with the owning rule.

use crate::analysis::body::{BinOp, Body, BodyMap, DefWithBody, Expr, ExprId, Lit};
use crate::analysis::sdk_surface::{
    ApiVersion, CapabilityGuard, GuardReach, ProtectionFacts, ProtectionKind, Suppression,
    VersionGuard,
};
use crate::syntax::ParseOutput;
use crate::syntax::ast::{Item, ItemKind};
use crate::text::TextRange;

/// `@SuppressWarnings`' own start version (API 23).
fn suppression_since() -> ApiVersion {
    ApiVersion {
        major: 23,
        minor: 0,
        patch: 0,
    }
}

/// The protection facts proved at `offset` in `parsed`.
///
/// Pure over the parse, its lowered bodies and the text: no provider read and
/// no second parse.
pub fn protection_facts_at(
    parsed: &ParseOutput,
    body_map: &BodyMap,
    text: &str,
    offset: u32,
) -> ProtectionFacts {
    let mut facts = ProtectionFacts::default();
    let Some(def) = enclosing_def(body_map, offset) else {
        return facts;
    };
    let Some(root) = def.body.root_expr else {
        return collect_suppressions(parsed, text, offset, facts);
    };
    let mut path = Vec::new();
    if find_path(&def.body, def, root, offset, &mut path) {
        let ancestor_conditions: Vec<TextRange> = path
            .iter()
            .filter_map(|(id, _)| match &def.body.exprs[id.index()] {
                Expr::If { cond, .. } => def.source_map.expr_range(*cond),
                _ => None,
            })
            .collect();
        for (id, branch) in &path {
            let Expr::If { cond, .. } = &def.body.exprs[id.index()] else {
                continue;
            };
            match branch {
                Branch::Then => {
                    classify_condition(&def.body, *cond, GuardReach::Guarded, &mut facts)
                }
                Branch::Else => {
                    classify_condition(&def.body, *cond, GuardReach::Unguarded, &mut facts)
                }
                Branch::Condition | Branch::Other => {}
            }
        }
        // A guard the walk did not descend is not proof for this use: an early
        // return, a ternary, or a guard in a previous/other branch. Record the
        // limitation once instead of silently treating the use as unguarded.
        let mut outside = false;
        for (index, expression) in def.body.exprs.iter().enumerate() {
            if matches!(expression, Expr::Error | Expr::Empty) {
                continue;
            }
            let id = ExprId::from_index(index);
            if path.iter().any(|(ancestor, _)| *ancestor == id) {
                continue;
            }
            let Some(range) = def.source_map.expr_range(id) else {
                continue;
            };
            if ancestor_conditions
                .iter()
                .any(|condition| condition.contains_range(range))
            {
                continue;
            }
            if mentions_guard(&def.body, id) {
                outside = true;
                break;
            }
        }
        if outside {
            facts.unrecognized.push(
                "a guard expression outside the use's dominating path is not proof".to_owned(),
            );
        }
    }
    collect_suppressions(parsed, text, offset, facts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Branch {
    Then,
    Else,
    Condition,
    Other,
}

fn enclosing_def<'m>(body_map: &'m BodyMap, offset: u32) -> Option<&'m DefWithBody> {
    let point = TextRange::empty(offset.into());
    let mut best: Option<&'m DefWithBody> = None;
    for candidate in body_map.defs().iter().chain(body_map.module_def()) {
        if !candidate.span.contains_range(point) {
            continue;
        }
        let size = u32::from(candidate.span.end()) - u32::from(candidate.span.start());
        match best {
            Some(current)
                if size >= u32::from(current.span.end()) - u32::from(current.span.start()) => {}
            _ => best = Some(candidate),
        }
    }
    best
}

fn contains(def: &DefWithBody, id: ExprId, offset: u32) -> bool {
    def.source_map
        .expr_range(id)
        .is_some_and(|range| range.contains_range(TextRange::empty(offset.into())))
}

/// Whether `id`'s own span contains `offset` **and** it is the innermost
/// expression; the caller descends by the branch that contains the use.
fn find_path(
    body: &Body,
    def: &DefWithBody,
    id: ExprId,
    offset: u32,
    path: &mut Vec<(ExprId, Branch)>,
) -> bool {
    if !contains(def, id, offset) {
        return false;
    }
    let expr = &body.exprs[id.index()];
    match expr {
        Expr::If { cond, branches } => {
            if contains(def, *cond, offset) {
                path.push((id, Branch::Condition));
                if !find_path(body, def, *cond, offset, path) {
                    path.pop();
                }
            } else {
                for (index, branch) in branches.iter().enumerate() {
                    if !contains(def, *branch, offset) {
                        continue;
                    }
                    let kind = if index == 0 {
                        Branch::Then
                    } else {
                        Branch::Else
                    };
                    path.push((id, kind));
                    let found = find_path(body, def, *branch, offset, path);
                    if !found {
                        path.pop();
                    }
                    if found {
                        break;
                    }
                }
            }
        }
        _ => {
            for child in child_ids(expr) {
                if !contains(def, child, offset) {
                    continue;
                }
                path.push((id, Branch::Other));
                let found = find_path(body, def, child, offset, path);
                if !found {
                    path.pop();
                } else {
                    break;
                }
            }
        }
    }
    // The expression itself contains the use and no child does: it is the use.
    // Descending into a child that contains it pushed that child's own frame.
    true
}

fn child_ids(expr: &Expr) -> Vec<ExprId> {
    crate::analysis::body::child_exprs(expr)
}

/// Classify one `if` condition into guard facts (or an explicit limitation).
fn classify_condition(body: &Body, cond: ExprId, reach: GuardReach, facts: &mut ProtectionFacts) {
    match &body.exprs[cond.index()] {
        Expr::Binary { op, lhs, rhs } => match op {
            BinOp::And => {
                classify_condition(body, *lhs, reach, facts);
                classify_condition(body, *rhs, reach, facts);
            }
            BinOp::Or => {
                if mentions_guard(body, *lhs) || mentions_guard(body, *rhs) {
                    facts
                        .unrecognized
                        .push("a disjunctive guard is not a proven dominance".to_owned());
                }
            }
            BinOp::Gt | BinOp::GtEq | BinOp::Eq | BinOp::StrictEq => {
                if let Some(level) = version_comparison(body, *lhs, *rhs) {
                    facts.version_guards.push(VersionGuard { level, reach });
                } else if mentions_guard(body, *lhs) || mentions_guard(body, *rhs) {
                    facts.unrecognized.push(
                        "a version comparison here is not a literal device-info version test"
                            .to_owned(),
                    );
                }
            }
            BinOp::Lt | BinOp::LtEq => {
                if mentions_guard(body, *lhs) || mentions_guard(body, *rhs) {
                    facts.unrecognized.push(
                        "a `<`/`<=` version test is not the recognised true-branch form".to_owned(),
                    );
                }
            }
            _ => {
                if mentions_guard(body, *lhs) || mentions_guard(body, *rhs) {
                    facts
                        .unrecognized
                        .push("an unrecognised version comparison".to_owned());
                }
            }
        },
        Expr::Unary { operand, .. } => {
            if mentions_guard(body, *operand) {
                facts
                    .unrecognized
                    .push("a negated guard is not the recognised true-branch form".to_owned());
            }
        }
        Expr::Call { callee, args, .. } => {
            if let Expr::Name(name) = &body.exprs[callee.index()]
                && name.as_ref() == "canIUse"
                && let Some(Expr::Lit(Lit::Str(capability))) =
                    args.first().map(|arg| &body.exprs[arg.index()])
            {
                facts.capability_guards.push(CapabilityGuard {
                    capability: capability.to_string(),
                    reach,
                });
                return;
            }
            if mentions_guard(body, cond) {
                facts
                    .unrecognized
                    .push("an unrecognised guard call".to_owned());
            }
        }
        _ => {
            if mentions_guard(body, cond) {
                facts
                    .unrecognized
                    .push("an unrecognised guard expression".to_owned());
            }
        }
    }
}

fn version_comparison(body: &Body, lhs: ExprId, rhs: ExprId) -> Option<ApiVersion> {
    // `deviceInfo.sdkApiVersion >= 12`, or the literal on the left with the
    // operator reversed (`12 <= deviceInfo.sdkApiVersion`, which is not one of
    // the recognised operators; only the two literal-right forms are accepted).
    let lhs_expr = &body.exprs[lhs.index()];
    let rhs_expr = &body.exprs[rhs.index()];
    let level = match (lhs_expr, rhs_expr) {
        (field, Expr::Lit(Lit::Number(level))) if is_version_field(field) => *level,
        _ => return None,
    };
    if !(0.0..=(u32::MAX as f64)).contains(&level) || level.fract() != 0.0 {
        return None;
    }
    Some(ApiVersion {
        major: level as u32,
        minor: 0,
        patch: 0,
    })
}

fn is_version_field(expr: &Expr) -> bool {
    match expr {
        Expr::Member {
            name: Some(name), ..
        } => name.as_ref() == "sdkApiVersion" || name.as_ref() == "apiVersion",
        _ => false,
    }
}

/// Whether one expression mentions a guard shape this module understands, so
/// an unrecognised surrounding form can say what it refused.
fn mentions_guard(body: &Body, id: ExprId) -> bool {
    match &body.exprs[id.index()] {
        Expr::Member {
            name: Some(name), ..
        } => name.as_ref() == "sdkApiVersion" || name.as_ref() == "apiVersion",
        Expr::Call { callee, .. } => {
            matches!(&body.exprs[callee.index()], Expr::Name(name) if name.as_ref() == "canIUse")
                || mentions_guard(body, *callee)
        }
        Expr::Binary { lhs, rhs, .. } => mentions_guard(body, *lhs) || mentions_guard(body, *rhs),
        Expr::Unary { operand, .. } => mentions_guard(body, *operand),
        _ => false,
    }
}

fn collect_suppressions(
    parsed: &ParseOutput,
    text: &str,
    offset: u32,
    mut facts: ProtectionFacts,
) -> ProtectionFacts {
    let point = TextRange::empty(offset.into());
    for item in &parsed.module.items {
        collect_item_suppressions(item, text, point, &mut facts);
    }
    facts
}

fn collect_item_suppressions(
    item: &Item,
    text: &str,
    point: TextRange,
    facts: &mut ProtectionFacts,
) {
    if !item.range.contains_range(point) {
        return;
    }
    for decorator in &item.decorators {
        if decorator.name != "SuppressWarnings" {
            continue;
        }
        let source = slice(text, decorator.range);
        // Exact argument tokens: `COMPATIBILITY_EXTRA` is not
        // `COMPATIBILITY`, and a member spelling such as
        // `SuppressWarningsType.SYSCAP` is the vendor's enum form.
        for argument in suppress_warnings_arguments(source) {
            match argument {
                "COMPATIBILITY" => facts.suppressions.push(Suppression {
                    kind: ProtectionKind::CompatibilitySuppression,
                    available_since: suppression_since(),
                    reach: GuardReach::Guarded,
                }),
                "SYSCAP" => facts.suppressions.push(Suppression {
                    kind: ProtectionKind::SysCapSuppression,
                    available_since: suppression_since(),
                    reach: GuardReach::Guarded,
                }),
                "" => {}
                other => facts.unrecognized.push(format!(
                    "an @SuppressWarnings kind outside COMPATIBILITY/SYSCAP: `{other}`"
                )),
            }
        }
    }
    // Only declaration containers can own a decorator; walking every item keeps
    // the enclosing chain (file/class/function) in scope.
    if matches!(
        item.kind,
        ItemKind::Class
            | ItemKind::Struct
            | ItemKind::Function
            | ItemKind::Namespace
            | ItemKind::Interface
    ) {
        for member in &item.members {
            collect_item_suppressions(member, text, point, facts);
        }
    }
}

/// The exact argument spellings of `@SuppressWarnings(...)`.
///
/// Matching is by whole token, not substring: a `COMPATIBILITY_EXTRA` value
/// must not suppress the compatibility rule. The vendor enum form
/// (`SuppressWarningsType.COMPATIBILITY`) keeps its last segment.
fn suppress_warnings_arguments(source: &str) -> Vec<&str> {
    let Some((_, rest)) = source.split_once('(') else {
        return Vec::new();
    };
    let body = rest.rsplit_once(')').map_or(rest, |(body, _)| body);
    body.split(',')
        .map(|argument| {
            let argument = argument.trim().trim_matches('"').trim_matches('\'');
            argument.rsplit_once('.').map_or(argument, |(_, tail)| tail)
        })
        .collect()
}

fn slice(text: &str, range: TextRange) -> &str {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    text.get(start..end).unwrap_or_default()
}
