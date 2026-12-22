//! ArkUI semantic HIR (ra-architecture §3.5, gap plan task package N7 first
//! slice): `EtsComponentExpression` lowering into first-class component,
//! attribute and UI-body nodes plus declaration-level decorator metadata.
//!
//! Scope of this slice:
//!
//! * **Components** — every `SyntaxKind::EtsComponentExpression` in the file
//!   becomes a [`ComponentCall`]: the component name and its token range,
//!   the whole component-expression range, the call-head range, the ordered
//!   component arguments, the ordered attribute chain written before,
//!   after, or on both sides of the trailing block, and the optional
//!   [`UiBody`]. A component without a trailing block never reaches this
//!   node in the CST, so plain calls are not classified as components.
//! * **Attributes** — the before-block chain is decomposed out of the
//!   nested `MemberExpression`/`CallExpression` head with a running cursor;
//!   the after-block chain is read from the raw tokens the parser leaves
//!   inside the component node. Both keep exact byte ranges and source
//!   order, and each attribute records the receiver expression it applies
//!   to.
//! * **UI body** — the trailing block's direct children in source order:
//!   nested components (structured recursively) and ordinary statements or
//!   expressions ([`UiChild`]).
//! * **Metadata** — `@Component`/`@Entry`/`@Reusable`/`@ComponentV2`-style
//!   declaration decorators and `@State`/`@Prop`/`@Builder`-style member
//!   decorators of every `struct`/`class` (namespace contents included) in
//!   source order. Decorator names, arguments (exact text plus range), and
//!   ranges are preserved verbatim; unknown decorators are never dropped.
//!
//! Everything here is pure POD data derived from one parse: no `lsp_types`,
//! no `AnalysisSnapshot` state, no file or SDK IO. The source string is
//! reconstructed from the lossless green tree, so byte ranges index the
//! parse input directly. Ranges are byte offsets; UTF-16 conversion stays in
//! the `text` layer.
//!
//! Gating: lowering only classifies calls and collects metadata when the
//! parse config is ArkTS *and* carries [`SyntaxFeature::ArkUiDsl`]. A
//! TypeScript/JavaScript config, or an ArkTS config with the feature
//! disabled, yields an empty HIR even when the CST happens to contain
//! component nodes.
//!
//! This slice deliberately does not change [`crate::analysis::body`]'s
//! `Expr::Component` lowering or any inference behavior: it is an
//! independent pass over the CST consumed through the query API below.

use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::FileId;
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::kind::SyntaxKind;
use crate::syntax::lexer::TokenKind;
use crate::syntax::tree::{self, child_nodes, children_with_ranges, first_significant_token};
use crate::syntax::typed_ast::declarations::{ClassDecl, NodeRef, StructDecl};
use crate::syntax::{LanguageMode, ParseConfig, ParseOutput, SyntaxFeature};
use crate::text::{TextPosition, TextRange};
use std::collections::HashSet;

/// The struct decorators that make a struct a **custom component instance**.
///
/// `@Component`, `@ComponentV2` and `@CustomDialog` all compile to an instance
/// of the SDK's [`COMPONENT_INSTANCE_BASE`], so `this` inside any of them
/// carries the component context methods. This is the one source of that fact:
/// the ArkUI diagnostic stage's `mainStructMissingDecorators` rule (7003) reads
/// this list instead of keeping its own copy.
pub(crate) const COMPONENT_STRUCT_DECORATORS: &[&str] =
    &["Component", "ComponentV2", "CustomDialog"];

/// The SDK class a custom component instance inherits, and therefore the base
/// a `this` receiver resolves context methods on.
///
/// It is `BaseCustomComponent`, not `CustomComponent`: the SDK moved
/// `getUIContext` (and `build`) from `CustomComponent` to
/// `BaseCustomComponent` (`component/common.d.ts`, at least since API 18), and
/// `CustomComponent` now only extends it. Resolving the base covers every
/// decorator in [`COMPONENT_STRUCT_DECORATORS`], including `@CustomDialog`
/// structs, which share the instance base but not the lifecycle surface.
pub(crate) const COMPONENT_INSTANCE_BASE: &str = "BaseCustomComponent";

/// Whether `items` contain a struct decorated as a custom component (see
/// [`COMPONENT_STRUCT_DECORATORS`]), or whether the struct named by
/// `name_range` is one when the caller already knows the struct.
///
/// The file-level call passes `None` to ask whether **any** struct in the file
/// is a component instance, which is what decides whether the SDK's component
/// base joins the bootstrap plan; the per-symbol call passes the struct's name
/// range. The walk descends into members so nested struct declarations count.
pub(crate) fn has_component_instance(
    items: &[crate::syntax::Item],
    name_range: Option<TextRange>,
) -> bool {
    items.iter().any(|item| {
        (item.kind == crate::syntax::ItemKind::Struct
            && name_range.is_none_or(|range| item.name_range == Some(range))
            && item
                .decorators
                .iter()
                .any(|decorator| COMPONENT_STRUCT_DECORATORS.contains(&decorator.name.as_str())))
            || has_component_instance(&item.members, name_range)
    })
}

/// One argument of a component call, attribute call, or decorator: the exact
/// source span and text, plus whether it was written as `...expr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Argument {
    pub range: TextRange,
    pub text: String,
    pub spread: bool,
}

/// One attribute call written on a component, e.g. `.width(12)`. The chain
/// is preserved in source order across the trailing block; `before_body`
/// records which side of the block the attribute was written on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeCall {
    pub name: String,
    pub name_range: TextRange,
    /// The `.name` or `.name(args)` span.
    pub range: TextRange,
    /// The expression the attribute applies to: the object of the member
    /// access, or the component expression written before this attribute.
    pub receiver_range: TextRange,
    pub args: Vec<Argument>,
    pub before_body: bool,
}

/// A trailing UI body: the `{ ... }` block after a component call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiBody {
    /// The block span, braces included.
    pub range: TextRange,
    /// Direct children in source order.
    pub children: Vec<UiChild>,
}

/// What a direct UI-body child is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiChildKind {
    /// A nested component with its own trailing block.
    Component,
    /// A statement such as `if`, `for`, `ForEach`, or a block.
    Statement,
    /// An ordinary expression, including calls without a trailing block.
    Expression,
    /// A recovery node that is neither (stray tokens, `ERROR`).
    Other,
}

