//! Occurrence namespaces from the concrete syntax tree.
//!
//! TypeScript gives a name one declaration per space: a *type* space (`type
//! A = …`, `interface I`, a type parameter, the type meaning of a class) and a
//! *value* space (`let`/`const`/`var`, parameters, functions, the value
//! meaning of a class). A lookup must only answer declarations of the space
//! its occurrence occupies, or `function f<T>(x: T) { let T = 1; }` merges the
//! type parameter with the value local.
//!
//! The space of an occurrence is a syntactic property, so this index reads it
//! off the lossless CST once per parsed file: every node that is *pure type
//! syntax* contributes its span — a structural container
//! ([`SyntaxKind::opens_type_namespace`]) or a type production
//! ([`TypeExpr::contributes_type_span`]) — and an
//! occurrence is a [`Namespace::Type`] occurrence exactly when it lies inside
//! one of those spans and outside every value override. Type spans nest (a
//! `TypeReference` inside a `TypeAnnotation`), so the index keeps only the
//! outermost spans — which are then disjoint and binary-searchable.
//!
//! Two shapes need care:
//!
//! * a type operator's `typeof` operand is a *value* expression
//!   (`type A = typeof someValue`), even though it sits inside a type
//!   declaration: the operand's span is recorded as a value override, which
//!   wins over the enclosing type span, and the operand subtree contributes no
//!   type span. `keyof T` needs no operator handling at all — the operand's
//!   own type node covers `T`;
//! * a type predicate's subject (`x is Foo`) names a *value* parameter; the
//!   predicate's type is covered by its own type node.

use crate::analysis::symbol::Namespace;
use crate::syntax::green::Children;
use crate::syntax::typed_ast::TypeExpr;
use crate::syntax::typed_ast::declarations::{
    ClassExpression, ContainerDecl, HeritageEntry, HeritageRelation, NodeRef, TypeParamList,
};
use crate::syntax::{GreenElement, GreenNode, SyntaxKind};
use crate::text::{TextPosition, TextRange};

/// The type-space spans of one parsed file, queried by position.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NamespaceIndex {
    /// The outermost type-syntax spans, sorted by start. Properly nested CST
    /// ranges make the outermost spans disjoint, so one binary search decides
    /// "inside a type span".
    type_spans: Vec<TextRange>,
    /// `typeof` operands: value expressions inside type syntax. Sorted by
    /// start and disjoint like `type_spans`; they take precedence over the
    /// enclosing type span.
    value_overrides: Vec<TextRange>,
}

impl NamespaceIndex {
    /// Accounted bytes this index retains, for the semantic cache's budget
    /// the two span lists and nothing else. The index holds no
    /// strings and no nested allocation, so this is exact.
    pub(crate) fn accounted_bytes(&self) -> usize {
        std::mem::size_of::<NamespaceIndex>()
            + crate::analysis::query::allocation(
                self.type_spans.capacity() * std::mem::size_of::<TextRange>(),
            )
            + crate::analysis::query::allocation(
                self.value_overrides.capacity() * std::mem::size_of::<TextRange>(),
            )
    }

    /// Build the index from a parsed file's CST.
    pub fn build(green: &GreenNode) -> NamespaceIndex {
        let mut index = NamespaceIndex::default();
        let mut offset = 0u32;
        index.collect(green, &mut offset, false);
        index.type_spans.sort_by_key(|span| span.start());
        index.value_overrides.sort_by_key(|span| span.start());
        index.type_spans = outermost(index.type_spans);
        index.value_overrides = outermost(index.value_overrides);
        index
    }

    /// The namespace of an identifier occurrence at `position`.
    pub fn namespace_at(&self, position: TextPosition) -> Namespace {
        let offset = u32::from(position);
        if contains(&self.value_overrides, offset) {
            return Namespace::Value;
        }
        if contains(&self.type_spans, offset) {
            Namespace::Type
        } else {
            Namespace::Value
        }
    }

    /// Walk the tree from `root`, pushing the span of every type-syntax
    /// subtree that does not already sit inside one.
    ///
    /// Iterative on purpose. The CST is lossless and arbitrarily deep — the
    /// Pratt parser builds `a.b.c…`, `f()()()…` and `1+1+…` chains with loops,
    /// so no parser recursion budget is involved in their depth — and this
    /// walk runs over every freshly parsed file the module graph loads. The
    /// recursive form descended one frame per CST node and overflowed a 2 MiB
    /// worker stack at ~3200 chained members, aborting the process on the
    /// query that first loaded the file. See [`Walk`] for how the recursive
    /// shape (in-order `offset` cursor, pre-order span pushes, post-order
    /// closes) is preserved.
    fn collect(&mut self, root: &GreenNode, offset: &mut u32, in_type: bool) {
        let mut stack = vec![Walk::Enter(root.clone(), in_type)];
        while let Some(work) = stack.pop() {
            let (node, in_type) = match work {
                // A token records nothing: it only moves the document-order
                // cursor this index reads every span off.
                Walk::Advance(length) => {
                    *offset += length;
                    continue;
                }
                // A type-syntax subtree's end is likewise only known after
                // its children: the span closes here, post-order, exactly as
                // the recursive form closed it after its child loop.
                Walk::CloseTypeSpan(start) => {
                    self.type_spans
                        .push(TextRange::new(start.into(), (*offset).into()));
                    continue;
                }
                Walk::Enter(node, in_type) => (node, in_type),
            };
            // A type production's facts come from the positioned view: its
            // absolute range is the span this walk records, and its `typeof`
            // operand and predicate subject are the value overrides. The view
            // answers those from the node start, so the walk itself no longer
            // re-derives them from the cursor or the kind table.
            if let Some(expr) = TypeExpr::at(NodeRef::new(&node, TextPosition::new(*offset))) {
                // A `typeof` operand is a value expression: it overrides the
                // enclosing type span and nothing below it opens one.
                if let Some(operand) = expr.typeof_operand_range() {
                    self.value_overrides.push(operand);
                    *offset += u32::from(node.text_len());
                    continue;
                }
                // A type predicate's subject (`x is Foo`) names a *value* —
                // the parameter or `this` — even though it sits inside the
                // enclosing return-type annotation; the predicate's type is
                // covered by its own type node.
                if let TypeExpr::Predicate(predicate) = &expr {
                    if let Some(subject) = predicate.subject() {
                        self.value_overrides.push(subject);
                    }
                    push_children(&mut stack, node.children(), in_type);
                    continue;
                }
                if expr.contributes_type_span() && !in_type {
                    // Pushed before the children so the cursor advances through
                    // them; the span itself is the view's absolute range.
                    self.type_spans.push(expr.range());
                    push_children(&mut stack, node.children(), true);
                    continue;
                }
            }
            // A class/struct header is parsed as a flat token run (the
            // reference grammar's declaration header); the declaration views
            // own its type-parameter and heritage shape. A class *expression*
            // has the same flat header (`const C = class extends Base
            // implements Iface { … }`), so it takes the same view path. The
            // header's spans are pushed before the body's, and the body is
            // then collected normally.
            if matches!(
                node.kind(),
                SyntaxKind::ClassDeclaration
                    | SyntaxKind::StructDeclaration
                    | SyntaxKind::ClassExpression
            ) {
                if let Some(spans) = header_type_spans(&node, *offset) {
                    self.type_spans.extend(spans);
                }
                push_children(&mut stack, node.children(), in_type);
                continue;
            }
            if node.kind().opens_type_namespace() && !in_type {
                // Pushed before the children so it pops after them: the span
                // opens at the cursor the node starts at and closes at the
                // cursor the subtree leaves behind.
                stack.push(Walk::CloseTypeSpan(*offset));
                push_children(&mut stack, node.children(), true);
                continue;
            }
            let children = node.children();
            // Reverse so the pre-order output order is unchanged: the pushes
            // below are then executed child by child in source order. A `new`
            // site needs no branch of its own here: a parsed `new C<T>()`
            // carries a real `TypeArguments` node (and a no-paren
            // `new C<T>;` an `ExpressionWithTypeArguments` wrapper), whose
            // child is `opens_type_namespace`'s
            // [`SyntaxKind::TypeArguments`] entry.
            let mut cursor = *offset + u32::from(node.text_len());
            for child in children.iter().rev() {
                let start = cursor - u32::from(child.text_len());
                cursor = start;
                push_element(&mut stack, child.clone(), in_type);
            }
        }
    }
}

/// One step of [`NamespaceIndex::collect`]'s work stack.
///
/// The recursive walk this replaced used the call stack for three separate
/// things at once, and each has a work item here so the observable output —
/// the `offset` cursor, the order spans enter the two vectors — is unchanged:
///
/// * **descent**, in document order: [`Walk::Enter`] for a node and
///   [`Walk::Advance`] for a token;
/// * **skipping** a subtree that records nothing (a `typeof` operand): the
///   same [`Walk::Advance`] over the subtree's own length rather than a
///   descent, which is what the recursive `advance_element` summed to;
/// * **deferred closes**, the actions the recursive form performed *after* a
///   child loop: [`Walk::CloseTypeSpan`]. It is pushed before the subtree it
///   closes so it pops after it, which is what keeps the cursor's value at that
///   point — and therefore the span — byte-identical.
enum Walk {
    /// Enter `node`, whose first token is the cursor's current position.
    /// `in_type` is the recursive form's `in_type` argument.
    Enter(GreenNode, bool),
    /// Advance the cursor by `length` bytes without recording anything.
    Advance(u32),
    /// Post-order: push the type span that opened at `start` and closes at the
    /// cursor's value once this item runs.
    CloseTypeSpan(u32),
}

/// Push `element` as one unit of work: a node to enter with `in_type`, or a
/// token to advance the cursor over.
fn push_element(stack: &mut Vec<Walk>, element: GreenElement<'_>, in_type: bool) {
    match element {
        GreenElement::Node(node) => stack.push(Walk::Enter(node, in_type)),
        GreenElement::Token(token) => stack.push(Walk::Advance(u32::from(token.text_len()))),
    }
}

/// Push `children` in reverse, so popping the stack visits them in document
/// order.
fn push_children(stack: &mut Vec<Walk>, children: Children<'_>, in_type: bool) {
    for child in children.into_iter().rev() {
        push_element(stack, child, in_type);
    }
}

/// The type-syntax spans of a class/struct/class-expression header.
///
/// The parser keeps these headers as one flat token run, so the index asks the
/// declaration views for the structured facts instead of re-scanning the run:
/// [`TypeParamList`] for the `<…>` group and [`HeritageEntry`] for each
/// `extends`/`implements` clause entry. The views own the token walk; this
/// function only decides which of their facts are type syntax:
///
/// * a complete type-parameter list is one type span;
/// * an `extends` entry contributes only its `<…>` type-argument groups — the
///   callee is a value (see [`HeritageEntry::type_argument_ranges`]);
/// * the `implements` clause contributes one span from its first target token
///   to its last, the historical shape (identifiers inside it are types).
///
/// A header whose `<` never closes contributes no header span at all: the
/// recovered tail is not trustworthy type syntax, and the historical reader
/// stopped there too. A class expression's anonymous list (`class<T>`) goes
/// through [`ClassExpression::type_parameters`], which accepts a header that
/// opens the list before naming anything.
fn header_type_spans(node: &GreenNode, start: u32) -> Option<Vec<TextRange>> {
    let node_ref = NodeRef::new(node, TextPosition::new(start));
    match node.kind() {
        SyntaxKind::ClassDeclaration | SyntaxKind::StructDeclaration => {
            let decl = ContainerDecl::cast(node_ref)?;
            Some(header_spans(decl.header_type_parameters(), decl.heritage()))
        }
        SyntaxKind::ClassExpression => {
            let decl = ClassExpression::cast(node_ref)?;
            Some(header_spans(decl.type_parameters(), decl.heritage()))
        }
        _ => None,
    }
}

fn header_spans(params: TypeParamList, heritage: Vec<HeritageEntry>) -> Vec<TextRange> {
    let mut spans = Vec::new();
    if !params.is_empty() {
        if !params.is_closed() {
            return spans;
        }
        if let Some(range) = params.range() {
            spans.push(range);
        }
    }
    let mut implements: Option<TextRange> = None;
    for entry in heritage {
        match entry.relation() {
            HeritageRelation::Extends => spans.extend(entry.type_argument_ranges()),
            HeritageRelation::Implements => {
                let range = entry.range();
                if range.is_empty() {
                    continue;
                }
                implements = Some(match implements {
                    Some(previous) => TextRange::new(previous.start(), range.end()),
                    None => range,
                });
            }
        }
    }
    if let Some(range) = implements {
        spans.push(range);
    }
    spans
}

/// Drop every span contained in an earlier one, leaving disjoint spans that
/// cover exactly the same offsets.
fn outermost(mut spans: Vec<TextRange>) -> Vec<TextRange> {
    let mut out: Vec<TextRange> = Vec::with_capacity(spans.len());
    for span in spans.drain(..) {
        if out
            .last()
            .is_some_and(|last| span.end() <= last.end() && last.start() <= span.start())
        {
            continue;
        }
        out.push(span);
    }
    out
}