/// One direct child of a [`UiBody`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiChild {
    pub kind: UiChildKind,
    pub range: TextRange,
    /// Exact source text of the child.
    pub text: String,
    /// The structured nested component, when this child is one.
    pub component: Option<Box<ComponentCall>>,
}

/// One lowered `EtsComponentExpression`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentCall {
    /// The component callee spelled in source (`Column`).
    pub name: String,
    /// The callee token span.
    pub name_range: TextRange,
    /// The whole component expression: call head, trailing block, and every
    /// attribute chain written around it.
    pub range: TextRange,
    /// The call head only (`Column({ space: 8 }).width(12)`), without the
    /// trailing block or the after-block attributes.
    pub head_range: TextRange,
    /// Component arguments in source order.
    pub args: Vec<Argument>,
    /// The full attribute chain in source order (before-block attributes
    /// first, then after-block attributes).
    pub attributes: Vec<AttributeCall>,
    /// The trailing UI body, when the parser produced one.
    pub body: Option<UiBody>,
}

impl ComponentCall {
    /// Whether the component was written with a trailing UI body
    /// (`Column() { … }`).
    pub const fn has_trailing_body(&self) -> bool {
        self.body.is_some()
    }
}

/// One decorator applied to a declaration or member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoratorMetadata {
    /// The decorator name without `@`, e.g. `State` or `ohos.router`.
    pub name: String,
    /// The name token span(s) without `@`.
    pub name_range: TextRange,
    /// The whole `@Name` or `@Name(args)` span.
    pub range: TextRange,
    /// Arguments in source order, exact text and range preserved.
    pub arguments: Vec<Argument>,
}

/// The declaration kind carrying component metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentDeclKind {
    Struct,
    Class,
}

/// What a component member is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentMemberKind {
    Field,
    Method,
}

/// One field or method of a component declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentMemberMetadata {
    pub name: Option<String>,
    /// The name token span; empty at the member start when nameless.
    pub name_range: TextRange,
    pub range: TextRange,
    pub kind: ComponentMemberKind,
    pub decorators: Vec<DecoratorMetadata>,
}

/// Declaration-level ArkUI decorator metadata for one `struct`/`class`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentMetadata {
    pub name: Option<String>,
    /// The name token span; empty at the declaration start when nameless.
    pub name_range: TextRange,
    pub range: TextRange,
    pub kind: ComponentDeclKind,
    pub decorators: Vec<DecoratorMetadata>,
    /// Direct fields and methods in source order.
    pub members: Vec<ComponentMemberMetadata>,
}

impl ComponentMetadata {
    /// Whether the declaration carries the named decorator (`Component`,
    /// `Entry`, …). Comparison is exact and case-sensitive; unknown
    /// decorators are simply not matched.
    pub fn has_decorator(&self, name: &str) -> bool {
        self.decorators
            .iter()
            .any(|decorator| decorator.name == name)
    }
}

/// A top-level or member `@Builder`/`@LocalBuilder` function (ra-architecture
/// §3.5). The declaration's parameters keep their exact source text and byte
/// ranges; `owner` names the enclosing `struct`/`class` for methods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderDef {
    /// The declared function name (`None` for a malformed nameless head).
    pub name: Option<String>,
    /// The name token span; empty at the declaration start when nameless.
    pub name_range: TextRange,
    /// The whole declaration: `@Builder` decorator through the body.
    pub range: TextRange,
    /// The matched `@Builder`/`@LocalBuilder` decorator, arguments included.
    pub decorator: DecoratorMetadata,
    /// The `( ... )` parameter-list span; empty when no list was written.
    pub parameters_range: TextRange,
    /// Formal parameters in source order (exact text and range).
    pub parameters: Vec<Argument>,
    /// The declared return type span after the `:`, when present.
    pub return_type_range: Option<TextRange>,
    /// Whether the declaration carries a `static` modifier.
    pub is_static: bool,
    /// The enclosing `struct`/`class` name for a member builder.
    pub owner: Option<String>,
}

/// A `@Styles` function or method (ra-architecture §3.5). Both the top-level
/// `@Styles function f()` and the (static or instance) `@Styles` method forms
/// accepted by the reference compiler lower to the same shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StylesDef {
    pub name: Option<String>,
    pub name_range: TextRange,
    /// The whole declaration: `@Styles` decorator through the body.
    pub range: TextRange,
    pub decorator: DecoratorMetadata,
    pub parameters_range: TextRange,
    pub parameters: Vec<Argument>,
    pub return_type_range: Option<TextRange>,
    pub is_static: bool,
    pub owner: Option<String>,
}

/// An `@Extend(Component)`/`@AnimatableExtend(Component)` function
/// (ra-architecture §3.5). `component` is the first decorator argument — the
/// component the extension applies to — kept as exact text with its range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtendDef {
    /// The extended component name (the first decorator argument).
    pub component: Option<String>,
    /// The component-name argument span; empty when no argument was written.
    pub component_range: TextRange,
    pub name: Option<String>,
    pub name_range: TextRange,
    /// The whole declaration: decorator through the body.
    pub range: TextRange,
    pub decorator: DecoratorMetadata,
    pub parameters_range: TextRange,
    pub parameters: Vec<Argument>,
    pub return_type_range: Option<TextRange>,
    pub is_static: bool,
    /// The enclosing `struct`/`class` name when written in a member position
    /// (the reference compiler only accepts the decorator at global scope;
    /// the malformed form is still lowered so diagnostics can see it).
    pub owner: Option<String>,
}

/// The ArkUI HIR of one file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArkUiHir {
    /// Every component expression in the file, pre-order (outer before
    /// nested), which is source order.
    pub components: Vec<ComponentCall>,
    /// `struct`/`class` decorator metadata in source order (namespace
    /// contents included).
    pub metadata: Vec<ComponentMetadata>,
    /// `@Builder`/`@LocalBuilder` definitions in source order.
    pub builder_defs: Vec<BuilderDef>,
    /// `@Styles` definitions in source order.
    pub styles_defs: Vec<StylesDef>,
    /// `@Extend`/`@AnimatableExtend` definitions in source order.
    pub extend_defs: Vec<ExtendDef>,
}