/// Whether the disjoint, start-sorted `spans` contain `offset`.
fn contains(spans: &[TextRange], offset: u32) -> bool {
    let candidate = spans.partition_point(|span| u32::from(span.start()) <= offset);
    candidate
        .checked_sub(1)
        .map(|index| spans[index])
        .is_some_and(|span| offset < u32::from(span.end()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{TokenKind, parse};
    use std::thread;

    /// The inputs the two walks are compared on: every shape the production
    /// tests above exercise, the damaged headers the index must stay total
    /// on, real-shaped ArkTS declarations, and the nested-construct shapes
    /// whose spans depend on the in-order `offset` cursor.
    ///
    /// A walk that got the cursor, the pre-order push order or a post-order
    /// close wrong disagrees with the reference on at least one entry here;
    /// [`the_iterative_walk_agrees_with_the_recursive_reference`] asserts the
    /// comparison, and [`CORPUS_SIZE`] pins the count so the corpus cannot
    /// quietly shrink.
    const CORPUS: &[&str] = &[
        // Annotations, parameters, bounds, predicates, operators.
        "type R = number;\nfunction f<T extends R = R>(x: T): R {\n  return x;\n}\n",
        "const s = 1;\ntype Q = typeof s;\ntype K = keyof typeof s;\n",
        "class Foo {}\nfunction f(x: unknown): x is Foo {\n  return x;\n}\n",
        "class Foo {}\nfunction f(x: unknown): asserts x is Foo {}\n",
        "function f(x: unknown): this is Foo {}\n",
        "function f(x: unknown): asserts this is Foo {}\n",
        "type P = typeof (x + y);\n",
        "type Q = keyof typeof a.b.c;\n",
        "type R = typeof x as unknown as typeof y;\n",
        "type S = { [K in typeof key]: typeof value };\n",
        "type T = typeof import('mod');\n",
        // Heritage and constructor type arguments.
        "class C<T extends Bound = Bound> extends Base<T> implements Iface<T> {}\n",
        "class D extends mixin(Base) {}\n",
        "class E extends Base implements Iface {}\n",
        "class F extends (Base) {}\n",
        "let a = new Map<Key, Value>();\n",
        "let b = id<Key>(1);\n",
        "let nested = new outer.Map<Key, Array<Value>>();\n",
        "const T = 1;\nconst C = class<T> extends Box<T> { v!: T };\n",
        "const C = class<T extends Bound = Bound> extends Base<T> implements Iface<T> {};\n",
        "class Box<T> extends Base<T> { v!: T }\n",
        "const C = class extends Base implements Iface {};\n",
        "const D = class implements Iface {};\n",
        "interface I { a: number; }\nlet x: I;\nclass C { m(): I { return 0 as I; } }\n",
        "const key = 1;\nlet v = key as number;\nlet w = f<number>(key);\nfunction g({ [key]: value }) {\n  return value;\n}\n",
        "class E {\n  field: Local = value;\n  m(): Local { return value; }\n}\n",
        // Damaged and truncated headers (the index must stay total).
        "class C<T",
        "class C<T extends",
        "class C extends",
        "class C implements",
        "class C<>",
        "class C<T>>",
        "class {",
        "class",
        "let a = new C<",
        "let a = new C<>",
        "let a = new C<B;",
        "function f(x: unknown): x is {",
        "function f(x: unknown): asserts x",
        "function f(x: unknown): x is",
        "class C<T = { a: number }> extends D {}",
        "class C<T> extends Array<Array<T>> {}",
        "class<T>",
        "class<T extends",
        "class<T = {",
        "const C = class<T>",
        "const C = class<T> extends Base<",
        "const C = class<T extends U, U = T> extends Base {}",
        "let m = new Map<string, Array<Local>>();",
        "class C extends Base<",
        "class C extends Base<T",
        "class C extends <",
        "class C extends (",
        "class C extends )",
        "class C extends <>",
        "class C extends >>",
        "class C extends a < b {}",
        "class C extends (a) < b {}",
        "class C extends mixin({ a: 1 })<T> {}",
        "class C extends Map<string, Array<Local> {}",
        "class C extends A<B<C<D>> {}",
        "class C extends A<B>C> {}",
        "abstract class C extends",
        "function f() { class C extends Base {",
        "type A = typeof",
        "function f(x: unknown): x is asserts",
        // A real-shaped ArkTS component.
        "@Entry\n@Component\nstruct Index {\n  @State items: Item[] = [];\n  build() {\n    Column({ space: 8 }) {\n      ForEach(this.items, (item: Item) => {\n        Text(item.label)\n      })\n    }\n    .width('100%')\n  }\n}\n",
        // Nested type syntax, so the `outermost` reduction has work to do.
        "type Deep = Array<Array<Array<Array<number>>>>;\n",
        "let deep: { a: { b: { c: Array<Map<string, number>> } } };\n",
        "type Union = A | B | C & { d: typeof e };\n",
        "type Cond<T> = T extends Array<infer U> ? U : typeof fallback;\n",
        "interface Nested { inner: { a: number; b(): typeof c; }; }\n",
    ];

    /// The number of entries in [`CORPUS`], pinned so a shrinking corpus is a
    /// test failure rather than a quieter comparison.
    const CORPUS_SIZE: usize = 72;

    /// The pre-change recursive walk, kept here as the reference the explicit
    /// work stack is measured against.
    ///
    /// A differential oracle is only worth what its independence is worth, so
    /// this keeps the *original* walk mechanics verbatim: the same early
    /// returns, the same in-order cursor, the same post-order closes, and the
    /// same `advance_element` helper the production walk replaced with the
    /// element's own `text_len`. Its type-production classification shares the
    /// positioned `TypeExpr` view so the two sides answer the same spans. It
    /// deliberately
    /// overflows on the deep chains
    /// [`the_iterative_walk_agrees_with_the_recursive_reference_on_deep_chains`]
    /// compares — that is the resource the fix removes — so that test runs it
    /// on an explicitly large thread.
    struct Recursive<'a> {
        index: &'a mut NamespaceIndex,
    }

    impl Recursive<'_> {
        /// One whole index through the recursive walk.
        fn index(green: &GreenNode) -> NamespaceIndex {
            let mut index = NamespaceIndex::default();
            let mut offset = 0u32;
            Recursive { index: &mut index }.collect(green, &mut offset, false);
            index.type_spans.sort_by_key(|span| span.start());
            index.value_overrides.sort_by_key(|span| span.start());
            index.type_spans = outermost(index.type_spans);
            index.value_overrides = outermost(index.value_overrides);
            index
        }

        fn collect(&mut self, node: &GreenNode, offset: &mut u32, in_type: bool) {
            if TypeExpr::cast(node).is_some_and(|view| view.is_typeof_operator()) {
                let children = node.children();
                if let Some(GreenElement::Token(operator)) = children.first() {
                    *offset += u32::from(operator.text_len());
                }
                let operand_start = *offset;
                for child in children.slice(1, children.len()) {
                    advance_element(child, offset);
                }
                self.index
                    .value_overrides
                    .push(TextRange::new(operand_start.into(), (*offset).into()));
                return;
            }
            if node.kind() == SyntaxKind::TypePredicate {
                self.collect_type_predicate(node, offset, in_type);
                return;
            }
            // The type-production classification is shared with production:
            // the positioned view owns it, while this reference keeps the
            // recursive walk mechanics. A `typeof`/predicate node was handled
            // above; `contributes_type_span` is false for both.
            if !in_type
                && let Some(expr) = TypeExpr::at(NodeRef::new(node, TextPosition::new(*offset)))
                && expr.contributes_type_span()
            {
                let start = *offset;
                for child in node.children() {
                    self.collect_element(child, offset, true);
                }
                self.index
                    .type_spans
                    .push(TextRange::new(start.into(), (*offset).into()));
                return;
            }
            if matches!(
                node.kind(),
                SyntaxKind::ClassDeclaration
                    | SyntaxKind::StructDeclaration
                    | SyntaxKind::ClassExpression
            ) {
                if let Some(spans) = header_type_spans(node, *offset) {
                    self.index.type_spans.extend(spans);
                }
                for child in node.children() {
                    self.collect_element(child, offset, in_type);
                }
                return;
            }
            let start = *offset;
            if node.kind().opens_type_namespace() && !in_type {
                for child in node.children() {
                    self.collect_element(child, offset, true);
                }
                self.index
                    .type_spans
                    .push(TextRange::new(start.into(), (*offset).into()));
                return;
            }
            let children = node.children();
            for (index, child) in children.iter().enumerate() {
                if let GreenElement::Token(token) = child
                    && token.text() == "new"
                    && let Some(span) = frozen_main::constructor_type_arguments(
                        children.slice(index + 1, children.len()),
                        *offset + u32::from(token.text_len()),
                    )
                {
                    self.index.type_spans.push(span);
                }
                self.collect_element(child, offset, in_type);
            }
        }

        fn collect_type_predicate(&mut self, node: &GreenNode, offset: &mut u32, in_type: bool) {
            let mut subject: Option<TextRange> = None;
            for child in node.children() {
                if subject.is_none()
                    && let GreenElement::Token(token) = child
                    && token.kind() == SyntaxKind::Token(TokenKind::Ident)
                    && !matches!(token.text(), "asserts" | "is")
                {
                    let start = *offset;
                    subject = Some(TextRange::new(
                        start.into(),
                        (start + u32::from(token.text_len())).into(),
                    ));
                }
                self.collect_element(child, offset, in_type);
            }
            if let Some(subject) = subject {
                self.index.value_overrides.push(subject);
            }
        }

        fn collect_element(&mut self, element: GreenElement<'_>, offset: &mut u32, in_type: bool) {
            match element {
                GreenElement::Node(node) => self.collect(&node, offset, in_type),
                GreenElement::Token(token) => *offset += u32::from(token.text_len()),
            }
        }
    }

    /// Advance over a subtree without recording anything, as the recursive
    /// reference did before a single `Walk::Advance` replaced it.
    fn advance_element(element: GreenElement<'_>, offset: &mut u32) {
        match element {
            GreenElement::Node(node) => {
                for child in node.children() {
                    advance_element(child, offset);
                }
            }
            GreenElement::Token(token) => *offset += u32::from(token.text_len()),
        }
    }

    /// Byte offset of the `occurrence`-th (0-based) whole-word `needle`.
    fn offset_of(source: &str, needle: &str, occurrence: usize) -> u32 {
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
        let bytes = source.as_bytes();
        let mut search = 0usize;
        let mut found = None;
        for _ in 0..=occurrence {
            let at = loop {
                let at = source[search..].find(needle).expect("needle present") + search;
                let end = at + needle.len();
                let left = at == 0 || !is_word(bytes[at - 1]);
                let right = end == bytes.len() || !is_word(bytes[end]);
                if left && right {
                    break at;
                }
                search = at + 1;
            };
            found = Some(at);
            search = at + needle.len();
        }
        found.expect("occurrence tracked") as u32
    }

    /// The namespace of the `occurrence`-th whole-word `needle`.
    fn namespace_in(source: &str, needle: &str, occurrence: usize) -> Namespace {
        let index = NamespaceIndex::build(&parse(source).green);
        index.namespace_at(TextPosition::new(offset_of(source, needle, occurrence)))
    }

    #[test]
    fn annotations_parameters_and_bounds_are_type_occurrences() {
        let source = "type R = number;\nfunction f<T extends R = R>(x: T): R {\n  return x;\n}\n";
        // The type alias's own name and its right-hand side.
        assert_eq!(namespace_in(source, "R", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "number", 0), Namespace::Type);
        // The type parameter's name, its constraint, and its default.
        assert_eq!(namespace_in(source, "T", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "R", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "R", 2), Namespace::Type);
        // A parameter annotation and a return type annotation.
        assert_eq!(namespace_in(source, "T", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "R", 3), Namespace::Type);
        // The parameter name and the body expression stay values.
        assert_eq!(namespace_in(source, "x", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "x", 1), Namespace::Value);
    }

    #[test]
    fn expressions_assertions_and_computed_keys_stay_values() {
        let source = "const key = 1;\nlet v = key as number;\nlet w = f<number>(key);\nfunction g({ [key]: value }) {\n  return value;\n}\n";
        // The declared name, the assertion's operand, a call argument, and a
        // computed pattern key are all value positions.
        assert_eq!(namespace_in(source, "key", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "key", 1), Namespace::Value);
        assert_eq!(namespace_in(source, "key", 2), Namespace::Value);
        assert_eq!(namespace_in(source, "key", 3), Namespace::Value);
        // The assertion's type and the call's type argument are type
        // positions; the pattern's leaf target is a value.
        assert_eq!(namespace_in(source, "number", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "number", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "value", 0), Namespace::Value);
    }

    #[test]
    fn typeof_operands_are_value_occurrences() {
        let source = "const s = 1;\ntype Q = typeof s;\ntype K = keyof typeof s;\n";
        // `typeof s` names the value `s`, in both the plain and the nested
        // operator shape.
        assert_eq!(namespace_in(source, "s", 1), Namespace::Value);
        assert_eq!(namespace_in(source, "s", 2), Namespace::Value);
        // The alias names stay type occurrences.
        assert_eq!(namespace_in(source, "Q", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "K", 0), Namespace::Type);
    }

    #[test]
    fn type_predicate_subjects_are_value_occurrences() {
        let source = "class Foo {}\nfunction f(x: unknown): x is Foo {\n  return x;\n}\n";
        // The predicate's subject names the value parameter; its type is type
        // syntax.
        assert_eq!(namespace_in(source, "x", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "x", 1), Namespace::Value);
        assert_eq!(namespace_in(source, "x", 2), Namespace::Value);
        assert_eq!(namespace_in(source, "Foo", 1), Namespace::Type);

        // The `asserts` form has the same subject shape.
        let source = "class Foo {}\nfunction f(x: unknown): asserts x is Foo {}\n";
        assert_eq!(namespace_in(source, "x", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "x", 1), Namespace::Value);
        assert_eq!(namespace_in(source, "Foo", 1), Namespace::Type);
    }

    #[test]
    fn class_headers_and_constructor_type_arguments_are_type_occurrences() {
        let source = "class C<T extends Bound = Bound> extends Base<T> implements Iface<T> {}\n";
        // The class name is a value; its type-parameter list and its
        // `implements` clause are type syntax.
        assert_eq!(namespace_in(source, "C", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "T", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Bound", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Bound", 1), Namespace::Type);
        // The heritage clause is an *expression*: its callee is a value
        // occurrence (the reference resolves a value there and leaves a
        // type-only name unresolved), while its type arguments stay types.
        assert_eq!(namespace_in(source, "Base", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "T", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "Iface", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "T", 2), Namespace::Type);

        // An expression heritage (`extends mixin(Base)`) is a value.
        let source = "class D extends mixin(Base) {}\n";
        assert_eq!(namespace_in(source, "mixin", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Base", 0), Namespace::Value);

        // A lone heritage name is a value occurrence whatever it names, and a
        // parenthesised operand keeps its own classification.
        let source = "class E extends Base implements Iface {}\n";
        assert_eq!(namespace_in(source, "Base", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Iface", 0), Namespace::Type);
        let source = "class F extends (Base) {}\n";
        assert_eq!(namespace_in(source, "Base", 0), Namespace::Value);

        // A constructor's type arguments are type syntax even though the
        // surrounding `new` expression is a value.
        let source = "let a = new Map<Key, Value>();\n";
        assert_eq!(namespace_in(source, "Map", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Key", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Value", 0), Namespace::Type);
        let source = "let b = id<Key>(1);\n";
        assert_eq!(namespace_in(source, "id", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Key", 0), Namespace::Type);

        // A class *body* keeps its own annotations and values.
        let source = "class E {\n  field: Local = value;\n  m(): Local { return value; }\n}\n";
        assert_eq!(namespace_in(source, "field", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Local", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "value", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Local", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "value", 1), Namespace::Value);
    }

    #[test]
    fn constructor_type_arguments_are_type_occurrences_from_the_cst_node() {
        // The constructor's type arguments arrive as a real `TypeArguments`
        // *node* inside the `NewExpression` — not as a flat token run — and
        // the declarations after the statement stay outside it. Until the
        // parser stopped absorbing the rest of the scope into a generic-`new`
        // declaration, this source had no `TypeArguments` node at all and the
        // index read the group off the surrounding token run instead.
        let source = concat!(
            "let cache = new Map<Key, Value>();\n",
            "let after = 1;\n",
            "return after;\n",
        );
        let tree = parse(source).green;
        assert!(
            tree.contains_node(SyntaxKind::TypeArguments),
            "the group must be a node, not a flat token run"
        );
        // The declaration node ends at its own `;`: the type arguments are
        // inside it and the statements after it are siblings.
        let declaration = tree
            .children()
            .iter()
            .find_map(|child| match child {
                GreenElement::Node(node) if node.kind() == SyntaxKind::VariableDeclaration => {
                    Some(node.text())
                }
                _ => None,
            })
            .expect("the declaration node");
        assert_eq!(declaration, "let cache = new Map<Key, Value>();");
        assert_eq!(namespace_in(source, "cache", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Map", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Key", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Value", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "after", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "after", 1), Namespace::Value);

        // Nested generics and a qualified callee keep the same reading.
        let source = "let nested = new outer.Map<Key, Array<Value>>();\n";
        assert!(parse(source).green.contains_node(SyntaxKind::TypeArguments));
        assert_eq!(namespace_in(source, "outer", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Map", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Key", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Array", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Value", 0), Namespace::Type);
    }

    /// The `new` type-argument shapes the old flat-region fallback existed for.
    ///
    /// A parsed `new C<T>()` carries a real `TypeArguments` node, and a no-paren
    /// `new C<T>;` an `ExpressionWithTypeArguments` wrapper; both are ordinary
    /// `opens_type_namespace` descendants. A class header is one flat token run,
    /// but the declaration view answers its `extends` type arguments, so no
    /// production path scans raw tokens after a `new` keyword any more (the
    /// fallback was removed in this batch). The comparison and truncated shapes
    /// below are the ones the reference does **not** read as type arguments:
    /// `new C<T>[]`/`new C<T>!` parse `<` as a comparison operator (TS 4.9.5,
    /// measured), and a `<` that never closes declares nothing.
    #[test]
    fn constructor_type_arguments_come_from_typed_views_not_a_flat_fallback() {
        // The normal node shape.
        let source = "let a = new Map<Key, Value>();";
        assert!(parse(source).green.contains_node(SyntaxKind::TypeArguments));
        assert_eq!(namespace_in(source, "Key", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Value", 0), Namespace::Type);
        // The no-argument-list wrapper.
        let source = "let a = new C<T>;";
        assert!(parse(source).green.contains_node(SyntaxKind::TypeArguments));
        assert_eq!(namespace_in(source, "T", 0), Namespace::Type);
        // A flat class header: the typed heritage entry, not the removed
        // token fallback, answers `B<T>`'s group.
        let source = "class C extends new B<T> {}";
        assert!(!parse(source).green.contains_node(SyntaxKind::TypeArguments));
        assert_eq!(namespace_in(source, "T", 0), Namespace::Type);
        // Both clauses, a generic callee and a generic class header together.
        let source = "class C<T> extends new B<U> implements I<T> {}";
        assert_eq!(namespace_in(source, "T", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "U", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "I", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "T", 1), Namespace::Type);
        // `<` as a comparison, not a type-argument list.
        for (source, needle) in [
            ("let a = new C<T>[];", "T"),
            ("let a = new C<T>!;", "T"),
            ("let a = new C<B;", "B"),
        ] {
            assert!(
                !parse(source).green.contains_node(SyntaxKind::TypeArguments),
                "{source}"
            );
            assert_eq!(
                namespace_in(source, needle, 0),
                Namespace::Value,
                "{source}"
            );
        }
        // A group that never closes contributes no span.
        let source = "let a = new C<";
        assert_eq!(namespace_in(source, "C", 0), Namespace::Value);
    }

    #[test]
    fn anonymous_generic_headers_keep_their_type_parameters() {
        // An anonymous generic header has no declaration name: the name search
        // must not read the first type parameter as one, or the whole `<T>`
        // list falls outside the type namespace and the parameter declaration
        // becomes a *value* occurrence that joins a same-named value's
        // occurrence set (roadmap R0 `R0-OCCURRENCE-SCOPE`).
        let source = "const T = 1;\nconst C = class<T> extends Box<T> { v!: T };\n";
        assert_eq!(namespace_in(source, "T", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "T", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "T", 2), Namespace::Type);
        assert_eq!(namespace_in(source, "T", 3), Namespace::Type);
        assert_eq!(namespace_in(source, "Box", 0), Namespace::Value);

        // The list opens at the keyword even when it carries a constraint or
        // a default, and the heritage clauses after it are still found.
        let source =
            "const C = class<T extends Bound = Bound> extends Base<T> implements Iface<T> {};\n";
        assert_eq!(namespace_in(source, "T", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Bound", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Bound", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "Base", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "T", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "Iface", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "T", 2), Namespace::Type);

        // A *named* generic header keeps both: the name is the first
        // significant token, the list the one after it.
        let source = "class Box<T> extends Base<T> { v!: T }\n";
        assert_eq!(namespace_in(source, "Box", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "T", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "Base", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "T", 1), Namespace::Type);
        assert_eq!(namespace_in(source, "T", 2), Namespace::Type);

        // An anonymous header with no type parameters is unchanged: neither
        // `extends` nor `implements` is a name, so the clauses are found.
        let source = "const C = class extends Base implements Iface {};\n";
        assert_eq!(namespace_in(source, "Base", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "Iface", 0), Namespace::Type);
        let source = "const D = class implements Iface {};\n";
        assert_eq!(namespace_in(source, "Iface", 0), Namespace::Type);
    }

    #[test]
    fn damaged_headers_classify_deterministically_without_panicking() {
        // Every shape here is truncated or malformed on purpose: the index
        // must stay total, and two builds of one tree must agree.
        for source in [
            "class C<T",
            "class C<T extends",
            "class C extends",
            "class C implements",
            "class C<>",
            "class C<T>>",
            "class {",
            "class",
            "let a = new C<",
            "let a = new C<>",
            "let a = new C<B;",
            "function f(x: unknown): x is {",
            "function f(x: unknown): asserts x",
            "function f(x: unknown): x is",
            "class C<T = { a: number }> extends D {}",
            "class C<T> extends Array<Array<T>> {}",
            // Anonymous generic headers: the list starts at the keyword, so
            // the truncated shapes it can meet must stay total too.
            "class<T>",
            "class<T extends",
            "class<T = {",
            "const C = class<T>",
            "const C = class<T> extends Base<",
            "const C = class<T extends U, U = T> extends Base {}",
            "let m = new Map<string, Array<Local>>();",
            // The heritage clause's type-argument scan reads the same flat
            // tokens, so the truncated shapes it can meet must stay total.
            "class C extends Base<",
            "class C extends Base<T",
            "class C extends <",
            "class C extends (",
            "class C extends )",
            "class C extends <>",
            "class C extends >>",
            "class C extends a < b {}",
            "class C extends (a) < b {}",
            "class C extends mixin({ a: 1 })<T> {}",
            "class C extends Map<string, Array<Local> {}",
            "class C extends A<B<C<D>> {}",
            "class C extends A<B>C> {}",
            "abstract class C extends",
            "function f() { class C extends Base {",
        ] {
            let parsed = parse(source);
            let first = NamespaceIndex::build(&parsed.green);
            let second = NamespaceIndex::build(&parsed.green);
            assert_eq!(first, second, "rebuilding {source:?} must agree");
            for offset in 0..source.len() as u32 {
                let _ = first.namespace_at(TextPosition::new(offset));
            }
        }
    }

    #[test]
    fn interface_bodies_and_type_annotations_are_type_occurrences() {
        let source =
            "interface I { a: number; }\nlet x: I;\nclass C { m(): I { return 0 as I; } }\n";
        assert_eq!(namespace_in(source, "I", 0), Namespace::Type);
        assert_eq!(namespace_in(source, "I", 1), Namespace::Type);
        // A method return type and an assertion position inside a class.
        assert_eq!(namespace_in(source, "I", 2), Namespace::Type);
        assert_eq!(namespace_in(source, "I", 3), Namespace::Type);
        // The class *name* is a value-space declaration (the class symbol
        // itself knows both spaces).
        assert_eq!(namespace_in(source, "C", 0), Namespace::Value);
        assert_eq!(namespace_in(source, "x", 0), Namespace::Value);
    }

    #[test]
    fn the_iterative_walk_agrees_with_the_recursive_reference() {
        assert_eq!(
            CORPUS.len(),
            CORPUS_SIZE,
            "the differential corpus changed size"
        );
        for source in CORPUS {
            let green = parse(source).green;
            assert_eq!(
                NamespaceIndex::build(&green),
                Recursive::index(&green),
                "the two walks must agree on {source:?}"
            );
        }
    }

    #[test]
    fn the_iterative_walk_agrees_with_the_recursive_reference_on_deep_chains() {
        // The chains `uncharged_chains_stay_shallow` forbids the parser
        // budget from refusing: legal source whose CST nests once per token.
        // The reference walk needs a stack proportional to the chain, so the
        // comparison runs on an explicitly large thread — the iterative walk
        // on the same thread proves nothing about the 2 MiB worker stack,
        // which `tests/syntax/deep_nesting.rs` covers through the real query
        // entry points.
        let shapes: [(&str, String); 4] = [
            ("member", format!("let x = a{};", ".b".repeat(20_000))),
            ("callchain", format!("let x = f(){};", "()".repeat(20_000))),
            ("binary", format!("let x = {}1;", "1+".repeat(20_000))),
            (
                "keyword",
                format!("let x: {}number;", "keyof ".repeat(20_000)),
            ),
        ];
        for (shape, source) in shapes {
            let (recursive, iterative) = thread::Builder::new()
                .stack_size(128 * 1024 * 1024)
                .spawn(move || {
                    let green = parse(&source).green;
                    (Recursive::index(&green), NamespaceIndex::build(&green))
                })
                .expect("spawn comparison thread")
                .join()
                .expect("comparison thread must return, not abort");
            assert_eq!(recursive, iterative, "the two walks must agree on {shape}");
        }
    }

    #[test]
    fn uncharged_chains_stay_shallow() {
        // The premise of the test above, and the reason the index walk needed
        // a fix at all: these chains cost the parser no budget unit, so the
        // 128-unit budget refuses none of them.
        for (shape, source) in [
            ("member", format!("let x = a{};", ".b".repeat(20_000))),
            ("callchain", format!("let x = f(){};", "()".repeat(20_000))),
        ] {
            let output = parse(&source);
            assert!(
                output.errors.is_empty(),
                "{shape} must parse silently, got {:?}",
                output.errors
            );
            assert!(chain_depth(&output.green) > 10_000, "{shape} is deep");
        }
    }

    /// The height of a green tree, computed iteratively.
    fn chain_depth(root: &GreenNode) -> usize {
        let mut deepest = 0usize;
        let mut stack: Vec<(GreenNode, usize)> = vec![(root.clone(), 1usize)];
        while let Some((node, depth)) = stack.pop() {
            deepest = deepest.max(depth);
            for child in node.children() {
                if let GreenElement::Node(child) = child {
                    stack.push((child, depth + 1));
                }
            }
        }
        deepest
    }
    /// The **current main** `NamespaceIndex` construction, frozen verbatim before
    /// the typed-view migration. The differential oracle
    /// compares this with [`NamespaceIndex::build`] over the shape matrix and the
    /// corpus, so a view projection that changes a span (or occurrence) fails.
    ///
    /// Only the changed projections are frozen here — the header, `typeof` and
    /// predicate reads. The walk mechanics (`Walk`, `push_element`,
    /// `push_children`) are shared with production because they did not change and
    /// the `Recursive` reference above already pins them; the `new` fallback is
    /// copied whole because it stays on both sides unchanged.
    mod frozen_main {
        use super::*;

        /// The pre-view work item, kept with its deferred closes so the frozen
        /// walk does not depend on the production enum's shape.
        enum FrozenWalk {
            Enter(GreenNode, bool),
            Advance(u32),
            CloseTypeSpan(u32),
            CloseValueOverride(u32),
            PushOverride(TextRange),
            PushSpan(TextRange),
        }

        fn frozen_push_element(
            stack: &mut Vec<FrozenWalk>,
            element: GreenElement<'_>,
            in_type: bool,
        ) {
            match element {
                GreenElement::Node(node) => stack.push(FrozenWalk::Enter(node, in_type)),
                GreenElement::Token(token) => {
                    stack.push(FrozenWalk::Advance(u32::from(token.text_len())));
                }
            }
        }

        fn frozen_push_children(
            stack: &mut Vec<FrozenWalk>,
            children: Children<'_>,
            in_type: bool,
        ) {
            for child in children.into_iter().rev() {
                frozen_push_element(stack, child, in_type);
            }
        }

        /// The pre-migration kind table: production no longer consults the
        /// type entries (the positioned `TypeExpr` view owns them), so the
        /// frozen walk keeps the old set locally.
        fn frozen_opens_type_namespace(kind: SyntaxKind) -> bool {
            matches!(
                kind,
                SyntaxKind::TypeAnnotation
                    | SyntaxKind::TypeParameterList
                    | SyntaxKind::TypeParameter
                    | SyntaxKind::TypeAliasDeclaration
                    | SyntaxKind::InterfaceDeclaration
                    | SyntaxKind::AnnotationDeclaration
                    | SyntaxKind::TypeReference
                    | SyntaxKind::QualifiedType
                    | SyntaxKind::GenericType
                    | SyntaxKind::ArrayType
                    | SyntaxKind::IndexedAccessType
                    | SyntaxKind::TupleType
                    | SyntaxKind::UnionType
                    | SyntaxKind::IntersectionType
                    | SyntaxKind::FunctionType
                    | SyntaxKind::ConstructorType
                    | SyntaxKind::ThisType
                    | SyntaxKind::ParenthesizedType
                    | SyntaxKind::LiteralType
                    | SyntaxKind::TemplateLiteralType
                    | SyntaxKind::TypeLiteral
                    | SyntaxKind::ConditionalType
                    | SyntaxKind::MappedType
                    | SyntaxKind::ImportType
                    | SyntaxKind::InferType
                    | SyntaxKind::TypeArguments
            )
        }

        impl NamespaceIndex {
            fn frozen_main_collect(&mut self, root: &GreenNode, offset: &mut u32, in_type: bool) {
                let mut stack = vec![FrozenWalk::Enter(root.clone(), in_type)];
                while let Some(work) = stack.pop() {
                    let (node, in_type) = match work {
                        // A token records nothing: it only moves the document-order
                        // cursor this index reads every span off.
                        FrozenWalk::Advance(length) => {
                            *offset += length;
                            continue;
                        }
                        // The `typeof` operand's end is only known once its whole
                        // subtree has been skipped, so the close is a deferred action.
                        FrozenWalk::CloseValueOverride(start) => {
                            self.value_overrides
                                .push(TextRange::new(start.into(), (*offset).into()));
                            continue;
                        }
                        // A type-syntax subtree's end is likewise only known after
                        // its children: the span closes here, post-order, exactly as
                        // the recursive form closed it after its child loop.
                        FrozenWalk::CloseTypeSpan(start) => {
                            self.type_spans
                                .push(TextRange::new(start.into(), (*offset).into()));
                            continue;
                        }
                        FrozenWalk::PushOverride(subject) => {
                            self.value_overrides.push(subject);
                            continue;
                        }
                        FrozenWalk::PushSpan(span) => {
                            self.type_spans.push(span);
                            continue;
                        }
                        FrozenWalk::Enter(node, in_type) => (node, in_type),
                    };
                    // A type operator whose operator is `typeof` carries a value
                    // expression: its operand is a value override, and nothing below
                    // it opens a type span.
                    if is_typeof_operator(&node) {
                        let children = node.children();
                        if let Some(GreenElement::Token(operator)) = children.first() {
                            *offset += u32::from(operator.text_len());
                        }
                        // The operand's start is the cursor now, past the operator;
                        // its end is whatever the cursor is once the operand has been
                        // skipped, so the push is deferred behind those skips.
                        stack.push(FrozenWalk::CloseValueOverride(*offset));
                        for child in children.slice(1, children.len()).into_iter().rev() {
                            stack.push(FrozenWalk::Advance(u32::from(child.text_len())));
                        }
                        continue;
                    }
                    // A type predicate's subject (`x is Foo`) names a *value* — the
                    // parameter or `this` — even though it sits inside the enclosing
                    // return-type annotation; the predicate's type is covered by its
                    // own type node. The subject's span is read off the children's
                    // lengths up front and pushed *after* them, the order the
                    // recursive form recorded it in.
                    if node.kind() == SyntaxKind::TypePredicate {
                        let children = node.children();
                        if let Some(subject) = type_predicate_subject(children.clone(), *offset) {
                            stack.push(FrozenWalk::PushOverride(subject));
                        }
                        frozen_push_children(&mut stack, children.clone(), in_type);
                        continue;
                    }
                    // A class/struct header is parsed as a flat token run (the
                    // reference grammar's declaration header), so its type-parameter
                    // list and heritage clauses open no node of their own: this index
                    // reads them off the tokens. A class *expression* has the same
                    // flat header (`const C = class extends Base implements Iface
                    // { … }`), so it takes the same structured path rather than
                    // falling through to the `new`-expression fallback below. The
                    // header's spans are pushed before the body's, and the body is
                    // then collected normally.
                    if matches!(
                        node.kind(),
                        SyntaxKind::ClassDeclaration
                            | SyntaxKind::StructDeclaration
                            | SyntaxKind::ClassExpression
                    ) {
                        let children = node.children();
                        let mut header: Vec<HeaderToken<'_>> = Vec::with_capacity(children.len());
                        let mut cursor = *offset;
                        for child in children.clone() {
                            let length = u32::from(child.text_len());
                            if let GreenElement::Token(token) = child {
                                header.push(HeaderToken {
                                    kind: token.kind(),
                                    text: token.text(),
                                    start: cursor,
                                    length,
                                });
                            }
                            cursor += length;
                        }
                        self.type_spans
                            .extend(class_header_type_spans(&header, cursor));
                        frozen_push_children(&mut stack, children.clone(), in_type);
                        continue;
                    }
                    if frozen_opens_type_namespace(node.kind()) && !in_type {
                        // Pushed before the children so it pops after them: the span
                        // opens at the cursor the node starts at and closes at the
                        // cursor the subtree leaves behind.
                        stack.push(FrozenWalk::CloseTypeSpan(*offset));
                        frozen_push_children(&mut stack, node.children(), true);
                        continue;
                    }
                    let children = node.children();
                    // Reverse so the pre-order output order is unchanged: the pushes
                    // below are then executed child by child in source order, each
                    // `new` type-argument span immediately before the child it
                    // belongs to.
                    let mut cursor = *offset + u32::from(node.text_len());
                    for (index, child) in children.iter().enumerate().rev() {
                        let start = cursor - u32::from(child.text_len());
                        cursor = start;
                        frozen_push_element(&mut stack, child.clone(), in_type);
                        if let GreenElement::Token(token) = child
                            && token.text() == "new"
                            && let Some(span) = constructor_type_arguments(
                                children.slice(index + 1, children.len()),
                                start + u32::from(token.text_len()),
                            )
                        {
                            // `new C<T>()`: the constructor's type arguments are type
                            // syntax even though the flat `new` expression around them
                            // is a value.
                            stack.push(FrozenWalk::PushSpan(span));
                        }
                    }
                }
            }
        }

        pub(super) fn build(green: &GreenNode) -> NamespaceIndex {
            let mut index = NamespaceIndex::default();
            let mut offset = 0u32;
            index.frozen_main_collect(green, &mut offset, false);
            index.type_spans.sort_by_key(|span| span.start());
            index.value_overrides.sort_by_key(|span| span.start());
            index.type_spans = outermost(index.type_spans);
            index.value_overrides = outermost(index.value_overrides);
            index
        }

        /// The subject of a type predicate (`x` in `x is Foo`, `this` in
        /// `this is Foo`): the first non-trivia `Ident` token of `children` that is
        /// neither `asserts` nor `is`. `start` is the cursor's value at the node.
        fn type_predicate_subject(children: Children<'_>, start: u32) -> Option<TextRange> {
            let mut cursor = start;
            for child in children {
                let length = u32::from(child.text_len());
                if let GreenElement::Token(token) = child
                    && token.kind() == SyntaxKind::Token(TokenKind::Ident)
                    && !matches!(token.text(), "asserts" | "is")
                {
                    return Some(TextRange::new(cursor.into(), (cursor + length).into()));
                }
                cursor += length;
            }
            None
        }

        /// Whether `node` is a `typeof` type operator (`type A = typeof value`), whose
        /// operand is a value expression rather than type syntax.
        fn is_typeof_operator(node: &GreenNode) -> bool {
            node.kind() == SyntaxKind::TypeOperator
                && matches!(
                    node.children().first(),
                    Some(GreenElement::Token(token)) if token.text() == "typeof"
                )
        }

        /// One token of a class/struct declaration's flat header, with its offset.
        #[derive(Clone, Copy)]
        struct HeaderToken<'a> {
            kind: SyntaxKind,
            text: &'a str,
            start: u32,
            length: u32,
        }

        /// The type-syntax spans of a class/struct header, read off its tokens:
        /// the type-parameter list (`class C<T extends B = D>`), an `implements`
        /// clause, and the type arguments of an `extends` clause (whose callee stays a
        /// value, see [`extends_clause_type_spans`]). Everything from the body's
        /// opening brace on is body syntax and stays with the normal walk.
        ///
        /// The header's name is optional: an anonymous class expression begins
        /// straight at its heritage clause (`const C = class extends Base<Iface> { … }`,
        /// `const C = class implements Iface { … }`), and `extends`/`implements` are
        /// `Ident`-kind contextual keywords, so the name search below must not land on
        /// one. A *named* header is unaffected: its first identifier after the keyword
        /// is the name, not a clause keyword.
        fn class_header_type_spans(tokens: &[HeaderToken<'_>], end: u32) -> Vec<TextRange> {
            // The body brace pairs with the declaration's last `}`; scanning backwards
            // keeps a type-parameter default's `{ … }` from being mistaken for it.
            let mut depth = 0i32;
            let mut body = end;
            for token in tokens.iter().rev() {
                if token.kind == SyntaxKind::Token(TokenKind::LBrace) {
                    depth -= 1;
                    if depth == 0 {
                        body = token.start;
                        break;
                    }
                } else if token.kind == SyntaxKind::Token(TokenKind::RBrace) {
                    depth += 1;
                }
            }
            let Some(keyword) = tokens
                .iter()
                .position(|token| matches!(token.text, "class" | "struct"))
            else {
                return Vec::new();
            };
            // The declaration name, then — if present — the type-parameter list. A
            // heritage keyword names no declaration: reading an anonymous expression's
            // `extends` as the name made the type-parameter check look at `Base` and
            // pushed the whole clause out of the searches below, leaving the clause's
            // type syntax (`extends Base<Iface>`) in the value namespace. With no name
            // the scan starts at the keyword, where the heritage clauses are found.
            //
            // The name is the first *significant* token after the keyword, and only
            // when that token is an identifier. A header opening on `<` is an
            // anonymous generic (`const C = class<T> extends Base<T> { … }`,
            // `class<T> { … }`): the type-parameter list starts right at the keyword,
            // and searching forward for "the first identifier" instead read the
            // list's first parameter as the declaration's name — which left the whole
            // `<T>` list outside the type namespace, so the parameter declaration
            // became a *value* occurrence and joined a same-named value's occurrence
            // set (a rename that broke the code; see
            // `anonymous_generic_headers_keep_their_type_parameters`).
            let after_keyword = keyword + 1;
            let name = tokens[after_keyword..]
                .iter()
                .position(|token| !token.kind.is_trivia())
                .map(|offset| after_keyword + offset)
                .filter(|index| {
                    tokens[*index].kind == SyntaxKind::Token(TokenKind::Ident)
                        && !matches!(tokens[*index].text, "extends" | "implements")
                });
            let mut cursor = name.map_or(after_keyword, |name| name + 1);
            let mut spans = Vec::new();
            if let Some(open) = tokens
                .get(cursor)
                .filter(|token| token.kind == SyntaxKind::Token(TokenKind::Lt))
            {
                if let Some(close) = type_close(tokens, cursor) {
                    spans.push(TextRange::new(
                        open.start.into(),
                        tokens[close].end().into(),
                    ));
                    cursor = close + 1;
                } else {
                    return spans;
                }
            }
            // Heritage clauses: `extends <expression>` and `implements <type>, …`.
            let heritage = &tokens[cursor..];
            let implements_at = heritage
                .iter()
                .position(|token| token.text == "implements" && token.start < body);
            let header_end = implements_at
                .map(|index| heritage[index].start)
                .unwrap_or(body)
                .min(body);
            if let Some(extends) = heritage
                .iter()
                .position(|token| token.text == "extends" && token.start < header_end)
            {
                let clause: Vec<HeaderToken<'_>> = heritage[extends + 1..]
                    .iter()
                    .take_while(|token| token.start < header_end)
                    .copied()
                    .collect();
                spans.extend(extends_clause_type_spans(&clause));
            }
            if let Some(index) = implements_at {
                // The clause's significant tokens only: the header's trailing trivia is
                // not type syntax, and a keyword with no clause at all
                // (`const D = class implements {};`) must open no span.
                let clause: Vec<&HeaderToken<'_>> = heritage[index + 1..]
                    .iter()
                    .take_while(|token| token.start < body)
                    .filter(|token| !token.kind.is_trivia())
                    .collect();
                if let (Some(first), Some(last)) = (clause.first(), clause.last()) {
                    spans.push(TextRange::new(first.start.into(), last.end().into()));
                }
            }
            spans
        }

        /// The type-syntax spans of an `extends` clause.
        ///
        /// A class's heritage clause is an *expression*: its callee names the base
        /// constructor, so `class Derived extends Base` is a **value** occurrence of
        /// `Base`. The reference resolves a value there and merges the clause into
        /// that value's occurrence set (probed, DevEco `26.0.0.821` standardIndex.js:
        /// with `function Base() {}` / `const Base = class {}` / `var Base = function
        /// () {}` / a parameter `Base`, the heritage token joins the declaration's
        /// `references` and `highlight`). It does **not** merge a type-only name into
        /// its occurrence set — with `interface I …` / `type Base = …` the type keeps
        /// only its own declaration, so classifying those tokens as type occurrences
        /// made a rename of the type rewrite the clause. (The reference still *answers*
        /// the type for a `definition` request on such a token, with `references`
        /// equal to the token itself; a definition outside the occurrence set is not a
        /// shape this crate can express, so it answers nothing there — see
        /// `a_heritage_callee_is_a_value_occurrence_not_a_type_occurrence`.)
        ///
        /// The clause's *type arguments* are type syntax (`class C extends Array<T>`
        /// still binds the type parameter `T`), so only the `<`…`>` groups open a type
        /// span; the operand keeps its own (value) classification, and a parenthesised
        /// operand (`extends (Base)`) needs no handling of its own.
        fn extends_clause_type_spans(clause: &[HeaderToken<'_>]) -> Vec<TextRange> {
            let mut spans = Vec::new();
            let mut parens = 0i32;
            let mut index = 0usize;
            while index < clause.len() {
                match clause[index].kind {
                    SyntaxKind::Token(TokenKind::LParen) => parens += 1,
                    SyntaxKind::Token(TokenKind::RParen) => parens -= 1,
                    SyntaxKind::Token(TokenKind::Lt) if parens == 0 => {
                        if let Some(close) = type_close(clause, index) {
                            spans.push(TextRange::new(
                                clause[index].start.into(),
                                clause[close].end().into(),
                            ));
                            index = close;
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
            spans
        }

        impl HeaderToken<'_> {
            /// The offset just past the token.
            fn end(&self) -> u32 {
                self.start + self.length
            }
        }

        /// The index of the token closing the `<` at `open`, tracking nested angle
        /// brackets (the lexer emits `>>`/`>>>` as single tokens).
        fn type_close(tokens: &[HeaderToken<'_>], open: usize) -> Option<usize> {
            let mut depth = 0i32;
            for (index, token) in tokens.iter().enumerate().skip(open) {
                match token.kind {
                    SyntaxKind::Token(TokenKind::Lt) => depth += 1,
                    SyntaxKind::Token(TokenKind::Gt) => depth -= 1,
                    SyntaxKind::Token(TokenKind::GtGt) => depth -= 2,
                    SyntaxKind::Token(TokenKind::GtGtGt) => depth -= 3,
                    _ => {}
                }
                if depth <= 0 {
                    return (index > open).then_some(index);
                }
            }
            None
        }

        /// The span of a `new` callee's type-argument group (`new Map<K, V>()`),
        /// read off the flat tokens that follow the `new` keyword. `None` when the
        /// callee has no type arguments or is not a plain (possibly qualified) name.
        ///
        /// This is the *flat-region* fallback only: a parsed `new X<T>()` carries a
        /// real [`SyntaxKind::TypeArguments`] node, which
        /// [`SyntaxKind::opens_type_namespace`] already classifies, so the caller's
        /// `GreenElement::Token` requirement below fails on it. The fallback covers
        /// the token runs the parser leaves unstructured (a class/struct header is
        /// consumed by `collect_class` before this loop sees it, but a damaged or
        /// recovered region can still reach here).
        pub(super) fn constructor_type_arguments(
            following: Children<'_>,
            start: u32,
        ) -> Option<TextRange> {
            let mut offset = start;
            let mut open_index = None;
            for (index, element) in following.clone().into_iter().enumerate() {
                let GreenElement::Token(token) = element else {
                    return None;
                };
                let length = u32::from(token.text_len());
                if !token.kind().is_trivia() {
                    if token.kind() == SyntaxKind::Token(TokenKind::Lt) {
                        open_index = Some(index);
                        break;
                    }
                    if !matches!(
                        token.kind(),
                        SyntaxKind::Token(TokenKind::Ident) | SyntaxKind::Token(TokenKind::Dot)
                    ) {
                        return None;
                    }
                }
                offset += length;
            }
            let open = offset;
            let mut depth = 0i32;
            for element in following.slice(open_index?, following.len()) {
                let GreenElement::Token(token) = element else {
                    return None;
                };
                match token.kind() {
                    SyntaxKind::Token(TokenKind::Lt) => depth += 1,
                    SyntaxKind::Token(TokenKind::Gt) => depth -= 1,
                    SyntaxKind::Token(TokenKind::GtGt) => depth -= 2,
                    SyntaxKind::Token(TokenKind::GtGtGt) => depth -= 3,
                    _ => {}
                }
                offset += u32::from(token.text_len());
                if depth <= 0 {
                    return Some(TextRange::new(open.into(), offset.into()));
                }
            }
            None
        }
    }

    /// The shape matrix the typed-view construction is compared with the
    /// frozen current-main construction on. It covers the headers the views
    /// now own (type parameters, both heritage relations, class expressions),
    /// the declaration shapes the index walks through (dotted and nested
    /// namespaces, `module`, merging, exports and re-export aliases), Unicode
    /// and CRLF, comments, and the recovered/truncated shapes the old token
    /// reader had to stay total on.
    const MIGRATION_SHAPES: &[&str] = &[
        // Namespace/module declarations, dotted and nested names, merging,
        // exports and re-export aliases. These contribute no header spans of
        // their own, but their type syntax and value names must stay exactly
        // as the frozen walk classified them.
        "namespace A { export const x: T = value; }",
        "namespace A.B.C { export type T = number; }",
        "namespace A { namespace B { export class C<T> extends Base<T> {} } }",
        "namespace A { export const a = 1; }\nnamespace A { export const b: B = a; }",
        "declare namespace D { const x: X; }",
        "module M { export interface I { x: T } }",
        "export namespace E { export function f<T>(x: T): T { return x; } }",
        "namespace N { export import X = A.B; }",
        "namespace A { } namespace A.B { } namespace A { }",
        "namespace Ä { \r\n  const x: T = y;\r\n}\r\n",
        "import { A as B } from './a';\nexport { B as C };",
        "export type { T } from './t';\nexport { x as y } from './x';",
        "import * as ns from './m';\nconst v: ns.T = ns.x;",
        "export * from './a';\nexport * as b from './b';",
        "import D = require('./d');\nlet v: D.T;",
        "export default class C<T> extends B<T> implements I {}",
        // Class/struct headers: type parameters, constraints/defaults, both
        // heritage relations, qualified and expression bases.
        "class C<T extends B = B> extends Base<T> implements Iface<T> {}",
        "class C extends Base<T> implements A, B<T> {}",
        "struct S<T> { value!: T }",
        "class C<T> { f(a: T): T { return a; } }",
        "class C extends mixin(Base) {}",
        "class C extends (Base) {}",
        "class C extends a.b.Base<T> {}",
        "class C implements I, J {}",
        "class C implements I<A, B> {}",
        "class C extends Map<string, Array<Local>> {}",
        "class C<T, U extends T> extends Base<U> {}",
        "class C implements I<A>, J<B> {}",
        "class C extends Base<T> implements I<A>, J<B> {}",
        // Class expressions, named and anonymous, generic and not.
        "const C = class<T> extends Box<T> { v!: T };",
        "const C = class<T extends B = D> extends Base<T> implements Iface<T> {};",
        "const C = class extends Base implements Iface {};",
        "const D = class implements Iface {};",
        "const C = class Named<T> extends Base<T> {};",
        // Trivia, Unicode and CRLF in headers.
        "class C /*c*/ <T> /*c*/ extends /*c*/ Base<T> /*c*/ implements I<T> {}",
        "class 页面<T> extends 基础<T> implements 接口<T> {}",
        "class Crlf<T>\r\n  extends Base<T>\r\n  implements I<T> {}\r\n",
        "class C<T /* , */ extends B> {}",
        "class C<T extends { a: number }> extends B<{ b: string }> {}",
        "class C extends A<B<C<D>>> {}",
        "class C extends A<B<C<D>>> implements I<J<K>> {}",
        "class C implements I<{ x: T }> {}",
        // Recovered and truncated headers: no span, or a partial group, must
        // stay exactly where the old token reader put it.
        "class C<T",
        "class C<T extends",
        "class C<T extends B",
        "class C extends",
        "class C implements",
        "class C<>",
        "class C<T>>",
        "class C extends Base<",
        "class C extends A<B<C<D>> {}",
        "class C extends A<B>C> {}",
        "const C = class<T>",
        "const C = class<T> extends Base<",
        "class<T>",
        "class <T> {}",
        "class C implements {}",
        "abstract class C extends",
        "const C = class<T extends U, U = T> extends Base {}",
        // Type operators, predicates and constructor type arguments.
        "const s = 1;\ntype Q = typeof s;\ntype K = keyof typeof s;",
        "class Foo {}\nfunction f(x: unknown): x is Foo { return x; }",
        "function f(x: unknown): asserts x is Foo {}",
        "let a = new Map<Key, Array<Value>>();",
        "let b = new C<Key>();",
        "type T = typeof import('mod');",
    ];

    /// The matrix size, pinned so a silently shrinking matrix is a failure.
    const MIGRATION_SHAPES_SIZE: usize = 65;

    #[test]
    fn the_typed_view_index_matches_current_main() {
        assert_eq!(
            MIGRATION_SHAPES.len(),
            MIGRATION_SHAPES_SIZE,
            "the migration matrix changed size"
        );
        assert_eq!(CORPUS.len(), CORPUS_SIZE, "the corpus changed size");
        for source in MIGRATION_SHAPES {
            assert_index_matches_frozen(source);
        }
        for source in CORPUS {
            assert_index_matches_frozen(source);
        }
    }

    #[test]
    fn the_typed_view_index_matches_current_main_on_the_positive_corpus() {
        let sources = positive_corpus_sources();
        assert!(
            sources.len() >= 100,
            "the migrated positive corpus shrank: {} cases",
            sources.len()
        );
        for source in &sources {
            assert_index_matches_frozen(source);
        }
    }

    fn assert_index_matches_frozen(source: &str) {
        let green = parse(source).green;
        let typed = NamespaceIndex::build(&green);
        let frozen = frozen_main::build(&green);
        assert_eq!(
            typed.type_spans, frozen.type_spans,
            "type spans differ from current main for {source:?}"
        );
        assert_eq!(
            typed.value_overrides, frozen.value_overrides,
            "value overrides differ from current main for {source:?}"
        );
        assert_eq!(
            occurrence_digest(&typed, source),
            occurrence_digest(&frozen, source),
            "occurrence answers differ from current main for {source:?}"
        );
    }

    /// Every identifier run with its byte range and the namespace both indexes
    /// give its first and last character. Span equality above already implies
    /// these answers; the digest exists to report *which* name and range
    /// changed, and to pin the observable occurrence surface (names + ranges +
    /// kinds) rather than only the raw span vectors.
    fn occurrence_digest(
        index: &NamespaceIndex,
        source: &str,
    ) -> Vec<(String, u32, u32, Namespace, Namespace)> {
        let mut digest = Vec::new();
        let mut start = None;
        for (offset, character) in source.char_indices() {
            let word = character.is_alphanumeric() || character == '_' || character == '$';
            match (start, word) {
                (None, true) => start = Some(offset),
                (Some(from), false) => {
                    digest.push(occurrence(index, source, from, offset));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(from) = start {
            digest.push(occurrence(index, source, from, source.len()));
        }
        digest
    }

    fn occurrence(
        index: &NamespaceIndex,
        source: &str,
        from: usize,
        to: usize,
    ) -> (String, u32, u32, Namespace, Namespace) {
        let last = source[from..to]
            .char_indices()
            .last()
            .map(|(offset, _)| from + offset)
            .unwrap_or(from);
        let at = |offset: usize| index.namespace_at(TextPosition::new(offset as u32));
        (
            source[from..to].to_string(),
            from as u32,
            to as u32,
            at(from),
            at(last),
        )
    }

    /// The migrated positive corpus the other / slices also sweep, so
    /// the index is compared on real ArkTS sources and not only on the
    /// hand-written matrix.
    fn positive_corpus_sources() -> Vec<String> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
        arkts_lsp_test_support::legacy_corpus::load(
            &root,
            arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
        )
        .expect("migrated positive corpus")
        .into_iter()
        .map(|case| case.source)
        .collect()
    }

    /// The recovered-shape differences between the old token reader and the
    /// view projections. They are pinned here instead of hidden in the
    /// equality matrix: the view path is the correct one (a body brace is not
    /// an `implements` target, a comma is not a type name, and `implements`
    /// inside `<…>` is a type argument), and only two shapes change an
    /// identifier answer at all.
    #[test]
    fn the_documented_recovered_differences_are_pinned() {
        // Span-boundary-only corrections: the old reader included a body
        // brace or a separator in an `implements` span, the view does not.
        // No identifier changes namespace, so the occurrence digest is equal.
        for source in [
            "class C implements {",
            "class C implements, A {}",
            "class C implements A<B>, {",
            "class C implements A,",
            "class C extends A<B> implements C<D> {",
            "const C = class implements {",
        ] {
            let green = parse(source).green;
            let typed = NamespaceIndex::build(&green);
            let frozen = frozen_main::build(&green);
            assert_ne!(
                typed.type_spans, frozen.type_spans,
                "the pinned boundary difference disappeared for {source:?}"
            );
            assert_eq!(
                occurrence_digest(&typed, source),
                occurrence_digest(&frozen, source),
                "a boundary-only difference changed an identifier for {source:?}"
            );
        }

        // `implements` inside an angle group is a type argument, not a clause
        // keyword: the view keeps the whole `<implements>` group in the type
        // namespace and the identifier is a type occurrence. The old reader
        // only caught the trailing `>`.
        let source = "class C extends A<implements> {}";
        assert_eq!(namespace_in(source, "implements", 0), Namespace::Type);
        let frozen = frozen_main::build(&parse(source).green);
        assert_eq!(
            frozen.namespace_at(TextPosition::new(offset_of(source, "implements", 0))),
            Namespace::Value,
            "the old reader classified only the closing `>` as type syntax"
        );

        // An `implements` clause cannot be followed by `extends`; the view
        // keeps the clause entries separate, so `J` is not folded into the
        // implements span. The old reader spanned the whole tail.
        let source = "class C implements I extends J {}";
        assert_eq!(namespace_in(source, "J", 0), Namespace::Value);
        let frozen = frozen_main::build(&parse(source).green);
        assert_eq!(
            frozen.namespace_at(TextPosition::new(offset_of(source, "J", 0))),
            Namespace::Type,
            "the old reader classified the whole implements tail as type syntax"
        );
    }
}