impl ArkUiHir {
    /// Lower one parse into ArkUI HIR. Empty unless the config is ArkTS with
    /// the ArkUI DSL feature enabled (module docs).
    pub fn lower(parsed: &ParseOutput, config: ParseConfig) -> ArkUiHir {
        if !arkui_enabled(config) {
            return ArkUiHir::default();
        }
        let source = parsed.green.text();
        let mut nodes = Vec::new();
        collect_component_nodes(&parsed.green, TextPosition::new(0), &mut nodes);
        let components = nodes
            .into_iter()
            .map(|(node, range)| lower_component(&node, range, &source))
            .collect();
        let metadata = lower_metadata(&parsed.green, &source);
        let defs = lower_defs(&parsed.green, &source);
        ArkUiHir {
            components,
            metadata,
            builder_defs: defs.builders,
            styles_defs: defs.styles,
            extend_defs: defs.extends,
        }
    }

    /// Every component call in source order.
    pub fn components(&self) -> &[ComponentCall] {
        &self.components
    }

    /// The innermost component whose full expression range contains `offset`.
    pub fn component_at(&self, offset: TextPosition) -> Option<&ComponentCall> {
        self.components
            .iter()
            .filter(|call| call.range.contains(offset))
            .min_by_key(|call| call.range.len())
    }

    /// Declaration-level decorator metadata in source order.
    pub fn metadata(&self) -> &[ComponentMetadata] {
        &self.metadata
    }

    /// `@Builder`/`@LocalBuilder` definitions in source order.
    pub fn builder_defs(&self) -> &[BuilderDef] {
        &self.builder_defs
    }

    /// `@Styles` definitions in source order.
    pub fn styles_defs(&self) -> &[StylesDef] {
        &self.styles_defs
    }

    /// `@Extend`/`@AnimatableExtend` definitions in source order.
    pub fn extend_defs(&self) -> &[ExtendDef] {
        &self.extend_defs
    }
}

pub(crate) fn arkui_enabled(config: ParseConfig) -> bool {
    config.language_mode == LanguageMode::ArkTs && config.supports(SyntaxFeature::ArkUiDsl)
}

// --------------------------------------------------------------- snapshot API

/// Lower the open file's ArkUI HIR. `None` when the file is not open or has
/// no parse config.
///
/// The entry stays **document-only**: a closed file with a published input
/// still answers `None` here, because the ArkUI HIR is a query about what the
/// editor has open. The parse itself is the snapshot's one parse entry point
/// ([`AnalysisSnapshot::parse_id`]), so an ArkUI request records exactly one
/// [`QueryKind::Parse`] execution on its first ask and a hit on every repeat
/// — it is no longer an uncounted parse beside the check pipeline's. A file
/// this entry refuses records nothing, because nothing was parsed.
pub fn arkui_hir_in_file(snapshot: &AnalysisSnapshot, file: FileId) -> Option<ArkUiHir> {
    snapshot.document_by_id(file)?;
    let config = snapshot.parse_config(file)?;
    let parsed = snapshot.parse_id(file)?;
    Some(snapshot.arkui_hir_of(&parsed, config))
}

/// The callee token ranges of every ArkUI component expression in one
/// **published** file.
///
/// Unlike [`arkui_hir_in_file`], this reader does not require an open document:
/// a references request must classify component calls in closed project files
/// from the same frozen parse that owns their tokens. Only the call heads are
/// lowered, so the occurrence scan does not materialize component bodies and
/// decorator metadata it can never read.
pub(crate) fn arkui_component_callee_ranges_in_published_file(
    snapshot: &AnalysisSnapshot,
    file: FileId,
) -> HashSet<TextRange> {
    let Some(config) = snapshot.parse_config(file) else {
        return HashSet::new();
    };
    if !arkui_enabled(config) {
        return HashSet::new();
    }
    let Some(parsed) = snapshot.parse_id(file) else {
        return HashSet::new();
    };
    let mut components = Vec::new();
    collect_component_nodes(&parsed.output.green, TextPosition::new(0), &mut components);
    components
        .into_iter()
        .filter_map(|(node, range)| component_callee_range(&node, range))
        .collect()
}

fn component_callee_range(node: &GreenNode, range: TextRange) -> Option<TextRange> {
    let children = children_with_ranges(node, range.start());
    children
        .iter()
        .find_map(|(child, child_range)| match child {
            GreenElement::Node(call) if call.kind() == SyntaxKind::CallExpression => {
                Some(lower_head(call, *child_range).name_range)
            }
            _ => None,
        })
        .filter(|name_range| !name_range.is_empty())
}

/// Whether the struct named by `name_range` in `file`'s published parse is
/// decorated as a custom component instance (see [`has_component_instance`]).
///
/// A file without a parse, or a parse without the ArkUI DSL feature, answers
/// `false`. The parse pipeline stays in this module: a feature layer asks by
/// file id instead of reading `ParsedFile` fields, so the analysis gate
/// ([`arkui_enabled`]) is applied in exactly one place.
pub(crate) fn component_instance_in_file(
    snapshot: &AnalysisSnapshot,
    file: FileId,
    name_range: TextRange,
) -> bool {
    let Some(config) = snapshot.parse_config(file) else {
        return false;
    };
    arkui_enabled(config)
        && snapshot.parse_id(file).is_some_and(|parsed| {
            has_component_instance(&parsed.output.module.items, Some(name_range))
        })
}

/// Every component call in the file, in source order. Empty for a missing
/// file, a non-ArkTS file, or a parse without the ArkUI DSL feature.
pub fn arkui_components(snapshot: &AnalysisSnapshot, file: FileId) -> Vec<ComponentCall> {
    arkui_hir_in_file(snapshot, file)
        .map(|hir| hir.components)
        .unwrap_or_default()
}

/// The innermost component containing the byte `offset`.
pub fn component_at(
    snapshot: &AnalysisSnapshot,
    file: FileId,
    offset: TextPosition,
) -> Option<ComponentCall> {
    arkui_hir_in_file(snapshot, file)?
        .component_at(offset)
        .cloned()
}

/// Declaration-level decorator metadata in source order.
pub fn component_metadata(snapshot: &AnalysisSnapshot, file: FileId) -> Vec<ComponentMetadata> {
    arkui_hir_in_file(snapshot, file)
        .map(|hir| hir.metadata)
        .unwrap_or_default()
}

// ------------------------------------------------------------------ lowering

/// One significant (non-trivia) token with its absolute range.
struct Tok<'t> {
    kind: SyntaxKind,
    text: &'t str,
    range: TextRange,
}

impl<'t> From<tree::SigToken<'t>> for Tok<'t> {
    fn from((token, range): tree::SigToken<'t>) -> Tok<'t> {
        Tok {
            kind: token.kind(),
            text: token.text(),
            range,
        }
    }
}

/// Every `EtsComponentExpression` in the file, pre-order (outer before
/// nested), which is source order.
///
/// Iterative on purpose. The Pratt parser builds `a.b.c…`, `f()()()…` and
/// `1+1+…` chains with loops, so a CST can nest thousands of nodes deep
/// without the parser's recursion budget being involved at all; a recursive
/// walk here overflowed a 2 MiB worker stack at ~3300 chained members and
/// aborted the process — on `textDocument/hover`, which lowers the ArkUI HIR
/// before it answers. Children are pushed in reverse so the pre-order output
/// order is unchanged.
fn collect_component_nodes(
    node: &GreenNode,
    start: TextPosition,
    out: &mut Vec<(GreenNode, TextRange)>,
) {
    let mut stack: Vec<(GreenNode, TextPosition)> = vec![(node.clone(), start)];
    while let Some((node, node_start)) = stack.pop() {
        let range = TextRange::new(node_start, node_start + node.text_len());
        let is_component = node.kind() == SyntaxKind::EtsComponentExpression;
        if is_component {
            out.push((node.clone(), range));
        }
        let mut offset = node_start;
        let mut children = Vec::with_capacity(node.children().len());
        for child in node.children() {
            let child_range = TextRange::new(offset, offset + child.text_len());
            offset = child_range.end();
            children.push((child, child_range));
        }
        for (child, child_range) in children.into_iter().rev() {
            if let GreenElement::Node(child) = child {
                stack.push((child, child_range.start()));
            }
        }
    }
}

fn lower_component(node: &GreenNode, range: TextRange, source: &str) -> ComponentCall {
    let children = children_with_ranges(node, range.start());
    let head = children
        .iter()
        .find_map(|(child, child_range)| match child {
            GreenElement::Node(node) if node.kind() == SyntaxKind::CallExpression => {
                Some((node, *child_range))
            }
            _ => None,
        });
    let block = children
        .iter()
        .find_map(|(child, child_range)| match child {
            GreenElement::Node(node) if node.kind() == SyntaxKind::BlockStatement => {
                Some((node, *child_range))
            }
            _ => None,
        });

    let head = match head {
        Some((call, call_range)) => lower_head(call, call_range),
        None => LoweredHead {
            name: String::new(),
            name_range: TextRange::empty(range.start()),
            head_range: TextRange::empty(range.start()),
            args: Vec::new(),
            attributes: Vec::new(),
        },
    };
    let LoweredHead {
        name,
        name_range,
        head_range,
        args,
        mut attributes,
    } = head;

    let body = block.map(|(block, block_range)| {
        attributes.extend(lower_after_body_attributes(
            &children,
            block_range.end(),
            range.start(),
            source,
        ));
        lower_ui_body(block, block_range, source)
    });
    // Before-block attributes come from the nested call head, after-block
    // ones from raw tokens; either way the chain is ordered by the attribute
    // name token.
    attributes.sort_by_key(|attribute| attribute.name_range.start());

    ComponentCall {
        name,
        name_range,
        range,
        head_range,
        args,
        attributes,
        body,
    }
}

/// One decomposed component call head: the base component call plus the
/// attribute chain written before the trailing block.
struct LoweredHead {
    name: String,
    name_range: TextRange,
    /// The whole call node span (`Column().width(12)`).
    head_range: TextRange,
    args: Vec<Argument>,
    /// Before-block attributes in source order.
    attributes: Vec<AttributeCall>,
}

/// Decompose a component call head into the base component call plus the
/// attribute chain written before the trailing block.
fn lower_head(call: &GreenNode, call_range: TextRange) -> LoweredHead {
    let mut attributes = Vec::new();
    let mut current_range = call_range;
    let mut current = call.clone();
    while current.kind() == SyntaxKind::CallExpression {
        let children = children_with_ranges(&current, current_range.start());
        let nodes = child_nodes(&children);
        let Some((callee, callee_start, _)) = nodes.first() else {
            break;
        };
        if callee.kind() == SyntaxKind::MemberExpression {
            let member_children = children_with_ranges(callee, *callee_start);
            let member_nodes = child_nodes(&member_children);
            let Some((name, name_range, dot_range)) = member_name_and_dot(callee, *callee_start)
            else {
                break;
            };
            let receiver_range = member_nodes
                .first()
                .map(|(_, _, range)| *range)
                .unwrap_or(name_range);
            attributes.push(AttributeCall {
                name: name.to_string(),
                name_range,
                range: TextRange::new(dot_range.start(), current_range.end()),
                receiver_range,
                args: call_arguments(&nodes),
                before_body: true,
            });
            // Continue with the member's object: the next chain link when it
            // is another call, the base component call at the end.
            let Some((object, object_start, _)) = member_nodes.first() else {
                break;
            };
            current = object.clone();
            current_range = TextRange::new(*object_start, object.text_len() + *object_start);
        } else {
            let (name, name_range) = first_significant_token(callee, *callee_start)
                .map(|(token, range)| (token.text().to_string(), range))
                .unwrap_or_else(|| (String::new(), TextRange::empty(*callee_start)));
            return LoweredHead {
                name,
                name_range,
                head_range: call_range,
                args: call_arguments(&nodes),
                attributes,
            };
        }
    }

    // Malformed head (no plain call at the bottom of the chain): keep the
    // outermost call's first token and arguments so the result stays bounded.
    let children = children_with_ranges(call, call_range.start());
    let nodes = child_nodes(&children);
    let (name, name_range) = nodes
        .first()
        .and_then(|(callee, start, _)| first_significant_token(callee, *start))
        .map(|(token, range)| (token.text().to_string(), range))
        .unwrap_or_else(|| (String::new(), TextRange::empty(call_range.start())));
    LoweredHead {
        name,
        name_range,
        head_range: call_range,
        args: call_arguments(&nodes),
        attributes,
    }
}

/// Read the attribute chain after the block, including tokens of structured arguments.
fn lower_after_body_attributes<'t>(
    children: &[(GreenElement<'t>, TextRange)],
    body_end: TextPosition,
    component_start: TextPosition,
    source: &str,
) -> Vec<AttributeCall> {
    let mut tokens = Vec::new();
    for (child, range) in children
        .iter()
        .filter(|(_, range)| range.start() >= body_end)
    {
        match child {
            GreenElement::Token(token) if !token.kind().is_trivia() => {
                tokens.push(Tok::from((*token, *range)));
            }
            GreenElement::Node(node) => {
                tokens.extend(tree::significant_tokens_mapped(
                    node,
                    range.start(),
                    Tok::from,
                ));
            }
            GreenElement::Token(_) => {}
        }
    }
    parse_attribute_tokens(&tokens, component_start, body_end, source)
}

/// Parse a raw `.name(args)` token run into attribute calls, stopping at the
/// first token that cannot continue the chain (recovery stays bounded).
fn parse_attribute_tokens(
    tokens: &[Tok<'_>],
    component_start: TextPosition,
    mut receiver_end: TextPosition,
    source: &str,
) -> Vec<AttributeCall> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index].kind != SyntaxKind::Token(TokenKind::Dot) {
            break;
        }
        let dot = tokens[index].range;
        index += 1;
        let Some(name) = tokens.get(index).filter(|token| is_name_token(token.kind)) else {
            break;
        };
        let name_range = name.range;
        index += 1;
        let (args, end) = if tokens
            .get(index)
            .is_some_and(|token| token.kind == SyntaxKind::Token(TokenKind::LParen))
        {
            let (args, end, consumed) = parse_raw_arguments(&tokens[index..], source);
            index += consumed;
            (args, end)
        } else {
            (Vec::new(), name_range.end())
        };
        out.push(AttributeCall {
            name: name.text.to_string(),
            name_range,
            range: TextRange::new(dot.start(), end),
            receiver_range: TextRange::new(component_start, receiver_end),
            args,
            before_body: false,
        });
        receiver_end = end;
    }
    out
}

/// Split the token run beginning at `(` into top-level comma-separated
/// arguments. Returns the arguments, the end offset of the closing paren
/// (or of the last token when it never closed), and how many tokens were
/// consumed.
fn parse_raw_arguments(tokens: &[Tok<'_>], source: &str) -> (Vec<Argument>, TextPosition, usize) {
    let Some(open) = tokens.first() else {
        return (Vec::new(), TextPosition::new(0), 0);
    };
    debug_assert_eq!(open.kind, SyntaxKind::Token(TokenKind::LParen));
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut arg_start: Option<TextPosition> = None;
    let mut arg_spread = false;
    let mut last_end = open.range.end();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        match token.kind {
            SyntaxKind::Token(TokenKind::LParen)
            | SyntaxKind::Token(TokenKind::LBracket)
            | SyntaxKind::Token(TokenKind::LBrace) => {
                if depth >= 1 && arg_start.is_none() {
                    arg_start = Some(token.range.start());
                    arg_spread = false;
                }
                depth += 1;
            }
            SyntaxKind::Token(TokenKind::RParen) => {
                if depth == 1 {
                    if let Some(start) = arg_start.take() {
                        args.push(argument(source, start, last_end, arg_spread));
                    }
                    return (args, token.range.end(), index + 1);
                }
                depth = depth.saturating_sub(1);
            }
            SyntaxKind::Token(TokenKind::RBracket) | SyntaxKind::Token(TokenKind::RBrace) => {
                depth = depth.saturating_sub(1);
            }
            SyntaxKind::Token(TokenKind::Comma) if depth == 1 => {
                if let Some(start) = arg_start.take() {
                    args.push(argument(source, start, last_end, arg_spread));
                }
            }
            _ => {
                if depth >= 1 && arg_start.is_none() {
                    arg_start = Some(token.range.start());
                    arg_spread = token.kind == SyntaxKind::Token(TokenKind::Ellipsis);
                }
            }
        }
        last_end = token.range.end();
        index += 1;
    }
    if let Some(start) = arg_start.take() {
        args.push(argument(source, start, last_end, arg_spread));
    }
    (args, last_end, tokens.len())
}

fn argument(source: &str, start: TextPosition, end: TextPosition, spread: bool) -> Argument {
    let range = TextRange::new(start, end.max(start));
    Argument {
        range,
        text: source
            .get(usize::from(range.start())..usize::from(range.end()))
            .unwrap_or_default()
            .to_string(),
        spread,
    }
}

/// The structured arguments of one call node: every direct child expression
/// after the callee, in source order.
fn call_arguments(nodes: &[(GreenNode, TextPosition, TextRange)]) -> Vec<Argument> {
    nodes
        .iter()
        .skip(1)
        .filter(|(node, _, _)| {
            is_expression_kind(node.kind()) || node.kind() == SyntaxKind::SpreadElement
        })
        .map(|(node, _, range)| Argument {
            range: *range,
            text: node.text(),
            spread: node.kind() == SyntaxKind::SpreadElement,
        })
        .collect()
}

fn lower_ui_body(block: &GreenNode, block_range: TextRange, source: &str) -> UiBody {
    let mut children = Vec::new();
    for (child, child_range) in children_with_ranges(block, block_range.start()) {
        let GreenElement::Node(node) = child else {
            continue;
        };
        if let Some((component, component_range)) =
            direct_component(&node, child_range.start(), child_range)
        {
            children.push(UiChild {
                kind: UiChildKind::Component,
                range: component_range,
                text: component.text(),
                component: Some(Box::new(lower_component(
                    &component,
                    component_range,
                    source,
                ))),
            });
        } else {
            let kind = classify_ui_child(node.kind());
            let mut range = child_range;
            let mut text = node.text();
            // A nested call-shaped statement reaches here as the parser's
            // bare CallExpression wrapper, with its `;` statement separator
            // still inside the wrapper span. The separator sits between
            // children, not inside the child expression: trim that one byte
            // the newline-separated spelling never had.
            if kind == UiChildKind::Expression && text.ends_with(';') {
                text.pop();
                range = TextRange::new(
                    range.start(),
                    range.start() + TextPosition::from(text.len() as u32),
                );
            }
            children.push(UiChild {
                kind,
                range,
                text,
                component: None,
            });
        }
    }
    UiBody {
        range: block_range,
        children,
    }
}

/// A direct UI-body child that is a component, unwrapping the statement-layer
/// `CallExpression` the parser wraps around component nodes.
fn direct_component(
    node: &GreenNode,
    start: TextPosition,
    range: TextRange,
) -> Option<(GreenNode, TextRange)> {
    if node.kind() == SyntaxKind::EtsComponentExpression {
        return Some((node.clone(), range));
    }
    if node.kind() != SyntaxKind::CallExpression {
        return None;
    }
    children_with_ranges(node, start)
        .into_iter()
        .find_map(|(child, child_range)| match child {
            GreenElement::Node(child) if child.kind() == SyntaxKind::EtsComponentExpression => {
                Some((child, child_range))
            }
            _ => None,
        })
}

fn classify_ui_child(kind: SyntaxKind) -> UiChildKind {
    if is_statement_kind(kind) {
        UiChildKind::Statement
    } else if is_expression_kind(kind) {
        UiChildKind::Expression
    } else {
        UiChildKind::Other
    }
}

// -------------------------------------------------------------------- metadata

fn lower_metadata(root: &GreenNode, source: &str) -> Vec<ComponentMetadata> {
    let mut out = Vec::new();
    collect_metadata(root, TextPosition::new(0), source, &mut out);
    out
}

/// One pending step of the iterative metadata walk: either a
/// `struct`/`class` declaration to lower, or a namespace whose children must
/// be scanned. Keeping the two apart is what preserves source order: a
/// namespace's contents are scanned where the namespace appears, not after
/// the rest of its parent's children.
enum MetadataWork {
    Lower(GreenNode, TextRange, ComponentDeclKind),
    Scan(GreenNode, TextPosition),
}

fn collect_metadata(
    node: &GreenNode,
    start: TextPosition,
    source: &str,
    out: &mut Vec<ComponentMetadata>,
) {
    let mut stack = vec![MetadataWork::Scan(node.clone(), start)];
    while let Some(work) = stack.pop() {
        match work {
            MetadataWork::Lower(node, range, kind) => {
                out.push(lower_component_metadata(&node, range, source, kind));
            }
            MetadataWork::Scan(node, start) => {
                let mut offset = start;
                let mut children = Vec::with_capacity(node.children().len());
                for child in node.children() {
                    let range = TextRange::new(offset, offset + child.text_len());
                    offset = range.end();
                    children.push((child, range));
                }
                for (child, range) in children.into_iter().rev() {
                    let GreenElement::Node(child) = child else {
                        continue;
                    };
                    match child.kind() {
                        SyntaxKind::StructDeclaration => {
                            stack.push(MetadataWork::Lower(child, range, ComponentDeclKind::Struct))
                        }
                        SyntaxKind::ClassDeclaration => {
                            stack.push(MetadataWork::Lower(child, range, ComponentDeclKind::Class))
                        }
                        SyntaxKind::NamespaceDeclaration => {
                            stack.push(MetadataWork::Scan(child, range.start()));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn lower_component_metadata(
    node: &GreenNode,
    range: TextRange,
    source: &str,
    kind: ComponentDeclKind,
) -> ComponentMetadata {
    let tokens = tree::significant_tokens_mapped(node, range.start(), Tok::from);
    let (decorators, after_decorators) = parse_decorators(&tokens, source);
    let (name, name_range) = declaration_name(&tokens[after_decorators..], kind, range.start());
    let mut members = Vec::new();
    for (child, child_range) in children_with_ranges(node, range.start()) {
        let GreenElement::Node(child) = child else {
            continue;
        };
        let member_kind = match child.kind() {
            SyntaxKind::FieldDeclaration => ComponentMemberKind::Field,
            SyntaxKind::FunctionDeclaration => ComponentMemberKind::Method,
            _ => continue,
        };
        members.push(lower_member_metadata(
            &child,
            child_range,
            source,
            member_kind,
        ));
    }
    ComponentMetadata {
        name,
        name_range,
        range,
        kind,
        decorators,
        members,
    }
}

fn lower_member_metadata(
    node: &GreenNode,
    range: TextRange,
    source: &str,
    kind: ComponentMemberKind,
) -> ComponentMemberMetadata {
    let tokens = tree::significant_tokens_mapped(node, range.start(), Tok::from);
    let (decorators, after_decorators) = parse_decorators(&tokens, source);
    let (name, name_range) = member_name(&tokens[after_decorators..], range.start());
    ComponentMemberMetadata {
        name,
        name_range,
        range,
        kind,
        decorators,
    }
}

/// The `struct`/`class` keyword's following identifier.
fn declaration_name(
    tokens: &[Tok<'_>],
    kind: ComponentDeclKind,
    fallback: TextPosition,
) -> (Option<String>, TextRange) {
    let keyword = match kind {
        ComponentDeclKind::Struct => "struct",
        ComponentDeclKind::Class => "class",
    };
    let Some(keyword_index) = tokens.iter().position(|token| {
        token.kind == SyntaxKind::Token(TokenKind::Ident) && token.text == keyword
    }) else {
        return (None, TextRange::empty(fallback));
    };
    tokens
        .iter()
        .skip(keyword_index + 1)
        .find(|token| is_name_token(token.kind))
        .map(|token| (Some(token.text.to_string()), token.range))
        .unwrap_or((None, TextRange::empty(fallback)))
}

/// The declared member name: the first identifier after the decorators and
/// any member modifiers (`static`, `get`, `set`, access modifiers, …).
fn member_name(tokens: &[Tok<'_>], fallback: TextPosition) -> (Option<String>, TextRange) {
    const MODIFIERS: &[&str] = &[
        "static",
        "public",
        "private",
        "protected",
        "readonly",
        "declare",
        "abstract",
        "override",
        "async",
        "get",
        "set",
        "function",
    ];
    tokens
        .iter()
        .enumerate()
        .find(|(index, token)| {
            is_name_token(token.kind)
                && !(token.kind == SyntaxKind::Token(TokenKind::Ident)
                    && MODIFIERS.contains(&token.text)
                    // A modifier keyword is only a modifier when the declared
                    // name follows it: `static value` names `value`, while
                    // `static: number` declares a field named `static`.
                    && tokens
                        .get(index + 1)
                        .is_some_and(|next| is_name_token(next.kind)))
        })
        .map(|(_, token)| (Some(token.text.to_string()), token.range))
        .unwrap_or((None, TextRange::empty(fallback)))
}

/// Parse the leading `@Name` / `@Name(args)` run. Returns the decorators and
/// the index of the first token after the run. Unknown names are preserved
/// verbatim.
fn parse_decorators(tokens: &[Tok<'_>], source: &str) -> (Vec<DecoratorMetadata>, usize) {
    let mut out = Vec::new();
    let mut index = 0;
    while tokens
        .get(index)
        .is_some_and(|token| token.kind == SyntaxKind::Token(TokenKind::At))
    {
        let at = tokens[index].range;
        index += 1;
        let Some(name_token) = tokens.get(index).filter(|token| is_name_token(token.kind)) else {
            continue;
        };
        let name_start = name_token.range.start();
        let mut name = name_token.text.to_string();
        let mut name_end = name_token.range.end();
        index += 1;
        while index + 1 < tokens.len()
            && tokens[index].kind == SyntaxKind::Token(TokenKind::Dot)
            && is_name_token(tokens[index + 1].kind)
        {
            name.push('.');
            name.push_str(tokens[index + 1].text);
            name_end = tokens[index + 1].range.end();
            index += 2;
        }
        let name_range = TextRange::new(name_start, name_end);
        let mut arguments = Vec::new();
        let mut end = name_end;
        if tokens
            .get(index)
            .is_some_and(|token| token.kind == SyntaxKind::Token(TokenKind::LParen))
        {
            let (args, args_end, consumed) = parse_raw_arguments(&tokens[index..], source);
            arguments = args;
            end = args_end;
            index += consumed;
        }
        out.push(DecoratorMetadata {
            name,
            name_range,
            range: TextRange::new(at.start(), end),
            arguments,
        });
    }
    (out, index)
}

// ------------------------------------------------- builder/styles/extend defs

/// The three definition lists, collected in one pre-order walk so each list
/// is independently in source order.
#[derive(Default)]
struct Defs {
    builders: Vec<BuilderDef>,
    styles: Vec<StylesDef>,
    extends: Vec<ExtendDef>,
}

fn lower_defs(root: &GreenNode, source: &str) -> Defs {
    let mut defs = Defs::default();
    collect_defs(root, source, &mut defs);
    defs
}

/// Walk the tree collecting `@Builder`/`@Styles`/`@Extend` definitions. The
/// owner is the enclosing `struct`/`class` name for direct members; namespace
/// contents keep the surrounding owner (none at module level).
///
/// Iterative on purpose, like `collect_component_nodes`: the walk visits
/// every node of the file, so a legal `a.b.c…` chain thousands of nodes deep
/// — which the Pratt parser builds without spending any recursion budget —
/// would otherwise overflow a 2 MiB worker stack and abort the process. Each
/// work item carries the range and owner its node is scanned with, and
/// children are pushed in reverse so the definitions still come out in
/// source order.
fn collect_defs(root: &GreenNode, source: &str, out: &mut Defs) {
    /// One pending node with the range and owner it is scanned with.
    struct Work {
        node: GreenNode,
        range: TextRange,
        owner: Option<String>,
    }
    let mut stack = vec![Work {
        node: root.clone(),
        range: TextRange::new(TextPosition::new(0), root.text_len()),
        owner: None,
    }];
    while let Some(work) = stack.pop() {
        let Work { node, range, owner } = work;
        if node.kind() == SyntaxKind::FunctionDeclaration {
            lower_function_def(&node, range, source, owner.as_deref(), out);
        }
        let child_owner = match node.kind() {
            SyntaxKind::StructDeclaration | SyntaxKind::ClassDeclaration => {
                let positioned = NodeRef::new(&node, range.start());
                StructDecl::cast(positioned)
                    .and_then(|decl| decl.name())
                    .or_else(|| {
                        let positioned = NodeRef::new(&node, range.start());
                        ClassDecl::cast(positioned).and_then(|decl| decl.name())
                    })
                    .map(|name| name.text().to_owned())
            }
            // Nested declarations inside a function body are not members.
            SyntaxKind::FunctionDeclaration => None,
            _ => owner,
        };
        let mut children: Vec<(GreenNode, TextRange)> = children_with_ranges(&node, range.start())
            .into_iter()
            .filter_map(|(child, range)| match child {
                GreenElement::Node(child) => Some((child, range)),
                GreenElement::Token(_) => None,
            })
            .collect();
        children.reverse();
        for (child, child_range) in children {
            stack.push(Work {
                node: child,
                range: child_range,
                owner: child_owner.clone(),
            });
        }
    }
}

/// Lower the `@Builder`/`@Styles`/`@Extend` decorators of one function
/// declaration (top-level, namespace member, or `struct`/`class` member).
/// Unknown and malformed decorators are ignored here but never stop the walk,
/// so a following declaration is still lowered.
fn lower_function_def(
    node: &GreenNode,
    range: TextRange,
    source: &str,
    owner: Option<&str>,
    out: &mut Defs,
) {
    let tokens = tree::significant_tokens_mapped(node, range.start(), Tok::from);
    let (decorators, after) = parse_decorators(&tokens, source);
    if !decorators.iter().any(|decorator| {
        matches!(
            decorator.name.as_str(),
            "Builder" | "LocalBuilder" | "Styles" | "Extend" | "AnimatableExtend"
        )
    }) {
        return;
    }
    let (name, name_range) = member_name(&tokens[after..], range.start());
    let is_static = is_static_declaration(&tokens, after, name_range);
    let (parameters_range, parameters, next) =
        function_parameters(&tokens, after, source, range.start());
    let body_start = function_body_open(&tokens)
        .map(|open| tokens[open].range.start())
        .unwrap_or_else(|| range.end());
    let return_type_range = function_return_type(&tokens, next, body_start);
    let owner = owner.map(str::to_string);
    for decorator in decorators {
        match decorator.name.as_str() {
            "Builder" | "LocalBuilder" => out.builders.push(BuilderDef {
                name: name.clone(),
                name_range,
                range,
                decorator,
                parameters_range,
                parameters: parameters.clone(),
                return_type_range,
                is_static,
                owner: owner.clone(),
            }),
            "Styles" => out.styles.push(StylesDef {
                name: name.clone(),
                name_range,
                range,
                decorator,
                parameters_range,
                parameters: parameters.clone(),
                return_type_range,
                is_static,
                owner: owner.clone(),
            }),
            "Extend" | "AnimatableExtend" => {
                let component = decorator.arguments.first().map(|arg| arg.text.clone());
                let component_range = decorator
                    .arguments
                    .first()
                    .map(|arg| arg.range)
                    .unwrap_or_else(|| TextRange::empty(name_range.start()));
                out.extends.push(ExtendDef {
                    component,
                    component_range,
                    name: name.clone(),
                    name_range,
                    range,
                    decorator,
                    parameters_range,
                    parameters: parameters.clone(),
                    return_type_range,
                    is_static,
                    owner: owner.clone(),
                });
            }
            _ => {}
        }
    }
}

/// Whether a `static` modifier precedes the declaration name.
fn is_static_declaration(tokens: &[Tok<'_>], after: usize, name_range: TextRange) -> bool {
    tokens.iter().skip(after).any(|token| {
        token.kind == SyntaxKind::Token(TokenKind::Ident)
            && token.text == "static"
            && token.range.end() <= name_range.start()
    })
}

/// The `( ... )` parameter list of a function declaration: its span, its
/// comma-separated arguments, and the token index one past the closing paren
/// (or the token count when the list never closed). The list is bounded by
/// [`parse_raw_arguments`], so a malformed head cannot run away.
fn function_parameters(
    tokens: &[Tok<'_>],
    after: usize,
    source: &str,
    fallback: TextPosition,
) -> (TextRange, Vec<Argument>, usize) {
    let Some(open) = tokens
        .iter()
        .enumerate()
        .skip(after)
        .find(|(_, token)| token.kind == SyntaxKind::Token(TokenKind::LParen))
        .map(|(index, _)| index)
    else {
        return (TextRange::empty(fallback), Vec::new(), tokens.len());
    };
    let (arguments, end, consumed) = parse_raw_arguments(&tokens[open..], source);
    let start = tokens[open].range.start();
    (
        TextRange::new(start, end.max(start)),
        arguments,
        open + consumed,
    )
}

/// The declared return type span: the tokens after a `:` following the
/// parameter list, ending where the body begins. `None` without a `:`.
fn function_return_type(
    tokens: &[Tok<'_>],
    next: usize,
    body_start: TextPosition,
) -> Option<TextRange> {
    let rest: Vec<&Tok<'_>> = tokens
        .iter()
        .skip(next)
        .filter(|token| token.range.start() < body_start)
        .collect();
    if rest.first().map(|token| token.kind) != Some(SyntaxKind::Token(TokenKind::Colon)) {
        return None;
    }
    let first = rest.get(1)?;
    let last = rest.last()?;
    Some(TextRange::new(first.range.start(), last.range.end()))
}

/// The index of the declaration body's opening brace: the outermost `{` whose
/// matching `}` is the declaration's last brace token. Return-type type
/// literals (`function f(): { a: number } {}`) and nested blocks are skipped
/// by matching braces from the end, so the returned brace is always the body.
fn function_body_open(tokens: &[Tok<'_>]) -> Option<usize> {
    let close = tokens
        .iter()
        .rposition(|token| token.kind == SyntaxKind::Token(TokenKind::RBrace))?;
    let mut depth = 0usize;
    for index in (0..=close).rev() {
        match tokens[index].kind {
            SyntaxKind::Token(TokenKind::RBrace) => depth += 1,
            SyntaxKind::Token(TokenKind::LBrace) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

// --------------------------------------------------------------------- syntax

/// The attribute member's `(name, name_range, dot_range)`: the identifier
/// after the member access's own `.`, read from the node's direct tokens so
/// dots nested inside the receiver expression or call arguments are ignored.
fn member_name_and_dot(
    node: &GreenNode,
    start: TextPosition,
) -> Option<(&str, TextRange, TextRange)> {
    let mut dot = None;
    let mut result = None;
    for (child, range) in children_with_ranges(node, start) {
        let GreenElement::Token(token) = child else {
            continue;
        };
        if token.kind() == SyntaxKind::Token(TokenKind::Dot) {
            dot = Some(range);
        } else if let Some(dot_range) = dot.take()
            && is_name_token(token.kind())
        {
            result = Some((token.text(), range, dot_range));
        }
    }
    result
}

fn is_name_token(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::Token(TokenKind::Ident) | SyntaxKind::Token(TokenKind::PrivateIdent)
    )
}

fn is_expression_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::IdentifierExpression
            | SyntaxKind::LiteralExpression
            | SyntaxKind::ParenthesizedExpression
            | SyntaxKind::ArrayExpression
            | SyntaxKind::ObjectExpression
            | SyntaxKind::PrefixUnaryExpression
            | SyntaxKind::YieldExpression
            | SyntaxKind::PostfixUpdateExpression
            | SyntaxKind::NonNullExpression
            | SyntaxKind::BinaryExpression
            | SyntaxKind::ConditionalExpression
            | SyntaxKind::AssignmentExpression
            | SyntaxKind::SequenceExpression
            | SyntaxKind::ArrowFunctionExpression
            | SyntaxKind::NewExpression
            | SyntaxKind::TemplateExpression
            | SyntaxKind::TaggedTemplateExpression
            | SyntaxKind::TypeAssertionExpression
            | SyntaxKind::SatisfiesExpression
            | SyntaxKind::CallExpression
            | SyntaxKind::MemberExpression
            | SyntaxKind::ElementAccessExpression
            | SyntaxKind::OptionalChainExpression
            | SyntaxKind::ErrorExpression
            | SyntaxKind::EtsComponentExpression
    )
}

fn is_statement_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::BlockStatement
            | SyntaxKind::ExpressionStatement
            | SyntaxKind::ReturnStatement
            | SyntaxKind::ThrowStatement
            | SyntaxKind::IfStatement
            | SyntaxKind::WhileStatement
            | SyntaxKind::DoWhileStatement
            | SyntaxKind::ForStatement
            | SyntaxKind::ForInStatement
            | SyntaxKind::ForOfStatement
            | SyntaxKind::SwitchStatement
            | SyntaxKind::BreakStatement
            | SyntaxKind::ContinueStatement
            | SyntaxKind::LabeledStatement
            | SyntaxKind::DebuggerStatement
            | SyntaxKind::WithStatement
            | SyntaxKind::EmptyStatement
            | SyntaxKind::VariableDeclaration
            | SyntaxKind::FunctionDeclaration
            | SyntaxKind::TypeAliasDeclaration
            | SyntaxKind::ClassDeclaration
            | SyntaxKind::StructDeclaration
            | SyntaxKind::InterfaceDeclaration
            | SyntaxKind::EnumDeclaration
            | SyntaxKind::NamespaceDeclaration
            | SyntaxKind::ImportDeclaration
            | SyntaxKind::ExportDeclaration
    )
}
